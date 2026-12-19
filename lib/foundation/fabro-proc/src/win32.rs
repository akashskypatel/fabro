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
//! 4. **Job nesting is permitted, handled explicitly.** Measured on this OS:
//!    a process that is already a member of one job **can** be assigned to a
//!    second job — `AssignProcessToJobObject` succeeds for both assignments and
//!    `GetLastError` is 0. So our fence job **nests inside** any enclosing
//!    harness/CI job instead of being blocked by it. The earlier "one job max /
//!    `ERROR_ACCESS_DENIED`" premise was wrong — nesting is permitted, measured
//!    as above. (The original `ERROR_ACCESS_DENIED`'s cause was not isolated; do
//!    not read it as "already in a job".) [`Job::assign_self`] still reports an
//!    assignment failure instead of assuming it worked, and
//!    [`crate::process_lock::ProcessLock::try_hold`] propagates it. The
//!    guarantee to assert: terminating the **inner** job kills its members and
//!    does not disturb the enclosing job; and the outer owner terminating must
//!    not leave our tree running unbounded — the tree is a member of both jobs,
//!    so either job's termination stops it.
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
    /// Set once [`Job::release`] has taken ownership of the handle — either it
    /// closed it (disarm succeeded) or deliberately left it open (disarm failed,
    /// so closing would kill the tree with the flag still armed). `Drop` then
    /// does not close it a second time.
    released: bool,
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
            released: false,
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
            released: false,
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
            released: false,
            _named: true,
        })
    }

    /// Assign the current process to this job.
    ///
    /// Nesting is permitted on Win10+/11 (contract 4, measured): a process
    /// already in another job can join this one, so being in a job is **not** a
    /// failure. Returns `Err` only if the assignment itself fails; callers must
    /// not assume this succeeds.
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

    /// Voluntarily release this job: disarm `KILL_ON_JOB_CLOSE`, then close the
    /// handle so the members survive.
    ///
    /// This is the voluntary-release path used by
    /// [`crate::process_lock::ProcessLock::drop`]. Disarming first means that
    /// when the handle closes below, the kernel does **not** terminate the
    /// members — the holder's tree is detached and keeps running, and the lock
    /// is freed. If the holder instead dies without calling this (crash,
    /// `TerminateProcess`), the flag is still armed, so closing the last handle
    /// (which the OS does when the process dies) kills the tree.
    ///
    /// The two steps are one indivisible-by-design operation: there is no
    /// `await`, allocation, or fallible work between the disarm and the close.
    /// If the disarm fails the handle is **not** closed — the job stays armed
    /// and the error is returned — because closing with the flag still armed
    /// would kill the tree we were trying to detach. In that failure branch the
    /// handle is deliberately left open (a bounded, one-per-release leak) so
    /// `Drop` does not close it either; a crash landing between the two calls
    /// leaves a window a couple of instructions wide in which the flag is
    /// disarmed but the handle is still open. That window is a known, bounded
    /// gap, documented rather than pretended away: its only consequence is that
    /// a tree survives a release that was about to complete.
    pub fn release(&mut self) -> io::Result<()> {
        // Step 1: disarm KILL_ON_JOB_CLOSE by clearing every limit flag.
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: unsafe { std::mem::zeroed() },
            IoInfo: unsafe { std::mem::zeroed() },
            ProcessMemoryLimit: usize::MAX,
            JobMemoryLimit: usize::MAX,
            PeakProcessMemoryUsed: usize::MAX,
            PeakJobMemoryUsed: usize::MAX,
        };
        info.BasicLimitInformation.LimitFlags = 0;
        // SAFETY: SetInformationJobObject with a valid job handle, a valid info
        // class, and a correctly sized struct pointer is safe.
        if unsafe {
            SetInformationJobObject(
                self.handle,
                JobObjectExtendedLimitInformation,
                &raw const info as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            // Disarm failed. Do NOT close: with the flag still armed, closing
            // the last handle would terminate the tree we mean to detach. Mark
            // released so Drop leaves the handle alone, and report the error.
            self.released = true;
            return Err(last_error("SetInformationJobObject(disarm)"));
        }
        // Step 2: close the handle. Nothing fallible or awaitable sits between
        // the disarm above and this close, so the pair is indivisible by
        // construction. With the flag disarmed, closing detaches the members and
        // they keep running.
        // SAFETY: CloseHandle on a valid handle.
        unsafe { CloseHandle(self.handle) };
        self.released = true;
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // If release() already took ownership of the handle — closed it, or
        // deliberately left it open because the disarm failed — do not close it
        // again. Closing a released job whose disarm failed would kill the tree.
        if self.released {
            return;
        }
        // SAFETY: CloseHandle on a valid handle that was never released.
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

/// Test-only: terminate a process by pid, to reap a tree a test started that is
/// no longer in any job (e.g. after a voluntary release detached it). This is a
/// cleanup helper, **not** a correctness mechanism — no pid enumeration decides
/// anything here; it only reaps processes a test spawned. Returns whether the
/// process was terminated.
#[cfg(test)]
pub(crate) fn kill_process(pid: u32) -> bool {
    // SAFETY: OpenProcess with the terminate right on a pid is safe; it either
    // returns a handle or null. `PROCESS_TERMINATE` is 0x0001.
    let handle = unsafe {
        windows_sys::Win32::System::Threading::OpenProcess(0x0001, 0, pid)
    };
    if handle.is_null() {
        return false;
    }
    // SAFETY: TerminateProcess on a valid handle carrying the terminate right is
    // safe; the exit code is a plain u32.
    unsafe { windows_sys::Win32::System::Threading::TerminateProcess(handle, 1) };
    // SAFETY: CloseHandle on the valid handle OpenProcess returned.
    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
    true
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

    /// Contract clause 4, asserted from the measured behaviour: a process that is
    /// already a member of one job **can** be assigned to a second job on
    /// Win10+/11 — both assignments succeed. So our fence job nests inside any
    /// enclosing harness/CI job instead of being blocked by it. The guarantee
    /// under test: terminating the **inner** job kills its members **and does not
    /// disturb the enclosing job** — a member that is only in the outer job must
    /// survive the inner job's termination. If a future Windows build
    /// re-restricts nesting, the second assignment fails and this test fails as a
    /// behaviour change, which is what we want.
    #[test]
    fn nested_job_assignment_is_permitted_and_inner_kill_stops_members() {
        let mut member = Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .expect("member child spawns");
        let mut outer_only = Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .expect("outer-only child spawns");

        // First job (the "enclosing" one).
        let job_a = Job::new().expect("job A creates");
        // SAFETY: OpenProcess with full access on a live child pid is safe.
        let process = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(0x001f0fff, 0, member.id())
        };
        assert!(!process.is_null(), "member process opens");
        // SAFETY: assigning a valid child handle to a valid job is safe.
        let first = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job_a.handle, process)
        };
        // SAFETY: CloseHandle on the valid handle OpenProcess returned.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(process) };
        assert_ne!(first, 0, "member assigns to job A");

        // Second job (the "inner" fence job). Nesting: the member is already in
        // job A, and Win10+/11 permit joining a second job.
        let job_b = Job::new().expect("job B creates");
        // SAFETY: OpenProcess with full access on a live child pid is safe.
        let process2 = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(0x001f0fff, 0, member.id())
        };
        assert!(!process2.is_null(), "member process reopens");
        // SAFETY: assigning a valid child handle to a valid job is safe; nesting
        // is permitted, so a process already in job A can join job B.
        let second = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job_b.handle, process2)
        };
        // SAFETY: CloseHandle on the valid handle OpenProcess returned.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(process2) };
        assert_ne!(second, 0, "member assigns to job B: nesting is permitted on this OS");

        // A second child assigned to job A only. This is the containment
        // boundary the fence backend depends on: terminating the inner job must
        // not disturb a member that is not in it.
        // SAFETY: OpenProcess with full access on a live child pid is safe.
        let process3 = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(0x001f0fff, 0, outer_only.id())
        };
        assert!(!process3.is_null(), "outer-only process opens");
        // SAFETY: assigning a valid child handle to a valid job is safe.
        let third = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(job_a.handle, process3)
        };
        // SAFETY: CloseHandle on the valid handle OpenProcess returned.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(process3) };
        assert_ne!(third, 0, "outer-only assigns to job A");

        // Terminating the inner job kills its members.
        job_b.terminate().expect("job B terminates");

        // The member (in both jobs) must die with job B.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match member.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = member.kill();
                        let _ = outer_only.kill();
                        panic!("member survived inner-job termination");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    let _ = member.kill();
                    let _ = outer_only.kill();
                    panic!("member wait failed: {err}");
                }
            }
        }

        // The job-A-only member must still be alive: the inner job's termination
        // must not disturb a member it does not own.
        match outer_only.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => {
                let _ = outer_only.kill();
                panic!("job-A-only member was disturbed by inner-job termination");
            }
            Err(err) => {
                let _ = outer_only.kill();
                panic!("outer-only wait failed: {err}");
            }
        }
        let _ = outer_only.kill();
    }
}

// The `LockFileEx` byte-range regression guard now lives in `crate::flock`
// (`flock::tests`), derived from the fs2 lock production actually uses rather
// than a hand-rolled `LockFileEx` call. See the "Win32 parameter traps" note in
// this module's doc for why a raw probe here was the wrong shape.