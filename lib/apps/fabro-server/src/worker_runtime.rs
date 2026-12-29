#[cfg(windows)]
use std::collections::VecDeque;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use fabro_static::EnvVars;
use fabro_types::RunId;
use fabro_types::settings::server::LogDestination;
use fabro_util::exit::ExitClass;
use futures_util::future::BoxFuture;
use tokio::io::AsyncRead;
#[cfg(windows)]
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::process::Command;

use crate::spawn_env::apply_worker_env;

#[cfg(windows)]
const WORKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const WORKER_START_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const STARTUP_STDERR_CAPACITY: usize = 64 * 1024;

#[async_trait]
pub(crate) trait WorkerRuntime: Send + Sync {
    async fn start(&self, spec: WorkerLaunchSpec) -> Result<StartedWorker>;
    async fn request_stop(&self, worker_ref: &WorkerRef);
    async fn force_stop(&self, worker_ref: &WorkerRef);
    async fn is_alive(&self, worker_ref: &WorkerRef) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum WorkerRef {
    /// A worker running as a local subprocess. `pre_exec_setpgid` ensures the
    /// child is the leader of its own process group with `pgid == pid`, so a
    /// single PID identifies both the process and its group.
    #[cfg(any(unix, test))]
    Local { pid: u32 },
    #[cfg(windows)]
    #[strum(serialize = "local")]
    Windows { process: Arc<fabro_proc::win32::WorkerProcess> },
}

impl WorkerRef {
    pub(crate) fn kind(&self) -> &'static str {
        self.into()
    }
}

pub(crate) struct WorkerLaunchSpec {
    pub(crate) executable:             PathBuf,
    pub(crate) server_target:          String,
    pub(crate) storage_dir:            PathBuf,
    pub(crate) run_dir:                PathBuf,
    pub(crate) run_id:                 RunId,
    pub(crate) mode:                   &'static str,
    pub(crate) worker_token:           String,
    pub(crate) log_destination:        LogDestination,
    pub(crate) fabro_log:              Option<String>,
    pub(crate) active_config_path:     PathBuf,
    pub(crate) github_app_private_key: Option<String>,
    /// The Fabro home the server resolved, so a Petri run's skills step
    /// reads the same home whatever the worker's environment says.
    pub(crate) fabro_home:             PathBuf,
}

pub(crate) struct StartedWorker {
    pub(crate) worker_ref: WorkerRef,
    pub(crate) stderr:     Pin<Box<dyn AsyncRead + Send + 'static>>,
    #[cfg(windows)]
    pub(crate) stderr_redactions: WorkerStderrRedactions,
    pub(crate) wait:       BoxFuture<'static, Result<WorkerExit>>,
}

#[derive(Debug)]
pub(crate) struct WorkerExit {
    /// The worker's exit code; `None` when a signal ended it.
    pub(crate) code:   Option<i32>,
    pub(crate) detail: String,
}

impl WorkerExit {
    /// Whether the worker exited with status zero.
    pub(crate) fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// Whether the worker ended the run's lifetime and not the run: its
    /// store failed, and the run resumes ([`ExitClass::Interrupted`]).
    pub(crate) fn interrupted(&self) -> bool {
        self.code == Some(ExitClass::Interrupted.code())
    }
}

#[derive(Default)]
pub(crate) struct LocalWorkerRuntime;

impl LocalWorkerRuntime {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn command_for_spec(spec: &WorkerLaunchSpec) -> Command {
        let worker_stdout = match spec.log_destination {
            LogDestination::Stdout => Stdio::inherit(),
            LogDestination::File => Stdio::null(),
        };
        let log_destination_env: &'static str = spec.log_destination.into();

        let mut cmd = Command::new(&spec.executable);
        cmd.arg("__run-worker")
            .arg("--server")
            .arg(&spec.server_target)
            .arg("--storage-dir")
            .arg(&spec.storage_dir)
            .arg("--run-dir")
            .arg(&spec.run_dir)
            .arg("--run-id")
            .arg(spec.run_id.to_string())
            .arg("--mode")
            .arg(spec.mode)
            .arg("--fabro-home")
            .arg(&spec.fabro_home)
            .stdin(Stdio::null())
            .stdout(worker_stdout)
            .stderr(Stdio::piped());

        apply_worker_env(&mut cmd);
        if let Some(level) = spec.fabro_log.as_deref() {
            cmd.env(EnvVars::FABRO_LOG, level);
        }
        cmd.env(EnvVars::FABRO_LOG_DESTINATION, log_destination_env);
        cmd.env(EnvVars::FABRO_CONFIG, &spec.active_config_path);
        cmd.env_remove(EnvVars::FABRO_WORKER_TOKEN);
        cmd.env(EnvVars::FABRO_WORKER_TOKEN, &spec.worker_token);
        if let Some(pem) = spec.github_app_private_key.as_deref() {
            cmd.env(EnvVars::GITHUB_APP_PRIVATE_KEY, pem);
        }

        #[cfg(unix)]
        fabro_proc::pre_exec_setpgid(cmd.as_std_mut());

        cmd
    }
}

#[cfg(windows)]
async fn windows_worker_ref(
    child: &tokio::process::Child,
    lock_path: &std::path::Path,
    readiness_timeout: Duration,
    stderr: &mut BufReader<tokio::process::ChildStderr>,
    diagnostic: &mut StartupStderr,
) -> Result<WorkerRef> {
    let ready = wait_for_windows_worker(child, lock_path, readiness_timeout);
    tokio::pin!(ready);
    tokio::select! {
        biased;
        result = &mut ready => result,
        result = diagnostic.drain(stderr) => {
            result.context("draining worker stderr during launch")?;
            ready.await
        }
    }
}

#[cfg(windows)]
async fn wait_for_windows_worker(
    child: &tokio::process::Child,
    lock_path: &std::path::Path,
    readiness_timeout: Duration,
) -> Result<WorkerRef> {
    let process = fabro_proc::win32::WorkerProcess::new(child, lock_path)
        .await
        .context("opening the spawned worker's process for control")?;
    // A live launch needs both its job and event. Preserve normal worker
    // exit handling, including stderr, when the child has already exited.
    tokio::time::timeout(readiness_timeout, async {
        loop {
            if process.is_ready()? || !process.is_alive()? {
                return Ok::<_, std::io::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for the worker to publish its job and stop event")?
    .context("probing the worker job and stop event")?;
    Ok(WorkerRef::Windows { process: Arc::new(process) })
}

#[cfg(windows)]
#[derive(Default)]
struct StartupStderr {
    tail: VecDeque<u8>,
    truncated: bool,
    partial_line: bool,
}

#[cfg(windows)]
impl StartupStderr {
    async fn drain(&mut self, stderr: &mut (impl AsyncRead + Unpin)) -> std::io::Result<()> {
        let mut buffer = [0; 8192];
        loop {
            let count = stderr.read(&mut buffer).await?;
            if count == 0 {
                self.partial_line = false;
                return Ok(());
            }
            let overflow = (self.tail.len() + count).saturating_sub(STARTUP_STDERR_CAPACITY);
            if overflow != 0 {
                self.tail.drain(..overflow);
                self.truncated = true;
            }
            self.tail.extend(&buffer[..count]);
            self.partial_line = buffer[count - 1] != b'\n';
        }
    }

    fn redacted(&mut self, redactions: &WorkerStderrRedactions) -> String {
        let mut text = String::from_utf8_lossy(self.tail.make_contiguous()).into_owned();
        if self.truncated {
            // The first retained line may start in the middle of a secret.
            text = text.split_once('\n').map_or("", |(_, rest)| rest).to_owned();
        }
        if self.partial_line {
            // A partial last line can also split a credential across phases.
            text.truncate(text.rfind('\n').map_or(0, |index| index + 1));
        }
        redactions.redact(&text)
    }

    fn log(&mut self, run_id: RunId, redactions: &WorkerStderrRedactions) {
        if self.truncated {
            tracing::warn!(%run_id, "Worker startup stderr exceeded the diagnostic limit");
        }
        for line in self.redacted(redactions).lines() {
            tracing::warn!(%run_id, "Worker stderr: {line}");
        }
    }
}

#[cfg(windows)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct WorkerStderrRedactions {
    fragments: Vec<String>,
    pub(crate) skip_partial_startup_line: bool,
}

#[cfg(windows)]
impl WorkerStderrRedactions {
    pub(crate) fn new(worker_token: &str, private_key: Option<&str>) -> Self {
        // A diagnostic can start or end inside a PEM block. Protect each
        // complete line so redaction does not depend on seeing its framing.
        let fragments = [Some(worker_token), private_key]
            .into_iter()
            .flatten()
            .flat_map(str::lines)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        Self {
            fragments,
            skip_partial_startup_line: false,
        }
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for fragment in &self.fragments {
            text = text.replace(fragment, "REDACTED");
        }
        fabro_redact::redact_string(&text)
    }
}

#[cfg(windows)]
async fn clean_up_failed_worker_start(
    child: &mut tokio::process::Child,
    stderr: &mut BufReader<tokio::process::ChildStderr>,
    diagnostic: &mut StartupStderr,
    run_id: RunId,
) {
    // Terminate the exact spawned child even if it has yet to take its lock.
    // If it already took the lock, closing its handles on exit also stops the
    // whole job. kill_on_drop remains armed if a wait times out.
    if let Err(err) = child.start_kill()
        && !matches!(child.try_wait(), Ok(Some(_)))
    {
        tracing::warn!(%run_id, error = %err, "Failed to kill worker after launch failure");
    }
    let (exit, drain) = tokio::join!(
        tokio::time::timeout(WORKER_START_CLEANUP_TIMEOUT, child.wait()),
        tokio::time::timeout(WORKER_START_CLEANUP_TIMEOUT, diagnostic.drain(stderr)),
    );
    if let Err(err) = exit
        .context("worker exit timed out")
        .and_then(|status| status.context("reaping worker"))
    {
        tracing::warn!(%run_id, error = %err, "Worker launch cleanup did not confirm exit");
    }
    if let Err(err) = drain
        .context("stderr drain timed out")
        .and_then(|result| result.context("reading stderr"))
    {
        tracing::warn!(%run_id, error = %err, "Worker startup stderr drain was incomplete");
    }
}

#[async_trait]
impl WorkerRuntime for LocalWorkerRuntime {
    async fn start(&self, spec: WorkerLaunchSpec) -> Result<StartedWorker> {
        let mut command = Self::command_for_spec(&spec);
        #[cfg(windows)]
        {
            // An interrupted launch must not leave a worker outside the
            // server's tracking. Once it takes the lock, its job owns the tree.
            tokio::fs::create_dir_all(&spec.run_dir)
                .await
                .context("creating worker run directory")?;
            command.kill_on_drop(true);
        }
        let mut child = command.spawn().context("spawning run worker process")?;

        #[cfg(unix)]
        let Some(pid) = child.id() else {
            let _ = child.start_kill();
            anyhow::bail!("worker process did not report a PID");
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.start_kill();
            anyhow::bail!("worker child stderr should be piped");
        };
        #[cfg(unix)]
        let worker_ref = WorkerRef::Local { pid };
        #[cfg(windows)]
        let (worker_ref, stderr, stderr_redactions): (_, Pin<Box<dyn AsyncRead + Send>>, _) = {
            let lock_path = fabro_config::RunScratch::new(&spec.run_dir).worker_lock_path();
            let mut stderr = BufReader::new(stderr);
            let mut diagnostic = StartupStderr::default();
            let mut redactions = WorkerStderrRedactions::new(
                &spec.worker_token,
                spec.github_app_private_key.as_deref(),
            );
            match windows_worker_ref(
                &child,
                &lock_path,
                WORKER_READY_TIMEOUT,
                &mut stderr,
                &mut diagnostic,
            )
            .await
            {
                Ok(worker_ref) => {
                    redactions.skip_partial_startup_line = diagnostic.partial_line;
                    diagnostic.log(spec.run_id, &redactions);
                    (worker_ref, Box::pin(stderr), redactions)
                }
                Err(err) => {
                    clean_up_failed_worker_start(
                        &mut child,
                        &mut stderr,
                        &mut diagnostic,
                        spec.run_id,
                    )
                    .await;
                    diagnostic.log(spec.run_id, &redactions);
                    return Err(err);
                }
            }
        };
        #[cfg(unix)]
        let stderr: Pin<Box<dyn AsyncRead + Send + 'static>> = Box::pin(stderr);
        let wait: BoxFuture<'static, Result<WorkerExit>> = Box::pin(async move {
            let status = child.wait().await.context("worker wait failed")?;
            Ok(WorkerExit {
                code:   status.code(),
                detail: status.to_string(),
            })
        });

        Ok(StartedWorker {
            worker_ref,
            stderr,
            #[cfg(windows)]
            stderr_redactions,
            wait,
        })
    }

    async fn request_stop(&self, worker_ref: &WorkerRef) {
        #[cfg(unix)]
        {
            let WorkerRef::Local { pid } = worker_ref;
            fabro_proc::sigterm_process_group(*pid);
        }
        #[cfg(windows)]
        if let WorkerRef::Windows { process } = worker_ref
            && let Err(err) = process.request_stop()
        {
            tracing::warn!(error = %err, "Could not signal worker cancellation");
        }
    }

    async fn force_stop(&self, worker_ref: &WorkerRef) {
        #[cfg(unix)]
        {
            let WorkerRef::Local { pid } = worker_ref;
            fabro_proc::sigkill_process_group(*pid);
        }
        #[cfg(windows)]
        if let WorkerRef::Windows { process } = worker_ref
            && let Err(err) = process.force_stop()
        {
            tracing::warn!(error = %err, "Could not terminate worker job");
        }
    }

    async fn is_alive(&self, worker_ref: &WorkerRef) -> bool {
        #[cfg(unix)]
        {
            let WorkerRef::Local { pid } = worker_ref;
            fabro_proc::process_group_alive(*pid)
        }
        #[cfg(windows)]
        match worker_ref {
            WorkerRef::Windows { process } => process.is_alive().unwrap_or_else(|err| {
                tracing::warn!(error = %err, "Could not check worker liveness");
                true
            }),
            #[cfg(test)]
            WorkerRef::Local { pid } => fabro_proc::process_running(*pid),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    use super::*;

    const START_CHILD_MODE: &str = "FABRO_TEST_WINDOWS_START_CHILD";
    const START_CHILD_LOCK: &str = "FABRO_TEST_WINDOWS_START_CHILD_LOCK";
    const START_CHILD_FAKE_TOKEN: &str = "fixture-redaction-sentinel";

    #[tokio::test]
    #[expect(clippy::print_stderr, clippy::print_stdout, reason = "communicate with the parent fixture")]
    async fn native_start_child() {
        match std::env::var(START_CHILD_MODE).ok().as_deref() {
            Some("hang") => {
                eprintln!("startup diagnostic before readiness");
                println!("wrote diagnostic");
                std::future::pending::<()>().await;
            }
            Some("verbose") => {
                for _ in 0..8192 {
                    eprintln!("startup diagnostic token={START_CHILD_FAKE_TOKEN} before publishing readiness");
                }
                let lock = PathBuf::from(std::env::var_os(START_CHILD_LOCK).expect("worker lock path"));
                let _held = fabro_proc::ProcessLock::try_hold(&lock)
                    .await
                    .expect("open worker lock")
                    .expect("worker lock is free");
                let signals = fabro_proc::win32::WorkerSignals::create(&lock).await.expect("publish readiness");
                assert!(matches!(
                    signals.recv().await.expect("worker receives stop"),
                    fabro_proc::win32::WorkerSignal::Stop
                ));
            }
            Some("exit") | None => {}
            Some(mode) => panic!("invalid child mode {mode}"),
        }
    }

    fn start_child(mode: &str, lock: &std::path::Path) -> tokio::process::Child {
        Command::new(std::env::current_exe().expect("the server test binary"))
            .args(["--exact", "worker_runtime::tests::native_start_child", "--nocapture"])
            .env(START_CHILD_MODE, mode)
            .env(START_CHILD_LOCK, lock)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the worker fixture")
    }

    #[tokio::test]
    async fn windows_startup_timeout_reaps_child_and_preserves_stderr() {
        let directory = tempfile::tempdir().expect("a run directory");
        let lock = directory.path().join("worker.lock");
        let mut child = start_child("hang", &lock);
        let mut stderr = BufReader::new(child.stderr.take().expect("worker stderr"));
        let mut diagnostic = StartupStderr::default();
        let stdout = child.stdout.take().expect("worker stdout");
        let mut lines = BufReader::new(stdout).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.expect("worker stdout reads") {
                if line.contains("wrote diagnostic") {
                    return;
                }
            }
            panic!("the worker fixture did not write its diagnostic");
        })
        .await
        .expect("worker fixture starts promptly");
        let err = windows_worker_ref(&child, &lock, Duration::from_millis(50), &mut stderr, &mut diagnostic)
            .await
            .expect_err("a child without a worker job or events times out");
        assert!(err.downcast_ref::<tokio::time::error::Elapsed>().is_some(), "{err:#}");
        let run_id = "01JT56VE4Z5NZ814GZN2JZD65A".parse().expect("a run ID");
        clean_up_failed_worker_start(&mut child, &mut stderr, &mut diagnostic, run_id).await;
        let redactions = WorkerStderrRedactions::new(START_CHILD_FAKE_TOKEN, None);
        let diagnostic = diagnostic.redacted(&redactions);
        assert!(
            diagnostic.contains("startup diagnostic before readiness"),
            "startup stderr was lost: {diagnostic:?}"
        );
        let status = child.try_wait().expect("check worker exit").expect("worker is reaped");
        assert!(!status.success(), "the fixture was terminated");
    }

    #[tokio::test]
    async fn windows_startup_handoff_preserves_an_early_exit_without_reporting_liveness() {
        let directory = tempfile::tempdir().expect("a run directory");
        let lock = directory.path().join("worker.lock");
        let mut child = start_child("exit", &lock);
        let mut stderr = BufReader::new(child.stderr.take().expect("worker stderr"));
        let mut diagnostic = StartupStderr::default();
        let worker = windows_worker_ref(&child, &lock, Duration::from_secs(5), &mut stderr, &mut diagnostic)
            .await
            .expect("handoff retains the early exit for normal handling");
        let WorkerRef::Windows { process } = worker else {
            panic!("expected a native worker reference");
        };
        assert!(!process.is_ready().expect("worker readiness checks"));
        assert!(!process.is_alive().expect("worker liveness checks"));
        assert!(
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("worker is reaped promptly")
                .expect("worker exit is available")
                .success()
        );
    }

    #[tokio::test]
    async fn windows_startup_drains_full_stderr_pipe_without_losing_readiness() {
        let directory = tempfile::tempdir().expect("a run directory");
        let lock = directory.path().join("worker.lock");
        let mut child = start_child("verbose", &lock);
        let mut stderr = BufReader::new(child.stderr.take().expect("worker stderr"));
        let mut diagnostic = StartupStderr::default();
        let worker = windows_worker_ref(&child, &lock, Duration::from_secs(5), &mut stderr, &mut diagnostic)
            .await
            .expect("verbose startup cannot block readiness");
        let WorkerRef::Windows { process } = worker else {
            panic!("expected a native worker reference");
        };
        assert!(process.is_ready().expect("worker readiness checks"));
        assert!(diagnostic.truncated, "fixture exceeds the diagnostic cap");
        assert!(diagnostic.tail.len() <= STARTUP_STDERR_CAPACITY);
        let redactions = WorkerStderrRedactions::new(START_CHILD_FAKE_TOKEN, None);
        let diagnostic = diagnostic.redacted(&redactions);
        assert!(diagnostic.contains("startup diagnostic token=REDACTED"));
        assert!(!diagnostic.contains(START_CHILD_FAKE_TOKEN));
        process.request_stop().expect("request worker stop");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("worker exits within the stop bound")
                .expect("worker exit is available")
                .success()
        );
    }

    #[test]
    fn windows_stderr_redacts_pem_lines_without_the_full_key() {
        let private_key = "-----BEGIN PRIVATE KEY-----\nfirst-secret-line\nsecond-secret-line\nthird-secret-line\n-----END PRIVATE KEY-----";
        let redactions = WorkerStderrRedactions::new("fixture-token", Some(private_key));
        let mut startup = StartupStderr {
            tail: VecDeque::from(b"secret-line\nsecond-secret-line\nthird-secret".to_vec()),
            truncated: true,
            partial_line: true,
        };
        assert_eq!(startup.redacted(&redactions), "REDACTED\n");
        // Once the logger discards the suffix of the line split by the
        // handoff, later PEM lines remain protected without the header.
        assert_eq!(redactions.redact("-----END PRIVATE KEY-----"), "REDACTED");
        assert_eq!(redactions.redact("third-secret-line"), "REDACTED");
    }
}
