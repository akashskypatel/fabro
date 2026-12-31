"""Run Fabro's existing Anthropic E2Es against an explicitly configured service."""
import argparse
import http.client
import http.server
import os
from pathlib import Path
import secrets
import subprocess
import sys
import threading
import tomllib
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[2]
INVALID = "shared::provider_auth::tests::validate_api_key_rejects_invalid_key"
WORKFLOWS = ("agent_linear", "command_agent_mixed", "full_stack", "human_gate")
CASES = {
    scope: [f"workflow::{name}::{scope}_{name}" for name in WORKFLOWS]
    for scope in ("local", "docker", "daytona")
}
CASES["local"] += [
    INVALID, "cmd::doctor::live_doctor",
    "cmd::install::install_with_anthropic_api_key_persists_llm_and_github_secrets",
    "scenario::exec::test_exec_creates_file",
    *("cmd::exec::exec_" + name for name in (
        "creates_file", "shell_command", "read_only_blocks_write", "json_output_format", "read_and_edit"
    )),
    *("workflow::hooks::" + name for name in (
        "arc_e2e_with_real_llm", "hook_agent_proceed_allows_run", "hook_agent_with_tool_use",
        "hook_prompt_block_prevents_run", "hook_prompt_proceed_allows_run"
    )),
]


def endpoint(value):
    if not isinstance(value, str) or not value or not value.isascii():
        raise ValueError("expected an ASCII Anthropic base URL")
    url = urlsplit(value)
    if (url.scheme not in ("http", "https") or not url.hostname or url.username is not None
            or url.query or url.fragment or url.port == 0 or "\\" in value
            or not value.isprintable() or any(c.isspace() for c in value)):
        raise ValueError("use an HTTP(S) base URL without credentials, query or fragment")
    if url.hostname.rstrip(".") == "api.anthropic.com":
        raise ValueError("use the existing live test path for Anthropic Cloud")
    if url.scheme == "http" and url.hostname not in ("127.0.0.1", "::1", "localhost"):
        raise ValueError("plain HTTP is restricted to loopback")
    base = url.path.rstrip("/")
    return url, base + ("/messages" if base.endswith("/v1") else "/v1/messages")


def handler(url, path, token, key, statuses):
    # No response synthesis. Keep the endpoint credential out of Cargo,
    # test processes, temporary vaults and provider workloads.
    class Relay(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.path.split("?")[0] != "/v1/messages":
                return self.send_error(404)
            supplied = self.headers.get("x-api-key", "")
            if not supplied:
                return self.send_error(400)
            if not supplied.isascii() or not self.headers.get("Content-Length", "").isdigit():
                return self.send_error(400)
            authorized = secrets.compare_digest(supplied, token)
            headers = {k: v for k, v in self.headers.items()
                       if k.lower() in ("anthropic-version", "anthropic-beta", "content-type", "accept")}
            headers["x-api-key"] = key if authorized else secrets.token_hex(32)
            client = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
            host = "127.0.0.1" if url.hostname == "localhost" and url.scheme == "http" else url.hostname
            conn = client(host, url.port, timeout=90)
            try:
                body = self.rfile.read(int(self.headers["Content-Length"]))
                conn.request("POST", path, body, headers)
                response = conn.getresponse()
                statuses.append((authorized, response.status))
                self.send_response(response.status)
                self.send_header("Content-Type", response.getheader("Content-Type", "application/json"))
                for name in ("request-id", "retry-after"):
                    if response.getheader(name):
                        self.send_header(name, response.getheader(name))
                self.send_header("Connection", "close")
                self.end_headers()
                while chunk := response.read1(65536):
                    self.wfile.write(chunk)
            except (OSError, http.client.HTTPException):
                self.close_connection = True
            finally:
                conn.close()
    return Relay


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--settings", type=Path, default=ROOT / "tmp/test-settings.toml")
    parser.add_argument("--group", choices=[*CASES, "all"], default="local")
    parser.add_argument("--case", choices=sum(CASES.values(), []))
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    cases = sum(CASES.values(), []) if args.group == "all" else CASES[args.group]
    if args.case:
        cases = [args.case]
    if args.list:
        print(*cases, sep="\n")
        return 0
    if not args.settings.is_file():
        parser.error("provide --settings with [tests] anthropic_base_url")
    settings = tomllib.loads(args.settings.read_text(encoding="utf-8-sig"))
    value = settings.get("tests", {}).get("anthropic_base_url")
    if not value:
        parser.error("custom run requires [tests] anthropic_base_url")
    try:
        url, path = endpoint(value)
    except ValueError as error:
        parser.error(str(error))
    key = os.environ.get("FABRO_TEST_ANTHROPIC_KEY")
    if (not key or not key.strip() or not key.isascii() or not key.isprintable() or key.strip() != key
            or key == os.environ.get("ANTHROPIC_API_KEY") or key.startswith("sk-ant-")):
        parser.error("supply a separate, non-cloud FABRO_TEST_ANTHROPIC_KEY")
    daytona = any("::daytona_" in name for name in cases)
    if daytona and not os.environ.get("DAYTONA_API_KEY"):
        parser.error("Daytona tests require DAYTONA_API_KEY")
    env = {k: v for k, v in os.environ.items()
           if not k.upper().endswith(("_KEY", "_TOKEN", "_PASSWORD", "_SECRET"))
           and k.upper() not in ("FABRO_TEST_ANTHROPIC_PORT", "ANTHROPIC_BASE_URL",
                                 "FABRO_TEST_DATABASE_URL", "FABRO_REQUIRE_TEST_DATABASE",
                                 "FABRO_WINDOWS_APPCONTAINER", "OPENAI_BASE_URL", "NEXTEST_RUN_ID")}
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
        env.pop(name, None)
    env.update(FABRO_TEST_MODE="strict", FABRO_REQUIRE_SANDBOX_BACKENDS="1",
               FABRO_HTTP_PROXY_POLICY="disabled", FABRO_TELEMETRY="off", INSTA_UPDATE="no",
               FABRO_NO_UPGRADE_CHECK="true", NO_PROXY="127.0.0.1,localhost,::1")
    cmd = ["cargo", "test", "--locked", "--offline", "-p", "fabro-cli", "--features",
           "anthropic-test-routing"]
    if sys.platform == "win32":
        cmd += ["--target", "x86_64-pc-windows-msvc"]
        env.setdefault("HOME", env["USERPROFILE"])
    subprocess.run(cmd + ["--bin", "fabro", "--test", "it", "--no-run"], cwd=ROOT,
                   env=env, check=True)
    failed = []
    for case in cases:
        statuses = []
        token = "fabro-relay-" + secrets.token_hex(24)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler(url, path, token, key, statuses)) as relay:
            child = dict(env, FABRO_TEST_ANTHROPIC_PORT=str(relay.server_port), ANTHROPIC_API_KEY=token)
            if "::daytona_" in case:
                child["DAYTONA_API_KEY"] = os.environ["DAYTONA_API_KEY"]
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            try:
                target = ["--bin", "fabro"] if case == INVALID else ["--test", "it"]
                result = subprocess.run(cmd + target + ["--", "--ignored", "--exact", case],
                                        cwd=ROOT, env=child, capture_output=True)
            finally:
                relay.shutdown()
        expected = (False, 401) if case == INVALID else (True, 200)
        passed = b"test result: ok. 1 passed; 0 failed;" in result.stdout
        ok = result.returncode == 0 and passed and expected in statuses and not any(300 <= status < 400 for _, status in statuses)
        print("PASS" if ok else "FAIL", case, "HTTP", [s for _, s in statuses], flush=True)
        if not ok:
            if not passed:
                print("  Cargo/test failure (exit %d). Test output is withheld to protect credentials." % result.returncode)
            if expected not in statuses:
                print(f"  Missing required endpoint response {expected[1]}.")
            failed.append(case)
    print(f"{len(cases)-len(failed)}/{len(cases)} passed")
    return int(bool(failed))


if __name__ == "__main__":
    sys.exit(main())
