//! Petri runs on a Docker environment through a real server and its
//! worker: a non-Git workspace survives a worker restart in its retained
//! container. A deleted container fails resume; Fabro does not reconstruct it.
//!
//! An Ask Fabro session on a finished Docker run attaches to the container
//! Petri created and reads a file the workflow wrote there, its model the
//! twin.
//!
//! The runs use the built-in Docker provider on this machine's daemon.
//! Tests skip when no daemon answers, unless `FABRO_REQUIRE_SANDBOX_BACKENDS`
//! requires it. The server, detached run and crash come from `petri.rs`.

#![expect(
    clippy::disallowed_methods,
    reason = "these scenarios inspect backend availability and drive the Docker daemon with its CLI"
)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fabro_static::EnvVars;
use fabro_test::{
    TwinScenario, TwinScenarios, TwinToolCall, expect_reqwest_json, test_context, twin_openai,
};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};

use super::petri::{
    RUN_TIMEOUT, RunningServer, crash, run_detached_in, run_json, wait_for_status,
    wait_for_success, wait_for_worker,
};
#[cfg(not(windows))]
use super::petri::write_petri_workflow;
#[cfg(windows)]
use super::petri::write_workflow_bundle as write_petri_workflow;
use crate::support::TEST_DEV_TOKEN;

/// The server-side environment the runs select.
const ENVIRONMENT: &str = "docker";
/// The twin's model, for the Ask Fabro session.
const MODEL: &str = "gpt-5.4";

/// A server with a Docker environment beside the default local one.
async fn docker_server() -> RunningServer {
    docker_server_with("", &[], &[]).await
}

/// `docker_server`, with `settings` appended to the server's settings,
/// `secrets` in its vault and `env` in its environment.
async fn docker_server_with(
    settings: &str,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
) -> RunningServer {
    let server = RunningServer::start_with_env(settings, secrets, env).await;
    let body = json!({
        "id": ENVIRONMENT,
        "provider": "docker",
        "image": { "docker": null, "dockerfile": null },
        "resources": { "cpu": null, "memory": null, "disk": null },
        "network": { "mode": "allow_all", "allow": [] },
        "lifecycle": { "preserve": false, "stop_on_terminal": true, "auto_stop": null },
        "labels": {},
        "env": {}
    });
    let response = fabro_test::test_http_client()
        .post(format!("{}/api/v1/environments", server.api_base_url))
        .bearer_auth(TEST_DEV_TOKEN)
        .json(&body)
        .send()
        .await
        .expect("the environment create sends");
    expect_reqwest_json(
        response,
        fabro_http::StatusCode::CREATED,
        "POST /api/v1/environments",
    )
    .await;
    server
}

/// The run's container on the daemon, by Petri's run label: the one the
/// run's scope lives in.
fn container_of(run_id: &str) -> Option<String> {
    let output = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label=petri.run={run_id}"),
        ])
        .output()
        .expect("docker ps runs");
    let ids: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(ids.len() <= 1, "one container per run: {ids:?}");
    ids.into_iter().next()
}

/// `sh -c script` inside the container's workspace.
fn docker_exec(container: &str, script: &str) -> String {
    let output = Command::new("docker")
        .args(["exec", "-w", "/workspace", container, "sh", "-c", script])
        .output()
        .expect("docker exec runs");
    assert!(
        output.status.success(),
        "docker exec failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn docker_rm(container: &str) {
    let status = Command::new("docker")
        .args(["rm", "-f", container])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("docker rm runs");
    assert!(status.success(), "the container is removed");
}

/// Remove whatever the run left on the daemon, so a failed assertion does
/// not leak a container.
fn cleanup(run_id: &str) {
    if let Some(container) = container_of(run_id) {
        docker_rm(&container);
    }
}

/// Two command stages: `one` writes a file; `two` checks it is the one
/// `one` wrote, that nothing else is in the workspace beside the
/// repository's own files, and writes another.
fn two_stage_bundle(context: &fabro_test::TestContext) -> PathBuf {
    write_petri_workflow(
        context,
        "digraph Stages {\n  graph [goal=\"Two stages\", default_max_retries=0]\n  start \
         [shape=Mdiamond]\n  exit [shape=Msquare]\n  one [shape=parallelogram, script=\"echo one > \
         one.txt\"]\n  two [shape=parallelogram, script=\"test \\\"$(cat one.txt)\\\" = one && \
         test ! -e stray.txt && echo two > two.txt\"]\n  start -> one -> two -> exit\n}\n",
    )
}

/// A non-Git Docker run keeps files only inside its container.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_git_docker_run_keeps_its_workspace_in_the_container() {
    if !fabro_test::docker_available() {
        return;
    }
    let context = test_context!();
    let server = docker_server().await;
    let workspace = two_stage_bundle(&context);
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);
    wait_for_success(&server, &run_id).await;

    assert!(server.checkpoints(&run_id).await.is_empty());
    assert!(!server.petri_run_dir(&run_id).join("snapshots").exists());
    assert!(
        !server.petri_run_dir(&run_id).join("scopes").exists(),
        "no workspace is on the host"
    );
    assert!(
        container_of(&run_id).is_some(),
        "the container is retained after the run"
    );
    cleanup(&run_id);
    server.shutdown();
}

/// A non-Git run resumes in the retained container with its existing files.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_git_run_resumes_in_its_retained_container() {
    if !fabro_test::docker_available() {
        return;
    }
    let context = test_context!();
    let mut server = docker_server().await;
    let workspace = two_stage_bundle(&context);
    server.hold("record", "one");
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);

    wait_for_status(&server, &run_id, &["running"]).await;
    let worker = wait_for_worker(&run_id);
    server.wait_until_held(&run_id, "record", "one");
    let container = container_of(&run_id).expect("the run's container exists");
    docker_exec(&container, "echo marker > marker.txt && test ! -d .git");
    crash(&mut server, worker, None);

    server.release("record", "one");
    server.launch().await;
    let resumed = wait_for_worker(&run_id);
    assert_ne!(resumed, worker);
    wait_for_success(&server, &run_id).await;

    assert_eq!(
        container_of(&run_id).as_deref(),
        Some(container.as_str()),
        "the run continued in its retained container"
    );

    assert!(server.checkpoints(&run_id).await.is_empty());
    assert!(!server.petri_run_dir(&run_id).join("snapshots").exists());
    cleanup(&run_id);
    server.shutdown();
}

/// A deleted container fails resume instead of silently creating an empty
/// replacement workspace.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_container_is_not_replaced_on_resume() {
    if !fabro_test::docker_available() {
        return;
    }
    let context = test_context!();
    let mut server = docker_server().await;
    let workspace = two_stage_bundle(&context);
    server.hold("record", "one");
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);

    wait_for_status(&server, &run_id, &["running"]).await;
    let worker = wait_for_worker(&run_id);
    server.wait_until_held(&run_id, "record", "one");
    let container = container_of(&run_id).expect("the run's container exists");
    crash(&mut server, worker, None);
    docker_rm(&container);
    assert_eq!(container_of(&run_id), None, "the container is gone");

    server.release("record", "one");
    server.launch().await;
    assert_eq!(
        wait_for_status(&server, &run_id, &["failed", "succeeded"]).await,
        "failed"
    );
    assert_eq!(
        container_of(&run_id),
        None,
        "resume must not replace the lost container"
    );
    assert!(!server.petri_run_dir(&run_id).join("snapshots").exists());
    cleanup(&run_id);
    server.shutdown();
}

/// What the session is asked, and what the twin is told to answer once it
/// has read the file.
const QUESTION: &str = "Read hello.txt in the workspace and tell me what it says.";
const CONTENT: &str = "hello-from-petri";

/// A one-stage bundle whose command writes `hello.txt` into the workspace.
fn hello_file_bundle(context: &fabro_test::TestContext) -> PathBuf {
    write_petri_workflow(
        context,
        &format!(
            "digraph Hello {{\n  graph [goal=\"Write a file\", default_max_retries=0]\n  start \
             [shape=Mdiamond]\n  exit [shape=Msquare]\n  write [shape=parallelogram, script=\"echo \
             {CONTENT} > hello.txt\"]\n  start -> write -> exit\n}}\n"
        ),
    )
}

/// The twin's script for the session's turn.
fn turn_scenario() -> TwinScenario {
    TwinScenario::responses(MODEL).input_contains(QUESTION)
}

/// The events of a session turn's stream, in order.
fn turn_events(stream: &str) -> Vec<serde_json::Value> {
    stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).expect("session event data is JSON"))
        .collect()
}

/// The twin's request log for `namespace`: the input text of each request
/// that carried the session's question, in order. The server's other
/// requests to the twin (a run title) are left out.
async fn question_inputs(twin: &fabro_test::TwinOpenAi, namespace: &str) -> Vec<String> {
    let logs = twin.request_logs(namespace).await;
    logs["requests"]
        .as_array()
        .expect("the twin request log is an array")
        .iter()
        .map(|request| {
            request["input_text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .filter(|input| input.contains(QUESTION))
        .collect()
}

/// Ask Fabro on a finished Docker run, through a real server: the session
/// attaches to the container Petri created (stopped at the run's end, so
/// the attach starts it again) and its tool reads a file the workflow
/// wrote inside it. Ask Fabro's tool policy is read-only: the shell tool
/// is hidden from the model and refused, so the turn reads the file with
/// the model's `read_file` tool, scripted on the twin, and the twin's
/// follow-up request carries the file's content back as the tool's answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_ask_fabro_turn_reads_a_file_inside_the_runs_container() {
    if !fabro_test::docker_available() {
        return;
    }
    let context = test_context!();
    let twin = twin_openai().await;
    let namespace = format!("{}::{}", module_path!(), line!());
    let server = docker_server_with(
        &format!(
            "\n[llm.providers.openai]\nbase_url = \"{}\"\n",
            twin.base_url
        ),
        &[(EnvVars::OPENAI_API_KEY, namespace.as_str())],
        &[],
    )
    .await;
    TwinScenarios::new(namespace.clone())
        .scenario(turn_scenario().tool_call(TwinToolCall::new(
            "read_file",
            json!({ "file_path": "/workspace/hello.txt" }),
        )))
        .scenario(turn_scenario().text(format!("hello.txt says: {CONTENT}")))
        .load(twin)
        .await;
    let workspace = hello_file_bundle(&context);
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);
    wait_for_success(&server, &run_id).await;
    assert!(
        container_of(&run_id).is_some(),
        "the container is retained after the run"
    );

    #[cfg(windows)]
    {
        let container = container_of(&run_id).expect("retained container");
        let destination = context.temp_dir.join("before-ask.txt");
        let status = Command::new("docker")
            .args(["cp", &format!("{container}:/workspace/hello.txt")])
            .arg(&destination)
            .status()
            .expect("inspect the file before Ask Fabro");
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(destination).unwrap().trim(), CONTENT);
    }

    let client = fabro_test::test_http_client();
    let response = client
        .post(format!(
            "{}/api/v1/runs/{run_id}/sessions",
            server.api_base_url
        ))
        .bearer_auth(TEST_DEV_TOKEN)
        .json(&json!({ "title": "Ask Fabro", "model": MODEL }))
        .send()
        .await
        .expect("the session create sends");
    let session = expect_reqwest_json(
        response,
        fabro_http::StatusCode::CREATED,
        "POST /api/v1/runs/{id}/sessions",
    )
    .await;
    let session_id = session["id"].as_str().expect("the session id");

    let response = client
        .post(format!(
            "{}/api/v1/sessions/{session_id}/turns",
            server.api_base_url
        ))
        .bearer_auth(TEST_DEV_TOKEN)
        .json(&json!({ "input": QUESTION }))
        .send()
        .await
        .expect("the turn sends");
    assert_eq!(
        response.status(),
        fabro_http::StatusCode::OK,
        "POST /api/v1/sessions/{{id}}/turns"
    );
    // The stream ends with the turn.
    let stream = response.text().await.expect("the turn's stream reads");
    let events = turn_events(&stream);

    let outcome = events
        .iter()
        .find(|event| {
            event["event"] == "run.session.turn.succeeded"
                || event["event"] == "run.session.turn.failed"
        })
        .unwrap_or_else(|| panic!("the turn ends: {events:?}"));
    assert_eq!(
        outcome["event"],
        "run.session.turn.succeeded",
        "the turn ended in the container: {outcome}\nserver stderr:\n{}",
        server.stderr_text()
    );
    let read = events
        .iter()
        .find(|event| {
            event["event"] == "run.session.tool_call.completed"
                && event["properties"]["tool_name"] == "read_file"
        })
        .unwrap_or_else(|| panic!("the read_file call completed: {events:?}"));
    assert_eq!(read["properties"]["is_error"], false, "{read}");
    assert!(
        read["properties"]["output"].to_string().contains(CONTENT),
        "the tool read the file inside the container: {read}"
    );
    // The tool-call round's assistant message carries no text; the reply
    // is the last one.
    let reply = events
        .iter()
        .rev()
        .find(|event| event["event"] == "run.session.assistant_message")
        .unwrap_or_else(|| panic!("the model replied: {events:?}"));
    assert!(
        reply["properties"]["text"]
            .as_str()
            .is_some_and(|text| text.contains(CONTENT)),
        "the reply names the file's content: {reply}"
    );

    // The twin's follow-up request carried the tool's answer.
    let inputs = question_inputs(twin, &namespace).await;
    assert_eq!(inputs.len(), 2, "{inputs:?}");
    assert!(
        inputs[1].contains(CONTENT),
        "the model read the file's content from the tool: {}",
        inputs[1]
    );

    cleanup(&run_id);
    server.shutdown();
}

/// An unavailable daemon refuses cleanup without changing a completed run,
/// even after repeated requests and server restarts. `DOCKER_HOST` is
/// overridden only on the disposable server, so other tests and the real daemon
/// are intact.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; creates a container and restarts a disposable server"]
async fn docker_failed_cleanup_preserves_success_across_server_restarts() {
    assert!(
        fabro_test::docker_available(),
        "this explicit test requires Docker"
    );
    let context = test_context!();
    let mut server = docker_server().await;
    let workspace = hello_file_bundle(&context);
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);
    let _cleanup = scopeguard::guard(run_id.clone(), |id| cleanup(&id));
    wait_for_success(&server, &run_id).await;
    let before = run_json(&server, &format!("runs/{run_id}/state")).await;
    let container = container_of(&run_id).expect("the completed run retains its container");
    // The absent endpoint: Unix keeps the short path in the unique
    // temp_dir; a Windows pipe is machine-wide, so its name is unique too.
    let absent_socket = DockerProxy::unbound_url(
        &context.temp_dir.join("absent.sock"),
        &unique_pipe_name("fabro-absent-docker"),
    );
    server.kill();
    server
        .launch_with_env(&[(EnvVars::DOCKER_HOST, absent_socket.as_str())])
        .await;
    let client = fabro_test::test_http_client();
    // Force bypasses only the active-run check: the run stays for a retry.
    for force in [false, true] {
        let response = client
            .delete(format!(
                "{}/api/v1/runs/{run_id}?force={force}",
                server.api_base_url
            ))
            .bearer_auth(TEST_DEV_TOKEN)
            .send()
            .await
            .expect("the delete sends");
        fabro_test::expect_reqwest_status(
            response,
            fabro_http::StatusCode::CONFLICT,
            "DELETE /api/v1/runs/{id} with unavailable Docker",
        )
        .await;
        let after = run_json(&server, &format!("runs/{run_id}/state")).await;
        for field in ["status", "status_updated_at", "conclusion"] {
            assert_eq!(after[field], before[field], "cleanup changed {field}");
        }
        assert_eq!(container_of(&run_id).as_deref(), Some(container.as_str()));
    }
    server.kill();
    server.launch().await;
    let after = run_json(&server, &format!("runs/{run_id}/state")).await;
    for field in ["status", "status_updated_at", "conclusion"] {
        assert_eq!(after[field], before[field], "restart changed {field}");
    }
    assert_eq!(container_of(&run_id).as_deref(), Some(container.as_str()));
    let response = client
        .delete(format!("{}/api/v1/runs/{run_id}", server.api_base_url))
        .bearer_auth(TEST_DEV_TOKEN)
        .send()
        .await
        .expect("the retry sends");
    fabro_test::expect_reqwest_status(
        response,
        fabro_http::StatusCode::NO_CONTENT,
        "DELETE /api/v1/runs/{id} after restoring Docker",
    )
    .await;
    assert_eq!(
        container_of(&run_id),
        None,
        "successful retry deletes the container"
    );
    let response = client
        .get(format!("{}/api/v1/runs/{run_id}", server.api_base_url))
        .bearer_auth(TEST_DEV_TOKEN)
        .send()
        .await
        .expect("the run read sends");
    fabro_test::expect_reqwest_status(
        response,
        fabro_http::StatusCode::NOT_FOUND,
        "GET /api/v1/runs/{id} after successful deletion",
    )
    .await;
    server.shutdown();
}

/// A pipe name, machine-wide like every named pipe: distinct per fixture,
/// so two tests, runs or agents never share one. The suffix is the random
/// tail of a ULID (its 128 bits rendered as base32): short, and unique
/// without a registry. The fixtures pass it as the Windows pipe name and
/// reuse it as the short Unix file name, one value, two transports.
fn unique_pipe_name(base: &str) -> String {
    let ulid = ulid::Ulid::new().to_string();
    format!("{base}-{}", &ulid[14..])
}

/// The `npipe://` URL of a pipe, in the canonical form Docker itself
/// publishes: Bollard strips `npipe://` and opens what remains, so the
/// absolute device prefix `//./pipe/` must be in the URL for every real
/// and absent fixture endpoint.
#[cfg(windows)]
fn npipe_url(pipe: &str) -> String {
    format!("npipe:////./pipe/{pipe}")
}

/// The Win32 device path of the named pipe a bare pipe name or an
/// `npipe://` URL names. A pure string rule, so it is testable anywhere:
/// the device namespace ignores `/` versus `\` and collapses repeated
/// separators, but it does not resolve a *relative* path, so the device
/// prefix `\\.\pipe\` is mandatory - forms like Docker Desktop's own
/// default `npipe:////./pipe/docker_engine` must normalize to it, and a
/// pipe's own name never contains a `:` that could confuse the scheme.
fn win32_pipe_path(name: &str) -> String {
    let name = name.strip_prefix("npipe://").unwrap_or(name).replace('\\', "/");
    let name = name.trim_start_matches('/').trim_start_matches("./");
    let bare = name.strip_prefix("pipe/").unwrap_or(&name);
    let bare = if bare.is_empty() { name } else { bare };
    format!(r"\\.\pipe\{}", bare.replace('/', "\\"))
}

/// The real daemon's endpoint the proxy forwards to, in the same native
/// transport the driver's Docker client uses: `DOCKER_HOST`'s URL, else
/// the platform's default endpoint.
fn daemon_endpoint() -> std::io::Result<DockerEndpoint> {
    match env::var(EnvVars::DOCKER_HOST) {
        Err(_) => Ok(DockerEndpoint::platform_default()),
        Ok(host) if host.starts_with("unix://") => DockerEndpoint::unix(&host),
        #[cfg(windows)]
        Ok(host) if host.starts_with("npipe://") => Ok(DockerEndpoint::Npipe(host)),
        // The value itself never enters the message: an unsupported
        // DOCKER_HOST can hold anything, including credentials.
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "DOCKER_HOST uses an unsupported scheme; this proxy follows the daemon only \
             over its native socket transport (npipe:// on Windows)",
        )),
    }
}

/// The daemon endpoint, per platform: `unix://` is a Unix transport and
/// `npipe://` a Windows one, each refused where the OS has it not.
enum DockerEndpoint {
    // Its only constructor is the `#[cfg(unix)]` arm of `unix()`, so on
    // Windows the variant is reachable only through the match's arm.
    #[allow(dead_code, reason = "constructed only on unix; the match shape is shared")]
    Unix(String),
    #[cfg(windows)]
    Npipe(String),
}

impl DockerEndpoint {
    fn unix(url: &str) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            let _ = url;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "DOCKER_HOST names a unix:// socket, which Windows does not \
                 have; expected an npipe:// URL or no DOCKER_HOST",
            ))
        }
        #[cfg(unix)]
        Ok(Self::Unix(url.to_owned()))
    }

    /// The platform's default daemon endpoint, as Docker itself names it.
    fn platform_default() -> Self {
        #[cfg(unix)]
        return Self::Unix("unix:///var/run/docker.sock".to_string());
        #[cfg(windows)]
        return Self::Npipe(r"npipe:////./pipe/docker_engine".to_string());
    }

    /// The transport's connect target: the socket path, or the pipe's
    /// Win32 path normalized from the `npipe://` URL.
    fn target(&self) -> String {
        match self {
            Self::Unix(url) => url.trim_start_matches("unix://").to_owned(),
            #[cfg(windows)]
            Self::Npipe(url) => win32_pipe_path(url),
        }
    }
}

/// One local-only instance of the fixture pipe: every instance rejects
/// remote clients, the first is also exclusive. A free function so the
/// relay task can call it without borrowing `DockerProxy`.
#[cfg(windows)]
fn local_pipe_instance(pipe: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(&win32_pipe_path(pipe))
}

/// The slow-start proxy, bound before its URL is handed out so a server
/// launched with that URL always finds a live endpoint. On Unix the
/// endpoint is the socket at `socket`; on Windows it is the named pipe
/// `pipe`, machine-wide, so its name must be distinct per fixture.
struct DockerProxy {
    #[cfg(unix)]
    socket: PathBuf,
    #[cfg(windows)]
    first: NamedPipeServer,
    #[cfg(windows)]
    pipe: String,
}

impl DockerProxy {
    /// Binds the proxy's first endpoint instance synchronously: every
    /// instance is local-only, the first also exclusive. `socket` is the
    /// endpoint on Unix; a Windows pipe is not a path, so only `pipe` is
    /// read there.
    fn bind(
        #[cfg(unix)] socket: &Path,
        #[cfg(windows)] _socket: &Path,
        pipe: &str,
    ) -> Self {
        #[cfg(unix)]
        return Self {
            socket: socket.to_owned(),
        };
        #[cfg(windows)]
        {
            // Created here, before `url` can be handed to a server.
            let first = local_pipe_instance(pipe, true).expect("the proxy pipe binds");
            Self {
                first,
                pipe: pipe.to_owned(),
            }
        }
    }

    /// The `DOCKER_HOST` value the server under test gets for this proxy.
    fn url(&self) -> String {
        #[cfg(unix)]
        return format!("unix://{}", self.socket.display());
        #[cfg(windows)]
        return npipe_url(&self.pipe);
    }

    /// The `DOCKER_HOST` value naming an endpoint that is deliberately
    /// never bound: the absent-daemon fixture. `path` is that endpoint
    /// (absolute, short, inside `context.temp_dir`) and only read on
    /// Unix; on Windows a pipe is not a path, so `pipe` names it.
    fn unbound_url(path: &Path, pipe: &str) -> String {
        #[cfg(unix)]
        {
            let _ = pipe;
            return format!("unix://{}", path.display());
        }
        #[cfg(windows)]
        {
            let _ = path;
            return npipe_url(pipe);
        }
    }

    #[cfg(unix)]
    fn start(self, delay: Duration) -> tokio::task::JoinHandle<()> {
        self.start_on(String::new(), delay)
    }

    #[cfg(windows)]
    fn start(self, delay: Duration) -> tokio::task::JoinHandle<()> {
        let daemon = daemon_endpoint().expect("the daemon endpoint is usable").target();
        // Live workers hold proxied connections idle between requests far
        // longer than any fixture needs, so the production bound is
        // generous; the loopback test tightens it deliberately.
        self.start_on(daemon, delay, delay + Duration::from_secs(120))
    }

    /// The accept loop over an explicit daemon connect target: the real
    /// endpoint in production fixtures, a private local pipe in the
    /// loopback test, so the loop's churn and teardown run tested.
    #[cfg(windows)]
    fn start_on(
        self,
        daemon: String,
        delay: Duration,
        bound: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let pipe = self.pipe;
        let mut next = Some(self.first);
        tokio::spawn(async move {
            let mut relays = tokio::task::JoinSet::new();
            loop {
                let server = match next.take() {
                    Some(server) => server,
                    None => match local_pipe_instance(&pipe, false) {
                        Ok(server) => server,
                        Err(_) => break,
                    },
                };
                if server.connect().await.is_err() {
                    break;
                }
                next = local_pipe_instance(&pipe, false).ok();
                let daemon = daemon.clone();
                relays.spawn(async move {
                    let Ok(daemon_side) = ClientOptions::new().open(&daemon) else {
                        return;
                    };
                    let (client_read, client_write) = tokio::io::split(server);
                    let (daemon_read, daemon_write) = tokio::io::split(daemon_side);
                    win32_relay_connection(
                        client_read, client_write, daemon_read, daemon_write, delay, bound,
                    )
                    .await;
                });
                // Reap finished relays without ever waiting for one: a
                // slow relay must not stall accepting the next client.
                while let Some(done) = relays.try_join_next() {
                    if done.is_err() {
                        return;
                    }
                }
            }
            // The loop is done (bound hit or connect failed): no relay
            // outlives it.
            relays.shutdown().await;
        })
    }

    #[cfg(unix)]
    fn start_on(
        self,
        _daemon_target: String,
        delay: Duration,
        _bound: Duration,
    ) -> tokio::task::JoinHandle<()> {
        slow_start_proxy(&self.socket, delay)
    }
}

/// One proxied connection: requests toward the daemon, responses back,
/// each in its own task. Whichever direction ends first (disconnect, EOF,
/// write failure) aborts the other immediately, so a stalled opposite
/// pipe can never extend a disconnect's teardown; the relay only needs
/// `bound` when neither direction ever ends, and dropping the aborted
/// tasks' halves closes both pipes.
#[cfg(windows)]
async fn win32_relay_connection(
    mut client_read: tokio::io::ReadHalf<NamedPipeServer>,
    mut client_write: tokio::io::WriteHalf<NamedPipeServer>,
    mut daemon_read: tokio::io::ReadHalf<NamedPipeClient>,
    mut daemon_write: tokio::io::WriteHalf<NamedPipeClient>,
    delay: Duration,
    bound: Duration,
) {
    let requests = async move {
        let mut buf = vec![0_u8; 64 * 1024];
        while let Ok(read) = client_read.read(&mut buf).await {
            if read == 0 {
                break;
            }
            let chunk = &buf[..read];
            if is_container_start(chunk) {
                tokio::time::sleep(delay).await;
            }
            if daemon_write.write_all(chunk).await.is_err() {
                break;
            }
        }
        drop(daemon_write);
    };
    let responses = async move {
        let _ = tokio::io::copy(&mut daemon_read, &mut client_write).await;
    };
    let mut directions = tokio::task::JoinSet::new();
    directions.spawn(requests);
    directions.spawn(responses);
    let _ = tokio::time::timeout(bound, directions.join_next()).await;
    // A finished direction leaves its pair pending on a dead or idle
    // peer: abort it and let both joins drop the pipe halves.
    directions.shutdown().await;
}

/// A Docker socket in front of the daemon that holds every container start
/// for `delay`, as a slow daemon does: a create completes and its start
/// stalls, so the run's worker is inside the provider's create, its lease
/// recorded as allocating with no resource id yet.
#[cfg(unix)]
fn slow_start_proxy(socket: &Path, delay: Duration) -> tokio::task::JoinHandle<()> {
    let daemon = daemon_endpoint().expect("the daemon endpoint is usable");
    let listener = UnixListener::bind(socket).expect("the proxy socket binds");
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let daemon = daemon.target().to_owned();
            tokio::spawn(async move {
                let Ok(upstream) = UnixStream::connect(&daemon).await else {
                    return;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut daemon_read, mut daemon_write) = upstream.into_split();
                let requests = async move {
                    let mut buf = vec![0_u8; 64 * 1024];
                    while let Ok(read) = client_read.read(&mut buf).await {
                        if read == 0 {
                            break;
                        }
                        let chunk = &buf[..read];
                        if is_container_start(chunk) {
                            tokio::time::sleep(delay).await;
                        }
                        if daemon_write.write_all(chunk).await.is_err() {
                            break;
                        }
                    }
                    let _ = daemon_write.shutdown().await;
                };
                let responses = async move {
                    let _ = tokio::io::copy(&mut daemon_read, &mut client_write).await;
                };
                tokio::join!(requests, responses);
            });
        }
    })
}

/// Whether `chunk` opens a `POST /containers/{id}/start` request.
fn is_container_start(chunk: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&chunk[..chunk.len().min(256)]);
    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
    request_line.next() == Some("POST")
        && request_line.next().is_some_and(|target| {
            let path = target.split('?').next().unwrap_or_default();
            path.contains("/containers/") && path.ends_with("/start")
        })
}

/// A forced delete of a run whose worker is stopped inside the sandbox
/// create, before its sandbox reached the run's record, still deletes the
/// container: Petri finds the allocating lease's container by its
/// workspace label.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker; stalls a container start behind a proxy socket"]
async fn docker_forced_delete_mid_create_deletes_the_container() {
    assert!(
        fabro_test::docker_available(),
        "this explicit test requires Docker"
    );
    let context = test_context!();
    let socket = context.temp_dir.join("slow-docker.sock");
    let proxy = DockerProxy::bind(&socket, &unique_pipe_name("fabro-slow-docker"));
    // The URL is read before the proxy is moved into its relay task.
    let docker_host = proxy.url();
    let relay = proxy.start(Duration::from_secs(20));
    let server = docker_server_with("", &[], &[(EnvVars::DOCKER_HOST, &docker_host)]).await;
    let workspace = hello_file_bundle(&context);
    let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[
        "--auto-approve",
    ]);
    let _cleanup = scopeguard::guard(run_id.clone(), |id| cleanup(&id));
    let deadline = Instant::now() + RUN_TIMEOUT;
    let container = loop {
        if let Some(container) = container_of(&run_id) {
            break container;
        }
        assert!(Instant::now() < deadline, "the run's container is created");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let state = run_json(&server, &format!("runs/{run_id}/state")).await;
    assert!(
        state["sandbox"]["instance"].is_null(),
        "the stalled create has not reached the run's record: {}",
        state["sandbox"]
    );

    let response = fabro_test::test_http_client()
        .delete(format!(
            "{}/api/v1/runs/{run_id}?force=true",
            server.api_base_url
        ))
        .bearer_auth(TEST_DEV_TOKEN)
        .send()
        .await
        .expect("the delete sends");
    fabro_test::expect_reqwest_status(
        response,
        fabro_http::StatusCode::NO_CONTENT,
        "DELETE /api/v1/runs/{id}?force=true mid-create",
    )
    .await;
    assert_eq!(
        container_of(&run_id),
        None,
        "the interrupted create's container {container} is deleted"
    );
    relay.abort();
    server.shutdown();
}

/// The pipe-name rule behind every Windows fixture endpoint.
#[test]
fn win32_pipe_path_normalizes_every_npipe_form() {
    let expected = r"\\.\pipe\docker_engine";
    // Docker Desktop's own default endpoint is relative until normalized.
    assert_eq!(win32_pipe_path(r"npipe:////./pipe/docker_engine"), expected);
    assert_eq!(win32_pipe_path("npipe://./pipe/docker_engine"), expected);
    assert_eq!(win32_pipe_path("npipe://pipe/docker_engine"), expected);
    assert_eq!(win32_pipe_path("fabro-slow-docker"), r"\\.\pipe\fabro-slow-docker");
    // Normalizing the device path again changes nothing.
    assert_eq!(win32_pipe_path(expected), expected);
}

/// A synthetic daemon: serves one proxied request, framing every response
/// as exactly one line - the status plus a label naming which request it
/// actually received. The test reads that line buffered, so a
/// forwarded-but-wrong request fails the label. `ready` signals that the
/// pipe instance exists, before any client is allowed to open it.
#[cfg(windows)]
async fn fake_daemon(pipe: String, ready: tokio::sync::oneshot::Sender<()>) {
    let Ok(server) = local_pipe_instance(&pipe, false) else {
        return;
    };
    let _ = ready.send(());
    if server.connect().await.is_err() {
        return;
    }
    let mut server = server;
    let mut buf = vec![0_u8; 64 * 1024];
    let read = server.read(&mut buf).await.unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..read]).lines().next().unwrap_or_default().to_owned();
    let label = if is_container_start(head.as_bytes()) {
        "start"
    } else if head.contains("/version") {
        "version"
    } else {
        "unknown"
    };
    let response = format!("HTTP/1.1 200 OK X-Fabro-Test-Request: {label}\r\n\r\n");
    let _ = server.write_all(response.as_bytes()).await;
}

/// A stalled daemon: joins the connection and then never reads, writes or
/// closes, so the relay's response direction stays pending forever while
/// its client disconnects.
#[cfg(windows)]
async fn stalled_daemon(pipe: String, ready: tokio::sync::oneshot::Sender<()>) {
    let Ok(server) = local_pipe_instance(&pipe, false) else {
        return;
    };
    let _ = ready.send(());
    if server.connect().await.is_err() {
        return;
    }
    let mut server = server;
    let mut buf = [0_u8; 16];
    let _ = server.read(&mut buf).await;
}

/// Connects a test client to the fixture proxy pipe. Safe once an
/// instance exists, which `DockerProxy::bind` and the accept loop's
/// pre-creation guarantee.
#[cfg(windows)]
fn connect_proxy_client(proxy_pipe: &str) -> tokio::io::BufReader<NamedPipeClient> {
    tokio::io::BufReader::new(
        ClientOptions::new()
            .open(&win32_pipe_path(proxy_pipe))
            .expect("the proxy pipe accepts a client"),
    )
}

/// Exercises the Windows fixture transport end to end on two private
/// local pipes: the proxy's real accept loop and its real per-connection
/// relay, with a synthetic daemon. No Docker, no WSL, nothing outside the
/// two pipes.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_named_pipe_proxy_relay_round_trips_and_closes() {
    use tokio::io::AsyncBufReadExt as _;

    let daemon_pipe = unique_pipe_name("fabro-test-daemon");
    let proxy_pipe = unique_pipe_name("fabro-test-proxy");
    let delay = Duration::from_millis(300);

    // Connection one: GET /version through the real accept loop.
    let proxy = DockerProxy::bind(Path::new("<unused>: a Windows pipe is not a path"), &proxy_pipe);
    let url = proxy.url();
    assert_eq!(url, npipe_url(&proxy_pipe));
    let relay = proxy.start_on(
        win32_pipe_path(&daemon_pipe),
        delay,
        delay + Duration::from_secs(30),
    );
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let daemon_task = tokio::spawn(fake_daemon(daemon_pipe.clone(), ready_tx));
    ready_rx.await.expect("the fake daemon pipe exists");
    let mut client = connect_proxy_client(&proxy_pipe);
    client
        .get_mut()
        .write_all(b"GET /version HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .expect("the request writes");
    let mut response = Vec::new();
    client.read_until(b'\n', &mut response).await.expect("the response reads");
    let text = String::from_utf8_lossy(&response).into_owned();
    assert!(text.contains("200 OK") && text.contains("version"), "response: {text}");
    daemon_task.await.expect("the fake daemon served its connection");
    drop(client);

    // A reconnect finds the next instance pre-created: this open would
    // fail outright if the accept loop lagged.
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let daemon_task = tokio::spawn(fake_daemon(daemon_pipe.clone(), ready_tx));
    ready_rx.await.expect("the fake daemon pipe exists");
    let mut client = connect_proxy_client(&proxy_pipe);

    // The real relay's stall: this connection's request is a container
    // start, and the round trip takes at least the delay.
    let started = Instant::now();
    client
        .get_mut()
        .write_all(b"POST /containers/test/start HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .expect("the start request writes");
    response.clear();
    client.read_until(b'\n', &mut response).await.expect("the start response reads");
    let text = String::from_utf8_lossy(&response).into_owned();
    assert!(text.contains("start"), "response: {text}");
    assert!(started.elapsed() >= delay, "the real relay must stall a container start");
    daemon_task.await.expect("the fake daemon served the start");
    drop(client);

    // Disconnect with the opposite pipe stalled: the daemon side joins
    // the connection and then goes silent forever, so only the client's
    // hangup and the relay's own bound can end it - and the bound here
    // (2 s) is far inside the 10 s the test allows. The phase gets its
    // own pipe pair: the accept loop keeps a pre-created spare instance,
    // and CreateFile could otherwise connect this client to that relay.
    let relay_bound = Duration::from_secs(2);
    let direct_proxy = unique_pipe_name("fabro-test-direct-proxy");
    let direct_daemon = unique_pipe_name("fabro-test-direct-daemon");
    let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel();
    let stalled_task = tokio::spawn(stalled_daemon(direct_daemon.clone(), stalled_tx));
    stalled_rx.await.expect("the stalled daemon pipe exists");
    let relay_server =
        local_pipe_instance(&direct_proxy, false).expect("a direct proxy instance binds");
    let relay_join = tokio::spawn({
        let daemon_target = win32_pipe_path(&direct_daemon);
        async move {
            let daemon_side = ClientOptions::new()
                .open(&daemon_target)
                .expect("the relay joins the daemon pipe");
            relay_server.connect().await.expect("the direct client joins the proxy pipe");
            let (client_read, client_write) = tokio::io::split(relay_server);
            let (daemon_read, daemon_write) = tokio::io::split(daemon_side);
            win32_relay_connection(
                client_read, client_write, daemon_read, daemon_write, delay, relay_bound,
            )
            .await;
        }
    });
    let direct_client = ClientOptions::new()
        .open(&win32_pipe_path(&direct_proxy))
        .expect("the direct relay accepts its client");
    drop(direct_client);
    tokio::time::timeout(Duration::from_secs(10), relay_join)
        .await
        .expect("the relay ends within its bound even with the daemon side stalled")
        .expect("the relay task succeeds");
    stalled_task.abort();

    relay.abort();
}

/// Remove the disposable run's container even if its regression fails.
struct WorkerCrashContainer(String);

impl Drop for WorkerCrashContainer {
    fn drop(&mut self) {
        cleanup(&self.0);
    }
}

/// A worker-only crash leaves the server responsible for terminal cleanup.
/// The keep-running control must not be stopped by that supervisor backstop.
#[tokio::test(flavor = "multi_thread")]
async fn worker_crash_honors_the_docker_stop_policy_and_retains_files() {
    if !fabro_test::docker_available() {
        return;
    }
    for stop_on_terminal in [true, false] {
        let context = test_context!();
        let server = docker_server().await;
        let workspace = write_petri_workflow(
            &context,
            "digraph Cleanup { start [shape=Mdiamond]; exit [shape=Msquare]; \
             work [shape=parallelogram, script=\"printf retained > retained.txt\"]; \
             gate [shape=hexagon, label=\"Continue?\"]; \
             start -> work -> gate; gate -> exit [label=\"[A] Continue\"]; }",
        );
        // Workflow configuration is public input, above the catalog default.
        let config = workspace.join("workflow.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{text}\n[run.environment.lifecycle]\nstop_on_terminal = {stop_on_terminal}\n"),
        )
        .unwrap();
        let run_id = run_detached_in(&context, &server, &workspace, ENVIRONMENT, &[]);
        let _container_cleanup = WorkerCrashContainer(run_id.clone());
        let gate_deadline = std::time::Instant::now() + std::time::Duration::from_mins(1);
        while super::petri::questions(&server, &run_id).await.is_empty() {
            let run = run_json(&server, &format!("runs/{run_id}")).await;
            assert!(
                run["lifecycle"]["status"]["kind"] != "failed"
                    && run["lifecycle"]["status"]["kind"] != "succeeded"
                    && std::time::Instant::now() < gate_deadline,
                "the fixture did not reach its human gate: {run}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let container = container_of(&run_id).expect("the gated run has a container");
        #[cfg(windows)]
        assert_eq!(docker_exec(&container, "cat retained.txt"), "retained");
        let worker = wait_for_worker(&run_id);
        fabro_proc::sigkill(worker);
        wait_for_status(&server, &run_id, &["failed"]).await;

        // Usage is counted after the supervisor finishes handling the exit,
        // so a keep-running assertion cannot race a pending cleanup task.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(35);
        while run_json(&server, "usage").await["totals"]["runs"].as_u64() != Some(1) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker exit did not settle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let output = Command::new("docker")
            .args(["inspect", "--format", "{{.State.Running}}", &container])
            .output()
            .expect("inspect runs");
        assert!(output.status.success(), "the container is retained");
        let running = String::from_utf8_lossy(&output.stdout).trim() == "true";
        // docker cp also reads a stopped container without activating it.
        let retained = context.temp_dir.join("retained.txt");
        let copied = Command::new("docker")
            .args(["cp", &format!("{container}:/workspace/retained.txt")])
            .arg(&retained)
            .status()
            .expect("docker cp runs");
        let contents = std::fs::read_to_string(&retained);
        cleanup(&run_id);
        server.shutdown();
        assert_eq!(running, !stop_on_terminal);
        assert!(copied.success());
        assert_eq!(contents.unwrap(), "retained");
    }
}
