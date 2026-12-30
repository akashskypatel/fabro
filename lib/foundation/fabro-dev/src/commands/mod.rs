mod bench_tests;
mod build;
mod docker_build;
mod docs;
mod docs_cli_reference;
mod docs_options_reference;
mod release;
mod spa;
mod spa_check;
mod spa_refresh;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[cfg(windows)]
use std::ffi::OsString;

use anyhow::{Context, Result};
pub(crate) use bench_tests::{BenchTestsArgs, bench_tests};
pub(crate) use build::{BuildArgs, build};
pub(crate) use docker_build::{DockerBuildArgs, docker_build};
pub(crate) use docs::{DocsArgs, docs};
use fabro_util::shell::shell_quote;
#[cfg(windows)]
use fabro_util::{path as program_path, shell_guard};
pub(crate) use release::{ReleaseArgs, release};
pub(crate) use spa::{SpaArgs, spa};

pub(crate) fn workspace_root() -> PathBuf {
    let mut root = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    root.pop();
    root.pop();
    root.pop();
    root
}

pub(crate) fn markdown_cell(value: &str) -> String {
    value
        .replace('|', "\\|")
        .replace('\n', "<br />")
        .trim()
        .to_string()
}

pub(crate) fn replace_generated_region(
    current: &str,
    generated: &str,
    doc_path: &str,
    fence_start: &str,
    fence_end: &str,
) -> Result<String> {
    let start = current
        .find(fence_start)
        .with_context(|| format!("{doc_path} is missing {fence_start}"))?;
    let content_start = start + fence_start.len();
    let relative_end = current[content_start..]
        .find(fence_end)
        .with_context(|| format!("{doc_path} is missing {fence_end}"))?;
    let end = content_start + relative_end;

    let before = &current[..content_start];
    let after = &current[end..];
    Ok(format!("{before}\n{generated}\n{after}"))
}

pub(crate) struct PlannedCommand {
    pub(crate) program:   String,
    pub(crate) args:      Vec<String>,
    pub(crate) unset_env: Vec<String>,
    pub(crate) env:       Vec<(String, String)>,
}

impl PlannedCommand {
    pub(crate) fn new(program: impl Into<String>) -> Self {
        Self {
            program:   program.into(),
            args:      Vec::new(),
            unset_env: Vec::new(),
            env:       Vec::new(),
        }
    }

    pub(crate) fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub(crate) fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub(crate) fn env_remove(mut self, key: impl Into<String>) -> Self {
        self.unset_env.push(key.into());
        self
    }

    pub(crate) fn to_shell_line(&self) -> String {
        let mut parts = Vec::new();

        if !self.unset_env.is_empty() {
            parts.push("unset".to_string());
            parts.extend(self.unset_env.iter().map(shell_arg));
            parts.push("&&".to_string());
        }

        parts.extend(
            self.env
                .iter()
                .map(|(key, value)| format!("{}={}", shell_arg(key), shell_arg(value))),
        );
        parts.push(shell_arg(&self.program));
        parts.extend(self.args.iter().map(shell_arg));
        parts.join(" ")
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "fabro-dev intentionally builds synchronous subprocess commands"
)]
pub(crate) fn command(cwd: &Path, planned: &PlannedCommand) -> Result<Command> {
    #[cfg(windows)]
    let program = guarded_program(cwd, planned)?;
    #[cfg(not(windows))]
    let program = planned.program.clone();

    let mut command = Command::new(program);
    command.current_dir(cwd);
    command.args(&planned.args);
    if planned.program == "cargo" {
        scrub_nested_cargo_env(&mut command);
    }
    for key in &planned.unset_env {
        command.env_remove(key);
    }
    for (key, value) in &planned.env {
        command.env(key, value);
    }
    Ok(command)
}

pub(crate) fn run_command(cwd: &Path, planned: &PlannedCommand) -> Result<()> {
    let status = command(cwd, planned)?
        .status()
        .with_context(|| format!("running {}", planned.to_shell_line()))?;
    if !status.success() {
        anyhow::bail!("command failed with {status}: {}", planned.to_shell_line());
    }

    Ok(())
}

pub(crate) fn capture_command(cwd: &Path, planned: &PlannedCommand) -> Result<Output> {
    command(cwd, planned)?
        .output()
        .with_context(|| format!("running {}", planned.to_shell_line()))
}

#[cfg(windows)]
fn guarded_program(cwd: &Path, planned: &PlannedCommand) -> Result<String> {
    let windows_dir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_default();
    guarded_program_in(cwd, planned, &windows_dir)
}

#[cfg(windows)]
fn guarded_program_in(cwd: &Path, planned: &PlannedCommand, windows_dir: &Path) -> Result<String> {
    let child_has_wsl_markers = effective_child_env_value(planned, "WSL_DISTRO_NAME").is_some()
        || effective_child_env_value(planned, "WSL_INTEROP").is_some();
    if child_has_wsl_markers {
        let decision = shell_guard::decide(None, true, windows_dir, None);
        anyhow::bail!(
            "{}",
            decision
                .refusal_message()
                .expect("WSL marker decisions always refuse")
        );
    }

    let path = effective_child_env_value(planned, "PATH");
    let pathext = effective_child_env_value(planned, "PATHEXT");
    let requested_program = Path::new(&planned.program);
    let resolved = program_path::resolve_program_in(
        requested_program,
        Some(cwd),
        path.as_deref(),
        pathext.as_deref(),
    );
    let Some(resolved) = resolved else {
        if shell_guard::is_guarded_shell_name(requested_program) {
            anyhow::bail!(
                "refusing to run `{}` because its executable path could not be resolved and checked for WSL; use a native Windows command",
                planned.program
            );
        }
        return Ok(planned.program.clone());
    };
    let resolved_final = match program_path::final_path(&resolved) {
        Ok(path) => path,
        Err(error) if shell_guard::is_guarded_shell_name(requested_program) => {
            anyhow::bail!(
                "refusing to run `{}` because its final executable path could not be verified ({error}); use a native Windows command",
                resolved.display()
            );
        }
        Err(_) => return Ok(planned.program.clone()),
    };

    if shell_guard::is_guarded_shell_name(requested_program)
        && !shell_guard::shell_request_matches_final(requested_program, &resolved_final)
    {
        anyhow::bail!(
            "refusing to run '{}' because it resolved to unexpected executable '{}'; use a native Windows command",
            planned.program,
            resolved_final.display()
        );
    }

    let decision = shell_guard::decide(Some(&resolved_final), false, windows_dir, None);
    if let Some(message) = decision.refusal_message() {
        anyhow::bail!("{message}");
    }
    if let shell_guard::ShellGuardDecision::UsePinned(path) = decision {
        return Ok(path.to_string_lossy().into_owned());
    }
    Ok(planned.program.clone())
}

#[cfg(windows)]
fn effective_child_env_value(planned: &PlannedCommand, name: &str) -> Option<OsString> {
    effective_child_env_value_from(std::env::var_os(name), planned, name)
}

#[cfg(windows)]
fn effective_child_env_value_from(
    mut value: Option<OsString>,
    planned: &PlannedCommand,
    name: &str,
) -> Option<OsString> {
    for removed in &planned.unset_env {
        if env_name_eq(removed, name) {
            value = None;
        }
    }
    for (key, entry) in &planned.env {
        if env_name_eq(key, name) {
            value = Some(entry.into());
        }
    }
    value
}

#[cfg(windows)]
fn env_name_eq(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

pub(crate) fn resolve_git_revision(root: &Path, revision: &str) -> Result<String> {
    let command = PlannedCommand::new("git")
        .arg("rev-parse")
        .arg("--verify")
        .arg(revision);
    let output = capture_command(root, &command)?;
    if !output.status.success() {
        anyhow::bail!(
            "git rev-parse --verify {revision} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)
        .with_context(|| format!("git rev-parse --verify {revision} returned non-UTF-8"))?
        .trim()
        .to_string())
}

#[expect(
    clippy::disallowed_methods,
    reason = "dev CLI sanitizes inherited Cargo build-script env before spawning nested cargo"
)]
fn scrub_nested_cargo_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if is_cargo_build_env(&key) {
            command.env_remove(key);
        }
    }
}

fn is_cargo_build_env(key: &std::ffi::OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };

    matches!(
        key,
        "CARGO_BIN_NAME"
            | "CARGO_CRATE_NAME"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_PRIMARY_PACKAGE"
            | "DEBUG"
            | "HOST"
            | "NUM_JOBS"
            | "OPT_LEVEL"
            | "OUT_DIR"
            | "PROFILE"
            | "RUSTC"
            | "RUSTDOC"
            | "TARGET"
    ) || key.starts_with("CARGO_BIN_EXE_")
        || key.starts_with("CARGO_CFG_")
        || key.starts_with("CARGO_FEATURE_")
        || key.starts_with("CARGO_PKG_")
        || key.starts_with("DEP_")
}

pub(crate) fn shell_arg(arg: impl AsRef<str>) -> String {
    shell_quote(arg.as_ref())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{PlannedCommand, command};
    use std::path::Path;

    #[test]
    fn cargo_commands_do_not_inherit_outer_manifest_dir() {
        let prepared = command(Path::new("."), &PlannedCommand::new("cargo").arg("build"))
            .expect("cargo should not be blocked by the shell guard");

        assert!(
            prepared
                .get_envs()
                .any(|(key, value)| { key == OsStr::new("CARGO_MANIFEST_DIR") && value.is_none() }),
            "nested cargo commands should scrub CARGO_MANIFEST_DIR from cargo run"
        );
    }

    #[cfg(windows)]
    #[test]
    fn command_builder_refuses_a_user_installed_shell_without_spawning_it() {
        use std::fs::File;

        let cwd = tempfile::tempdir().expect("create command cwd");
        let path_dir = tempfile::tempdir().expect("create shell PATH directory");
        let shell = path_dir.path().join("bash.exe");
        File::create(&shell).expect("create inert shell path fixture");
        let planned = PlannedCommand::new("bash")
            .env("PATH", path_dir.path().to_string_lossy())
            .env_remove("WSL_DISTRO_NAME")
            .env_remove("WSL_INTEROP");

        let error = command(cwd.path(), &planned)
            .expect_err("a PATH-found POSIX shell must be refused by default");
        let message = error.to_string();
        assert!(message.contains("bash.exe"), "{message}");
        assert!(message.contains("not enabled"), "{message}");
        assert!(message.contains("sandbox.host.posix_shell"), "{message}");
    }

    #[cfg(windows)]
    #[test]
    fn command_builder_names_the_resolved_system32_launcher_without_spawning_it() {
        let root = tempfile::tempdir().expect("create synthetic Windows directory");
        let system = root.path().join("System32");
        std::fs::create_dir(&system).expect("create System32");
        let launcher = system.join("bash.exe");
        std::fs::File::create(&launcher).expect("create inert launcher");
        let resolved = launcher.canonicalize().expect("resolve inert launcher");
        let planned = PlannedCommand::new(system.join("bash").to_string_lossy())
            .env("PATHEXT", ".EXE")
            .env_remove("PATH")
            .env_remove("WSL_DISTRO_NAME")
            .env_remove("WSL_INTEROP");
        let error = super::guarded_program_in(root.path(), &planned, root.path())
            .expect_err("the command builder must reject the resolved launcher");
        assert_eq!(
            error.to_string(),
            format!(
                "refusing to run `{}` because the command would silently enter WSL; use a native Windows executable instead",
                resolved.display()
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn command_builder_refuses_wsl_even_when_child_path_is_removed() {
        let cwd = tempfile::tempdir().expect("create command cwd");
        for name in ["wsl", "wsl.exe"] {
            let planned = PlannedCommand::new(name)
                .env_remove("PATH")
                .env_remove("WSL_DISTRO_NAME")
                .env_remove("WSL_INTEROP");

            let error = command(cwd.path(), &planned)
                .expect_err("explicit WSL launcher names must fail closed without PATH");
            assert!(error.to_string().contains("could not be resolved"), "{error}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn child_environment_markers_are_case_insensitive_and_removable() {
        use super::effective_child_env_value_from;
        use std::ffi::OsString;

        let plan = PlannedCommand::new("cmd")
            .env("wsl_distro_name", "Ubuntu")
            .env_remove("WSL_INTEROP");
        assert_eq!(
            effective_child_env_value_from(None, &plan, "WSL_DISTRO_NAME"),
            Some(OsString::from("Ubuntu"))
        );
        assert_eq!(
            effective_child_env_value_from(Some(OsString::from("inherited")), &plan, "wsl_interop"),
            None
        );
    }
}
