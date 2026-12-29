use fabro_test::{fabro_snapshot, test_context};

const DEV_TOKEN: &str =
    "fabro_dev_abababababababababababababababababababababababababababababababab";

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["auth", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    Manage CLI authentication state

    Usage: fabro auth [OPTIONS] <COMMAND>

    Commands:
      login   Log in to a Fabro server
      logout  Log out from a Fabro server
      status  Show offline CLI auth status
      help    Print this message or the help of the given subcommand(s)

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}

#[test]
fn login_help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["auth", "login", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    Log in to a Fabro server

    Usage: fabro auth login [OPTIONS]

    Options:
          --json                   Output as JSON [env: FABRO_JSON=]
          --server <SERVER>        Fabro server target: http(s) URL or absolute Unix socket path [env: FABRO_SERVER=]
          --debug                  Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --dev-token <DEV_TOKEN>  Log in with a dev-token instead of browser OAuth
          --no-browser             Print the browser URL instead of opening it automatically
          --no-upgrade-check       Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet                  Suppress non-essential output [env: FABRO_QUIET=]
          --timeout <TIMEOUT>      Timeout in seconds waiting for the browser flow to complete [default: 300]
          --verbose                Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help                   Print help
    ----- stderr -----
    ");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "Integration test inspects the CLI auth store fixture synchronously."
)]
fn login_with_dev_token_writes_auth_store_entry() {
    let context = test_context!();
    let settings_file = context.home_dir.join(".fabro").join("settings.toml");
    std::fs::write(&settings_file, "_version = 1\n").unwrap();

    let mut cmd = context.command();
    cmd.args([
        "auth",
        "login",
        "--server",
        "http://127.0.0.1:32276",
        "--dev-token",
        DEV_TOKEN,
    ]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    ----- stderr -----
    Logged in to http://127.0.0.1:32276 with dev-token
    ");

    let auth_file = context.home_dir.join(".fabro").join("auth.json");
    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(auth_file).unwrap()).unwrap();
    let entry = &auth["servers"]["http://127.0.0.1:32276"];
    assert_eq!(entry["kind"], "dev-token");
    assert_eq!(entry["token"], DEV_TOKEN);

    let settings = std::fs::read_to_string(settings_file).unwrap();
    assert!(settings.contains("[cli.target]"));
    assert!(settings.contains("http://127.0.0.1:32276"));
}

#[test]
fn login_with_invalid_dev_token_fails_before_writing_auth_store() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args([
        "auth",
        "login",
        "--server",
        "http://127.0.0.1:32276",
        "--dev-token",
        "not-a-dev-token",
    ]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: false
    exit_code: 1
    ----- stdout -----
    ----- stderr -----
      × invalid dev-token format
    ");

    assert!(!context.home_dir.join(".fabro").join("auth.json").exists());
}

#[test]
fn status_help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["auth", "status", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @"
    success: true
    exit_code: 0
    ----- stdout -----
    Show offline CLI auth status

    Usage: fabro auth status [OPTIONS]

    Options:
          --json              Output as JSON [env: FABRO_JSON=]
          --server <SERVER>   Fabro server target: http(s) URL or absolute Unix socket path [env: FABRO_SERVER=]
          --debug             Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --no-upgrade-check  Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --quiet             Suppress non-essential output [env: FABRO_QUIET=]
          --verbose           Enable verbose output [env: FABRO_VERBOSE=]
      -h, --help              Print help
    ----- stderr -----
    ");
}

#[test]
fn status_json_ignores_env_dev_token() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["auth", "status", "--json"])
        .env("FABRO_DEV_TOKEN", DEV_TOKEN);
    fabro_snapshot!(context.filters(), cmd, @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    {
      "servers": []
    }
    ----- stderr -----
    "#);
}

#[cfg(windows)]
#[test]
fn browser_login_prints_loopback_callback_with_no_browser() {
    let temp = tempfile::tempdir().unwrap();
    let output = isolated_auth_command(temp.path())
        .args([
            "auth",
            "login",
            "--server",
            "http://127.0.0.1:32276",
            "--no-browser",
            "--timeout",
            "1",
        ])
        .output()
        .expect("run auth login");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("http://127.0.0.1:32276/auth/cli/start?redirect_uri=http%3A%2F%2F127.0.0.1%3A")
            && stderr.contains("code_challenge_method=S256")
            && stderr.contains("login did not complete within 1s"),
        "{stderr}"
    );
    assert!(!temp.path().join(".fabro").join("auth.json").exists());
}

#[cfg(windows)]
#[test]
#[expect(clippy::disallowed_methods, reason = "Inspect isolated auth and settings files.")]
fn implicit_login_rejects_both_methods_without_using_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let server = httpmock::MockServer::start();
    let home = temp.path().join(".fabro");
    publish_managed_loopback(&home, *server.address());
    let settings = home.join("settings.toml");
    std::fs::write(&settings, b"_version = 1\n").unwrap();

    for args in [
        ["--dev-token", DEV_TOKEN].as_slice(),
        ["--no-browser", "--timeout", "1"].as_slice(),
    ] {
        let output = isolated_auth_command(temp.path())
            .args(["auth", "login"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Managed local Windows servers use a runtime dev token"), "{stderr}");
        assert!(!output.status.success());
        assert!(!stderr.contains("/auth/cli/start"), "{stderr}");
        assert!(!home.join("auth.json").exists());
        assert_eq!(std::fs::read(&settings).unwrap(), b"_version = 1\n");
    }
}

#[cfg(windows)]
#[test]
#[expect(clippy::disallowed_methods, reason = "Inspect isolated auth and settings files.")]
fn implicit_logout_preserves_explicit_oauth_session_at_discovered_address() {
    use chrono::{Duration, Utc};
    use fabro_client::{AuthEntry, AuthStore, OAuthEntry, ServerTarget, StoredSubject};
    use httpmock::Method::POST;

    let temp = tempfile::tempdir().unwrap();
    let server = httpmock::MockServer::start();
    let home = temp.path().join(".fabro");
    publish_managed_loopback(&home, *server.address());
    std::fs::write(home.join("settings.toml"), b"_version = 1\n").unwrap();

    let revoke = server.mock(|when, then| {
        when.method(POST).path("/auth/cli/logout");
        then.status(204);
    });
    let target = ServerTarget::http_url(server.base_url()).unwrap();
    let store = AuthStore::new(home.join("auth.json"));
    let now = Utc::now();
    let explicit_entry = AuthEntry::OAuth(OAuthEntry {
        access_token: "fixture-access".to_owned(),
        access_token_expires_at: now + Duration::minutes(10),
        refresh_token: "fixture-refresh".to_owned(),
        refresh_token_expires_at: now + Duration::days(1),
        subject: StoredSubject {
            idp_issuer: "https://example.test".to_owned(),
            idp_subject: "fixture".to_owned(),
            login: "fixture".to_owned(),
            name: String::new(),
            email: String::new(),
        },
        logged_in_at: now,
    });
    store.put(&target, explicit_entry.clone()).unwrap();

    let output = isolated_auth_command(temp.path()).args(["auth", "logout"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Managed local Windows servers use a runtime dev token"), "{stderr}");
    assert!(!output.status.success());
    assert_eq!(revoke.calls(), 0);
    assert_eq!(store.get(&target).unwrap(), Some(explicit_entry));
}

#[cfg(windows)]
fn isolated_auth_command(home: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_fabro"));
    fabro_test::apply_test_isolation(&mut command, home);
    command.current_dir(home);
    command
}

#[cfg(windows)]
fn publish_managed_loopback(home: &std::path::Path, address: std::net::SocketAddr) {
    use fabro_config::RuntimeDirectory;
    use fabro_config::bind::Bind;
    use fabro_config::daemon::ServerDaemon;

    let runtime = RuntimeDirectory::new(home.join("storage"));
    let daemon = ServerDaemon::new(std::process::id(), Bind::LocalLoopback(address), runtime.log_path());
    daemon.write(&runtime).unwrap();
    assert_eq!(
        ServerDaemon::discover_local_loopback(&runtime).unwrap(),
        Some(daemon.bind)
    );
}
