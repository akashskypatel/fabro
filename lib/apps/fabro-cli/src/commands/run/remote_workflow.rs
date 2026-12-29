//! Native Git acquisition owned by the CLI, with no server credential lookup.
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(not(windows))]
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use fabro_manifest::CollectedWorkflowClosure;
use fabro_proc::{CaptureCommand, ProcessError};
use fabro_types::{GitHubRepositorySlug, GitRunTarget, repository};
use tokio::{fs, signal as tokio_signal, task};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::selection::RemoteWorkflowRevision;
use crate::args::RunArgs;

const OUTPUT_LIMIT: usize = 64 * 1024;

/// Configuration overrides that keep an untrusted checkout from running code
/// or rewriting bytes: no hooks or fsmonitor, no LFS smudge, no submodule
/// recursion, no `ext::` transport, no background maintenance, no line-ending
/// conversion.
const HARDENED_GIT_CONFIG: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
    "-c",
    "submodule.recurse=false",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "maintenance.auto=0",
    "-c",
    "gc.auto=0",
    "-c",
    "core.autocrlf=false",
];

#[derive(Debug, thiserror::Error)]
pub(super) enum RemoteWorkflowError {
    #[error(
        "local Git {operation} failed ({status}); verify native Git access to the repository using your local credential helper or SSH configuration; Fabro server login does not grant Git access"
    )]
    Process {
        operation: &'static str,
        status:    ExitStatus,
    },
    #[error("local Git command timed out")]
    Timeout,
    #[error("local Git acquisition cancelled")]
    Cancelled,
    #[error("local Git metadata exceeds the 64 KiB capture limit")]
    OutputLimit,
    #[error("local Git I/O failed")]
    Io(#[from] std::io::Error),
}

/// Every command runs inside a scratch repository Fabro owns, never the
/// caller's working directory, so metadata lookup, fetch, and checkout all see
/// the same Git configuration: the user's global and system config applies,
/// repository-local config from wherever the CLI was invoked does not.
pub(super) struct NativeGit {
    timeout:                Duration,
    #[cfg(test)]
    pub(super) environment: Vec<(String, String)>,
    /// Test-only: the program to run in place of `git`.
    ///
    /// The fixtures used to shadow `git` by putting a directory of fake
    /// executables on `PATH` in the child environment. That mechanism is
    /// Unix-only, measured: on Windows `Command::new("git")` resolves the
    /// program in the *calling* process and appends `.exe` without consulting
    /// `PATHEXT`, so a PATH entry holding `git` or `git.cmd` is never chosen and
    /// the installed Git answers instead (a fixture run reported
    /// `git version 2.56.1.windows.2` even with the fixture directory first on
    /// both the child and the parent `PATH`). Naming the program directly keeps
    /// one fixture driving both platforms and makes it impossible for a test to
    /// silently exercise the real Git.
    #[cfg(test)]
    pub(super) program:     Option<std::path::PathBuf>,
}

impl NativeGit {
    pub(super) fn new() -> Self {
        Self {
            timeout:                  Duration::from_mins(2),
            #[cfg(test)]
            environment:              Vec::new(),
            #[cfg(test)]
            program:                  None,
        }
    }

    /// The Git program to spawn: `git` from `PATH` in a normal build.
    fn git_program(&self) -> &Path {
        #[cfg(test)]
        if let Some(program) = &self.program {
            return program;
        }
        Path::new("git")
    }

    /// Run one Git command; `operation` labels it in failure diagnostics.
    #[cfg_attr(
        all(windows, test),
        expect(clippy::disallowed_methods, reason = "Windows fixture uses the system PowerShell path")
    )]
    async fn command(
        &self,
        operation: &'static str,
        cwd: &Path,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, RemoteWorkflowError> {
        if cancel.is_cancelled() {
            return Err(RemoteWorkflowError::Cancelled);
        }
        #[cfg(all(windows, test))]
        let mut command = if self.git_program().extension().is_some_and(|ext| ext == "ps1") {
            let system_root = std::env::var_os("SystemRoot").expect("Windows system root");
            let mut command = CaptureCommand::new(
                Path::new(&system_root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
            );
            command
                .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(self.git_program());
            command
        } else {
            CaptureCommand::new(self.git_program())
        };
        #[cfg(not(all(windows, test)))]
        let mut command = CaptureCommand::new(self.git_program());
        #[cfg(windows)]
        command.stdin_null();
        #[cfg(not(windows))]
        command.stdin(Stdio::null());
        command
            .current_dir(cwd)
            .args(HARDENED_GIT_CONFIG)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        #[cfg(test)]
        command.envs(self.environment.iter().cloned());
        let output =
            fabro_proc::capture(&mut command, Some(self.timeout), cancel, Some(OUTPUT_LIMIT))
                .await
                .map_err(|error| match error {
                    ProcessError::TimedOut => RemoteWorkflowError::Timeout,
                    ProcessError::Cancelled => RemoteWorkflowError::Cancelled,
                    ProcessError::Io(source) => RemoteWorkflowError::Io(source),
                })?;
        if !output.output.status.success() {
            // Output may contain arbitrary helper/config secrets, even after pattern
            // redaction. Never retain it in an error/cause chain or tracing event.
            return Err(RemoteWorkflowError::Process {
                operation,
                status: output.output.status,
            });
        }
        if output.stdout_truncated {
            return Err(RemoteWorkflowError::OutputLimit);
        }
        Ok(output.output.stdout)
    }

    /// Create and initialize an empty scratch repository. Temporary files are
    /// removed when the returned directory drops.
    async fn scratch_repository(
        &self,
        cancel: &CancellationToken,
    ) -> anyhow::Result<tempfile::TempDir> {
        let scratch = tempfile::Builder::new()
            .prefix("fabro-workflow-")
            .tempdir()?;
        self.command(
            "repository initialization",
            scratch.path(),
            &["init", "--quiet", "--template="],
            cancel,
        )
        .await?;
        Ok(scratch)
    }

    async fn records(
        &self,
        root: &Path,
        repository: &GitHubRepositorySlug,
        patterns: &[String],
        cancel: &CancellationToken,
    ) -> anyhow::Result<String> {
        let url = repository.https_url();
        let mut args = vec!["ls-remote", "--symref", &url];
        args.extend(patterns.iter().map(String::as_str));
        let bytes = self.command("metadata lookup", root, &args, cancel).await?;
        Ok(std::str::from_utf8(&bytes)
            .context("local Git returned invalid metadata encoding")?
            .to_owned())
    }

    pub(super) async fn resolve_target(
        &self,
        repository: GitHubRepositorySlug,
        branch: Option<String>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<GitRunTarget> {
        let scratch = self.scratch_repository(cancel).await?;
        let root = scratch.path();
        let (branch, sha) = if let Some(branch) = branch {
            let reference = format!("refs/heads/{branch}");
            let records = self
                .records(root, &repository, std::slice::from_ref(&reference), cancel)
                .await?;
            let sha = exact_record(&records, &reference)?.context("target branch was not found")?;
            (branch, sha)
        } else {
            let records = self
                .records(root, &repository, &["HEAD".into()], cancel)
                .await?;
            default_target_branch(&records)?
        };
        let target = GitRunTarget {
            repo: repository.to_string(),
            branch,
            tag: None,
            sha: Some(sha),
        };
        Ok(target.validate()?.into_target())
    }

    /// Resolve `revision` to a commit SHA using metadata lookups run from
    /// `root`, an initialized scratch repository.
    async fn resolve_revision(
        &self,
        root: &Path,
        repository: &GitHubRepositorySlug,
        revision: &RemoteWorkflowRevision,
        cancel: &CancellationToken,
    ) -> anyhow::Result<String> {
        match revision {
            RemoteWorkflowRevision::Commit(sha) => Ok(sha.clone()),
            RemoteWorkflowRevision::DefaultBranch => {
                let records = self
                    .records(root, repository, &["HEAD".into()], cancel)
                    .await?;
                Ok(default_head(&records)?.1)
            }
            RemoteWorkflowRevision::Branch(reference) => {
                let records = self
                    .records(root, repository, std::slice::from_ref(reference), cancel)
                    .await?;
                exact_record(&records, reference)?.context(REF_NOT_FOUND)
            }
            RemoteWorkflowRevision::Tag(reference) => {
                let records = self
                    .records(root, repository, &tag_patterns(reference), cancel)
                    .await?;
                tag_commit(&records, reference)?.context(REF_NOT_FOUND)
            }
            RemoteWorkflowRevision::Name(name) => {
                let branch = format!("refs/heads/{name}");
                let tag = format!("refs/tags/{name}");
                let mut patterns = vec![branch.clone()];
                patterns.extend(tag_patterns(&tag));
                let records = self.records(root, repository, &patterns, cancel).await?;
                resolve_name(&records, &branch, &tag)
            }
        }
    }

    pub(super) async fn collect(
        &self,
        repository: GitHubRepositorySlug,
        selector: PathBuf,
        revision: RemoteWorkflowRevision,
        cancel: CancellationToken,
    ) -> anyhow::Result<CollectedWorkflowClosure> {
        let checkout = self.scratch_repository(&cancel).await?;
        let sha = self
            .resolve_revision(checkout.path(), &repository, &revision, &cancel)
            .await?;
        self.collect_checkout(repository, selector, sha, checkout, cancel)
            .await
    }

    async fn collect_checkout(
        &self,
        repository: GitHubRepositorySlug,
        selector: PathBuf,
        sha: String,
        checkout: tempfile::TempDir,
        cancel: CancellationToken,
    ) -> anyhow::Result<CollectedWorkflowClosure> {
        self.checkout(&repository, &sha, checkout.path(), &cancel)
            .await?;
        // Moving the directory into the blocking task keeps it alive even if
        // the outer future is dropped. Collection is not interruptible; finish
        // it and clean up before reporting cancellation.
        let collection_cancel = cancel.clone();
        let closure = task::spawn_blocking(move || {
            if collection_cancel.is_cancelled() {
                return Err(RemoteWorkflowError::Cancelled.into());
            }
            fabro_manifest::collect_workflow_versions(&selector, checkout.path())
                .map_err(anyhow::Error::new)
        })
        .await
        .context("workflow collection task failed")??;
        if cancel.is_cancelled() {
            return Err(RemoteWorkflowError::Cancelled.into());
        }
        Ok(closure)
    }

    /// Fetch and check out `sha` into `root`, an initialized scratch
    /// repository.
    async fn checkout(
        &self,
        repository: &GitHubRepositorySlug,
        sha: &str,
        root: &Path,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        self.command(
            "fetch",
            root,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                "--no-tags",
                "--no-recurse-submodules",
                &repository.https_url(),
                sha,
            ],
            cancel,
        )
        .await?;
        let kind = self
            .command("object inspection", root, &["cat-file", "-t", sha], cancel)
            .await?;
        if kind != b"commit\n" {
            bail!("the selected source SHA is not a commit");
        }
        // The highest-precedence attributes file prevents repository attributes
        // from invoking configured filters or rewriting the committed source bytes.
        fs::create_dir_all(root.join(".git/info")).await?;
        fs::write(
            root.join(".git/info/attributes"),
            "* -filter -text -ident -working-tree-encoding\n",
        )
        .await?;
        self.command(
            "checkout",
            root,
            &[
                "-c",
                &format!("core.worktree={}", root.display()),
                "checkout",
                "--quiet",
                "--detach",
                sha,
                "--",
            ],
            cancel,
        )
        .await?;
        let head = self
            .command(
                "checkout verification",
                root,
                &["rev-parse", "--verify", "HEAD"],
                cancel,
            )
            .await?;
        if head != format!("{sha}\n").as_bytes() {
            bail!("workflow checkout did not match the selected commit");
        }
        Ok(())
    }
}

fn exact_record(records: &str, reference: &str) -> anyhow::Result<Option<String>> {
    let mut found = None;
    for line in records.lines() {
        let Some((value, name)) = line.split_once('\t') else {
            continue;
        };
        if name != reference || value.starts_with("ref: ") {
            continue;
        }
        let sha = repository::normalize_git_commit_sha(value)
            .context("invalid Git metadata commit SHA")?;
        if found.as_ref().is_some_and(|previous| previous != &sha) {
            bail!("conflicting Git metadata records");
        }
        found = Some(sha);
    }
    Ok(found)
}

fn default_head(records: &str) -> anyhow::Result<(String, String)> {
    let mut branch = None;
    for line in records.lines() {
        if let Some(value) = line
            .strip_prefix("ref: refs/heads/")
            .and_then(|line| line.strip_suffix("\tHEAD"))
        {
            if !repository::is_valid_github_ref_selector(value) {
                bail!("remote default HEAD does not name a valid branch");
            }
            if branch.is_some() {
                bail!("ambiguous remote default HEAD");
            }
            branch = Some(value.to_owned());
        }
    }
    Ok((
        branch.context("remote default HEAD must name a branch")?,
        exact_record(records, "HEAD")?.context("remote default HEAD has no commit")?,
    ))
}

/// The remote default branch as a run target. `GitRunTarget` requires a bare
/// working branch name, which is stricter than the ref grammar `default_head`
/// accepts for workflow acquisition; report the mismatch with the flag that
/// resolves it instead of a generic branch-grammar error.
fn default_target_branch(records: &str) -> anyhow::Result<(String, String)> {
    let (branch, sha) = default_head(records)?;
    if !repository::is_valid_git_branch_name(&branch) {
        bail!(
            "remote default branch `{branch}` cannot name a run target branch; pass --target-branch to select a working branch"
        );
    }
    Ok((branch, sha))
}

const REF_NOT_FOUND: &str = "workflow ref was not found; no alternative revision was selected";

/// `ls-remote` patterns for a tag: the tag itself and its peeled commit.
fn tag_patterns(tag: &str) -> [String; 2] {
    [tag.to_owned(), format!("{tag}^{{}}")]
}

/// The commit a tag names, preferring the peeled commit of an annotated tag
/// over the tag object.
fn tag_commit(records: &str, tag: &str) -> anyhow::Result<Option<String>> {
    let Some(sha) = exact_record(records, tag)? else {
        return Ok(None);
    };
    Ok(Some(
        exact_record(records, &format!("{tag}^{{}}"))?.unwrap_or(sha),
    ))
}

/// A bare name may be a branch or a tag; it must be exactly one.
fn resolve_name(records: &str, branch: &str, tag: &str) -> anyhow::Result<String> {
    match (exact_record(records, branch)?, tag_commit(records, tag)?) {
        (Some(_), Some(_)) => bail!(
            "workflow ref is ambiguous between a branch and tag; use refs/heads/... or refs/tags/..."
        ),
        (Some(sha), None) | (None, Some(sha)) => Ok(sha),
        (None, None) => bail!(REF_NOT_FOUND),
    }
}

/// Cooperative Ctrl-C handling for commands that acquire sources with native
/// Git.
///
/// Tokio's Ctrl-C listener permanently replaces the default SIGINT disposition
/// for the process, so it is installed only when native Git is in play, and the
/// command keeps it armed for every phase up to the point where `attach`
/// installs its own listener or the process exits. Interruption cancels owned
/// Git tasks and waits for their cleanup; an in-progress blocking collection
/// must finish first.
#[derive(Clone)]
pub(crate) struct Interruption {
    cancel:  CancellationToken,
    tasks:   TaskTracker,
    listens: bool,
}

impl Interruption {
    /// `native_git` reports whether any selection runs native Git. Without it
    /// the default SIGINT disposition is left untouched and `guard` is a
    /// pass-through.
    pub(crate) fn new(native_git: bool) -> Self {
        Self {
            cancel:  CancellationToken::new(),
            tasks:   TaskTracker::new(),
            listens: native_git,
        }
    }

    pub(crate) fn for_run_args(args: &RunArgs) -> Self {
        Self::new(
            args.workflow_repo.is_some()
                || args.target_repo.is_some()
                || args.target_repo_selector.is_some()
                || args
                    .workflow
                    .as_deref()
                    .is_some_and(|path| super::selection::workflow_shorthand(path).is_some()),
        )
    }

    /// Run `work` to completion, or until Ctrl-C cancels it and every owned
    /// Git task has cleaned up.
    pub(crate) async fn guard<T>(
        &self,
        work: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        if !self.listens {
            return work.await;
        }
        self.guard_with_interruption(work, tokio_signal::ctrl_c())
            .await
    }

    async fn guard_with_interruption<T>(
        &self,
        work: impl Future<Output = anyhow::Result<T>>,
        interruption: impl Future<Output = std::io::Result<()>>,
    ) -> anyhow::Result<T> {
        tokio::select! {
            result = work => result,
            signal = interruption => {
                self.cancel.cancel();
                self.tasks.close();
                self.tasks.wait().await;
                signal.context("failed to listen for interruption")?;
                Err(RemoteWorkflowError::Cancelled.into())
            }
        }
    }

    /// The task owns its child processes and temporary checkout. Dropping the
    /// waiter requests cooperative cleanup, not task abortion; the task keeps
    /// running until its Git children are reaped and its files are removed.
    pub(super) async fn owned<T: Send + 'static, TFuture>(
        &self,
        work: impl FnOnce(CancellationToken) -> TFuture + Send + 'static,
    ) -> anyhow::Result<T>
    where
        TFuture: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let cancel = self.cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        self.tasks
            .spawn(work(cancel.clone()))
            .await
            .context("local Git task failed")?
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "hermetic Git fixtures and fake executables use synchronous file setup"
)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt as _;
    #[cfg(windows)]
    use std::os::windows::process::CommandExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(unix)]
    use nix::sys::signal::{self, Signal};
    #[cfg(unix)]
    use nix::sys::stat::Mode;
    #[cfg(unix)]
    use nix::unistd;
    use tokio::time;

    use super::super::test_support::{commit_all, write_workflow};
    use super::*;

    #[test]
    fn shorthand_acquisition_owns_interruption_but_local_paths_do_not() {
        for (flags, listens) in [
            (vec!["acme/workflows:review"], true),
            (vec!["review", "--target", "acme/app@main"], true),
            (vec!["./acme/workflows:review"], false),
            (vec!["review", "--target-from", "."], false),
        ] {
            let args = super::super::test_support::parse_run_args(flags).unwrap();
            assert_eq!(Interruption::for_run_args(&args).listens, listens);
        }
    }

    /// A path embedded in Git configuration or a Git shell command uses `/`.
    /// Git's config parser consumes backslashes as escapes, and a shell command
    /// does not preserve a native Windows path in that context. Ordinary process
    /// arguments and environment values deliberately keep their native form.
    fn git_config_path(path: &Path) -> String {
        path.to_str().unwrap().replace('\\', "/")
    }

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) {
        const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; $null = New-Item -ItemType Junction -Path $env:FABRO_JUNCTION_LINK -Target $env:FABRO_JUNCTION_TARGET";
        let system_root = std::env::var_os("SystemRoot").expect("Windows system root");
        let power_shell = Path::new(&system_root)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let output = std::process::Command::new(power_shell)
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("FABRO_JUNCTION_LINK", link)
            .env("FABRO_JUNCTION_TARGET", target)
            .output()
            .expect("PowerShell creates the junction");
        assert!(
            output.status.success(),
            "junction creation failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    struct Fixture {
        root: tempfile::TempDir,
        repo: git2::Repository,
        git:  NativeGit,
        sha:  String,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let repo_dir = root.path().join("source");
            let repo = git2::Repository::init_opts(
                &repo_dir,
                git2::RepositoryInitOptions::new().initial_head("trunk"),
            )
            .unwrap();
            write_workflow(&repo_dir, ".fabro/workflows/review");
            let sha = commit_all(&repo, "workflow");
            let config = root.path().join("gitconfig");
            std::fs::write(
                &config,
                format!(
                    "[url \"file://{}\"]\n    insteadOf = https://github.com/acme/workflows\n",
                    git_config_path(&repo_dir)
                ),
            )
            .unwrap();
            let mut git = NativeGit::new();
            git.environment = vec![
                ("GIT_CONFIG_GLOBAL".into(), config.to_str().unwrap().into()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_CONFIG_COUNT".into(), "0".into()),
            ];
            Self {
                root,
                repo,
                git,
                sha,
            }
        }

        fn repository() -> GitHubRepositorySlug {
            "acme/workflows".parse().unwrap()
        }
    }

    #[tokio::test]
    async fn remote_workflow_cleanup_preserves_sibling_identity_and_disables_filters_hooks() {
        let fixture = Fixture::new();
        let source = fixture.repo.workdir().unwrap();
        let child = source.join(".fabro/workflows/child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(
            child.join("workflow.fabro"),
            "digraph Child { start [shape=Mdiamond] exit [shape=Msquare] start -> exit }",
        )
        .unwrap();
        std::fs::write(source.join(".fabro/workflows/review/workflow.fabro"), "digraph Root { start [shape=Mdiamond] exit [shape=Msquare] child [shape=house, stack.child_workflow=\"../child/workflow.fabro\"] start -> child -> exit }").unwrap();
        std::fs::write(source.join(".gitattributes"), "*.fabro filter=fixture\n").unwrap();
        let config_path = fixture.root.path().join("gitconfig");
        let mut config = git2::Config::open(&config_path).unwrap();
        let sentinel = fixture.root.path().join("executed");
        let hooks = fixture.root.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(
            hooks.join("post-checkout"),
            format!("#!/bin/sh\ntouch '{}'\n", git_config_path(&sentinel)),
        )
        .unwrap();
        // The 0o755 is how Git on Unix decides a hook is runnable at all. There
        // is no Windows equivalent and none is needed: measured against Git for
        // Windows 2.56, an extension-less `post-checkout` holding a `#!/bin/sh`
        // body runs from a file written with default permissions, because Git
        // executes hooks through its own shell. What does NOT work on Windows is
        // naming the hook `post-checkout.cmd` - Git looks up the exact name, so
        // the PATHEXT-visible file is never considered. The positive control
        // below is what proves this fixture is hostile on whichever platform is
        // running it, rather than quietly never firing.
        #[cfg(unix)]
        std::fs::set_permissions(
            hooks.join("post-checkout"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        // The fsmonitor hook runs during checkout even with hooksPath disabled.
        std::fs::write(
            hooks.join("fsmonitor"),
            format!(
                "#!/bin/sh\ntouch '{}'\nprintf 'token\\0/\\0'\n",
                git_config_path(&sentinel)
            ),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            hooks.join("fsmonitor"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        config
            .set_str("core.hooksPath", &git_config_path(&hooks))
            .unwrap();
        // The value is executed as a shell command by Git, so its path uses the
        // same config-text form as the other fixtures.
        config
            .set_str(
                "core.fsmonitor",
                &git_config_path(&hooks.join("fsmonitor")),
            )
            .unwrap();
        config
            .set_str(
                "filter.fixture.smudge",
                &format!("touch '{}'; cat", git_config_path(&sentinel)),
            )
            .unwrap();
        let sha = commit_all(&fixture.repo, "update workflow");
        let local = fabro_manifest::collect_workflow_versions(Path::new("review"), source).unwrap();
        assert_eq!(local.versions().count(), 2);

        // Positive control. Every `assert!(!sentinel.exists())` below is only
        // worth reading if this hostile configuration would actually have fired
        // on the platform running the test, so clone once with plain Git - the
        // same global config, none of Fabro's `-c` flags - and require the
        // sentinel. Measured on Git for Windows 2.56: the extension-less
        // `post-checkout` and `core.fsmonitor` both fire unguarded and both go
        // silent under Fabro's flags; a hook named `post-checkout.cmd` never
        // fires anywhere, because Git looks the hook up by exact name, which is
        // why the fixture does not use that name.
        {
            let control = fixture.root.path().join("control-checkout");
            let _ = std::fs::remove_dir_all(&control);
            let status = std::process::Command::new("git")
                .current_dir(fixture.root.path())
                .args([
                    "clone",
                    "-q",
                    source.to_str().expect("utf-8 path"),
                    control.to_str().expect("utf-8 path"),
                ])
                .env("GIT_CONFIG_GLOBAL", config_path.to_str().expect("utf-8 path"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .expect("a Git to run the control with");
            assert!(status.success(), "the control clone failed: {status}");
            assert!(
                sentinel.exists(),
                "the hostile hook/fsmonitor/filter configuration did not fire without Fabro's \
                 Git flags, so the assertions below would pass vacuously on this platform"
            );
            std::fs::remove_file(&sentinel).expect("control sentinel removed");
            let _ = std::fs::remove_dir_all(&control);
        }

        let cancel = CancellationToken::new();
        for selector in [
            "review",
            ".fabro/workflows/review/workflow.fabro",
            "missing",
        ] {
            let checkout = fixture.git.scratch_repository(&cancel).await.unwrap();
            let checkout_path = checkout.path().to_path_buf();
            let result = fixture
                .git
                .collect_checkout(
                    Fixture::repository(),
                    selector.into(),
                    sha.clone(),
                    checkout,
                    CancellationToken::new(),
                )
                .await;
            assert!(!checkout_path.exists());
            if selector == "missing" {
                assert!(result.is_err());
            } else {
                let remote = result.unwrap();
                assert_eq!(local.root_id(), remote.root_id());
                assert_eq!(
                    local.versions().map(|(id, _)| id).collect::<Vec<_>>(),
                    remote.versions().map(|(id, _)| id).collect::<Vec<_>>()
                );
            }
            assert!(!sentinel.exists());
        }
        let checkout = fixture.git.scratch_repository(&cancel).await.unwrap();
        let path = checkout.path().to_path_buf();
        assert!(
            fixture
                .git
                .collect_checkout(
                    Fixture::repository(),
                    "review".into(),
                    "1111111111111111111111111111111111111111".into(),
                    checkout,
                    cancel
                )
                .await
                .is_err()
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn remote_workflow_tolerates_symlinks_the_selected_workflow_never_reads() {
        let fixture = Fixture::new();
        let source = fixture.repo.workdir().unwrap();
        // Submodule-style dangling links and links outside the checkout are
        // common in workflow repositories and irrelevant to the selection.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../missing-submodule", source.join("vendor")).unwrap();
            std::os::unix::fs::symlink("/usr/local/lib/node_modules", source.join("tools"))
                .unwrap();
            let sha = commit_all(&fixture.repo, "add links");
            let local =
                fabro_manifest::collect_workflow_versions(Path::new("review"), source).unwrap();
            let remote = fixture
                .git
                .collect(
                    Fixture::repository(),
                    "review".into(),
                    RemoteWorkflowRevision::Commit(sha),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(local.root_id(), remote.root_id());
        }
        #[cfg(windows)]
        {
            // Git for Windows does not preserve directory junctions from a
            // repository tree. Add native reparse points to the actual remote
            // checkout boundary before running the same collector.
            let host = tempfile::tempdir().unwrap();
            std::fs::create_dir(host.path().join("vendor")).unwrap();
            std::fs::create_dir(host.path().join("tools")).unwrap();
            let cancel = CancellationToken::new();
            let checkout = fixture.git.scratch_repository(&cancel).await.unwrap();
            fixture
                .git
                .checkout(&Fixture::repository(), &fixture.sha, checkout.path(), &cancel)
                .await
                .unwrap();
            create_junction(&checkout.path().join("vendor"), &host.path().join("vendor"));
            create_junction(&checkout.path().join("tools"), &host.path().join("tools"));
            std::fs::remove_dir(host.path().join("vendor")).unwrap();
            assert!(checkout.path().join("vendor").symlink_metadata().is_ok());
            assert!(!checkout.path().join("vendor").exists());
            let local = fabro_manifest::collect_workflow_versions(Path::new("review"), source)
                .unwrap();
            let remote = fabro_manifest::collect_workflow_versions(
                Path::new("review"),
                checkout.path(),
            )
            .unwrap();
            assert_eq!(local.root_id(), remote.root_id());
        }
    }

    #[tokio::test]
    async fn remote_workflow_rejects_toml_symlink_before_reading_host_content() {
        let fixture = Fixture::new();
        #[cfg(unix)]
        {
            let host = tempfile::tempdir().unwrap();
            let fifo = host.path().join("host.toml");
            // Any accidental read blocks: there is deliberately no writer. The
            // successful containment error proves rejection before TOML loading.
            unistd::mkfifo(&fifo, Mode::S_IRUSR).unwrap();
            let path = fixture
                .repo
                .workdir()
                .unwrap()
                .join(".fabro/workflows/review/workflow.toml");
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&fifo, path).unwrap();
            let sha = commit_all(&fixture.repo, "update workflow");
            let error = fixture
                .git
                .collect(
                    Fixture::repository(),
                    "review".into(),
                    RemoteWorkflowRevision::Commit(sha),
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                format!("{error:?}").contains("outside its source root"),
                "{error:?}"
            );
        }
        #[cfg(windows)]
        {
            let host = tempfile::tempdir().unwrap();
            let host_workflow = host.path().join("workflow.toml");
            std::fs::write(&host_workflow, "this host content must not be parsed").unwrap();
            // Hold the host file with exclusive sharing. The Windows metadata
            // open used for canonicalization is still permitted, but reading
            // TOML data is not.
            let _exclusive = std::fs::OpenOptions::new()
                .write(true)
                .share_mode(0)
                .open(&host_workflow)
                .unwrap();
            let cancel = CancellationToken::new();
            let checkout = fixture.git.scratch_repository(&cancel).await.unwrap();
            fixture
                .git
                .checkout(&Fixture::repository(), &fixture.sha, checkout.path(), &cancel)
                .await
                .unwrap();
            let selected = checkout.path().join(".fabro/workflows/review");
            std::fs::remove_file(selected.join("workflow.fabro")).unwrap();
            std::fs::remove_file(selected.join("workflow.toml")).unwrap();
            std::fs::remove_dir(&selected).unwrap();
            create_junction(&selected, host.path());
            let redirected = selected.join("workflow.toml").canonicalize().unwrap();
            assert_eq!(redirected, host_workflow.canonicalize().unwrap());
            let read_error = std::fs::read(&host_workflow).unwrap_err();
            assert_eq!(
                read_error.raw_os_error(),
                Some(32),
                "the host read must fail with ERROR_SHARING_VIOLATION: {read_error:?}"
            );
            let error = fabro_manifest::collect_workflow_versions(
                Path::new("review"),
                checkout.path(),
            )
            .unwrap_err();
            assert!(
                format!("{error:?}").contains("outside its source root"),
                "{error:?}"
            );
        }
    }

    // Publish a complete, newline-free PID before cancellation can kill the writer.
    const WINDOWS_SLEEPER: &str = r#"
$startInfo = New-Object System.Diagnostics.ProcessStartInfo
$startInfo.FileName = Join-Path $PSHOME 'powershell.exe'
$startInfo.Arguments = '-NoProfile -NonInteractive -Command "Start-Sleep -Seconds 60"'
$startInfo.UseShellExecute = $false
$child = [System.Diagnostics.Process]::Start($startInfo)
$pidPath = Join-Path $PWD 'pid.tmp'
[IO.File]::WriteAllText($pidPath, [string]$child.Id, [Text.Encoding]::ASCII)
Move-Item -LiteralPath $pidPath -Destination (Join-Path $PWD 'pid') -Force
$child.WaitForExit()
"#;

    #[tokio::test]
    async fn remote_workflow_dropped_waiter_cancels_child_before_checkout_cleanup() {
        // Same fixture shape as `remote_workflow_timeout_and_cancel_reap_owned_
        // children`: the Windows arm records a grandchild's pid so the assertion
        // is about the whole tree, which is Fabro's job-object work in progress.
        let (fake, git) = fake_git(
            "printf '%s' $$ > pid; exec /bin/sleep 60",
            WINDOWS_SLEEPER,
        );
        let checkout = tempfile::tempdir().unwrap();
        let path = checkout.path().to_path_buf();
        let worker = tokio::spawn(async move {
            Interruption::new(true)
                .owned(move |cancel| async move {
                    git.collect_checkout(
                        "acme/workflows".parse().unwrap(),
                        "review".into(),
                        "1111111111111111111111111111111111111111".into(),
                        checkout,
                        cancel,
                    )
                    .await
                })
                .await
        });
        time::timeout(Duration::from_secs(5), async {
            while !path.join("pid").exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let pid: u32 = std::fs::read_to_string(path.join("pid"))
            .unwrap()
            .parse()
            .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        time::timeout(Duration::from_secs(5), async {
            while path.exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!fabro_proc::process_exists(pid));
        drop(fake);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_workflow_guard_cancels_owned_tasks_and_waits_for_cleanup_on_ctrl_c() {
        let interruption = Interruption::new(true);
        let cleaned = Arc::new(AtomicBool::new(false));
        let result: anyhow::Result<()> = interruption
            .guard({
                let interruption = interruption.clone();
                let cleaned = Arc::clone(&cleaned);
                async move {
                    interruption
                        .owned(move |cancel| async move {
                            signal::raise(Signal::SIGINT).unwrap();
                            cancel.cancelled().await;
                            // Cleanup after cancellation must finish before
                            // `guard` reports the interruption.
                            time::sleep(Duration::from_millis(200)).await;
                            cleaned.store(true, Ordering::SeqCst);
                            Ok(())
                        })
                        .await
                }
            })
            .await;
        assert!(matches!(
            result.unwrap_err().downcast_ref::<RemoteWorkflowError>(),
            Some(RemoteWorkflowError::Cancelled)
        ));
        assert!(cleaned.load(Ordering::SeqCst));
        assert_eq!(
            Interruption::new(false)
                .guard(async { Ok::<_, anyhow::Error>(7) })
                .await
                .unwrap(),
            7
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn remote_workflow_guard_cancels_owned_tasks_and_waits_for_cleanup_on_ctrl_c() {
        let interruption = Interruption::new(true);
        let cleaned = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let result: anyhow::Result<()> = interruption
            .guard_with_interruption(
                {
                    let interruption = interruption.clone();
                    let cleaned = Arc::clone(&cleaned);
                    async move {
                        interruption
                            .owned(move |cancel| async move {
                                started_tx.send(()).unwrap();
                                cancel.cancelled().await;
                                time::sleep(Duration::from_millis(200)).await;
                                cleaned.store(true, Ordering::SeqCst);
                                Ok(())
                            })
                            .await
                    }
                },
                async move {
                    started_rx
                        .await
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    Ok(())
                },
            )
            .await;
        assert!(matches!(
            result.unwrap_err().downcast_ref::<RemoteWorkflowError>(),
            Some(RemoteWorkflowError::Cancelled)
        ));
        assert!(cleaned.load(Ordering::SeqCst));
        assert_eq!(
            Interruption::new(false)
                .guard(async { Ok::<_, anyhow::Error>(7) })
                .await
                .unwrap(),
            7
        );
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_workflow_windows_ctrl_c_binding_uses_isolated_console() {
        const CHILD_ENV: &str = "FABRO_REMOTE_WORKFLOW_CTRL_C_CHILD";
        const PARENT_ENV: &str = "FABRO_REMOTE_WORKFLOW_CTRL_C_PARENT";
        // Bounded, machine-local diagnostics written only under the
        // disposable fixture root: progress markers, the sender's captured
        // output, and its exit code. No environment values or paths beyond
        // the fixture root itself.
        async fn mark(root: &Path, stage: &str) {
            use std::io::Write as _;
            let line = format!("{} {}\n", std::process::id(), stage);
            // Bounded: one fixture, at most a few lines; creation never
            // contends because the sender signals only after "started".
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("progress"));
            if let Ok(mut file) = file {
                let _ = file.write_all(line.as_bytes());
            }
        }

        const SIGNAL_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$source = @'
using System;
using System.Runtime.InteropServices;
public static class FabroConsoleControl {
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern uint GetConsoleProcessList([Out] uint[] processIds, uint processCount);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GenerateConsoleCtrlEvent(uint eventType, uint processGroupId);

    public static uint[] GetAttachedProcessIds() {
        uint[] processIds = new uint[16];
        uint count = GetConsoleProcessList(processIds, (uint)processIds.Length);
        if (count == 0 || count > processIds.Length) {
            throw new InvalidOperationException("console membership could not be read exactly");
        }
        Array.Resize(ref processIds, (int)count);
        return processIds;
    }
}
'@
Add-Type -TypeDefinition $source
$attached = [FabroConsoleControl]::GetAttachedProcessIds()
Write-Output ("membership=" + ($attached -join ','))
$childId = [uint32]$env:FABRO_REMOTE_WORKFLOW_CTRL_C_CHILD_PID
$parentId = [uint32]$env:FABRO_REMOTE_WORKFLOW_CTRL_C_PARENT
$senderId = [uint32]$PID
if ($attached.Length -ne 2 -or $attached -notcontains $childId -or $attached -notcontains $senderId -or $attached -contains $parentId) {
    Write-Output ("membership rejected: expected exactly {$childId,$senderId} excluding parent $parentId")
    exit 81
}
if (-not [FabroConsoleControl]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)) {
    Write-Output ("SetConsoleCtrlHandler failed: " + [Runtime.InteropServices.Marshal]::GetLastWin32Error())
    exit [Runtime.InteropServices.Marshal]::GetLastWin32Error()
}
if (-not [FabroConsoleControl]::GenerateConsoleCtrlEvent(0, 0)) {
    Write-Output ("GenerateConsoleCtrlEvent failed: " + [Runtime.InteropServices.Marshal]::GetLastWin32Error())
    exit [Runtime.InteropServices.Marshal]::GetLastWin32Error()
}
Write-Output "signal generated"
"#;

        // A spawned process that is killed and reaped even when the future
        // awaiting it is dropped: cancellation of the work by `guard` must
        // not leave the sender orphaned in the disposable console.
        struct SenderGuard(std::process::Child);

        impl Drop for SenderGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        async fn send_ctrl_c_inside_isolated_console(
            root: &Path,
            script: &str,
            parent_id: &str,
        ) -> anyhow::Result<()> {
            let system_root =
                std::env::var_os("SystemRoot").expect("Windows system root is available");
            let power_shell = Path::new(&system_root)
                .join("System32/WindowsPowerShell/v1.0/powershell.exe");
            let sender = std::process::Command::new(power_shell)
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .env("FABRO_REMOTE_WORKFLOW_CTRL_C_CHILD_PID", std::process::id().to_string())
                .env("FABRO_REMOTE_WORKFLOW_CTRL_C_PARENT", parent_id)
                .creation_flags(0x0000_0200)
                .stdin(std::process::Stdio::null())
                .stdout(std::fs::File::create(root.join("sender-out")).expect("sender stdout log"))
                .stderr(std::fs::File::create(root.join("sender-err")).expect("sender stderr log"))
                .spawn()?;
            let mut sender = SenderGuard(sender);
            mark(root, "sender-spawned").await;
            for _ in 0..400 {
                if let Some(status) = sender.0.try_wait()? {
                    mark(root, &format!("sender-exited {status}")).await;
                    anyhow::ensure!(
                        status.success(),
                        "isolated Ctrl-C delivery or exact console membership check failed: \
                         {status}; see sender-out"
                    );
                    return Ok(());
                }
                time::sleep(Duration::from_millis(10)).await;
            }
            mark(root, "sender-timeout").await;
            drop(sender);
            anyhow::bail!("isolated console sender did not finish in time");
        }

        if let Some(path) = std::env::var_os(CHILD_ENV) {
            // A launcher can pass its ignore-Ctrl-C flag to a child even
            // when the child gets a new console. Reset only this fixture.
            #[expect(unsafe_code, reason = "Win32 console control in the isolated test child")]
            // SAFETY: A null handler and FALSE restore Ctrl-C delivery
            // for the calling process without installing a callback.
            let enabled = unsafe {
                windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0)
            };
            assert_ne!(enabled, 0, "{}", std::io::Error::last_os_error());
            let root = PathBuf::from(path);
            let cleaned = root.join("cleaned");
            let parent_id = std::env::var(PARENT_ENV)
                .expect("isolated console child received its parent's process id");
            let interruption = Interruption::new(true);
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let work = {
                let interruption = interruption.clone();
                let root = root.clone();
                async move {
                    let owned = interruption.owned({
                        // Owned gets its own clone: `root` stays usable
                        // for the select arm's markers below.
                        let root = root.clone();
                        move |cancel| async move {
                            started_tx.send(()).unwrap();
                            cancel.cancelled().await;
                            mark(&root, "cancel-seen").await;
                            time::sleep(Duration::from_millis(200)).await;
                            std::fs::write(&cleaned, b"cleaned").unwrap();
                            mark(&root, "cleanup-done").await;
                            Ok(())
                        }
                    });
                    tokio::pin!(owned);
                    tokio::select! {
                        result = &mut owned => result,
                        started = started_rx => {
                            started.map_err(anyhow::Error::new)?;
                            mark(&root, "started").await;
                            if let Err(error) =
                                send_ctrl_c_inside_isolated_console(&root, SIGNAL_SCRIPT, &parent_id)
                                    .await
                            {
                                mark(&root, "sender-failed, unwinding owned").await;
                                interruption.cancel.cancel();
                                interruption.tasks.close();
                                interruption.tasks.wait().await;
                                return Err(error);
                            }
                            mark(&root, "signal-sent").await;
                            owned.await
                        }
                    }
                }
            };
            mark(&root, "guard-begin").await;
            let result = interruption.guard(work).await;
            mark(&root, "guard-returned").await;
            assert!(matches!(
                result.unwrap_err().downcast_ref::<RemoteWorkflowError>(),
                Some(RemoteWorkflowError::Cancelled)
            ));
            assert!(root.join("cleaned").exists());
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let cleaned = root.path().join("cleaned");
        let test_name = "commands::run::remote_workflow::tests::remote_workflow_windows_ctrl_c_binding_uses_isolated_console";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(test_name)
            .env(CHILD_ENV, root.path())
            .env(PARENT_ENV, std::process::id().to_string())
            .creation_flags(0x0000_0010)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("disposable Ctrl-C test process starts with its own console");

        let mut child_status = None;
        for _ in 0..800 {
            if let Some(status) = child.try_wait().unwrap() {
                child_status = Some(status);
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        let read_root = |name: &str| -> String {
            std::fs::read_to_string(root.path().join(name)).unwrap_or_default()
        };
        let progress = read_root("progress");
        let Some(child_status) = child_status else {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "isolated Ctrl-C child did not finish in time; progress:\n{progress}\nsender:\n{}",
                read_root("sender-out")
            );
        };
        let diagnostics = format!(
            "progress:\n{progress}\nsender-out:\n{}\nsender-err:\n{}",
            read_root("sender-out"),
            read_root("sender-err")
        );
        assert!(
            child_status.success(),
            "isolated child failed: {child_status}; {diagnostics}"
        );
        assert!(
            cleaned.exists(),
            "child cleanup finished before guard returned; {diagnostics}"
        );
    }

    #[tokio::test]
    async fn remote_workflow_resolves_exact_default_branches_tags_and_commits() {
        let fixture = Fixture::new();
        let object = fixture.repo.revparse_single("HEAD").unwrap();
        fixture
            .repo
            .branch("topic/slash", object.as_commit().unwrap(), false)
            .unwrap();
        fixture
            .repo
            .tag_lightweight("light", &object, false)
            .unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.test").unwrap();
        fixture
            .repo
            .tag("annotated", &object, &signature, "release", false)
            .unwrap();
        let cancel = CancellationToken::new();
        let scratch = fixture.git.scratch_repository(&cancel).await.unwrap();
        for reference in [
            None,
            Some("HEAD"),
            Some("trunk"),
            Some("topic/slash"),
            Some("light"),
            Some("annotated"),
            Some("refs/heads/trunk"),
            Some("refs/tags/annotated"),
            Some(fixture.sha.as_str()),
        ] {
            let revision = RemoteWorkflowRevision::parse(reference).unwrap();
            assert_eq!(
                fixture
                    .git
                    .resolve_revision(scratch.path(), &Fixture::repository(), &revision, &cancel)
                    .await
                    .unwrap(),
                fixture.sha
            );
        }
        fixture
            .repo
            .tag_lightweight("trunk", &object, false)
            .unwrap();
        assert!(
            fixture
                .git
                .resolve_revision(
                    scratch.path(),
                    &Fixture::repository(),
                    &RemoteWorkflowRevision::Name("trunk".into()),
                    &cancel
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        for reference in ["missing", "refs/tags/missing", "refs/heads/missing"] {
            assert!(
                fixture
                    .git
                    .resolve_revision(
                        scratch.path(),
                        &Fixture::repository(),
                        &RemoteWorkflowRevision::parse(Some(reference)).unwrap(),
                        &cancel
                    )
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("was not found"),
                "{reference}"
            );
        }
        let target = fixture
            .git
            .resolve_target(Fixture::repository(), None, &cancel)
            .await
            .unwrap();
        assert_eq!(target.branch, "trunk");
        assert_eq!(target.sha.as_deref(), Some(fixture.sha.as_str()));
        assert_eq!(
            fixture
                .git
                .resolve_target(Fixture::repository(), Some("topic/slash".into()), &cancel)
                .await
                .unwrap()
                .branch,
            "topic/slash"
        );
        for branch in [
            "missing",
            "annotated",
            "HEAD",
            fixture.sha.as_str(),
            "refs/heads/trunk",
        ] {
            assert!(
                fixture
                    .git
                    .resolve_target(Fixture::repository(), Some(branch.into()), &cancel)
                    .await
                    .is_err()
            );
        }
        // Metadata-only target resolution never creates a checkout directory.
        assert_eq!(std::fs::read_dir(fixture.root.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn remote_workflow_same_bytes_have_same_ids_and_no_lookup_fallback() {
        let fixture = Fixture::new();
        let local = fabro_manifest::collect_workflow_versions(
            Path::new("review"),
            fixture.repo.workdir().unwrap(),
        )
        .unwrap();
        let remote = fixture
            .git
            .collect(
                Fixture::repository(),
                "review".into(),
                RemoteWorkflowRevision::DefaultBranch,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(local.root_id(), remote.root_id());
        let before: Vec<_> = local.versions().map(|(id, _)| id).collect();
        assert_eq!(
            before,
            remote.versions().map(|(id, _)| id).collect::<Vec<_>>()
        );
        assert!(
            fixture
                .git
                .collect(
                    Fixture::repository(),
                    "missing".into(),
                    RemoteWorkflowRevision::DefaultBranch,
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn remote_workflow_fetches_observed_commit_after_branch_moves() {
        let fixture = Fixture::new();
        let cancel = CancellationToken::new();
        let checkout = fixture.git.scratch_repository(&cancel).await.unwrap();
        let captured = fixture
            .git
            .resolve_revision(
                checkout.path(),
                &Fixture::repository(),
                &RemoteWorkflowRevision::DefaultBranch,
                &cancel,
            )
            .await
            .unwrap();
        let parent = fixture
            .repo
            .revparse_single("HEAD")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.test").unwrap();
        let next = fixture
            .repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "move branch",
                &parent.tree().unwrap(),
                &[&parent],
            )
            .unwrap();
        assert_ne!(next.to_string(), captured);
        fixture
            .git
            .checkout(&Fixture::repository(), &captured, checkout.path(), &cancel)
            .await
            .unwrap();
        assert_eq!(
            git2::Repository::open(checkout.path())
                .unwrap()
                .head()
                .unwrap()
                .target()
                .unwrap()
                .to_string(),
            captured
        );
        assert!(
            fixture
                .git
                .checkout(
                    &Fixture::repository(),
                    "1111111111111111111111111111111111111111",
                    checkout.path(),
                    &cancel
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn remote_workflow_default_target_branch_requires_a_working_branch_name() {
        let sha = "1234567890123456789012345678901234567890";
        for (head, valid) in [
            ("trunk", true),
            ("topic/slash", true),
            ("heads/main", false),
            ("tags/release", false),
            (sha, false),
        ] {
            let records = format!("ref: refs/heads/{head}\tHEAD\n{sha}\tHEAD\n");
            assert_eq!(default_head(&records).unwrap().0, head);
            let target = default_target_branch(&records);
            assert_eq!(target.is_ok(), valid, "{head}");
            if !valid {
                assert!(target.unwrap_err().to_string().contains("--target-branch"));
            }
        }
    }

    #[test]
    fn remote_workflow_matches_records_exactly() {
        let sha = "1234567890123456789012345678901234567890";
        assert!(
            resolve_name(
                &format!("{sha}\trefs/heads/nested/main\n"),
                "refs/heads/main",
                "refs/tags/main"
            )
            .is_err()
        );
    }

    /// A fake Git for tests that control what Git prints, exits or spawns: a
    /// shell script on Unix and an explicit PowerShell file on Windows.
    ///
    /// The fixture is named through `NativeGit::program` by absolute path rather
    /// than shadowed on `PATH`. That is not a style choice - measured on this
    /// host, a PATH-provided `git` or `git.cmd` is never chosen by
    /// `Command::new("git")` on Windows (the lookup happens in the calling
    /// process and appends `.exe` without consulting `PATHEXT`), so the old
    /// fixture would have driven the installed Git while asserting nothing about
    /// the fake. The Windows fixture is an explicit `.ps1` file so Git
    /// arguments do not pass through batch command-line parsing.
    fn fake_git(unix_body: &str, windows_body: &str) -> (tempfile::TempDir, NativeGit) {
        // Exactly one body is read on a given platform; both are kept as
        // parameters so every call site states both forms side by side.
        #[cfg(windows)]
        let _ = unix_body;
        #[cfg(not(windows))]
        let _ = windows_body;

        let root = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let path = root.path().join("git.ps1");
        #[cfg(not(windows))]
        let path = root.path().join("git");

        #[cfg(windows)]
        std::fs::write(&path, windows_body).unwrap();
        #[cfg(not(windows))]
        {
            std::fs::write(&path, format!("#!/bin/sh\n{unix_body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut git = NativeGit::new();
        git.program = Some(path);
        (root, git)
    }

    #[tokio::test]
    async fn remote_workflow_caps_drains_diagnostics_and_preserves_safe_status() {
        let (root, git) = fake_git(
            "i=0; while [ $i -lt 9000 ]; do printf 'sentinel-secret-plain-text\\n'; printf 'sentinel-secret-plain-text\\n' >&2; i=$((i+1)); done; exit 42",
            "1..9000 | ForEach-Object { [Console]::Out.WriteLine('sentinel-secret-plain-text'); [Console]::Error.WriteLine('sentinel-secret-plain-text') }; exit 42",
        );
        let error = git
            .command("fetch", root.path(), &["fetch"], &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(error, RemoteWorkflowError::Process { status, .. } if status.code() == Some(42))
        );
        assert!(!format!("{error:?} {error}").contains("sentinel-secret"));
        let (root, git) = fake_git(
            "i=0; while [ $i -lt 9000 ]; do printf 'metadata-output\\n'; i=$((i+1)); done",
            "1..9000 | ForEach-Object { [Console]::Out.WriteLine('metadata-output') }",
        );
        assert!(matches!(
            git.command(
                "metadata lookup",
                root.path(),
                &["ls-remote"],
                &CancellationToken::new()
            )
            .await
            .unwrap_err(),
            RemoteWorkflowError::OutputLimit
        ));
    }

    #[tokio::test]
    async fn remote_workflow_cancelled_command_never_spawns() {
        let (root, git) = fake_git(
            "printf started > spawned",
            "[IO.File]::WriteAllText((Join-Path $PWD 'spawned'), 'started')",
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = git
            .command("fetch", root.path(), &["fetch"], &cancel)
            .await
            .unwrap_err();
        assert!(matches!(error, RemoteWorkflowError::Cancelled));
        assert!(!root.path().join("spawned").exists());
    }

    #[tokio::test]
    async fn remote_workflow_spawn_failure_preserves_io_source() {
        use std::error::Error as _;

        let (root, git) = fake_git("exit 0", "exit 0");
        let error = git
            .command(
                "fetch",
                &root.path().join("missing"),
                &["fetch"],
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let source = error
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        // CreateProcess reports ERROR_DIRECTORY for a missing working directory.
        #[cfg(windows)]
        assert_eq!(source.kind(), std::io::ErrorKind::NotADirectory);
        #[cfg(not(windows))]
        assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn remote_workflow_timeout_and_cancel_reap_owned_children() {
        for timeout in [true, false] {
            // Unix: the shell records its own pid and `exec` replaces itself with
            // the sleeper, so the recorded pid is exactly the process Fabro must
            // have killed. Windows: the PowerShell fixture starts a second
            // PowerShell, records the grandchild PID, and waits for it. The
            // assertion is identical either way: a cancelled or
            // timed-out command leaves no member of its process tree alive. On
            // Windows that can only hold if Fabro kills the whole tree rather
            // than the direct child, which is the job-object work of W-A1b/W-A4
            // (`ledger/job-object-contract.md`). A failure here is that gap
            // reporting itself, not a fixture fault, and it must not be gated out.
            let (root, mut git) = fake_git(
                "printf '%s' $$ > pid; exec /bin/sleep 60",
                WINDOWS_SLEEPER,
            );
            git.timeout = Duration::from_secs(2);
            let cancel = CancellationToken::new();
            let trigger = async {
                if !timeout {
                    time::timeout(Duration::from_secs(5), async {
                        while !root.path().join("pid").exists() {
                            time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    cancel.cancel();
                }
            };
            let (result, ()) = tokio::join!(
                git.command("fetch", root.path(), &["fetch"], &cancel),
                trigger
            );
            let error = result.unwrap_err();
            assert!(matches!(
                error,
                RemoteWorkflowError::Timeout | RemoteWorkflowError::Cancelled
            ));
            let pid: u32 = std::fs::read_to_string(root.path().join("pid"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(!fabro_proc::process_exists(pid));
        }
    }
}
