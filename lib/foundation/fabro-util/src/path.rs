use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use fabro_static::EnvVars;

/// Expand `~/` prefix to the user's home directory.
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Replace the user's home directory prefix with `~` for display.
/// Returns the path unchanged if it is not under the home directory.
pub fn contract_tilde(path: &Path) -> PathBuf {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return Path::new("~").join(rest);
    }
    path.to_path_buf()
}

/// Locate a program file without starting it. This does not check execute permissions.
/// Windows can append an extension to an absolute program path but fail for the
/// same relative path. Probe both explicitly and search the current directory
/// before PATH for bare Windows names. Use an explicit path for trusted tools.
#[expect(
    clippy::disallowed_methods,
    reason = "Program resolution reads PATH and PATHEXT from the process environment as OS strings."
)]
pub fn resolve_program(program: &Path) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok();
    let path = std::env::var_os(EnvVars::PATH);
    #[cfg(windows)]
    let pathext = std::env::var_os(EnvVars::PATHEXT);
    #[cfg(not(windows))]
    let pathext = None;
    let lookup_cwd = if program.parent() == Some(Path::new("")) {
        cwd.as_deref()
    } else {
        None
    };
    resolve_program_in(
        program,
        lookup_cwd,
        path.as_deref(),
        pathext.as_deref(),
    )
}

/// Locate a program using the supplied working directory and child environment.
///
/// `path` and `pathext` must be the effective values the child will receive.
/// `None` for `path` means that the child has no PATH value. On Windows, a
/// missing PATHEXT uses the platform default extensions.
#[must_use]
pub fn resolve_program_in(
    program: &Path,
    cwd: Option<&Path>,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    #[cfg(not(windows))]
    let _ = pathext;
    program.file_name()?;
    let bare = program.parent() == Some(Path::new(""));
    #[cfg(windows)]
    let extensions = pathext.unwrap_or_else(|| OsStr::new(".COM;.EXE;.BAT;.CMD"));
    let probe = |path: PathBuf| {
        if path.is_file() {
            return Some(path);
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            for ext in extensions.to_string_lossy().split(';') {
                if !ext.starts_with('.') || ext.contains(['/', '\\', ':']) {
                    continue;
                }
                let mut candidate = path.clone().into_os_string();
                candidate.push(ext);
                let candidate = PathBuf::from(candidate);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    };
    if !bare {
        let candidate = if program.is_absolute() {
            program.to_owned()
        } else {
            cwd.map_or_else(|| program.to_owned(), |cwd| cwd.join(program))
        };
        return probe(candidate);
    }
    #[cfg(windows)]
    if let Some(local) = cwd.and_then(|dir| probe(dir.join(program)))
    {
        return Some(local);
    }
    std::env::split_paths(path?).find_map(|dir| probe(dir.join(program)))
}

/// Return the final filesystem path for an existing Windows file.
///
/// This follows reparse points and can return the `\\?\` prefix used by
/// Windows. It is used only for classification; callers still launch their
/// original command unless an explicit pinned path is part of the decision.
#[cfg(windows)]
#[must_use]
pub fn final_path(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous test creates a temporary program file"
    )]
    fn resolve_program_rejects_directories_and_finds_native_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::resolve_program(dir.path()).is_none());
        let program = dir.path().join("test program");
        let executable = program.with_extension(std::env::consts::EXE_EXTENSION);
        std::fs::File::create(&executable).unwrap();
        assert_eq!(super::resolve_program(&executable), Some(executable.clone()));
        let resolved = super::resolve_program(&program).unwrap();
        assert_eq!(
            resolved.canonicalize().unwrap(),
            executable.canonicalize().unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_probes_both_windows_separator_forms() {
        let exe = std::env::current_exe().unwrap();
        let stem = exe.with_extension("");
        let slashes = PathBuf::from(stem.to_str().unwrap().replace('\\', "/"));
        for candidate in [stem, slashes] {
            let resolved = super::resolve_program(&candidate).unwrap();
            assert_eq!(resolved.canonicalize().unwrap(), exe.canonicalize().unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_in_handles_path_written_extensions_and_directories() {
        use std::ffi::OsStr;

        let cwd = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let path_written = path_dir.path().join("path-written");
        let executable = path_written.with_extension("exe");
        std::fs::File::create(&executable).unwrap();
        assert_eq!(
            super::resolve_program_in(
                &path_written,
                Some(cwd.path()),
                Some(path_dir.path().as_os_str()),
                Some(OsStr::new(".exe")),
            ),
            Some(executable.clone())
        );

        let directory = path_dir.path().join("directory.exe");
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(
            super::resolve_program_in(
                &directory,
                Some(cwd.path()),
                Some(path_dir.path().as_os_str()),
                Some(OsStr::new(".exe")),
            ),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_in_uses_the_supplied_cwd_and_child_path() {
        use std::ffi::OsStr;

        let cwd = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let other_cwd = tempfile::tempdir().unwrap();
        let local = cwd.path().join("local.exe");
        let on_path = path_dir.path().join("local.exe");
        std::fs::File::create(&local).unwrap();
        std::fs::File::create(&on_path).unwrap();

        assert_eq!(
            super::resolve_program_in(
                Path::new("local"),
                Some(cwd.path()),
                Some(path_dir.path().as_os_str()),
                Some(OsStr::new(".exe")),
            ),
            Some(local)
        );
        assert_eq!(
            super::resolve_program_in(
                Path::new("local"),
                Some(other_cwd.path()),
                Some(path_dir.path().as_os_str()),
                Some(OsStr::new(".exe")),
            ),
            Some(on_path)
        );
    }

    #[test]
    fn expand_tilde_with_home_prefix() {
        let result = expand_tilde(Path::new("~/foo/bar"));
        assert!(result != Path::new("~/foo/bar"));
        assert!(result.ends_with("foo/bar"));
    }

    #[test]
    fn expand_tilde_without_prefix() {
        assert_eq!(expand_tilde(Path::new("/abs/path")), Path::new("/abs/path"));
    }

    #[test]
    fn contract_tilde_under_home() {
        let home = dirs::home_dir().unwrap();
        let path = home.join("foo/bar");
        assert_eq!(contract_tilde(&path), Path::new("~/foo/bar"));
    }

    #[test]
    fn contract_tilde_outside_home() {
        assert_eq!(
            contract_tilde(Path::new("/tmp/other")),
            Path::new("/tmp/other")
        );
    }
}
