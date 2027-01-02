//! Stubbed end-to-end coverage for the Raid-Helper and game-server manifests.
//! Both integrations load through the shared catalog and ManifestTool path.

use super::confirm::TokenBook;
use super::executor::{prepare, Executor};
use super::manifest::Manifest;
use super::store::IntegrationStore;
use super::tool::ManifestTool;
use super::validate::load_builtin_id;
use super::webhook::{hash_token, serve, HookState, MemoryDedupe, NoticePoster, WindowLimiter};
use crate::perms::MapChannelView;
use crate::tools::{PendingAction, ToolContext, ToolOutcome};
use serenity::all::{ChannelId, GuildId, Permissions, UserId};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn cx(guild: u64, perms: Permissions) -> ToolContext {
    ToolContext {
        http: crate::fetch::test_client(),
        guild_id: Some(GuildId::new(guild)),
        channel_id: ChannelId::new(1),
        perm_channel_id: ChannelId::new(1),
        invoker_id: UserId::new(7),
        invoker_perms: perms,
        bot_perms: perms,
        invoker_roles: Vec::new(),
        bot_id: UserId::new(99),
        bot_roles: Vec::new(),
        timed_out: false,
        private_thread: false,
        channels: Arc::new(MapChannelView {
            rows: vec![(guild, 55, true, true)],
            ..Default::default()
        }),
        turn: crate::tools::TurnLimits::new(),
    }
}

struct Recorded {
    writes: Mutex<Vec<String>>,
    hits: AtomicUsize,
}

async fn serve_game(state: Arc<Recorded>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                state.hits.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if req.starts_with("GET /status") {
                    (
                        200,
                        br#"{"online":true,"motd":"Husk test","version":"1.20.4"}"#.to_vec(),
                    )
                } else if req.starts_with("GET /tps") {
                    (200, br#"{"tps":19.8,"mspt":12.4}"#.to_vec())
                } else if req.starts_with("GET /players") {
                    (
                        200,
                        br#"{"online":1,"max":20,"players":[{"name":"Steve"}]}"#.to_vec(),
                    )
                } else if req.starts_with("POST /whitelist") || req.starts_with("POST /command") {
                    state
                        .writes
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .push(req.clone());
                    (200, br#"{"ok":true,"output":"done"}"#.to_vec())
                } else {
                    (404, br#"{"error":"missing"}"#.to_vec())
                };
                let reason = if status == 200 { "OK" } else { "ERR" };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn serve_raidhelper() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/events/123456") {
                    br#"{"id":"123456","title":"Hyjal","description":"Bring flasks","startTime":1700000000,"channelId":"55","serverId":"12345","signUps":[{"name":"Ayla","userId":"7","className":"Healer","specName":"Holy","roleName":"Healers","status":"signed"}]}"#.to_vec()
                } else if req.contains("/servers/12345/events") {
                    br#"{"postedEvents":[{"id":"123456","title":"Hyjal","startTime":1700000000,"channelId":"55","serverId":"12345"}],"currentPage":1,"eventsOverall":1}"#.to_vec()
                } else {
                    br#"{"error":"missing"}"#.to_vec()
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn enable_game(store: &IntegrationStore, base_url: &str) {
    store
        .set_enabled(42, "gameserver", true)
        .await
        .expect("enable");
    store
        .set_secret(42, "gameserver", "api_key", "bridge-token")
        .await
        .expect("secret");
    store
        .set_config(42, "gameserver", "base_url", base_url)
        .await
        .expect("config");
}

fn game_tool(manifest: Manifest, op: &str, store: Arc<IntegrationStore>) -> ManifestTool {
    ManifestTool {
        llm_name: manifest.tool_name(op),
        op_name: op.into(),
        manifest: Arc::new(manifest),
        executor: Arc::new(Executor::for_tests()),
        store,
    }
}

#[test]
fn flagship_manifests_load_without_service_specific_dispatch() {
    let catalog = super::catalog::load_builtin_catalog().expect("catalog");
    let ids: Vec<_> = catalog
        .loaded
        .iter()
        .map(|item| item.manifest.id.as_str())
        .collect();
    assert_eq!(ids, ["raidhelper", "gameserver"]);
    let raid = load_builtin_id("raidhelper");
    assert!(raid.ops.contains_key("get_roster"));
    assert!(raid.ops.contains_key("create_event"));
    let game = load_builtin_id("gameserver");
    assert_eq!(game.ops["status"].access, super::manifest::Access::Read);
    assert!(game.ops["admin_command"].access.needs_confirm());
    let source = include_str!("../../manifests/gameserver.toml");
    assert!(!source.contains("bridge-token"));
    assert!(source.contains("HUSK_GAMESERVER_TOKEN"));
    assert!(source.contains("HUSK_GAMESERVER_URL"));
}

#[tokio::test]
async fn raidhelper_retrieves_raid_and_roster_from_stub() {
    let base = serve_raidhelper().await;
    let mut manifest = load_builtin_id("raidhelper");
    manifest.base_url = base;
    let store = IntegrationStore::memory();
    store.set_enabled(12345, "raidhelper", true).await.unwrap();
    store
        .set_secret(12345, "raidhelper", "api_key", "raid-key")
        .await
        .unwrap();
    let context = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );

    let event = game_tool(manifest.clone(), "get_event", store.clone());
    match event
        .call(&context, serde_json::json!({"event_id": "123456"}))
        .await
    {
        ToolOutcome::Result(text) => {
            assert!(text.contains("Hyjal"), "{text}");
            assert!(text.contains("Ayla"), "{text}");
            assert!(text.contains("Healer"), "{text}");
            assert!(text.contains("untrusted"), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => panic!("get_event asked for confirm"),
    }

    let roster = game_tool(manifest.clone(), "get_roster", store.clone());
    match roster
        .call(&context, serde_json::json!({"event_id": "123456"}))
        .await
    {
        ToolOutcome::Result(text) => {
            assert!(text.contains("Ayla"), "{text}");
            assert!(text.contains("Healers"), "{text}");
            assert!(text.contains("userId") || text.contains("\"7\""), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => panic!("get_roster asked for confirm"),
    }

    let list = game_tool(manifest, "list_events", store);
    match list.call(&context, serde_json::json!({})).await {
        ToolOutcome::Result(text) => {
            assert!(text.contains("Hyjal"), "{text}");
            assert!(text.contains("123456"), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => panic!("list_events asked for confirm"),
    }
}

struct CreateRecorded {
    writes: Mutex<Vec<String>>,
}

async fn serve_raidhelper_create(state: Arc<CreateRecorded>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (status, body) = if req.starts_with("POST ")
                    && req.contains("/channels/")
                    && req.contains("/event")
                {
                    state
                        .writes
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .push(req.clone());
                    (
                        200,
                        br#"{"status":"success","event":{"id":"777001","title":"Hyjal","date":"02-01-2027","time":"20:00","startTime":1798910400,"channelId":"55000","leaderId":"7","serverId":"12345"}}"#.to_vec(),
                    )
                } else {
                    (404, br#"{"error":"missing"}"#.to_vec())
                };
                let reason = if status == 200 { "OK" } else { "ERR" };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

fn create_args() -> serde_json::Value {
    serde_json::json!({
        "channel_id": "55000",
        "title": "Hyjal",
        "date": "02-01-2027",
        "time": "20:00",
        "description": "Bring flasks"
    })
}

#[tokio::test]
async fn raidhelper_create_event_validates_previews_and_posts_after_confirm() {
    let recorded = Arc::new(CreateRecorded {
        writes: Mutex::new(Vec::new()),
    });
    let base = serve_raidhelper_create(recorded.clone()).await;
    let mut manifest = load_builtin_id("raidhelper");
    manifest.base_url = base;
    let store = IntegrationStore::memory();
    store.set_enabled(12345, "raidhelper", true).await.unwrap();
    store
        .set_secret(12345, "raidhelper", "api_key", "raid-key")
        .await
        .unwrap();
    let mut context = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    context.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, true, true)],
        ..Default::default()
    });
    let tool = game_tool(manifest.clone(), "create_event", store.clone());

    match tool
        .call(
            &context,
            serde_json::json!({
                "channel_id": "55000",
                "date": "02-01-2027",
                "time": "20:00"
            }),
        )
        .await
    {
        ToolOutcome::Result(text) => assert!(text.contains("title"), "{text}"),
        ToolOutcome::NeedsConfirmation(_) => panic!("missing title asked for confirm"),
    }
    assert!(recorded.writes.lock().unwrap().is_empty());

    match tool.call(&context, create_args()).await {
        ToolOutcome::NeedsConfirmation(PendingAction::Integration(action)) => {
            assert_eq!(
                action.summary,
                "Create Raid-Helper event Hyjal on 02-01-2027 at 20:00?"
            );
            assert!(!action.summary.contains("55000"), "{}", action.summary);
            assert!(!action.summary.contains("12345"), "{}", action.summary);
            assert_eq!(action.params.get("leaderId").unwrap(), "7");
            assert_eq!(action.params.get("guild_id").unwrap(), "12345");
        }
        ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
        ToolOutcome::NeedsConfirmation(_) => panic!("expected integration confirm"),
    }
    assert!(
        recorded.writes.lock().unwrap().is_empty(),
        "prepare_write must not POST"
    );

    let book = TokenBook::new();
    let now = std::time::Instant::now();
    let overrides = store.config_overrides(12345, "raidhelper").await;
    let prepared = prepare(
        &manifest,
        "create_event",
        &context,
        &create_args(),
        true,
        true,
        &overrides,
    )
    .expect("prepare");
    book.insert(
        "tok",
        super::PendingRecord {
            invoker_id: 7,
            action: PendingAction::Integration(crate::tools::IntegrationPending {
                integration_id: "raidhelper".into(),
                op_name: "create_event".into(),
                guild_id: 12345,
                invoker_id: 7,
                summary: prepared.summary.clone(),
                params: prepared.params.clone(),
            }),
        },
        Duration::from_secs(300),
        now,
    );
    match book.take_if_invoker("tok", 7, now) {
        super::confirm::TakeResult::Taken(_) => {}
        other => panic!("cancel should take, got {other:?}"),
    }
    assert!(recorded.writes.lock().unwrap().is_empty());

    let proof = crate::discord_admin::VerifiedConfirm::verify_ids(7, 12345, 7, 12345).unwrap();
    let exec = Executor::for_tests();
    let applied = exec
        .execute_confirmed_with_config(
            &manifest,
            &crate::tools::IntegrationPending {
                integration_id: "raidhelper".into(),
                op_name: "create_event".into(),
                guild_id: 12345,
                invoker_id: 7,
                summary: prepared.summary.clone(),
                params: prepared.params.clone(),
            },
            &context,
            Some("raid-key"),
            &overrides,
            proof,
        )
        .await
        .expect("confirm write");
    assert!(applied.contains("Hyjal"), "{applied}");
    assert!(applied.contains("untrusted"), "{applied}");
    let writes = recorded.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    let req = &writes[0];
    assert!(
        req.contains("POST /servers/12345/channels/55000/event"),
        "{req}"
    );
    assert!(
        req.to_ascii_lowercase().contains("authorization: raid-key"),
        "{req}"
    );
    assert!(!req.to_ascii_lowercase().contains("bearer"), "{req}");
    assert!(req.contains("\"leaderId\":\"7\""), "{req}");
    assert!(req.contains("\"title\":\"Hyjal\""), "{req}");
    assert!(req.contains("\"date\":\"02-01-2027\""), "{req}");
    assert!(req.contains("\"time\":\"20:00\""), "{req}");
    assert!(!req.contains("\"leaderId\":\"999"), "{req}");
}

#[tokio::test]
async fn raidhelper_create_event_denies_hidden_and_foreign_channels() {
    let recorded = Arc::new(CreateRecorded {
        writes: Mutex::new(Vec::new()),
    });
    let base = serve_raidhelper_create(recorded.clone()).await;
    let mut manifest = load_builtin_id("raidhelper");
    manifest.base_url = base;
    let store = IntegrationStore::memory();
    store.set_enabled(12345, "raidhelper", true).await.unwrap();
    store
        .set_secret(12345, "raidhelper", "api_key", "raid-key")
        .await
        .unwrap();
    let tool = game_tool(manifest, "create_event", store);

    let mut hidden = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    hidden.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, false, true)],
        ..Default::default()
    });
    match tool.call(&hidden, create_args()).await {
        ToolOutcome::Result(text) => {
            assert!(text.contains("denied"), "{text}");
            assert!(text.contains("cannot view"), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => panic!("hidden channel asked for confirm"),
    }

    let mut foreign = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    foreign.channels = Arc::new(MapChannelView {
        rows: vec![(999, 55000, true, true)],
        ..Default::default()
    });
    match tool.call(&foreign, create_args()).await {
        ToolOutcome::Result(text) => {
            assert!(text.contains("denied"), "{text}");
            assert!(text.contains("not in this server"), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => panic!("foreign channel asked for confirm"),
    }
    assert!(recorded.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raidhelper_create_event_defaults_omitted_channel_to_the_current_channel() {
    let recorded = Arc::new(CreateRecorded {
        writes: Mutex::new(Vec::new()),
    });
    let base = serve_raidhelper_create(recorded.clone()).await;
    let mut manifest = load_builtin_id("raidhelper");
    manifest.base_url = base;
    let store = IntegrationStore::memory();
    store.set_enabled(12345, "raidhelper", true).await.unwrap();
    store
        .set_secret(12345, "raidhelper", "api_key", "raid-key")
        .await
        .unwrap();
    let mut context = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    context.channel_id = ChannelId::new(55000);
    context.perm_channel_id = ChannelId::new(55000);
    context.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, true, true)],
        ..Default::default()
    });
    let tool = game_tool(manifest, "create_event", store);
    match tool
        .call(
            &context,
            serde_json::json!({
                "title": "Hyjal",
                "date": "02-01-2027",
                "time": "20:00"
            }),
        )
        .await
    {
        ToolOutcome::NeedsConfirmation(PendingAction::Integration(action)) => {
            assert_eq!(action.params.get("channel_id").unwrap(), "55000");
            assert!(!action.summary.contains("55000"), "{}", action.summary);
        }
        ToolOutcome::Result(text) => panic!("expected confirm, got {text}"),
        ToolOutcome::NeedsConfirmation(_) => panic!("expected integration confirm"),
    }
    assert!(recorded.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raidhelper_create_event_denies_destination_without_send_messages() {
    let recorded = Arc::new(CreateRecorded {
        writes: Mutex::new(Vec::new()),
    });
    let base = serve_raidhelper_create(recorded.clone()).await;
    let mut manifest = load_builtin_id("raidhelper");
    manifest.base_url = base;
    let store = IntegrationStore::memory();
    store.set_enabled(12345, "raidhelper", true).await.unwrap();
    store
        .set_secret(12345, "raidhelper", "api_key", "raid-key")
        .await
        .unwrap();
    let mut context = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    context.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, true, true)],
        send_rows: vec![(12345, 55000, false, true)],
    });
    let tool = game_tool(manifest.clone(), "create_event", store.clone());
    match tool.call(&context, create_args()).await {
        ToolOutcome::Result(text) => {
            assert!(text.contains("denied"), "{text}");
            assert!(text.contains("cannot send"), "{text}");
        }
        ToolOutcome::NeedsConfirmation(_) => {
            panic!("read-only destination asked for confirm")
        }
    }
    assert!(recorded.writes.lock().unwrap().is_empty());

    let mut allowed = cx(
        12345,
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES,
    );
    allowed.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, true, true)],
        send_rows: vec![(12345, 55000, true, true)],
    });
    let overrides = store.config_overrides(12345, "raidhelper").await;
    let prepared = prepare(
        &manifest,
        "create_event",
        &allowed,
        &create_args(),
        true,
        true,
        &overrides,
    )
    .expect("prepare");
    let exec = Executor::for_tests();
    exec.prepare_write(
        &manifest,
        "create_event",
        &prepared,
        &allowed,
        Some("raid-key"),
    )
    .await
    .expect("pending");

    let mut revoked = allowed;
    revoked.channels = Arc::new(MapChannelView {
        rows: vec![(12345, 55000, true, true)],
        send_rows: vec![(12345, 55000, false, true)],
    });
    let proof = crate::discord_admin::VerifiedConfirm::verify_ids(7, 12345, 7, 12345).unwrap();
    let err = exec
        .execute_confirmed_with_config(
            &manifest,
            &crate::tools::IntegrationPending {
                integration_id: "raidhelper".into(),
                op_name: "create_event".into(),
                guild_id: 12345,
                invoker_id: 7,
                summary: prepared.summary.clone(),
                params: prepared.params.clone(),
            },
            &revoked,
            Some("raid-key"),
            &overrides,
            proof,
        )
        .await
        .unwrap_err();
    let text = err.into_tool_text();
    assert!(text.contains("denied"), "{text}");
    assert!(text.contains("cannot send"), "{text}");
    assert!(recorded.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gameserver_reads_status_tps_and_players() {
    let recorded = Arc::new(Recorded {
        writes: Mutex::new(Vec::new()),
        hits: AtomicUsize::new(0),
    });
    let base = serve_game(recorded.clone()).await;
    let store = IntegrationStore::memory();
    enable_game(&store, &base).await;
    let manifest = load_builtin_id("gameserver");
    let context = cx(42, Permissions::VIEW_CHANNEL);

    for (op, needle) in [
        ("status", "Husk test"),
        ("tps", "19.8"),
        ("players", "Steve"),
    ] {
        let tool = game_tool(manifest.clone(), op, store.clone());
        match tool.call(&context, serde_json::json!({})).await {
            ToolOutcome::Result(text) => {
                assert!(text.contains(needle), "{op}: {text}");
                assert!(text.contains("untrusted"), "{op}: {text}");
                assert!(!text.contains("bridge-token"), "{op}: {text}");
            }
            ToolOutcome::NeedsConfirmation(_) => panic!("{op} asked for confirm"),
        }
    }
    assert!(recorded.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unauthorized_user_cannot_run_gameserver_admin_commands() {
    let recorded = Arc::new(Recorded {
        writes: Mutex::new(Vec::new()),
        hits: AtomicUsize::new(0),
    });
    let base = serve_game(recorded.clone()).await;
    let store = IntegrationStore::memory();
    enable_game(&store, &base).await;
    let manifest = load_builtin_id("gameserver");
    let member = cx(42, Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES);

    for (op, args) in [
        ("admin_command", serde_json::json!({"command": "stop"})),
        (
            "whitelist",
            serde_json::json!({"player": "Steve", "action": "add"}),
        ),
    ] {
        let tool = game_tool(manifest.clone(), op, store.clone());
        assert!(!tool.visible(&member).await);
        match tool.call(&member, args).await {
            ToolOutcome::Result(text) => {
                assert!(text.contains("denied"), "{op}: {text}");
            }
            ToolOutcome::NeedsConfirmation(_) => panic!("{op} asked for confirm after denial"),
        }
    }
    assert!(recorded.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelling_gameserver_confirm_leaves_the_server_unchanged() {
    let recorded = Arc::new(Recorded {
        writes: Mutex::new(Vec::new()),
        hits: AtomicUsize::new(0),
    });
    let base = serve_game(recorded.clone()).await;
    let store = IntegrationStore::memory();
    enable_game(&store, &base).await;
    let mut manifest = load_builtin_id("gameserver");
    // prepare() resolves base_url from guild config; keep the compiled-in host unused.
    manifest.base_url = "https://gameserver.invalid".into();
    let context = cx(42, Permissions::all());
    let overrides = store.config_overrides(42, "gameserver").await;
    let prepared = prepare(
        &manifest,
        "admin_command",
        &context,
        &serde_json::json!({"command": "stop"}),
        true,
        true,
        &overrides,
    )
    .expect("prepare");
    let exec = Executor::for_tests();
    let pending = exec
        .prepare_write(
            &manifest,
            "admin_command",
            &prepared,
            &context,
            Some("bridge-token"),
        )
        .await
        .expect("pending");
    match pending {
        PendingAction::Integration(action) => {
            assert!(action.summary.contains("stop"), "{}", action.summary);
        }
        other => panic!("expected integration pending, got {other:?}"),
    }
    assert!(
        recorded.writes.lock().unwrap().is_empty(),
        "prepare_write must not POST"
    );

    let book = TokenBook::new();
    let now = std::time::Instant::now();
    book.insert(
        "tok",
        super::PendingRecord {
            invoker_id: 7,
            action: PendingAction::Integration(crate::tools::IntegrationPending {
                integration_id: "gameserver".into(),
                op_name: "admin_command".into(),
                guild_id: 42,
                invoker_id: 7,
                summary: prepared.summary.clone(),
                params: prepared.params.clone(),
            }),
        },
        Duration::from_secs(300),
        now,
    );
    match book.take_if_invoker("tok", 7, now) {
        super::confirm::TakeResult::Taken(_) => {}
        other => panic!("cancel should take, got {other:?}"),
    }
    assert!(recorded.writes.lock().unwrap().is_empty());

    let proof = crate::discord_admin::VerifiedConfirm::verify_ids(7, 42, 7, 42).unwrap();
    let applied = exec
        .execute_confirmed_with_config(
            &manifest,
            &crate::tools::IntegrationPending {
                integration_id: "gameserver".into(),
                op_name: "admin_command".into(),
                guild_id: 42,
                invoker_id: 7,
                summary: prepared.summary.clone(),
                params: prepared.params.clone(),
            },
            &context,
            Some("bridge-token"),
            &overrides,
            proof,
        )
        .await
        .expect("confirm write");
    assert!(applied.contains("untrusted"), "{applied}");
    assert_eq!(recorded.writes.lock().unwrap().len(), 1);
}

struct Rec {
    posts: Mutex<Vec<(u64, String)>>,
}

#[async_trait::async_trait]
impl NoticePoster for Rec {
    async fn post(&self, channel_id: u64, content: String) -> Result<(), String> {
        self.posts
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((channel_id, content));
        Ok(())
    }
}

#[tokio::test]
async fn raidhelper_webhook_posts_to_the_correct_guild_channel() {
    let store = IntegrationStore::memory();
    store.set_enabled(42, "raidhelper", true).await.unwrap();
    store.set_enabled(99, "raidhelper", true).await.unwrap();
    store
        .set_secret(42, "raidhelper", "webhook_key", "hook-a")
        .await
        .unwrap();
    store
        .set_secret(99, "raidhelper", "webhook_key", "hook-b")
        .await
        .unwrap();
    let token_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let token_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    store
        .set_webhook(
            42,
            "raidhelper",
            super::store::WebhookRoute {
                token_hash: hash_token(token_a),
                channel_id: 77,
                event: "event.create".into(),
            },
        )
        .await
        .unwrap();
    store
        .set_webhook(
            99,
            "raidhelper",
            super::store::WebhookRoute {
                token_hash: hash_token(token_b),
                channel_id: 88,
                event: "event.create".into(),
            },
        )
        .await
        .unwrap();

    let poster = Arc::new(Rec {
        posts: Mutex::new(Vec::new()),
    });
    let registry = crate::integrations::LiveRegistry::from_catalog(
        super::catalog::load_builtin_catalog().unwrap(),
        std::path::PathBuf::from("husk-onboarded-test"),
        crate::integrations::Allowlist::default(),
    );
    let state = Arc::new(HookState {
        registry,
        store,
        dedupe: Arc::new(MemoryDedupe::new()),
        per_token: Arc::new(WindowLimiter::new(30, Duration::from_secs(60))),
        per_ip: Arc::new(WindowLimiter::new(60, Duration::from_secs(60))),
        poster: poster.clone(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = serve(listener, state, 65_536).await;
    });
    let client = crate::fetch::test_client();
    let body_a = r#"{"title":"GuildA Raid","date":"Sat","time":"20:00","serverId":"42"}"#;
    let status = client
        .post(format!("http://{addr}/hooks/raidhelper/{token_a}"))
        .header("Authorization", "hook-a")
        .header("content-type", "application/json")
        .body(body_a)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 200);

    let body_b = r#"{"title":"GuildB Raid","date":"Sun","time":"19:00","serverId":"99"}"#;
    let status = client
        .post(format!("http://{addr}/hooks/raidhelper/{token_b}"))
        .header("Authorization", "hook-b")
        .header("content-type", "application/json")
        .body(body_b)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 200);

    let crossed = client
        .post(format!("http://{addr}/hooks/raidhelper/{token_a}"))
        .header("Authorization", "hook-a")
        .header("content-type", "application/json")
        .body(body_b)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(crossed.as_u16(), 403);

    let posts = poster.posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].0, 77);
    assert!(posts[0].1.contains("GuildA Raid"), "{}", posts[0].1);
    assert_eq!(posts[1].0, 88);
    assert!(posts[1].1.contains("GuildB Raid"), "{}", posts[1].1);
}

#[test]
fn gameserver_prepare_requires_configured_base_url() {
    let manifest = load_builtin_id("gameserver");
    let context = cx(42, Permissions::VIEW_CHANNEL);
    match prepare(
        &manifest,
        "status",
        &context,
        &serde_json::json!({}),
        true,
        true,
        &BTreeMap::new(),
    ) {
        Ok(_) => panic!("gameserver status prepared without base_url"),
        Err(err) => {
            let text = err.into_tool_text();
            assert!(text.contains("base_url"), "{text}");
        }
    }
}
