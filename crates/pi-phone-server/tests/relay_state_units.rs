//! Unit suites for the relay's auth/store/registry layer, moved out of
//! `src/{auth,store,registry}.rs`.
//!
//! Source hygiene forbids inline `#[cfg(test)]` modules in `src/`. Everything
//! here drives the same public API the relay uses; nothing reaches into a
//! private field, so the suites also double as a contract check on what an
//! embedder can do.

use pir_phone_server::auth::{authenticate_token, TicketStore};
use pir_phone_server::outbound::outbound_channel;
use pir_phone_server::protocol::{AgentHello, SessionDescriptor};
use pir_phone_server::registry::{
    AttachOutcome, AttachRejection, AttachRequest, ClientId, PendingFrame, PendingReply, Registry,
    ReplayGap,
};
use pir_phone_server::store::Store;
use std::sync::Arc;

fn hello(device_id: &str, sessions: Vec<SessionDescriptor>) -> AgentHello {
    AgentHello {
        version: 1,
        device_id: device_id.to_owned(),
        device_name: None,
        platform: None,
        sessions,
        workspaces: Vec::new(),
        capabilities: Vec::new(),
        custom_events: Vec::new(),
    }
}

#[tokio::test]
async fn reconnect_closes_previous_agent_connection() {
    let mut registry = Registry::new();
    let (tx_a, _rx_a) = outbound_channel(4, 1024);
    let (close_a, close_a_rx) = tokio::sync::oneshot::channel();
    registry.register_device("user", &hello("device", vec![]), tx_a, Some(close_a));
    let (tx_b, _rx_b) = outbound_channel(4, 1024);
    let (close_b, _close_b_rx) = tokio::sync::oneshot::channel();
    registry.register_device("user", &hello("device", vec![]), tx_b, Some(close_b));
    close_a_rx
        .await
        .expect("old connection is closed on reconnect");
}

fn descriptor(id: &str) -> SessionDescriptor {
    SessionDescriptor {
        id: id.to_owned(),
        session_id: None,
        has_pending_ui_request: None,
        pending_ui_request: None,
        last_activity_at: None,
        label: None,
        kind: None,
        cwd: None,
        model: None,
        thinking_level: None,
        is_streaming: None,
        is_compacting: None,
        message_count: None,
        last_error: None,
    }
}

/// Register one agent connection for `device_id` and return its epoch (the
/// connection id the relay hands out).
fn open_agent_connection(registry: &mut Registry, device_id: &str) -> u64 {
    let (tx, _rx) = outbound_channel(4, 1024);
    let (close, _close_rx) = tokio::sync::oneshot::channel();
    let (_ids, connection, _stale) = registry.register_device(
        "user",
        &hello(device_id, vec![descriptor("session")]),
        tx,
        Some(close),
    );
    connection
}

#[test]
fn pending_ui_summary_clears_when_the_flag_turns_false() {
    let mut registry = Registry::new();
    let mut with_request = descriptor("parent-session");
    with_request.has_pending_ui_request = Some(true);
    with_request.pending_ui_request = Some(pir_phone_server::protocol::PendingUiRequestInfo {
        id: "req-1".to_owned(),
        method: "confirm".to_owned(),
        title: "Run command?".to_owned(),
        message: "rm -rf build".to_owned(),
        options: Vec::new(),
        placeholder: String::new(),
    });
    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    registry.register_device(
        "user",
        &hello("device", vec![with_request.clone()]),
        tx,
        Some(_close),
    );
    let id = "device:parent-session";
    assert_eq!(
        registry.sessions[id]
            .descriptor
            .pending_ui_request
            .as_ref()
            .map(|pending| pending.id.as_str()),
        Some("req-1"),
    );

    let answered = SessionDescriptor {
        has_pending_ui_request: Some(false),
        pending_ui_request: None,
        ..with_request
    };
    registry.upsert_session("user", "device", &answered, true);
    assert!(registry.sessions[id]
        .descriptor
        .pending_ui_request
        .is_none());
    assert_eq!(
        registry.sessions[id].descriptor.has_pending_ui_request,
        Some(false),
    );
}

#[test]
fn reconnect_reports_stale_sessions() {
    let mut registry = Registry::new();
    let (tx_a, _rx_a) = outbound_channel(4, 1024);
    let (_close_a, _close_a_rx) = tokio::sync::oneshot::channel();
    registry.register_device(
        "user",
        &hello("device", vec![descriptor("old"), descriptor("keep")]),
        tx_a,
        Some(_close_a),
    );
    let (tx_b, _rx_b) = outbound_channel(4, 1024);
    let (_close_b, _close_b_rx) = tokio::sync::oneshot::channel();
    let (_ids, _connection, stale) = registry.register_device(
        "user",
        &hello("device", vec![descriptor("keep")]),
        tx_b,
        Some(_close_b),
    );
    assert_eq!(stale, vec!["device:old"]);
    assert!(!registry.sessions.contains_key("device:old"));
    assert!(registry.sessions.contains_key("device:keep"));
}

#[test]
fn pending_commands_are_bounded() {
    let mut registry = Registry::new();
    registry.set_max_pending_commands(2);
    let (tx_a, _rx_a) = tokio::sync::oneshot::channel();
    let (tx_b, _rx_b) = tokio::sync::oneshot::channel();
    let (tx_c, _rx_c) = tokio::sync::oneshot::channel();
    assert!(registry.add_pending(
        "a".to_owned(),
        PendingReply::Http { tx: tx_a },
        "u",
        "d",
        "s",
    ));
    assert!(registry.add_pending(
        "b".to_owned(),
        PendingReply::Http { tx: tx_b },
        "u",
        "d",
        "s",
    ));
    assert!(!registry.add_pending(
        "c".to_owned(),
        PendingReply::Http { tx: tx_c },
        "u",
        "d",
        "s",
    ));
    assert_eq!(registry.pending_commands(), 2);
}

#[test]
fn reconnect_quota_ignores_stale_sessions_from_same_device() {
    let mut registry = Registry::new();
    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    registry.register_device(
        "user",
        &hello("device", vec![descriptor("old-a"), descriptor("old-b")]),
        tx,
        Some(_close),
    );
    assert!(registry.can_add_sessions("user", "device", &[descriptor("new")], 2));
}

/// Regression for the pi-phone reconnect P1: the agent `hello` advertises the
/// live pool sessions (built by the envelope crate the agent uses), so a
/// reconnect hello must keep them instead of classifying them as stale and
/// telling their subscribers `session-gone`.
#[test]
fn reconnect_hello_with_pool_sessions_keeps_them_online() {
    let catalog = serde_json::json!({
        "activeSessionId": "parent-session",
        "sessions": [
            {"id": "parent-session", "label": "cli", "kind": "parent", "cwd": "/w"},
            {
                "id": "pool-1",
                "label": "child",
                "kind": "parallel",
                "sessionId": "native-1",
                "cwd": "/w/child",
                "isStreaming": true,
                "hasPendingUiRequest": false,
            },
        ],
    });
    let pool = pir_builtin_phone::pool_session_descriptors(Some(&catalog));
    let frame = pir_builtin_phone::hello_frame(
        "device",
        "device",
        "test-x64",
        Some("/w"),
        false,
        1,
        &[],
        &pool,
    );
    // The relay parses the same line the agent writes.
    let hello: AgentHello =
        serde_json::from_value(frame).expect("the relay parses the agent hello");
    assert_eq!(hello.sessions.len(), 2);

    let mut registry = Registry::new();
    let (tx_a, _rx_a) = outbound_channel(4, 1024);
    let (_close_a, _close_a_rx) = tokio::sync::oneshot::channel();
    registry.register_device("user", &hello, tx_a, Some(_close_a));

    let (tx_b, _rx_b) = outbound_channel(4, 1024);
    let (_close_b, _close_b_rx) = tokio::sync::oneshot::channel();
    let (ids, _connection, stale) = registry.register_device("user", &hello, tx_b, Some(_close_b));

    assert_eq!(ids, vec!["device:parent-session", "device:pool-1"]);
    assert!(
        stale.is_empty(),
        "a reconnect hello must not report the advertised pool session stale: {stale:?}"
    );
    assert!(registry.sessions.contains_key("device:pool-1"));
    assert!(registry.sessions["device:pool-1"].online);
    assert!(registry.sessions["device:parent-session"].online);
}

#[test]
fn tickets_are_bounded_per_user_and_one_use() {
    let store = TicketStore::default();
    let first = store.issue("user-a", "token-a").expect("first ticket");
    assert!(store.issue("user-a", "token-a").is_some());
    assert!(store.issue("user-a", "token-a").is_some());
    assert!(store.issue("user-a", "token-a").is_some());
    assert!(store.issue("user-a", "token-a").is_none());

    let identity = store.redeem(&first).expect("redeem ticket");
    assert_eq!(identity.user_id, "user-a");
    assert_eq!(identity.token_id, "token-a");
    assert!(store.redeem(&first).is_none());
    // Redeeming frees one slot, so the next issue succeeds again.
    assert!(store.issue("user-a", "token-a").is_some());
}

#[test]
fn list_tokens_reads_key_suffixes_and_device_revoke_kills_device_tokens() {
    let dir = std::env::temp_dir().join(format!("pir-phone-store-test-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir).expect("open store");
    let user = store.create_user("token-user", None).expect("user");
    let (user_token, user_row) = store
        .create_token(&user.id, "user", Some("user token"), None)
        .expect("user token");
    let device = store
        .create_device(&user.id, "device", None)
        .expect("device");
    let (device_token, device_row) = store
        .create_token(&user.id, "device", Some("device token"), Some(&device.id))
        .expect("device token");

    let rows = store.list_tokens(&user.id).expect("list tokens");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.id == user_row.id));
    assert!(rows.iter().any(|row| row.id == device_row.id));

    assert!(store
        .revoke_device(&user.id, &device.id)
        .expect("revoke device"));
    let rows = store
        .list_tokens(&user.id)
        .expect("list tokens after revoke");
    assert!(rows
        .iter()
        .find(|row| row.id == device_row.id)
        .is_some_and(|row| row.revoked_at.is_some()));
    assert!(rows
        .iter()
        .find(|row| row.id == user_row.id)
        .is_some_and(|row| row.revoked_at.is_none()));
    assert!(!store
        .revoke_device(&user.id, &device.id)
        .expect("repeat revoke"));
    assert!(authenticate_token(&store, &device_token, "device").is_err());
    assert!(authenticate_token(&store, &user_token, "user").is_ok());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_reply_is_scoped_to_owner() {
    let mut registry = Registry::new();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    registry.add_pending(
        "f-1".to_owned(),
        PendingReply::Http { tx },
        "user-a",
        "device-a",
        "device-a:session",
    );
    assert!(registry
        .take_pending_for("f-1", "user-b", "device-a", "device-a:session")
        .is_none());
    assert!(registry
        .take_pending_for("f-1", "user-a", "device-b", "device-a:session")
        .is_none());
    assert!(registry
        .take_pending_for("f-1", "user-a", "device-a", "device-b:session")
        .is_none());
    assert!(registry
        .take_pending_for("f-1", "user-a", "device-a", "device-a:session")
        .is_some());
}

#[test]
fn upsert_session_merges_live_pending_ui_and_activity() {
    let mut registry = Registry::new();
    assert!(
        registry
            .upsert_session("user-a", "device-a", &descriptor("active-session-1"), true)
            .1
    );

    // A catalog push for a pool child may differ only in the live fields
    // the bridge tracks; it must still mark the row changed so the relay
    // persists and broadcasts them.
    let mut live = descriptor("active-session-1");
    live.session_id = Some("native-child".to_owned());
    live.has_pending_ui_request = Some(true);
    live.last_activity_at = Some(1750);
    assert!(registry.upsert_session("user-a", "device-a", &live, true).1);
    let runtime = registry
        .sessions
        .get("device-a:active-session-1")
        .expect("session row");
    assert_eq!(
        runtime.descriptor.has_pending_ui_request,
        Some(true),
        "pending flag must survive the merge"
    );
    assert_eq!(runtime.descriptor.last_activity_at, Some(1750));
    assert_eq!(
        runtime.descriptor.session_id.as_deref(),
        Some("native-child")
    );

    // Answering the dialog clears the flag through the same path.
    let mut cleared = descriptor("active-session-1");
    cleared.has_pending_ui_request = Some(false);
    assert!(
        registry
            .upsert_session("user-a", "device-a", &cleared, true)
            .1
    );
    let runtime = registry
        .sessions
        .get("device-a:active-session-1")
        .expect("session row");
    assert_eq!(runtime.descriptor.has_pending_ui_request, Some(false));
    assert_eq!(runtime.descriptor.last_activity_at, Some(1750));
}

#[test]
fn forward_ids_are_not_predictable_sequences() {
    let mut registry = Registry::new();
    let first = registry.next_forward_id();
    let second = registry.next_forward_id();
    assert_ne!(first, second);
    assert!(!second.ends_with("-1"));
    assert!(first.len() > 20);
}

/// Only offline, unsubscribed sessions are evictable; the online row and the
/// live counter must both survive the cap.
#[test]
fn high_water_evicts_only_offline_unsubscribed_sessions() {
    let mut registry = Registry::new();
    // Seed through the public upsert path so the online counter is maintained
    // by the code under test rather than assigned in the fixture.
    for index in 0..4 {
        let online = index == 3;
        registry.upsert_session(
            "user",
            "device",
            &descriptor(&format!("session-{index}")),
            online,
        );
    }
    assert_eq!(registry.sessions.len(), 4);
    assert_eq!(registry.online_sessions(), 1);

    registry.set_max_resident_sessions(2);
    assert_eq!(registry.sessions.len(), 2);
    assert!(registry.sessions.contains_key("device:session-3"));
    assert_eq!(registry.online_sessions(), 1);
}

/// The eviction filter is "offline AND no subscribers". A session that was
/// online and subscribed, then went offline, must survive the cap — that is
/// the one path to the filtered state, because `subscribe` itself refuses an
/// offline session.
#[test]
fn subscribed_offline_sessions_are_not_evicted() {
    let mut registry = Registry::new();
    // The protected row: online first (so it can be subscribed), then offline.
    registry.upsert_session("user", "device", &descriptor("pinned"), true);
    let (tx, _rx) = outbound_channel(4, 1024);
    let client = registry.alloc_client("user", tx);
    assert!(registry.subscribe(client, "device:pinned").is_some());
    assert!(
        registry
            .upsert_session("user", "device", &descriptor("pinned"), false)
            .1
    );
    // Plain offline rows: nothing protects these.
    for index in 0..3 {
        registry.upsert_session("user", "device", &descriptor(&format!("s-{index}")), false);
    }
    assert_eq!(registry.sessions.len(), 4);

    registry.set_max_resident_sessions(1);
    assert!(
        registry.sessions.contains_key("device:pinned"),
        "a subscribed session must never be evicted"
    );
    // Every unprotected row is gone; the cap is reached by evicting only them.
    assert_eq!(registry.sessions.len(), 1);
    assert_eq!(registry.online_sessions(), 0);
}

/// A refused subscription must leave the registry exactly as it was:
/// `insert_subscription` used to record the session id in the client's set
/// before validating the session, so an unknown/offline target left a
/// dangling id that `remove_client` would later try to peel off a session
/// that never held the client. Validation now runs first, so neither the
/// client set nor `subscriber_count_total` moves on failure, and the happy
/// path still records the pair exactly once.
#[test]
fn refused_subscription_leaves_the_client_set_and_counter_untouched() {
    let mut registry = Registry::new();
    open_agent_connection(&mut registry, "device");
    // An offline row next to the live one.
    registry.upsert_session("user", "device", &descriptor("offline"), false);
    let (tx, _rx) = outbound_channel(4, 1024);
    let client = registry.alloc_client("user", tx);

    assert!(registry.subscribe(client, "device:missing").is_none());
    assert!(
        !registry.clients[&client]
            .subscriptions
            .contains("device:missing"),
        "an unknown session must not be recorded on the client"
    );
    assert_eq!(registry.subscriber_count(), 0);

    assert!(registry.subscribe(client, "device:offline").is_none());
    assert!(
        !registry.clients[&client]
            .subscriptions
            .contains("device:offline"),
        "an offline session must not be recorded on the client"
    );
    assert!(
        registry.sessions["device:offline"].subscribers.is_empty(),
        "the offline session gains no subscriber"
    );
    assert_eq!(registry.subscriber_count(), 0, "the counter must not move");

    // The happy path still records the pair and counts once.
    assert!(registry.subscribe(client, "device:session").is_some());
    assert!(registry.clients[&client]
        .subscriptions
        .contains("device:session"));
    assert_eq!(registry.subscriber_count(), 1);

    // The attach path validates before the shared insert, so a rejected
    // reselect keeps exactly the previous selection recorded.
    let rejected = attach(
        &mut registry,
        client,
        "device:offline",
        Some("device:session"),
        None,
        4,
    );
    assert_eq!(rejected.unwrap_err(), AttachRejection::NotOnline);
    let subscriptions = &registry.clients[&client].subscriptions;
    assert_eq!(subscriptions.len(), 1, "only the previous selection stays");
    assert!(subscriptions.contains("device:session"));
    assert!(!subscriptions.contains("device:offline"));
    assert_eq!(registry.subscriber_count(), 1);
}

/// The per-frame WS liveness check resolves the token and its owner in one
/// store call; revoked and missing tokens are inactive.
#[test]
fn token_active_tracks_revocation_and_missing_ids() {
    let dir = std::env::temp_dir().join(format!("pir-phone-store-test-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir).expect("open store");
    let user = store.create_user("active-user", None).expect("user");
    let (_, token) = store
        .create_token(&user.id, "user", Some("active"), None)
        .expect("token");

    assert!(store.token_active(&token.id).expect("active check"));
    assert!(store
        .revoke_token(&user.id, &token.id)
        .expect("revoke token"));
    assert!(!store.token_active(&token.id).expect("revoked check"));
    assert!(!store.token_active("does-not-exist").expect("missing check"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A stale agent socket can pass the reader's entry liveness check and then
/// lose a race with a reconnect before the frame's final registry write. The
/// checked broadcast must drop the frame instead of rolling the session back
/// to the old epoch and clearing the live replay ring.
#[tokio::test]
async fn stale_connection_cannot_roll_back_epoch_or_replay() {
    let mut registry = Registry::new();
    let (tx_a, _rx_a) = outbound_channel(4, 1024);
    let (_close_a, _close_a_rx) = tokio::sync::oneshot::channel();
    let (_ids, stale_connection, _stale) = registry.register_device(
        "user",
        &hello("device", vec![descriptor("session")]),
        tx_a,
        Some(_close_a),
    );
    let (tx_b, _rx_b) = outbound_channel(4, 1024);
    let (_close_b, _close_b_rx) = tokio::sync::oneshot::channel();
    let (_ids, live_connection, _stale) = registry.register_device(
        "user",
        &hello("device", vec![descriptor("session")]),
        tx_b,
        Some(_close_b),
    );
    assert_ne!(stale_connection, live_connection);

    let session_id = "device:session";
    let frame = |label: &str| {
        serde_json::json!({
            "channel": "server",
            "event": "status",
            "data": { "sessionName": label },
        })
    };
    for label in ["live-1", "live-2"] {
        assert_eq!(
            registry.broadcast_frame_sequenced("device", session_id, frame(label), live_connection),
            0,
            "no subscribers yet, but the frame must be sequenced"
        );
    }
    assert_eq!(registry.sessions[session_id].epoch, live_connection);
    assert_eq!(registry.sessions[session_id].seq, 2);
    assert_eq!(registry.sessions[session_id].replay.len(), 2);

    let (client_tx, mut client_rx) = outbound_channel(4, 1024);
    let client = registry.alloc_client("user", client_tx);
    assert!(registry.subscribe(client, session_id).is_some());

    assert_eq!(
        registry.broadcast_frame_sequenced("device", session_id, frame("stale"), stale_connection),
        0,
        "a replaced connection must be dropped"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "subscribers must not see the stale frame"
    );
    let session = &registry.sessions[session_id];
    assert_eq!(session.epoch, live_connection);
    assert_eq!(session.seq, 2);
    assert_eq!(session.replay.len(), 2);
    assert!(session
        .replay
        .iter()
        .all(|(_, line)| !line.contains("stale")));

    // The live connection still sequences and fans out normally.
    assert_eq!(
        registry.broadcast_frame_sequenced("device", session_id, frame("live-3"), live_connection),
        1
    );
    let delivered = client_rx
        .recv()
        .await
        .expect("live frame reaches subscriber");
    assert!(delivered.contains("\"seq\":3"), "{delivered}");
    assert_eq!(registry.sessions[session_id].seq, 3);
}

/// Clients persist `(epoch, seq)` cursors, so a relay restart must not hand
/// out an epoch the previous process already used.
#[test]
fn restarted_registries_do_not_reuse_agent_epochs() {
    let first = open_agent_connection(&mut Registry::new(), "device");
    let second = open_agent_connection(&mut Registry::new(), "device");
    assert_ne!(first, 0, "zero means no epoch was recorded yet");
    assert_ne!(second, 0, "zero means no epoch was recorded yet");
    assert_ne!(
        first, second,
        "two registries model two relay processes and must not share epochs"
    );
}

/// The epoch travels through JSON and is stored by the PWA as a JavaScript
/// Number. Above 2^53 a double round-trip changes the integer, so a resumable
/// cursor would never compare equal again. Every generated epoch must be a
/// JS safe integer.
#[test]
fn agent_epochs_are_js_safe_integers() {
    const MAX_SAFE: u64 = (1u64 << 53) - 1;
    for _ in 0..32 {
        let epoch = open_agent_connection(&mut Registry::new(), "device");
        assert!(epoch <= MAX_SAFE, "epoch {epoch} exceeds 2^53");
        assert_eq!(epoch as f64 as u64, epoch, "epoch {epoch} lost precision");
    }
}

/// A cursor persisted before a relay restart must be a resume gap on the
/// restarted registry, even when the old process used the historical first
/// epoch of 1, instead of matching the new agent generation's frames.
#[test]
fn persisted_cursor_is_a_resume_gap_after_a_relay_restart() {
    let session_id = "device:session";
    let frame = |label: &str| {
        serde_json::json!({
            "channel": "server",
            "event": "status",
            "data": { "sessionName": label },
        })
    };

    // Old process: legacy epoch 1 with three sequenced frames; the client
    // persisted its cursor after the first one.
    let mut old_process = Registry::new_with_epoch_seed(1);
    let old_connection = open_agent_connection(&mut old_process, "device");
    assert_eq!(old_connection, 1, "the seed is the first epoch");
    for label in ["one", "two", "three"] {
        old_process.broadcast_frame_sequenced("device", session_id, frame(label), old_connection);
    }
    assert_eq!(
        old_process
            .replay_after(session_id, 1, old_connection)
            .map(|frames| frames.len()),
        Some(2),
        "the live process can still resume its own cursor"
    );

    // Restarted process: a fresh epoch primes the same session id.
    let mut restarted = Registry::new_with_epoch_seed(2);
    let new_connection = open_agent_connection(&mut restarted, "device");
    assert_ne!(new_connection, old_connection);
    for label in ["four", "five"] {
        restarted.broadcast_frame_sequenced("device", session_id, frame(label), new_connection);
    }
    assert_eq!(
        restarted
            .replay_after(session_id, 0, new_connection)
            .map(|frames| frames.len()),
        Some(2),
        "a cursor from the new epoch still resumes"
    );
    assert_eq!(
        restarted.replay_after(session_id, 1, old_connection),
        None,
        "the persisted old cursor must be a resume gap, not a hit"
    );
}

/// The touch throttle has three states: never touched, inside the window
/// (no write), and at/after the window (must write). The auth round-trip test
/// below only pins the middle state.
#[test]
fn token_touch_throttle_pins_the_boundary() {
    use pir_phone_server::store::{should_touch_token, TOKEN_TOUCH_INTERVAL_MS};
    let now = 1_000_000;
    assert!(should_touch_token(None, now));
    assert!(!should_touch_token(
        Some(now - TOKEN_TOUCH_INTERVAL_MS + 1),
        now
    ));
    assert!(should_touch_token(Some(now - TOKEN_TOUCH_INTERVAL_MS), now));
    assert!(should_touch_token(
        Some(now - TOKEN_TOUCH_INTERVAL_MS - 1),
        now
    ));
}

/// Repeated authentication within the touch interval does not rewrite the
/// durable `last_used_at` row.
#[test]
fn repeated_auth_touches_the_token_at_most_once_per_interval() {
    let dir = std::env::temp_dir().join(format!("pir-phone-store-test-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir).expect("open store");
    let user = store.create_user("touch-user", None).expect("user");
    let (plaintext, token) = store
        .create_token(&user.id, "user", Some("touch"), None)
        .expect("token");
    assert!(store
        .find_token_by_id(&token.id)
        .expect("read")
        .is_some_and(|row| row.last_used_at.is_none()));

    authenticate_token(&store, &plaintext, "user").expect("first auth");
    let first = store
        .find_token_by_id(&token.id)
        .expect("read")
        .and_then(|row| row.last_used_at)
        .expect("first auth records usage");
    authenticate_token(&store, &plaintext, "user").expect("second auth");
    let second = store
        .find_token_by_id(&token.id)
        .expect("read")
        .and_then(|row| row.last_used_at);
    assert_eq!(second, Some(first), "a repeat auth must not touch the row");

    let _ = std::fs::remove_dir_all(&dir);
}

fn status_frame(label: &str) -> serde_json::Value {
    serde_json::json!({
        "channel": "server",
        "event": "status",
        "data": { "sessionName": label },
    })
}

/// The two-phase publish path: `begin_frame` assigns the next sequence under
/// the lock (without serializing), `commit_frame` publishes. Sequences are
/// contiguous, stamped into the serialized JSON, and the replay ring only
/// exposes published frames.
#[tokio::test]
async fn begin_commit_publish_contiguous_frames_and_replay() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    assert!(registry.subscribe(client, session_id).is_some());

    for (index, label) in ["one", "two", "three"].into_iter().enumerate() {
        let expected = index as u64 + 1;
        let frame = registry
            .begin_frame("device", session_id, status_frame(label), connection)
            .expect("begin assigns a sequence");
        assert_eq!(frame.seq, expected, "begin hands out consecutive numbers");
        assert_eq!(registry.sessions[session_id].seq, expected);
        assert_eq!(
            registry.sessions[session_id].published_seq,
            expected - 1,
            "begin alone must not publish"
        );

        let line: Arc<str> = Arc::from(frame.payload.to_string());
        assert_eq!(
            registry
                .commit_frame(frame, line)
                .expect("commit publishes"),
            1
        );
        assert_eq!(registry.sessions[session_id].published_seq, expected);

        let delivered = client_rx.recv().await.expect("subscriber frame");
        let value: serde_json::Value = serde_json::from_str(&delivered).expect("json line");
        assert_eq!(value["seq"], serde_json::json!(expected), "{delivered}");
        assert_eq!(value["epoch"], serde_json::json!(connection), "{delivered}");
        assert_eq!(value["data"]["sessionName"], label);
    }

    let replay = registry
        .replay_after(session_id, 0, connection)
        .expect("cursor before the ring start resumes");
    let seqs: Vec<u64> = replay
        .iter()
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("json line");
            value["seq"].as_u64().expect("frame seq")
        })
        .collect();
    assert_eq!(seqs, vec![1, 2, 3], "replay is contiguous and ordered");
    assert_eq!(
        registry
            .replay_after(session_id, 3, connection)
            .map(|frames| frames.len()),
        Some(0),
        "a cursor at the published seq is caught up"
    );
    assert_eq!(
        registry.replay_after(session_id, 4, connection),
        None,
        "a cursor past the published seq must resync"
    );
}

/// A frame between `begin_frame` and `commit_frame` is not visible to resume
/// cursors: it has a number, but no client can have seen it yet.
#[tokio::test]
async fn begun_frame_is_invisible_until_committed() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two"] {
        let frame = registry
            .begin_frame("device", session_id, status_frame(label), connection)
            .expect("begin");
        let line: Arc<str> = Arc::from(frame.payload.to_string());
        registry.commit_frame(frame, line).expect("commit");
    }

    let in_flight = registry
        .begin_frame("device", session_id, status_frame("three"), connection)
        .expect("begin");
    assert_eq!(in_flight.seq, 3);
    assert_eq!(
        registry.sessions[session_id].seq, 3,
        "begin assigns the number"
    );
    assert_eq!(
        registry.sessions[session_id].published_seq, 2,
        "nothing advances the published cursor before commit"
    );
    assert_eq!(
        registry
            .replay_after(session_id, 2, connection)
            .map(|frames| frames.len()),
        Some(0),
        "the published cursor reports an empty, caught-up replay"
    );
    assert_eq!(
        registry.replay_after(session_id, 3, connection),
        None,
        "afterSeq=published+1 names the in-flight frame and must resync"
    );
    assert_eq!(
        registry.sessions[session_id].replay.len(),
        2,
        "the in-flight frame is not in the ring"
    );

    let line: Arc<str> = Arc::from(in_flight.payload.to_string());
    assert_eq!(
        registry.commit_frame(in_flight, line),
        Some(0),
        "no subscribers, but the frame is published"
    );
    assert_eq!(registry.sessions[session_id].published_seq, 3);
    assert_eq!(
        registry
            .replay_after(session_id, 2, connection)
            .map(|frames| frames.len()),
        Some(1),
        "the committed frame resumes a cursor at the old published seq"
    );
}

/// Sequencing is single-flight: while a begun frame holds the session's slot,
/// a second begin is refused before it can allocate a number, and the slot
/// reopens once the first frame commits.
#[tokio::test]
async fn single_flight_begin_refuses_a_second_reservation() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two", "three", "four"] {
        let frame = registry
            .begin_frame("device", session_id, status_frame(label), connection)
            .expect("begin");
        let line: Arc<str> = Arc::from(frame.payload.to_string());
        registry.commit_frame(frame, line).expect("commit");
    }
    assert_eq!(registry.sessions[session_id].published_seq, 4);

    let five = registry
        .begin_frame("device", session_id, status_frame("five"), connection)
        .expect("begin 5");
    assert_eq!(five.seq, 5);
    let session = &registry.sessions[session_id];
    assert_eq!(session.seq, 5);
    assert_eq!(session.published_seq, 4);
    assert_eq!(session.in_flight, Some(5));

    assert!(
        registry
            .begin_frame("device", session_id, status_frame("six"), connection)
            .is_none(),
        "a second begin must be refused while five is in flight"
    );
    let session = &registry.sessions[session_id];
    assert_eq!(
        session.seq, 5,
        "the refused begin must not consume a number"
    );
    assert_eq!(session.published_seq, 4);
    assert_eq!(session.in_flight, Some(5));

    let five_line: Arc<str> = Arc::from(five.payload.to_string());
    assert_eq!(registry.commit_frame(five, five_line), Some(0));
    assert_eq!(registry.sessions[session_id].in_flight, None);
    assert_eq!(registry.sessions[session_id].published_seq, 5);

    let six = registry
        .begin_frame("device", session_id, status_frame("six"), connection)
        .expect("begin 6 after the slot is released");
    assert_eq!(six.seq, 6);
    let six_line: Arc<str> = Arc::from(six.payload.to_string());
    assert_eq!(registry.commit_frame(six, six_line), Some(0));
    assert_eq!(registry.sessions[session_id].published_seq, 6);
    assert_eq!(registry.sessions[session_id].in_flight, None);
}

/// A refused middle reservation must not leave the sequence wedged: every
/// following frame still publishes contiguously. The historical failure mode
/// was two frames in flight where the middle one dropped, leaving a hole no
/// later frame could fill.
#[tokio::test]
async fn refused_middle_reservation_never_wedges_the_epoch() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for expected in 1..=3u64 {
        let frame = registry
            .begin_frame(
                "device",
                session_id,
                status_frame(&format!("f-{expected}")),
                connection,
            )
            .expect("begin");
        assert_eq!(frame.seq, expected);
        assert!(
            registry
                .begin_frame("device", session_id, status_frame("blocked"), connection)
                .is_none(),
            "the in-flight frame holds the only slot"
        );
        let line: Arc<str> = Arc::from(frame.payload.to_string());
        assert_eq!(registry.commit_frame(frame, line), Some(0));
        assert_eq!(registry.sessions[session_id].published_seq, expected);
        assert_eq!(registry.sessions[session_id].in_flight, None);
    }
    assert_eq!(
        registry
            .replay_after(session_id, 0, connection)
            .map(|frames| frames.len()),
        Some(3),
        "the history stays contiguous"
    );
    assert_eq!(
        registry.frame_reorder_dropped(),
        0,
        "no reorder path was hit"
    );
}

/// `broadcast_frame_sequenced` shares the single-flight slot with manual
/// begin/commit callers: it refuses to allocate while a frame is in flight,
/// and the next call sequences normally once that frame commits.
#[tokio::test]
async fn sequenced_broadcast_shares_the_single_flight_slot() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";

    let manual = registry
        .begin_frame("device", session_id, status_frame("manual"), connection)
        .expect("begin");
    assert_eq!(manual.seq, 1);
    assert_eq!(
        registry.broadcast_frame_sequenced(
            "device",
            session_id,
            status_frame("refused"),
            connection,
        ),
        0
    );
    let session = &registry.sessions[session_id];
    assert_eq!(session.seq, 1, "the refused broadcast must not allocate");
    assert_eq!(session.published_seq, 0);
    assert!(session.replay.is_empty());
    assert_eq!(session.in_flight, Some(1));

    let manual_line: Arc<str> = Arc::from(manual.payload.to_string());
    assert_eq!(registry.commit_frame(manual, manual_line), Some(0));
    assert_eq!(
        registry.broadcast_frame_sequenced("device", session_id, status_frame("next"), connection),
        0,
        "no subscribers, but the frame publishes"
    );
    let session = &registry.sessions[session_id];
    assert_eq!(session.published_seq, 2);
    assert_eq!(session.in_flight, None);
    assert_eq!(session.replay.len(), 2);
}

/// The commit re-check still refuses a frame that is not the direct successor
/// of the published cursor even though single-flight begin makes that
/// unreachable through the reservation path: the ring is cleared, the reorder
/// counter moves, and the epoch keeps publishing. A stray frame never
/// releases the real in-flight slot or reaches a subscriber.
#[tokio::test]
async fn out_of_order_commit_is_dropped_and_does_not_wedge() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two", "three"] {
        registry.broadcast_frame_sequenced("device", session_id, status_frame(label), connection);
    }
    assert_eq!(registry.sessions[session_id].published_seq, 3);
    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    assert!(registry.subscribe(client, session_id).is_some());

    let four = registry
        .begin_frame("device", session_id, status_frame("four"), connection)
        .expect("begin 4");
    assert_eq!(four.seq, 4);
    // Only begin allocates, and it never lets two frames out; construct the
    // stray frame the old interleaving used to produce.
    let stray = PendingFrame {
        device_id: "device".to_owned(),
        session_id: session_id.to_owned(),
        epoch: connection,
        seq: 5,
        payload: status_frame("stray"),
    };
    let stray_line: Arc<str> = Arc::from(stray.payload.to_string());
    assert_eq!(
        registry.commit_frame(stray, stray_line),
        None,
        "a frame with a hole in front of it must not publish"
    );
    assert_eq!(registry.frame_reorder_dropped(), 1);
    assert_eq!(
        registry.sessions[session_id].published_seq, 3,
        "the dropped frame must not move the published cursor"
    );
    assert_eq!(
        registry.sessions[session_id].replay_bytes, 0,
        "the ring is cleared once the history may contain a hole"
    );
    assert_eq!(
        registry.sessions[session_id].in_flight,
        Some(4),
        "a stray commit must not release the real in-flight slot"
    );

    let four_line: Arc<str> = Arc::from(four.payload.to_string());
    assert_eq!(registry.commit_frame(four, four_line), Some(1));
    assert_eq!(registry.sessions[session_id].published_seq, 4);
    assert_eq!(registry.sessions[session_id].in_flight, None);
    let delivered = client_rx.recv().await.expect("frame four");
    assert!(delivered.contains("\"seq\":4"), "{delivered}");
    assert!(!delivered.contains("stray"), "{delivered}");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "the rejected frame must never reach a subscriber"
    );

    // The cleared ring cannot serve a cursor that spans it: resync instead.
    assert_eq!(
        registry.replay_after(session_id, 1, connection),
        None,
        "a cursor inside the cleared prefix must resync"
    );
    assert_eq!(
        registry
            .replay_after(session_id, 4, connection)
            .map(|frames| frames.len()),
        Some(0)
    );

    // The epoch still publishes after the drop.
    let five = registry
        .begin_frame("device", session_id, status_frame("five"), connection)
        .expect("begin after the dropped frame");
    assert_eq!(five.seq, 5);
    let five_line: Arc<str> = Arc::from(five.payload.to_string());
    assert_eq!(registry.commit_frame(five, five_line), Some(1));
    assert_eq!(registry.sessions[session_id].published_seq, 5);
}

/// A duplicate/old commit is not a gap: it must leave the published ring
/// resumable and must never push the allocation cursor below the watermark
/// (which used to wedge every later frame in the epoch).
#[tokio::test]
async fn duplicate_commit_keeps_the_ring_and_cannot_wedge_the_epoch() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two", "three"] {
        registry.broadcast_frame_sequenced("device", session_id, status_frame(label), connection);
    }
    assert_eq!(registry.sessions[session_id].published_seq, 3);

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    assert!(registry.subscribe(client, session_id).is_some());

    let duplicate = PendingFrame {
        device_id: "device".to_owned(),
        session_id: session_id.to_owned(),
        epoch: connection,
        seq: 2,
        payload: status_frame("duplicate"),
    };
    let duplicate_line: Arc<str> = Arc::from(duplicate.payload.to_string());
    assert_eq!(registry.commit_frame(duplicate, duplicate_line), None);
    assert_eq!(
        registry.frame_reorder_dropped(),
        0,
        "an old frame is not a reorder gap"
    );
    assert_eq!(
        registry.sessions[session_id].replay.len(),
        3,
        "the contiguous ring must survive a duplicate commit"
    );
    assert_eq!(
        registry
            .replay_after(session_id, 1, connection)
            .map(|frames| frames.len()),
        Some(2)
    );

    // A stalled allocation cursor below the watermark is reclaimed to the
    // watermark, so the next begin still produces published+1.
    registry.sessions.get_mut(session_id).expect("session").seq = 2;
    let duplicate = PendingFrame {
        device_id: "device".to_owned(),
        session_id: session_id.to_owned(),
        epoch: connection,
        seq: 2,
        payload: status_frame("duplicate-again"),
    };
    let duplicate_line: Arc<str> = Arc::from(duplicate.payload.to_string());
    assert_eq!(registry.commit_frame(duplicate, duplicate_line), None);
    assert_eq!(registry.sessions[session_id].seq, 3);

    let four = registry
        .begin_frame("device", session_id, status_frame("four"), connection)
        .expect("begin after a duplicate commit");
    assert_eq!(four.seq, 4);
    let four_line: Arc<str> = Arc::from(four.payload.to_string());
    assert_eq!(registry.commit_frame(four, four_line), Some(1));
    assert_eq!(registry.sessions[session_id].published_seq, 4);
    let delivered = client_rx.recv().await.expect("frame four");
    assert!(delivered.contains("\"seq\":4"), "{delivered}");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "the duplicate must never reach a subscriber"
    );
}

/// A reconnect starts a new frame generation at registration time, not at
/// the first frame: old cursors gap and the previous cached status/replay are
/// invisible to a fresh select during the reconnect window.
#[tokio::test]
async fn reconnect_clears_the_previous_generation_before_the_first_frame() {
    let mut registry = Registry::new();
    let old = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    registry.broadcast_frame_sequenced("device", session_id, status_frame("old"), old);
    let cached: Arc<str> = Arc::from("{\"channel\":\"server\",\"event\":\"status\"}");
    registry.cache_status_line(session_id, &cached);
    assert_eq!(registry.sessions[session_id].cached_status_epoch, Some(old));

    let new = open_agent_connection(&mut registry, "device");
    assert_ne!(old, new);
    let session = &registry.sessions[session_id];
    assert_eq!(session.epoch, new);
    assert_eq!(session.seq, 0);
    assert_eq!(session.published_seq, 0);
    assert!(session.replay.is_empty());
    assert!(session.cached_status.is_none());
    assert_eq!(session.cached_status_epoch, None);
    assert_eq!(session.cache_size, 0);
    assert_eq!(
        registry.replay_after(session_id, 1, old),
        None,
        "an old-generation cursor must resync"
    );

    let first = registry
        .begin_frame("device", session_id, status_frame("new"), new)
        .expect("new generation frame");
    assert_eq!(first.seq, 1);
}

/// A frame begun while its connection was live can only commit while that
/// connection is still current; a reconnect invalidates it without touching
/// the new connection's epoch, cursor or replay ring.
#[tokio::test]
async fn begun_frame_from_replaced_connection_is_dropped_at_commit() {
    let mut registry = Registry::new();
    let stale_connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    let in_flight = registry
        .begin_frame(
            "device",
            session_id,
            status_frame("stale"),
            stale_connection,
        )
        .expect("begin while the connection is current");
    assert_eq!(in_flight.seq, 1);

    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    let live_connection = registry
        .register_device(
            "user",
            &hello("device", vec![descriptor("session")]),
            tx,
            Some(_close),
        )
        .1;
    assert_ne!(stale_connection, live_connection);

    let line: Arc<str> = Arc::from(in_flight.payload.to_string());
    assert_eq!(
        registry.commit_frame(in_flight, line),
        None,
        "a replaced connection must not publish"
    );
    let session = &registry.sessions[session_id];
    assert_eq!(
        session.epoch, live_connection,
        "the reconnect starts its generation at registration"
    );
    assert_eq!(
        session.seq, 0,
        "the stale begin must not leave a reservation"
    );
    assert_eq!(session.published_seq, 0);
    assert_eq!(session.in_flight, None);
    assert!(session.replay.is_empty());

    // The live connection starts a fresh generation normally.
    assert_eq!(
        registry.broadcast_frame_sequenced(
            "device",
            session_id,
            status_frame("live"),
            live_connection,
        ),
        0
    );
    let session = &registry.sessions[session_id];
    assert_eq!(session.epoch, live_connection);
    assert_eq!(session.seq, 1);
    assert_eq!(session.published_seq, 1);
    assert_eq!(session.replay.len(), 1);
}

/// Drive one `session-select` attach with recognizable control lines, so the
/// queue order assertions below read as the wire order.
fn attach(
    registry: &mut Registry,
    client: ClientId,
    session_id: &str,
    previous: Option<&str>,
    cursor: Option<(u64, u64)>,
    max_clients: usize,
) -> Result<AttachOutcome, AttachRejection> {
    registry.attach_subscriber(AttachRequest {
        client_id: client,
        session_id,
        previous_session: previous,
        max_clients_per_session: max_clients,
        cursor,
        selected_ack: Arc::from(r#"{"channel":"sessions","event":"selected"}"#),
        gap_notice: Arc::from(
            r#"{"channel":"server","event":"error","data":{"code":"resume-gap"}}"#,
        ),
    })
}

/// Drain everything currently queued. The sender stays alive, so an empty
/// queue shows up as a timeout rather than a closed channel.
async fn drain(rx: &mut pir_phone_server::outbound::OutboundReceiver) -> Vec<String> {
    let mut lines = Vec::new();
    while let Ok(Some(line)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await
    {
        lines.push(line.to_string());
    }
    lines
}

fn seq_of(line: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value["seq"].as_u64()
}

async fn assert_empty_queue(rx: &mut pir_phone_server::outbound::OutboundReceiver, context: &str) {
    let pending = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await;
    assert!(pending.is_err(), "{context}: queue must hold nothing else");
}

/// The attach is one atomic registry write: the ack is queued before any
/// replayed frame, the replay follows in ascending `seq` order, and a cached
/// status without its own `(epoch, seq)` is skipped because the replayed
/// status frames already supersede it.
#[tokio::test]
async fn attach_queues_ack_before_replay_in_seq_order() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two", "three"] {
        registry.broadcast_frame_sequenced("device", session_id, status_frame(label), connection);
    }
    registry.cache_status_line(
        session_id,
        &Arc::from(
            r#"{"channel":"server","event":"status","data":{"sessionName":"stale-cached"}}"#,
        ),
    );

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    let outcome = attach(
        &mut registry,
        client,
        session_id,
        None,
        Some((1, connection)),
        4,
    )
    .expect("attach");
    assert_eq!(outcome.local_id, "session");
    assert_eq!(outcome.device_id, "device");
    assert_eq!(outcome.replayed, 2);
    assert!(!outcome.gap);
    assert!(!outcome.evicted);

    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 3, "ack + replay #2,#3: {lines:?}");
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert_eq!(
        lines
            .iter()
            .filter_map(|line| seq_of(line))
            .collect::<Vec<_>>(),
        vec![2, 3],
        "replay is ascending and contiguous: {lines:?}"
    );
    assert!(
        lines.iter().all(|line| !line.contains("stale-cached")),
        "a cached status is skipped when a replay supersedes it: {lines:?}"
    );
}

/// A fresh select has no replay, so the cached status is the freshest status
/// the client can get: ack, cached status, then live frames.
#[tokio::test]
async fn attach_without_cursor_queues_ack_then_cached_then_live() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    registry.cache_status_line(
        session_id,
        &Arc::from(r#"{"channel":"server","event":"status","data":{"sessionName":"cached"}}"#),
    );

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    let outcome = attach(&mut registry, client, session_id, None, None, 4).expect("attach");
    assert_eq!(outcome.replayed, 0);
    assert!(!outcome.gap);

    assert_eq!(
        registry.broadcast_frame_sequenced("device", session_id, status_frame("live"), connection,),
        1
    );
    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert!(lines[1].contains("cached"), "{lines:?}");
    assert_eq!(seq_of(&lines[2]), Some(1), "{lines:?}");
}

/// The cached status is scoped to the agent epoch that published it: a new
/// epoch's first begin drops it (with its size/order bookkeeping), so a fresh
/// attach in the new generation is never sent the old status line.
#[tokio::test]
async fn cached_status_is_scoped_to_its_epoch() {
    let mut registry = Registry::new();
    let connection_a = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    registry.broadcast_frame_sequenced("device", session_id, status_frame("live-a"), connection_a);
    registry.cache_status_line(
        session_id,
        &Arc::from(r#"{"channel":"server","event":"status","data":{"sessionName":"cached-a"}}"#),
    );
    assert!(registry.cache_bytes() > 0);
    assert_eq!(registry.cached_sessions(), 1);

    // A reconnect installs a new agent connection; its first frame primes the
    // new epoch.
    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    let connection_b = registry
        .register_device(
            "user",
            &hello("device", vec![descriptor("session")]),
            tx,
            Some(_close),
        )
        .1;
    assert_ne!(connection_a, connection_b);
    let frame = registry
        .begin_frame("device", session_id, status_frame("live-b"), connection_b)
        .expect("begin in the new epoch");
    assert_eq!(frame.seq, 1, "the new epoch restarts the sequence");
    let session = &registry.sessions[session_id];
    assert_eq!(session.cached_status, None);
    assert_eq!(session.cached_status_epoch, None);
    assert_eq!(session.cache_size, 0);
    assert_eq!(registry.cache_bytes(), 0);
    assert_eq!(registry.cached_sessions(), 0);
    let line: Arc<str> = Arc::from(frame.payload.to_string());
    assert_eq!(registry.commit_frame(frame, line), Some(0));

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    let outcome = attach(&mut registry, client, session_id, None, None, 4).expect("attach");
    assert_eq!(outcome.replayed, 0);
    assert!(!outcome.gap);
    let lines = drain(&mut client_rx).await;
    assert_eq!(
        lines.len(),
        1,
        "a fresh select gets the ack only, no stale cached status: {lines:?}"
    );
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert!(
        lines.iter().all(|line| !line.contains("cached-a")),
        "{lines:?}"
    );
}

/// A payload that is not a JSON object cannot carry the stamped `seq`/`epoch`;
/// begin drops it without allocating a number, advancing the published cursor
/// or touching the ring.
#[tokio::test]
async fn non_object_payload_is_dropped_without_sequencing() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    registry.broadcast_frame_sequenced("device", session_id, status_frame("one"), connection);
    assert_eq!(registry.sessions[session_id].published_seq, 1);

    for payload in [
        serde_json::json!(7),
        serde_json::json!([1, 2, 3]),
        serde_json::json!("not-an-object"),
        serde_json::Value::Null,
    ] {
        assert!(
            registry
                .begin_frame("device", session_id, payload, connection)
                .is_none(),
            "non-object payloads must be dropped"
        );
    }
    let session = &registry.sessions[session_id];
    assert_eq!(session.seq, 1);
    assert_eq!(session.published_seq, 1);
    assert_eq!(session.in_flight, None);
    assert_eq!(session.replay.len(), 1);

    let frame = registry
        .begin_frame("device", session_id, status_frame("two"), connection)
        .expect("an object payload still sequences");
    assert_eq!(frame.seq, 2);
}

/// A connection can only sequence and publish frames for sessions owned by
/// its own device: device-a's connection is refused `device-b:session` on
/// both begin and commit, leaving that session untouched.
#[tokio::test]
async fn other_devices_cannot_sequence_a_session() {
    let mut registry = Registry::new();
    let connection_a = open_agent_connection(&mut registry, "device-a");
    let connection_b = open_agent_connection(&mut registry, "device-b");
    let session_b = "device-b:session";

    assert!(
        registry
            .begin_frame("device-a", session_b, status_frame("cross"), connection_a)
            .is_none(),
        "device-a must not begin device-b's session"
    );
    let session = &registry.sessions[session_b];
    assert_eq!(
        (session.epoch, session.seq, session.published_seq),
        (connection_b, 0, 0)
    );
    assert!(session.replay.is_empty());
    assert_eq!(session.in_flight, None);

    let stray = PendingFrame {
        device_id: "device-a".to_owned(),
        session_id: session_b.to_owned(),
        epoch: connection_a,
        seq: 1,
        payload: status_frame("stray"),
    };
    let stray_line: Arc<str> = Arc::from(stray.payload.to_string());
    assert_eq!(
        registry.commit_frame(stray, stray_line),
        None,
        "a commit for another device's session must be dropped"
    );
    assert_eq!(registry.sessions[session_b].published_seq, 0);

    // The owning device still sequences normally.
    let frame = registry
        .begin_frame("device-b", session_b, status_frame("owned"), connection_b)
        .expect("the owner begins");
    assert_eq!(frame.seq, 1);
    let line: Arc<str> = Arc::from(frame.payload.to_string());
    assert_eq!(registry.commit_frame(frame, line), Some(0));
    assert_eq!(registry.sessions[session_b].published_seq, 1);
}

/// Every unusable cursor (epoch mismatch, cursor ahead of the published
/// sequence, ring overflow) is a `resume-gap`: ack, gap notice, no replay.
#[tokio::test]
async fn attach_reports_gap_for_every_unusable_cursor() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two"] {
        registry.broadcast_frame_sequenced("device", session_id, status_frame(label), connection);
    }
    assert_eq!(
        registry.replay_since(session_id, 0, connection + 1000),
        Err(ReplayGap::Cursor),
        "an epoch mismatch is a gap"
    );
    assert_eq!(
        registry.replay_since(session_id, 3, connection),
        Err(ReplayGap::Cursor),
        "a cursor past the published sequence is a gap"
    );

    for (label, cursor) in [
        ("epoch", (0, connection + 1000)),
        ("ahead", (3, connection)),
    ] {
        let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
        let client = registry.alloc_client("user", client_tx);
        let outcome = attach(&mut registry, client, session_id, None, Some(cursor), 4)
            .expect("attach with an unusable cursor still selects");
        assert!(outcome.gap, "{label}: gap must be reported");
        assert_eq!(outcome.replayed, 0, "{label}: nothing replays");
        assert!(!outcome.evicted);
        let lines = drain(&mut client_rx).await;
        assert_eq!(lines.len(), 2, "{label}: ack + gap only: {lines:?}");
        assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
        assert!(lines[1].contains("resume-gap"), "{lines:?}");
        registry.remove_client(client);
    }

    // Ring overflow: the cursor predates the oldest retained frame.
    let mut overflow = Registry::new();
    let connection = open_agent_connection(&mut overflow, "device");
    for index in 0..300 {
        overflow.broadcast_frame_sequenced(
            "device",
            session_id,
            status_frame(&format!("f-{index}")),
            connection,
        );
    }
    let oldest = overflow.sessions[session_id]
        .replay
        .front()
        .map(|(seq, _)| *seq)
        .expect("ring keeps recent frames");
    assert!(oldest > 1, "the ring dropped the early frames");
    assert_eq!(
        overflow.replay_since(session_id, 0, connection),
        Err(ReplayGap::Cursor),
        "a cursor before the ring start is a gap"
    );
    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = overflow.alloc_client("user", client_tx);
    let outcome = attach(
        &mut overflow,
        client,
        session_id,
        None,
        Some((0, connection)),
        4,
    )
    .expect("attach");
    assert!(outcome.gap);
    assert_eq!(outcome.replayed, 0);
    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 2, "ack + gap only: {lines:?}");
    assert!(lines[1].contains("resume-gap"), "{lines:?}");
}

/// A replay that cannot fit the client's bounded queue is downgraded to a
/// resume-gap: the ack and gap notice still fit, the client stays subscribed
/// and is not closed, and live frames keep flowing once it drains them.
#[tokio::test]
async fn attach_replay_larger_than_queue_budget_degrades_to_gap() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for index in 0..10 {
        registry.broadcast_frame_sequenced(
            "device",
            session_id,
            status_frame(&format!("ring-{index}")),
            connection,
        );
    }
    assert_eq!(registry.sessions[session_id].published_seq, 10);

    // Room for the ack and the gap notice, but not for the ten-frame ring.
    let (client_tx, mut client_rx) = outbound_channel(4, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    let (close_tx, mut close_rx) = tokio::sync::oneshot::channel();
    registry.set_client_close(client, close_tx);

    let outcome = attach(
        &mut registry,
        client,
        session_id,
        None,
        Some((0, connection)),
        4,
    )
    .expect("attach");
    assert!(outcome.gap, "the replay cannot fit the queue");
    assert_eq!(
        outcome.gap_reason,
        Some(ReplayGap::QueueBudget),
        "the cursor itself was servable"
    );
    assert_eq!(outcome.replayed, 0);
    assert!(
        !outcome.evicted,
        "a queue too small for the replay must not evict the client"
    );

    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 2, "ack + gap only: {lines:?}");
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert!(lines[1].contains("resume-gap"), "{lines:?}");

    assert!(
        registry.sessions[session_id]
            .subscribers
            .contains_key(&client),
        "the subscription survives the budget downgrade"
    );
    assert_eq!(registry.subscriber_count(), 1);
    assert_eq!(registry.slow_client_evictions(), 0);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut close_rx)
            .await
            .is_err(),
        "the retained client must not be closed"
    );

    // The client is still on the live stream once its queue drains.
    assert_eq!(
        registry.broadcast_frame_sequenced("device", session_id, status_frame("live"), connection),
        1
    );
    let delivered = client_rx
        .recv()
        .await
        .expect("live frame after the downgrade");
    assert_eq!(seq_of(&delivered), Some(11), "{delivered}");
}

/// The pre-check covers the byte budget as well as slot count: a replay that
/// fits in slots but not in bytes still downgrades to a gap instead of
/// evicting the client partway through.
#[tokio::test]
async fn attach_replay_over_byte_budget_degrades_to_gap() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for index in 0..10 {
        registry.broadcast_frame_sequenced(
            "device",
            session_id,
            status_frame(&format!("byte-ring-{index}")),
            connection,
        );
    }

    // Plenty of line slots, but only ~500 bytes: the ack + gap notice fit,
    // the ten replayed status frames do not.
    let (client_tx, mut client_rx) = outbound_channel(64, 500);
    let client = registry.alloc_client("user", client_tx);

    let outcome = attach(
        &mut registry,
        client,
        session_id,
        None,
        Some((0, connection)),
        4,
    )
    .expect("attach");
    assert!(outcome.gap);
    assert_eq!(outcome.gap_reason, Some(ReplayGap::QueueBudget));
    assert!(!outcome.evicted, "a full byte budget must not evict");
    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 2, "ack + gap only: {lines:?}");
    assert!(lines[1].contains("resume-gap"), "{lines:?}");
    assert!(registry.sessions[session_id]
        .subscribers
        .contains_key(&client));
}

/// A caught-up cursor (`afterSeq == publishedSeq`) has an empty replay, so the
/// cached status is served right after the ack instead of waiting for the next
/// live status frame.
#[tokio::test]
async fn attach_caught_up_cursor_queues_cached_status_after_ack() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    for label in ["one", "two"] {
        registry.broadcast_frame_sequenced("device", session_id, status_frame(label), connection);
    }
    registry.cache_status_line(
        session_id,
        &Arc::from(
            r#"{"channel":"server","event":"status","data":{"sessionName":"cached-caught-up"}}"#,
        ),
    );
    let published = registry.sessions[session_id].published_seq;
    assert_eq!(published, 2);

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    let outcome = attach(
        &mut registry,
        client,
        session_id,
        None,
        Some((published, connection)),
        4,
    )
    .expect("attach");
    assert_eq!(outcome.replayed, 0);
    assert!(!outcome.gap);
    assert_eq!(outcome.gap_reason, None);
    assert!(!outcome.evicted);

    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 2, "ack + cached only: {lines:?}");
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert!(
        lines[1].contains("cached-caught-up"),
        "a caught-up cursor gets the cached status: {lines:?}"
    );
}

/// The cached status keeps its old place when the cursor is unusable: ack,
/// gap notice, cached status, and no replay frames.
#[tokio::test]
async fn attach_resume_gap_queues_gap_then_cached_status() {
    let mut registry = Registry::new();
    let connection = open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    registry.broadcast_frame_sequenced("device", session_id, status_frame("live"), connection);
    registry.cache_status_line(
        session_id,
        &Arc::from(
            r#"{"channel":"server","event":"status","data":{"sessionName":"cached-after-gap"}}"#,
        ),
    );

    let (client_tx, mut client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);
    // An epoch mismatch makes the cursor unusable without a budget problem.
    let outcome = attach(
        &mut registry,
        client,
        session_id,
        None,
        Some((0, connection + 1000)),
        4,
    )
    .expect("attach");
    assert!(outcome.gap);
    assert_eq!(outcome.gap_reason, Some(ReplayGap::Cursor));
    assert_eq!(outcome.replayed, 0);
    assert!(!outcome.evicted);

    let lines = drain(&mut client_rx).await;
    assert_eq!(lines.len(), 3, "ack + gap + cached: {lines:?}");
    assert!(lines[0].contains("\"event\":\"selected\""), "{lines:?}");
    assert!(lines[1].contains("resume-gap"), "{lines:?}");
    assert!(lines[2].contains("cached-after-gap"), "{lines:?}");
}

/// Selecting another session swaps the subscription: the new session holds the
/// client, the old one does not, and the subscriber counter moves once. A
/// reselect of the current session must not unsubscribe it.
#[test]
fn attach_switching_sessions_drops_the_previous_subscription() {
    let mut registry = Registry::new();
    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    registry.register_device(
        "user",
        &hello("device", vec![descriptor("a"), descriptor("b")]),
        tx,
        Some(_close),
    );
    let (client_tx, _client_rx) = outbound_channel(8, 64 * 1024);
    let client = registry.alloc_client("user", client_tx);

    attach(&mut registry, client, "device:a", None, None, 4).expect("select a");
    assert!(registry.sessions["device:a"]
        .subscribers
        .contains_key(&client));
    assert_eq!(registry.subscriber_count(), 1);

    attach(&mut registry, client, "device:b", Some("device:a"), None, 4).expect("select b");
    assert!(!registry.sessions["device:a"]
        .subscribers
        .contains_key(&client));
    assert!(registry.sessions["device:b"]
        .subscribers
        .contains_key(&client));
    assert_eq!(registry.subscriber_count(), 1);

    attach(&mut registry, client, "device:b", Some("device:b"), None, 4)
        .expect("reselect the current session");
    assert!(registry.sessions["device:b"]
        .subscribers
        .contains_key(&client));
    assert_eq!(registry.subscriber_count(), 1);
}

/// The per-session quota rejects the attach without touching anything: the
/// rejected client keeps its previous subscription and the target session's
/// subscriber set and counter are unchanged.
#[test]
fn attach_quota_rejection_keeps_the_previous_subscription() {
    let mut registry = Registry::new();
    let (tx, _rx) = outbound_channel(4, 1024);
    let (_close, _close_rx) = tokio::sync::oneshot::channel();
    registry.register_device(
        "user",
        &hello("device", vec![descriptor("a"), descriptor("b")]),
        tx,
        Some(_close),
    );
    let (first_tx, _first_rx) = outbound_channel(8, 64 * 1024);
    let first = registry.alloc_client("user", first_tx);
    attach(&mut registry, first, "device:a", None, None, 1).expect("first subscriber");

    let (second_tx, _second_rx) = outbound_channel(8, 64 * 1024);
    let second = registry.alloc_client("user", second_tx);
    attach(&mut registry, second, "device:b", None, None, 1).expect("select b first");
    assert_eq!(registry.subscriber_count(), 2);

    let rejected = attach(&mut registry, second, "device:a", Some("device:b"), None, 1);
    assert_eq!(rejected.unwrap_err(), AttachRejection::ClientLimit);
    assert!(
        registry.sessions["device:b"]
            .subscribers
            .contains_key(&second),
        "the rejected client keeps its previous selection"
    );
    assert_eq!(
        registry.sessions["device:a"].subscribers.len(),
        1,
        "the quota-full session is unchanged"
    );
    assert!(!registry.sessions["device:a"]
        .subscribers
        .contains_key(&second));
    assert_eq!(registry.subscriber_count(), 2);

    // An offline target is rejected the same way, leaving the selection alone.
    registry.upsert_session("user", "device", &descriptor("a"), false);
    assert_eq!(
        attach(&mut registry, second, "device:a", Some("device:b"), None, 4,).unwrap_err(),
        AttachRejection::NotOnline
    );
    assert!(registry.sessions["device:b"]
        .subscribers
        .contains_key(&second));
    assert_eq!(registry.subscriber_count(), 2);
}

/// A queue that rejects the ack evicts the client exactly once: detached from
/// the session, counted down once, and its close signal fired.
#[tokio::test]
async fn attach_ack_rejected_by_full_queue_evicts_the_client() {
    let mut registry = Registry::new();
    open_agent_connection(&mut registry, "device");
    let session_id = "device:session";
    let (client_tx, mut client_rx) = outbound_channel(1, 64 * 1024);
    let client = registry.alloc_client("user", client_tx.clone());
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    registry.set_client_close(client, close_tx);
    client_tx
        .try_send(Arc::from("filler"))
        .expect("queue holds one line");

    let outcome = attach(&mut registry, client, session_id, None, None, 4).expect("attach");
    assert!(outcome.evicted, "the ack was rejected");
    assert_eq!(outcome.replayed, 0);
    assert!(!outcome.gap);
    close_rx.await.expect("evicted client is closed");
    assert!(
        registry.sessions[session_id].subscribers.is_empty(),
        "the evicted client is unsubscribed"
    );
    assert_eq!(registry.subscriber_count(), 0, "counted down exactly once");
    assert_eq!(registry.slow_client_evictions(), 1);

    // Nothing was queued behind the filler.
    assert_eq!(client_rx.recv().await.as_deref(), Some("filler"));
    assert_empty_queue(&mut client_rx, "evicted client").await;
}
