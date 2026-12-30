//! Narrow Windows-native process primitives built on job objects.
//!
//! This is the single `unsafe` boundary in `fabro-proc` for Windows process
//! ownership. It exists so the lock-holder stop path and (later) the sandbox
//! fence can own a whole process *tree* with kernel-enforced semantics instead
//! of shell-outs to `tasklist`/`taskkill`.
//!
//! Behaviour contract (mirrors `ledger/job-object-contract.md`):
//!
//! 1. **One job per owned tree.** [`Job::assign_self`] puts a worker in the job;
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

pub(crate) mod capture;
mod daemon_stop;
pub mod detached;
mod listener;
pub use daemon_stop::{ServerShutdown, terminate_process_with_identity};
pub use listener::process_owns_ipv4_listener;

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
    FILETIME, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation, OpenJobObjectW,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, GetProcessTimes, OpenEventW, OpenProcess,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SetEvent,
    WaitForSingleObject,
};

/// `JOB_OBJECT_TERMINATE`: the job-object right to terminate the job's
/// processes. Value `0x0008`. The cross-process stop path opens the holder's job
/// with only this right; see [`Job::open_named`]. windows-sys exposes this
/// constant under `Win32_System_SystemServices` (not `JobObjects`), a feature
/// this crate does not enable, so the value is defined here.
const JOB_OBJECT_TERMINATE: u32 = 0x0008;
const JOB_OBJECT_QUERY: u32 = 0x0004;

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

// SAFETY: Job owns a non-inheritable kernel handle. Moving its sole owner
// between threads preserves the handle's lifetime and exclusive close.
unsafe impl Send for Job {}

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
        let wide = wide_name(name);
        // SAFETY: CreateJobObjectW with a valid wide name and null security
        // attributes creates a named job object; the only failure mode is a
        // null handle.
        let handle = unsafe { CreateJobObjectW(ptr::null(), wide.as_ptr()) };
        if handle.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        // SAFETY: Read the status immediately after CreateJobObjectW. A
        // successful open of an existing name still sets ERROR_ALREADY_EXISTS.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: Close only the reference this call just acquired.
            unsafe { CloseHandle(handle) };
            return Err(io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32));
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
        Self::open_with_access(name, JOB_OBJECT_TERMINATE)
    }

    fn open_with_access(name: &str, access: u32) -> io::Result<Self> {
        let wide = wide_name(name);
        // SAFETY: OpenJobObjectW takes a NUL-terminated name and an access
        // mask, returning null on failure.
        let handle = unsafe { OpenJobObjectW(access, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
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

    fn contains(&self, process: &impl AsRawHandle) -> io::Result<bool> {
        let mut member = 0;
        // SAFETY: Both handles are valid and carry query access. The result
        // pointer references writable storage for the membership flag.
        if unsafe { IsProcessInJob(process.as_raw_handle(), self.handle, &raw mut member) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(member != 0)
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

    /// Capture wait handles before termination. Job accounting can reach
    /// zero before the last process handle signals. Only the job is ever
    /// terminated, and membership is verified on each opened wait handle.
    fn member_handles(&self) -> io::Result<Vec<OwnedHandle>> {
        use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicProcessIdList,
            QueryInformationJobObject,
        };

        const HEADER: usize = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let mut capacity = 16;
        loop {
            let mut buffer = vec![0usize; HEADER / size_of::<usize>() + capacity];
            let bytes = u32::try_from(size_of_val(buffer.as_slice()))
                .map_err(|_| io::Error::other("job member list too large"))?;
            let list = buffer.as_mut_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: the usize buffer is aligned for the header and its
            // pointer-sized array. The byte count includes both.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    bytes,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) && capacity < 1 << 20 {
                    capacity *= 2;
                    continue;
                }
                return Err(error);
            }
            // SAFETY: the successful query initialized the fixed header.
            let count = unsafe { (*list).NumberOfProcessIdsInList } as usize;
            let ids = buffer[HEADER / size_of::<usize>()..].get(..count)
                .ok_or_else(|| io::Error::other("invalid job member count"))?;
            let mut members = Vec::with_capacity(count);
            for &id in ids {
                let pid = u32::try_from(id).map_err(|_| io::Error::other("invalid process id"))?;
                let process = match open_identity_process(pid, 0) {
                    Ok(handle) => handle,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if self.contains(&process)? {
                    members.push(process);
                }
            }
            return Ok(members);
        }
    }

    pub(crate) async fn terminate_and_wait(&mut self) -> io::Result<()> {
        let members = self.member_handles();
        // Failing to open a wait handle must not prevent the job kill.
        self.terminate()?;
        let mut members = members?;
        loop {
            while let Some(process) = members.last() {
                if is_unsignaled(process)? {
                    break;
                }
                members.pop();
            }
            if members.is_empty() && self.is_empty()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// TerminateJobObject initiates termination. Waiting for the leader
    /// alone cannot establish that its descendants have exited.
    fn is_empty(&self) -> io::Result<bool> {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };

        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: This job owns a query-capable handle. The output structure
        // and its size match the requested accounting information class.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_error("QueryInformationJobObject"));
        }
        Ok(info.ActiveProcesses == 0)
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

fn wide_name(name: &str) -> Vec<u16> {
    std::ffi::OsStr::new(name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// A reference to the exact child the server launched. The process handle
/// pins its identity across PID reuse. The worker owns the job handle, so a
/// retained server reference does not prevent kill-on-close on worker death.
#[derive(Debug)]
pub struct WorkerProcess {
    process: OwnedHandle,
    signals: WorkerSignalNames,
}

impl PartialEq for WorkerProcess {
    fn eq(&self, other: &Self) -> bool {
        self.process.as_raw_handle() == other.process.as_raw_handle()
    }
}

impl Eq for WorkerProcess {}

impl WorkerProcess {
    /// Capture the child identity and derive the same job name as its lock.
    pub async fn new(child: &tokio::process::Child, lock_path: &Path) -> io::Result<Self> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("worker has no process ID"))?;
        let signals = WorkerSignalNames::new(lock_path, pid).await?;
        let raw = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("worker has no process handle"))?;
        // SAFETY: The pseudo-handle is valid in the calling process.
        let current = unsafe { GetCurrentProcess() };
        let mut handle = ptr::null_mut();
        // SAFETY: The borrowed child keeps its process handle valid. The
        // output points to writable storage for a new, non-inheritable handle.
        if unsafe {
            DuplicateHandle(
                current,
                raw,
                current,
                &raw mut handle,
                PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                0,
            )
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DuplicateHandle returned a new handle owned by this call.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(Self { process, signals })
    }

    /// The exact child is still running. Probe errors are reported separately.
    pub fn is_alive(&self) -> io::Result<bool> {
        is_unsignaled(&self.process)
    }

    /// The child holds its job and has published its native control events.
    pub fn is_ready(&self) -> io::Result<bool> {
        if !self.is_alive()? || self.open_job()?.is_none() {
            return Ok(false);
        }
        match self.signals.open(WorkerSignal::Stop) {
            Ok(_) => self.is_alive(),
            Err(err) if missing_object(&err) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Signal cooperative cancellation to this worker.
    pub fn request_stop(&self) -> io::Result<()> {
        match self.signals.send(WorkerSignal::Stop) {
            Err(err) if missing_object(&err) && !self.is_alive()? => Ok(()),
            result => result,
        }
    }

    /// Terminate the named job only when it contains our original child.
    pub fn force_stop(&self) -> io::Result<()> {
        if !self.is_alive()? {
            return Ok(());
        }
        if let Some(job) = self.open_job()? {
            return job.terminate();
        }
        if self.is_alive()? {
            return Err(io::Error::other("live worker has no matching job"));
        }
        Ok(())
    }

    fn open_job(&self) -> io::Result<Option<Job>> {
        let job = match Job::open_with_access(
            &self.signals.job_name,
            JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE,
        ) {
            Ok(job) => job,
            Err(err) if missing_object(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(job.contains(&self.process)?.then_some(job))
    }
}

/// The local controls delivered to a Windows worker.
#[derive(Clone, Copy, Debug)]
pub enum WorkerSignal {
    Stop,
    Pause,
    Unpause,
}

/// Addresses the control events of one worker for one run.
#[derive(Debug)]
pub struct WorkerSignalNames {
    job_name: String,
    pid: u32,
}

impl WorkerSignalNames {
    /// Use the canonical lock directory and the worker's process ID.
    pub async fn new(lock_path: &Path, pid: u32) -> io::Result<Self> {
        let job_name = crate::process_lock::lock_job_name(lock_path).await?;
        Ok(Self { job_name, pid })
    }

    fn event_name(&self, signal: WorkerSignal) -> Vec<u16> {
        let suffix = match signal {
            WorkerSignal::Stop => "stop",
            WorkerSignal::Pause => "pause",
            WorkerSignal::Unpause => "unpause",
        };
        wide_name(&format!("{}-{}-{suffix}", self.job_name, self.pid))
    }

    fn open(&self, signal: WorkerSignal) -> io::Result<OwnedHandle> {
        let name = self.event_name(signal);
        // SAFETY: The name is NUL-terminated. Request only signaling access.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenEventW returned a new handle owned by this call.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// Submit an out-of-band control. Application is acknowledged by the
    /// ordinary run lifecycle, as with Unix signals.
    pub fn send(&self, signal: WorkerSignal) -> io::Result<()> {
        let event = self.open(signal)?;
        // SAFETY: The event handle carries EVENT_MODIFY_STATE and is live.
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Auto-reset events owned by the worker. Publishing stop last establishes
/// readiness. The worker polls without blocking a Tokio thread or leaving a
/// blocking wait behind when the worker finishes.
pub struct WorkerSignals {
    stop: OwnedHandle,
    pause: OwnedHandle,
    unpause: OwnedHandle,
}

impl WorkerSignals {
    /// Publish all three events for the current process.
    pub async fn create(lock_path: &Path) -> io::Result<Self> {
        let names = WorkerSignalNames::new(lock_path, std::process::id()).await?;
        let pause = create_event(&names.event_name(WorkerSignal::Pause))?;
        let unpause = create_event(&names.event_name(WorkerSignal::Unpause))?;
        let stop = create_event(&names.event_name(WorkerSignal::Stop))?;
        Ok(Self {
            stop,
            pause,
            unpause,
        })
    }

    /// Wait asynchronously for the next pending control.
    pub async fn recv(&self) -> io::Result<WorkerSignal> {
        loop {
            for (event, signal) in [
                (&self.stop, WorkerSignal::Stop),
                (&self.pause, WorkerSignal::Pause),
                (&self.unpause, WorkerSignal::Unpause),
            ] {
                if !is_unsignaled(event)? {
                    return Ok(signal);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn create_event(name: &[u16]) -> io::Result<OwnedHandle> {
    // SAFETY: The name is NUL-terminated. Null security attributes give the
    // non-inheritable handle the caller's default DACL.
    let handle = unsafe { CreateEventW(ptr::null(), 0, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Capture the creation status before doing any other Win32 work.
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: CreateEventW returned a new handle owned by this call.
    let event = unsafe { OwnedHandle::from_raw_handle(handle) };
    if exists {
        return Err(io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32));
    }
    Ok(event)
}

fn is_unsignaled(handle: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: Callers supply a live handle with wait access.
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Return a live Windows process's creation time as a FILETIME value.
///
/// Use it with the PID to validate a previously published process identity.
/// An exited or inaccessible process cannot confirm a publication.
pub fn process_creation_identity(pid: u32) -> io::Result<u64> {
    let process = open_identity_process(pid, 0)?;
    let identity = creation_identity_from_handle(&process)?;
    if !is_unsignaled(&process)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "process has exited"));
    }
    Ok(identity)
}

fn open_identity_process(pid: u32, additional_access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: OpenProcess accepts the supplied PID and access mask. The
    // returned handle is non-inheritable and null on failure.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | additional_access,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Err(io::Error::new(io::ErrorKind::NotFound, err));
        }
        return Err(err);
    }
    // SAFETY: OpenProcess returned a new handle owned by this call.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn creation_identity_from_handle(process: &OwnedHandle) -> io::Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: The process handle has query access, and each FILETIME output
    // points to separate writable storage.
    if unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub(crate) fn missing_object(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
}

pub(crate) fn lock_violation(err: &io::Error) -> bool {
    err.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32)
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

/// A process object stays openable after exit while another handle exists.
/// Only a signaled object or a nonexistent PID establishes that it is gone.
/// Treat an inaccessible process as live so a failed probe cannot certify cleanup.
pub(crate) fn process_live(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

    // SAFETY: Request only wait access and keep the handle private to this call.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // SAFETY: Read the failure code immediately after OpenProcess.
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    // SAFETY: The process handle remains valid throughout the nonblocking wait.
    let state = unsafe { WaitForSingleObject(handle, 0) };
    // SAFETY: This is the only owner of the handle returned by OpenProcess.
    unsafe { CloseHandle(handle) };
    state != WAIT_OBJECT_0
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the probe spawns a synchronous child process and polls it with \
              std::thread::sleep; it is deliberately not a Tokio path"
)]
mod tests {
    use std::os::windows::io::AsRawHandle as _;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::Job;

    #[test]
    fn process_creation_identity_rejects_an_exited_process_with_an_open_handle() {
        let missing = super::process_creation_identity(0).expect_err("PID zero is not a process");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        let mut child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn a live process");
        let pid = child.id();
        let identity = super::process_creation_identity(pid).expect("read the live identity");
        assert_ne!(identity, 0);
        assert_eq!(super::process_creation_identity(pid).expect("identity is stable"), identity);
        child.kill().expect("kill the process");
        child.wait().expect("reap the process");
        let err = super::process_creation_identity(pid).expect_err("exited process is stale");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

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
        let job_a = Job::new().expect("job A creates");
        let job_b = Job::new().expect("job B creates");
        job_a.set_kill_on_close().expect("job A has failure cleanup");
        let mut member = spawn_member(&job_a).expect("member assigns to job A");
        let mut outer_only = spawn_member(&job_a).expect("outer-only assigns to job A");

        // Both fixtures are single processes. There is no spawned shell
        // child that can race its parent's move into the inner job.
        // SAFETY: The Child and Job still own their valid handles.
        if unsafe { super::AssignProcessToJobObject(job_b.handle, member.as_raw_handle()) } == 0 {
            panic!("member failed to join job B: {}", std::io::Error::last_os_error());
        }
        assert!(job_a.contains(&member).expect("member's outer membership"));
        assert!(job_b.contains(&member).expect("member's inner membership"));
        assert!(job_a.contains(&outer_only).expect("sibling's outer membership"));
        assert!(!job_b.contains(&outer_only).expect("sibling's inner membership"));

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
        job_a.terminate().expect("terminate the outer-only fixture");
        outer_only.wait().expect("reap the outer-only fixture");
    }

    #[tokio::test]
    async fn termination_waits_for_more_members_than_the_initial_buffer() -> std::io::Result<()> {
        let mut job = Job::new()?;
        job.set_kill_on_close()?;
        let mut members = Vec::new();
        for _ in 0..17 {
            members.push(spawn_member(&job)?);
        }
        assert_eq!(job.member_handles()?.len(), members.len());
        tokio::time::timeout(Duration::from_secs(2), job.terminate_and_wait())
            .await
            .expect("job cleanup is bounded")?;
        for child in &mut members {
            assert!(child.try_wait()?.is_some(), "job member still running");
        }
        Ok(())
    }

    fn spawn_member(job: &Job) -> std::io::Result<std::process::Child> {
        let mut child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()?;
        // SAFETY: The Child and Job still own their valid handles.
        if unsafe { super::AssignProcessToJobObject(job.handle, child.as_raw_handle()) } == 0 {
            let err = std::io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(child)
    }
}

// The `LockFileEx` byte-range regression guard now lives in `crate::flock`
// (`flock::tests`), derived from the fs2 lock production actually uses rather
// than a hand-rolled `LockFileEx` call. See the "Win32 parameter traps" note in
// this module's doc for why a raw probe here was the wrong shape.
