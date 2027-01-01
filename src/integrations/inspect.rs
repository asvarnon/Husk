//! `/integrations` text. Status, tools, tiers, and config errors. No secrets
//! and no raw Discord snowflake ids.

use super::catalog::{Catalog, FailedManifest, LoadedManifest};
use super::manifest::{Access, Manifest};
use super::validate::required_names;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrationStatus {
    Active,
    Disabled,
    Misconfigured,
    Error,
}

impl IntegrationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Misconfigured => "misconfigured",
            Self::Error => "error",
        }
    }
}

/// Guild-local facts the formatter needs. Secret values are never included.
#[derive(Debug, Clone, Default)]
pub struct GuildIntegrationState {
    pub enabled: bool,
    pub disabled_ops: Vec<String>,
    pub stored_secrets: Vec<String>,
    pub secrets_key_present: bool,
    /// Secret names available from a stored value or a set `HUSK_*` env fallback.
    pub available_secrets: Vec<String>,
    /// Config keys resolved from a guild override, `default_from`, or env.
    pub present_config: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IntegrationInspection {
    pub id: String,
    pub display_name: String,
    pub status: IntegrationStatus,
    pub tools: Vec<ToolInspection>,
    pub timeout_secs: u64,
    pub output_max_bytes: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ToolInspection {
    pub name: String,
    pub access: &'static str,
    pub enabled: bool,
    pub requires: Vec<String>,
}

pub fn inspect_loaded(
    item: &LoadedManifest,
    state: &GuildIntegrationState,
) -> IntegrationInspection {
    let manifest = &item.manifest;
    let mut notes = Vec::new();
    let missing = missing_secrets(manifest, state);
    if !missing.is_empty() {
        notes.push(format!(
            "missing secret name(s): {}. Store them with `/integrate enable`.",
            missing.join(", ")
        ));
    }
    let missing_config = missing_config(manifest, state);
    if !missing_config.is_empty() {
        notes.push(format!(
            "missing config key(s): {}. Set them with `/integrate config` or the matching HUSK_ variable.",
            missing_config.join(", ")
        ));
    }
    if !manifest.secrets.is_empty() && !state.secrets_key_present {
        notes.push("HUSK_SECRETS_KEY is unset, so keys cannot be saved.".into());
    }
    if !state.disabled_ops.is_empty() && state.enabled {
        notes.push(format!("ops off: {}", state.disabled_ops.join(", ")));
    }
    let secrets_ready = missing.is_empty()
        && (manifest.secrets.is_empty()
            || state.secrets_key_present
            || secrets_satisfied_by_env(manifest, state));
    let status =
        if !missing.is_empty() || !missing_config.is_empty() || (state.enabled && !secrets_ready) {
            IntegrationStatus::Misconfigured
        } else if state.enabled {
            IntegrationStatus::Active
        } else {
            IntegrationStatus::Disabled
        };
    let tools = manifest
        .ops
        .iter()
        .map(|(op, spec)| ToolInspection {
            name: manifest.tool_name(op),
            access: access_name(spec.access),
            enabled: state.enabled && !state.disabled_ops.iter().any(|name| name == op),
            requires: required_names(spec),
        })
        .collect();
    IntegrationInspection {
        id: manifest.id.clone(),
        display_name: manifest.display_name.clone(),
        status,
        tools,
        timeout_secs: manifest.timeout_secs,
        output_max_bytes: manifest.output_max_bytes,
        notes,
    }
}

pub fn inspect_failed(failed: &FailedManifest) -> IntegrationInspection {
    let id = failed
        .integration
        .clone()
        .unwrap_or_else(|| file_stem(&failed.file));
    IntegrationInspection {
        id,
        display_name: file_stem(&failed.file),
        status: IntegrationStatus::Error,
        tools: Vec::new(),
        timeout_secs: 0,
        output_max_bytes: 0,
        notes: failed
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.render())
            .collect(),
    }
}

pub fn inspect_catalog(
    catalog: &Catalog,
    states: &[(String, GuildIntegrationState)],
) -> Vec<IntegrationInspection> {
    let mut out = Vec::new();
    for item in &catalog.loaded {
        let state = states
            .iter()
            .find(|(id, _)| id == &item.manifest.id)
            .map(|(_, state)| state.clone())
            .unwrap_or_default();
        out.push(inspect_loaded(item, &state));
    }
    for failed in &catalog.failed {
        out.push(inspect_failed(failed));
    }
    out
}

/// One curated catalog row for `/integrations catalog`.
#[derive(Debug, Clone)]
pub struct CatalogListing {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub requirements: Vec<String>,
    pub installed: bool,
}

impl CatalogListing {
    pub fn from_loaded(item: &LoadedManifest, installed: &[(String, bool)]) -> Self {
        let manifest = &item.manifest;
        let mut requirements = Vec::new();
        for name in manifest.secrets.keys() {
            requirements.push(format!("secret {name}"));
        }
        for (name, decl) in &manifest.config {
            if decl.required {
                requirements.push(format!("config {name}"));
            }
        }
        if requirements.is_empty() {
            requirements.push("none".into());
        }
        let description = manifest
            .description
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| manifest.display_name.clone());
        let installed = installed
            .iter()
            .find(|(id, _)| id == &manifest.id)
            .map(|(_, on)| *on)
            .unwrap_or(false);
        Self {
            id: manifest.id.clone(),
            display_name: manifest.display_name.clone(),
            description,
            requirements,
            installed,
        }
    }
}

/// Reply when `/integrations install` is re-run for a catalog entry that is
/// already present in this guild.
pub fn already_installed_reply(id: &str, needs_setup: bool) -> String {
    if needs_setup {
        format!("`{id}` is already installed — run `/integrate enable` to configure and enable it.")
    } else {
        format!("`{id}` is already installed and enabled.")
    }
}

pub fn format_catalog(items: &[CatalogListing]) -> String {
    if items.is_empty() {
        return "No curated integrations are available.".into();
    }
    let mut lines = vec!["Curated integrations. Install one to show it in `/integrations`.".into()];
    for item in items {
        let state = if item.installed {
            "installed"
        } else {
            "available"
        };
        lines.push(format!("`{}` ({}) — {state}", item.id, item.display_name));
        lines.push(format!("  {}", item.description));
        lines.push(format!("  requires: {}", item.requirements.join(", ")));
    }
    clip_discord(&lines.join("\n"))
}

pub fn format_integrations(items: &[IntegrationInspection], filter: Option<&str>) -> String {
    let selected: Vec<&IntegrationInspection> = items
        .iter()
        .filter(|item| filter.is_none_or(|id| item.id == id))
        .collect();
    if selected.is_empty() {
        return match filter {
            Some(id) => format!("No integration named `{id}`."),
            None => "No integrations are loaded.".into(),
        };
    }
    let mut lines = Vec::new();
    for item in selected {
        lines.push(format!(
            "`{}` ({}) — {}",
            item.id,
            item.display_name,
            item.status.as_str()
        ));
        if item.status != IntegrationStatus::Error {
            lines.push(format!(
                "  limits: timeout {}s, output {} bytes",
                item.timeout_secs, item.output_max_bytes
            ));
            for tool in &item.tools {
                let state = if tool.enabled { "on" } else { "off" };
                lines.push(format!(
                    "  `{}` — {} ({state}; requires {})",
                    tool.name,
                    tool.access,
                    tool.requires.join(", ")
                ));
            }
        }
        for note in &item.notes {
            lines.push(format!("  {note}"));
        }
    }
    clip_discord(&lines.join("\n"))
}

fn secret_present(state: &GuildIntegrationState, name: &str) -> bool {
    state.stored_secrets.iter().any(|stored| stored == name)
        || state.available_secrets.iter().any(|stored| stored == name)
}

fn secrets_satisfied_by_env(manifest: &Manifest, state: &GuildIntegrationState) -> bool {
    missing_secrets(manifest, state).is_empty()
}

fn missing_secrets(manifest: &Manifest, state: &GuildIntegrationState) -> Vec<String> {
    if !state.enabled {
        return Vec::new();
    }
    let mut missing = Vec::new();
    if let Some(name) = manifest.auth.secret.as_deref() {
        if manifest.auth.kind != super::manifest::AuthKind::None && !secret_present(state, name) {
            missing.push(name.to_string());
        }
    }
    if let Some(inbound) = &manifest.inbound {
        if !secret_present(state, &inbound.secret) {
            missing.push(inbound.secret.clone());
        }
    }
    missing.sort();
    missing.dedup();
    missing
}

fn missing_config(manifest: &Manifest, state: &GuildIntegrationState) -> Vec<String> {
    if !state.enabled {
        return Vec::new();
    }
    let mut missing = Vec::new();
    for (name, decl) in &manifest.config {
        if !decl.required {
            continue;
        }
        if decl.default_from.is_some() {
            continue;
        }
        if state.present_config.iter().any(|key| key == name) {
            continue;
        }
        missing.push(name.clone());
    }
    missing
}

fn access_name(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::AutoWrite => "auto_write",
        Access::ConfirmWrite => "confirm_write",
    }
}

fn file_stem(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string()
}

fn clip_discord(text: &str) -> String {
    if text.chars().count() <= 1900 {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(1900).collect::<String>())
    }
}

/// True when the text looks like a Discord snowflake. Inspection output must not
/// include raw ids.
#[cfg(test)]
pub fn contains_snowflake(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_digit())
        .any(|part| (17..=20).contains(&part.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::catalog::{load_source, FailedManifest, LoadedManifest};
    use crate::integrations::diagnostic::Diagnostic;

    fn raidhelper() -> LoadedManifest {
        let source = include_str!("../../manifests/raidhelper.toml");
        LoadedManifest {
            file: "raidhelper.toml".into(),
            manifest: load_source("raidhelper.toml", source).expect("raidhelper"),
            origin: crate::integrations::catalog::ManifestOrigin::Catalog,
        }
    }

    #[test]
    fn disabled_raidhelper_lists_tools_and_tiers() {
        let item = raidhelper();
        let view = inspect_loaded(&item, &GuildIntegrationState::default());
        assert_eq!(view.status, IntegrationStatus::Disabled);
        let text = format_integrations(&[view], None);
        assert!(text.contains("`raidhelper`"), "{text}");
        assert!(text.contains("disabled"), "{text}");
        assert!(text.contains("raidhelper__get_event"), "{text}");
        assert!(text.contains("read"), "{text}");
        assert!(text.contains("confirm_write"), "{text}");
        assert!(!contains_snowflake(&text), "{text}");
        assert!(!text.to_lowercase().contains("bearer"), "{text}");
    }

    #[test]
    fn enabled_without_api_key_is_misconfigured() {
        let item = raidhelper();
        let view = inspect_loaded(
            &item,
            &GuildIntegrationState {
                enabled: true,
                disabled_ops: Vec::new(),
                stored_secrets: Vec::new(),
                secrets_key_present: true,
                ..GuildIntegrationState::default()
            },
        );
        assert_eq!(view.status, IntegrationStatus::Misconfigured);
        let text = format_integrations(&[view], None);
        assert!(text.contains("misconfigured"), "{text}");
        assert!(text.contains("api_key"), "{text}");
        assert!(!text.contains("super-secret"), "{text}");
    }

    #[test]
    fn enabled_with_secrets_is_active() {
        let item = raidhelper();
        let view = inspect_loaded(
            &item,
            &GuildIntegrationState {
                enabled: true,
                disabled_ops: vec!["add_signup".into()],
                stored_secrets: vec!["api_key".into(), "webhook_key".into()],
                secrets_key_present: true,
                ..GuildIntegrationState::default()
            },
        );
        assert_eq!(view.status, IntegrationStatus::Active);
        let text = format_integrations(&[view], None);
        assert!(text.contains("active"), "{text}");
        assert!(text.contains("ops off: add_signup"), "{text}");
        assert!(
            text.contains("raidhelper__add_signup` — confirm_write (off"),
            "{text}"
        );
    }

    #[test]
    fn failed_manifest_shows_actionable_error_without_secrets() {
        let failed = FailedManifest {
            file: "custom.toml".into(),
            integration: Some("demo".into()),
            diagnostics: vec![Diagnostic::new(
                "custom.toml",
                Some("demo".into()),
                Some("demo__get".into()),
                Some("ops.get.timeout_secs".into()),
                "timeout_secs must be between 1 and 30",
            )],
        };
        let text = format_integrations(&[inspect_failed(&failed)], None);
        assert!(text.contains("error"), "{text}");
        assert!(text.contains("custom.toml"), "{text}");
        assert!(text.contains("demo__get"), "{text}");
        assert!(text.contains("timeout_secs"), "{text}");
        assert!(!contains_snowflake(&text), "{text}");
    }

    #[test]
    fn snowflake_detector_flags_raw_ids() {
        assert!(contains_snowflake("channel 123456789012345678"));
        assert!(!contains_snowflake("timeout 10s, output 32768 bytes"));
    }

    #[test]
    fn already_installed_reply_points_at_enable_when_setup_is_incomplete() {
        let hint = already_installed_reply("raidhelper", true);
        assert!(hint.contains("already installed"), "{hint}");
        assert!(hint.contains("/integrate enable"), "{hint}");
        let ready = already_installed_reply("raidhelper", false);
        assert!(ready.contains("already installed and enabled"), "{ready}");
        assert!(!ready.contains("/integrate enable"), "{ready}");
    }

    #[test]
    fn catalog_listing_shows_description_and_requirements_without_secrets() {
        let item = raidhelper();
        let listing = CatalogListing::from_loaded(&item, &[]);
        let text = format_catalog(&[listing]);
        assert!(text.contains("`raidhelper`"), "{text}");
        assert!(text.contains("available"), "{text}");
        assert!(text.contains("Raid-Helper events"), "{text}");
        assert!(text.contains("secret api_key"), "{text}");
        assert!(!text.contains("super-secret"), "{text}");
        assert!(!contains_snowflake(&text), "{text}");
    }
}
