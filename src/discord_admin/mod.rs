//! Native Discord server-management tools.
//!
//! A guild opts in with `/server-tools`. Reads list channels, roles, and
//! threads. Routine creates and edits apply immediately. Destructive and
//! security-sensitive writes wait for the invoker's Confirm click and are
//! re-validated against fresh Discord state before they run.

pub(crate) mod actions;
mod cache;
mod confirm;
mod gateway;
pub(crate) mod members;
mod policy;
mod tools;

#[cfg(test)]
pub use actions::execute_confirmed_batch;
#[cfg(test)]
pub use actions::AdminAction;
pub use actions::{
    execute_confirmed, execute_confirmed_batch_with_progress, AdminBatchPending, AdminDeps,
    AdminPending, BatchApplyProgress, RedisWriteLimit, ADMIN_BATCH_MAX,
};
pub use confirm::VerifiedConfirm;
pub(crate) use policy::discord_timestamp_f;
pub(crate) use tools::is_admin_tool_name;
pub(crate) use tools::schema_tool;

/// Dummy Confirm payload for eval write stubs. The action is never executed.
pub(crate) fn stub_admin_pending(summary: String) -> AdminPending {
    AdminPending {
        invoker_id: 1,
        guild_id: 1,
        channel_id: 1,
        perm_channel_id: 1,
        summary,
        action: actions::AdminAction::CreateCategory {
            name: "eval".into(),
            position: None,
        },
    }
}
pub use gateway::{GuildAdmin, SerenityGuildAdmin};
pub use tools::register_tools;

use crate::handler::BotData;
use serenity::all::{
    CommandDataOptionValue, CommandInteraction, CommandOptionType, Context, CreateAllowedMentions,
    CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, Permissions,
};

pub fn server_tools_command() -> CreateCommand {
    CreateCommand::new("server-tools")
        .description("Enable or disable Discord server-management tools for this server.")
        .dm_permission(false)
        .default_member_permissions(Permissions::MANAGE_GUILD)
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "enable",
            "Offer channel, role, member, message, invite, event, thread, and overwrite tools to the model",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "disable",
            "Hide Discord server-management tools",
        ))
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "status",
            "Show whether Discord server-management tools are enabled",
        ))
}

pub async fn handle_server_tools(ctx: &Context, data: &BotData, cmd: &CommandInteraction) {
    let Some(guild) = cmd.guild_id.map(|id| id.get()) else {
        let _ = cmd
            .create_response(ctx, ephemeral("`/server-tools` only works in a server."))
            .await;
        return;
    };
    if !manage_guild(cmd) {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("You need Manage Server to change Discord server tools."),
            )
            .await;
        return;
    }
    let Some(name) = subcommand(cmd) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown server-tools command."))
            .await;
        return;
    };
    match name {
        "enable" => {
            if let Err(err) = data.store.set_discord_admin(guild, true).await {
                let _ = cmd
                    .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
                    .await;
                return;
            }
            let _ = cmd
                .create_response(
                    ctx,
                    ephemeral("Discord server tools are enabled. The bot needs the matching Manage, Moderate, Kick, Ban, invite, Send Messages, Send Polls, Create Threads, and Manage Events permissions for writes."),
                )
                .await;
        }
        "disable" => {
            if let Err(err) = data.store.set_discord_admin(guild, false).await {
                let _ = cmd
                    .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
                    .await;
                return;
            }
            let _ = cmd
                .create_response(ctx, ephemeral("Discord server tools are disabled."))
                .await;
        }
        "status" => {
            let on = data.store.discord_admin_enabled(guild).await;
            let state = if on { "enabled" } else { "disabled" };
            let _ = cmd
                .create_response(ctx, ephemeral(format!("Discord server tools are {state}.")))
                .await;
        }
        _ => {
            let _ = cmd
                .create_response(ctx, ephemeral("Unknown server-tools command."))
                .await;
        }
    }
}

fn manage_guild(cmd: &CommandInteraction) -> bool {
    let Some(perms) = cmd.member.as_ref().and_then(|m| m.permissions) else {
        return false;
    };
    perms.contains(Permissions::MANAGE_GUILD) || perms.contains(Permissions::ADMINISTRATOR)
}

fn subcommand(cmd: &CommandInteraction) -> Option<&str> {
    let opt = cmd.data.options.first()?;
    match &opt.value {
        CommandDataOptionValue::SubCommand(_) => Some(opt.name.as_str()),
        _ => None,
    }
}

fn ephemeral(content: impl Into<String>) -> CreateInteractionResponse {
    CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .content(content)
            .ephemeral(true)
            .allowed_mentions(no_mentions()),
    )
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_users(false)
        .all_roles(false)
}
