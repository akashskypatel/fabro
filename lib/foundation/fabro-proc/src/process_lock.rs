//! A lock one process holds on a file for its whole life.
//!
//! The kernel ends the lock when its process exits, however it exits, so a
//! free lock proves the process that held it is gone, and the kernel names
//! the process that holds a lock to any other process that asks. The lock
//! is a POSIX record lock (`fcntl`), not an `flock`, because only a record
//! lock names its holder. Two rules follow from record-lock semantics: the
//! holder must not open the file a second time, since closing any
//! descriptor of the file ends the process's record locks on it; and a
//! process never sees its own lock as held.

use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::fs::OpenOptions;
use tokio::time;

#[cfg(windows)]
use crate::flock;
#[cfg(unix)]
use crate::signal;

/// How often [`stop_lock_holder`] checks whether the lock is free.
const POLL: Duration = Duration::from_millis(20);

#[cfg(unix)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "the lock constants are c_int on Linux and c_short on macOS, where flock's fields \
              are c_short on both; every value is small"
)]
mod consts {
    pub(super) const WRITE_LOCK: libc::c_short = libc::F_WRLCK as libc::c_short;
    pub(super) const UNLOCKED: libc::c_short = libc::F_UNLCK as libc::c_short;
    pub(super) const FROM_START: libc::c_short = libc::SEEK_SET as libc::c_short;
}

/// The lock this process holds on a file, until the lock is dropped or the
/// process exits.
#[derive(Debug)]
pub struct ProcessLock {
    _file: File,
    /// On Windows the lock path, so a failed voluntary release can name the lock
    /// whose job could not be disarmed. Informational only; the lock itself is
    /// the authority.
    #[cfg(windows)]
    path: PathBuf,
    /// On Windows the holder also owns a named job object holding its whole
    /// process tree; keeping this handle is what lets [`stop_lock_holder`] open
    /// the job by name and terminate it. Dropped with the lock.
    #[cfg(windows)]
    _job: crate::win32::Job,
}

#[cfg(unix)]
impl ProcessLock {
    /// Take the lock on the file at `path`, created when missing, for this
    /// process, without waiting. `Ok(None)` when another process holds it.
    pub async fn try_hold(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .await?
            .into_std()
            .await;
        let mut lock = whole_file(consts::WRITE_LOCK);
        // SAFETY: fcntl(F_SETLK) on a valid descriptor with a valid flock
        // struct; F_SETLK does not wait.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &raw mut lock) } == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EACCES | libc::EAGAIN) => Ok(None),
            _ => Err(error),
        }
    }
}

/// Take the lock on the file at `path`, created when missing, for this
/// process, without waiting. `Ok(None)` when another process holds it.
///
/// Windows has no record lock that names its holder, and an exclusive
/// `LockFileEx` lock blocks reads of the locked bytes, so the holder records its
/// pid in a **sidecar** file beside the lock (`<path>.pid`) rather than inside
/// the locked file. The sidecar is written while the lock is held but is never
/// consulted to decide held/free — the lock itself is the sole authority; the
/// pid is only an informational value [`stop_lock_holder`] echoes back. The
/// holder also owns a named job object for its whole process tree, so the
/// stopper can open the job by name (derived from the path, not the pid) and
/// terminate it without enumerating pids.
#[cfg(windows)]
impl ProcessLock {
    pub async fn try_hold(path: &Path) -> io::Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .await
        {
            Ok(file) => file.into_std().await,
            Err(err) if crate::win32::lock_violation(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {}
            Err(err) if flock::windows_lock_contended(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
        let pid = std::process::id();
        write_recorded_pid(path, pid)?;
        // Own the whole process tree in a named job so a stopper can open it by
        // name and terminate it (contract 3). The name is a digest of the lock
        // path, so the stopper derives it without reading the pid. Assigning
        // self pulls in every descendant this process later spawns, so a
        // grandchild is in scope.
        let job = crate::win32::Job::create_named(&lock_job_name(path).await?)?;
        job.set_kill_on_close()?;
        job.assign_self()?;
        Ok(Some(Self {
            _file: file,
            path: path.to_path_buf(),
            _job: job,
        }))
    }
}

/// Voluntary release on Windows: disarm the holder's job's kill-on-close flag,
/// then close the job handle, so the holder's tree is detached and keeps running
/// and the lock is freed. The holder survives a voluntary release; only an
/// involuntary death (crash, external stop) leaves the flag armed, so the tree
/// dies with it. This is what lets the lock be dropped at exit without killing
/// the holder's own process tree.
#[cfg(windows)]
impl Drop for ProcessLock {
    fn drop(&mut self) {
        // release() is best-effort and indivisible: it disarms then closes, and
        // if the disarm fails it leaves the job armed and the handle open (so the
        // tree is not killed) and returns an error. Drop cannot propagate that,
        // and the lock is freed regardless when `_file` drops below. Log it so an
        // armed-job leak is observable in the field instead of invisible.
        // See `win32::Job::release`.
        if let Err(err) = self._job.release() {
            tracing::warn!(
                lock = %self.path.display(),
                error = %err,
                "process lock voluntary release failed; job left armed"
            );
        }
    }
}

/// The name of the job object a lock holder on the file at `path` owns.
///
/// The name is a digest of the lock path, not of the holder's pid. The stopper
/// derives the same name from the path it already has, so terminating the
/// holder's tree needs no pid read and no race; and because the name is tied to
/// the lock (at most one holder owns a given lock), a reused pid cannot make
/// the stopper target an unrelated holder's job. The job is reference-counted
/// and destroyed with `KILL_ON_JOB_CLOSE` when its last handle closes, so a
/// fresh holder on the same path creates a fresh job rather than colliding with
/// a dead one.
#[cfg(windows)]
pub(crate) async fn lock_job_name(path: &Path) -> io::Result<String> {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    let dir = tokio::fs::canonicalize(parent.unwrap_or_else(|| Path::new("."))).await?;
    let name = path.file_name().ok_or_else(|| io::Error::other("worker lock has no file name"))?;
    let path = dir.join(name);
    let digest = fnv1a_64(path.to_string_lossy().as_bytes());
    Ok(format!("Local\\fabro-lock-{digest:016x}"))
}

/// FNV-1a, 64-bit: a stable digest for the job name. The default hasher is
/// randomized per process, so the holder's and the stopper's names would
/// disagree across processes; FNV-1a is deterministic and needs no dependency.
#[cfg(windows)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Stop the process that holds the lock on the file at `path`, if another
/// process does, and wait up to `patience` for the lock to be free. The
/// holder and its process group get `SIGKILL`: a holder that could handle
/// a signal could also keep running. A missing file has no holder.
///
/// `Ok(Some(pid))` names the holder that was stopped: it is gone and the
/// lock is free. `Ok(None)` when no other process held the lock. `Err`
/// when the lock is still held after `patience`.
#[cfg(unix)]
pub async fn stop_lock_holder(path: &Path, patience: Duration) -> io::Result<Option<u32>> {
    let file = match OpenOptions::new().read(true).write(true).open(path).await {
        Ok(file) => file.into_std().await,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(pid) = holder(&file)? else {
        return Ok(None);
    };
    signal::sigkill_process_group(pid);
    signal::sigkill(pid);
    let deadline = Instant::now() + patience;
    loop {
        match holder(&file)? {
            None => return Ok(Some(pid)),
            Some(_) if Instant::now() >= deadline => {
                return Err(io::Error::other(format!(
                    "process {pid} still holds {} after SIGKILL",
                    path.display()
                )));
            }
            Some(_) => time::sleep(POLL).await,
        }
    }
}

/// Stop the process that holds the lock on the file at `path`, if another
/// process does, and wait up to `patience` for the lock to be free.
///
/// Windows has no record lock that names its holder, and an exclusive
/// `LockFileEx` lock blocks reads of the locked bytes, so the holder records its
/// pid in a sidecar beside the lock (see [`ProcessLock::try_hold`]); this reads
/// that pid from the sidecar, opens the holder's named job object (its name is a
/// digest of the path, so no pid is needed to find it), and terminates it with
/// `TerminateJobObject` — the holder and its whole tree die together, with no
/// pid enumeration and no pid-reuse race. The lock, not the sidecar, decides
/// held/free: a missing or malformed sidecar only means the echoed pid is
/// unknown, never that the holder is gone. A missing lock file has no holder.
/// `Ok(Some(pid))` names the holder that was stopped; `Ok(None)` when no other
/// process held the lock; `Err` when the lock is still held after `patience`.
#[cfg(windows)]
pub async fn stop_lock_holder(path: &Path, patience: Duration) -> io::Result<Option<u32>> {
    let deadline = Instant::now() + patience;
    let name = match lock_job_name(path).await {
        Ok(name) => name,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut stopped = None;
    loop {
        // Open the job before probing the lock. Pinning this job prevents a
        // successor from reusing its name between the probe and termination.
        let job = if stopped.is_none() {
            match crate::win32::Job::open_named(&name) {
                Ok(job) => Some(job),
                Err(err) if crate::win32::missing_object(&err) => None,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        if !lock_is_held(path).await? {
            return Ok(stopped.flatten());
        }
        if let Some(job) = job {
            let pid = read_recorded_pid(path);
            job.terminate()?;
            stopped = Some(pid);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the holder of {} is still present after {patience:?}", path.display()),
            ));
        }
        time::sleep(POLL.min(deadline - now)).await;
    }
}

#[cfg(windows)]
async fn lock_is_held(path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path).await {
        Ok(file) => file.into_std().await,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if crate::win32::lock_violation(&error) => return Ok(true),
        Err(error) => return Err(error),
    };
    // The probe's handle releases any lock it acquired on drop.
    flock::try_flock_exclusive(&file).map(|acquired| !acquired)
}

/// The path of the pid sidecar for the lock at `lock_path`: the lock path with
/// `.pid` appended. The sidecar is a separate, unlocked file, so the holder's
/// exclusive `LockFileEx` lock on the lock file does not block reading it.
#[cfg(windows)]
fn sidecar_path(lock_path: &Path) -> PathBuf {
    let mut os = lock_path.as_os_str().to_os_string();
    os.push(".pid");
    PathBuf::from(os)
}

/// The pid the lock holder recorded in the sidecar, if present and parseable.
///
/// The sidecar is written while the holder holds the lock but lives outside the
/// locked bytes, so this read is not blocked by the holder's `LockFileEx` lock.
/// A missing file or unparseable content means "no pid" (`None`), never an
/// error: the lock, not the sidecar, is the authority on held/free.
#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "The sidecar pid is a few bytes of sync std::fs; the lock file itself is opened via tokio above"
)]
fn read_recorded_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(sidecar_path(lock_path))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

/// Records `pid` as the lock holder in the sidecar beside the lock.
///
/// Written while the holder holds the lock. `std::fs::write` truncates and writes
/// in one call, so a concurrent stopper sees either the whole pid or no sidecar,
/// never a truncated pid that would parse to a wrong value.
#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "The sidecar pid is a few bytes of sync std::fs; the lock file itself is opened via tokio above"
)]
fn write_recorded_pid(lock_path: &Path, pid: u32) -> io::Result<()> {
    std::fs::write(sidecar_path(lock_path), pid.to_string())
}

/// The process that holds the lock on `file`, if another process does.
#[cfg(unix)]
fn holder(file: &File) -> io::Result<Option<u32>> {
    let mut lock = whole_file(consts::WRITE_LOCK);
    // SAFETY: fcntl(F_GETLK) on a valid descriptor with a valid flock struct
    // only reads the lock table.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &raw mut lock) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if lock.l_type == consts::UNLOCKED {
        return Ok(None);
    }
    u32::try_from(lock.l_pid).map(Some).map_err(|_| {
        io::Error::other(format!(
            "the lock on the file is held, by no process id ({})",
            lock.l_pid
        ))
    })
}

/// A lock request covering the whole file, however long it grows.
#[cfg(unix)]
fn whole_file(kind: libc::c_short) -> libc::flock {
    // SAFETY: flock is a plain C struct, for which all zeros is valid.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind;
    lock.l_whence = consts::FROM_START;
    lock.l_start = 0;
    lock.l_len = 0;
    lock
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "the tests start this test binary as the process that holds a lock, and it says so \
              on its stdout"
)]
mod tests {
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::process::{Child, Command};

    use super::*;

    /// Set for the test binary started as a lock's holder: the lock's path.
    const HOLD: &str = "FABRO_PROC_TEST_HOLD_LOCK";

    /// Set for the test binary started to record a process tree's pids: the file
    /// the tree's child and grandchild pids are written to, so a test can observe
    /// them without the holder having to forward stdout through two process levels.
    const PID_FILE: &str = "FABRO_PROC_TEST_PID_FILE";

    /// Set for the test binary started in a child mode: which mode function the
    /// single `child_mode_dispatch` entry point runs. The holder/child modes are
    /// plain async fns dispatched from here, so they are not counted as separate
    /// tests — the run count reflects assertions, not harness plumbing.
    const CHILD_MODE: &str = "FABRO_PROC_TEST_CHILD_MODE";

    /// The single libtest-dispatchable entry point for the child modes. The other
    /// tests start this test binary with `--exact
    /// process_lock::tests::child_mode_dispatch` and `$FABRO_PROC_TEST_CHILD_MODE=<mode>`;
    /// this runs the named mode function. In a normal test run the variable is
    /// unset, so this does nothing and asserts nothing — it is harness plumbing,
    /// not coverage.
    #[tokio::test]
    async fn child_mode_dispatch() {
        let Some(mode) = std::env::var_os(CHILD_MODE) else {
            return;
        };
        match mode.to_string_lossy().as_ref() {
            "hold_the_lock_until_killed" => hold_the_lock_until_killed().await,
            "hold_lock_and_spawn_tree" => hold_lock_and_spawn_tree().await,
            "hold_lock_spawn_tree_release_then_wait" => {
                hold_lock_spawn_tree_release_then_wait().await
            }
            "emit_pid_and_wait" => emit_pid_and_wait().await,
            #[cfg(windows)]
            "hold_until_stop_event" => hold_until_stop_event().await,
            #[cfg(windows)]
            "take_lock_and_exit" => take_lock_and_exit().await,
            other => panic!("unknown child mode: {other}"),
        }
    }

    /// Not a test: the process the other tests start to hold a lock. It
    /// holds the lock at `$FABRO_PROC_TEST_HOLD_LOCK`, says so, and waits
    /// to be killed. Without the variable it does nothing.
    async fn hold_the_lock_until_killed() {
        let Some(path) = std::env::var_os(HOLD) else {
            return;
        };
        let lock = ProcessLock::try_hold(Path::new(&path))
            .await
            .expect("the lock file opens")
            .expect("the lock is free");
        println!("held");
        time::sleep(Duration::from_mins(1)).await;
        drop(lock);
    }

    #[cfg(windows)]
    async fn hold_until_stop_event() {
        use crate::win32::{WorkerSignal, WorkerSignals};

        let path = PathBuf::from(std::env::var_os(HOLD).expect("a worker lock path"));
        let _lock = ProcessLock::try_hold(&path)
            .await
            .expect("the lock file opens")
            .expect("the lock is free");
        let events = WorkerSignals::create(&path).await.expect("worker events");
        assert!(matches!(events.recv().await.expect("control event"), WorkerSignal::Stop));
    }

    #[cfg(windows)]
    async fn take_lock_and_exit() {
        let path = PathBuf::from(std::env::var_os(HOLD).expect("a worker lock path"));
        let _lock = ProcessLock::try_hold(&path)
            .await
            .expect("the lock file opens")
            .expect("the lock is free");
    }

    #[cfg(windows)]
    async fn assert_worker_can_retake_lock(path: &Path) {
        // Successful acquisition puts the current process inside a job.
        // Run it in a dedicated child so parallel tests inherit a stable job
        // hierarchy from the test harness.
        let mut child = Command::new(std::env::current_exe().expect("the test binary"))
            .args(["--exact", "process_lock::tests::child_mode_dispatch"])
            .env(CHILD_MODE, "take_lock_and_exit")
            .env(HOLD, path)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the next lock holder");
        let status = time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the next holder acquires and releases its lock within the bound")
            .expect("reap the next lock holder");
        assert!(status.success(), "the next worker takes the released lock");
    }

    /// Not a test: the process the grandchild test starts as a holder that owns
    /// a whole process tree. It holds the lock at `$FABRO_PROC_TEST_HOLD_LOCK`,
    /// starts a child (this test binary in `emit_pid_and_wait` mode) that spawns
    /// a grandchild and records both pids to `$FABRO_PROC_TEST_PID_FILE`, says it
    /// holds the lock, and waits to be killed. Without the variables it does
    /// nothing.
    async fn hold_lock_and_spawn_tree() {
        let Some(path) = std::env::var_os(HOLD) else {
            return;
        };
        let Some(pid_file) = std::env::var_os(PID_FILE) else {
            panic!("the pid file must be set for the tree holder");
        };
        let lock = ProcessLock::try_hold(Path::new(&path))
            .await
            .expect("the lock file opens")
            .expect("the lock is free");
        // Spawn the child, which spawns a grandchild and records both pids. The
        // child is a descendant of this holder, so Windows job inheritance puts
        // it (and the grandchild) in the holder's job.
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", "process_lock::tests::child_mode_dispatch", "--nocapture"])
            .env(CHILD_MODE, "emit_pid_and_wait")
            .env(PID_FILE, pid_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _child = command.spawn().expect("the child starts");
        println!("held");
        time::sleep(Duration::from_mins(1)).await;
        drop(lock);
    }

    /// Not a test: the process the voluntary-release test starts as a holder that
    /// holds the lock, spawns a tree, then **releases the lock voluntarily** and
    /// stays alive. It records the tree's pids to `$FABRO_PROC_TEST_PID_FILE`,
    /// says `released`, and waits to be killed. Without the variables it does
    /// nothing. This is the holder side of the "voluntary release" row: the lock
    /// is freed but the holder and its tree keep running.
    async fn hold_lock_spawn_tree_release_then_wait() {
        let Some(path) = std::env::var_os(HOLD) else {
            return;
        };
        let Some(pid_file) = std::env::var_os(PID_FILE) else {
            panic!("the pid file must be set for the tree holder");
        };
        let lock = ProcessLock::try_hold(Path::new(&path))
            .await
            .expect("the lock file opens")
            .expect("the lock is free");
        // Spawn the child, which spawns a grandchild and records both pids.
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", "process_lock::tests::child_mode_dispatch", "--nocapture"])
            .env(CHILD_MODE, "emit_pid_and_wait")
            .env(PID_FILE, pid_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _child = command.spawn().expect("the child starts");
        // Voluntary release: disarm kill-on-close and close the job handle, so the
        // tree is detached and keeps running and the lock is freed.
        drop(lock);
        println!("released");
        time::sleep(Duration::from_mins(1)).await;
    }

    /// Not a test: the process the tree holder starts as a child. It spawns a
    /// grandchild, records its own pid and the grandchild's pid to
    /// `$FABRO_PROC_TEST_PID_FILE`, and waits to be killed. Without the variable
    /// it does nothing.
    async fn emit_pid_and_wait() {
        let Some(pid_file) = std::env::var_os(PID_FILE) else {
            return;
        };
        // Spawn a grandchild: a descendant of the child, so Windows job
        // inheritance puts it in the job too. `ping -n 60` keeps it alive long
        // enough for the test to observe and then terminate it.
        let grandchild = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the grandchild starts");
        std::fs::write(
            &pid_file,
            format!(
                "{} {}",
                std::process::id(),
                grandchild.id().expect("the grandchild has a pid")
            ),
        )
        .expect("the pid file writes");
        time::sleep(Duration::from_mins(1)).await;
    }

    /// This test binary, holding the lock at `path` in a process group of
    /// its own, once it says it holds it.
    async fn holder_process(path: &Path) -> Child {
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", "process_lock::tests::child_mode_dispatch", "--nocapture"])
            .env(CHILD_MODE, "hold_the_lock_until_killed")
            .env(HOLD, path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        crate::pre_exec_setpgid(command.as_std_mut());
        let mut child = command.spawn().expect("the holder starts");
        let stdout = child.stdout.take().expect("the holder's stdout");
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await.expect("the holder's stdout reads") {
            if line.trim() == "held" {
                return child;
            }
        }
        panic!("the holder exited before it held the lock");
    }

    /// Start a process that holds the lock at `path` and owns a whole process
    /// tree (a child that spawns a grandchild), wait until it signals ready by
    /// printing `ready_line`, then wait until the tree's child and grandchild pids
    /// are recorded to `pid_file`. Returns the holder child and the tree's pids.
    ///
    /// `mode` names the child mode function that `child_mode_dispatch` runs;
    /// `ready_line` is the marker that child prints once it is ready (`"held"`, or
    /// `"released"` after a voluntary release).
    #[cfg(windows)]
    async fn spawn_tree_holder(
        path: &Path,
        pid_file: &Path,
        mode: &str,
        ready_line: &str,
    ) -> (Child, u32, u32) {
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", "process_lock::tests::child_mode_dispatch", "--nocapture"])
            .env(CHILD_MODE, mode)
            .env(HOLD, path.as_os_str())
            .env(PID_FILE, pid_file.as_os_str())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut holder = command.spawn().expect("the holder starts");
        let stdout = holder.stdout.take().expect("the holder's stdout");
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await.expect("the holder's stdout reads") {
            if line.trim() == ready_line {
                break;
            }
        }

        let mut pids = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while pids.is_none() {
            if let Ok(contents) = std::fs::read_to_string(pid_file) {
                let mut parts = contents.split_whitespace();
                let child_pid = parts.next().and_then(|s| s.parse::<u32>().ok());
                let grandchild_pid = parts.next().and_then(|s| s.parse::<u32>().ok());
                if let (Some(child_pid), Some(grandchild_pid)) = (child_pid, grandchild_pid) {
                    pids = Some((child_pid, grandchild_pid));
                }
            }
            if pids.is_none() && Instant::now() >= deadline {
                panic!("the child did not record the pids");
            }
            if pids.is_none() {
                time::sleep(POLL).await;
            }
        }
        let (child_pid, grandchild_pid) = pids.expect("the pids are recorded");
        (holder, child_pid, grandchild_pid)
    }

    /// Wait until all specified processes have exited, or panic after `timeout`.
    #[cfg(windows)]
    async fn wait_until_dead(pids: &[u32], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while pids.iter().copied().any(crate::win32::process_live) {
            if Instant::now() >= deadline {
                panic!("a process-tree member survived");
            }
            time::sleep(POLL).await;
        }
    }

    #[tokio::test]
    async fn a_missing_or_free_lock_has_no_holder() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        assert_eq!(
            stop_lock_holder(&path, Duration::from_secs(1))
                .await
                .expect("the check runs"),
            None
        );
        // An existing file that never had a holder is the free-lock case.
        std::fs::File::create(&path).expect("the lock file is created");
        assert_eq!(
            stop_lock_holder(&path, Duration::from_secs(1))
                .await
                .expect("the check runs"),
            None
        );
    }

    #[tokio::test]
    async fn a_lock_another_process_holds_cannot_be_taken() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let _holder = holder_process(&path).await;
        assert!(
            ProcessLock::try_hold(&path)
                .await
                .expect("the file opens")
                .is_none()
        );
    }

    /// Mutual exclusion end to end: while holder 1 holds the lock a second
    /// holder is refused, and once holder 1 is stopped the second holder takes
    /// it. This is the regression the path-derived job name and the sidecar pid
    /// exist to make safe: the second holder must be able to create a fresh job
    /// on the same path once the first holder's job is gone.
    #[tokio::test]
    async fn a_held_lock_excludes_a_second_holder_until_it_is_stopped() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let mut holder = holder_process(&path).await;
        let holder_pid = holder.id().expect("the holder runs");

        // While holder 1 holds the lock, a second holder is refused.
        assert!(
            ProcessLock::try_hold(&path)
                .await
                .expect("the file opens")
                .is_none(),
            "the lock is held by another process"
        );

        // Stop holder 1; the lock becomes free.
        let stopped = stop_lock_holder(&path, Duration::from_secs(10))
            .await
            .expect("the holder is stopped");
        assert_eq!(stopped, Some(holder_pid));
        let status = holder.wait().await.expect("the holder is reaped");
        assert!(!status.success(), "the holder was killed: {status}");

        #[cfg(windows)]
        assert_worker_can_retake_lock(&path).await;
        #[cfg(unix)]
        {
            let mut lock = None;
            let deadline = Instant::now() + Duration::from_secs(10);
            while lock.is_none() {
                lock = ProcessLock::try_hold(&path)
                    .await
                    .expect("the file opens");
                if lock.is_none() && Instant::now() >= deadline {
                    panic!("the lock should be free after the holder is stopped");
                }
                if lock.is_none() {
                    time::sleep(POLL).await;
                }
            }
            drop(lock.expect("the lock is held"));
        }
    }

    #[tokio::test]
    async fn the_holder_is_killed_and_the_lock_is_free_once_it_is_gone() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let mut holder = holder_process(&path).await;
        let pid = holder.id().expect("the holder runs");

        let found = stop_lock_holder(&path, Duration::from_secs(10))
            .await
            .expect("the holder is stopped");

        assert_eq!(found, Some(pid));
        let status = holder.wait().await.expect("the holder is reaped");
        assert!(!status.success(), "the holder was killed: {status}");

        #[cfg(windows)]
        assert_worker_can_retake_lock(&path).await;
        #[cfg(unix)]
        {
            let relock = ProcessLock::try_hold(&path)
                .await
                .expect("the file opens");
            assert!(relock.is_some(), "the lock is free");
            drop(relock);
        }
    }

    /// Contract clause 1: the job object covers the whole process tree. The
    /// holder spawns a child that spawns a grandchild; when the holder's job is
    /// terminated, all three are gone. Windows job inheritance pulls every
    /// descendant into the job, so the grandchild is in scope, not just a child.
    ///
    /// Liveness is observed with the native `OpenProcess` probe in `win32`, not a
    /// `tasklist` shell-out, so no correctness argument rests on the labelled
    /// tasklist fallback (contract clause 5).
    #[cfg(windows)]
    #[tokio::test]
    async fn the_job_object_covers_a_grandchild() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let pid_file = dir.path().join("tree.pids");

        // Start the holder, which spawns a child that spawns a grandchild.
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", "process_lock::tests::child_mode_dispatch", "--nocapture"])
            .env(CHILD_MODE, "hold_lock_and_spawn_tree")
            .env(HOLD, path.as_os_str())
            .env(PID_FILE, pid_file.as_os_str())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut holder = command.spawn().expect("the holder starts");
        let stdout = holder.stdout.take().expect("the holder's stdout");
        let mut lines = BufReader::new(stdout).lines();
        time::timeout(Duration::from_secs(10), async {
            while let Some(line) = lines.next_line().await.expect("the holder's stdout reads") {
                if line.trim() == "held" {
                    return;
                }
            }
            panic!("the holder exited before taking the lock");
        })
        .await
        .expect("the holder takes the lock within the bound");

        // Wait for the child to record both pids.
        let mut pids = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while pids.is_none() {
            if let Ok(contents) = std::fs::read_to_string(&pid_file) {
                let mut parts = contents.split_whitespace();
                let child_pid = parts.next().and_then(|s| s.parse::<u32>().ok());
                let grandchild_pid = parts.next().and_then(|s| s.parse::<u32>().ok());
                if let (Some(child_pid), Some(grandchild_pid)) = (child_pid, grandchild_pid) {
                    pids = Some((child_pid, grandchild_pid));
                }
            }
            if pids.is_none() && Instant::now() >= deadline {
                panic!("the child did not record the pids");
            }
            if pids.is_none() {
                time::sleep(POLL).await;
            }
        }
        let (child_pid, grandchild_pid) = pids.expect("the pids are recorded");

        // Both descendants are alive before the stop.
        assert!(crate::win32::process_live(child_pid), "the child is alive");
        assert!(
            crate::win32::process_live(grandchild_pid),
            "the grandchild is alive"
        );

        // Stop the holder's job; the whole tree dies.
        let worker = crate::win32::WorkerProcess::new(&holder, &path)
            .await
            .expect("the server retains the worker identity");
        worker.force_stop().expect("the server terminates the holder's job");
        let status = time::timeout(Duration::from_secs(5), holder.wait())
            .await
            .expect("the holder dies within the stop bound")
            .expect("the holder is reaped");
        assert!(!status.success(), "the holder was killed: {status}");

        // None of the tree is alive.
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::win32::process_live(child_pid) || crate::win32::process_live(grandchild_pid) {
            if Instant::now() >= deadline {
                panic!("the child or grandchild survived the job termination");
            }
            time::sleep(POLL).await;
        }
        assert!(!worker.is_alive().expect("the original worker still polls"));

        let mut successor = time::timeout(Duration::from_secs(10), holder_process(&path))
            .await
            .expect("a successor takes the lock");
        worker.force_stop().expect("stopping the old worker is harmless");
        assert!(successor.try_wait().expect("the successor polls").is_none());
        stop_lock_holder(&path, Duration::from_secs(10))
            .await
            .expect("stop the successor by lock path");
        time::timeout(Duration::from_secs(5), successor.wait())
            .await
            .expect("the successor dies within the stop bound")
            .expect("the successor is reaped");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_stop_request_is_cooperative_and_releases_the_lock() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let mut child = Command::new(std::env::current_exe().expect("the test binary"))
            .args(["--exact", "process_lock::tests::child_mode_dispatch"])
            .env(CHILD_MODE, "hold_until_stop_event")
            .env(HOLD, &path)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the worker");
        let worker = crate::win32::WorkerProcess::new(&child, &path)
            .await
            .expect("open the worker process handle");
        time::timeout(Duration::from_secs(10), async {
            while !worker.is_ready().expect("probe worker readiness") {
                assert!(worker.is_alive().expect("probe worker liveness"));
                time::sleep(POLL).await;
            }
        })
        .await
        .expect("the worker publishes its events within the startup bound");

        assert!(ProcessLock::try_hold(&path).await.expect("probe the lock").is_none());
        worker.request_stop().expect("request cooperative stop");
        let status = time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the worker stops within the bound")
            .expect("reap the worker");
        assert!(status.success(), "the worker returned from the signal handler");
        assert!(!worker.is_alive().expect("probe stopped worker"));
        assert_worker_can_retake_lock(&path).await;
    }

    /// Release-semantics row 1: a **voluntary release** frees the lock, the
    /// holder survives, and its tree is detached and keeps running. This is the
    /// row that did not exist before `Job::release`: dropping the lock disarms
    /// kill-on-close and closes the job handle, so the tree is not killed.
    #[cfg(windows)]
    #[tokio::test]
    async fn voluntary_release_frees_the_lock_and_keeps_holder_and_tree_alive() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let pid_file = dir.path().join("tree.pids");

        // The holder holds the lock, spawns a tree, releases the lock, and stays
        // alive.
        let (mut holder, child_pid, grandchild_pid) = spawn_tree_holder(
            &path,
            &pid_file,
            "hold_lock_spawn_tree_release_then_wait",
            "released",
        )
        .await;

        assert_worker_can_retake_lock(&path).await;

        // The holder is still alive.
        let holder_pid = holder.id().expect("the holder runs");
        assert!(
            crate::win32::process_live(holder_pid),
            "the holder survives a voluntary release"
        );

        // The tree is still alive: detached, keeps running.
        assert!(crate::win32::process_live(child_pid), "the child is alive");
        assert!(
            crate::win32::process_live(grandchild_pid),
            "the grandchild is alive"
        );

        // Cleanup: holder and tree are detached (no job), so reap them by pid.
        crate::win32::kill_process(child_pid);
        crate::win32::kill_process(grandchild_pid);
        time::timeout(Duration::from_secs(5), holder.kill())
            .await
            .expect("holder cleanup timed out")
            .expect("kill and reap the detached holder");
        wait_until_dead(&[child_pid, grandchild_pid], Duration::from_secs(5)).await;
    }

    /// Release-semantics row 2: the holder dies **without** running release (a
    /// crash or `TerminateProcess`). The kill-on-close flag is still armed, so
    /// the OS closing the job's last handle when the holder dies kills the whole
    /// tree, and the lock is freed. This is the row people skip.
    #[cfg(windows)]
    #[tokio::test]
    async fn holder_death_without_release_kills_the_tree() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let pid_file = dir.path().join("tree.pids");

        // The holder holds the lock and owns a tree.
        let (mut holder, child_pid, grandchild_pid) = spawn_tree_holder(
            &path,
            &pid_file,
            "hold_lock_and_spawn_tree",
            "held",
        )
        .await;

        // Both descendants are alive before the holder dies.
        assert!(crate::win32::process_live(child_pid), "the child is alive");
        assert!(
            crate::win32::process_live(grandchild_pid),
            "the grandchild is alive"
        );

        // Kill the holder WITHOUT running release: TerminateProcess. The job's
        // kill-on-close flag is still armed, so the OS closing the job's last
        // handle when the holder dies kills the tree.
        let holder_pid = holder.id().expect("the holder runs");
        assert!(crate::win32::kill_process(holder_pid), "the holder is terminated");
        let status = holder.wait().await.expect("the holder is reaped");
        assert!(!status.success(), "the holder was killed: {status}");
        wait_until_dead(
            &[holder_pid, child_pid, grandchild_pid],
            Duration::from_secs(5),
        )
        .await;
        assert!(!crate::win32::process_live(holder_pid), "the holder is gone");

        assert_worker_can_retake_lock(&path).await;
    }

    /// Release-semantics row 3: the cross-process **stop** path. `stop_lock_holder`
    /// opens the holder's named job and terminates it, so the holder and its whole
    /// tree die together and the lock is freed — no pid enumeration, no pid-reuse
    /// race. (The grandchild-scope guarantee is asserted separately in
    /// `the_job_object_covers_a_grandchild`; this pins the row's holder+tree+lock
    /// outcome explicitly.)
    #[cfg(windows)]
    #[tokio::test]
    async fn stop_lock_holder_kills_holder_and_tree_and_frees_the_lock() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("worker.lock");
        let pid_file = dir.path().join("tree.pids");

        // The holder holds the lock and owns a tree.
        let (mut holder, child_pid, grandchild_pid) = spawn_tree_holder(
            &path,
            &pid_file,
            "hold_lock_and_spawn_tree",
            "held",
        )
        .await;
        let holder_pid = holder.id().expect("the holder runs");

        // Stop the holder's job; the holder and its tree die together.
        let stopped = stop_lock_holder(&path, Duration::from_secs(10))
            .await
            .expect("the holder is stopped");
        assert_eq!(stopped, Some(holder_pid));
        let status = holder.wait().await.expect("the holder is reaped");
        assert!(!status.success(), "the holder was killed: {status}");

        // The tree is killed.
        wait_until_dead(&[child_pid, grandchild_pid], Duration::from_secs(5)).await;

        assert_worker_can_retake_lock(&path).await;
    }
}
