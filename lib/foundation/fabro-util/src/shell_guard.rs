//! Decisions for host commands that would start a POSIX shell on Windows.

use std::path::{Path, PathBuf};

/// The result of checking a resolved host executable before launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellGuardDecision {
    /// The resolved program is not a WSL launcher or POSIX shell.
    Continue,
    /// The resolved program or its child environment would enter WSL.
    RefuseWsl { resolved: Option<PathBuf> },
    /// The resolved program is a user-installed POSIX shell without an opt-in.
    RefuseUnconfigured { resolved: PathBuf },
    /// A configured shell path was not absolute.
    RefuseRelativePin {
        resolved: PathBuf,
        configured: PathBuf,
    },
    /// An explicitly configured path passed the checks and must be launched as-is.
    UsePinned(PathBuf),
}

impl ShellGuardDecision {
    /// Render an actionable refusal. A normal command has no refusal message.
    #[must_use]
    pub fn refusal_message(&self) -> Option<String> {
        match self {
            Self::RefuseRelativePin { resolved, configured } => Some(format!(
                "refusing to run POSIX shell at {} because configured path {} is not absolute",
                resolved.display(),
                configured.display()
            )),
            Self::Continue | Self::UsePinned(_) => None,
            Self::RefuseWsl { resolved: Some(path) } => Some(format!(
                "refusing to run `{}` because the command would silently enter WSL; use a native Windows executable instead",
                path.display()
            )),
            Self::RefuseWsl { resolved: None } => Some(
                "refusing to run the command because its child environment contains WSL markers; use a native Windows environment instead".to_string(),
            ),
            Self::RefuseUnconfigured { resolved } => Some(format!(
                "refusing to run POSIX shell `{}` because user-installed host shells are not enabled; use a native Windows command",
                resolved.display()
            )),
        }
    }
}

/// Decide whether a final Windows executable path may be used for a host command.
///
/// `resolved_final` is the path returned after opening the executable and
/// following reparse points. If `configured_path` is provided, callers must
/// resolve that exact configured path (not the original PATH search result)
/// before calling this function. The decision returns the configured spelling
/// verbatim so a caller cannot accidentally re-resolve it through PATH.
#[must_use]
pub fn decide(
    resolved_final: Option<&Path>,
    child_has_wsl_markers: bool,
    windows_dir: &Path,
    configured_path: Option<&Path>,
) -> ShellGuardDecision {
    if child_has_wsl_markers {
        return ShellGuardDecision::RefuseWsl {
            resolved: resolved_final.map(Path::to_owned),
        };
    }

    let Some(resolved_final) = resolved_final else {
        return ShellGuardDecision::Continue;
    };
    if is_wsl_launcher(resolved_final, windows_dir) {
        return ShellGuardDecision::RefuseWsl {
            resolved: Some(resolved_final.to_owned()),
        };
    }
    if !is_posix_shell(resolved_final) {
        return ShellGuardDecision::Continue;
    }
    if let Some(configured_path) = configured_path {
        if !configured_path.is_absolute() {
            return ShellGuardDecision::RefuseRelativePin {
                resolved: resolved_final.to_owned(),
                configured: configured_path.to_owned(),
            };
        }
        return ShellGuardDecision::UsePinned(configured_path.to_owned());
    }
    ShellGuardDecision::RefuseUnconfigured {
        resolved: resolved_final.to_owned(),
    }
}

/// Whether a command name is a POSIX shell name, used to fail closed if lookup fails.
#[must_use]
pub fn is_posix_shell_name(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    stem.eq_ignore_ascii_case("bash") || stem.eq_ignore_ascii_case("sh")
}

/// Whether a command name requests a POSIX shell or the WSL launcher.
#[must_use]
pub fn is_guarded_shell_name(path: &Path) -> bool {
    is_posix_shell_name(path) || is_wsl_name(path)
}

/// Whether the resolved final basename still matches a shell request.
#[must_use]
pub fn shell_request_matches_final(requested: &Path, resolved_final: &Path) -> bool {
    if is_wsl_name(requested) {
        is_wsl_name(resolved_final)
    } else if is_posix_shell_name(requested) {
        is_posix_shell(resolved_final)
    } else {
        true
    }
}

fn is_wsl_name(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("wsl"))
}

fn is_posix_shell(path: &Path) -> bool {
    is_posix_shell_name(path)
}

fn is_wsl_launcher(path: &Path, windows_dir: &Path) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("wsl.exe"))
    {
        return true;
    }

    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bash.exe"))
    {
        return false;
    }

    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(expected) = windows_dir.join("System32").to_str().map(str::to_owned) else {
        return false;
    };
    windows_path_key(parent) == windows_path_key(Path::new(&expected))
}

fn windows_path_key(path: &Path) -> String {
    let path = path.to_string_lossy().replace('/', "\\");
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    path.trim_end_matches('\\').to_ascii_lowercase()
}

#[cfg(all(test, windows))]
mod tests {
    use super::{ShellGuardDecision, decide};
    use std::path::{Path, PathBuf};

    fn win(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    #[test]
    fn windows_guard_conformance_table() {
        let windows = win(r"C:\WINDOWS");
        let fixtures: [(&str, Option<PathBuf>, bool, Option<&Path>, ShellGuardDecision); 7] = [
            (
                "bare bash resolved to WSL launcher",
                Some(win(r"\\?\C:\WINDOWS\System32\bash.exe")),
                false,
                None,
                ShellGuardDecision::RefuseWsl {
                    resolved: Some(win(r"\\?\C:\WINDOWS\System32\bash.exe")),
                },
            ),
            (
                "extensionless System32 bash final path",
                Some(win(r"\\?\C:\Windows\System32\bash.exe")),
                false,
                None,
                ShellGuardDecision::RefuseWsl {
                    resolved: Some(win(r"\\?\C:\Windows\System32\bash.exe")),
                },
            ),
            (
                "System32 bash final path with backslashes",
                Some(win(r"\\?\C:\Windows\System32\bash.exe")),
                false,
                None,
                ShellGuardDecision::RefuseWsl {
                    resolved: Some(win(r"\\?\C:\Windows\System32\bash.exe")),
                },
            ),
            (
                "extended System32 cmd final path is not a shell",
                Some(win(r"\\?\C:\WINDOWS\System32\cmd.exe")),
                false,
                None,
                ShellGuardDecision::Continue,
            ),
            (
                "Git Bash is refused by default",
                Some(win(r"C:\Program Files\Git\bin\bash.exe")),
                false,
                None,
                ShellGuardDecision::RefuseUnconfigured {
                    resolved: win(r"C:\Program Files\Git\bin\bash.exe"),
                },
            ),
            (
                "wsl.exe is refused outside System32 too",
                Some(win(r"C:\Tools\wsl.exe")),
                false,
                None,
                ShellGuardDecision::RefuseWsl {
                    resolved: Some(win(r"C:\Tools\wsl.exe")),
                },
            ),
            (
                "child WSL markers override the program path",
                Some(win(r"C:\Windows\System32\cmd.exe")),
                true,
                None,
                ShellGuardDecision::RefuseWsl {
                    resolved: Some(win(r"C:\Windows\System32\cmd.exe")),
                },
            ),
        ];

        for (case, resolved, markers, configured, expected) in fixtures {
            assert_eq!(
                decide(resolved.as_deref(), markers, &windows, configured.as_deref()),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn configured_shell_decision_returns_pinned_path_verbatim() {
        let configured = win(r"D:\Private Shell\bash.exe");
        let resolved_final = win(r"\\?\D:\Private Shell\bash.exe");
        let decision = decide(
            Some(&resolved_final),
            false,
            Path::new(r"C:\Windows"),
            Some(&configured),
        );
        assert_eq!(decision, ShellGuardDecision::UsePinned(configured));
    }

    #[test]
    fn user_shell_refusal_names_resolved_path_and_native_alternative() {
        let decision = decide(
            Some(Path::new(r"C:\Program Files\Git\bin\bash.exe")),
            false,
            Path::new(r"C:\Windows"),
            None,
        );
        let message = decision.refusal_message().unwrap();
        assert!(message.contains(r"C:\Program Files\Git\bin\bash.exe"));
        assert!(message.contains("not enabled"));
        assert!(message.contains("native Windows command"));
    }

    #[test]
    fn wsl_launcher_is_never_overridden_by_a_pin() {
        let wsl = Path::new(r"\\?\C:\Windows\System32\bash.exe");
        let decision = decide(
            Some(wsl),
            false,
            Path::new(r"C:\Windows"),
            Some(Path::new(r"D:\Private Shell\bash.exe")),
        );
        assert_eq!(
            decision,
            ShellGuardDecision::RefuseWsl {
                resolved: Some(wsl.to_owned())
            }
        );
    }

    #[test]
    fn relative_configured_path_is_refused() {
        let decision = decide(
            Some(Path::new(r"C:\Program Files\Git\bin\bash.exe")),
            false,
            Path::new(r"C:\Windows"),
            Some(Path::new(r"bin\bash.exe")),
        );
        assert!(matches!(
            decision,
            ShellGuardDecision::RefuseRelativePin { .. }
        ));
    }

    #[test]
    fn shell_alias_to_a_differently_named_executable_does_not_match() {
        assert!(!super::shell_request_matches_final(
            Path::new("bash"),
            Path::new(r"C:\bin\cmd.exe")
        ));
        assert!(!super::shell_request_matches_final(
            Path::new("wsl"),
            Path::new(r"C:\bin\other.exe")
        ));
    }
}
