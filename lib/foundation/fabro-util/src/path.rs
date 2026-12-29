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
    program.file_name()?;
    let bare = program.parent() == Some(Path::new(""));
    #[cfg(windows)]
    let extensions =
        std::env::var_os(EnvVars::PATHEXT).unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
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
        return probe(program.to_owned());
    }
    #[cfg(windows)]
    if let Some(local) = std::env::current_dir()
        .ok()
        .and_then(|dir| probe(dir.join(program)))
    {
        return Some(local);
    }
    std::env::split_paths(&std::env::var_os(EnvVars::PATH)?).find_map(|dir| probe(dir.join(program)))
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
