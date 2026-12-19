//! Narrow Windows-native process primitives built on job objects.
//!
//! This is the single `unsafe` boundary in `fabro-proc` for Windows process
//! ownership. It exists so the lock-holder stop path and (later) the sandbox
//! fence can own a whole process *tree* with kernel-enforced semantics instead
//! of shell-outs to `tasklist`/`taskkill`.
//!
//! Behaviour contract (mirrors `ledger/job-object-contract.md`):
//!
//! 1. **One job per owned tree.** [`Job::assign`] puts a process in the job;
//!    every descendant it later spawns is pulled in automatically by Windows
//!    job inheritance, so a grandchild is in scope, not just a child.
//! 2. **Kill on close.** [`Job::set_kill_on_close`] sets
//!    `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: when the last handle to the job
//!    closes — however the owner dies — the kernel terminates the whole tree.
//!    No cleanup step, no reaper.
//! 3. **Race-free cross-process stop.** A job can be *named*. A different
//!    process opens it by name with [`Job::open_named`] and terminates it
//!    without enumerating PIDs, so there is no PID-reuse race.
//! 4. **Job nesting handled explicitly.** A process already inside a job cannot
//!    be reassigned to a second one: `AssignProcessToJobObject` fails with
//!    `ERROR_ACCESS_DENIED`. [`Job::assign_self`] reports that failure instead
//!    of assuming it worked, and [`crate::process_lock::ProcessLock::try_hold`]
//!    propagates it. The decision is **fail loudly**: a test harness or CI that
//!    already placed a job on the process surfaces as a visible lock-holder
//!    failure, never a lock that looks held but whose tree cannot be stopped.
//! 5. **No shell-out.** Nothing here spawns `tasklist`/`taskkill`.
//!
//! # Safety
//!
//! Every `unsafe` block in this module is a single Win32 call with a documented
//! precondition (valid handle, valid pointer, valid struct). Handles returned by
//! `CreateJobObjectW`/`OpenJobObjectW` are checked for the invalid sentinel
//! before use. See each call site.
//!
//! # Win32 parameter traps
//!
//! Some Win32 parameters are required even though they look optional, and NULL
//! is a crash, not an error. `LockFileEx`'s `lpOverlapped` is dereferenced by
//! the API: passing null produced `STATUS_ACCESS_VIOLATION` (`0xc0000005`), not
//! a `BOOL` failure. This crate locks through `fs2`, which passes a zeroed
//! `OVERLAPPED` on the stack; any hand-rolled `LockFileEx` must do the same. An
//! access violation aborts the test binary with no results printed, so counts
//! under-report — re-run after fixing a crash before quoting any numbers.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, OpenJobObjectW, SetInformationJobObject,
    TerminateJobObject, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation,
};
use windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;

/// `JOB_OBJECT_TERMINATE`: the job-object right to terminate the job's
/// processes. Value `0x0008`. The cross-process stop path opens the holder's job
/// with only this right; see [`Job::open_named`]. windows-sys exposes this
/// constant under `Win32_System_SystemServices` (not `JobObjects`), a feature
/// this crate does not enable, so the value is defined here.
const JOB_OBJECT_TERMINATE: u32 = 0x0008;

/// Exit code handed to `TerminateJobObject` for every process in a stopped job.
/// Non-zero on purpose: a holder stopped by [`crate::stop_lock_holder`] was
/// killed, not a clean exit, and callers assert on that.
const STOP_EXIT_CODE: u32 = 1;

/// A Windows job object: a kernel-enforced group of processes that die together.
pub struct Job {
    handle: HANDLE,
    /// Whether this job was opened by name (stopper side) rather than created
    /// (owner side). Kept for diagnostics only.
    _named: bool,
}

impl Job {
    /// Create a new, unnamed job object.
    pub fn new() -> io::Result<Self> {
        // SAFETY: CreateJobObjectW with a null security attributes and no name
        // creates a job object; the only failure mode is a null handle.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        Ok(Self {
            handle,
            _named: false,
        })
    }

    /// Create a new, *named* job object, so a different process can open it by
    /// name (contract 3). Returns `Err` if the name is already taken by a live
    /// job object; callers must not assume uniqueness.
    pub fn create_named(name: &str) -> io::Result<Self> {
        let wide: Vec<u16> = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: CreateJobObjectW with a valid wide name and null security
        // attributes creates a named job object; the only failure mode is a
        // null handle.
        let handle = unsafe { CreateJobObjectW(ptr::null(), wide.as_ptr()) };
        if handle.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        Ok(Self {
            handle,
            _named: true,
        })
    }

    /// Open an existing job object by name, for the cross-process stop path.
    ///
    /// Opens with [`JOB_OBJECT_TERMINATE`] only, not the full access mask. The
    /// stop path just terminates the holder's tree, and a job created with a
    /// NULL security attribute gets the creator's default DACL: it grants the
    /// terminate right to the same user, but not the ownership / write-DAC /
    /// delete rights the full access mask also requests. Asking for the full
    /// mask therefore fails with `ERROR_ACCESS_DENIED` (Win32 error 5) even for
    /// the same user, while the terminate right alone succeeds.
    pub fn open_named(name: &str) -> io::Result<Self> {
        let wide: Vec<u16> = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: OpenJobObjectW with a valid wide name and the terminate right
        // opens the named job; the only failure mode is a null handle.
        let handle = unsafe { OpenJobObjectW(JOB_OBJECT_TERMINATE, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(last_error("OpenJobObjectW"));
        }
        Ok(Self {
            handle,
            _named: true,
        })
    }

    /// Assign the current process to this job.
    ///
    /// Returns `Err` if the process is already in another job (nesting) or the
    /// assignment fails; callers must not assume this succeeds (contract 4).
    pub fn assign_self(&self) -> io::Result<()> {
        // SAFETY: GetCurrentProcess returns a pseudo-handle valid for the
        // lifetime of the process; AssignProcessToJobObject only reads it.
        let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        // SAFETY: assigning a valid process to a valid job is safe; failure is
        // reported as a BOOL of 0.
        if unsafe { AssignProcessToJobObject(self.handle, process) } == 0 {
            return Err(last_error("AssignProcessToJobObject"));
        }
        Ok(())
    }

    /// Set `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so the tree dies when the last
    /// handle to this job closes (contract 2).
    pub fn set_kill_on_close(&self) -> io::Result<()> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: unsafe { std::mem::zeroed() },
            IoInfo: unsafe { std::mem::zeroed() },
            ProcessMemoryLimit: usize::MAX,
            JobMemoryLimit: usize::MAX,
            PeakProcessMemoryUsed: usize::MAX,
            PeakJobMemoryUsed: usize::MAX,
        };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: SetInformationJobObject with a valid job handle, a valid
        // info class, and a correctly sized struct pointer is safe.
        if unsafe {
            SetInformationJobObject(
                self.handle,
                JobObjectExtendedLimitInformation,
                &raw const info as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(last_error("SetInformationJobObject"));
        }
        Ok(())
    }

    /// Terminate every process in this job.
    ///
    /// This is the cross-process stop path (contract 3). `TerminateJobObject`
    /// asks the kernel to end every member of the job at once, so a process
    /// that opened the job by name stops the whole tree without enumerating
    /// PIDs and without a PID-reuse race. It does not close this handle; the
    /// caller's `Drop` does.
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: TerminateJobObject with a valid job handle carrying
        // JOB_OBJECT_TERMINATE access is safe; the exit code is a plain u32.
        // Failure is reported as a BOOL of 0.
        if unsafe { TerminateJobObject(self.handle, STOP_EXIT_CODE) } == 0 {
            return Err(last_error("TerminateJobObject"));
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: CloseHandle on a valid handle; see Job::close.
        unsafe { CloseHandle(self.handle) };
    }
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("handle", &self.handle)
            .field("named", &self._named)
            .finish()
    }
}

fn last_error(context: &str) -> io::Error {
    // SAFETY: GetLastError is a read-only call returning the last error code.
    let code = unsafe { GetLastError() };
    io::Error::other(format!("{context} failed with Win32 error {code}"))
}

/// Native liveness probe for tests: is a process with this pid still present?
///
/// Uses `OpenProcess` with a limited-information query instead of a `tasklist`
/// shell-out, so a test that must not depend on the labelled tasklist fallback
/// (contract clause 5) can still observe whether a process is gone. Returns
/// `false` when the process object no longer exists or cannot be opened.
///
/// Test-only: gated so no production code path gains this, and `pub(crate)` so
/// it stays out of the crate's public API.
#[cfg(test)]
pub(crate) fn process_live(pid: u32) -> bool {
    // SAFETY: OpenProcess with a limited-information query on a pid is safe; it
    // either returns a handle or null. The handle is closed immediately below.
    let handle = unsafe {
        windows_sys::Win32::System::Threading::OpenProcess(
            windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }
    // SAFETY: CloseHandle on the valid handle OpenProcess just returned.
    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
    true
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the probe spawns a synchronous child process and polls it with \
              std::thread::sleep; it is deliberately not a Tokio path"
)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::Job;

    /// Probe: does `KILL_ON_JOB_CLOSE` terminate a member when the job handle
    /// closes? Spawn a child that would otherwise outlive the test, put it in a
    /// job, close the job, and assert the child is gone.
    #[test]
    fn kill_on_close_terminates_job_members() {
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .expect("child spawns");

        let job = Job::new().expect("job creates");
        job.set_kill_on_close().expect("kill-on-close sets");
        // SAFETY: assigning a valid child handle to a valid job is safe.
        let process = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(
                0x001f0fff, /* PROCESS_ALL_ACCESS */
                0,
                child.id(),
            )
        };
        assert!(!process.is_null(), "child process opens");
        // SAFETY: assigning the opened child handle to the job is safe.
        assert!(
            unsafe {
                windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job.handle, process)
            } != 0,
            "child assigns to job"
        );
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(process);
        }

        // Closing the job (drop) must kill the member.
        drop(job);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        panic!("child survived job close; KILL_ON_JOB_CLOSE did not fire");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = child.kill();
                    panic!("child wait failed: {err}");
                }
            }
        }
    }
}

// The `LockFileEx` byte-range regression guard now lives in `crate::flock`
// (`flock::tests`), derived from the fs2 lock production actually uses rather
// than a hand-rolled `LockFileEx` call. See the "Win32 parameter traps" note in
// this module's doc for why a raw probe here was the wrong shape.