//! Live integration registry. Catalog, extra-dir, and onboarded manifests
//! share one snapshot. Onboard writes a file and swaps the snapshot with no
//! restart.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use super::catalog::{
    load_runtime, load_source, Catalog, FailedManifest, LoadedManifest, ManifestOrigin,
    MAX_MANIFEST_BYTES,
};
use super::inspect::{format_catalog, CatalogListing};
use super::manifest::Manifest;
use super::ssrf::{
    check_onboard_base_url, check_resolved_addrs, hostname_needs_resolution, Allowlist,
};
use super::store::IntegrationStore;

/// Process-wide manifests plus the onboarded directory used across restarts.
pub struct LiveRegistry {
    inner: RwLock<Catalog>,
    extra_dir: Option<PathBuf>,
    onboarded_dir: PathBuf,
    allow: Allowlist,
}

impl LiveRegistry {
    pub fn load(
        extra_dir: Option<&Path>,
        onboarded_dir: PathBuf,
        allow: Allowlist,
    ) -> Result<Arc<Self>, String> {
        let catalog = load_runtime(extra_dir, Some(onboarded_dir.as_path()), &allow)?;
        Ok(Arc::new(Self {
            inner: RwLock::new(catalog),
            extra_dir: extra_dir.map(Path::to_path_buf),
            onboarded_dir,
            allow,
        }))
    }

    #[cfg(test)]
    pub fn from_catalog(catalog: Catalog, onboarded_dir: PathBuf, allow: Allowlist) -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(catalog),
            extra_dir: None,
            onboarded_dir,
            allow,
        })
    }

    pub fn snapshot(&self) -> Catalog {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn allowlist(&self) -> &Allowlist {
        &self.allow
    }

    pub fn find(&self, id: &str) -> Option<LoadedManifest> {
        self.snapshot()
            .loaded
            .into_iter()
            .find(|item| item.manifest.id == id)
    }

    pub fn is_catalog_id(&self, id: &str) -> bool {
        self.snapshot()
            .loaded
            .iter()
            .any(|item| item.manifest.id == id && item.origin == ManifestOrigin::Catalog)
    }

    pub fn catalog_listings(&self, installed: &[(String, bool)]) -> Vec<CatalogListing> {
        self.snapshot()
            .loaded
            .iter()
            .filter(|item| item.origin == ManifestOrigin::Catalog)
            .map(|item| CatalogListing::from_loaded(item, installed))
            .collect()
    }

    pub fn format_catalog(&self, installed: &[(String, bool)]) -> String {
        format_catalog(&self.catalog_listings(installed))
    }

    /// Manifests this guild may see in `/integrations` and `/integrate`.
    pub async fn visible_for_guild(
        &self,
        store: &IntegrationStore,
        guild: u64,
    ) -> (Vec<LoadedManifest>, Vec<FailedManifest>) {
        let snapshot = self.snapshot();
        let mut loaded = Vec::new();
        for item in snapshot.loaded {
            if item.origin == ManifestOrigin::Catalog
                && !store.is_installed(guild, &item.manifest.id).await
            {
                continue;
            }
            loaded.push(item);
        }
        (loaded, snapshot.failed)
    }

    pub async fn manifests_for_guild(
        &self,
        store: &IntegrationStore,
        guild: u64,
    ) -> Vec<Arc<Manifest>> {
        let (loaded, _) = self.visible_for_guild(store, guild).await;
        loaded
            .into_iter()
            .map(|item| Arc::new(item.manifest))
            .collect()
    }

    /// Validate, persist, and hot-load a custom TOML manifest.
    pub async fn onboard_toml(&self, filename: &str, source: &str) -> Result<String, String> {
        if !filename.to_ascii_lowercase().ends_with(".toml") {
            return Err("Attach a .toml manifest.".into());
        }
        if source.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!(
                "manifest is larger than {MAX_MANIFEST_BYTES} bytes"
            ));
        }
        let manifest = load_source(filename, source).map_err(|failed| {
            failed
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.render())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
        check_onboard_base_url(&manifest.base_url, &self.allow)?;
        resolve_and_check(&manifest.base_url, &self.allow).await?;
        if self.is_catalog_id(&manifest.id) {
            return Err(format!(
                "`{}` is a catalog integration. Install it with `/integrations install`.",
                manifest.id
            ));
        }
        {
            let snapshot = self.snapshot();
            if snapshot
                .loaded
                .iter()
                .any(|item| item.manifest.id == manifest.id && item.origin == ManifestOrigin::Extra)
            {
                return Err(format!(
                    "`{}` is already loaded from HUSK_MANIFESTS_DIR.",
                    manifest.id
                ));
            }
            for item in &snapshot.loaded {
                if item.manifest.id == manifest.id {
                    continue;
                }
                for op in manifest.ops.keys() {
                    let tool = manifest.tool_name(op);
                    if item
                        .manifest
                        .ops
                        .keys()
                        .any(|other| item.manifest.tool_name(other) == tool)
                    {
                        return Err(format!(
                            "tool name `{tool}` conflicts with `{}`",
                            item.manifest.id
                        ));
                    }
                }
            }
        }
        persist_onboarded(&self.onboarded_dir, &manifest.id, source)?;
        self.reload()?;
        Ok(manifest.id)
    }

    pub fn reload(&self) -> Result<(), String> {
        let catalog = load_runtime(
            self.extra_dir.as_deref(),
            Some(self.onboarded_dir.as_path()),
            &self.allow,
        )?;
        *self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = catalog;
        Ok(())
    }
}

async fn resolve_and_check(base_url: &str, allow: &Allowlist) -> Result<(), String> {
    let Some(host) = hostname_needs_resolution(base_url, allow) else {
        return Ok(());
    };
    let looked = tokio::net::lookup_host((host.as_str(), 0)).await;
    let Ok(iter) = looked else {
        // Literal and hostname blocklists already ran. A temporary DNS miss
        // does not by itself prove the host is private.
        return Ok(());
    };
    let ips: Vec<_> = iter.map(|addr| addr.ip()).collect();
    if ips.is_empty() {
        return Ok(());
    }
    check_resolved_addrs(&host, &ips, allow)
}

fn persist_onboarded(dir: &Path, id: &str, source: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("could not save manifest: {err}"))?;
    let path = dir.join(format!("{id}.toml"));
    let tmp = dir.join(format!("{id}.toml.tmp"));
    std::fs::write(&tmp, source.as_bytes())
        .map_err(|err| format!("could not save manifest: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|err| format!("could not save manifest: {err}"))?;
    Ok(())
}

/// Default onboarded directory beside the integration state file.
pub fn onboarded_dir_for_state(state_path: &Path) -> PathBuf {
    state_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("husk-onboarded")
}

/// Owner gate for `/integrations onboard`. Fail closed when unset.
pub fn onboard_gate(owner_id: Option<u64>, user_id: u64) -> Result<(), &'static str> {
    let Some(owner_id) = owner_id else {
        return Err("Custom manifests are disabled until HUSK_OWNER_ID is set.");
    };
    if user_id != owner_id {
        return Err("Only the bot owner can onboard a custom manifest.");
    }
    Ok(())
}

/// Manage Server gate used by catalog, install, uninstall, and status.
pub fn manage_server_gate(has_manage_guild: bool) -> Result<(), &'static str> {
    if has_manage_guild {
        Ok(())
    } else {
        Err("You need Manage Server to inspect integrations.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::catalog::load_builtin_catalog;
    use crate::tools::ToolContext;
    use serenity::all::{ChannelId, GuildId, Permissions, UserId};
    use std::sync::Arc;

    fn demo_toml(id: &str, base: &str) -> String {
        format!(
            r#"
id = "{id}"
display_name = "Demo"
base_url = "{base}"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
"#
        )
    }

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "husk-onboard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("temp");
        path
    }

    fn cx(guild: u64) -> ToolContext {
        ToolContext {
            http: crate::fetch::test_client(),
            guild_id: Some(GuildId::new(guild)),
            channel_id: ChannelId::new(1),
            perm_channel_id: ChannelId::new(1),
            invoker_id: UserId::new(7),
            invoker_perms: Permissions::all(),
            bot_perms: Permissions::all(),
            invoker_roles: Vec::new(),
            bot_id: UserId::new(9),
            bot_roles: Vec::new(),
            timed_out: false,
            private_thread: false,
            channels: Arc::new(crate::perms::MapChannelView { rows: vec![] }),
            turn: crate::tools::TurnLimits::new(),
        }
    }

    #[tokio::test]
    async fn catalog_hidden_until_installed_and_isolated_by_guild() {
        let dir = temp_dir();
        let registry = LiveRegistry::from_catalog(
            load_builtin_catalog().expect("catalog"),
            dir.join("husk-onboarded"),
            Allowlist::default(),
        );
        let store = IntegrationStore::memory();
        let guild_a = 11;
        let guild_b = 22;

        let visible_a = registry.manifests_for_guild(&store, guild_a).await;
        assert!(
            visible_a.iter().all(|manifest| manifest.id != "raidhelper"),
            "catalog leaked before install"
        );
        let tool = crate::integrations::ManifestTool {
            llm_name: "raidhelper__get_event".into(),
            manifest: Arc::new(super::super::validate::load_builtin_id("raidhelper")),
            op_name: "get_event".into(),
            executor: Arc::new(crate::integrations::Executor::for_tests()),
            store: store.clone(),
        };
        assert!(!tool.visible(&cx(guild_a)).await);

        store.set_installed(guild_a, "raidhelper").await.unwrap();
        store
            .set_enabled(guild_a, "raidhelper", true)
            .await
            .unwrap();
        let visible_a = registry.manifests_for_guild(&store, guild_a).await;
        assert!(visible_a.iter().any(|manifest| manifest.id == "raidhelper"));
        assert!(tool.visible(&cx(guild_a)).await);
        assert!(!tool.visible(&cx(guild_b)).await);
        let visible_b = registry.manifests_for_guild(&store, guild_b).await;
        assert!(visible_b.iter().all(|manifest| manifest.id != "raidhelper"));

        store.uninstall(guild_a, "raidhelper").await.unwrap();
        let visible_a = registry.manifests_for_guild(&store, guild_a).await;
        assert!(visible_a.iter().all(|manifest| manifest.id != "raidhelper"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn onboard_persists_hot_loads_and_survives_restart() {
        let dir = temp_dir();
        let onboarded = dir.join("husk-onboarded");
        let registry =
            LiveRegistry::load(None, onboarded.clone(), Allowlist::default()).expect("load");
        let id = registry
            .onboard_toml(
                "custom.toml",
                &demo_toml("custom", "https://example.com/api"),
            )
            .await
            .expect("onboard");
        assert_eq!(id, "custom");
        assert!(registry.find("custom").is_some());
        assert!(onboarded.join("custom.toml").exists());

        let restarted =
            LiveRegistry::load(None, onboarded.clone(), Allowlist::default()).expect("restart");
        assert!(restarted.find("custom").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn onboard_rejects_ssrf_and_does_not_echo_secrets() {
        let dir = temp_dir();
        let registry = LiveRegistry::load(None, dir.join("husk-onboarded"), Allowlist::default())
            .expect("load");
        let secret_toml = demo_toml("leak", "https://127.0.0.1/api").replace(
            "display_name = \"Demo\"",
            "display_name = \"Demo\"\n# api_key = \"super-secret-value\"",
        );
        let err = registry
            .onboard_toml("leak.toml", &secret_toml)
            .await
            .expect_err("ssrf");
        assert!(err.contains("not allowed"), "{err}");
        assert!(!err.contains("super-secret-value"), "{err}");
        assert!(registry.find("leak").is_none());

        let allow = Allowlist::parse(Some("127.0.0.1"));
        let allowed = LiveRegistry::load(None, dir.join("allowed"), allow).expect("allow");
        allowed
            .onboard_toml("lan.toml", &demo_toml("lanbridge", "https://127.0.0.1/api"))
            .await
            .expect("allowlisted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_and_manage_server_gates() {
        assert!(onboard_gate(None, 1).is_err());
        assert!(onboard_gate(Some(9), 1).is_err());
        assert!(onboard_gate(Some(9), 9).is_ok());
        assert!(manage_server_gate(false).is_err());
        assert!(manage_server_gate(true).is_ok());
    }

    #[test]
    fn catalog_listing_includes_description_and_requirements() {
        let registry = LiveRegistry::from_catalog(
            load_builtin_catalog().expect("catalog"),
            PathBuf::from("husk-onboarded"),
            Allowlist::default(),
        );
        let text = registry.format_catalog(&[]);
        assert!(text.contains("`raidhelper`"), "{text}");
        assert!(text.contains("Raid-Helper events"), "{text}");
        assert!(text.contains("api_key"), "{text}");
        assert!(text.contains("`gameserver`"), "{text}");
        assert!(text.contains("base_url"), "{text}");
        assert!(!text.to_lowercase().contains("bearer "), "{text}");
    }
}
