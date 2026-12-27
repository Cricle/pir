//! Phone builtin unit tests moved out of `src/plugins/builtin/phone/**`
//! inline `#[cfg(test)]` modules:
//!
//! - `src/plugins/builtin/phone/session.rs` → `pending_ui_tests`: the
//!   bridge's pending-dialog accounting across parent and pool-child dialogs
//!   (tokio test). Everything it touches (`SessionBridge::start`,
//!   `BridgeConfig`, `FnHostCommands`, `subscribe`, `pending_ui_request`,
//!   `handle_client_line`) is public.
//! - `src/plugins/builtin/phone/remote.rs` `tests` → the relay `resync` line
//!   synthesis (`resync_client_lines`, a `#[doc(hidden)] pub` seam now; the
//!   only production caller is the WS client task loop).
//! - `src/plugins/builtin/phone/mod.rs` `tree_bridge_tests` → the child
//!   `get_tree` → phone rows bridge (`child_tree_to_phone_tree`) and the
//!   `PI_PHONE_CUSTOM_EVENTS` parse (`parse_custom_events`), both
//!   `#[doc(hidden)] pub` seams.
#![cfg(feature = "phone")]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use pir::plugins::builtin::phone::session::{
    BridgeConfig, FnHostCommands, ForwardedCommand, HostCommands, HostReply, SessionBridge,
};

// ---------------------------------------------------------------------------
// src/plugins/builtin/phone/session.rs — pending_ui_tests
// ---------------------------------------------------------------------------

fn test_bridge() -> (SessionBridge, tokio::sync::mpsc::Sender<Value>) {
    let host: Arc<dyn HostCommands> =
        Arc::new(FnHostCommands(|_command: ForwardedCommand| async {
            Ok(HostReply::default())
        }));
    SessionBridge::start(BridgeConfig::default(), host)
}

async fn wait_for<P: Fn() -> bool>(predicate: P, label: &str) {
    for _ in 0..200 {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for {label}");
}

#[tokio::test]
async fn pending_ui_request_tracks_dialog_events_and_responses() {
    let (bridge, host_tx) = test_bridge();
    let subscriber = bridge.subscribe().expect("subscribe");
    assert!(!bridge.pending_ui_request("parent-session"));

    host_tx
        .send(json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "confirm",
            "title": "Continue?",
        }))
        .await
        .expect("send parent dialog");
    wait_for(
        || bridge.pending_ui_request("parent-session"),
        "parent dialog",
    )
    .await;
    assert!(!bridge.pending_ui_request("active-session-1"));

    // Notification-only methods do not block the agent.
    host_tx
        .send(json!({
            "type": "extension_ui_request",
            "id": "ui-2",
            "method": "notify",
            "message": "hi",
        }))
        .await
        .expect("send notify");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(bridge.pending_ui_request("parent-session"));

    // Pool child dialogs arrive wrapped with their worker id.
    host_tx
        .send(json!({
            "channel": "rpc",
            "sessionWorkerId": "active-session-1",
            "payload": {
                "type": "extension_ui_request",
                "id": "ui-3",
                "method": "select",
            },
        }))
        .await
        .expect("send child dialog");
    wait_for(
        || bridge.pending_ui_request("active-session-1"),
        "child dialog",
    )
    .await;

    let handled = bridge
        .handle_client_line(
            subscriber.id(),
            "{\"kind\":\"rpc\",\"command\":{\"type\":\"extension_ui_response\",\"id\":\"ui-1\",\"confirmed\":false}}",
        )
        .await;
    assert!(handled);
    assert!(!bridge.pending_ui_request("parent-session"));
    assert!(bridge.pending_ui_request("active-session-1"));

    // Answering a child dialog targets the client's selected worker.
    let handled = bridge
        .handle_client_line(
            subscriber.id(),
            "{\"kind\":\"session-select\",\"sessionId\":\"active-session-1\"}",
        )
        .await;
    assert!(handled);
    let handled = bridge
        .handle_client_line(
            subscriber.id(),
            "{\"kind\":\"rpc\",\"command\":{\"type\":\"extension_ui_response\",\"id\":\"ui-3\",\"value\":\"yes\"}}",
        )
        .await;
    assert!(handled);
    assert!(!bridge.pending_ui_request("active-session-1"));
}

// ---------------------------------------------------------------------------
// src/plugins/builtin/phone/remote.rs — tests
// ---------------------------------------------------------------------------

fn parse_client_line(line: &str) -> Value {
    serde_json::from_str(line).expect("client line is JSON")
}

#[test]
fn resync_parent_session_only_refreshes() {
    use pir::plugins::builtin::phone::remote::resync_client_lines;

    let lines = resync_client_lines(Some("parent-session"));
    assert_eq!(lines.len(), 1, "parent resync must not synthesize a select");
    assert_eq!(parse_client_line(&lines[0])["kind"], "refresh");
}

#[test]
fn resync_pool_session_selects_then_refreshes() {
    use pir::plugins::builtin::phone::remote::resync_client_lines;

    let lines = resync_client_lines(Some("active-session-3"));
    assert_eq!(lines.len(), 2);
    let select = parse_client_line(&lines[0]);
    assert_eq!(select["kind"], "session-select");
    assert_eq!(select["sessionId"], "active-session-3");
    assert_eq!(parse_client_line(&lines[1])["kind"], "refresh");
}

#[test]
fn resync_pool_lookalike_id_still_selects() {
    use pir::plugins::builtin::phone::remote::resync_client_lines;

    let lines = resync_client_lines(Some("parent-session-2"));
    assert_eq!(lines.len(), 2);
    assert_eq!(
        parse_client_line(&lines[0])["sessionId"],
        "parent-session-2"
    );
}

#[test]
fn resync_without_session_id_only_refreshes() {
    use pir::plugins::builtin::phone::remote::resync_client_lines;

    let lines = resync_client_lines(None);
    assert_eq!(lines, vec!["{\"kind\":\"refresh\"}".to_owned()]);
}

// ---------------------------------------------------------------------------
// src/plugins/builtin/phone/mod.rs — tree_bridge_tests
// ---------------------------------------------------------------------------

/// The child RPC answers a nested forest (`get_tree`); the phone client
/// consumes flat rows. Cover ids, parents, depths, kinds, previews and the
/// leaf path in one tree.
#[test]
fn child_tree_is_flattened_into_phone_rows() {
    use pir::plugins::builtin::phone::child_tree_to_phone_tree;

    let data = json!({
        "tree": [{
            "id": "u1",
            "entry": {
                "type": "message",
                "id": "u1",
                "timestamp": "2026-11-09T19:00:00.000Z",
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": "hello\nworld" }]
                }
            },
            "label": null,
            "children": [{
                "id": "a1",
                "entry": {
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-11-09T19:00:01.000Z",
                    "message": {
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "hi\nthere" }]
                    }
                },
                "label": "reply",
                "children": []
            }]
        }],
        "leafId": "a1"
    });
    let tree = child_tree_to_phone_tree(&data, Some("s.jsonl".to_owned()));
    assert_eq!(tree["sessionFile"], "s.jsonl");
    assert_eq!(tree["currentLeafId"], "a1");
    assert_eq!(tree["currentPathIds"], json!(["u1", "a1"]));
    let nodes = tree["nodes"].as_array().expect("nodes");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["id"], "u1");
    assert_eq!(nodes[0]["type"], "user_message");
    assert_eq!(nodes[0]["parentId"], Value::Null);
    assert_eq!(nodes[0]["summary"]["preview"], "hello world");
    assert_eq!(nodes[0]["summary"]["role"], "user");
    assert!(nodes[0]["timestamp"].as_u64().unwrap() > 0);
    assert_eq!(nodes[1]["id"], "a1");
    assert_eq!(nodes[1]["parentId"], "u1");
    assert_eq!(nodes[1]["depth"], 1);
    assert_eq!(nodes[1]["type"], "assistant_message");
    assert_eq!(nodes[1]["label"], "reply");
    assert_eq!(nodes[1]["summary"]["preview"], "hi there");
    assert_eq!(nodes[1]["summary"]["role"], "assistant");
}

#[test]
fn empty_child_tree_keeps_the_phone_envelope() {
    use pir::plugins::builtin::phone::child_tree_to_phone_tree;

    let tree = child_tree_to_phone_tree(&json!({ "tree": [], "leafId": null }), None);
    assert_eq!(tree["sessionFile"], Value::Null);
    assert_eq!(tree["currentLeafId"], Value::Null);
    assert_eq!(tree["currentPathIds"], json!([]));
    assert_eq!(tree["nodes"], json!([]));
}

#[test]
fn custom_events_are_filtered_deduped_and_order_stable() {
    use pir::plugins::builtin::phone::parse_custom_events;

    assert_eq!(parse_custom_events(""), Vec::<String>::new());
    assert_eq!(
        parse_custom_events(
            "phone.custom.b, phone.custom.a,phone.custom.b,not-custom,phone.custom.a"
        ),
        vec!["phone.custom.b".to_owned(), "phone.custom.a".to_owned()],
        "unsupported names are dropped, duplicates keep their first position"
    );
}

// ---------------------------------------------------------------------------
// workspace confinement (C1)
// ---------------------------------------------------------------------------

static WORKSPACE_TEST_COUNTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Temp-dir helper (the root test target has no `tempfile` dev-dependency).
struct TempWorkspace(std::path::PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-workspace-{label}-{}-{}",
            std::process::id(),
            WORKSPACE_TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn dir(&self, relative: &str) -> std::path::PathBuf {
        let path = self.0.join(relative);
        std::fs::create_dir_all(&path).expect("create temp subdir");
        path
    }

    fn file(&self, relative: &str) -> std::path::PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create temp parent");
        }
        std::fs::write(&path, "{}\n").expect("write temp file");
        path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn browse_is_confined_to_the_advertised_workspace() {
    use pir::plugins::builtin::phone::session::{browse_dirs_confined_json, resolve_within_roots};

    let temp = TempWorkspace::new("browse");
    let root = std::fs::canonicalize(temp.dir("workspace")).expect("canonical root");
    let outside = std::fs::canonicalize(temp.dir("outside")).expect("canonical outside");
    std::fs::create_dir_all(root.join("child")).expect("create child");
    let roots = std::slice::from_ref(&root);

    let inside = browse_dirs_confined_json(roots, &root);
    assert!(inside["error"].is_null(), "workspace browse must succeed");
    let root_text = root.to_string_lossy();
    assert_eq!(
        inside["path"].as_str(),
        Some(root_text.strip_prefix(r"\\?\").unwrap_or(&root_text))
    );
    assert_eq!(
        inside["dirs"]
            .as_array()
            .expect("dirs")
            .iter()
            .map(|dir| dir["name"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["child"]
    );
    assert_eq!(
        inside["parent"],
        Value::Null,
        "the advertised workspace is the picker's upper boundary"
    );

    let rejected = browse_dirs_confined_json(roots, &outside);
    assert_eq!(rejected["dirs"], json!([]));
    assert_eq!(rejected["parent"], Value::Null);
    assert!(
        rejected["error"]
            .as_str()
            .is_some_and(|error| error.contains("outside the allowed workspaces")),
        "an outside directory must be refused: {rejected}"
    );

    assert!(resolve_within_roots(&outside, roots).is_none());
    assert!(
        resolve_within_roots(&root.join(".."), roots).is_none(),
        "`..` must be resolved before the boundary check"
    );
    assert!(
        resolve_within_roots(&root.join("child").join(".."), roots).is_some(),
        "`..` that stays inside the workspace is still allowed"
    );
}

#[test]
fn spawn_session_reference_is_confined_to_the_session_directory() {
    use pir::plugins::builtin::phone::validate_session_reference;

    let temp = TempWorkspace::new("session-ref");
    let sessions = temp.dir("agent/sessions");
    let project = temp.dir("agent/sessions/project");
    let inside = temp.file("agent/sessions/project/session.jsonl");
    let outside = temp.file("outside/session.jsonl");
    let spawn_cwd = std::fs::canonicalize(&project).expect("canonical project");

    assert!(
        validate_session_reference("abc-123", &sessions, &spawn_cwd).is_ok(),
        "a bare session id is resolved by the child inside its session store"
    );
    assert!(
        validate_session_reference("session.jsonl", &sessions, &spawn_cwd).is_ok(),
        "a relative path inside the session directory is allowed"
    );
    assert!(
        validate_session_reference(&inside.display().to_string(), &sessions, &spawn_cwd).is_ok(),
        "an absolute path inside the session directory is allowed"
    );

    let outside_error =
        validate_session_reference(&outside.display().to_string(), &sessions, &spawn_cwd)
            .expect_err("an outside session file must be refused");
    assert!(
        outside_error.contains("outside the session directory"),
        "unexpected error: {outside_error}"
    );
    let escape_error =
        validate_session_reference("../../../outside/session.jsonl", &sessions, &spawn_cwd)
            .expect_err("a `..` escape must be refused");
    assert!(
        escape_error.contains("outside the session directory"),
        "unexpected error: {escape_error}"
    );
}

/// Detached client commands are bounded per bridge: a client that floods long
/// host commands cannot spawn an unbounded task per line. A command over the
/// cap is answered with `client-error`, and the permits return once the
/// accepted commands settle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_client_commands_are_capped_per_bridge() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let seen = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let host: Arc<dyn HostCommands> = {
        let seen = Arc::clone(&seen);
        let completed = Arc::clone(&completed);
        let gate = Arc::clone(&gate);
        Arc::new(FnHostCommands(move |_command: ForwardedCommand| {
            let seen = Arc::clone(&seen);
            let completed = Arc::clone(&completed);
            let gate = Arc::clone(&gate);
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                let _permit = gate.acquire().await.expect("gate");
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(HostReply::default())
            }
        }))
    };
    let (bridge, _host_tx) = SessionBridge::start(
        BridgeConfig {
            max_inflight_commands: 2,
            ..BridgeConfig::default()
        },
        host,
    );
    let mut subscriber = bridge.subscribe().expect("subscribe");
    let line = r#"{"kind":"rpc","command":{"type":"get_session_stats","id":"cap"}}"#;

    assert!(bridge.handle_client_line_detached(subscriber.id(), line));
    assert!(bridge.handle_client_line_detached(subscriber.id(), line));
    wait_for(
        || seen.load(Ordering::SeqCst) == 2,
        "two commands in flight",
    )
    .await;
    assert_eq!(bridge.inflight_command_slots_for_tests(), 0);

    // The third line is refused without reaching the host.
    assert!(bridge.handle_client_line_detached(subscriber.id(), line));
    let error = subscriber.recv().await.expect("client-error frame");
    assert!(
        error.contains("too many commands in flight"),
        "unexpected frame: {error}"
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        2,
        "the capped line must not reach the host"
    );

    // Release the accepted commands; their permits return.
    gate.add_permits(2);
    wait_for(
        || completed.load(Ordering::SeqCst) == 2,
        "the accepted commands settle",
    )
    .await;
    wait_for(
        || bridge.inflight_command_slots_for_tests() == 2,
        "the permits return",
    )
    .await;

    // The bridge accepts commands again.
    assert!(bridge.handle_client_line_detached(subscriber.id(), line));
    wait_for(|| seen.load(Ordering::SeqCst) == 3, "a fourth command").await;
    gate.add_permits(1);
    wait_for(
        || completed.load(Ordering::SeqCst) == 3,
        "the fourth command settles",
    )
    .await;
    assert_eq!(bridge.inflight_command_slots_for_tests(), 2);
    bridge.close();
}

/// The parent host now windows its snapshot at the source (it no longer
/// serializes the whole transcript). The bridge must trust the declared
/// `totalMessageCount` instead of treating the already-windowed array length
/// as the history total — otherwise a 1000-message session would report
/// "60 messages, not truncated".
#[test]
fn a_prewindowed_snapshot_keeps_its_declared_total() {
    use pir::plugins::builtin::phone::session::{map_host_event, BridgeConfig, MappedEvent};

    let messages: Vec<Value> = (0..60)
        .map(|index| json!({ "role": "user", "content": format!("m{index}") }))
        .collect();
    let event = json!({
        "type": "snapshot",
        "messages": messages,
        "totalMessageCount": 1000,
        "historyTruncated": true,
    });
    match map_host_event(&event, &BridgeConfig::default()) {
        Some(MappedEvent::Snapshot { envelope, .. }) => {
            assert_eq!(
                envelope["messages"].as_array().map(Vec::len),
                Some(60),
                "a pre-windowed array is not sliced again: {envelope}"
            );
            assert_eq!(envelope["historyTruncated"], Value::Bool(true));
            assert_eq!(envelope["totalMessageCount"], json!(1000));
        }
        _ => panic!("expected a snapshot mapping"),
    }

    // A bridge window LARGER than the host's protocol window must not erase
    // the host's declaration: total 80 with 60 present is truncated even when
    // the bridge would accept 100 rows.
    let messages: Vec<Value> = (0..60)
        .map(|index| json!({ "role": "user", "content": format!("w{index}") }))
        .collect();
    let event = json!({
        "type": "snapshot",
        "messages": messages,
        "totalMessageCount": 80,
        "historyTruncated": true,
    });
    let config = BridgeConfig {
        snapshot_message_window: 100,
        ..BridgeConfig::default()
    };
    match map_host_event(&event, &config) {
        Some(MappedEvent::Snapshot { envelope, .. }) => {
            assert_eq!(
                envelope["messages"].as_array().map(Vec::len),
                Some(60),
                "the bridge window is larger, so nothing is sliced: {envelope}"
            );
            assert_eq!(
                envelope["historyTruncated"],
                Value::Bool(true),
                "{envelope}"
            );
            assert_eq!(envelope["totalMessageCount"], json!(80), "{envelope}");
        }
        _ => panic!("expected a snapshot mapping"),
    }

    // A legacy/child snapshot without a declared total keeps the old rule:
    // the array length IS the total and the last 60 are kept.
    let messages: Vec<Value> = (0..100)
        .map(|index| json!({ "role": "user", "content": format!("m{index}") }))
        .collect();
    let event = json!({ "type": "snapshot", "messages": messages });
    match map_host_event(&event, &BridgeConfig::default()) {
        Some(MappedEvent::Snapshot { envelope, .. }) => {
            let rows = envelope["messages"].as_array().expect("messages");
            assert_eq!(rows.len(), 60);
            assert_eq!(rows[0]["content"], json!("m40"));
            assert_eq!(envelope["totalMessageCount"], json!(100));
        }
        _ => panic!("expected a snapshot mapping"),
    }

    // A declared total at/below the window carries no truncation markers.
    let event = json!({
        "type": "snapshot",
        "messages": [{"role":"user","content":"only"}],
        "totalMessageCount": 1,
    });
    match map_host_event(&event, &BridgeConfig::default()) {
        Some(MappedEvent::Snapshot { envelope, .. }) => {
            assert!(envelope.get("historyTruncated").is_none(), "{envelope}");
            assert!(envelope.get("totalMessageCount").is_none(), "{envelope}");
        }
        _ => panic!("expected a snapshot mapping"),
    }
}
