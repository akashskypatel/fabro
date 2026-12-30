//! Helpers for CLI code that manages the local Fabro server on this host.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fabro_config::bind::BindRequest;
use fabro_server::serve::resolve_bind_request_from_server_settings;
use fabro_types::ServerSettings;
use fabro_types::settings::ServerAuthMethod;
use fabro_types::settings::server::LogDestination;
use fabro_util::error::SharedError;

use crate::user_config;

/// Resolve only the configured listener when checking an existing local server.
/// Server startup still resolves and validates the complete server settings.
#[cfg(windows)]
pub(crate) fn existing_server_bind_request(config_path: &Path) -> Result<BindRequest> {
    let source = match std::fs::read_to_string(config_path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BindRequest::LocalLoopback);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading settings file {}", config_path.display()));
        }
    };
    existing_server_bind_request_from_toml(&source)
        .with_context(|| format!("reading server.listen from {}", config_path.display()))
}

#[cfg(windows)]
fn existing_server_bind_request_from_toml(source: &str) -> Result<BindRequest> {
    let document: toml::Value = toml::from_str(source).context("parsing settings file")?;
    let Some(server) = document.get("server") else {
        return Ok(BindRequest::LocalLoopback);
    };
    let server = server.as_table().context("server must be a table")?;
    let Some(listen) = server.get("listen") else {
        return Ok(BindRequest::LocalLoopback);
    };
    let listen: fabro_config::ServerListenLayer = listen.clone().try_into()
        .context("parsing server.listen")?;
    match listen {
        fabro_config::ServerListenLayer::Unix { .. } => {
            anyhow::bail!("{}", fabro_config::bind::WINDOWS_UNIX_BIND_ERROR)
        }
        fabro_config::ServerListenLayer::Tcp { address } => {
            let address = address.context("server.listen.address is required")?;
            let address = address.as_source().parse()
                .context("invalid server.listen.address")?;
            Ok(BindRequest::Tcp(address))
        }
    }
}

pub(crate) struct LocalServerConfig {
    storage_dir:            PathBuf,
    auth_methods:           Vec<ServerAuthMethod>,
    config_log_level:       Option<fabro_config::LogFilter>,
    config_log_destination: Option<LogDestination>,
    server_settings:        std::result::Result<ServerSettings, SharedError>,
}

impl LocalServerConfig {
    pub(crate) fn load(config_path: Option<&Path>, storage_dir: Option<&Path>) -> Result<Self> {
        let settings = user_config::load_resolved_settings(config_path, storage_dir, None)?;
        Ok(Self::from_loaded_settings(settings))
    }

    pub(crate) fn load_with_storage_dir(storage_dir: Option<&Path>) -> Result<Self> {
        let settings = user_config::load_resolved_settings(None, storage_dir, None)?;
        Ok(Self::from_loaded_settings(settings))
    }

    fn from_loaded_settings(settings: user_config::LoadedSettings) -> Self {
        let server_settings = settings.server_settings;
        let auth_methods = server_settings
            .as_ref()
            .map(|resolved| resolved.server.auth.methods.clone())
            .unwrap_or_default();
        Self {
            storage_dir: settings.storage_dir,
            auth_methods,
            config_log_level: settings.config_log_level,
            config_log_destination: settings.config_log_destination,
            server_settings,
        }
    }

    pub(crate) fn storage_dir(&self) -> &Path {
        &self.storage_dir
    }

    pub(crate) fn auth_methods(&self) -> &[ServerAuthMethod] {
        &self.auth_methods
    }

    pub(crate) fn config_log_level(&self) -> Option<&str> {
        self.config_log_level
            .as_ref()
            .map(fabro_config::LogFilter::as_str)
    }

    pub(crate) fn config_log_destination(&self) -> Option<LogDestination> {
        self.config_log_destination
    }

    pub(crate) fn bind_request(&self, cli_override: Option<&str>) -> Result<BindRequest> {
        let settings = self
            .server_settings
            .as_ref()
            .map_err(|err| anyhow::Error::new(err.clone()))?;
        resolve_bind_request_from_server_settings(settings, cli_override)
    }
}

#[cfg(windows)]
pub(crate) fn discover_loopback_target(
    storage_dir: &Path,
    expected_bind: Option<&fabro_config::bind::Bind>,
) -> Result<fabro_client::ServerTarget> {
    let runtime = fabro_config::RuntimeDirectory::new(storage_dir);
    let bind = fabro_config::daemon::ServerDaemon::discover_local_loopback(&runtime)?
        .with_context(|| {
            format!("No running local loopback server found for {}", storage_dir.display())
        })?;
    anyhow::ensure!(
        expected_bind.is_none_or(|expected| *expected == bind),
        "Local server changed during connection setup"
    );
    bind.to_target().parse()
}

pub(crate) fn storage_dir_from_toml(source: &str) -> Result<PathBuf> {
    let document: toml::Value = toml::from_str(source).context("failed to parse settings file")?;
    Ok(user_config::storage_dir_from_document(&document, None))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use fabro_config::user::default_storage_dir;

    use super::storage_dir_from_toml;

    #[test]
    fn storage_dir_from_toml_reads_explicit_root_without_full_server_resolution() {
        let path = storage_dir_from_toml(
            r#"
_version = 1

[server.storage]
root = "/srv/fabro"
"#,
        )
        .expect("storage root should resolve");

        assert_eq!(path, PathBuf::from("/srv/fabro"));
    }

    #[test]
    fn storage_dir_from_toml_defaults_without_auth_methods() {
        let path = storage_dir_from_toml("_version = 1\n").expect("default storage dir");

        assert_eq!(path, default_storage_dir());
    }

    #[test]
    fn storage_dir_from_toml_keeps_template_token_literal() {
        let path = storage_dir_from_toml(
            r#"
_version = 1

[server.storage]
root = "{{ env.FABRO_STORAGE_ROOT }}"
"#,
        )
        .expect("storage root should parse");

        assert_eq!(path, PathBuf::from("{{ env.FABRO_STORAGE_ROOT }}"));
    }

    #[cfg(windows)]
    #[test]
    fn existing_server_bind_request_allows_missing_config_and_incomplete_auth() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("missing-settings.toml");
        assert_eq!(
            super::existing_server_bind_request(&missing).expect("missing settings"),
            super::BindRequest::LocalLoopback
        );

        let settings = dir.path().join("settings.toml");
        std::fs::write(&settings, "_version = 1\n").expect("write settings");
        assert_eq!(
            super::existing_server_bind_request(&settings).expect("incomplete auth settings"),
            super::BindRequest::LocalLoopback
        );
    }

    #[cfg(windows)]
    #[test]
    fn existing_server_bind_request_reads_explicit_tcp_and_refuses_unix() {
        let dir = tempfile::tempdir().expect("temp dir");
        let settings = dir.path().join("settings.toml");
        std::fs::write(
            &settings,
            r#"
_version = 1

[server.listen]
type = "tcp"
address = "127.0.0.1:4321"
"#,
        )
        .expect("write settings");
        let bind = super::existing_server_bind_request(&settings).expect("tcp bind");
        assert_eq!(
            bind,
            super::BindRequest::Tcp("127.0.0.1:4321".parse().unwrap())
        );

        std::fs::write(
            &settings,
            r#"
_version = 1

[server.listen]
type = "unix"
path = "/tmp/fabro.sock"
"#,
        )
        .expect("write settings");
        let error = super::existing_server_bind_request(&settings)
            .expect_err("unix bind must be refused on Windows");
        assert!(format!("{error:#}").contains("Unix"), "{error:#}");
    }
}
