//! One-time confirm tokens.
//!
//! The in-memory book is the lifecycle under test: insert, reject another
//! user's click without consuming the token, take exactly once for the invoker,
//! and expire. Redis runs the same steps in one Lua script so two clicks cannot
//! both win.

use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use std::time::{Duration, Instant};

use crate::tools::PendingAction;

pub const PENDING_TTL_SECS: u64 = 300;
const KEY_PREFIX: &str = "husk:pending:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRecord {
    pub invoker_id: u64,
    pub action: PendingAction,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TakeResult {
    Missing,
    WrongUser,
    Taken(Box<PendingRecord>),
}

#[cfg(test)]
struct Entry {
    record: PendingRecord,
    expires: Instant,
}

/// Process-local book. Production uses [`RedisPending`]; this is the spec.
#[cfg(test)]
pub struct TokenBook {
    entries: Mutex<HashMap<String, Entry>>,
}

#[cfg(test)]
impl TokenBook {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn insert(&self, token: &str, record: PendingRecord, ttl: Duration, now: Instant) {
        let mut entries = self.entries.lock().expect("token book");
        entries.insert(
            token.to_string(),
            Entry {
                record,
                expires: now + ttl,
            },
        );
    }

    /// Read a live record without consuming it. Expired rows are treated as missing.
    pub fn peek(&self, token: &str, now: Instant) -> Option<PendingRecord> {
        let entries = self.entries.lock().expect("token book");
        let entry = entries.get(token)?;
        if entry.expires <= now {
            return None;
        }
        Some(entry.record.clone())
    }

    /// Atomic with respect to this book: a wrong user does not delete, and the
    /// invoker's second call finds nothing.
    pub fn take_if_invoker(&self, token: &str, invoker: u64, now: Instant) -> TakeResult {
        let mut entries = self.entries.lock().expect("token book");
        let Some(entry) = entries.get(token) else {
            return TakeResult::Missing;
        };
        if entry.expires <= now {
            entries.remove(token);
            return TakeResult::Missing;
        }
        if entry.record.invoker_id != invoker {
            return TakeResult::WrongUser;
        }
        let entry = entries.remove(token).expect("just checked");
        TakeResult::Taken(Box::new(entry.record))
    }
}

#[cfg(test)]
impl Default for TokenBook {
    fn default() -> Self {
        Self::new()
    }
}

/// Redis implementation of the same lifecycle. `GET`/`compare`/`DEL` run in one script.
pub struct RedisPending<'a> {
    pub conn: &'a mut redis::aio::ConnectionManager,
}

impl RedisPending<'_> {
    pub async fn peek(&mut self, token: &str) -> anyhow::Result<Option<PendingRecord>> {
        let key = format!("{KEY_PREFIX}{token}");
        let raw: Option<String> = redis::cmd("GET")
            .arg(&key)
            .query_async::<_, Option<String>>(&mut *self.conn)
            .await?;
        match raw {
            None => Ok(None),
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
        }
    }

    pub async fn insert(&mut self, token: &str, record: &PendingRecord) -> anyhow::Result<()> {
        let payload = serde_json::to_string(record)?;
        let key = format!("{KEY_PREFIX}{token}");
        redis::cmd("SET")
            .arg(&key)
            .arg(payload)
            .arg("EX")
            .arg(PENDING_TTL_SECS)
            .query_async::<_, ()>(&mut *self.conn)
            .await?;
        Ok(())
    }

    pub async fn take_if_invoker(
        &mut self,
        token: &str,
        invoker: u64,
    ) -> anyhow::Result<TakeResult> {
        let key = format!("{KEY_PREFIX}{token}");
        let script = redis::Script::new(
            r#"
            local raw = redis.call('GET', KEYS[1])
            if not raw then
              return 'missing'
            end
            local inv = string.match(raw, '"invoker_id":(%d+)')
            if inv ~= ARGV[1] then
              return 'denied'
            end
            redis.call('DEL', KEYS[1])
            return 'ok:' .. raw
            "#,
        );
        let raw: String = script
            .key(&key)
            .arg(invoker.to_string())
            .invoke_async::<_, String>(&mut *self.conn)
            .await?;
        if raw == "missing" {
            return Ok(TakeResult::Missing);
        }
        if raw == "denied" {
            return Ok(TakeResult::WrongUser);
        }
        let json = raw
            .strip_prefix("ok:")
            .ok_or_else(|| anyhow::anyhow!("unexpected pending script result"))?;
        let record: PendingRecord = serde_json::from_str(json)?;
        Ok(TakeResult::Taken(Box::new(record)))
    }
}

pub fn new_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn confirm_id(token: &str) -> String {
    format!("husk:confirm:{token}")
}

pub fn cancel_id(token: &str) -> String {
    format!("husk:cancel:{token}")
}

/// Confirm and Cancel both refuse a click whose guild does not match the
/// pending write, before the token is consumed.
pub fn guild_matches(action_guild: u64, component_guild: Option<u64>) -> bool {
    component_guild == Some(action_guild)
}

pub fn token_from_custom_id(custom_id: &str) -> Option<(&str, &str)> {
    let (kind, token) = custom_id.rsplit_once(':')?;
    let kind = kind.strip_prefix("husk:")?;
    if token.len() != 32 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match kind {
        "confirm" | "cancel" => Some((kind, token)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn record(invoker: u64) -> PendingRecord {
        PendingRecord {
            invoker_id: invoker,
            action: PendingAction::Integration(crate::tools::IntegrationPending {
                integration_id: "raidhelper".into(),
                op_name: "add_signup".into(),
                guild_id: 1,
                invoker_id: invoker,
                summary: "Sign you up".into(),
                params: BTreeMap::new(),
            }),
        }
    }

    #[test]
    fn confirm_token_is_one_time_and_invoker_only() {
        let book = TokenBook::new();
        let now = Instant::now();
        book.insert("abc", record(7), Duration::from_secs(300), now);

        assert_eq!(book.take_if_invoker("abc", 8, now), TakeResult::WrongUser);
        // The other user's click did not consume it.
        match book.take_if_invoker("abc", 7, now) {
            TakeResult::Taken(rec) => assert_eq!(rec.invoker_id, 7),
            other => panic!("expected take, got {other:?}"),
        }
        assert_eq!(book.take_if_invoker("abc", 7, now), TakeResult::Missing);
    }

    #[test]
    fn expired_token_is_missing() {
        let book = TokenBook::new();
        let now = Instant::now();
        book.insert("abc", record(7), Duration::from_secs(5), now);
        assert_eq!(
            book.take_if_invoker("abc", 7, now + Duration::from_secs(6)),
            TakeResult::Missing
        );
    }

    #[test]
    fn custom_id_roundtrip() {
        let token = new_token();
        assert_eq!(token.len(), 32);
        assert_eq!(
            token_from_custom_id(&confirm_id(&token)),
            Some(("confirm", token.as_str()))
        );
        assert_eq!(
            token_from_custom_id(&cancel_id(&token)),
            Some(("cancel", token.as_str()))
        );
        assert!(token_from_custom_id("husk:confirm:short").is_none());
        assert!(token_from_custom_id("other:confirm:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_none());
    }

    #[test]
    fn guild_mismatch_is_rejected_for_confirm_and_cancel() {
        assert!(guild_matches(1, Some(1)));
        assert!(!guild_matches(1, Some(2)));
        assert!(!guild_matches(1, None));
        // Both Confirm branches and Cancel use this same check before any
        // side effect or token consumption.
        let integration = record(7);
        assert!(!guild_matches(integration.action.guild_id(), Some(9)));
        let admin = PendingRecord {
            invoker_id: 7,
            action: PendingAction::DiscordAdmin(crate::discord_admin::AdminPending {
                invoker_id: 7,
                guild_id: 1,
                channel_id: 50,
                perm_channel_id: 50,
                summary: "Create category `Raids`.".into(),
                action: crate::discord_admin::AdminAction::CreateCategory {
                    name: "Raids".into(),
                    position: None,
                },
            }),
        };
        assert!(!guild_matches(admin.action.guild_id(), Some(9)));
        assert!(guild_matches(admin.action.guild_id(), Some(1)));

        let batch = PendingRecord {
            invoker_id: 7,
            action: PendingAction::DiscordAdminBatch(crate::discord_admin::AdminBatchPending {
                invoker_id: 7,
                guild_id: 1,
                summary: "Confirm these server changes:\n1. Create category `Raids`.\n2. Create category `Ops`.".into(),
                actions: vec![
                    crate::discord_admin::AdminPending {
                        invoker_id: 7,
                        guild_id: 1,
                        channel_id: 50,
                        perm_channel_id: 50,
                        summary: "Create category `Raids`.".into(),
                        action: crate::discord_admin::AdminAction::CreateCategory {
                            name: "Raids".into(),
                            position: None,
                        },
                    },
                    crate::discord_admin::AdminPending {
                        invoker_id: 7,
                        guild_id: 1,
                        channel_id: 50,
                        perm_channel_id: 50,
                        summary: "Create category `Ops`.".into(),
                        action: crate::discord_admin::AdminAction::CreateCategory {
                            name: "Ops".into(),
                            position: None,
                        },
                    },
                ],
            }),
        };
        assert_eq!(batch.invoker_id, 7);
        assert_eq!(batch.action.invoker_id(), 7);
        assert!(!guild_matches(batch.action.guild_id(), Some(9)));
        assert!(guild_matches(batch.action.guild_id(), Some(1)));
        assert!(!guild_matches(batch.action.guild_id(), None));
    }

    #[test]
    fn batch_confirm_token_is_invoker_only_for_confirm_and_cancel() {
        let book = TokenBook::new();
        let now = Instant::now();
        let record = PendingRecord {
            invoker_id: 7,
            action: PendingAction::DiscordAdminBatch(crate::discord_admin::AdminBatchPending {
                invoker_id: 7,
                guild_id: 1,
                summary: "Confirm these server changes:\n1. A\n2. B".into(),
                actions: vec![],
            }),
        };
        book.insert("batch", record, Duration::from_secs(300), now);
        // A different user cannot consume the token on Confirm or Cancel.
        assert_eq!(book.take_if_invoker("batch", 8, now), TakeResult::WrongUser);
        match book.take_if_invoker("batch", 7, now) {
            TakeResult::Taken(rec) => {
                assert_eq!(rec.invoker_id, 7);
                assert_eq!(rec.action.guild_id(), 1);
            }
            other => panic!("expected take, got {other:?}"),
        }
        assert_eq!(book.take_if_invoker("batch", 7, now), TakeResult::Missing);
    }
}

/// Property checks for the Confirm-token lifecycle. Production peek / guild
/// match / `take_if_invoker` run in that order; this module drives the same
/// in-memory book so a click path can be replayed without Redis.
#[cfg(test)]
mod proptest_invariants {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashMap;

    fn record(invoker: u64, guild: u64) -> PendingRecord {
        PendingRecord {
            invoker_id: invoker,
            action: PendingAction::Integration(crate::tools::IntegrationPending {
                integration_id: "raidhelper".into(),
                op_name: "add_signup".into(),
                guild_id: guild,
                invoker_id: invoker,
                summary: "Sign you up".into(),
                params: std::collections::BTreeMap::new(),
            }),
        }
    }

    #[derive(Clone, Debug)]
    enum Click {
        Confirm {
            token: u8,
            clicker: u64,
            guild: Option<u64>,
        },
        Cancel {
            token: u8,
            clicker: u64,
            guild: Option<u64>,
        },
        Store {
            token: u8,
            invoker: u64,
            guild: u64,
            ttl_secs: u64,
        },
        Advance {
            secs: u64,
        },
    }

    fn click_strategy() -> impl Strategy<Value = Click> {
        prop_oneof![
            (0u8..4, 1u64..6, prop::option::of(1u64..4)).prop_map(|(token, clicker, guild)| {
                Click::Confirm {
                    token,
                    clicker,
                    guild,
                }
            }),
            (0u8..4, 1u64..6, prop::option::of(1u64..4)).prop_map(|(token, clicker, guild)| {
                Click::Cancel {
                    token,
                    clicker,
                    guild,
                }
            }),
            (0u8..4, 1u64..6, 1u64..4, 1u64..8).prop_map(|(token, invoker, guild, ttl_secs)| {
                Click::Store {
                    token,
                    invoker,
                    guild,
                    ttl_secs,
                }
            }),
            (0u64..10).prop_map(|secs| Click::Advance { secs }),
        ]
    }

    fn token_key(id: u8) -> String {
        format!("t{id}")
    }

    /// Peek, refuse a foreign invoker or guild without consuming, then take.
    fn try_click(
        book: &TokenBook,
        token: &str,
        clicker: u64,
        guild: Option<u64>,
        now: Instant,
    ) -> TakeResult {
        let Some(record) = book.peek(token, now) else {
            let _ = book.take_if_invoker(token, clicker, now);
            return TakeResult::Missing;
        };
        if record.invoker_id != clicker {
            return TakeResult::WrongUser;
        }
        if !guild_matches(record.action.guild_id(), guild) {
            return TakeResult::WrongUser;
        }
        book.take_if_invoker(token, clicker, now)
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn confirm_token_lifecycle_holds_for_arbitrary_clicks(
            ops in prop::collection::vec(click_strategy(), 1..40)
        ) {
            let book = TokenBook::new();
            let mut now = Instant::now();
            let mut applied: HashMap<String, u32> = HashMap::new();
            let mut spent: HashMap<String, bool> = HashMap::new();

            for op in ops {
                match op {
                    Click::Store {
                        token,
                        invoker,
                        guild,
                        ttl_secs,
                    } => {
                        let key = token_key(token);
                        book.insert(
                            &key,
                            record(invoker, guild),
                            Duration::from_secs(ttl_secs),
                            now,
                        );
                        applied.insert(key.clone(), 0);
                        spent.insert(key, false);
                    }
                    Click::Advance { secs } => {
                        now += Duration::from_secs(secs);
                    }
                    Click::Confirm {
                        token,
                        clicker,
                        guild,
                    } => {
                        let key = token_key(token);
                        let before = book.peek(&key, now);
                        let result = try_click(&book, &key, clicker, guild, now);
                        match result {
                            TakeResult::Taken(taken) => {
                                prop_assert_eq!(taken.invoker_id, clicker);
                                prop_assert!(guild_matches(taken.action.guild_id(), guild));
                                let click_guild = guild.expect("matching guild click");
                                let proof = crate::discord_admin::VerifiedConfirm::verify(
                                    &taken.action,
                                    clicker,
                                    click_guild,
                                );
                                prop_assert!(
                                    proof.is_ok(),
                                    "taken token must produce VerifiedConfirm"
                                );
                                let count = applied.entry(key.clone()).or_insert(0);
                                *count += 1;
                                prop_assert!(*count <= 1, "token {key} applied more than once");
                                prop_assert!(book.peek(&key, now).is_none());
                                spent.insert(key, true);
                            }
                            TakeResult::WrongUser => {
                                let live = before.expect("wrong-user click still has a live token");
                                prop_assert_eq!(book.peek(&key, now), Some(live));
                            }
                            TakeResult::Missing => {
                                if spent.get(&key).copied().unwrap_or(false) {
                                    prop_assert!(book.peek(&key, now).is_none());
                                }
                            }
                        }
                    }
                    Click::Cancel {
                        token,
                        clicker,
                        guild,
                    } => {
                        let key = token_key(token);
                        let before = book.peek(&key, now);
                        let result = try_click(&book, &key, clicker, guild, now);
                        match result {
                            TakeResult::Taken(_) => {
                                spent.insert(key.clone(), true);
                                prop_assert_eq!(
                                    try_click(&book, &key, clicker, guild, now),
                                    TakeResult::Missing
                                );
                                prop_assert_eq!(applied.get(&key).copied().unwrap_or(0), 0);
                            }
                            TakeResult::WrongUser => {
                                let live = before.expect("wrong-user cancel still has a live token");
                                prop_assert_eq!(book.peek(&key, now), Some(live));
                            }
                            TakeResult::Missing => {}
                        }
                    }
                }
            }
        }

        #[test]
        fn wrong_invoker_or_guild_never_consumes(
            invoker in 1u64..1_000,
            other in 1u64..1_000,
            guild in 1u64..1_000,
            other_guild in 1u64..1_000,
            token in "[a-f0-9]{8}",
        ) {
            prop_assume!(invoker != other);
            prop_assume!(guild != other_guild);
            let book = TokenBook::new();
            let now = Instant::now();
            let rec = record(invoker, guild);
            book.insert(&token, rec.clone(), Duration::from_secs(300), now);

            prop_assert_eq!(
                try_click(&book, &token, other, Some(guild), now),
                TakeResult::WrongUser
            );
            prop_assert_eq!(book.peek(&token, now), Some(rec.clone()));
            prop_assert_eq!(
                try_click(&book, &token, invoker, Some(other_guild), now),
                TakeResult::WrongUser
            );
            prop_assert_eq!(book.peek(&token, now), Some(rec.clone()));
            prop_assert_eq!(
                try_click(&book, &token, invoker, None, now),
                TakeResult::WrongUser
            );
            prop_assert_eq!(book.peek(&token, now), Some(rec.clone()));
            match try_click(&book, &token, invoker, Some(guild), now) {
                TakeResult::Taken(taken) => {
                    prop_assert_eq!(taken.invoker_id, invoker);
                    prop_assert_eq!(taken.action.guild_id(), guild);
                    prop_assert!(crate::discord_admin::VerifiedConfirm::verify(
                        &taken.action,
                        invoker,
                        guild
                    )
                    .is_ok());
                    prop_assert!(crate::discord_admin::VerifiedConfirm::verify(
                        &taken.action,
                        other,
                        guild
                    )
                    .is_err());
                    prop_assert!(crate::discord_admin::VerifiedConfirm::verify(
                        &taken.action,
                        invoker,
                        other_guild
                    )
                    .is_err());
                }
                other => prop_assert!(false, "real invoker should take, got {other:?}"),
            }
            prop_assert_eq!(
                try_click(&book, &token, invoker, Some(guild), now),
                TakeResult::Missing
            );
        }

        #[test]
        fn cancel_or_expiry_makes_confirm_fail_without_apply(
            invoker in 1u64..500,
            guild in 1u64..50,
            ttl_secs in 1u64..5,
            expire in any::<bool>(),
        ) {
            let book = TokenBook::new();
            let now = Instant::now();
            let rec = record(invoker, guild);
            book.insert("tok", rec, Duration::from_secs(ttl_secs), now);

            if expire {
                let later = now + Duration::from_secs(ttl_secs + 1);
                prop_assert_eq!(
                    try_click(&book, "tok", invoker, Some(guild), later),
                    TakeResult::Missing
                );
            } else {
                match try_click(&book, "tok", invoker, Some(guild), now) {
                    TakeResult::Taken(_) => {}
                    other => prop_assert!(false, "cancel should take, got {other:?}"),
                }
                prop_assert_eq!(
                    try_click(&book, "tok", invoker, Some(guild), now),
                    TakeResult::Missing
                );
            }
        }

        #[test]
        fn pending_record_json_keeps_invoker_id_first_for_lua(
            invoker in any::<u64>(),
            guild in any::<u64>(),
        ) {
            let rec = record(invoker, guild);
            let json = serde_json::to_string(&rec).expect("serialize pending record");
            prop_assert!(
                json.starts_with(&format!("{{\"invoker_id\":{invoker}")),
                "Lua take_if_invoker matches the first invoker_id: {json}"
            );
        }
    }
}
