use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use fabro_config::RuntimeDirectory;
use fabro_config::bind::Bind;
use fabro_config::daemon::ServerDaemon;
use fabro_util::printer::Printer;
use tokio::time;

pub(crate) async fn stop_server(storage_dir: &Path, timeout: Duration) -> Result<bool> {
    let runtime_directory = RuntimeDirectory::new(storage_dir);
    let Some(daemon) = ServerDaemon::load_running(&runtime_directory)? else {
        return Ok(false);
    };

    #[cfg(windows)]
    if matches!(daemon.bind, Bind::LocalLoopback(_)) {
        tokio::task::spawn_blocking(move || daemon.stop_managed(&runtime_directory, timeout))
            .await??;
        return Ok(true);
    }

    #[cfg(windows)]
    if let Bind::Tcp(addr) = &daemon.bind
        && let Some(identity) = daemon.creation_identity()
    {
        // Leave the publication lock free while the foreground server
        // drains workers and removes its own record. A zero timeout requests
        // shutdown without waiting for exit, matching the Unix stop path.
        if timeout.is_zero() {
            fabro_proc::win32::ServerShutdown::signal(daemon.pid, identity, addr.port())?;
        } else {
            fabro_proc::win32::ServerShutdown::request(daemon.pid, identity, addr.port(), timeout)
                .await?;
        }
        daemon.remove_if_owned(&runtime_directory)?;
        return Ok(true);
    }

    fabro_proc::sigterm(daemon.pid);

    // Use the zombie-aware predicate here: this loop is commonly driven
    // against a child of the calling process (tests, install/uninstall
    // in-process shutdowns, a foreground-launching shell). A zombie
    // child would otherwise satisfy `process_running` until its parent
    // waits, causing us to burn the whole `timeout` on an already-dead
    // process. The `ps` cost (~2 ms per poll) is trivial compared to
    // the 10 s timeout and is only paid while the process still exists.
    let poll_interval = Duration::from_millis(100);
    let mut elapsed = Duration::ZERO;
    while elapsed < timeout {
        if !fabro_proc::process_running_strict(daemon.pid) {
            break;
        }
        time::sleep(poll_interval).await;
        elapsed += poll_interval;
    }

    if fabro_proc::process_running_strict(daemon.pid) {
        fabro_proc::sigkill(daemon.pid);
        time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(windows)]
    daemon.remove_if_owned(&runtime_directory)?;
    #[cfg(not(windows))]
    ServerDaemon::remove(&runtime_directory);

    if let Bind::Unix(ref path) = daemon.bind {
        let _ = std::fs::remove_file(path);
    }

    Ok(true)
}

pub(crate) async fn execute(storage_dir: &Path, timeout: Duration, printer: Printer) -> Result<()> {
    if !stop_server(storage_dir, timeout).await? {
        fabro_util::printerr!(printer, "Server is not running");
        std::process::exit(1);
    }

    fabro_util::printerr!(printer, "Server stopped");
    Ok(())
}
