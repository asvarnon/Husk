//! Shared member lookup for every tool that targets a guild member.
//!
//! Exact user ids and mentions go through `GuildId::member`, which does not
//! need the privileged Server Members Intent. Name lookup lists or searches
//! members and never guesses when more than one candidate matches.

use super::gateway::{GatewayError, GuildAdmin};
use super::policy::{MemberSnapshot, PolicyError};

/// Discord returns 403 on List Guild Members when the portal toggle is off.
pub const MEMBERS_INTENT_MESSAGE: &str = "Discord refused the member listing because the privileged Server Members Intent (GUILD_MEMBERS) is not enabled. Enable Server Members Intent on the Bot page of the Discord Developer Portal. Exact user ID and mention lookups still work without that intent.";

pub fn parse_user_id(query: &str) -> Option<u64> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(id) = trimmed.parse::<u64>() {
        return Some(id);
    }
    let inner = trimmed
        .strip_prefix("<@")
        .and_then(|rest| rest.strip_suffix('>'))?;
    if inner.starts_with('&') {
        return None;
    }
    let digits = inner.strip_prefix('!').unwrap_or(inner);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub fn resolve_member<'a>(
    members: &'a [MemberSnapshot],
    query: &str,
) -> Result<&'a MemberSnapshot, PolicyError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid("member is required".into()));
    }
    if let Some(id) = parse_user_id(trimmed) {
        return members
            .iter()
            .find(|member| member.id == id)
            .ok_or_else(|| PolicyError::Invalid(format!("no member with id {id} in this server")));
    }

    if let Some(found) = unique_or_ambiguous(
        members,
        trimmed,
        "server nickname",
        |member| nonempty(member.nick.as_deref()),
        MatchKind::Exact,
    )? {
        return Ok(found);
    }
    if let Some(found) = unique_or_ambiguous(
        members,
        trimmed,
        "global display name",
        |member| nonempty(member.global_name.as_deref()),
        MatchKind::Exact,
    )? {
        return Ok(found);
    }
    if let Some(found) = unique_or_ambiguous(
        members,
        trimmed,
        "username",
        |member| nonempty(Some(member.username.as_str())),
        MatchKind::Exact,
    )? {
        return Ok(found);
    }
    if let Some(found) = unique_substring(members, trimmed)? {
        return Ok(found);
    }
    Err(PolicyError::Invalid(format!(
        "no member named '{trimmed}' in this server"
    )))
}

/// Resolve a member query against live Discord state.
///
/// Ids and mentions use `GuildId::member`. Names try a full listing, then
/// Discord's prefix search when listing is blocked by the members intent.
pub async fn resolve_member_query(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    query: &str,
) -> Result<MemberSnapshot, PolicyError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::Invalid("member is required".into()));
    }
    if let Some(id) = parse_user_id(trimmed) {
        return gateway
            .member(guild_id, id)
            .await
            .map_err(|_| PolicyError::Invalid(format!("no member with id {id} in this server")));
    }

    match gateway.members(guild_id).await {
        Ok(members) => resolve_member(&members, trimmed).cloned(),
        Err(err) if err.is_missing_members_intent() => {
            resolve_from_search(gateway, guild_id, trimmed).await
        }
        Err(err) => Err(PolicyError::Denied(err.to_string())),
    }
}

async fn resolve_from_search(
    gateway: &dyn GuildAdmin,
    guild_id: u64,
    query: &str,
) -> Result<MemberSnapshot, PolicyError> {
    match gateway.search_members(guild_id, query).await {
        Ok(members) => match resolve_member(&members, query) {
            Ok(member) => Ok(member.clone()),
            Err(PolicyError::Invalid(msg)) if msg.contains("several members") => {
                Err(PolicyError::Invalid(msg))
            }
            Err(_) => Err(PolicyError::Denied(format!(
                "{MEMBERS_INTENT_MESSAGE} No unique member matched '{query}' in Discord's prefix search. Pass a user ID or mention, or enable Server Members Intent so Husk can match server nicknames, global display names, and usernames."
            ))),
        },
        Err(err) if err.is_missing_members_intent() => {
            Err(PolicyError::Denied(MEMBERS_INTENT_MESSAGE.into()))
        }
        Err(_) => Err(PolicyError::Denied(MEMBERS_INTENT_MESSAGE.into())),
    }
}

pub fn members_intent_error(err: GatewayError) -> PolicyError {
    if err.is_missing_members_intent() {
        PolicyError::Denied(MEMBERS_INTENT_MESSAGE.into())
    } else {
        PolicyError::Denied(err.to_string())
    }
}

#[derive(Clone, Copy)]
enum MatchKind {
    Exact,
}

fn unique_or_ambiguous<'a, F>(
    members: &'a [MemberSnapshot],
    query: &str,
    tier: &str,
    field: F,
    _kind: MatchKind,
) -> Result<Option<&'a MemberSnapshot>, PolicyError>
where
    F: Fn(&MemberSnapshot) -> Option<&str>,
{
    let matches: Vec<&MemberSnapshot> = members
        .iter()
        .filter(|member| field(member).is_some_and(|value| value.eq_ignore_ascii_case(query)))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        many => Err(ambiguity_error(query, tier, many)),
    }
}

fn unique_substring<'a>(
    members: &'a [MemberSnapshot],
    query: &str,
) -> Result<Option<&'a MemberSnapshot>, PolicyError> {
    let needle = query.to_ascii_lowercase();
    let matches: Vec<&MemberSnapshot> = members
        .iter()
        .filter(|member| substring_hit(member, &needle))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        many => Err(ambiguity_error(query, "partial name", many)),
    }
}

fn substring_hit(member: &MemberSnapshot, needle: &str) -> bool {
    [
        member.nick.as_deref(),
        member.global_name.as_deref(),
        Some(member.username.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_ascii_lowercase().contains(needle))
}

fn ambiguity_error(query: &str, tier: &str, members: &[&MemberSnapshot]) -> PolicyError {
    let mut text = format!("several members match '{query}' at the {tier} tier; pass a user id:\n");
    for member in members {
        text.push_str(&format_candidate(member));
        text.push('\n');
    }
    PolicyError::Invalid(text.trim_end().to_string())
}

pub fn format_candidate(member: &MemberSnapshot) -> String {
    format!(
        "- server_nick={}, global_name={}, username=@{}, user_id={}",
        member.nick.as_deref().unwrap_or("none"),
        member.global_name.as_deref().unwrap_or("none"),
        member.username,
        member.id
    )
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(
        id: u64,
        username: &str,
        global_name: Option<&str>,
        nick: Option<&str>,
    ) -> MemberSnapshot {
        MemberSnapshot {
            id,
            username: username.into(),
            global_name: global_name.map(str::to_string),
            nick: nick.map(str::to_string),
            roles: vec![],
            is_bot: false,
        }
    }

    fn roster() -> Vec<MemberSnapshot> {
        vec![
            member(7, "ada", Some("Ada Lovelace"), Some("Countess")),
            member(8, "grace", Some("Grace Hopper"), Some("Amazing Grace")),
            member(9, "ada2", Some("Ada Byron"), None),
            member(10, "bob", Some("Robert"), Some("Bobby")),
        ]
    }

    #[test]
    fn parse_raw_id_and_mentions() {
        assert_eq!(parse_user_id("7"), Some(7));
        assert_eq!(parse_user_id(" <@7> "), Some(7));
        assert_eq!(parse_user_id("<@!7>"), Some(7));
        assert_eq!(parse_user_id("<@&7>"), None);
        assert_eq!(parse_user_id("ada"), None);
    }

    #[test]
    fn exact_id_and_mentions_resolve() {
        let members = roster();
        assert_eq!(resolve_member(&members, "7").unwrap().id, 7);
        assert_eq!(resolve_member(&members, "<@8>").unwrap().id, 8);
        assert_eq!(resolve_member(&members, "<@!9>").unwrap().id, 9);
        let err = resolve_member(&members, "99").unwrap_err().into_tool_text();
        assert!(err.contains("no member with id 99"), "{err}");
    }

    #[test]
    fn nick_beats_global_name_and_username() {
        let members = vec![
            member(1, "other", Some("Shared"), Some("Target")),
            member(2, "Target", Some("Target"), None),
            member(3, "third", Some("Target"), None),
        ];
        assert_eq!(resolve_member(&members, "target").unwrap().id, 1);
        assert_eq!(resolve_member(&members, "TARGET").unwrap().id, 1);
    }

    #[test]
    fn global_name_beats_username() {
        let members = vec![
            member(1, "other", Some("Display"), None),
            member(2, "Display", None, None),
        ];
        assert_eq!(resolve_member(&members, "display").unwrap().id, 1);
    }

    #[test]
    fn username_exact_match_is_case_insensitive() {
        let members = roster();
        assert_eq!(resolve_member(&members, "ADA").unwrap().username, "ada");
        assert_eq!(resolve_member(&members, "Countess").unwrap().id, 7);
        assert_eq!(resolve_member(&members, "grace hopper").unwrap().id, 8);
    }

    #[test]
    fn unambiguous_substring_matches() {
        let members = roster();
        assert_eq!(resolve_member(&members, "lovel").unwrap().id, 7);
        assert_eq!(resolve_member(&members, "hopper").unwrap().id, 8);
        assert_eq!(resolve_member(&members, "bobb").unwrap().id, 10);
    }

    #[test]
    fn ambiguity_lists_candidates_and_does_not_guess() {
        let members = roster();
        let err = resolve_member(&members, "ad").unwrap_err().into_tool_text();
        assert!(err.contains("several members"), "{err}");
        assert!(err.contains("partial name"), "{err}");
        assert!(err.contains("user_id=7"), "{err}");
        assert!(err.contains("user_id=9"), "{err}");
        assert!(err.contains("server_nick=Countess"), "{err}");
        assert!(err.contains("global_name=Ada Lovelace"), "{err}");
        assert!(err.contains("username=@ada"), "{err}");
        assert!(err.contains("username=@ada2"), "{err}");

        let twins = vec![
            member(1, "one", Some("Pat One"), Some("Pat")),
            member(2, "two", Some("Pat Two"), Some("pat")),
        ];
        let err = resolve_member(&twins, "PAT").unwrap_err().into_tool_text();
        assert!(err.contains("server nickname"), "{err}");
        assert!(
            err.contains("user_id=1") && err.contains("user_id=2"),
            "{err}"
        );
        assert!(
            err.contains("username=@one") && err.contains("username=@two"),
            "{err}"
        );
    }

    #[test]
    fn two_identical_nicks_are_ambiguous() {
        let members = vec![
            member(1, "one", None, Some("Twin")),
            member(2, "two", None, Some("twin")),
        ];
        let err = resolve_member(&members, "Twin")
            .unwrap_err()
            .into_tool_text();
        assert!(err.contains("server nickname"), "{err}");
        assert!(
            err.contains("user_id=1") && err.contains("user_id=2"),
            "{err}"
        );
    }
}
