//! `/integrate` and the Confirm button. Manage Server, guild only.
//! Secrets arrive through a modal and are stored encrypted. Replies never echo them.

use serenity::all::{
    ButtonStyle, Channel, ChannelType, CommandDataOptionValue, CommandInteraction,
    CommandOptionType, ComponentInteraction, Context, CreateActionRow, CreateAllowedMentions,
    CreateButton, CreateCommand, CreateCommandOption, CreateInputText, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, CreateModal, EditInteractionResponse,
    EditMessage, InputTextStyle, ModalInteraction, Permissions,
};
use std::sync::Arc;
use std::time::Duration;

const ONBOARD_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

use super::confirm::{
    confirm_id, new_token, token_from_custom_id, PendingRecord, RedisPending, TakeResult,
};
use super::manifest::Manifest;
use super::store::WebhookRoute;
use crate::fetch::HttpClient;
use crate::handler::BotData;
use crate::perms::{self, InteractionPerms};
use crate::tools::ToolContext;

pub fn integrations_command() -> CreateCommand {
    CreateCommand::new("integrations")
        .description("Inspect, install, or onboard integrations.")
        .dm_permission(false)
        .default_member_permissions(Permissions::MANAGE_GUILD)
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "status",
                "Show integration status, tools, access tiers, and config errors.",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "integration",
                    "Optional integration id to inspect",
                )
                .required(false),
            ),
        )
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "catalog",
            "List curated integrations with descriptions and requirements.",
        ))
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "install",
                "Install a curated catalog integration for this server.",
            )
            .add_sub_option(catalog_id_option()),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "uninstall",
                "Remove a curated catalog integration from this server.",
            )
            .add_sub_option(catalog_id_option()),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "onboard",
                "Upload a custom TOML manifest. Bot owner only.",
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::Attachment,
                    "manifest",
                    "TOML integration manifest",
                )
                .required(true),
            ),
        )
}

fn catalog_id_option() -> CreateCommandOption {
    CreateCommandOption::new(CommandOptionType::String, "id", "Catalog integration id")
        .required(true)
}

pub fn integrate_command() -> CreateCommand {
    CreateCommand::new("integrate")
        .description("Enable an installed or host-provided integration for this server.")
        .dm_permission(false)
        .default_member_permissions(Permissions::MANAGE_GUILD)
        .add_option(CreateCommandOption::new(
            CommandOptionType::SubCommand,
            "list",
            "List built-in integrations and whether this server has them on",
        ))
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "enable",
                "Enable an integration and save its keys",
            )
            .add_sub_option(integration_option(true)),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "disable",
                "Disable an integration",
            )
            .add_sub_option(integration_option(true)),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "op",
                "Enable or disable one operation",
            )
            .add_sub_option(integration_option(true))
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "op", "Operation name")
                    .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::Boolean,
                    "enabled",
                    "Whether the operation is available to the model",
                )
                .required(true),
            ),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "config",
                "Set a non-secret integration config value",
            )
            .add_sub_option(integration_option(true))
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "key", "Config key")
                    .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(CommandOptionType::String, "value", "Config value")
                    .required(true),
            ),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "webhook",
                "Create a one-time webhook URL for one event",
            )
            .add_sub_option(integration_option(true))
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "event",
                    "Event name, such as event.create",
                )
                .required(true),
            )
            .add_sub_option(
                CreateCommandOption::new(
                    CommandOptionType::Channel,
                    "channel",
                    "Channel that receives the notice",
                )
                .required(true),
            ),
        )
}

fn integration_option(required: bool) -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::String,
        "integration",
        "Built-in integration id",
    )
    .required(required)
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_users(false)
        .all_roles(false)
}

fn ephemeral(content: impl Into<String>) -> CreateInteractionResponse {
    CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .content(content)
            .ephemeral(true)
            .allowed_mentions(no_mentions()),
    )
}

pub async fn handle_integrations(ctx: &Context, data: &BotData, cmd: &CommandInteraction) {
    let Some(guild) = cmd.guild_id.map(|id| id.get()) else {
        let _ = cmd
            .create_response(ctx, ephemeral("`/integrations` only works in a server."))
            .await;
        return;
    };
    if let Err(err) = super::registry::manage_server_gate(manage_guild(cmd)) {
        let _ = cmd.create_response(ctx, ephemeral(err)).await;
        return;
    }
    let Some((name, opts)) = subcommand(cmd) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integrations command."))
            .await;
        return;
    };
    match name {
        "status" => status(ctx, data, cmd, opts, guild).await,
        "catalog" => catalog(ctx, data, cmd, guild).await,
        "install" => install(ctx, data, cmd, opts, guild).await,
        "uninstall" => uninstall(ctx, data, cmd, opts, guild).await,
        "onboard" => onboard(ctx, data, cmd, opts).await,
        _ => {
            let _ = cmd
                .create_response(ctx, ephemeral("Unknown integrations command."))
                .await;
        }
    }
}

async fn status(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let filter = string_opt(opts, "integration");
    let (loaded, failed) = data.registry.visible_for_guild(&data.store, guild).await;
    let mut states = Vec::new();
    for item in &loaded {
        let manifest = &item.manifest;
        let stored_secrets = data.store.stored_secret_names(guild, &manifest.id).await;
        let mut available_secrets = stored_secrets.clone();
        for name in manifest.secrets.keys() {
            if data.store.secret_available(guild, manifest, name).await
                && !available_secrets.iter().any(|stored| stored == name)
            {
                available_secrets.push(name.clone());
            }
        }
        let overrides = data.store.config_overrides(guild, &manifest.id).await;
        let resolved = super::executor::resolve_config(manifest, guild, &overrides);
        states.push((
            manifest.id.clone(),
            super::inspect::GuildIntegrationState {
                enabled: data.store.is_enabled(guild, &manifest.id).await,
                disabled_ops: data.store.disabled_ops(guild, &manifest.id).await,
                stored_secrets,
                secrets_key_present: data.store.has_key(),
                available_secrets,
                present_config: resolved.keys().cloned().collect(),
            },
        ));
    }
    let catalog = super::catalog::Catalog { loaded, failed };
    let views = super::inspect::inspect_catalog(&catalog, &states);
    let content = super::inspect::format_integrations(&views, filter.as_deref());
    let _ = cmd.create_response(ctx, ephemeral(content)).await;
}

async fn catalog(ctx: &Context, data: &BotData, cmd: &CommandInteraction, guild: u64) {
    let snapshot = data.registry.snapshot();
    let mut installed = Vec::new();
    for item in snapshot
        .loaded
        .iter()
        .filter(|item| item.origin == super::catalog::ManifestOrigin::Catalog)
    {
        installed.push((
            item.manifest.id.clone(),
            data.store.is_installed(guild, &item.manifest.id).await,
        ));
    }
    let content = data.registry.format_catalog(&installed);
    let _ = cmd.create_response(ctx, ephemeral(content)).await;
}

async fn install(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "id") else {
        return;
    };
    if !data.registry.is_catalog_id(&id) {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("Unknown catalog integration. See `/integrations catalog`."),
            )
            .await;
        return;
    }
    if data.store.is_installed(guild, &id).await {
        let needs_setup = install_needs_setup(data, guild, &id).await;
        let _ = cmd
            .create_response(
                ctx,
                ephemeral(super::inspect::already_installed_reply(&id, needs_setup)),
            )
            .await;
        return;
    }
    if let Err(err) = data.store.set_installed(guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let _ = cmd
        .create_response(
            ctx,
            ephemeral(format!(
                "Installed `{id}`. Enable it with `/integrate enable`."
            )),
        )
        .await;
}

async fn uninstall(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "id") else {
        return;
    };
    if !data.registry.is_catalog_id(&id) {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("Unknown catalog integration. See `/integrations catalog`."),
            )
            .await;
        return;
    }
    if !data.store.is_installed(guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("`{id}` is not installed.")))
            .await;
        return;
    }
    if let Err(err) = data.store.uninstall(guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let _ = cmd
        .create_response(
            ctx,
            ephemeral(format!(
                "Uninstalled `{id}`. It is hidden from this server until installed again."
            )),
        )
        .await;
}

async fn onboard(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
) {
    if let Err(err) = super::registry::onboard_gate(data.owner_id, cmd.user.id.get()) {
        let _ = cmd.create_response(ctx, ephemeral(err)).await;
        return;
    }
    let Some(attachment_id) = opts.iter().find_map(|opt| match &opt.value {
        CommandDataOptionValue::Attachment(id) if opt.name == "manifest" => Some(*id),
        _ => None,
    }) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Attach a .toml manifest."))
            .await;
        return;
    };
    let Some(attachment) = cmd.data.resolved.attachments.get(&attachment_id) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Attach a .toml manifest."))
            .await;
        return;
    };
    if !attachment.filename.to_ascii_lowercase().ends_with(".toml") {
        let _ = cmd
            .create_response(ctx, ephemeral("Attach a .toml manifest."))
            .await;
        return;
    }
    if u64::from(attachment.size) > super::catalog::MAX_MANIFEST_BYTES {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral(format!(
                    "manifest is larger than {} bytes",
                    super::catalog::MAX_MANIFEST_BYTES
                )),
            )
            .await;
        return;
    }
    if cmd.defer_ephemeral(ctx).await.is_err() {
        return;
    }
    let outcome = match download_manifest(data, &attachment.url).await {
        Ok(source) => match data
            .registry
            .onboard_toml(&attachment.filename, &source)
            .await
        {
            Ok(id) => format!("Onboarded `{id}`. It is loaded now; no restart is required."),
            Err(err) => err,
        },
        Err(err) => err,
    };
    let _ = cmd
        .edit_response(
            ctx,
            EditInteractionResponse::new()
                .content(clip_discord(&outcome))
                .allowed_mentions(no_mentions()),
        )
        .await;
}

async fn download_manifest(data: &BotData, url: &str) -> Result<String, String> {
    let response = data
        .http
        .get(url)
        .timeout(ONBOARD_DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|_| "Could not download the manifest.".to_string())?;
    if !response.status().is_success() {
        return Err("Could not download the manifest.".into());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| "Could not download the manifest.".to_string())?;
    if bytes.len() as u64 > super::catalog::MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest is larger than {} bytes",
            super::catalog::MAX_MANIFEST_BYTES
        ));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| "Manifest is not valid UTF-8.".to_string())
}

pub async fn handle_integrate(ctx: &Context, data: &BotData, cmd: &CommandInteraction) {
    let Some(guild) = cmd.guild_id.map(|id| id.get()) else {
        let _ = cmd
            .create_response(ctx, ephemeral("`/integrate` only works in a server."))
            .await;
        return;
    };
    if !manage_guild(cmd) {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("You need Manage Server to change integrations."),
            )
            .await;
        return;
    }
    let Some((name, opts)) = subcommand(cmd) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integrate command."))
            .await;
        return;
    };
    match name {
        "list" => list(ctx, data, cmd, guild).await,
        "enable" => enable(ctx, data, cmd, opts, guild).await,
        "disable" => disable(ctx, data, cmd, opts, guild).await,
        "op" => set_op(ctx, data, cmd, opts, guild).await,
        "config" => set_config(ctx, data, cmd, opts, guild).await,
        "webhook" => webhook(ctx, data, cmd, opts, guild).await,
        _ => {
            let _ = cmd
                .create_response(ctx, ephemeral("Unknown integrate command."))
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

fn subcommand(cmd: &CommandInteraction) -> Option<(&str, &[serenity::all::CommandDataOption])> {
    let opt = cmd.data.options.first()?;
    match &opt.value {
        CommandDataOptionValue::SubCommand(opts) => Some((opt.name.as_str(), opts)),
        _ => None,
    }
}

fn string_opt(opts: &[serenity::all::CommandDataOption], name: &str) -> Option<String> {
    opts.iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::String(s) => Some(s.clone()),
            _ => None,
        })
}

fn bool_opt(opts: &[serenity::all::CommandDataOption], name: &str) -> Option<bool> {
    opts.iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::Boolean(v) => Some(*v),
            _ => None,
        })
}

fn find_manifest(data: &BotData, id: &str) -> Option<Arc<Manifest>> {
    data.registry.find(id).map(|item| Arc::new(item.manifest))
}

async fn install_needs_setup(data: &BotData, guild: u64, id: &str) -> bool {
    let Some(manifest) = find_manifest(data, id) else {
        return true;
    };
    if !data.store.is_enabled(guild, id).await {
        return true;
    }
    if let Some(name) = manifest.auth.secret.as_deref() {
        if manifest.auth.kind != super::manifest::AuthKind::None
            && !data.store.secret_available(guild, &manifest, name).await
        {
            return true;
        }
    }
    if let Some(inbound) = &manifest.inbound {
        if !data
            .store
            .secret_available(guild, &manifest, &inbound.secret)
            .await
        {
            return true;
        }
    }
    let overrides = data.store.config_overrides(guild, id).await;
    let resolved = super::executor::resolve_config(&manifest, guild, &overrides);
    for (name, decl) in &manifest.config {
        if decl.required && decl.default_from.is_none() && !resolved.contains_key(name) {
            return true;
        }
    }
    false
}

async fn catalog_ready(data: &BotData, guild: u64, id: &str) -> bool {
    if data.registry.is_catalog_id(id) {
        data.store.is_installed(guild, id).await
    } else {
        data.registry.find(id).is_some()
    }
}

async fn list(ctx: &Context, data: &BotData, cmd: &CommandInteraction, guild: u64) {
    let mut lines = Vec::new();
    let manifests = data.guild_manifests(guild).await;
    for manifest in &manifests {
        let on = data.store.is_enabled(guild, &manifest.id).await;
        let mut disabled = Vec::new();
        for op in manifest.ops.keys() {
            if on && !data.store.op_enabled(guild, &manifest.id, op).await {
                disabled.push(op.clone());
            }
        }
        let state = if on { "enabled" } else { "disabled" };
        let extra = if disabled.is_empty() {
            String::new()
        } else {
            format!(" (off: {})", disabled.join(", "))
        };
        lines.push(format!("`{}` — {state}{extra}", manifest.id));
    }
    let content = if lines.is_empty() {
        "No integrations are installed. See `/integrations catalog`.".to_string()
    } else {
        lines.join("\n")
    };
    let _ = cmd.create_response(ctx, ephemeral(content)).await;
}

async fn enable(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "integration") else {
        return;
    };
    if !catalog_ready(data, guild, &id).await {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral(
                    "Unknown integration. Install catalog entries with `/integrations install`.",
                ),
            )
            .await;
        return;
    }
    let Some(manifest) = find_manifest(data, &id) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    };
    if !data.store.has_key() && !manifest.secrets.is_empty() {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("Set HUSK_SECRETS_KEY before saving an integration key."),
            )
            .await;
        return;
    }
    if manifest.secrets.is_empty() {
        if let Err(err) = data.store.set_enabled(guild, &id, true).await {
            let _ = cmd
                .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
                .await;
            return;
        }
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Enabled `{id}`.")))
            .await;
        return;
    }
    let mut rows = Vec::new();
    for (name, decl) in &manifest.secrets {
        let label = decl.description.clone().unwrap_or_else(|| name.clone());
        let label: String = label.chars().take(45).collect();
        let input = CreateInputText::new(InputTextStyle::Short, label, name)
            .required(name == "api_key")
            .max_length(200);
        rows.push(CreateActionRow::InputText(input));
    }
    let modal =
        CreateModal::new(format!("husk:secret:{id}"), format!("Keys for {id}")).components(rows);
    let _ = cmd
        .create_response(ctx, CreateInteractionResponse::Modal(modal))
        .await;
}

async fn disable(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "integration") else {
        return;
    };
    if !catalog_ready(data, guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    }
    if let Err(err) = data.store.set_enabled(guild, &id, false).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let _ = cmd
        .create_response(ctx, ephemeral(format!("Disabled `{id}`.")))
        .await;
}

async fn set_op(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "integration") else {
        return;
    };
    let Some(op) = string_opt(opts, "op") else {
        return;
    };
    let Some(enabled) = bool_opt(opts, "enabled") else {
        return;
    };
    if !catalog_ready(data, guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    }
    let Some(manifest) = find_manifest(data, &id) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    };
    if !manifest.ops.contains_key(&op) {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown operation."))
            .await;
        return;
    }
    if let Err(err) = data.store.set_op(guild, &id, &op, enabled).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let word = if enabled { "enabled" } else { "disabled" };
    let _ = cmd
        .create_response(ctx, ephemeral(format!("`{id}__{op}` is {word}.")))
        .await;
}

async fn set_config(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "integration") else {
        return;
    };
    let Some(key) = string_opt(opts, "key") else {
        return;
    };
    let Some(value) = string_opt(opts, "value") else {
        return;
    };
    if !catalog_ready(data, guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    }
    let Some(manifest) = find_manifest(data, &id) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    };
    if !manifest.config.contains_key(&key) {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown config key."))
            .await;
        return;
    }
    let value = value.trim();
    if value.is_empty() {
        let _ = cmd
            .create_response(ctx, ephemeral("Config value is empty."))
            .await;
        return;
    }
    if key == "base_url" {
        if let Err(err) =
            crate::integrations::validate::validate_base_url(value, manifest.allow_http)
        {
            let _ = cmd.create_response(ctx, ephemeral(err)).await;
            return;
        }
        if data
            .registry
            .find(&id)
            .is_some_and(|item| item.origin == super::catalog::ManifestOrigin::Onboarded)
        {
            if let Err(err) =
                super::ssrf::validate_onboard_base_url(value, data.registry.allowlist()).await
            {
                let _ = cmd.create_response(ctx, ephemeral(err)).await;
                return;
            }
        }
    }
    if let Err(err) = data.store.set_config(guild, &id, &key, value).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let _ = cmd
        .create_response(ctx, ephemeral(format!("Saved `{id}` config `{key}`.")))
        .await;
}

async fn webhook(
    ctx: &Context,
    data: &BotData,
    cmd: &CommandInteraction,
    opts: &[serenity::all::CommandDataOption],
    guild: u64,
) {
    let Some(id) = string_opt(opts, "integration") else {
        return;
    };
    let Some(event) = string_opt(opts, "event") else {
        return;
    };
    let Some(channel) = opts
        .iter()
        .find(|o| o.name == "channel")
        .and_then(|o| match &o.value {
            CommandDataOptionValue::Channel(id) => Some(*id),
            _ => None,
        })
    else {
        let _ = cmd.create_response(ctx, ephemeral("Pick a channel.")).await;
        return;
    };
    if !catalog_ready(data, guild, &id).await {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    }
    let Some(manifest) = find_manifest(data, &id) else {
        let _ = cmd
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    };
    let known = manifest
        .inbound
        .as_ref()
        .is_some_and(|inbound| inbound.events.contains_key(&event));
    if !known {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("That integration has no such webhook event."),
            )
            .await;
        return;
    }
    if !data.store.is_enabled(guild, &id).await {
        let _ = cmd
            .create_response(
                ctx,
                ephemeral("Enable the integration before adding a webhook."),
            )
            .await;
        return;
    }
    let token = new_token();
    let route = WebhookRoute {
        token_hash: super::webhook::hash_token(&token),
        channel_id: channel.get(),
        event,
    };
    if let Err(err) = data.store.set_webhook(guild, &id, route).await {
        let _ = cmd
            .create_response(ctx, ephemeral(format!("Could not save that: {err}")))
            .await;
        return;
    }
    let content = format!(
        "Webhook path (shown once; only the hash is stored):\n`/hooks/{id}/{token}`\n\
         Point a Cloudflare Tunnel hostname at `HUSK_WEBHOOK_ADDR` and give Raid-Helper that public URL. \
         Raid-Helper webhooks require Premium. A new URL replaces the previous one for this event."
    );
    let _ = cmd.create_response(ctx, ephemeral(content)).await;
}

pub async fn handle_secret_modal(ctx: &Context, data: &BotData, modal: &ModalInteraction) {
    let Some(id) = modal.data.custom_id.strip_prefix("husk:secret:") else {
        return;
    };
    let Some(guild) = modal.guild_id else {
        let _ = modal
            .create_response(ctx, ephemeral("`/integrate` only works in a server."))
            .await;
        return;
    };
    let perms = modal.member.as_ref().and_then(|m| m.permissions);
    let allowed = perms
        .map(|p| p.contains(Permissions::MANAGE_GUILD) || p.contains(Permissions::ADMINISTRATOR))
        .unwrap_or(false);
    if !allowed {
        let _ = modal
            .create_response(ctx, ephemeral("You need Manage Server to save a key."))
            .await;
        return;
    }
    if !catalog_ready(data, guild.get(), id).await {
        let _ = modal
            .create_response(ctx, ephemeral("Unknown integration."))
            .await;
        return;
    }
    let mut saved = Vec::new();
    for row in &modal.data.components {
        for comp in &row.components {
            let serenity::all::ActionRowComponent::InputText(input) = comp else {
                continue;
            };
            let Some(value) = input.value.as_deref() else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            if let Err(err) = data
                .store
                .set_secret(guild.get(), id, &input.custom_id, value)
                .await
            {
                let _ = modal
                    .create_response(ctx, ephemeral(format!("Could not store the key: {err}")))
                    .await;
                return;
            }
            saved.push(input.custom_id.clone());
        }
    }
    if let Err(err) = data.store.set_enabled(guild.get(), id, true).await {
        let _ = modal
            .create_response(ctx, ephemeral(format!("Could not enable it: {err}")))
            .await;
        return;
    }
    let names = if saved.is_empty() {
        "no new keys".to_string()
    } else {
        saved.join(", ")
    };
    // Names only. The values are not included.
    let _ = modal
        .create_response(
            ctx,
            ephemeral(format!(
                "Enabled `{id}`. Stored {names}. The values are not shown again."
            )),
        )
        .await;
}

pub async fn handle_component(ctx: &Context, data: &BotData, component: &ComponentInteraction) {
    let Some((kind, token)) = token_from_custom_id(&component.data.custom_id) else {
        return;
    };
    let user_id = component.user.id.get();
    let peeked = {
        let mut redis = data.redis.lock().await;
        let mut pending = RedisPending {
            conn: &mut redis.conn,
        };
        match pending.peek(token).await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!("pending lookup failed: {err}");
                None
            }
        }
    };
    let Some(record) = peeked else {
        let expired = "That confirmation expired or was already used.";
        let _ = component
            .create_response(
                ctx,
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .content(expired)
                        .components(Vec::new())
                        .allowed_mentions(no_mentions()),
                ),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), None, expired).await;
        return;
    };
    if record.invoker_id != user_id {
        let _ = component
            .create_response(
                ctx,
                ephemeral("Only the person who asked can confirm this."),
            )
            .await;
        return;
    }
    if !super::confirm::guild_matches(
        record.action.guild_id(),
        component.guild_id.map(|g| g.get()),
    ) {
        let _ = component
            .create_response(
                ctx,
                ephemeral("That confirmation belongs to a different server."),
            )
            .await;
        return;
    }
    if kind == "cancel" {
        let _ = take(data, token, user_id).await;
        let _ = component
            .create_response(
                ctx,
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .content("Cancelled.")
                        .components(Vec::new())
                        .allowed_mentions(no_mentions()),
                ),
            )
            .await;
        record_history_outcome(
            data,
            component.channel_id.get(),
            Some(record.action.summary()),
            "Cancelled.",
        )
        .await;
        return;
    }

    let Some(guild_id) = component.guild_id else {
        let _ = component
            .create_response(ctx, ephemeral("Confirmations only work in a server."))
            .await;
        return;
    };

    match &record.action {
        crate::tools::PendingAction::DiscordAdmin(_)
        | crate::tools::PendingAction::DiscordAdminBatch(_) => {
            confirm_discord_admin(
                ctx,
                data,
                component,
                token,
                user_id,
                guild_id.get(),
                &record.action,
            )
            .await;
        }
        crate::tools::PendingAction::Integration(_) => {
            confirm_integration(ctx, data, component, &record, token, user_id, guild_id).await;
        }
    }
}

async fn confirm_discord_admin(
    ctx: &Context,
    data: &BotData,
    component: &ComponentInteraction,
    token: &str,
    user_id: u64,
    guild_id: u64,
    action: &crate::tools::PendingAction,
) {
    let summary = action.summary();
    acknowledge_applying(ctx, component, confirm_action_count(action)).await;
    let taken = take(data, token, user_id).await;
    let TakeResult::Taken(record) = taken else {
        let expired = "That confirmation expired or was already used.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(expired)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(summary), expired).await;
        return;
    };
    let verified =
        match crate::discord_admin::VerifiedConfirm::verify(&record.action, user_id, guild_id) {
            Ok(proof) => proof,
            Err(err) => {
                let content = clip_discord(&err.into_tool_text());
                let _ = component
                    .edit_response(
                        ctx,
                        EditInteractionResponse::new()
                            .content(&content)
                            .components(Vec::new()),
                    )
                    .await;
                record_history_outcome(data, component.channel_id.get(), Some(summary), &content)
                    .await;
                return;
            }
        };
    let actions = match record.action {
        crate::tools::PendingAction::DiscordAdmin(pending) => vec![pending],
        crate::tools::PendingAction::DiscordAdminBatch(batch) => batch.actions,
        crate::tools::PendingAction::Integration(_) => return,
    };
    let gateway = crate::discord_admin::SerenityGuildAdmin::new(ctx.http.clone());
    let limit = crate::discord_admin::RedisWriteLimit {
        redis: data.redis.clone(),
    };
    let bot_id = ctx.cache.current_user().id.get();
    let (progress_tx, progress_handle) = spawn_batch_progress(ctx, component, actions.len());
    let result = if let [pending] = actions.as_slice() {
        crate::discord_admin::execute_confirmed(
            &gateway,
            data.store.as_ref(),
            &limit,
            pending,
            bot_id,
            verified,
        )
        .await
    } else {
        crate::discord_admin::execute_confirmed_batch_with_progress(
            &gateway,
            data.store.as_ref(),
            &limit,
            &actions,
            bot_id,
            verified,
            progress_tx.as_ref(),
        )
        .await
    };
    drop(progress_tx);
    if let Some(handle) = progress_handle {
        let _ = handle.await;
    }
    let content = match result {
        Ok(text) => clip_discord(&text),
        Err(err) => {
            let text = err.into_tool_text();
            tracing::warn!(
                guild_id,
                invoker_id = user_id,
                action_count = actions.len(),
                error = %text,
                "Discord confirm execution failed"
            );
            clip_discord(&text)
        }
    };
    let _ = component
        .edit_response(
            ctx,
            EditInteractionResponse::new()
                .content(&content)
                .components(Vec::new()),
        )
        .await;
    record_history_outcome(data, component.channel_id.get(), Some(summary), &content).await;
}

async fn confirm_integration(
    ctx: &Context,
    data: &BotData,
    component: &ComponentInteraction,
    record: &PendingRecord,
    token: &str,
    user_id: u64,
    guild_id: serenity::all::GuildId,
) {
    let summary = record.action.summary().to_string();
    acknowledge_applying(ctx, component, 1).await;
    let taken = take(data, token, user_id).await;
    let TakeResult::Taken(record) = taken else {
        let expired = "That confirmation expired or was already used.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(expired)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(&summary), expired).await;
        return;
    };
    let verified = match crate::discord_admin::VerifiedConfirm::verify(
        &record.action,
        user_id,
        guild_id.get(),
    ) {
        Ok(proof) => proof,
        Err(err) => {
            let content = clip_discord(&err.into_tool_text());
            let _ = component
                .edit_response(
                    ctx,
                    EditInteractionResponse::new()
                        .content(&content)
                        .components(Vec::new()),
                )
                .await;
            record_history_outcome(data, component.channel_id.get(), Some(&summary), &content)
                .await;
            return;
        }
    };
    let Some(tool_cx) = confirm_context(ctx, data, component, &record).await else {
        let content = "Permissions changed, so this was not applied.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(content)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(&summary), content).await;
        return;
    };
    let crate::tools::PendingAction::Integration(action) = record.action else {
        return;
    };
    let manifest = find_manifest(data, &action.integration_id);
    if manifest.is_some() && !catalog_ready(data, guild_id.get(), &action.integration_id).await {
        let content = "That integration is no longer available.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(content)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(&summary), content).await;
        return;
    }
    let Some(manifest) = manifest else {
        let content = "That integration is no longer available.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(content)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(&summary), content).await;
        return;
    };
    let Some(op) = manifest.ops.get(&action.op_name) else {
        return;
    };
    if !crate::integrations::executor::permissions_allow(op, &tool_cx) {
        let content = "Permissions changed, so this was not applied.";
        let _ = component
            .edit_response(
                ctx,
                EditInteractionResponse::new()
                    .content(content)
                    .components(Vec::new()),
            )
            .await;
        record_history_outcome(data, component.channel_id.get(), Some(&summary), content).await;
        return;
    }
    let overrides = data
        .store
        .config_overrides(guild_id.get(), &manifest.id)
        .await;
    let secret_name = manifest.auth.secret.clone();
    let mut secret = None;
    if op.auth.unwrap_or(true) {
        if let Some(name) = &secret_name {
            secret = data
                .store
                .reveal_secret_or_env(guild_id.get(), manifest.as_ref(), name)
                .await
                .ok()
                .flatten();
        }
    }
    let result = data
        .executor
        .execute_confirmed_with_config(
            manifest.as_ref(),
            &action,
            &tool_cx,
            secret.as_deref(),
            &overrides,
            verified,
        )
        .await;
    if let Some(value) = secret.as_mut() {
        use zeroize::Zeroize;
        value.zeroize();
    }
    let content = match result {
        Ok(_) => clip_discord(&super::executor::receipt_for(&action.summary)),
        Err(err) => clip_discord(&err.into_tool_text()),
    };
    let _ = component
        .edit_response(
            ctx,
            EditInteractionResponse::new()
                .content(&content)
                .components(Vec::new()),
        )
        .await;
    record_history_outcome(
        data,
        component.channel_id.get(),
        Some(&action.summary),
        &content,
    )
    .await;
}

async fn record_history_outcome(
    data: &BotData,
    thread_id: u64,
    summary: Option<&str>,
    outcome: &str,
) {
    let mut redis = data.redis.lock().await;
    if let Err(err) = redis
        .record_confirm_outcome(thread_id, summary, outcome)
        .await
    {
        tracing::warn!("failed to update thread confirmation history: {err}");
    }
}

async fn take(data: &BotData, token: &str, invoker: u64) -> TakeResult {
    let mut redis = data.redis.lock().await;
    RedisPending {
        conn: &mut redis.conn,
    }
    .take_if_invoker(token, invoker)
    .await
    .unwrap_or(TakeResult::Missing)
}

async fn confirm_context(
    ctx: &Context,
    data: &BotData,
    component: &ComponentInteraction,
    record: &PendingRecord,
) -> Option<ToolContext> {
    let guild_id = component.guild_id?;
    let member = component.member.as_ref()?;
    let private_thread = match component.channel_id.to_channel(&ctx.http).await {
        Ok(Channel::Guild(gc)) => gc.kind == ChannelType::PrivateThread,
        _ => false,
    };
    let bot_id = ctx.cache.current_user().id;
    let cached_roles = ctx
        .cache
        .guild(guild_id)
        .and_then(|g| g.members.get(&bot_id).map(|m| m.roles.clone()));
    let bot_roles = match cached_roles {
        Some(roles) if !roles.is_empty() => roles,
        _ => guild_id
            .member(&ctx.http, bot_id)
            .await
            .map(|m| m.roles)
            .unwrap_or_default(),
    };
    let resolved = perms::resolve_interaction(
        InteractionPerms {
            guild_id,
            channel_id: component.channel_id,
            invoker_id: component.user.id,
            member_perms: member.permissions,
            app_perms: component.app_permissions,
            invoker_roles: member.roles.clone(),
            timed_out: perms::is_timed_out(member.communication_disabled_until),
            private_thread,
            bot_id,
            bot_member: None,
        },
        ctx.cache.clone(),
        ctx.http.clone(),
    )?;
    // `bot_member` was not passed; copy the roles we resolved onto the context.
    let mut cx = context_from_resolved(data.http.clone(), resolved);
    cx.bot_roles = bot_roles;
    cx.channels = Arc::new(perms::DiscordChannelView {
        cache: ctx.cache.clone(),
        http: ctx.http.clone(),
        invoker_id: component.user.id,
        bot_id,
    });
    if cx.invoker_id.get() != record.invoker_id {
        return None;
    }
    Some(cx)
}

pub fn context_from_resolved(http: HttpClient, resolved: perms::ResolvedPerms) -> ToolContext {
    let channels = resolved.channel_view();
    ToolContext {
        http,
        guild_id: Some(resolved.guild_id),
        channel_id: resolved.channel_id,
        perm_channel_id: resolved.perm_channel_id,
        invoker_id: resolved.invoker_id,
        invoker_perms: resolved.invoker_perms,
        bot_perms: resolved.bot_perms,
        invoker_roles: resolved.invoker_roles.clone(),
        bot_id: resolved.bot_id,
        bot_roles: resolved.bot_roles.clone(),
        timed_out: resolved.timed_out,
        private_thread: resolved.private_thread,
        channels,
        turn: crate::tools::TurnLimits::new(),
    }
}

pub fn confirm_message(summary: &str, token: &str) -> CreateMessage {
    confirm_prompt(summary, token, false)
}

pub fn confirm_prompt(summary: &str, token: &str, batch: bool) -> CreateMessage {
    CreateMessage::new()
        .content(clip_discord(summary))
        .components(confirm_buttons(token, batch))
        .allowed_mentions(no_mentions())
}

/// Edit an existing status message into the Confirm / Cancel card.
pub fn confirm_edit(summary: &str, token: &str, batch: bool) -> EditMessage {
    EditMessage::new()
        .content(clip_discord(summary))
        .components(confirm_buttons(token, batch))
        .allowed_mentions(no_mentions())
}

fn confirm_buttons(token: &str, batch: bool) -> Vec<CreateActionRow> {
    let confirm = CreateButton::new(confirm_id(token))
        .label(if batch { "Confirm all" } else { "Confirm" })
        .style(ButtonStyle::Success);
    let cancel = CreateButton::new(crate::integrations::cancel_id(token))
        .label("Cancel")
        .style(ButtonStyle::Secondary);
    vec![CreateActionRow::Buttons(vec![confirm, cancel])]
}

fn confirm_action_count(action: &crate::tools::PendingAction) -> usize {
    match action {
        crate::tools::PendingAction::DiscordAdminBatch(batch) => batch.actions.len().max(1),
        _ => 1,
    }
}

pub(crate) fn applying_text(count: usize) -> String {
    if count > 1 {
        format!("-# Applying {count} server changes…")
    } else {
        "-# Applying 1 server change…".to_string()
    }
}

pub(crate) fn applying_step_text(step: usize, total: usize) -> String {
    if total > 1 {
        format!("-# Applying {step}/{total} server changes…")
    } else {
        applying_text(1)
    }
}

fn spawn_batch_progress(
    ctx: &Context,
    component: &ComponentInteraction,
    total: usize,
) -> (
    Option<tokio::sync::mpsc::UnboundedSender<crate::discord_admin::BatchApplyProgress>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    if total <= 1 {
        return (None, None);
    }
    let (tx, mut rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::discord_admin::BatchApplyProgress>();
    let component = component.clone();
    let http = ctx.http.clone();
    let handle = tokio::spawn(async move {
        while let Some(step) = rx.recv().await {
            if step.total <= 1 {
                continue;
            }
            let _ = component
                .edit_response(
                    &http,
                    EditInteractionResponse::new()
                        .content(applying_step_text(step.step, step.total))
                        .components(Vec::new()),
                )
                .await;
        }
    });
    (Some(tx), Some(handle))
}

async fn acknowledge_applying(ctx: &Context, component: &ComponentInteraction, count: usize) {
    if let Err(err) = component
        .create_response(
            ctx,
            CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content(applying_text(count))
                    .components(Vec::new())
                    .allowed_mentions(no_mentions()),
            ),
        )
        .await
    {
        tracing::warn!("confirm acknowledge failed: {err}");
    }
}

fn clip_discord(text: &str) -> String {
    if text.chars().count() <= 1900 {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(1900).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applying_text_uses_muted_subtext() {
        assert_eq!(applying_text(1), "-# Applying 1 server change…");
        assert_eq!(applying_text(3), "-# Applying 3 server changes…");
        assert_eq!(applying_step_text(1, 3), "-# Applying 1/3 server changes…");
        assert_eq!(applying_step_text(1, 1), "-# Applying 1 server change…");
    }

    #[test]
    fn onboard_download_timeout_is_short() {
        assert_eq!(ONBOARD_DOWNLOAD_TIMEOUT, Duration::from_secs(15));
    }

    #[test]
    fn integration_receipt_is_human_readable() {
        assert_eq!(
            super::super::executor::receipt_for(
                "Sign you up as Healer for Raid-Helper event 123456?",
            ),
            "Applied: Sign you up as Healer for Raid-Helper event 123456."
        );
        assert_eq!(super::super::executor::receipt_for(""), "Applied.");
    }
}
