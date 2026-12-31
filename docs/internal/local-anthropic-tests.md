# Anthropic-compatible test routing

## Run the existing Anthropic cases

Start a trusted Messages service. The agent tests can execute tools with full permissions and send workspace content. Use a disposable environment, a dedicated test key and a server that does not forward to the cloud. The service must accept the catalog's probe model and requested model names (including `claude-haiku-4-5`), reject unknown keys with HTTP 401, and implement Messages JSON, streaming SSE and tool use.

In the repository root create `tmp/test-settings.toml` without secrets. A base ending in `/v1` also works. Use HTTPS for non-loopback services.

```toml
[tests]
anthropic_base_url = "http://127.0.0.1:8080"
```

Use Python 3.11 or newer with the Rust dependencies already cached. In PowerShell 7:

```powershell
$runner = 'bin/dev/test-anthropic.py'
$settings = 'tmp/test-settings.toml'
python $runner --settings $settings --group all --list
try {
    $env:FABRO_TEST_ANTHROPIC_KEY = Read-Host 'Dedicated endpoint key' -MaskInput
    python $runner --settings $settings --group local
    if ($LASTEXITCODE) { throw 'Anthropic suite failed' }
} finally {
    Remove-Item Env:FABRO_TEST_ANTHROPIC_KEY -ErrorAction SilentlyContinue
}
```

- `local` (default) selects 18 cases including the five hooks in their Anthropic mode.
- `docker` selects four real-container cases. Start Docker with Linux containers and pull `buildpack-deps:noble` first.
- `daytona` selects four real sandbox cases requiring a separate `DAYTONA_API_KEY`. They may incur charges.
- `all` selects all 26. For a single test use `--case cmd::doctor::live_doctor` instead of a group.

The runner builds the CLI with the explicit `anthropic-test-routing` feature. It runs one original test at a time in strict mode. A local relay passes through the request body and response stream, substitutes the endpoint credential only for the disposable authorized token, and sends a random invalid credential otherwise. It does not generate model answers or follow redirects. The endpoint key stays out of Cargo, test vaults and workloads. Each pass requires both the original test and an observed HTTP 200 (401 for invalid-key validation). The doctor fixture uses the same GitHub App configuration as twin doctor so no unrelated personal GitHub token is needed.

The setting belongs to this runner only. Ordinary Cargo, cloud and twin invocations keep their existing behavior. The custom command refuses a missing URL or key rather than running against a default service. Never reuse a cloud key. An HTTP success alone does not verify model behavior.

## Standalone credential diagnostic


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
