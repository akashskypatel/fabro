use std::path::PathBuf;

use anyhow::Result;
use fabro_config::RuntimeDirectory;
use fabro_config::bind::BindRequest;
use fabro_config::daemon::ServerDaemon;
use fabro_server::serve;
use fabro_server::serve::ServeArgs;
use fabro_types::settings::LogDestination;
use fabro_util::terminal::Styles;

/// Run `serve::serve_command` with scopeguards that write/remove the server
/// daemon record and clean up a Unix socket on exit. Used by both
/// `fabro server serve` and `fabro server start --foreground`.
pub(crate) async fn serve_with_daemon_record(
    mut serve_args: ServeArgs,
    bind: BindRequest,
    storage_dir: PathBuf,
    styles: &'static Styles,
    effective_log_destination: Option<LogDestination>,
) -> Result<()> {
    serve_args.bind = Some(bind.to_string());

    let runtime_directory = RuntimeDirectory::new(&storage_dir);
    #[cfg(not(windows))]
    let _record_guard = scopeguard::guard(runtime_directory.clone(), |dir| {
        ServerDaemon::remove(&dir);
    });

    let _socket_guard = if let BindRequest::Unix(ref path) = bind {
        let path = path.clone();
        Some(scopeguard::guard(path, |p| {
            let _ = std::fs::remove_file(p);
        }))
    } else {
        None
    };

    let log_path = runtime_directory.log_path();
    let pid = std::process::id();
    let daemon_dir = runtime_directory;

    #[cfg(windows)]
    let mut publication = scopeguard::guard(None::<ServerDaemon>, |record| {
        if let Some(record) = record
            && let Err(err) = record.remove_if_owned(&daemon_dir)
        {
            tracing::warn!(error = %err, "Failed to remove owned server record");
        }
    });

    Box::pin(serve::serve_command(
        serve_args,
        styles,
        Some(storage_dir),
        effective_log_destination,
        |resolved_bind| {
            let record = ServerDaemon::new(pid, resolved_bind.clone(), log_path.clone());
            #[cfg(windows)]
            let record = record.with_current_process_identity()?;
            record.write(&daemon_dir)?;
            #[cfg(windows)]
            {
                *publication = Some(record);
            }
            Ok(())
        },
    ))
    .await
}
