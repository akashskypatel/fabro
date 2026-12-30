//! Launch a long-lived, detached Windows process with a narrow handle set.
//!
//! `CreateProcessW` with `bInheritHandles = TRUE` duplicates every inheritable
//! handle of the caller, even when `STARTF_USESTDHANDLES` redirects the child's
//! standard streams. When a short-lived wrapper (for example `fabro server
//! start`) is invoked with redirected stdio and spawns a daemon, the daemon
//! inherits the wrapper's stdout/stderr pipe write ends and keeps the caller's
//! `output()` waiting forever. `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` restricts
//! inheritance to exactly the three stdio handles, and a sterile suspended
//! parent keeps concurrent launches from introducing each other's handles.
//!
//! The detached child is NOT assigned to the repository's job: that job sets
//! `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`, and the child's detachment from it
//! is asserted before the handle to the child is returned.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
    TerminateProcess, WaitForSingleObject,
};

use super::capture::{
    Attributes, HandleRepository, job_contains, push_argument, resolve_program, terminate_suspended,
    terminated_wide,
};

/// An owned handle to a detached Windows child, used only while checking that
/// the child survives startup; dropping it does not terminate the child.
pub struct DetachedChild {
    process: OwnedHandle,
    id:      u32,
}

impl DetachedChild {
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: The owned handle is live for the duration of the call.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0;
        // SAFETY: The process handle is live and code is a writable DWORD.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(ExitStatus::from_raw(code)))
    }

    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: The owned handle identifies only this newly created process.
        if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Spawn `command` with `NUL` stdin and `stdout`/`stderr` redirected to the two
/// supplied files, inheriting no other handles from the current process.
#[expect(
    clippy::disallowed_methods,
    reason = "Open NUL and build the Windows STARTUPINFO for a detached child"
)]
pub fn spawn_detached(
    command: &Command,
    stdout: &File,
    stderr: &File,
) -> io::Result<DetachedChild> {
    let environment = super::capture::environment_block(command)?;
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
        None => terminated_wide(std::env::current_dir()?.as_os_str())?,
    };
    let null_stdin = File::open("NUL")?;
    let repository = HandleRepository::new()?;
    let streams = repository.copy_streams([
        null_stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ])?;
    let parent = [repository.process_handle()];
    let mut attributes = Attributes::new(2)?;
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

    // SAFETY: The command line, program, cwd and environment are NUL-terminated;
    // the initialized attribute list, its handle arrays and all referenced
    // handles stay live for this call; process is writable.
    let created = unsafe {
        CreateProcessW(
            program.as_ptr(),
            command_line.as_mut_ptr(),
            null_mut(),
            null_mut(),
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.block.as_ptr().cast(),
            cwd.as_ptr(),
            &raw const startup.StartupInfo,
            &raw mut process,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateProcessW returned one owned handle per field.
    let thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
    let handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    drop(thread);

    // The repository job is kill-on-close. A detached child must have broken
    // away from it; otherwise dropping the repository would kill the daemon.
    if job_contains(&repository.job, &handle).unwrap_or(true) {
        terminate_suspended(&handle);
        return Err(io::Error::other(
            "detached Windows child did not break away from the launch repository job",
        ));
    }
    drop(attributes);
    drop((repository, null_stdin));
    Ok(DetachedChild {
        process: handle,
        id:      process.dwProcessId,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    const HELPER_ENV: &str = "FABRO_PROC_DETACHED_HELPER";
    const SLEEPER_ENV: &str = "FABRO_PROC_DETACHED_SLEEPER";
    const SENTINEL_ENV: &str = "FABRO_PROC_DETACHED_SENTINEL";
    const TEST_NAME: &str = "win32::detached::tests::detached_child_does_not_hold_parent_stdio";

    #[expect(
        clippy::disallowed_methods,
        reason = "This test exercises raw Windows stdio inheritance"
    )]
    fn helper(dir: &std::path::Path, sentinel: &std::path::Path) {
        let stdout = File::create(dir.join("stdout.log")).expect("create stdout log");
        let stderr = File::create(dir.join("stderr.log")).expect("create stderr log");
        let mut command = Command::new(std::env::current_exe().expect("current exe"));
        command
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(SLEEPER_ENV, "1")
            .env(SENTINEL_ENV, sentinel);
        let child = spawn_detached(&command, &stdout, &stderr).expect("spawn detached child");
        println!("spawned:{}", child.id());
        drop((stdout, stderr));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "This test exercises raw Windows stdio inheritance"
    )]
    fn detached_child_does_not_hold_parent_stdio() {
        if std::env::var_os(SLEEPER_ENV).is_some() {
            let sentinel = std::path::PathBuf::from(std::env::var_os(SENTINEL_ENV).expect("sentinel"));
            std::fs::write(sentinel, b"ok").expect("write sentinel");
            std::thread::sleep(Duration::from_secs(2));
            return;
        }
        if std::env::var_os(HELPER_ENV).is_some() {
            let dir = std::path::PathBuf::from(std::env::var_os(SENTINEL_ENV).expect("sentinel"));
            helper(&dir, &dir.join("sentinel"));
            return;
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let mut command = Command::new(std::env::current_exe().expect("current exe"));
        command
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(HELPER_ENV, "1")
            .env(SENTINEL_ENV, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn helper");
        let mut stdout = child.stdout.take().expect("stdout pipe");
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = String::new();
            let mut err = String::new();
            stdout.read_to_string(&mut out).expect("read stdout");
            stderr.read_to_string(&mut err).expect("read stderr");
            let _ = tx.send((out, err));
        });
        let status = child.wait().expect("wait for helper");
        assert!(status.success());
        let (out, err) = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("helper stdout/stderr must reach EOF promptly after exit");
        let pid: u32 = out
            .lines()
            .find_map(|line| line.strip_prefix("spawned:")?.parse().ok())
            .unwrap_or_else(|| panic!("missing detached pid: {out} / {err}"));
        let started = Instant::now();
        while !dir.path().join("sentinel").exists() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dir.path().join("sentinel").exists(),
            "detached child did not run after helper exited"
        );
        assert!(
            crate::process_running(pid),
            "detached child should still be alive after helper exited"
        );
    }
}
