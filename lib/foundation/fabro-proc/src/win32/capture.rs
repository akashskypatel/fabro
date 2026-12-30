//! Start finite capture commands inside an unnamed, kill-on-close job.
//! JOB_LIST assigns the process before user code runs, including when the
//! caller is inside an enclosing job. Launch failure leaves no running child.
//! A private suspended process holds the inheritable stdio handles. This
//! prevents concurrent launches in Fabro from inheriting capture pipe writers.

use std::cmp::Ordering;
use std::env;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use std::time::Duration;

use tokio::process::{ChildStderr, ChildStdout};
use tokio::time;
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_LESS_THAN, CompareStringOrdinal};
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Environment::{FreeEnvironmentStringsW, GetEnvironmentStringsW};
use windows_sys::Win32::System::JobObjects::{
    IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::Job;

/// Preparation for Windows capture. Arguments are passed literally to a
/// native executable. The child inherits redirected stdin by default. Use
/// [Self::stdin_null] for noninteractive commands with attached console stdin.
pub struct CaptureCommand {
    command: Command,
    null_stdin: bool,
}

impl CaptureCommand {
    #[expect(
        clippy::disallowed_methods,
        reason = "Command stores launch inputs only"
    )]
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            command: Command::new(program),
            null_stdin: false,
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.command.arg(arg);
        self
    }

    pub fn args(&mut self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> &mut Self {
        self.command.args(args);
        self
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.command.env(key, value);
        self
    }

    pub fn envs<K, V>(&mut self, vars: impl IntoIterator<Item = (K, V)>) -> &mut Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.command.envs(vars);
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.command.env_remove(key);
        self
    }

    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.command.current_dir(dir);
        self
    }

    pub fn stdin_null(&mut self) -> &mut Self {
        self.null_stdin = true;
        self
    }
}

pub(crate) struct Child {
    process: OwnedHandle,
    pub(crate) id: u32,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
}

impl Child {
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        // A zero-duration handle wait keeps this future cancellable and owns
        // no background waiter. Once signaled, even exit code STILL_ACTIVE is
        // a final exit code.
        loop {
            // SAFETY: The process handle is live for the duration of the call.
            match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT => time::sleep(Duration::from_millis(10)).await,
                _ => return Err(io::Error::last_os_error()),
            }
        }
        let mut code = 0;
        // SAFETY: The process handle is live and code is a writable DWORD.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ExitStatus::from_raw(code))
    }
}

pub(crate) fn spawn(input: &CaptureCommand) -> io::Result<(Child, Job)> {
    spawn_with_repository(input, HandleRepository::new)
}

#[expect(
    clippy::disallowed_methods,
    reason = "Read a standard handle and open the Windows NUL device without an async operation"
)]
fn spawn_with_repository(
    input: &CaptureCommand,
    create_repository: impl FnOnce() -> io::Result<HandleRepository>,
) -> io::Result<(Child, Job)> {
    let job = Job::new()?;
    job.set_kill_on_close()?;
    let command = &input.command;
    let environment = environment_block(command)?;
    let program = resolve_program(command, &environment)?;
    let mut command_line = Vec::new();
    push_argument(&mut command_line, program.as_os_str())?;
    for arg in command.get_args() {
        command_line.push(u16::from(b' '));
        push_argument(&mut command_line, arg)?;
    }
    command_line.push(0);
    let program = terminated_wide(program.as_os_str())?;
    let cwd = match command.get_current_dir() {
        Some(dir) => terminated_wide(dir.as_os_str())?,
        None => terminated_wide(env::current_dir()?.as_os_str())?,
    };

    let stdin = io::stdin();
    let stdin_handle = stdin.as_raw_handle();
    let input_file =
        if input.null_stdin || stdin_handle.is_null() || stdin_handle == INVALID_HANDLE_VALUE {
            Some(File::open("NUL")?)
        } else {
            let mut mode = 0;
            // SAFETY: stdin_handle is the current standard input handle and
            // mode is a writable DWORD. Non-console handles return failure.
            if unsafe { GetConsoleMode(stdin_handle, &raw mut mode) } != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Windows capture requires redirected stdin or stdin_null",
                ));
            }
            None
        };
    let (stdout_read, stdout_write) = io::pipe()?;
    let (stderr_read, stderr_write) = io::pipe()?;
    let stdout_read = ChildStdout::from_std(std::process::ChildStdout::from(OwnedHandle::from(
        stdout_read,
    )))?;
    let stderr_read = ChildStderr::from_std(std::process::ChildStderr::from(OwnedHandle::from(
        stderr_read,
    )))?;
    let repository = create_repository()?;
    let streams = repository.copy_streams([
        input_file
            .as_ref()
            .map_or(stdin_handle, AsRawHandle::as_raw_handle),
        stdout_write.as_raw_handle(),
        stderr_write.as_raw_handle(),
    ])?;
    let jobs = [job.handle];
    let parent = [repository.process.as_raw_handle()];
    let mut attributes = Attributes::new(3)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &streams)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, &parent)?;
    let mut startup = attributes.startup_info();
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = streams;
    let mut process = PROCESS_INFORMATION::default();

    // SAFETY: The command line is writable, both string inputs are terminated
    // and environment is double terminated. The initialized attribute list,
    // its handle arrays, and every referenced handle stay live through this call.
    // STARTUPINFOEXW begins with STARTUPINFOW and process is writable.
    let created = unsafe {
        CreateProcessW(
            program.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.block.as_ptr().cast(),
            cwd.as_ptr(),
            &raw const startup.StartupInfo,
            &raw mut process,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful CreateProcessW transfers one owned handle per field.
    let thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
    // SAFETY: This process handle is distinct from the thread handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    // Verify both jobs before allowing the command to run. If this check
    // fails, the capture job or the repository job still owns the child.
    let membership = verify_membership(&handle, &job, &repository.job);
    if let Err(error) = membership {
        terminate_suspended(&handle);
        return Err(error);
    }
    drop(attributes);
    drop((repository, stdout_write, stderr_write));
    // SAFETY: This is the live primary thread created with CREATE_SUSPENDED.
    let previous_suspend_count = unsafe { ResumeThread(thread.as_raw_handle()) };
    if previous_suspend_count != 1 {
        let error = if previous_suspend_count == u32::MAX {
            io::Error::last_os_error()
        } else {
            io::Error::other("unexpected Windows capture thread suspend count")
        };
        terminate_suspended(&handle);
        return Err(error);
    }
    Ok((
        Child {
            process: handle,
            id: process.dwProcessId,
            stdout: Some(stdout_read),
            stderr: Some(stderr_read),
        },
        job,
    ))
}

fn verify_membership(process: &OwnedHandle, capture: &Job, repository: &Job) -> io::Result<()> {
    if !job_contains(capture, process)? || job_contains(repository, process)? {
        return Err(io::Error::other(
            "Windows capture job membership differs from launch contract",
        ));
    }
    Ok(())
}

pub(crate) fn terminate_suspended(handle: &OwnedHandle) {
    // SAFETY: The owned handle identifies only the newly created process.
    if unsafe { TerminateProcess(handle.as_raw_handle(), 1) } == 0 {
        let error = io::Error::last_os_error();
        tracing::warn!(error_kind = ?error.kind(), "Windows capture startup cleanup failed");
    }
}

pub(crate) fn job_contains(job: &Job, process: &OwnedHandle) -> io::Result<bool> {
    let mut member = 0;
    // SAFETY: Both handles are live and member is a writable BOOL.
    if unsafe { IsProcessInJob(process.as_raw_handle(), job.handle, &raw mut member) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(member != 0)
}

pub(crate) struct HandleRepository {
    pub(crate) job: Job,
    process: OwnedHandle,
}

impl HandleRepository {
    pub(crate) fn new() -> io::Result<Self> {
        let job = Job::new()?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        // SAFETY: The job is live and the sized buffer matches the info class.
        if unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(size_of_val(&limits)).expect("Windows job limit structure size"),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Use our own image and never resume it. No arguments, caller stdio
        // handles, or environment are sent to this process.
        let executable = env::current_exe()?;
        let program = terminated_wide(executable.as_os_str())?;
        let directory = executable
            .parent()
            .ok_or_else(|| io::Error::other("missing executable directory"))?;
        let directory = terminated_wide(directory.as_os_str())?;
        let environment = [0u16; 2];
        let jobs = [job.handle];
        let mut attributes = Attributes::new(1)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
        let startup = attributes.startup_info();
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: The paths and environment are terminated, the initialized
        // list and its job handle are live, and process is writable.
        if unsafe {
            CreateProcessW(
                program.as_ptr(),
                null_mut(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW
                    | CREATE_SUSPENDED
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                directory.as_ptr(),
                &raw const startup.StartupInfo,
                &raw mut process,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateProcessW returned owned handles. The thread handle
        // is closed without ever allowing the thread to run.
        drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
        // SAFETY: The process handle differs from the thread handle above.
        let process = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
        Ok(Self { job, process })
    }

    pub(crate) fn process_handle(&self) -> HANDLE {
        self.process.as_raw_handle()
    }

    pub(crate) fn copy_streams(&self, sources: [HANDLE; 3]) -> io::Result<[HANDLE; 3]> {
        let mut inherited = [null_mut(); 3];
        for (source, target) in sources.into_iter().zip(&mut inherited) {
            duplicate_inheritable(source, self.process.as_raw_handle(), target)?;
        }
        // These are remote handle values. The repository job shuts down the
        // process and closes them all on drop, including on partial failure.
        Ok(inherited)
    }
}

fn duplicate_inheritable(
    handle: HANDLE,
    target_process: HANDLE,
    target: &mut HANDLE,
) -> io::Result<()> {
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
    let current = unsafe { GetCurrentProcess() };
    // SAFETY: The caller holds the source and target process handles and
    // target is writable.
    if unsafe {
        DuplicateHandle(
            current,
            handle,
            target_process,
            target,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) struct Attributes(Vec<usize>);

impl Attributes {
    pub(crate) fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: Null queries the required size and bytes is writable.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &raw mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        // SAFETY: The vector reserves at least bytes with pointer alignment.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &raw mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(storage))
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    pub(crate) fn startup_info(&mut self) -> STARTUPINFOEXW {
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>())
            .expect("Windows extended startup structure size");
        startup.lpAttributeList = self.as_ptr();
        startup
    }

    pub(crate) fn set(&mut self, attribute: u32, handles: &[HANDLE]) -> io::Result<()> {
        // SAFETY: The caller reserved a slot for this handle attribute and
        // keeps the backing slice alive until the list is deleted.
        if unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                handles.as_ptr().cast::<c_void>(),
                size_of_val(handles),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: This list was initialized and is deleted once before its
        // backing memory is freed.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "Read the Windows system directory for executable lookup"
)]
pub(crate) fn resolve_program(command: &Command, environment: &Environment) -> io::Result<PathBuf> {
    let mut name = PathBuf::from(command.get_program());
    if name.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty executable name",
        ));
    }
    match name.extension() {
        None => {
            name.set_extension("exe");
        }
        Some(ext) if ext.eq_ignore_ascii_case("exe") => {}
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows capture requires a native executable",
            ));
        }
    }
    if name.file_name() != Some(name.as_os_str()) {
        return std::path::absolute(name);
    }
    let executable = env::current_exe()?;
    let system_root = env::var_os("SystemRoot").map(PathBuf::from);
    let path_dirs = || environment.path.iter().flat_map(env::split_paths);
    let search = environment
        .path_is_explicit
        .then(path_dirs)
        .into_iter()
        .flatten()
        .chain(executable.parent().map(Path::to_path_buf))
        .chain(system_root.as_ref().map(|root| root.join("System32")))
        .chain(system_root)
        .chain(
            (!environment.path_is_explicit)
                .then(path_dirs)
                .into_iter()
                .flatten(),
        );
    for dir in search {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Windows executable not found",
    ))
}

pub(crate) struct Environment {
    pub(crate) block: Vec<u16>,
    path: Option<OsString>,
    path_is_explicit: bool,
}

struct InheritedEnvironment(*mut u16);

impl InheritedEnvironment {
    fn entries(&self) -> impl Iterator<Item = &[u16]> {
        let mut start = self.0.cast_const();
        std::iter::from_fn(move || {
            // SAFETY: The owned Windows environment block is double-NUL
            // terminated. We skip exactly one terminator after each entry.
            unsafe {
                if *start == 0 {
                    return None;
                }
                let mut len = 0;
                while *start.add(len) != 0 {
                    len += 1;
                }
                let entry = std::slice::from_raw_parts(start, len);
                start = start.add(len + 1);
                Some(entry)
            }
        })
    }
}

impl Drop for InheritedEnvironment {
    fn drop(&mut self) {
        // SAFETY: The pointer was returned by GetEnvironmentStringsW and
        // this owner frees it exactly once.
        unsafe { FreeEnvironmentStringsW(self.0) };
    }
}

fn compare_key(a: &[u16], b: &[u16]) -> Ordering {
    let a_len = i32::try_from(a.len()).expect("validated Windows environment key length");
    let b_len = i32::try_from(b.len()).expect("validated Windows environment key length");
    // SAFETY: Both pointers have the stated lengths. Windows environment
    // variable names and the explicit names validated below fit in i32.
    match unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) } {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        _ => Ordering::Greater,
    }
}

pub(crate) fn environment_block(command: &Command) -> io::Result<Environment> {
    const EQUALS: u16 = b'=' as u16;
    const PATH: &[u16] = &[b'P' as u16, b'A' as u16, b'T' as u16, b'H' as u16];
    // SAFETY: This API returns a private snapshot of the current environment.
    let inherited = unsafe { GetEnvironmentStringsW() };
    if inherited.is_null() {
        return Err(io::Error::last_os_error());
    }
    let inherited = InheritedEnvironment(inherited);
    let mut vars = inherited
        .entries()
        .filter_map(|entry| {
            // The first '=' may be the hidden drive name prefix (e.g. '=C:').
            let split = entry.iter().skip(1).position(|&unit| unit == EQUALS)? + 1;
            Some((entry[..split].to_vec(), entry[split + 1..].to_vec()))
        })
        .collect::<Vec<_>>();
    vars.sort_by(|(a, _), (b, _)| compare_key(a, b));
    let mut path_is_explicit = false;
    for (key, value) in command.get_envs() {
        let key = wide(key)?;
        if key.is_empty() || key.len() > i32::MAX as usize || key.contains(&EQUALS) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid environment key",
            ));
        }
        path_is_explicit |= compare_key(&key, PATH) == Ordering::Equal;
        match (
            vars.binary_search_by(|(name, _)| compare_key(name, &key)),
            value,
        ) {
            (Ok(index), Some(value)) => vars[index] = (key, wide(value)?),
            (Err(index), Some(value)) => vars.insert(index, (key, wide(value)?)),
            (Ok(index), None) => {
                vars.remove(index);
            }
            (Err(_), None) => {}
        }
    }
    let mut block = Vec::new();
    let mut path = None;
    for (key, value) in vars {
        if compare_key(&key, PATH) == Ordering::Equal {
            path = Some(OsString::from_wide(&value));
        }
        block.extend(key);
        block.push(EQUALS);
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(Environment {
        block,
        path,
        path_is_explicit,
    })
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let units = value.encode_wide().collect::<Vec<_>>();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "embedded NUL in command input",
        ));
    }
    Ok(units)
}

pub(crate) fn terminated_wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units = wide(value)?;
    units.push(0);
    Ok(units)
}

pub(crate) fn push_argument(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    // Quote each CRT argument, doubling preceding backslashes when the next
    // character is a literal quote or the closing delimiter.
    line.push(QUOTE);
    let mut slashes = 0;
    for unit in wide(arg)? {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        if unit == QUOTE {
            slashes = slashes * 2 + 1;
        }
        line.extend(std::iter::repeat_n(SLASH, slashes));
        slashes = 0;
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(SLASH, slashes * 2));
    line.push(QUOTE);
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "These process fixtures exercise blocking Windows inheritance and raw streams"
)]
mod tests {
    use std::io::{Read, Write};
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;

    use tokio::{runtime::Builder, sync::oneshot, task::JoinSet, task::spawn_blocking};
    use tokio_util::sync::CancellationToken;
    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

    use super::*;
    use crate::{CapturedOutput, ProcessError, capture};

    const FIXTURE: &str = "win32::capture::tests::capture_fixture";
    const MODE: &str = "FABRO_CAPTURE_TEST_MODE";
    const ARGS: &[&str] = &[
        "space separated",
        "literal \"quote\"",
        "trailing\\",
        "with spaces\\",
        "",
    ];

    fn fixture(program: impl AsRef<OsStr>, mode: &str) -> CaptureCommand {
        let mut command = CaptureCommand::new(program);
        command
            .args(["--quiet", "--exact", FIXTURE])
            .env(MODE, mode);
        command
    }

    struct SuspendedSibling(std::process::Child);

    impl SuspendedSibling {
        fn new() -> Self {
            Self(
                Command::new(env::current_exe().unwrap())
                    .creation_flags(CREATE_SUSPENDED)
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for SuspendedSibling {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn launch_fixture_without_stdio(mode: &str, inherit: bool, flags: u32) -> (OwnedHandle, u32) {
        use windows_sys::Win32::System::Threading::STARTUPINFOW;

        let executable = env::current_exe().unwrap();
        let mut args = Vec::new();
        for arg in [
            executable.as_os_str(),
            OsStr::new("--quiet"),
            OsStr::new("--exact"),
            OsStr::new(FIXTURE),
        ] {
            if !args.is_empty() {
                args.push(u16::from(b' '));
            }
            push_argument(&mut args, arg).unwrap();
        }
        args.push(0);
        let program = terminated_wide(executable.as_os_str()).unwrap();
        let mut environment = Command::new(&executable);
        environment.env(MODE, mode);
        let environment = environment_block(&environment).unwrap();
        let startup = STARTUPINFOW {
            cb: u32::try_from(size_of::<STARTUPINFOW>()).expect("Windows startup structure size"),
            ..STARTUPINFOW::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: The path, writable arguments, and environment are
        // terminated. Both startup and process buffers have the right layout.
        let created = unsafe {
            CreateProcessW(
                program.as_ptr(),
                args.as_mut_ptr(),
                null(),
                null(),
                i32::from(inherit),
                flags | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                environment.block.as_ptr().cast(),
                null(),
                &raw const startup,
                &raw mut process,
            )
        };
        assert_ne!(created, 0, "{}", io::Error::last_os_error());
        // SAFETY: CreateProcessW returned distinct owned process/thread handles.
        let handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
        // SAFETY: The thread handle is independent of the process handle.
        drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
        (handle, process.dwProcessId)
    }

    async fn run(command: &mut CaptureCommand) -> Result<CapturedOutput, ProcessError> {
        capture(
            command,
            Some(Duration::from_secs(5)),
            &CancellationToken::new(),
            None,
        )
        .await
    }

    #[test]
    #[expect(
        clippy::exit,
        reason = "The fixture must exit the child executable with an exact status"
    )]
    fn capture_fixture() {
        let Ok(mode) = env::var(MODE) else { return };
        match mode.as_str() {
            "io" => {
                let args = env::args()
                    .skip_while(|arg| arg != "--")
                    .skip(1)
                    .collect::<Vec<_>>();
                assert_eq!(args, ARGS);
                assert_eq!(
                    env::var("FABRO_CAPTURE_TEST_OVERRIDE").as_deref(),
                    Ok("child value")
                );
                assert!(env::var_os("FABRO_CAPTURE_TEST_REMOVE").is_none());
                let mut input = String::new();
                io::stdin().read_to_string(&mut input).unwrap();
                assert_eq!(input, "");
                writeln!(io::stdout().lock(), "native stdout").unwrap();
                writeln!(io::stderr().lock(), "native stderr").unwrap();
                std::process::exit(37);
            }
            "launch-io" => {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let program = env::current_exe().unwrap();
                    let mut command = fixture(&program, "io");
                    command
                        .stdin_null()
                        .env("fabro_capture_test_override", "child value")
                        .env_remove("fabro_capture_test_remove")
                        .arg("--")
                        .args(ARGS);
                    let output = run(&mut command).await.unwrap().output;
                    assert_eq!(output.status.code(), Some(37));
                    assert!(output.stdout.ends_with(b"native stdout\n"));
                    assert!(output.stderr.ends_with(b"native stderr\n"));
                });
            }
            "inherit-stdin" => {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let mut command = fixture(env::current_exe().unwrap(), "read-stdin");
                    let output = run(&mut command).await.unwrap().output;
                    assert!(
                        output.status.success(),
                        "status {} stdout {} stderr {}",
                        output.status,
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr),
                    );
                    assert!(
                        output
                            .stdout
                            .windows(b"stdin from parent".len())
                            .any(|data| data == b"stdin from parent")
                    );
                });
            }
            "launch-path" => {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let program = "fabro-capture-path-fixture.exe";
                    assert!(run(&mut fixture(program, "streams")).await.unwrap().output.status.success());
                    let mut removed = fixture(program, "streams");
                    removed.env_remove("pAtH");
                    assert!(matches!(run(&mut removed).await, Err(ProcessError::Io(error)) if error.kind() == io::ErrorKind::NotFound));
                    let mut restricted = fixture(program, "streams");
                    restricted.env("PATH", "");
                    assert!(matches!(run(&mut restricted).await, Err(ProcessError::Io(error)) if error.kind() == io::ErrorKind::NotFound));
                });
            }
            "nested-capture" => {
                // The outer capture starts this fixture inside a non-breakaway
                // job. This sibling inherits that job but belongs to neither
                // the inner capture job nor its temporary repository job.
                let mut sibling = SuspendedSibling::new();
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let mut command = fixture(env::current_exe().unwrap(), "hold-pipes");
                    let result = capture(
                        &mut command,
                        Some(Duration::from_millis(150)),
                        &CancellationToken::new(),
                        None,
                    )
                    .await;
                    assert!(matches!(result, Err(ProcessError::TimedOut)));
                    assert!(sibling.0.try_wait().unwrap().is_none());
                });
            }
            "blanket-inheritance-control" => {
                // The negative control deliberately creates an inheritable
                // handle. Run it in a separate process so other libtest
                // cases cannot inherit the control's writer.
                Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(probe_blanket_inheritance(false));
            }
            "read-stdin" => {
                let mut input = String::new();
                io::stdin().read_to_string(&mut input).unwrap();
                assert_eq!(input, "stdin from parent");
                writeln!(io::stdout().lock(), "{input}").unwrap();
            }
            "check-drive-env" => {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let mut command = fixture(env::current_exe().unwrap(), "check-drive-env-child");
                    let output = run(&mut command).await.unwrap().output;
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                });
            }
            "check-drive-env-child" => {
                // SAFETY: This returns a snapshot owned by the caller.
                let raw = unsafe { GetEnvironmentStringsW() };
                assert!(!raw.is_null());
                let inherited = InheritedEnvironment(raw);
                let expected = "=C:=C:\\fabro-capture-fixture"
                    .encode_utf16()
                    .collect::<Vec<_>>();
                assert!(inherited.entries().any(|entry| entry == expected));
            }
            "leader" => {
                let child = Command::new(env::current_exe().unwrap())
                    .args(["--quiet", "--exact", FIXTURE])
                    .env(MODE, "hold-pipes")
                    .spawn()
                    .unwrap();
                std::fs::write("helper.pid", child.id().to_string()).unwrap();
                std::fs::write("leader.pid", std::process::id().to_string()).unwrap();
                std::process::exit(0);
            }
            "hold-pipes" => std::thread::sleep(Duration::from_secs(20)),
            "detached-leader" => {
                let (_helper, pid) = launch_fixture_without_stdio("short-helper", false, 0);
                std::fs::write("helper.pid", pid.to_string()).unwrap();
                std::process::exit(env::var("FIXTURE_EXIT").unwrap().parse().unwrap());
            }
            "short-helper" => {
                for _ in 0..100 {
                    if Path::new("release-helper").exists() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "streams" => {
                io::stdout().lock().write_all(&vec![b'o'; 100_000]).unwrap();
                io::stderr().lock().write_all(&vec![b'e'; 100_000]).unwrap();
                std::process::exit(0);
            }
            _ => panic!("unknown fixture mode"),
        }
    }

    #[tokio::test]
    async fn literal_argv_null_stdin_environment_and_exit() {
        let mut command = fixture(env::current_exe().unwrap(), "launch-io");
        command
            .env("FABRO_CAPTURE_TEST_OVERRIDE", "parent value")
            .env("FABRO_CAPTURE_TEST_REMOVE", "remove from child");
        let output = run(&mut command).await.unwrap().output;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn preserves_inherited_stdin() {
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--quiet", "--exact", FIXTURE])
            .env(MODE, "inherit-stdin")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"stdin from parent")
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn preserves_inherited_hidden_drive_environment_entries() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--quiet", "--exact", FIXTURE])
            .env(MODE, "check-drive-env")
            .env("=C:", "C:\\fabro-capture-fixture")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[tokio::test]
    async fn explicit_path_controls_executable_lookup() {
        let dir = tempfile::Builder::new()
            .prefix("fabro capture ")
            .tempdir()
            .unwrap();
        let copy = dir.path().join("fabro-capture-path-fixture.exe");
        std::fs::copy(env::current_exe().unwrap(), &copy).unwrap();
        let mut command = fixture(copy.file_name().unwrap(), "streams");
        command.env("pAtH", env::join_paths([dir.path()]).unwrap());
        assert!(run(&mut command).await.unwrap().output.status.success());

        let mut outer = fixture(env::current_exe().unwrap(), "launch-path");
        outer.env("PATH", env::join_paths([dir.path()]).unwrap());
        assert!(run(&mut outer).await.unwrap().output.status.success());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_capture_limits_inheritance_and_drains_both_streams() {
        let mut tasks = JoinSet::new();
        let program = env::current_exe().unwrap();
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let mut slow = fixture(&program, "hold-pipes");
        let slow =
            tokio::spawn(async move { capture(&mut slow, None, &worker_cancel, None).await });
        for _ in 0..16 {
            let mut command = fixture(&program, "streams");
            tasks.spawn(async move {
                let captured = capture(
                    &mut command,
                    Some(Duration::from_secs(5)),
                    &CancellationToken::new(),
                    Some(4096),
                )
                .await
                .unwrap();
                assert!(captured.output.status.success());
                assert_eq!(captured.output.stdout.len(), 4096);
                assert_eq!(captured.output.stderr, [b'e'; 4096]);
                assert!(captured.stdout_truncated && captured.stderr_truncated);
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        assert!(!slow.is_finished());
        cancel.cancel();
        assert!(matches!(slow.await.unwrap(), Err(ProcessError::Cancelled)));
    }

    #[tokio::test]
    async fn repository_prevents_blanket_inheritance_from_pinning_pipes() {
        probe_blanket_inheritance(true).await;
        let mut command = fixture(env::current_exe().unwrap(), "blanket-inheritance-control");
        let output = run(&mut command).await.unwrap().output;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    async fn probe_blanket_inheritance(isolate: bool) {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut repository_process = None;
        let mut local_duplicate = null_mut();
        let repository = if isolate {
            let repository = HandleRepository::new().unwrap();
            repository
                .copy_streams([writer.as_raw_handle(); 3])
                .unwrap();
            repository_process = Some(repository.process.try_clone().unwrap());
            Some(repository)
        } else {
            // SAFETY: This pseudo-handle is valid in the caller.
            let current = unsafe { GetCurrentProcess() };
            duplicate_inheritable(writer.as_raw_handle(), current, &mut local_duplicate).unwrap();
            None
        };
        // Request documented blanket inheritance directly from CreateProcessW.
        // Suspension rules out user code, startup time and real writes.
        let (unrelated, _) = launch_fixture_without_stdio("unused", true, CREATE_SUSPENDED);
        drop((writer, repository));
        if !local_duplicate.is_null() {
            // SAFETY: This successful duplication targeted the caller,
            // so local_duplicate is valid and has one owner here.
            drop(unsafe { OwnedHandle::from_raw_handle(local_duplicate) });
        }

        let (ready, started) = oneshot::channel();
        let mut read = spawn_blocking(move || {
            let _ = ready.send(());
            reader.read(&mut [0])
        });
        let _ = started.await;
        let before_exit = time::timeout(Duration::from_millis(250), &mut read).await;
        // SAFETY: Each call observes or stops this exact suspended process.
        let state = unsafe { WaitForSingleObject(unrelated.as_raw_handle(), 0) };
        terminate_suspended(&unrelated);
        // SAFETY: The same process handle remains live through the bounded wait.
        let stopped = unsafe { WaitForSingleObject(unrelated.as_raw_handle(), 2000) };
        assert_eq!(state, WAIT_TIMEOUT);
        assert_eq!(stopped, WAIT_OBJECT_0);
        if let Some(process) = repository_process {
            assert_eq!(before_exit.unwrap().unwrap().unwrap(), 0);
            // SAFETY: The wait observes the exact repository process via
            // a retained handle.
            assert_eq!(
                unsafe { WaitForSingleObject(process.as_raw_handle(), 2000) },
                WAIT_OBJECT_0
            );
        } else {
            assert!(
                before_exit.is_err(),
                "unrelated child should pin the writer"
            );
            assert_eq!(
                time::timeout(Duration::from_secs(2), read)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                0
            );
        }
    }

    #[tokio::test]
    async fn normal_and_nonzero_exit_release_job_after_eof() {
        for code in [0, 17] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = fixture(env::current_exe().unwrap(), "detached-leader");
            command
                .current_dir(dir.path())
                .env("FIXTURE_EXIT", code.to_string());
            let output = run(&mut command).await.unwrap().output;
            assert_eq!(output.status.code(), Some(code));
            let helper = std::fs::read_to_string(dir.path().join("helper.pid"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(crate::process_running_strict(helper));
            std::fs::write(dir.path().join("release-helper"), "").unwrap();
            time::timeout(Duration::from_secs(3), async {
                while crate::process_running_strict(helper) {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn partial_repository_setup_failure_closes_the_helper() {
        let repository = HandleRepository::new().unwrap();
        let helper = repository.process.try_clone().unwrap();
        let (mut reader, writer) = io::pipe().unwrap();
        let result =
            repository.copy_streams([writer.as_raw_handle(), null_mut(), writer.as_raw_handle()]);
        assert!(result.is_err());
        drop((repository, writer));
        // SAFETY: The retained process handle keeps the helper identity stable.
        assert_eq!(
            unsafe { WaitForSingleObject(helper.as_raw_handle(), 2000) },
            WAIT_OBJECT_0
        );
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    #[tokio::test]
    async fn failed_launch_reports_os_error_without_command_input() {
        use std::error::Error;

        let dir = tempfile::tempdir().unwrap();
        let mut command = CaptureCommand::new(dir.path().join("not-a-real-program.exe"));
        command
            .stdin_null()
            .arg("synthetic-secret-argument")
            .env("FIXTURE_TOKEN", "synthetic-secret-variable");
        let mut helper = None;
        let failure = spawn_with_repository(&command, || {
            let repository = HandleRepository::new()?;
            helper = Some(repository.process.try_clone()?);
            Ok(repository)
        })
        .err()
        .map(ProcessError::from)
        .unwrap();
        let helper = helper.unwrap();
        // SAFETY: The retained process handle identifies the exact repository
        // used for the failed CreateProcessW.
        assert_eq!(
            unsafe { WaitForSingleObject(helper.as_raw_handle(), 2000) },
            WAIT_OBJECT_0
        );
        assert_eq!(failure.to_string(), "process I/O failed");
        assert_eq!(format!("{failure:?}"), "process I/O failed");
        let os_error = failure
            .source()
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(os_error.kind(), io::ErrorKind::NotFound);
        assert!(!os_error.to_string().contains("synthetic-secret"));
    }

    #[tokio::test]
    async fn timeout_cancel_and_drop_stop_descendant_after_leader_exit() {
        let mut sibling = SuspendedSibling::new();
        for mode in ["timeout", "cancel", "drop"] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = fixture(env::current_exe().unwrap(), "leader");
            command.current_dir(dir.path());
            let cancel = CancellationToken::new();
            let worker_cancel = cancel.clone();
            let mut task = tokio::spawn(async move {
                let timeout = (mode == "timeout").then_some(Duration::from_secs(2));
                capture(&mut command, timeout, &worker_cancel, None).await
            });
            let helper = time::timeout(Duration::from_secs(4), async {
                loop {
                    let read_pid = |name| {
                        std::fs::read_to_string(dir.path().join(name))
                            .ok()
                            .and_then(|pid| pid.parse::<u32>().ok())
                    };
                    if let (Some(leader), Some(helper)) =
                        (read_pid("leader.pid"), read_pid("helper.pid"))
                        && !crate::process_running_strict(leader)
                    {
                        break helper;
                    }
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(crate::process_running_strict(helper));
            // Retain this exact descendant across termination, even if
            // Windows would otherwise recycle its PID immediately.
            let process = crate::win32::open_identity_process(helper, 0).unwrap();
            assert!(crate::win32::is_unsignaled(&process).unwrap());
            assert!(!task.is_finished());
            match mode {
                "timeout" => assert!(matches!(
                    time::timeout(Duration::from_secs(4), &mut task)
                        .await
                        .unwrap()
                        .unwrap(),
                    Err(ProcessError::TimedOut)
                )),
                "cancel" => {
                    cancel.cancel();
                    assert!(matches!(
                        time::timeout(Duration::from_secs(4), &mut task)
                            .await
                            .unwrap()
                            .unwrap(),
                        Err(ProcessError::Cancelled)
                    ));
                }
                _ => {
                    task.abort();
                    assert!(task.await.err().unwrap().is_cancelled());
                }
            }
            if mode == "drop" {
                // Drop can request termination but cannot await it.
                time::timeout(Duration::from_secs(4), async {
                    while crate::win32::is_unsignaled(&process).unwrap() {
                        time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            }
            assert!(!crate::win32::is_unsignaled(&process).unwrap(), "{mode}");
            assert!(sibling.0.try_wait().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn capture_inside_enclosing_job_leaves_its_sibling_alive() {
        let mut command = fixture(env::current_exe().unwrap(), "nested-capture");
        let output = run(&mut command).await.unwrap().output;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
