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
    /// The configured executable differs from the resolved shell.
    RefusePinMismatch { resolved: PathBuf, configured: PathBuf },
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
            Self::RefusePinMismatch { resolved, configured } => Some(format!(
                "sandbox.host.posix_shell is set to {} but the POSIX shell resolves to {}, which does not match; the command was not run.",
                configured.display(), resolved.display()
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
                "refusing to run POSIX shell `{}` because user-installed host shells are not enabled (sandbox.host.posix_shell); use a native Windows command",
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
        if windows_path_key(configured_path) != windows_path_key(resolved_final) {
            return ShellGuardDecision::RefusePinMismatch {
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

    if !is_posix_shell_name(path) {
        return false;
    }

    let Some(parent) = path.parent() else {
        return false;
    };
    let parent = windows_path_key(parent);
    ["System32", "Sysnative", "SysWOW64"]
        .iter()
        .any(|view| parent == windows_path_key(&windows_dir.join(view)))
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

    /// Fabro's half of the shared W-A6/W-A8 resolver conformance table.
    /// Every row resolves through `crate::path::resolve_program_in` against a
    /// synthetic Windows/System32 tree and classifies with `decide`; no shell
    /// is spawned and the machine's real WINDIR/PATH are untouched.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "The fixture stages empty program files and canonicalizes a verbatim path synchronously."
    )]
    fn fabro_resolver_conformance_table() {
        use std::ffi::OsStr;

        let root = tempfile::tempdir().unwrap();
        let windows = root.path().join("WINDOWS");
        let system32 = windows.join("System32");
        let git_bash = root.path().join("Program Files/Git/bin/bash.exe");
        let temp_program = root.path().join("temp-tool");
        let directory_program = root.path().join("directory.exe");
        std::fs::create_dir_all(&system32).unwrap();
        std::fs::create_dir_all(git_bash.parent().unwrap()).unwrap();
        for file in [
            system32.join("bash.exe"),
            system32.join("cmd.exe"),
            git_bash.clone(),
            temp_program.with_extension("exe"),
        ] {
            std::fs::File::create(file).unwrap();
        }
        std::fs::create_dir(&directory_program).unwrap();

        let cmd = system32.join("cmd.exe").canonicalize().unwrap();
        let verbatim_cmd = if cmd.to_string_lossy().starts_with(r"\\?\") {
            cmd
        } else {
            PathBuf::from(format!(r"\\?\{}", cmd.display()))
        };
        assert!(verbatim_cmd.to_string_lossy().starts_with(r"\\?\"));

        let forward_system32 = system32.display().to_string().replace('\\', "/");
        let pathext = OsStr::new(".COM;.EXE;.BAT;.CMD");
        let child_path = system32.as_os_str();

        #[derive(Clone)]
        enum Expected {
            Continue,
            Wsl,
            RefuseUnconfigured,
        }

        impl Expected {
            fn decision(&self, resolved: Option<&Path>) -> ShellGuardDecision {
                match self {
                    Self::Continue => ShellGuardDecision::Continue,
                    Self::Wsl => ShellGuardDecision::RefuseWsl {
                        resolved: resolved.map(Path::to_owned),
                    },
                    Self::RefuseUnconfigured => ShellGuardDecision::RefuseUnconfigured {
                        resolved: resolved
                            .expect("a user-installed shell must resolve")
                            .to_path_buf(),
                    },
                }
            }
        }

        // Rows match `tickets/w-a6-wsl-guard` and the fork's guard table:
        // (case, program, bare child PATH, WSL markers, resolves, expected).
        let fixtures: [(&str, PathBuf, bool, bool, bool, Expected); 8] = [
            (
                "bare bash resolves to the WSL launcher",
                win("bash"),
                true,
                false,
                true,
                Expected::Wsl,
            ),
            (
                "extensionless System32 bash with forward slashes",
                win(&format!("{forward_system32}/bash")),
                false,
                false,
                true,
                Expected::Wsl,
            ),
            (
                "extensionless System32 bash with backslashes",
                system32.join("bash"),
                false,
                false,
                true,
                Expected::Wsl,
            ),
            (
                "verbatim cmd final path classifies by directory",
                verbatim_cmd,
                false,
                false,
                true,
                Expected::Continue,
            ),
            (
                "extensionless temp path whose .exe exists resolves",
                temp_program.clone(),
                false,
                false,
                true,
                Expected::Continue,
            ),
            (
                "directory named like a program is not found",
                directory_program,
                false,
                false,
                false,
                Expected::Continue,
            ),
            (
                "Git Bash is refused by default",
                git_bash.clone(),
                false,
                false,
                true,
                Expected::RefuseUnconfigured,
            ),
            (
                "WSL child markers override the cmd program",
                system32.join("cmd.exe"),
                false,
                true,
                true,
                Expected::Wsl,
            ),
        ];
        assert_eq!(fixtures.len(), 8, "conformance table must have 8 rows");

        let mut rows = 0;
        for (case, program, bare, markers, resolves, expected) in fixtures {
            let resolved = crate::path::resolve_program_in(
                &program,
                Some(root.path()),
                bare.then_some(child_path),
                Some(pathext),
            );
            assert_eq!(
                resolved.is_some(),
                resolves,
                "{case}: program {} resolved to {resolved:?}",
                program.display()
            );
            let decision = decide(resolved.as_deref(), markers, &windows, None);
            assert_eq!(decision, expected.decision(resolved.as_deref()), "{case}");
            if program == git_bash {
                assert!(matches!(
                    decide(resolved.as_deref(), markers, &windows, Some(&temp_program)),
                    ShellGuardDecision::RefusePinMismatch { .. }
                ));
                assert_eq!(
                    decide(resolved.as_deref(), markers, &windows, Some(&git_bash)),
                    ShellGuardDecision::UsePinned(git_bash.clone()),
                    "{case}: a matching pin must be honoured"
                );
            }
            rows += 1;
        }
        assert_eq!(rows, 8, "all 8 conformance rows must be checked");
    }
}
