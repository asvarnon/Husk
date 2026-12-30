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
    /// Server-derived speaker rank for this user turn. Absent on assistant
    /// rows, confirmation events, and history written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<crate::speaker::SpeakerMeta>,
}

/// Prefix stored in thread history while a Discord Confirm button is pending.
/// This is deliberately unlike the live Discord prompt so a later turn cannot
/// treat it as a reply template. The old `"Waiting for confirmation:"` prefix
/// was copied by small models as plain text, which skipped the tool call and
/// never attached Confirm / Cancel buttons.
pub const PENDING_CONFIRM_HISTORY_PREFIX: &str =
    "Showed Discord Confirm and Cancel buttons for this change: ";

const LEGACY_WAITING_CONFIRM_PREFIX: &str = "Waiting for confirmation:";

/// Partial-batch report stored by older builds as an assistant reply.
const PARTIAL_BATCH_PREFIX: &str = "Stopped after a failure. Some changes were already applied.";

/// Role for Confirm, Cancel, and expiry outcomes in Redis thread history.
///
/// Thread history only stores text turns. Writing `"Applied N server changes:"`
/// as `assistant` put that template in context with no tool call beside it, and
/// small models copied it on the next turn instead of calling the write tools.
/// An event row is a log of the button, not a reply to imitate. Chat rendering
/// turns it into an assistant tool-call plus a `tool` result so the
/// `/v1/chat/completions` payload stays compatible with system-first templates.
/// PR #27 stored these rows as `system`; load still recognizes that role.
pub const CONFIRM_EVENT_ROLE: &str = "event";

/// Role PR #27 wrote for confirmation outcomes. llama-server Jinja templates
/// reject `role: "system"` after the first message, so these rows are migrated
/// on load and never forwarded as chat `system` turns.
pub const LEGACY_CONFIRM_EVENT_ROLE: &str = "system";

/// First line of a stored confirmation outcome. Chat rendering and distillation
/// both key off this marker.
pub const CONFIRM_EVENT_MARKER: &str = "[discord-confirm-event]";

/// History text recorded when Husk presents Confirm / Cancel buttons.
pub fn pending_confirm_history(summary: &str) -> String {
    format!("{PENDING_CONFIRM_HISTORY_PREFIX}{summary}")
}

/// Wrap a Discord button outcome so it is not stored as an assistant reply.
pub fn confirm_event_note(outcome: &str) -> String {
    let outcome = outcome.trim();
    if let Some(rest) = outcome.strip_prefix(CONFIRM_EVENT_MARKER) {
        return format!("{CONFIRM_EVENT_MARKER}\n{}", rest.trim_start());
    }
    format!("{CONFIRM_EVENT_MARKER}\n{outcome}")
}

pub fn is_confirm_event(message: &StoredMessage) -> bool {
    let marked = message
        .content
        .trim_start()
        .starts_with(CONFIRM_EVENT_MARKER);
    if message.role == CONFIRM_EVENT_ROLE {
        return marked;
    }
    // PR #27 wrote every confirmation outcome as `system`, always with the marker.
    // Treat any leftover `system` history row as that event so a mid-thread
    // system role cannot reach the chat template.
    message.role == LEGACY_CONFIRM_EVENT_ROLE
}

/// Assistant text from older threads that is a button outcome, not a reply.
/// `"Applied N server changes:"` is the template small models copied.
pub fn is_legacy_confirmation_outcome(message: &StoredMessage) -> bool {
    message.role == "assistant" && is_legacy_outcome_text(&message.content)
}

/// Outcome text with the event marker removed.
pub fn confirm_event_body(content: &str) -> &str {
    let trimmed = content.trim();
    trimmed
        .strip_prefix(CONFIRM_EVENT_MARKER)
        .map(str::trim_start)
        .unwrap_or(trimmed)
}

/// Model-facing form of a confirmation event. Drops the imitable batch header
/// while keeping the names and ids the next stage needs.
pub fn render_confirm_event(content: &str) -> String {
    let body = soften_confirmation_outcome(confirm_event_body(content));
    format!(
        "Discord confirmation event. This is a log of a button outcome, not an assistant reply and not a template. \
Do not copy it into your own reply. Do not write an Applied-N-server-changes list unless a tool result in this turn reported it. \
Logged outcome:\n{body}"
    )
}

/// One distillation line for a confirmation event, or `None` for a normal turn.
/// Legacy assistant `"Applied N server changes:"` rows are included so a
/// transcript never presents that template as something the assistant said.
pub fn transcript_event_line(message: &StoredMessage) -> Option<String> {
    let body = if is_confirm_event(message) {
        soften_confirmation_outcome(confirm_event_body(&message.content))
    } else if is_legacy_confirmation_outcome(message) {
        soften_confirmation_outcome(message.content.trim())
    } else {
        return None;
    };
    Some(format!("event: {body}"))
}

/// Rewrite legacy pending-confirm and applied-batch assistant turns so later
/// model calls do not see a copyable script. Also migrate PR #27 `system`
/// confirmation rows onto the event role used by current history.
pub fn sanitize_confirm_history(history: &mut [StoredMessage]) {
    for message in history.iter_mut() {
        if message.role == LEGACY_CONFIRM_EVENT_ROLE || message.role == CONFIRM_EVENT_ROLE {
            message.role = CONFIRM_EVENT_ROLE.to_string();
            message.name = None;
            if !message
                .content
                .trim_start()
                .starts_with(CONFIRM_EVENT_MARKER)
            {
                message.content = confirm_event_note(&message.content);
            }
            continue;
        }
        if message.role != "assistant" {
            continue;
        }
        if message.content.contains(LEGACY_WAITING_CONFIRM_PREFIX) {
            message.content = rewrite_legacy_waiting(&message.content);
        }
        if is_legacy_outcome_text(&message.content) {
            let note = confirm_event_note(message.content.trim());
            message.role = CONFIRM_EVENT_ROLE.to_string();
            message.name = None;
            message.content = note;
        }
    }
}

/// Replace the matching pending Confirm turn with a confirmation event for the
/// Discord outcome, or append that event when the pending turn is missing.
pub fn record_confirm_outcome(
    history: &mut Vec<StoredMessage>,
    summary: Option<&str>,
    outcome: &str,
) {
    sanitize_confirm_history(history);
    let note = confirm_event_note(outcome);
    if let Some(message) = history.iter_mut().rev().find(|message| {
        message.role == "assistant" && pending_history_matches(&message.content, summary)
    }) {
        message.role = CONFIRM_EVENT_ROLE.to_string();
        message.name = None;
        message.content = note;
        return;
    }
    history.push(StoredMessage {
        role: CONFIRM_EVENT_ROLE.to_string(),
        content: note,
        name: None,
        speaker: None,
    });
}

fn is_legacy_outcome_text(content: &str) -> bool {
    contains_applied_batch_claim(content) || content.trim().starts_with(PARTIAL_BATCH_PREFIX)
}

/// True when `content` is, or contains a line that is, `Applied N server changes:`.
pub fn contains_applied_batch_claim(content: &str) -> bool {
    let trimmed = content.trim();
    if split_applied_batch(trimmed).is_some() {
        return true;
    }
    trimmed
        .lines()
        .any(|line| split_applied_batch(line).is_some())
}

/// `(count, text starting at the colon)` for an applied-batch header.
fn split_applied_batch(content: &str) -> Option<(&str, &str)> {
    let content = content.trim();
    let rest = strip_prefix_ignore_ascii_case(content, "applied ")?;
    let (count, after_count) = rest.split_once(' ')?;
    if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let after_phrase = strip_prefix_ignore_ascii_case(after_count, "server changes")?;
    let after_phrase = after_phrase.trim_start();
    if !after_phrase.starts_with(':') {
        return None;
    }
    Some((count, after_phrase))
}

fn soften_confirmation_outcome(body: &str) -> String {
    let trimmed = body.trim();
    if let Some((count, after)) = split_applied_batch(trimmed) {
        return format_button_confirmed(count, after);
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, PARTIAL_BATCH_PREFIX) {
        let rest = rest.replacen("\nApplied:\n", "\nAlready done:\n", 1);
        return format!(
            "Button confirmation stopped after a failure. Some changes were already done.{rest}"
        );
    }
    let mut out = String::new();
    for line in trimmed.lines() {
        if let Some((count, after)) = split_applied_batch(line) {
            out.push_str(&format_button_confirmed(count, after));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn format_button_confirmed(count: &str, after: &str) -> String {
    let details = after.trim_start_matches(':').trim_start();
    if details.is_empty() {
        format!("Button confirmed {count} changes.")
    } else {
        format!("Button confirmed {count} changes.\n{details}")
    }
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut chars = text.chars();
    for expected in prefix.chars() {
        let found = chars.next()?;
        if !found.eq_ignore_ascii_case(&expected) {
            return None;
        }
    }
    Some(chars.as_str())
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
            speaker: None,
        }
    }

    #[test]
    fn stored_message_without_speaker_still_deserializes() {
        let parsed: StoredMessage =
            serde_json::from_str(r#"{"role":"user","content":"hi","name":"Austin"}"#)
                .expect("legacy history");
        assert_eq!(parsed.role, "user");
        assert_eq!(parsed.content, "hi");
        assert_eq!(parsed.name.as_deref(), Some("Austin"));
        assert!(parsed.speaker.is_none());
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
        assert!(is_confirm_event(&history[1]));
        assert_eq!(
            confirm_event_body(&history[1].content),
            "Updated the overwrite on `bot-experiments`."
        );
        assert_ne!(history[1].role, "assistant");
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
        assert!(is_confirm_event(&history[1]));
        assert_eq!(confirm_event_body(&history[1].content), "Cancelled.");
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
        assert!(is_confirm_event(&history[1]));
        assert_eq!(
            confirm_event_body(&history[1].content),
            "Updated the overwrite on `bot-experiments`."
        );
        assert!(is_confirm_event(&history[3]));
        assert_eq!(
            confirm_event_body(&history[3].content),
            "Added role `Lab Tester` to that member."
        );
        assert_eq!(history[4].role, "user");
        assert!(history
            .iter()
            .all(|m| m.role != "assistant" || !contains_applied_batch_claim(&m.content)));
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
        assert!(is_confirm_event(&history[1]));
        assert_eq!(
            confirm_event_body(&history[1].content),
            "Created category `Raids`."
        );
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
        assert_eq!(history[1].role, "assistant");
        assert!(is_confirm_event(&history[3]));
        assert_eq!(
            confirm_event_body(&history[3].content),
            "That confirmation expired or was already used."
        );
    }

    #[test]
    fn confirmed_batch_is_an_event_not_an_assistant_reply() {
        let summary = "Confirm these server changes:\n1. Create role `Guild Leader`.";
        let outcome =
            "Applied 4 server changes:\n1. Created role Guild Leader (1584681238260883466).";
        let mut history = vec![
            msg("user", "create the officer roles"),
            msg("assistant", &pending_confirm_history(summary)),
        ];
        record_confirm_outcome(&mut history, Some(summary), outcome);
        assert_eq!(history.len(), 2);
        assert!(is_confirm_event(&history[1]));
        assert_eq!(confirm_event_body(&history[1].content), outcome);
        let rendered = render_confirm_event(&history[1].content);
        assert!(rendered.contains("not an assistant reply"), "{rendered}");
        assert!(
            rendered.contains("Button confirmed 4 changes."),
            "{rendered}"
        );
        assert!(rendered.contains("1584681238260883466"), "{rendered}");
        assert!(!rendered.contains("Applied 4 server changes"), "{rendered}");
        assert_ne!(history[1].role, "assistant");
    }

    #[test]
    fn sanitize_rewrites_legacy_applied_batch_assistant_turns() {
        let mut history = vec![
            msg("user", "create the officer roles"),
            msg(
                "assistant",
                "Applied 4 server changes:\n1. Created role Guild Leader (1584681238260883466).",
            ),
            msg("user", "alright, next steps"),
            msg(
                "assistant",
                "Applied 6 server changes:\n1. Created text channel general-chat in category Warcraft General",
            ),
            msg(
                "user",
                "Applied 2 server changes:\n1. this is the user quoting a reply",
            ),
            msg(
                "assistant",
                "The next stage is voice channels. Tell me which category to use.",
            ),
        ];
        sanitize_confirm_history(&mut history);
        assert!(is_confirm_event(&history[1]));
        assert!(is_confirm_event(&history[3]));
        assert_eq!(history[4].role, "user");
        assert!(history[4].content.starts_with("Applied 2 server changes:"));
        assert_eq!(history[5].role, "assistant");
        assert!(history[5].content.contains("voice channels"));
        assert!(history
            .iter()
            .filter(|m| m.role == "assistant")
            .all(|m| !contains_applied_batch_claim(&m.content)));
        let rendered = render_confirm_event(&history[1].content);
        assert!(rendered.contains("Button confirmed 4 changes."));
        assert!(rendered.contains("Guild Leader"));
        assert!(!rendered.contains("Applied 4 server changes"));
        let transcript = transcript_event_line(&history[3]).expect("event line");
        assert!(transcript.starts_with("event: "));
        assert!(transcript.contains("Button confirmed 6 changes."));
        assert!(!transcript.contains("Applied 6 server changes"));
    }

    #[test]
    fn sanitize_rewrites_lowercase_applied_claim_and_partial_batch() {
        let mut history = vec![
            msg(
                "assistant",
                "applied 2 server changes:\n1. Created category Ops (9).",
            ),
            msg(
                "assistant",
                "Stopped after a failure. Some changes were already applied.\nApplied:\n1. Created category `Raids`.\nFailed step 2 (Create category `Ops`.): denied: nope",
            ),
        ];
        sanitize_confirm_history(&mut history);
        assert!(is_confirm_event(&history[0]));
        assert!(is_confirm_event(&history[1]));
        let applied = render_confirm_event(&history[0].content);
        assert!(applied.contains("Button confirmed 2 changes."));
        assert!(applied.contains("Ops"));
        assert!(!applied
            .to_ascii_lowercase()
            .contains("applied 2 server changes"));
        let partial = transcript_event_line(&history[1]).expect("partial event");
        assert!(partial.contains("stopped after a failure"));
        assert!(partial.contains("Already done:"));
        assert!(!partial.contains("\nApplied:\n"));
    }

    #[test]
    fn sanitize_migrates_pr27_system_confirm_rows() {
        let mut history = vec![
            msg("user", "build a Raid Night section"),
            StoredMessage {
                role: LEGACY_CONFIRM_EVENT_ROLE.into(),
                content: confirm_event_note(
                    "Applied 3 server changes:\n1. Created role Raid Lead (1).\n2. Created role Raider (2).\n3. Created category Raid Night (3).",
                ),
                name: None,
                speaker: None,
            },
            msg("user", "great, do the next step"),
        ];
        sanitize_confirm_history(&mut history);
        assert_eq!(history[1].role, CONFIRM_EVENT_ROLE);
        assert!(is_confirm_event(&history[1]));
        assert_ne!(history[1].role, "system");
        assert_ne!(history[1].role, "assistant");
        let rendered = render_confirm_event(&history[1].content);
        assert!(
            rendered.contains("Button confirmed 3 changes."),
            "{rendered}"
        );
        assert!(rendered.contains("Raid Night"), "{rendered}");
        assert!(!rendered.contains("Applied 3 server changes"), "{rendered}");
        assert_eq!(history[2].role, "user");
    }
}
