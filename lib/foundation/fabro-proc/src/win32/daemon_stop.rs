//! Identity-bound termination of a Windows process.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::Instant;

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

use super::{creation_identity_from_handle, is_unsignaled, open_identity_process};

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
