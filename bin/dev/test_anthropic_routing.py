"""Offline checks for test-anthropic.py. Run with Python 3.11+."""
import http.client
import http.server
import runpy
import threading
import unittest
from contextlib import contextmanager
from pathlib import Path

runner = runpy.run_path(str(Path(__file__).with_name("test-anthropic.py")))


@contextmanager
def listen(handler):
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()


class RoutingTests(unittest.TestCase):
    def test_groups_are_disjoint(self):
        cases = runner["CASES"]
        self.assertEqual({k: len(v) for k, v in cases.items()}, {"local": 18, "docker": 4, "daytona": 4})
        self.assertEqual(len(set(sum(cases.values(), []))), 26)

    def test_endpoint_validation(self):
        parse = runner["endpoint"]
        for value in ["http://remote.invalid", "https://api.anthropic.com", "https://u:p@invalid",
                      "ftp://localhost", "http://localhost:0", "https://example.org/?key=x"]:
            with self.subTest(url=value), self.assertRaises(ValueError):
                parse(value)
        self.assertEqual(parse("http://127.0.0.1:8080/v1/")[1], "/v1/messages")
        self.assertEqual(parse("https://example.org/prefix")[1], "/prefix/v1/messages")

    def test_relay_preserves_body_and_stream_and_does_not_follow_redirects(self):
        calls = []

        class Service(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                data = self.rfile.read(int(self.headers["Content-Length"]))
                calls.append((self.path, data, self.headers["x-api-key"], self.headers.get("Authorization")))
                if self.headers["x-api-key"] != "custom-credential":
                    self.send_error(401)
                elif data == b"redirect":
                    self.send_response(307)
                    self.send_header("Location", "/elsewhere")
                    self.end_headers()
                else:
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    self.wfile.write(data)

        with listen(Service) as upstream:
            url, path = runner["endpoint"](f"http://127.0.0.1:{upstream}/prefix")
            statuses = []
            relay = runner["handler"](url, path, "nonce", "custom-credential", statuses)
            with listen(relay) as port:
                for token, body, code in [("nonce", b"data: sample\n\n", 200),
                                          ("invalid", b"other", 401), ("nonce", b"redirect", 307)]:
                    client = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    try:
                        client.request("POST", "/v1/messages", body, {"x-api-key": token, "Authorization": "private"})
                        response = client.getresponse()
                        self.assertEqual(response.status, code)
                        if code == 200:
                            self.assertEqual(response.getheader("Content-Type"), "text/event-stream")
                            self.assertEqual(response.read(), body)
                    finally:
                        client.close()
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[0], ("/prefix/v1/messages", b"data: sample\n\n", "custom-credential", None))
        self.assertNotIn(calls[1][2], ("invalid", "custom-credential"))
        self.assertEqual(statuses, [(True, 200), (False, 401), (True, 307)])


if __name__ == "__main__":
    unittest.main()
