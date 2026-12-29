mod login;
mod logout;
mod status;

use anyhow::Result;

use crate::args::{AuthCommand, AuthNamespace, ServerTargetArgs};
use crate::command_context::CommandContext;
use crate::user_config::{self, ServerTarget};

pub(crate) async fn dispatch(ns: AuthNamespace, base_ctx: &CommandContext) -> Result<()> {
    match ns.command {
        AuthCommand::Login(args) => login::login_command(args, base_ctx).await,
        AuthCommand::Logout(args) => logout::logout_command(args, base_ctx).await,
        AuthCommand::Status(args) => status::status_command(&args, base_ctx),
    }
}

fn resolve_auth_target(args: &ServerTargetArgs, base_ctx: &CommandContext) -> Result<ServerTarget> {
    #[cfg(windows)]
    return user_config::resolve_nondefault_server_target(args, base_ctx.user_settings())?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Managed local Windows servers use a runtime dev token automatically. Pass --server <URL> to manage credentials for an HTTP(S) target."
            )
        });

    #[cfg(not(windows))]
    return user_config::resolve_server_target(args, base_ctx.user_settings(), base_ctx.storage_dir());
}
