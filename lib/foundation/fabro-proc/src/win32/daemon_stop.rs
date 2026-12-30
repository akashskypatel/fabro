//! Identity-bound termination of a Windows process.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, PROCESS_TERMINATE, SetEvent, TerminateProcess, WaitForSingleObject,
};

use super::{creation_identity_from_handle, is_unsignaled, open_identity_process};

/// Cooperative stop for an explicit TCP server. Creation time separates
/// successive servers when Windows reuses a PID and port.
pub struct ServerShutdown(OwnedHandle);

impl ServerShutdown {
    fn name(pid: u32, identity: u64, port: u16) -> Vec<u16> {
        super::wide_name(&format!(r"Local\fabro-server-{pid}-{identity}-{port}"))
    }

    /// Register before publishing the listener.
    pub fn listen(port: u16) -> io::Result<Self> {
        let pid = std::process::id();
        let name = Self::name(pid, super::process_creation_identity(pid)?, port);
        super::create_event(&name).map(Self)
    }

    pub async fn wait(&self) -> io::Result<()> {
        while is_unsignaled(&self.0)? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    }

    /// Signal the original process without waiting for its exit.
    pub fn signal(pid: u32, identity: u64, port: u16) -> io::Result<OwnedHandle> {
        let process = open_identity_process(pid, 0)?;
        if creation_identity_from_handle(&process)? != identity {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "server process changed"));
        }
        let name = Self::name(pid, identity, port);
        // SAFETY: The name is NUL-terminated and lives through the call.
        let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenEventW returned an owned, non-null event handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: This event has EVENT_MODIFY_STATE access.
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(process)
    }

    /// Signal the original process and retain its handle through exit.
    pub async fn request(pid: u32, identity: u64, port: u16, timeout: Duration) -> io::Result<()> {
        let process = Self::signal(pid, identity, port)?;
        tokio::time::timeout(timeout, async {
            while is_unsignaled(&process)? {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "server shutdown timed out"))?
    }
}

/// Terminate a process only if its creation identity matches the supplied value.
///
/// Success confirms that the exact process handle is signaled. A timeout
/// means the termination request was sent but exit was not confirmed.
pub fn terminate_process_with_identity(
    pid: u32,
    expected_creation_identity: u64,
    deadline: Instant,
) -> io::Result<()> {
    let process = open_identity_process(pid, PROCESS_TERMINATE)?;
    if creation_identity_from_handle(&process)? != expected_creation_identity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process creation identity changed",
        ));
    }
    if !is_unsignaled(&process)? {
        return Ok(());
    }

    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "managed process stop timed out before termination",
        ));
    }

    // SAFETY: The same handle that supplied the creation identity has
    // PROCESS_TERMINATE access and remains live for the call.
    if unsafe { TerminateProcess(process.as_raw_handle(), 1) } == 0 {
        let error = io::Error::last_os_error();
        // A process can finish naturally between the poll and termination.
        return if is_unsignaled(&process)? {
            Err(error)
        } else {
            Ok(())
        };
    }

    // The same deadline includes lock and identity validation time.
    // u32::MAX is the Win32 infinite-wait sentinel.
    let remaining = deadline.saturating_duration_since(Instant::now());
    let timeout_ms = u32::try_from(remaining.as_millis())
        .unwrap_or(u32::MAX - 1)
        .min(u32::MAX - 1);
    // SAFETY: The same handle has synchronization access and stays live
    // until the wait completes.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for process exit",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}
