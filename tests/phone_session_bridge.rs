//! Hermetic tests for the native pi-phone session bridge and pool.
//!
//! The pool tests re-enter the test binary as a mock `pir --mode rpc` child:
//! the `mock_rpc_child_entry` test below checks `PIR_PHONE_TEST_CHILD` and,
//! when set, speaks JSON lines on stdin/stdout. No real model, server, or
//! network is involved.
//!
//! Platform limit: the pool kills with `SIGKILL` on Unix and
//! `TerminateProcess` on Windows, neither of which a child can ignore, so a
//! portable "ignores the soft signal" mock is impossible. The escalation path
//! in `SessionHandle::shutdown` (abort the wedged supervisor after the kill
//! grace and emit `agent-exit`) is therefore covered structurally by the
//! existing stop tests rather than by an unkillable child.

#![cfg(feature = "phone")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use pir::plugins::builtin::phone::session::{
    BridgeConfig, BridgeSubscriber, CloseReason, ForwardedCommand, HostCommands, HostFuture,
    HostReply, PhoneCommand, PoolConfig, PoolError, SessionBridge, SessionPool,
};

#[derive(Default)]
struct RecordingHost {
    seen: Mutex<Vec<ForwardedCommand>>,
}

impl RecordingHost {
    fn commands(&self) -> Vec<PhoneCommand> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.command.clone())
            .collect()
    }
}

impl HostCommands for RecordingHost {
    fn dispatch(&self, command: ForwardedCommand) -> HostFuture {
        self.seen.lock().unwrap().push(command.clone());
        let data = match &command.command {
            PhoneCommand::Prompt { .. } => json!({ "accepted": true }),
            PhoneCommand::Abort => Value::Null,
            PhoneCommand::SetModel { .. } => json!({ "model": "mock" }),
            PhoneCommand::Compact { .. } => json!({ "started": true }),
            PhoneCommand::PhoneGetTree => json!({ "nodes": [] }),
            _ => Value::Null,
        };
        Box::pin(async move {
            if data.is_null() {
                Ok(HostReply::default())
            } else {
                Ok(HostReply::data(data))
            }
        })
    }
}

async fn recv_json(subscriber: &mut BridgeSubscriber) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(2), subscriber.recv())
        .await
        .expect("timed out waiting for a bridge line")
        .expect("subscriber was closed");
    serde_json::from_str(&line).expect("bridge line is not JSON")
}

fn unique_log_path(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "pir-phone-{tag}-{}-{nanos}.log",
        std::process::id()
    ))
}

fn spawn_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.is_empty()).count())
        .unwrap_or(0)
}

async fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn bridge_fans_out_and_drops_a_slow_subscriber() {
    let host: Arc<dyn HostCommands> = Arc::new(RecordingHost::default());
    let (bridge, host_tx) = SessionBridge::start(
        BridgeConfig {
            max_clients: 2,
            client_queue_capacity: 4,
            ..BridgeConfig::default()
        },
        host,
    );

    let mut fast = bridge.subscribe_with_capacity(16).expect("fast client");
    let mut slow = bridge.subscribe_with_capacity(1).expect("slow client");

    for _ in 0..8 {
        host_tx
            .send(json!({ "type": "agent_start" }))
            .await
            .expect("host feed");
    }

    for _ in 0..8 {
        let line = recv_json(&mut fast).await;
        assert_eq!(line["channel"], "rpc");
        assert_eq!(line["payload"]["type"], "agent_start");
    }

    // The slow client had room for exactly one line; the next one dropped it.
    assert!(slow.try_recv().is_some(), "first line was buffered");
    let closed = tokio::time::timeout(Duration::from_secs(2), slow.recv())
        .await
        .expect("slow client should be closed");
    assert!(closed.is_none());
    assert_eq!(slow.close_reason(), Some(CloseReason::SlowConsumer));
    assert_eq!(bridge.client_count(), 1);
    assert_eq!(bridge.stats().slow_clients_dropped, 1);
}

#[tokio::test]
async fn bridge_forwards_commands_and_replies_only_to_the_origin() {
    let host = Arc::new(RecordingHost::default());
    let (bridge, _host_tx) = SessionBridge::start(BridgeConfig::default(), host.clone());
    let mut client = bridge.subscribe().expect("client");
    let mut other = bridge.subscribe().expect("other client");

    let lines = [
        json!({
            "kind": "rpc",
            "command": {
                "type": "prompt",
                "message": "hello",
                "images": [],
                "streamingBehavior": "steer",
            },
        }),
        json!({ "kind": "rpc", "command": { "type": "abort" } }),
        json!({
            "kind": "rpc",
            "command": { "type": "set_model", "provider": "mock", "modelId": "mock-1" },
        }),
        json!({ "kind": "rpc", "command": { "type": "compact" } }),
        json!({ "kind": "rpc", "command": { "type": "phone_get_tree" } }),
    ];

    for line in &lines {
        assert!(
            bridge
                .handle_client_line(client.id(), &line.to_string())
                .await,
            "line was not accepted"
        );
    }

    for expected in ["prompt", "abort", "set_model", "compact", "phone_get_tree"] {
        let envelope = recv_json(&mut client).await;
        assert_eq!(envelope["channel"], "rpc");
        assert_eq!(envelope["payload"]["type"], "response");
        assert_eq!(envelope["payload"]["command"], expected);
        assert_eq!(envelope["payload"]["success"], true);
    }

    let commands = host.commands();
    assert!(matches!(
        &commands[0],
        PhoneCommand::Prompt {
            message,
            streaming_behavior: Some(behavior),
            ..
        } if message == "hello" && behavior == "steer"
    ));
    assert_eq!(commands[1], PhoneCommand::Abort);
    assert!(matches!(
        &commands[2],
        PhoneCommand::SetModel { provider, model_id }
            if provider == "mock" && model_id == "mock-1"
    ));
    assert!(matches!(&commands[3], PhoneCommand::Compact { .. }));
    assert_eq!(commands[4], PhoneCommand::PhoneGetTree);

    // Responses are not broadcast.
    assert!(other.try_recv().is_none());

    // Invalid JSON and unsupported shapes become client-error frames.
    assert!(bridge.handle_client_line(client.id(), "{not json").await);
    let error = recv_json(&mut client).await;
    assert_eq!(error["channel"], "server");
    assert_eq!(error["event"], "client-error");
    assert!(error["data"]["message"].as_str().unwrap().contains("JSON"));
}
/// The relay read loop uses `handle_client_line_detached`: the synchronous
/// half (parse, `session-select` binding) runs inline, the host dispatch runs
/// on a spawned task, so a long command (one waiting on a dialog) cannot
/// block later lines from being prepared and dispatched.
#[tokio::test]
async fn detached_client_line_binds_select_immediately_and_dispatches_async() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    struct BlockingHost {
        seen: Mutex<Vec<(PhoneCommand, Option<String>)>>,
        gate: Arc<Notify>,
        blocked: Arc<AtomicBool>,
        was_blocked: Arc<AtomicBool>,
    }
    impl HostCommands for BlockingHost {
        fn dispatch(&self, command: ForwardedCommand) -> HostFuture {
            self.seen
                .lock()
                .unwrap()
                .push((command.command.clone(), command.active_session_id.clone()));
            let gate = Arc::clone(&self.gate);
            let blocked = Arc::clone(&self.blocked);
            let was_blocked = Arc::clone(&self.was_blocked);
            Box::pin(async move {
                // The FIRST command parks until the test releases `gate`; the
                // second must still reach dispatch while the first is parked.
                if !blocked.swap(true, Ordering::SeqCst) {
                    was_blocked.store(true, Ordering::SeqCst);
                    gate.notified().await;
                }
                Ok(HostReply::default())
            })
        }
    }
    let host = Arc::new(BlockingHost {
        seen: Mutex::new(Vec::new()),
        gate: Arc::new(Notify::new()),
        blocked: Arc::new(AtomicBool::new(false)),
        was_blocked: Arc::new(AtomicBool::new(false)),
    });
    let (bridge, _host_tx) = SessionBridge::start(BridgeConfig::default(), host.clone());
    let mut client = bridge.subscribe().expect("client");

    // session-select binds synchronously; the following command is dispatched
    // detached and observes the new active session.
    assert!(bridge.handle_client_line_detached(
        client.id(),
        r#"{"kind":"session-select","sessionId":"active-session-7"}"#
    ));
    assert!(bridge
        .handle_client_line_detached(client.id(), r#"{"kind":"rpc","command":{"type":"abort"}}"#));

    // The first dispatch is parked on the gate (proving it runs asynchronously)
    // and the second reached dispatch without waiting for it.
    for _ in 0..200 {
        if host.seen.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    {
        let seen = host.seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "both lines must dispatch while the first waits"
        );
        assert_eq!(
            seen[0].0,
            PhoneCommand::SessionSelect {
                session_id: "active-session-7".to_owned()
            }
        );
        assert_eq!(seen[1].0, PhoneCommand::Abort);
        assert_eq!(
            seen[1].1.as_deref(),
            Some("active-session-7"),
            "the detached dispatch must carry the newly selected session"
        );
    }
    assert!(host.was_blocked.load(Ordering::SeqCst));

    // Release the parked first dispatch so the test ends cleanly.
    host.gate.notify_waiters();
    let _ = client.try_recv();
}

/// The relay multiplexes every phone user/session of a device over one agent
/// socket and stamps each command envelope with the selected `sessionId`.
/// Applying that binding per command is what keeps a parent get_state from
/// being dispatched to a previously selected parallel child (its response
/// would carry the child's worker id and never match the relay's parent-keyed
/// pending entry).
#[tokio::test]
async fn bind_client_session_rebinds_for_each_command() {
    let host = Arc::new(RecordingHost::default());
    let (bridge, _host_tx) = SessionBridge::start(BridgeConfig::default(), host.clone());
    let client = bridge.subscribe().expect("client");

    assert!(bridge.bind_client_session(client.id(), "active-session-1"));
    assert!(
        bridge
            .handle_client_line(
                client.id(),
                r#"{"kind":"rpc","command":{"type":"get_state"}}"#
            )
            .await
    );

    assert!(bridge.bind_client_session(client.id(), "parent-session"));
    assert!(
        bridge
            .handle_client_line(
                client.id(),
                r#"{"kind":"rpc","command":{"type":"get_state"}}"#
            )
            .await
    );

    let sessions: Vec<Option<String>> = host
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|command| command.active_session_id.clone())
        .collect();
    assert_eq!(
        sessions,
        vec![
            Some("active-session-1".to_owned()),
            Some("parent-session".to_owned()),
        ]
    );

    // A dropped bridge client cannot be rebound; the relay read loop uses this
    // to reconnect instead of silently feeding a dead client.
    assert!(!bridge.bind_client_session(9_999, "parent-session"));
}
