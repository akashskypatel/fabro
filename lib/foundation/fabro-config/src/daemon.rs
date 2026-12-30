#![expect(
    clippy::disallowed_methods,
    reason = "Server daemon metadata uses synchronous local file I/O and process probes."
)]

use std::io::ErrorKind;
use std::path::PathBuf;
#[cfg(windows)]
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use fabro_config::RuntimeDirectory;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::bind::Bind;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerDaemon {
    pub pid:        u32,
    pub bind:       Bind,
    pub log_path:   PathBuf,
    pub started_at: DateTime<Utc>,
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_creation_identity: Option<u64>,
}

impl ServerDaemon {
    #[must_use]
    pub fn new(pid: u32, bind: Bind, log_path: PathBuf) -> Self {
        Self {
            pid,
            bind,
            log_path,
            started_at: Utc::now(),
            #[cfg(windows)]
            process_creation_identity: None,
        }
    }

    pub fn read(dir: &RuntimeDirectory) -> Result<Option<Self>> {
        let record_path = dir.record_path();
        let content = match std::fs::read_to_string(&record_path) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(anyhow::Error::new(err)
                    .context(format!("reading server record {}", record_path.display())));
            }
        };

        serde_json::from_str(&content)
            .map(Some)
            .with_context(|| format!("parsing server record {}", record_path.display()))
    }

    pub fn load_running(dir: &RuntimeDirectory) -> Result<Option<Self>> {
        let Some(daemon) = Self::read(dir)? else {
            return Ok(None);
        };

        #[cfg(windows)]
        if matches!(daemon.bind, Bind::LocalLoopback(_)) {
            // A stale read must not remove a replacement record published by
            // another start. The next daemon publishes over the old record.
            let Some(record) = Self::read_private_loopback(dir)? else {
                return Ok(None);
            };
            return Ok(record.managed_process_is_current()?.then_some(record));
        }

        if daemon.is_running() {
            Ok(Some(daemon))
        } else {
            #[cfg(not(windows))]
            Self::remove(dir);
            Ok(None)
        }
    }

    /// Discover the managed endpoint only while the matching server record is live.
    #[cfg(windows)]
    pub fn discover_local_loopback(dir: &RuntimeDirectory) -> Result<Option<Bind>> {
        Self::discover_local_loopback_with(dir, fabro_proc::process_owns_ipv4_listener)
    }

    #[cfg(windows)]
    fn discover_local_loopback_with(
        dir: &RuntimeDirectory,
        owns_listener: impl FnOnce(u32, std::net::SocketAddrV4) -> std::io::Result<bool>,
    ) -> Result<Option<Bind>> {
        let Some(daemon) = Self::read_private_loopback(dir)? else {
            return Ok(None);
        };
        let Bind::LocalLoopback(addr) = daemon.bind else {
            return Ok(None);
        };
        // Check identity before reading the endpoint so a stale record is
        // ignored even when the endpoint was removed after shutdown.
        if !daemon.managed_process_is_current()? {
            return Ok(None);
        }
        let std::net::SocketAddr::V4(addr) = addr else {
            anyhow::bail!("Invalid local loopback address in {}", dir.record_path().display());
        };
        anyhow::ensure!(
            *addr.ip() == std::net::Ipv4Addr::LOCALHOST && addr.port() != 0,
            "Invalid local loopback address in {}",
            dir.record_path().display()
        );

        let path = dir.endpoint_path();
        let endpoint = fabro_util::private_file::read(&path)
            .with_context(|| format!("reading local server endpoint {}", path.display()))?;
        anyhow::ensure!(
            endpoint == daemon.bind.to_target().as_bytes(),
            "Local server endpoint {} does not match the running server",
            path.display()
        );
        // A matching birth identity proves the process is current, but it
        // may already have stopped listening while it shuts down.
        let owns_listener = owns_listener(daemon.pid, addr)
            .with_context(|| format!("verifying ownership of local server listener {addr}"))?;
        anyhow::ensure!(
            owns_listener && daemon.managed_process_is_current()?,
            "The recorded process no longer owns local server listener {addr}"
        );
        Ok(Some(daemon.bind))
    }

    #[cfg(windows)]
    fn read_private_loopback(dir: &RuntimeDirectory) -> Result<Option<Self>> {
        let path = dir.record_path();
        let bytes = match fabro_util::private_file::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("reading private server record {}", path.display()));
            }
        };
        let record: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing server record {}", path.display()))?;
        Ok(matches!(record.bind, Bind::LocalLoopback(_)).then_some(record))
    }

    #[cfg(windows)]
    fn managed_process_is_current(&self) -> Result<bool> {
        let Some(expected) = self.process_creation_identity else {
            return Ok(false);
        };
        match fabro_proc::process_creation_identity(self.pid) {
            Ok(actual) => Ok(actual == expected),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) =>
                Err(err).with_context(|| format!("verifying managed server process {}", self.pid)),
        }
    }

    pub fn write(&self, dir: &RuntimeDirectory) -> Result<()> {
        let record_path = dir.record_path();
        let record_dir = record_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(record_dir).with_context(|| {
            format!("creating server record directory {}", record_dir.display())
        })?;

        #[cfg(windows)]
        let _record_lock = lock_record(dir)?;
        #[cfg(windows)]
        if let Some(running) = Self::load_running(dir)? {
            anyhow::ensure!(
                running.pid == self.pid,
                "Server already running (pid {}) on {}",
                running.pid,
                running.bind
            );
        }

        // Publish the endpoint first. Readers require the authoritative daemon
        // record as well, so a crash between writes cannot publish a new server.
        #[cfg(windows)]
        if matches!(self.bind, Bind::LocalLoopback(_)) {
            anyhow::ensure!(
                self.pid == std::process::id(),
                "A managed server must publish its own process identity"
            );
            let mut record = self.clone();
            record.process_creation_identity = Some(
                fabro_proc::process_creation_identity(self.pid)
                    .context("reading the server process creation identity")?,
            );
            let endpoint_path = dir.endpoint_path();
            fabro_util::private_file::write_atomic(&endpoint_path, self.bind.to_target().as_bytes())
                .with_context(|| {
                    format!("publishing local server endpoint {}", endpoint_path.display())
                })?;
            return fabro_util::private_file::write_atomic(
                &record_path,
                &serde_json::to_vec_pretty(&record)?,
            )
            .with_context(|| format!("publishing server record {}", record_path.display()));
        }

        #[cfg(windows)]
        if self.process_creation_identity.is_some() {
            return fabro_util::private_file::write_atomic(
                &record_path,
                &serde_json::to_vec_pretty(self)?,
            )
            .with_context(|| format!("publishing TCP server record {}", record_path.display()));
        }

        let temp = NamedTempFile::new_in(record_dir).with_context(|| {
            format!("creating temp server record for {}", record_path.display())
        })?;
        std::fs::write(temp.path(), serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing temp server record for {}", record_path.display()))?;
        temp.persist(&record_path)
            .map_err(|err| err.error)
            .with_context(|| format!("persisting server record {}", record_path.display()))?;
        Ok(())
    }

    /// Mark this publication as supporting identity-bound shutdown.
    #[cfg(windows)]
    pub fn with_current_process_identity(mut self) -> Result<Self> {
        anyhow::ensure!(self.pid == std::process::id(), "server must publish its own identity");
        self.process_creation_identity = Some(fabro_proc::process_creation_identity(self.pid)?);
        Ok(self)
    }

    /// Process identity recorded for native Windows server control.
    #[cfg(windows)]
    pub fn creation_identity(&self) -> Option<u64> {
        self.process_creation_identity
    }

    /// Let the server drain workers before it exits. Older managed servers
    /// have no shutdown event and still need the identity-checked stop.
    #[cfg(windows)]
    pub async fn shutdown_managed(&self, dir: &RuntimeDirectory, timeout: Duration) -> Result<()> {
        let Bind::LocalLoopback(addr) = &self.bind else {
            anyhow::bail!("expected a managed local server");
        };
        let identity = self.creation_identity().context("missing server creation identity")?;
        anyhow::ensure!(self.pid != std::process::id(), "cannot stop the calling process");
        // Do not hold the publication lock across the wait. The foreground
        // server takes it to remove its own record during graceful shutdown.
        anyhow::ensure!(
            Self::read_private_loopback(dir)?.as_ref() == Some(self),
            "Managed server publication changed before stop"
        );
        if timeout.is_zero() {
            // The server removes its own record once its workers have exited.
            fabro_proc::win32::ServerShutdown::signal(self.pid, identity, addr.port())?;
            return Ok(());
        }
        let stopped = fabro_proc::win32::ServerShutdown::request(
            self.pid, identity, addr.port(), timeout,
        ).await;
        match stopped {
            Ok(()) => {
                self.remove_if_owned(dir)?;
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.stop_managed(dir, timeout)
            }
            Err(error) => Err(error).context("waiting for managed server shutdown"),
        }
    }

    /// Stop a managed Windows daemon and delete its publication after exit.
    ///
    /// The publication lock serializes this operation with new starts and
    /// record cleanup. A changed publication or unconfirmed exit leaves the
    /// record intact.
    #[cfg(windows)]
    pub fn stop_managed(&self, dir: &RuntimeDirectory, timeout: Duration) -> Result<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .context("Managed server stop timeout exceeds the supported range")?;
        let _record_lock = lock_record_until(dir, deadline)?;
        let published = Self::read_private_loopback(dir)?
            .context("Managed server publication no longer exists")?;
        anyhow::ensure!(
            published == *self,
            "Managed server publication changed before stop"
        );
        anyhow::ensure!(
            self.pid != std::process::id(),
            "Cannot stop the calling process as a managed daemon"
        );
        let identity = self.process_creation_identity
            .context("Managed server publication is missing its process creation identity")?;
        fabro_proc::terminate_process_with_identity(self.pid, identity, deadline)
            .with_context(|| format!("stopping managed server process {}", self.pid))?;
        remove_record_file(dir)?;
        Ok(())
    }

    /// Remove the record only if it still belongs to this publication.
    #[cfg(windows)]
    pub fn remove_if_owned(&self, dir: &RuntimeDirectory) -> Result<bool> {
        let _record_lock = lock_record(dir)?;
        let Some(record) = Self::read(dir)? else {
            return Ok(false);
        };
        if record.pid != self.pid || record.started_at != self.started_at || record.bind != self.bind {
            return Ok(false);
        }
        remove_record_file(dir)?;
        Ok(true)
    }

    pub fn remove(dir: &RuntimeDirectory) {
        let record_path = dir.record_path();
        if let Err(err) = std::fs::remove_file(&record_path) {
            if err.kind() == ErrorKind::NotFound {
                return;
            }

            tracing::warn!(
                path = %record_path.display(),
                error = %err,
                "Failed to remove server record"
            );
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        #[cfg(windows)]
        if self.process_creation_identity.is_some() || matches!(self.bind, Bind::LocalLoopback(_)) {
            return self.managed_process_is_current().unwrap_or(false);
        }
        fabro_proc::process_running(self.pid) && server_process_matches(self.pid)
    }
}

#[cfg(windows)]
fn remove_record_file(dir: &RuntimeDirectory) -> Result<()> {
    let path = dir.record_path();
    std::fs::remove_file(&path)
        .with_context(|| format!("removing owned server record {}", path.display()))
}

#[cfg(windows)]
fn lock_record(dir: &RuntimeDirectory) -> Result<std::fs::File> {
    let file = open_record_lock(dir)?;
    file.lock().context("locking server record")?;
    Ok(file)
}

#[cfg(windows)]
fn lock_record_until(dir: &RuntimeDirectory, deadline: Instant) -> Result<std::fs::File> {
    let file = open_record_lock(dir)?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "timed out acquiring the server record lock",
            )
            .into());
        }

        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).context("locking server record");
            }
        }
    }
}

#[cfg(windows)]
fn open_record_lock(dir: &RuntimeDirectory) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    let path = dir.record_lock_path();
    // This lock is independent of the daemon launcher's startup lock.
    // Allow other callers to open it and contend, while denying delete
    // sharing so they cannot split the lock by renaming or replacing it.
    const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(SHARE_READ_WRITE)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening server record lock {}", path.display()))
}

#[cfg(unix)]
fn server_process_matches(pid: u32) -> bool {
    let output = match std::process::Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return false,
    };
    let command = String::from_utf8_lossy(&output.stdout);
    command.contains("fabro") && command.contains("server")
}

#[cfg(not(unix))]
fn server_process_matches(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::io::ErrorKind;
    use std::path::PathBuf;

    use fabro_config::RuntimeDirectory;

    use super::{Bind, ServerDaemon};

    fn test_daemon(bind: Bind) -> ServerDaemon {
        ServerDaemon {
            pid: std::process::id(),
            bind,
            log_path: PathBuf::from("/tmp/storage/logs/server.log"),
            started_at: chrono::Utc::now(),
            #[cfg(windows)]
            process_creation_identity: None,
        }
    }

    #[test]
    fn write_and_read_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_directory = RuntimeDirectory::new(dir.path());
        let daemon = test_daemon(Bind::Tcp("127.0.0.1:3000".parse().unwrap()));
        daemon.write(&runtime_directory).unwrap();

        let loaded = ServerDaemon::read(&runtime_directory).unwrap().unwrap();
        assert_eq!(loaded, daemon);
    }

    #[test]
    fn active_server_record_returns_none_when_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_directory = RuntimeDirectory::new(dir.path());
        assert!(
            ServerDaemon::load_running(&runtime_directory)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn active_server_record_cleans_stale_dead_pid() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_directory = RuntimeDirectory::new(dir.path());
        let mut daemon = test_daemon(Bind::Tcp("127.0.0.1:3000".parse().unwrap()));
        daemon.pid = u32::MAX;
        daemon.write(&runtime_directory).unwrap();

        assert!(
            ServerDaemon::load_running(&runtime_directory)
                .unwrap()
                .is_none()
        );
        #[cfg(not(windows))]
        assert!(!runtime_directory.record_path().exists());
        #[cfg(windows)]
        assert!(runtime_directory.record_path().exists());
    }

    #[cfg(windows)]
    #[test]
    fn local_endpoint_requires_a_live_matching_loopback_record() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeDirectory::new(dir.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut daemon = test_daemon(Bind::LocalLoopback(addr));
        daemon.write(&runtime).unwrap();
        assert_eq!(
            ServerDaemon::discover_local_loopback(&runtime).unwrap(),
            Some(daemon.bind.clone())
        );

        let lookup_error = ServerDaemon::discover_local_loopback_with(&runtime, |_, _| {
            Err(std::io::Error::from(ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(
            lookup_error.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );

        let endpoint = runtime.endpoint_path();
        for invalid in ["not a URL", "http://127.0.0.1:3001"] {
            fabro_util::private_file::write_atomic(&endpoint, invalid.as_bytes()).unwrap();
            assert!(ServerDaemon::discover_local_loopback(&runtime).is_err());
        }

        daemon.bind = Bind::LocalLoopback("0.0.0.0:3000".parse().unwrap());
        daemon.write(&runtime).unwrap();
        assert!(ServerDaemon::discover_local_loopback(&runtime).is_err());

        daemon.bind = Bind::LocalLoopback(addr);
        daemon.write(&runtime).unwrap();
        let mut stale = ServerDaemon::read(&runtime).unwrap().unwrap();
        // Model a reused PID: the test process is live, but its creation
        // identity differs from the process that published the old endpoint.
        stale.process_creation_identity = stale
            .process_creation_identity
            .map(|identity| identity ^ 1);
        write_private_record(&runtime, &stale);
        assert_eq!(ServerDaemon::discover_local_loopback(&runtime).unwrap(), None);
        assert!(ServerDaemon::load_running(&runtime).unwrap().is_none());

        stale.pid = u32::MAX;
        write_private_record(&runtime, &stale);
        assert_eq!(ServerDaemon::discover_local_loopback(&runtime).unwrap(), None);
        assert!(endpoint.is_file());

        ServerDaemon::remove(&runtime);
        assert_eq!(ServerDaemon::discover_local_loopback(&runtime).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn stale_publication_cannot_remove_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeDirectory::new(dir.path());
        let old = test_daemon(Bind::LocalLoopback("127.0.0.1:31000".parse().unwrap()));
        old.write(&runtime).unwrap();

        let replacement = test_daemon(Bind::LocalLoopback("127.0.0.1:31001".parse().unwrap()));
        replacement.write(&runtime).unwrap();
        assert!(!old.remove_if_owned(&runtime).unwrap());
        assert_eq!(ServerDaemon::read(&runtime).unwrap().unwrap().bind, replacement.bind);
        assert!(replacement.remove_if_owned(&runtime).unwrap());
        assert!(ServerDaemon::read(&runtime).unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn refuses_a_live_process_with_an_unrelated_listener() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeDirectory::new(dir.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let daemon = test_daemon(Bind::LocalLoopback(listener.local_addr().unwrap()));
        daemon.write(&runtime).unwrap();

        let mut other_process = std::process::Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut stale = ServerDaemon::read(&runtime).unwrap().unwrap();
        stale.pid = other_process.id();
        let identity_result = fabro_proc::process_creation_identity(stale.pid);
        let discovery = identity_result.map(|identity| {
            stale.process_creation_identity = Some(identity);
            write_private_record(&runtime, &stale);
            ServerDaemon::discover_local_loopback(&runtime)
        });
        other_process.kill().unwrap();
        other_process.wait().unwrap();

        let error = discovery.unwrap().unwrap_err();
        assert!(error.to_string().contains("no longer owns"));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[cfg(windows)]
    #[test]
    fn managed_stop_preserves_changed_or_stale_records_and_removes_only_after_exit() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeDirectory::new(dir.path());
        let mut child = std::process::Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let timeout = std::time::Duration::from_secs(5);
        let mut live = ServerDaemon::new(
            child.id(),
            Bind::LocalLoopback("127.0.0.1:31000".parse().unwrap()),
            runtime.log_path(),
        );
        let identity = fabro_proc::process_creation_identity(child.id()).unwrap();
        live.process_creation_identity = Some(identity);
        write_private_record(&runtime, &live);

        let lock = super::lock_record(&runtime).unwrap();
        let rename = std::fs::rename(runtime.record_lock_path(), dir.path().join("moved.lock"));
        let contention = live.stop_managed(&runtime, std::time::Duration::from_millis(30));
        let intact_after_contention = ServerDaemon::read(&runtime).unwrap() == Some(live.clone());
        let child_survived_contention = child.try_wait().unwrap().is_none();
        drop(lock);

        let mut replaced = live.clone();
        replaced.bind = Bind::LocalLoopback("127.0.0.1:31001".parse().unwrap());
        let changed_error = replaced.stop_managed(&runtime, timeout);
        let intact_after_change = ServerDaemon::read(&runtime).unwrap() == Some(live.clone());
        let child_survived_change = child.try_wait().unwrap().is_none();

        let mut stale = live.clone();
        stale.process_creation_identity = Some(identity ^ 1);
        write_private_record(&runtime, &stale);
        let stale_error = stale.stop_managed(&runtime, timeout);
        let intact_after_stale_stop = ServerDaemon::read(&runtime).unwrap() == Some(stale);
        let child_survived_stale_stop = child.try_wait().unwrap().is_none();

        write_private_record(&runtime, &live);
        let stopped = live.stop_managed(&runtime, timeout);
        let child_exited = child.try_wait().unwrap().is_some();
        if !child_exited {
            let _ = child.kill();
        }
        child.wait().unwrap();

        assert!(rename.is_err(), "a held publication lock can be renamed");
        let contention = contention.unwrap_err();
        assert_eq!(
            contention.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::TimedOut
        );
        assert!(contention.to_string().contains("acquiring the server record lock"));
        assert!(intact_after_contention && child_survived_contention);
        assert!(changed_error.unwrap_err().to_string().contains("publication changed"));
        assert!(intact_after_change && child_survived_change);
        assert_eq!(
            stale_error.unwrap_err().downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert!(intact_after_stale_stop && child_survived_stale_stop);
        stopped.unwrap();
        assert!(child_exited);
        assert!(ServerDaemon::read(&runtime).unwrap().is_none());
    }

    #[cfg(windows)]
    fn write_private_record(runtime: &RuntimeDirectory, record: &ServerDaemon) {
        fabro_util::private_file::write_atomic(
            &runtime.record_path(),
            &serde_json::to_vec(record).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn read_surfaces_parse_error_with_path() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_directory = RuntimeDirectory::new(dir.path());
        let record_path = runtime_directory.record_path();
        std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
        std::fs::write(&record_path, "not json").unwrap();

        let err = ServerDaemon::read(&runtime_directory).unwrap_err();
        assert!(
            err.to_string()
                .contains(record_path.display().to_string().as_str())
        );
    }
}
