//! Per-guild enablement and encrypted secrets.
//!
//! The file is JSON. Secrets are AES-256-GCM with a key from `HUSK_SECRETS_KEY`.
//! Plaintext keys are not written, logged, or returned to the model. Pending
//! confirms and webhook dedupe stay in Redis; this file is the durable part.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use zeroize::Zeroize;

const KEY_VERSION: u32 = 1;

#[derive(Debug)]
pub enum StoreError {
    Io(String),
    Crypto(String),
    MissingKey,
}

impl std::error::Error for StoreError {}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(msg) => write!(f, "{msg}"),
            StoreError::Crypto(msg) => write!(f, "{msg}"),
            StoreError::MissingKey => write!(f, "HUSK_SECRETS_KEY is not set"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct EncryptedSecret {
    nonce: String,
    ciphertext: String,
    key_version: u32,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct GuildIntegration {
    enabled: bool,
    /// Catalog install flag. Absent on legacy rows that were enabled before
    /// the catalog existed; those rows still count as installed.
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    disabled_ops: BTreeSet<String>,
    #[serde(default)]
    config: BTreeMap<String, String>,
    #[serde(default)]
    secrets: BTreeMap<String, EncryptedSecret>,
    #[serde(default)]
    webhooks: Vec<WebhookRoute>,
}

impl GuildIntegration {
    fn counts_as_installed(&self) -> bool {
        self.installed
            || self.enabled
            || !self.disabled_ops.is_empty()
            || !self.config.is_empty()
            || !self.secrets.is_empty()
            || !self.webhooks.is_empty()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct WebhookRoute {
    pub token_hash: String,
    pub channel_id: u64,
    pub event: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct Disk {
    #[serde(default)]
    guilds: BTreeMap<String, BTreeMap<String, GuildIntegration>>,
    /// Per-guild opt-in for native Discord server-management tools. Absent is off.
    #[serde(default)]
    discord_admin: BTreeMap<String, bool>,
}

pub struct IntegrationStore {
    path: PathBuf,
    inner: Mutex<Disk>,
    key: Option<[u8; 32]>,
}

impl IntegrationStore {
    pub async fn open(path: PathBuf, key: Option<[u8; 32]>) -> Result<Arc<Self>, StoreError> {
        let disk = if path.exists() {
            let raw = std::fs::read_to_string(&path).map_err(|e| StoreError::Io(e.to_string()))?;
            serde_json::from_str(&raw).map_err(|e| StoreError::Io(e.to_string()))?
        } else {
            Disk::default()
        };
        Ok(Arc::new(Self {
            path,
            inner: Mutex::new(disk),
            key,
        }))
    }

    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    #[cfg(test)]
    pub fn memory() -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::new(),
            inner: Mutex::new(Disk::default()),
            key: Some(test_key()),
        })
    }

    pub async fn discord_admin_enabled(&self, guild: u64) -> bool {
        let disk = self.inner.lock().await;
        disk.discord_admin
            .get(&guild.to_string())
            .copied()
            .unwrap_or(false)
    }

    pub async fn set_discord_admin(&self, guild: u64, enabled: bool) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        disk.discord_admin.insert(guild.to_string(), enabled);
        self.persist(&disk)
    }

    pub async fn is_enabled(&self, guild: u64, integration: &str) -> bool {
        let disk = self.inner.lock().await;
        disk.guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .map(|row| row.enabled)
            .unwrap_or(false)
    }

    /// True when this guild installed a catalog integration, or a legacy row
    /// already has enablement, secrets, config, or webhooks.
    pub async fn is_installed(&self, guild: u64, integration: &str) -> bool {
        let disk = self.inner.lock().await;
        disk.guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .map(GuildIntegration::counts_as_installed)
            .unwrap_or(false)
    }

    pub async fn set_installed(&self, guild: u64, integration: &str) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        disk.guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default()
            .installed = true;
        self.persist(&disk)
    }

    /// Drop this guild's row for one integration: enablement, ops, config,
    /// secrets, and webhooks. Other guilds are unchanged.
    pub async fn uninstall(&self, guild: u64, integration: &str) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        if let Some(rows) = disk.guilds.get_mut(&guild.to_string()) {
            rows.remove(integration);
            if rows.is_empty() {
                disk.guilds.remove(&guild.to_string());
            }
        }
        self.persist(&disk)
    }

    pub async fn op_enabled(&self, guild: u64, integration: &str, op: &str) -> bool {
        let disk = self.inner.lock().await;
        match disk
            .guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
        {
            Some(row) => row.enabled && !row.disabled_ops.contains(op),
            None => false,
        }
    }

    pub async fn config_overrides(
        &self,
        guild: u64,
        integration: &str,
    ) -> BTreeMap<String, String> {
        let disk = self.inner.lock().await;
        disk.guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .map(|row| row.config.clone())
            .unwrap_or_default()
    }

    pub async fn set_config(
        &self,
        guild: u64,
        integration: &str,
        key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        disk.guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default()
            .config
            .insert(key.to_string(), value.to_string());
        self.persist(&disk)
    }

    pub async fn set_enabled(
        &self,
        guild: u64,
        integration: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        disk.guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default()
            .enabled = enabled;
        self.persist(&disk)
    }

    pub async fn set_op(
        &self,
        guild: u64,
        integration: &str,
        op: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        let row = disk
            .guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default();
        if enabled {
            row.disabled_ops.remove(op);
        } else {
            row.disabled_ops.insert(op.to_string());
        }
        self.persist(&disk)
    }

    pub async fn set_secret(
        &self,
        guild: u64,
        integration: &str,
        name: &str,
        plaintext: &str,
    ) -> Result<(), StoreError> {
        let key = self.key.ok_or(StoreError::MissingKey)?;
        let encrypted = encrypt(&key, plaintext.as_bytes())?;
        let mut disk = self.inner.lock().await;
        disk.guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default()
            .secrets
            .insert(name.to_string(), encrypted);
        self.persist(&disk)
    }

    /// Names of secrets stored for this guild integration. Values stay encrypted.
    pub async fn stored_secret_names(&self, guild: u64, integration: &str) -> Vec<String> {
        let disk = self.inner.lock().await;
        disk.guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .map(|row| row.secrets.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn disabled_ops(&self, guild: u64, integration: &str) -> Vec<String> {
        let disk = self.inner.lock().await;
        disk.guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .map(|row| row.disabled_ops.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Decrypt one secret. The caller must not log the returned string.
    pub async fn reveal_secret(
        &self,
        guild: u64,
        integration: &str,
        name: &str,
    ) -> Result<Option<String>, StoreError> {
        let disk = self.inner.lock().await;
        let Some(secret) = disk
            .guilds
            .get(&guild.to_string())
            .and_then(|g| g.get(integration))
            .and_then(|row| row.secrets.get(name))
        else {
            return Ok(None);
        };
        let key = self.key.ok_or(StoreError::MissingKey)?;
        let mut bytes = decrypt(&key, secret)?;
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            bytes.zeroize();
            StoreError::Crypto("secret was not text".into())
        })?;
        bytes.zeroize();
        Ok(Some(text))
    }

    /// Guild secret first, then the manifest's `HUSK_*` env fallback.
    pub async fn reveal_secret_or_env(
        &self,
        guild: u64,
        manifest: &crate::integrations::manifest::Manifest,
        name: &str,
    ) -> Result<Option<String>, StoreError> {
        if let Some(value) = self.reveal_secret(guild, &manifest.id, name).await? {
            return Ok(Some(value));
        }
        Ok(manifest
            .secret_env(name)
            .and_then(crate::integrations::validate::env_value))
    }

    /// True when a guild secret is stored or the declared env fallback is set.
    pub async fn secret_available(
        &self,
        guild: u64,
        manifest: &crate::integrations::manifest::Manifest,
        name: &str,
    ) -> bool {
        if self
            .stored_secret_names(guild, &manifest.id)
            .await
            .iter()
            .any(|stored| stored == name)
        {
            return true;
        }
        manifest
            .secret_env(name)
            .and_then(crate::integrations::validate::env_value)
            .is_some()
    }

    pub async fn set_webhook(
        &self,
        guild: u64,
        integration: &str,
        route: WebhookRoute,
    ) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        let row = disk
            .guilds
            .entry(guild.to_string())
            .or_default()
            .entry(integration.to_string())
            .or_default();
        row.webhooks
            .retain(|existing| existing.event != route.event);
        row.webhooks.push(route);
        self.persist(&disk)
    }

    pub async fn find_webhook(
        &self,
        integration: &str,
        token_hash: &str,
    ) -> Option<(u64, WebhookRoute)> {
        let disk = self.inner.lock().await;
        for (guild, integrations) in &disk.guilds {
            let Some(row) = integrations.get(integration) else {
                continue;
            };
            if !row.enabled {
                continue;
            }
            for route in &row.webhooks {
                if constant_eq(route.token_hash.as_bytes(), token_hash.as_bytes()) {
                    let guild_id = guild.parse().unwrap_or(0);
                    return Some((guild_id, route.clone()));
                }
            }
        }
        None
    }

    pub async fn remove_guild(&self, guild: u64) -> Result<(), StoreError> {
        let mut disk = self.inner.lock().await;
        disk.guilds.remove(&guild.to_string());
        disk.discord_admin.remove(&guild.to_string());
        self.persist(&disk)
    }

    fn persist(&self, disk: &Disk) -> Result<(), StoreError> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StoreError::Io(e.to_string()))?;
        }
        let raw = serde_json::to_vec_pretty(disk).map_err(|e| StoreError::Io(e.to_string()))?;
        let tmp = temp_path(&self.path);
        std::fs::write(&tmp, &raw).map_err(|e| StoreError::Io(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(&self.path);
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(())
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

pub fn parse_secrets_key(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("HUSK_SECRETS_KEY is empty".into());
    }
    if let Ok(bytes) = hex::decode(trimmed) {
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    if let Ok(bytes) = B64.decode(trimmed) {
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    Err("HUSK_SECRETS_KEY must be 32 bytes, base64 or hex".into())
}

fn encrypt(key: &[u8; 32], plaintext: &[u8]) -> Result<EncryptedSecret, StoreError> {
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Crypto("key length".into()))?;
    // Drawn from the OS RNG. There is no fixed nonce literal.
    let nonce_bytes: [u8; 12] = rand::rngs::OsRng.gen();
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|_| StoreError::Crypto("encrypt failed".into()))?;
    Ok(EncryptedSecret {
        nonce: B64.encode(nonce_bytes),
        ciphertext: B64.encode(ciphertext),
        key_version: KEY_VERSION,
    })
}

fn decrypt(key: &[u8; 32], secret: &EncryptedSecret) -> Result<Vec<u8>, StoreError> {
    if secret.key_version != KEY_VERSION {
        return Err(StoreError::Crypto("unsupported key version".into()));
    }
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|_| StoreError::Crypto("key length".into()))?;
    let nonce = B64
        .decode(secret.nonce.as_bytes())
        .map_err(|_| StoreError::Crypto("nonce".into()))?;
    let ciphertext = B64
        .decode(secret.ciphertext.as_bytes())
        .map_err(|_| StoreError::Crypto("ciphertext".into()))?;
    cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|_| {
            StoreError::Crypto("could not decrypt secret (wrong HUSK_SECRETS_KEY?)".into())
        })
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    let left = Sha256::digest(a);
    let right = Sha256::digest(b);
    left.ct_eq(&right).into()
}

#[cfg(test)]
fn test_key() -> [u8; 32] {
    [7u8; 32]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secret_roundtrip_does_not_store_plaintext() {
        let dir = std::env::temp_dir().join(format!("husk-store-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let key = [9u8; 32];
        let store = IntegrationStore::open(path.clone(), Some(key))
            .await
            .unwrap();
        store.set_enabled(1, "raidhelper", true).await.unwrap();
        store
            .set_secret(1, "raidhelper", "api_key", "super-secret-value")
            .await
            .unwrap();
        let revealed = store
            .reveal_secret(1, "raidhelper", "api_key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(revealed, "super-secret-value");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("super-secret-value"));
        assert!(on_disk.contains("ciphertext"));

        let wrong = IntegrationStore::open(path.clone(), Some([1u8; 32]))
            .await
            .unwrap();
        let err = wrong.reveal_secret(1, "raidhelper", "api_key").await;
        assert!(err.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_base64_and_hex_keys() {
        let hex_key = "11".repeat(32);
        assert!(parse_secrets_key(&hex_key).is_ok());
        let b64 = B64.encode([3u8; 32]);
        assert!(parse_secrets_key(&b64).is_ok());
        assert!(parse_secrets_key("short").is_err());
    }

    #[tokio::test]
    async fn discord_admin_defaults_off_toggles_persists_and_clears() {
        let dir = std::env::temp_dir().join(format!("husk-admin-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let store = IntegrationStore::open(path.clone(), Some(test_key()))
            .await
            .unwrap();
        assert!(!store.discord_admin_enabled(5).await);
        store.set_discord_admin(5, true).await.unwrap();
        assert!(store.discord_admin_enabled(5).await);

        let reopened = IntegrationStore::open(path.clone(), Some(test_key()))
            .await
            .unwrap();
        assert!(reopened.discord_admin_enabled(5).await);
        reopened.remove_guild(5).await.unwrap();
        assert!(!reopened.discord_admin_enabled(5).await);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("\"5\": true"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catalog_install_is_guild_scoped_and_uninstall_clears_secrets() {
        let dir = std::env::temp_dir().join(format!("husk-install-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let store = IntegrationStore::open(path.clone(), Some(test_key()))
            .await
            .unwrap();
        assert!(!store.is_installed(1, "raidhelper").await);
        store.set_installed(1, "raidhelper").await.unwrap();
        store
            .set_secret(1, "raidhelper", "api_key", "super-secret-value")
            .await
            .unwrap();
        store.set_enabled(1, "raidhelper", true).await.unwrap();
        assert!(store.is_installed(1, "raidhelper").await);
        assert!(!store.is_installed(2, "raidhelper").await);
        assert!(!store.is_enabled(2, "raidhelper").await);

        let reopened = IntegrationStore::open(path.clone(), Some(test_key()))
            .await
            .unwrap();
        assert!(reopened.is_installed(1, "raidhelper").await);
        reopened.uninstall(1, "raidhelper").await.unwrap();
        assert!(!reopened.is_installed(1, "raidhelper").await);
        assert!(!reopened.is_enabled(1, "raidhelper").await);
        assert!(reopened
            .reveal_secret(1, "raidhelper", "api_key")
            .await
            .unwrap()
            .is_none());
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("super-secret-value"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legacy_enabled_row_counts_as_installed() {
        let store = IntegrationStore::memory();
        store.set_enabled(9, "raidhelper", true).await.unwrap();
        assert!(store.is_installed(9, "raidhelper").await);
        assert!(!store.is_installed(8, "raidhelper").await);
    }
}

/// Guild opt-in is isolated: enabling Discord tools in one server never
/// enables them in another.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn discord_admin_opt_in_is_guild_scoped(
            enabled in prop::collection::btree_set(1u64..40, 0..8),
            probe in 1u64..40,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let store = IntegrationStore::memory();
                for guild in &enabled {
                    store
                        .set_discord_admin(*guild, true)
                        .await
                        .expect("enable guild");
                }
                for guild in 1u64..40 {
                    let on = store.discord_admin_enabled(guild).await;
                    prop_assert_eq!(on, enabled.contains(&guild));
                }
                prop_assert_eq!(
                    store.discord_admin_enabled(probe).await,
                    enabled.contains(&probe)
                );
                Ok(())
            })?;
        }
    }
}
