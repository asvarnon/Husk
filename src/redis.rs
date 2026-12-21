use anyhow::Result;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

// 26h — a couple hours past Discord's 24h archive timer, so the archive backstop still finds
// history if the idle sweep somehow missed the thread.
const HISTORY_TTL: u64 = 93_600;
// Sorted set: member "guild:thread" -> last-activity unix ts. Swept for idle threads.
const IDLE_WATCH_KEY: &str = "discord:idle_watch";

/// Seconds since the Unix epoch.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct RedisState {
    pub(crate) conn: redis::aio::ConnectionManager,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Prefix stored in thread history while a Discord Confirm button is pending.
/// This is deliberately unlike the live Discord prompt so a later turn cannot
/// treat it as a reply template. The old `"Waiting for confirmation:"` prefix
/// was copied by small models as plain text, which skipped the tool call and
/// never attached Confirm / Cancel buttons.
pub const PENDING_CONFIRM_HISTORY_PREFIX: &str =
    "Showed Discord Confirm and Cancel buttons for this change: ";

const LEGACY_WAITING_CONFIRM_PREFIX: &str = "Waiting for confirmation:";

/// History text recorded when Husk presents Confirm / Cancel buttons.
pub fn pending_confirm_history(summary: &str) -> String {
    format!("{PENDING_CONFIRM_HISTORY_PREFIX}{summary}")
}

/// Rewrite legacy pending-confirm assistant turns so later model calls do not
/// see a copyable `"Waiting for confirmation:"` script.
pub fn sanitize_confirm_history(history: &mut [StoredMessage]) {
    for message in history.iter_mut() {
        if message.role != "assistant" {
            continue;
        }
        if message.content.contains(LEGACY_WAITING_CONFIRM_PREFIX) {
            message.content = rewrite_legacy_waiting(&message.content);
        }
    }
}

/// Replace the matching pending Confirm turn with the Discord outcome, or
/// append the outcome when that turn is missing.
pub fn record_confirm_outcome(
    history: &mut Vec<StoredMessage>,
    summary: Option<&str>,
    outcome: &str,
) {
    sanitize_confirm_history(history);
    if let Some(message) = history.iter_mut().rev().find(|message| {
        message.role == "assistant" && pending_history_matches(&message.content, summary)
    }) {
        message.content = outcome.to_string();
        return;
    }
    history.push(StoredMessage {
        role: "assistant".to_string(),
        content: outcome.to_string(),
        name: None,
    });
}

fn pending_history_matches(content: &str, summary: Option<&str>) -> bool {
    match summary {
        Some(summary) => {
            content == summary
                || content == pending_confirm_history(summary)
                || legacy_waiting_summary(content) == Some(summary)
        }
        None => is_pending_confirm_content(content),
    }
}

fn is_pending_confirm_content(content: &str) -> bool {
    content.starts_with(PENDING_CONFIRM_HISTORY_PREFIX)
        || content.starts_with(LEGACY_WAITING_CONFIRM_PREFIX)
}

fn rewrite_legacy_waiting(content: &str) -> String {
    content
        .replace("Waiting for confirmation: ", PENDING_CONFIRM_HISTORY_PREFIX)
        .replace(
            LEGACY_WAITING_CONFIRM_PREFIX,
            PENDING_CONFIRM_HISTORY_PREFIX.trim_end(),
        )
}

fn legacy_waiting_summary(content: &str) -> Option<&str> {
    content
        .strip_prefix("Waiting for confirmation: ")
        .or_else(|| content.strip_prefix(LEGACY_WAITING_CONFIRM_PREFIX))
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
}

impl RedisState {
    pub async fn connect(url: &str) -> Result<Self> {
        let client = redis::Client::open(url)?;
        let conn = redis::aio::ConnectionManager::new(client).await?;
        Ok(Self { conn })
    }

    pub async fn load_history(&mut self, thread_id: u64) -> Result<Vec<StoredMessage>> {
        let key = format!("discord:thread:{}", thread_id);
        let raw: Option<String> = self.conn.get(&key).await?;
        match raw {
            None => Ok(vec![]),
            Some(json) => Ok(serde_json::from_str(&json)?),
        }
    }

    /// Load thread history and rewrite legacy pending-confirm assistant turns.
    pub async fn load_history_for_chat(&mut self, thread_id: u64) -> Result<Vec<StoredMessage>> {
        let mut history = self.load_history(thread_id).await?;
        sanitize_confirm_history(&mut history);
        Ok(history)
    }

    /// Record a Confirm, Cancel, or expiry outcome in the thread history.
    pub async fn record_confirm_outcome(
        &mut self,
        thread_id: u64,
        summary: Option<&str>,
        outcome: &str,
    ) -> Result<()> {
        let mut history = self.load_history(thread_id).await.unwrap_or_default();
        record_confirm_outcome(&mut history, summary, outcome);
        self.save_history(thread_id, &history).await
    }

    pub async fn save_history(&mut self, thread_id: u64, history: &[StoredMessage]) -> Result<()> {
        let key = format!("discord:thread:{}", thread_id);
        let json = serde_json::to_string(history)?;
        self.conn
            .set_ex::<_, _, ()>(&key, json, HISTORY_TTL)
            .await?;
        // Keep the distilled high-water mark alive in lockstep with the history it indexes:
        // while a thread is active both are refreshed; once it goes quiet both lapse together,
        // so a later conversation reusing the thread id distills from zero rather than against a
        // stale index. EXPIRE is a harmless no-op when the mark doesn't exist (never distilled).
        let watch_key = format!("discord:distilled_upto:{}", thread_id);
        self.conn
            .expire::<_, ()>(&watch_key, HISTORY_TTL as i64)
            .await?;
        Ok(())
    }

    /// Record (or refresh) a thread's last-activity time in the idle-watch set so the
    /// background sweep can find it once it goes quiet. The member encodes the guild so the
    /// sweep — which only sees the set — can rebuild the guild-scoped distill options.
    pub async fn touch_idle_watch(&mut self, guild_id: u64, thread_id: u64) -> Result<()> {
        let member = format!("{}:{}", guild_id, thread_id);
        self.conn
            .zadd::<_, _, _, ()>(IDLE_WATCH_KEY, member, now_unix())
            .await?;
        Ok(())
    }

    /// Threads whose last activity is at or before `cutoff`, as `(guild_id, thread_id)`.
    pub async fn idle_threads(&mut self, cutoff: i64) -> Result<Vec<(u64, u64)>> {
        let members: Vec<String> = self
            .conn
            .zrangebyscore(IDLE_WATCH_KEY, "-inf", cutoff)
            .await?;
        Ok(members.iter().filter_map(|m| parse_member(m)).collect())
    }

    /// Stop watching a thread for idleness.
    pub async fn clear_idle_watch(&mut self, guild_id: u64, thread_id: u64) -> Result<()> {
        let member = format!("{}:{}", guild_id, thread_id);
        self.conn.zrem::<_, _, ()>(IDLE_WATCH_KEY, member).await?;
        Ok(())
    }

    /// How many of this thread's messages have already been distilled into long-term memory —
    /// the high-water mark. `0` if the thread has never been distilled. Lives in lockstep with
    /// the history blob (same TTL, refreshed together by `save_history`), so the mark can never
    /// outlive the messages it indexes and `mark <= history.len()` always holds while both exist.
    pub async fn distilled_upto(&mut self, thread_id: u64) -> Result<usize> {
        let key = format!("discord:distilled_upto:{}", thread_id);
        let n: Option<usize> = self.conn.get(&key).await?;
        Ok(n.unwrap_or(0))
    }

    /// Advance the distilled high-water mark to `count` messages. Called only after a successful
    /// save, so a failed distill never records progress — the thread is retried whole next time.
    /// Shares the history TTL so the two expire together.
    pub async fn set_distilled_upto(&mut self, thread_id: u64, count: usize) -> Result<()> {
        let key = format!("discord:distilled_upto:{}", thread_id);
        self.conn
            .set_ex::<_, _, ()>(&key, count, HISTORY_TTL)
            .await?;
        Ok(())
    }

    /// Count one confirmed Discord admin write. 20 writes per 60 seconds per guild.
    pub async fn admin_write_allowed(&mut self, guild_id: u64) -> Result<bool> {
        let key = format!("husk:admin_rl:{guild_id}");
        let count: u32 = redis::cmd("INCR")
            .arg(&key)
            .query_async(&mut self.conn)
            .await?;
        if count == 1 {
            redis::cmd("EXPIRE")
                .arg(&key)
                .arg(crate::discord_admin::actions::ADMIN_WINDOW_SECS)
                .query_async::<_, ()>(&mut self.conn)
                .await?;
        }
        Ok(count <= crate::discord_admin::actions::ADMIN_WRITES_PER_WINDOW)
    }

    /// Writes already counted in the current window. Missing keys are zero.
    pub async fn admin_writes_used(&mut self, guild_id: u64) -> Result<u32> {
        let key = format!("husk:admin_rl:{guild_id}");
        let count: Option<u32> = self.conn.get(&key).await?;
        Ok(count.unwrap_or(0))
    }
}

/// Parse a `"guild:thread"` idle-watch member back into ids.
fn parse_member(member: &str) -> Option<(u64, u64)> {
    let (g, t) = member.split_once(':')?;
    Some((g.parse().ok()?, t.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> StoredMessage {
        StoredMessage {
            role: role.into(),
            content: content.into(),
            name: None,
        }
    }

    #[test]
    fn pending_confirm_history_does_not_use_legacy_waiting_prefix() {
        let text = pending_confirm_history("Add role `Lab Tester` to member 1.");
        assert!(!text.contains("Waiting for confirmation"), "{text}");
        assert!(text.starts_with(PENDING_CONFIRM_HISTORY_PREFIX), "{text}");
        assert!(
            text.contains("Add role `Lab Tester` to member 1."),
            "{text}"
        );
    }

    #[test]
    fn sanitize_rewrites_legacy_waiting_assistant_turns() {
        let mut history = vec![
            msg("user", "allow Lab Tester to view the channel"),
            msg(
                "assistant",
                "Waiting for confirmation: Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none.",
            ),
            msg(
                "assistant",
                "Waiting for confirmation: Update overwrites on `bot-experiments` for member `ausvarn`. Allow: MANAGE_MESSAGES. Deny: none. Clear: none.",
            ),
        ];
        sanitize_confirm_history(&mut history);
        assert!(!history
            .iter()
            .any(|m| m.content.contains("Waiting for confirmation")));
        assert_eq!(
            history[1].content,
            pending_confirm_history(
                "Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none."
            )
        );
        assert!(history[2]
            .content
            .starts_with(PENDING_CONFIRM_HISTORY_PREFIX));
    }

    #[test]
    fn sanitize_rewrites_concatenated_fake_waiting_reply() {
        let mut history = vec![msg(
            "assistant",
            "Waiting for confirmation: Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none.\nWaiting for confirmation: Update overwrites on `bot-experiments` for member `ausvarn`. Allow: MANAGE_MESSAGES. Deny: none. Clear: none.",
        )];
        sanitize_confirm_history(&mut history);
        assert!(!history[0].content.contains("Waiting for confirmation"));
        assert!(history[0]
            .content
            .contains(PENDING_CONFIRM_HISTORY_PREFIX.trim_end()));
    }

    #[test]
    fn confirm_outcome_replaces_pending_turn_and_leaves_no_waiting_script() {
        let summary = "Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none.";
        let mut history = vec![
            msg("user", "allow Lab Tester to view the channel"),
            msg("assistant", &pending_confirm_history(summary)),
        ];
        record_confirm_outcome(
            &mut history,
            Some(summary),
            "Updated the overwrite on `bot-experiments`.",
        );
        assert_eq!(history.len(), 2);
        assert_eq!(
            history[1].content,
            "Updated the overwrite on `bot-experiments`."
        );
        assert!(!history
            .iter()
            .any(|m| m.content.contains("Waiting for confirmation")));
    }

    #[test]
    fn cancel_outcome_replaces_legacy_waiting_turn() {
        let summary = "Add role `Lab Tester` to member 154787482477527040.";
        let mut history = vec![
            msg("user", "give ChivalrousPoptart the lab tester role"),
            msg("assistant", &format!("Waiting for confirmation: {summary}")),
        ];
        record_confirm_outcome(&mut history, Some(summary), "Cancelled.");
        assert_eq!(history[1].content, "Cancelled.");
        assert!(!history[1].content.contains("Waiting for confirmation"));
    }

    #[test]
    fn later_admin_turn_sees_completed_outcome_instead_of_pending_script() {
        let summary = "Add role `Lab Tester` to member 154787482477527040.";
        let mut history = vec![
            msg(
                "user",
                "In bot-experiments, allow Lab Tester to view the channel and send messages, and allow Ausvarn to manage messages there.",
            ),
            msg(
                "assistant",
                "Waiting for confirmation: Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none.",
            ),
        ];
        sanitize_confirm_history(&mut history);
        record_confirm_outcome(
            &mut history,
            Some(
                "Update overwrites on `bot-experiments` for role `Lab Tester`. Allow: VIEW_CHANNEL, SEND_MESSAGES. Deny: none. Clear: none.",
            ),
            "Updated the overwrite on `bot-experiments`.",
        );
        history.push(msg("user", "give ChivalrousPoptart the lab tester role"));
        history.push(msg("assistant", &pending_confirm_history(summary)));
        record_confirm_outcome(
            &mut history,
            Some(summary),
            "Added role `Lab Tester` to that member.",
        );
        history.push(msg("user", "now list the channel overwrites"));
        assert!(
            !history
                .iter()
                .any(|m| m.content.contains("Waiting for confirmation")),
            "{history:?}"
        );
        assert_eq!(
            history[1].content,
            "Updated the overwrite on `bot-experiments`."
        );
        assert_eq!(
            history[3].content,
            "Added role `Lab Tester` to that member."
        );
        assert_eq!(history[4].role, "user");
    }

    #[test]
    fn missing_pending_turn_appends_the_outcome() {
        let mut history = vec![msg("user", "create a raids category")];
        record_confirm_outcome(
            &mut history,
            Some("Create category `Raids`."),
            "Created category `Raids`.",
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[1].content, "Created category `Raids`.");
    }

    #[test]
    fn expiry_replaces_the_latest_pending_confirm_turn() {
        let mut history = vec![
            msg("user", "first change"),
            msg(
                "assistant",
                &pending_confirm_history("Create category `Raids`."),
            ),
            msg("user", "second change"),
            msg(
                "assistant",
                &pending_confirm_history("Create category `Ops`."),
            ),
        ];
        record_confirm_outcome(
            &mut history,
            None,
            "That confirmation expired or was already used.",
        );
        assert_eq!(
            history[1].content,
            pending_confirm_history("Create category `Raids`.")
        );
        assert_eq!(
            history[3].content,
            "That confirmation expired or was already used."
        );
    }
}
