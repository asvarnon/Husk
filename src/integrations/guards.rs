//! Closed set of guards. Each kind is plain Rust. A missing pointer denies.

use serde_json::Value;
use std::collections::BTreeMap;

use super::manifest::{Guard, ValueRef};
use super::project::scalar_at;
use crate::perms::{ChannelView, SendCheck, ViewCheck};

pub struct GuardEnv<'a> {
    pub response: &'a Value,
    pub params: &'a BTreeMap<String, Value>,
    pub config: &'a BTreeMap<String, String>,
    pub guild_id: u64,
    pub invoker_id: u64,
    pub channels: &'a dyn ChannelView,
}

pub async fn check_guards(guards: &[Guard], env: &GuardEnv<'_>) -> Result<(), String> {
    for guard in guards {
        check_one(guard, env).await?;
    }
    Ok(())
}

async fn check_one(guard: &Guard, env: &GuardEnv<'_>) -> Result<(), String> {
    match guard {
        Guard::ResponseFieldEquals { pointer, equals } => {
            let actual = scalar_at(env.response, pointer)
                .ok_or_else(|| format!("denied: missing {pointer}"))?;
            let expected = expected_string(equals, env)?;
            if actual != expected {
                return Err(format!("denied: {pointer} does not match this server"));
            }
            Ok(())
        }
        Guard::InvokerCanView {
            pointer,
            param,
            require_send,
        } => {
            let (raw, label) = channel_guard_value(pointer.as_deref(), param.as_deref(), env)?;
            let channel_id: u64 = raw
                .parse()
                .map_err(|_| format!("denied: {label} is not a channel id"))?;
            let view: ViewCheck = env.channels.can_view(env.guild_id, channel_id).await;
            if !view.found_in_guild {
                return Err("denied: that channel is not in this server".into());
            }
            if !view.allowed() {
                return Err("denied: you cannot view that channel".into());
            }
            if *require_send {
                let send: SendCheck = env.channels.can_send(env.guild_id, channel_id).await;
                if !send.found_in_guild {
                    return Err("denied: that channel is not in this server".into());
                }
                if !send.allowed() {
                    return Err("denied: you cannot send messages in that channel".into());
                }
            }
            Ok(())
        }
        Guard::ArrayItemFieldEquals {
            array_pointer,
            match_pointer,
            match_param,
            field_pointer,
            equals,
        } => {
            let items = env
                .response
                .pointer(array_pointer)
                .and_then(|v| v.as_array())
                .ok_or_else(|| format!("denied: missing {array_pointer}"))?;
            let wanted = scalar_string(env.params.get(match_param))
                .ok_or_else(|| format!("denied: missing param {match_param}"))?;
            let expected = expected_string(equals, env)?;
            let mut found = false;
            for item in items {
                let Some(id) = scalar_at(item, match_pointer) else {
                    continue;
                };
                if id != wanted {
                    continue;
                }
                found = true;
                let actual = scalar_at(item, field_pointer)
                    .ok_or_else(|| format!("denied: missing {field_pointer}"))?;
                if actual != expected {
                    return Err("denied: that item does not belong to you".into());
                }
            }
            if !found {
                return Err("denied: no matching item".into());
            }
            Ok(())
        }
    }
}

fn channel_guard_value(
    pointer: Option<&str>,
    param: Option<&str>,
    env: &GuardEnv<'_>,
) -> Result<(String, String), String> {
    match (pointer, param) {
        (Some(pointer), None) => {
            let raw = scalar_at(env.response, pointer)
                .ok_or_else(|| format!("denied: missing {pointer}"))?;
            Ok((raw, pointer.to_string()))
        }
        (None, Some(param)) => {
            let raw = scalar_string(env.params.get(param))
                .ok_or_else(|| format!("denied: missing param {param}"))?;
            Ok((raw, param.to_string()))
        }
        _ => Err("denied: channel guard has no channel source".into()),
    }
}

fn expected_string(value: &ValueRef, env: &GuardEnv<'_>) -> Result<String, String> {
    if let Some(key) = &value.config {
        return env
            .config
            .get(key)
            .cloned()
            .ok_or_else(|| format!("denied: config {key} is not set"));
    }
    if value.guild {
        return Ok(env.guild_id.to_string());
    }
    if value.invoker {
        return Ok(env.invoker_id.to_string());
    }
    Err("denied: guard has no comparison value".into())
}

fn scalar_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perms::MapChannelView;
    use serde_json::json;

    fn env<'a>(
        response: &'a Value,
        params: &'a BTreeMap<String, Value>,
        config: &'a BTreeMap<String, String>,
        channels: &'a MapChannelView,
    ) -> GuardEnv<'a> {
        GuardEnv {
            response,
            params,
            config,
            guild_id: 42,
            invoker_id: 7,
            channels,
        }
    }

    #[tokio::test]
    async fn server_id_guard_denies_a_mismatch_and_a_missing_field() {
        let response = json!({"serverId": "999", "title": "secret raid"});
        let params = BTreeMap::new();
        let mut config = BTreeMap::new();
        config.insert("server_id".into(), "42".into());
        let channels = MapChannelView {
            rows: vec![],
            ..Default::default()
        };
        let guard = Guard::ResponseFieldEquals {
            pointer: "/serverId".into(),
            equals: ValueRef {
                config: Some("server_id".into()),
                guild: false,
                invoker: false,
            },
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &channels),
        )
        .await
        .unwrap_err();
        assert!(err.contains("denied"));
        assert!(!err.contains("secret raid"));

        let missing = json!({"title": "x"});
        let err = check_guards(&[guard], &env(&missing, &params, &config, &channels))
            .await
            .unwrap_err();
        assert!(err.contains("missing"));
    }

    #[tokio::test]
    async fn server_id_guard_allows_a_match() {
        let response = json!({"serverId": "42"});
        let params = BTreeMap::new();
        let mut config = BTreeMap::new();
        config.insert("server_id".into(), "42".into());
        let channels = MapChannelView {
            rows: vec![],
            ..Default::default()
        };
        let guard = Guard::ResponseFieldEquals {
            pointer: "/serverId".into(),
            equals: ValueRef {
                config: Some("server_id".into()),
                guild: false,
                invoker: false,
            },
        };
        check_guards(&[guard], &env(&response, &params, &config, &channels))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn invoker_can_view_checks_guild_and_both_parties() {
        let response = json!({"channelId": "55"});
        let params = BTreeMap::new();
        let config = BTreeMap::new();
        let guard = Guard::InvokerCanView {
            pointer: Some("/channelId".into()),
            param: None,
            require_send: false,
        };
        let other_guild = MapChannelView {
            rows: vec![],
            ..Default::default()
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &other_guild),
        )
        .await
        .unwrap_err();
        assert!(err.contains("not in this server"));

        let bot_blind = MapChannelView {
            rows: vec![(42, 55, true, false)],
            ..Default::default()
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &bot_blind),
        )
        .await
        .unwrap_err();
        assert!(err.contains("cannot view"));

        let ok = MapChannelView {
            rows: vec![(42, 55, true, true)],
            ..Default::default()
        };
        check_guards(&[guard], &env(&response, &params, &config, &ok))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn invoker_can_view_reads_a_bound_channel_param() {
        let response = json!({});
        let mut params = BTreeMap::new();
        params.insert("channel_id".into(), json!("55"));
        let config = BTreeMap::new();
        let guard = Guard::InvokerCanView {
            pointer: None,
            param: Some("channel_id".into()),
            require_send: false,
        };
        let other_guild = MapChannelView {
            rows: vec![],
            ..Default::default()
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &other_guild),
        )
        .await
        .unwrap_err();
        assert!(err.contains("not in this server"));

        let hidden = MapChannelView {
            rows: vec![(42, 55, false, true)],
            ..Default::default()
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &hidden),
        )
        .await
        .unwrap_err();
        assert!(err.contains("cannot view"));

        let ok = MapChannelView {
            rows: vec![(42, 55, true, true)],
            ..Default::default()
        };
        check_guards(&[guard], &env(&response, &params, &config, &ok))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn invoker_can_view_require_send_denies_view_without_send() {
        let response = json!({});
        let mut params = BTreeMap::new();
        params.insert("channel_id".into(), json!("55"));
        let config = BTreeMap::new();
        let guard = Guard::InvokerCanView {
            pointer: None,
            param: Some("channel_id".into()),
            require_send: true,
        };
        let view_only = MapChannelView {
            rows: vec![(42, 55, true, true)],
            send_rows: vec![(42, 55, false, true)],
        };
        let err = check_guards(
            std::slice::from_ref(&guard),
            &env(&response, &params, &config, &view_only),
        )
        .await
        .unwrap_err();
        assert!(err.contains("cannot send"), "{err}");

        let ok = MapChannelView {
            rows: vec![(42, 55, true, true)],
            send_rows: vec![(42, 55, true, true)],
        };
        check_guards(&[guard], &env(&response, &params, &config, &ok))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn array_guard_requires_the_matching_item_to_belong_to_the_invoker() {
        let response = json!({
            "signUps": [
                {"id": 3, "userId": "7"},
                {"id": 4, "userId": "8"}
            ]
        });
        let mut params = BTreeMap::new();
        params.insert("signup_id".into(), json!("4"));
        let config = BTreeMap::new();
        let channels = MapChannelView {
            rows: vec![],
            ..Default::default()
        };
        let guard = Guard::ArrayItemFieldEquals {
            array_pointer: "/signUps".into(),
            match_pointer: "/id".into(),
            match_param: "signup_id".into(),
            field_pointer: "/userId".into(),
            equals: ValueRef {
                config: None,
                guild: false,
                invoker: true,
            },
        };
        let err = check_guards(&[guard], &env(&response, &params, &config, &channels))
            .await
            .unwrap_err();
        assert!(err.contains("does not belong"));
    }
}
