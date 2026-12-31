# Local Anthropic credential checks

From the workspace root, run `cargo test-local-anthropic` with the Rust dependencies cached. On Windows use `cargo test-local-anthropic --target x86_64-pc-windows-msvc` to reuse the native target directory.

The default test starts a disposable IPv4 loopback listener. It authenticates the Anthropic Messages request using a fresh local key, validates the request envelope and echoes text. It records only HTTP status codes. A separate transport test drops a connection. The checks require a successful response, a 401 classified as authentication failure for an unknown key, and a network failure with no HTTP status for the disconnect.

## Also test your own local server

Use a local service that implements non-streaming `POST /v1/messages`, accepts the catalog's Anthropic probe model, checks the `x-api-key` header and returns the Anthropic authentication error format for an invalid key. Disable any upstream forwarding. Configure a disposable key beginning with `local-` on that service. Never use a cloud credential.

Run in PowerShell 7, replacing 8080 with the service port.

```powershell
$env:FABRO_TEST_LOCAL_ANTHROPIC_PORT = '8080'
try {
    $env:FABRO_TEST_LOCAL_ANTHROPIC_KEY = Read-Host 'Local-only key' -MaskInput
    cargo test-local-anthropic --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE) { throw 'Local credential checks failed' }
} finally {
    Remove-Item Env:FABRO_TEST_LOCAL_ANTHROPIC_PORT, Env:FABRO_TEST_LOCAL_ANTHROPIC_KEY -ErrorAction SilentlyContinue
}
```

Setting either variable requires both. The credential test runs the built-in fixture first, then repeats the valid and invalid requests against the supplied port on `127.0.0.1`. A service that accepts all keys fails the check. The client disables proxies, redirects and retries. The mode never reads `ANTHROPIC_API_KEY` for authentication and does not change `FABRO_TEST_MODE`.

These checks exercise the provider credential probe. They do not certify cloud credentials, model quality, streaming, tool execution or agent workflows. The existing live tests still require their original credentials.
