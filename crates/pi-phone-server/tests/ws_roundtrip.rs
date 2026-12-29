use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use pir_phone_server::config::Config;
use pir_phone_server::http;
use pir_phone_server::protocol::SessionRow;
use pir_phone_server::state::AppState;
use pir_phone_server::store::{SessionDeleteOutcome, Store};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const RAW_SESSIONS: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("sessions");
const RAW_SESSION_WRITERS: redb::TableDefinition<&str, &[u8]> =
    redb::TableDefinition::new("session_writers");

/// A bincode length prefix of 2 followed by invalid UTF-8: both the bincode
/// and the legacy-JSON decode paths reject it.
const BAD_SESSION_BYTES: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";

/// Inject raw `SESSIONS` values and `SESSION_WRITERS` fences while no `Store`
/// holds the database. Used to leave the registry a live row the store can no
/// longer read (corrupt catalog row) or delete (corrupt writer fence).
fn inject_raw_session_rows(
    dir: &std::path::Path,
    sessions: &[(&str, &[u8])],
    writers: &[(&str, &[u8])],
) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut table = txn.open_table(RAW_SESSIONS)?;
        for (id, bytes) in sessions {
            table.insert(*id, *bytes)?;
        }
    }
    {
        let mut table = txn.open_table(RAW_SESSION_WRITERS)?;
        for (id, bytes) in writers {
            table.insert(*id, *bytes)?;
        }
    }
    txn.commit()?;
    Ok(())
}

/// Poll until at least `target` catalog broadcasts have been requested.
/// `broadcast_catalog` counts attempts even with no phone connected, so this
/// observes the agent-triggered refresh without racing a subscriber queue.
async fn wait_catalog_broadcasts(state: &AppState, target: u64) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while state
            .metrics
            .catalog_broadcasts
            .load(std::sync::atomic::Ordering::Relaxed)
            < target
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

async fn next_json(ws: &mut Ws) -> anyhow::Result<Value> {
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for a WebSocket frame"))?;
        match message {
            Some(Ok(Message::Text(text))) => {
                let value: Value = serde_json::from_str(&text)?;
                eprintln!("recv: {value}");
                return Ok(value);
            }
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => anyhow::bail!("socket closed: {frame:?}"),
            Some(Ok(other)) => anyhow::bail!("unexpected message: {other:?}"),
            Some(Err(error)) => return Err(error.into()),
            None => anyhow::bail!("socket ended"),
        }
    }
}

async fn next_until(ws: &mut Ws, predicate: impl Fn(&Value) -> bool) -> anyhow::Result<Value> {
    for _ in 0..20 {
        let value = next_json(ws).await?;
        if predicate(&value) {
            return Ok(value);
        }
    }
    anyhow::bail!("expected frame not found")
}

async fn send_assistant_delta(agent: &mut Ws, delta: &str) -> anyhow::Result<()> {
    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "rpc",
                    "payload": {
                        "type": "message_update",
                        "message": { "role": "assistant", "timestamp": 1 },
                        "assistantMessageEvent": { "type": "text_delta", "delta": delta }
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    Ok(())
}

#[tokio::test]
async fn agent_client_roundtrip() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-test-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;

    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(listener, http::router(state)).await.unwrap();
    });

    let mut agent_request = format!("ws://{addr}/agent").into_client_request()?;
    agent_request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(agent_request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [{
                    "id": "parent-session",
                    "label": "test session",
                    "kind": "parent",
                    "cwd": "/tmp",
                    "model": { "provider": "test", "id": "model", "name": "Model" },
                    "thinkingLevel": "medium",
                    "isStreaming": false,
                    "messageCount": 1
                }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    eprintln!("agent hello sent");
    let hello_ok = next_json(&mut agent).await?;
    assert_eq!(hello_ok["type"], "hello-ok");
    assert_eq!(
        hello_ok["sessionIds"][0],
        format!("{}:parent-session", device.id)
    );

    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    eprintln!("client connected");

    let status = next_until(&mut client, |value| {
        value["channel"] == "server" && value["event"] == "status"
    })
    .await?;
    assert_eq!(status["data"]["protocolVersion"], 1);

    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let session_id = catalog["data"]["sessions"][0]["id"]
        .as_str()
        .expect("catalog session id")
        .to_owned();
    eprintln!("catalog session: {session_id}");

    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    let selected = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;
    assert_eq!(selected["data"]["sessionId"], session_id);

    client
        .send(Message::Text(
            json!({
                "kind": "rpc",
                "command": { "type": "prompt", "message": "hello", "id": "c1" }
            })
            .to_string()
            .into(),
        ))
        .await?;

    eprintln!("prompt sent");
    let command = next_until(&mut agent, |value| value["type"] == "command").await?;
    let line: Value = serde_json::from_str(command["line"].as_str().unwrap())?;
    let forward_id = line["command"]["id"].as_str().unwrap().to_owned();
    assert!(forward_id.starts_with("f-"));
    assert_eq!(command["sessionId"], "parent-session");

    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "rpc",
                    "payload": {
                        "type": "response",
                        "id": forward_id,
                        "command": "prompt",
                        "success": true,
                        "data": { "disposition": "started" }
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;

    let response = next_until(&mut client, |value| {
        value["channel"] == "rpc" && value["payload"]["type"] == "response"
    })
    .await?;
    assert_eq!(response["payload"]["id"], "c1");
    assert_eq!(response["payload"]["success"], true);

    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "rpc",
                    "payload": {
                        "type": "message_update",
                        "message": { "role": "assistant", "timestamp": 1 },
                        "assistantMessageEvent": { "type": "text_delta", "delta": "hi" }
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    let update = next_until(&mut client, |value| {
        value["channel"] == "rpc" && value["payload"]["type"] == "message_update"
    })
    .await?;
    assert_eq!(update["payload"]["assistantMessageEvent"]["delta"], "hi");

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// The relay owns the `sessions` channel. An agent's local catalog uses bare
/// ids (`parent-session`), so forwarding it would overwrite the device-prefixed
/// catalog on the phone and make every row unselectable.
#[tokio::test]
async fn agent_local_session_frames_are_not_forwarded() -> anyhow::Result<()> {
    let dir =
        std::env::temp_dir().join(format!("pir-phone-local-catalog-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut agent_request = format!("ws://{addr}/agent").into_client_request()?;
    agent_request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(agent_request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [{
                    "id": "parent-session",
                    "label": "test session",
                    "kind": "parent",
                    "cwd": "/tmp"
                }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");

    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let session_id = catalog["data"]["sessions"][0]["id"]
        .as_str()
        .expect("catalog session id")
        .to_owned();
    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;

    // Agent-local catalog: must be dropped by the relay.
    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "sessions",
                    "event": "catalog",
                    "data": { "sessions": [{ "id": "parent-session", "label": "local" }] }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    // Marker on the normal rpc lane; everything read before it must not be a
    // forwarded local catalog.
    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "rpc",
                    "payload": {
                        "type": "message_update",
                        "message": { "role": "assistant", "timestamp": 2 },
                        "assistantMessageEvent": { "type": "text_delta", "delta": "marker" }
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    for _ in 0..10 {
        let frame = next_json(&mut client).await?;
        if frame["channel"] == "sessions" && frame["event"] == "catalog" {
            let local = frame["data"]["sessions"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["id"] == "parent-session"));
            assert!(!local, "agent-local catalog leaked to the client: {frame}");
        }
        if frame["channel"] == "rpc"
            && frame["payload"]["type"] == "message_update"
            && frame["payload"]["assistantMessageEvent"]["delta"] == "marker"
        {
            server.abort();
            let _ = std::fs::remove_dir_all(dir);
            return Ok(());
        }
    }
    anyhow::bail!("marker frame never arrived");
}

/// A reconnecting client can resume a broadcast gap with `afterSeq`/`epoch`;
/// an unusable cursor must produce `resume-gap` instead of silently losing
/// frames.
#[tokio::test]
async fn replay_resumes_after_cursor_and_reports_gap() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-replay-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut agent_request = format!("ws://{addr}/agent").into_client_request()?;
    agent_request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(agent_request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [{
                    "id": "parent-session",
                    "label": "replay session",
                    "kind": "parent",
                    "cwd": "/tmp"
                }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");

    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let connect_client = |after_seq: Option<u64>, epoch: Option<u64>| {
        let encoded = encoded.clone();
        async move {
            let mut request = format!("ws://{addr}/ws").into_client_request()?;
            request.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
            );
            let (mut client, _) = tokio_tungstenite::connect_async(request).await?;
            let catalog = next_until(&mut client, |value| {
                value["channel"] == "sessions" && value["event"] == "catalog"
            })
            .await?;
            let session_id = catalog["data"]["sessions"][0]["id"]
                .as_str()
                .expect("catalog session id")
                .to_owned();
            let mut select = json!({"kind": "session-select", "sessionId": session_id});
            if let (Some(after_seq), Some(epoch)) = (after_seq, epoch) {
                select["afterSeq"] = json!(after_seq);
                select["epoch"] = json!(epoch);
            }
            client
                .send(Message::Text(select.to_string().into()))
                .await?;
            anyhow::Ok((client, session_id))
        }
    };

    let (mut first, session_id) = connect_client(None, None).await?;
    next_until(&mut first, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;

    send_assistant_delta(&mut agent, "one").await?;
    let first_update = next_until(&mut first, |value| {
        value["channel"] == "rpc"
            && value["payload"]["type"] == "message_update"
            && value["payload"]["assistantMessageEvent"]["delta"] == "one"
    })
    .await?;
    let last_seq = first_update["seq"].as_u64().expect("first frame seq");
    let epoch = first_update["epoch"].as_u64().expect("first frame epoch");

    first.close(None).await?;
    // These two frames have no subscribers but must still enter the ring.
    send_assistant_delta(&mut agent, "two").await?;
    send_assistant_delta(&mut agent, "three").await?;

    let (mut resumed, resumed_session) = connect_client(Some(last_seq), Some(epoch)).await?;
    assert_eq!(resumed_session, session_id);
    next_until(&mut resumed, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;
    let replayed = next_until(&mut resumed, |value| {
        value["channel"] == "rpc"
            && value["payload"]["type"] == "message_update"
            && value["payload"]["assistantMessageEvent"]["delta"] == "three"
    })
    .await?;
    assert_eq!(replayed["epoch"], json!(epoch));
    assert!(
        replayed["seq"].as_u64().unwrap_or(0) > last_seq,
        "replayed seq must advance: {replayed}"
    );

    // A cursor from another epoch is stale: the client must be told to resync.
    let (mut stale, _) = connect_client(Some(last_seq), Some(epoch.saturating_add(999))).await?;
    let gap = next_until(&mut stale, |value| {
        value["channel"] == "server"
            && value["event"] == "error"
            && value["data"]["code"] == "resume-gap"
    })
    .await?;
    assert_eq!(
        gap["data"]["message"],
        "resume cursor is stale; a fresh snapshot follows"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// The select ack, the replay and live frames are queued under one registry
/// write lock, so the `selected` frame must precede every sequenced frame, and
/// replayed + live frames form a single strictly increasing sequence with no
/// duplicates. A live frame racing the select (sent right after it) is either
/// replayed or delivered after the replay; both interleavings obey the order.
#[tokio::test]
async fn select_ack_precedes_sequenced_frames_and_replay_has_no_duplicates() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-order-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut agent_request = format!("ws://{addr}/agent").into_client_request()?;
    agent_request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(agent_request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "sessions": [{
                    "id": "parent-session",
                    "label": "order session",
                    "kind": "parent",
                    "cwd": "/tmp"
                }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");

    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let connect = |encoded: String| async move {
        let mut request = format!("ws://{addr}/ws").into_client_request()?;
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
        );
        let (client, _) = tokio_tungstenite::connect_async(request).await?;
        anyhow::Ok(client)
    };

    let mut first = connect(encoded.clone()).await?;
    let catalog = next_until(&mut first, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let session_id = catalog["data"]["sessions"][0]["id"]
        .as_str()
        .expect("catalog session id")
        .to_owned();
    first
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    next_until(&mut first, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;

    send_assistant_delta(&mut agent, "one").await?;
    let first_update = next_until(&mut first, |value| {
        value["channel"] == "rpc"
            && value["payload"]["type"] == "message_update"
            && value["payload"]["assistantMessageEvent"]["delta"] == "one"
    })
    .await?;
    let last_seq = first_update["seq"].as_u64().expect("first frame seq");
    let epoch = first_update["epoch"].as_u64().expect("first frame epoch");
    first.close(None).await?;

    // No subscriber for these two: only the replay ring retains them.
    send_assistant_delta(&mut agent, "two").await?;
    send_assistant_delta(&mut agent, "three").await?;

    let mut resumed = connect(encoded).await?;
    let catalog = next_until(&mut resumed, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    assert_eq!(catalog["data"]["sessions"][0]["id"], json!(session_id));
    resumed
        .send(Message::Text(
            json!({
                "kind": "session-select",
                "sessionId": session_id,
                "afterSeq": last_seq,
                "epoch": epoch
            })
            .to_string()
            .into(),
        ))
        .await?;
    // A live frame racing the select. If the relay commits it before the
    // attach, the replay carries it; otherwise it follows the replay.
    send_assistant_delta(&mut agent, "four").await?;

    let mut saw_selected = false;
    let mut seqs = Vec::new();
    for _ in 0..20 {
        let frame = next_json(&mut resumed).await?;
        if frame["channel"] == "sessions" && frame["event"] == "selected" {
            assert!(
                seqs.is_empty(),
                "the selected ack must precede every sequenced frame: {frame}"
            );
            saw_selected = true;
            continue;
        }
        if let Some(seq) = frame["seq"].as_u64() {
            assert!(
                saw_selected,
                "a sequenced frame arrived before the selected ack: {frame}"
            );
            seqs.push(seq);
            if seqs.len() == 3 {
                break;
            }
        }
    }
    assert!(saw_selected, "the selected ack never arrived");
    assert_eq!(
        seqs,
        vec![last_seq + 1, last_seq + 2, last_seq + 3],
        "replay then live frames must be strictly increasing with no duplicates"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn device_revoke_closes_the_agent_socket() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-revoke-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut request = format!("ws://{addr}/agent").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [{
                    "id": "parent-session",
                    "label": "test session",
                    "kind": "parent",
                    "cwd": "/tmp"
                }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");

    let delete = format!(
        "DELETE /api/devices/{} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Authorization: Bearer {user_token}\r\n\r\n",
        device.id
    );
    let mut http = tokio::net::TcpStream::connect(addr).await?;
    http.write_all(delete.as_bytes()).await?;
    let mut response = Vec::new();
    http.read_to_end(&mut response).await?;
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "revoke response: {response}"
    );

    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match agent.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return true,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(closed, "revoked agent socket did not close promptly");

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

async fn http_delete(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
) -> anyhow::Result<String> {
    let request = format!(
        "DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\n\r\n"
    );
    let mut http = tokio::net::TcpStream::connect(addr).await?;
    http.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    http.read_to_end(&mut response).await?;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

fn catalog_lists_session(catalog: &Value, session_id: &str) -> bool {
    catalog["data"]["sessions"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == session_id))
}

/// Audit P2 regression: a `UserDeleted` tombstone is sticky in the store, but
/// the hello/status/upsert paths mirror descriptors into the in-memory
/// registry first. Re-reporting a deleted session must not leave a registry
/// ghost behind, must not put it back into the catalog, and must not make it
/// selectable.
#[tokio::test]
async fn user_deleted_session_cannot_return_through_agent_reports() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-deleted-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store.clone());
    let registry = std::sync::Arc::clone(&state.registry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let session_id = format!("{}:parent-session", device.id);
    let hello = json!({
        "type": "hello",
        "version": 1,
        "deviceId": device.id,
        "deviceName": "test-device",
        "platform": "test",
        "sessions": [{
            "id": "parent-session",
            "label": "test session",
            "kind": "parent",
            "cwd": "/tmp"
        }]
    })
    .to_string();

    async fn connect_agent(token: &str, addr: std::net::SocketAddr) -> anyhow::Result<Ws> {
        let mut request = format!("ws://{addr}/agent").into_client_request()?;
        request.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let (agent, _) = tokio_tungstenite::connect_async(request).await?;
        Ok(agent)
    }

    // 1. The agent reports the session and it becomes a live registry row.
    let mut agent = connect_agent(&device_token, addr).await?;
    agent.send(Message::Text(hello.clone().into())).await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");
    assert!(
        registry.read().await.sessions.contains_key(&session_id),
        "hello registers the session"
    );

    // 2. The user deletes it from a phone.
    let response = http_delete(addr, &format!("/api/sessions/{session_id}"), &user_token).await?;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "session delete response: {response}"
    );
    assert!(
        !registry.read().await.sessions.contains_key(&session_id),
        "the user delete removes the registry row"
    );
    assert!(
        store.get_session(&user.id, &session_id)?.is_none(),
        "the user delete tombstones the store row"
    );

    // 3. A replacement agent socket re-reports the session in hello.
    //    `register_device` inserts it into the registry first; the sticky
    //    tombstone must evict it again before `hello-ok` is sent.
    let mut agent2 = connect_agent(&device_token, addr).await?;
    agent2.send(Message::Text(hello.into())).await?;
    assert_eq!(next_json(&mut agent2).await?["type"], "hello-ok");
    assert!(
        !registry.read().await.sessions.contains_key(&session_id),
        "a re-reported user-deleted session must not survive hello in the registry"
    );

    // 4. `session-upsert` has no ownership gate, so it is the metadata frame
    //    that can re-add the row. Connect a phone first: the eviction
    //    broadcasts one catalog, which proves the frame was processed.
    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    let initial = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    assert!(
        !catalog_lists_session(&initial, &session_id),
        "the deleted session is not offered on connect"
    );

    agent2
        .send(Message::Text(
            json!({
                "type": "session-upsert",
                "session": {
                    "id": "parent-session",
                    "label": "resurrect",
                    "kind": "parent",
                    "cwd": "/tmp"
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    assert!(
        !catalog_lists_session(&catalog, &session_id),
        "a deleted session must not return to the catalog after session-upsert: {catalog}"
    );
    assert!(
        !registry.read().await.sessions.contains_key(&session_id),
        "a deleted session must not return to the registry after session-upsert"
    );

    // 5. It must not be selectable either.
    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    let error = next_until(&mut client, |value| {
        value["channel"] == "server" && value["event"] == "error"
    })
    .await?;
    assert_eq!(error["data"]["code"], "session-not-found");

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Audit P2 regression: `request_agent` used to trust the registry alone, so
/// a session the store had already tombstoned (or could no longer decode)
/// inside the ghost-cleanup window was still forwarded to the agent. It must
/// fail closed, remove the registry ghost, and never emit a command.
#[tokio::test]
async fn request_agent_rejects_ghosts_the_store_no_longer_serves() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-req-ghost-{}", uuid::Uuid::new_v4()));
    let (user, device, device_token) = {
        let store = Store::open(&dir)?;
        let user = store.create_user("alice", None)?;
        let device = store.create_device(&user.id, "test-device", None)?;
        let (device_token, _) =
            store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
        (user, device, device_token)
    };
    let ghost_id = format!("{}:ghost-session", device.id);
    let corrupt_id = format!("{}:corrupt-session", device.id);
    // No `Store` may hold the database while the raw row is injected.
    inject_raw_session_rows(&dir, &[(&corrupt_id, BAD_SESSION_BYTES)], &[])?;

    let store = Store::open(&dir)?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store.clone());
    let state_for_test = state.clone();
    let registry = std::sync::Arc::clone(&state.registry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut request = format!("ws://{addr}/agent").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [
                    { "id": "ghost-session", "kind": "parent", "cwd": "/tmp" },
                    { "id": "corrupt-session", "kind": "parent", "cwd": "/tmp" }
                ]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");
    {
        let registry = registry.read().await;
        assert!(registry.sessions.contains_key(&ghost_id));
        assert!(registry.sessions.contains_key(&corrupt_id));
    }

    // Tombstone the row behind the registry's back: this is exactly the
    // ghost window `request_agent` must not forward through.
    let deleted = store.soft_delete_session_by_user(&user.id, &ghost_id)?;
    assert!(
        matches!(deleted, SessionDeleteOutcome::Deleted { .. }),
        "the direct store delete must land: {deleted:?}"
    );
    assert!(registry.read().await.sessions.contains_key(&ghost_id));

    let error = pir_phone_server::ws::request_agent(
        &state_for_test,
        &user.id,
        &ghost_id,
        json!({"kind":"rpc","command":{"type":"get_messages"}}),
        Duration::from_secs(2),
    )
    .await
    .expect_err("a tombstoned session must not be forwarded");
    assert_eq!(error, "session-not-found");
    assert!(
        !registry.read().await.sessions.contains_key(&ghost_id),
        "the tombstoned registry ghost must be removed under the write lock"
    );

    // An undecodable store row makes the existence check fail: report a
    // server-side error instead of forwarding or pretending it is missing.
    let error = pir_phone_server::ws::request_agent(
        &state_for_test,
        &user.id,
        &corrupt_id,
        json!({"kind":"rpc","command":{"type":"get_messages"}}),
        Duration::from_secs(2),
    )
    .await
    .expect_err("a corrupt session row must not be forwarded");
    assert_eq!(error, "store-error");

    // Neither failed request reached the agent.
    let frame = tokio::time::timeout(Duration::from_millis(300), agent.next()).await;
    if let Ok(Some(Ok(Message::Text(text)))) = frame {
        let value: Value = serde_json::from_str(&text)?;
        assert_ne!(value["type"], "command", "unexpected forward: {value}");
    }

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Audit P2 regression: `session-remove` answered `Discarded(Corrupt*)` for a
/// row it cannot decode/delete, but silently. The registry row is already
/// gone while the store row (persisted `online`) survives, so the drop must
/// warn and broadcast one catalog refresh for each corrupt delete.
#[tokio::test]
async fn session_remove_discarded_on_corrupt_rows_broadcasts_catalog() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-remove-{}", uuid::Uuid::new_v4()));
    let (user, device, device_token) = {
        let store = Store::open(&dir)?;
        let user = store.create_user("alice", None)?;
        let device = store.create_device(&user.id, "test-device", None)?;
        let (device_token, _) =
            store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
        (user, device, device_token)
    };
    let corrupt_session_id = format!("{}:corrupt-session", device.id);
    let corrupt_fence_id = format!("{}:corrupt-fence", device.id);
    // A decodable row whose writer fence cannot be read: the fenced delete
    // answers `Discarded(CorruptWriter)` without touching the row.
    let valid_row = SessionRow {
        id: corrupt_fence_id.clone(),
        user_id: user.id.clone(),
        device_id: device.id.clone(),
        local_id: "corrupt-fence".to_owned(),
        session_id: None,
        has_pending_ui_request: None,
        last_activity_at: None,
        label: Some("corrupt fence".to_owned()),
        kind: "parent".to_owned(),
        cwd: None,
        model_provider: None,
        model_id: None,
        model_name: None,
        thinking_level: None,
        is_streaming: false,
        is_compacting: false,
        message_count: 0,
        last_error: None,
        online: true,
        created_at: 1,
        updated_at: 2,
        last_seen_at: None,
        deleted_at: None,
    };
    let valid_bytes = serde_json::to_vec(&valid_row)?;
    inject_raw_session_rows(
        &dir,
        &[
            (&corrupt_session_id, BAD_SESSION_BYTES),
            (&corrupt_fence_id, valid_bytes.as_slice()),
        ],
        &[(&corrupt_fence_id, b"{not a writer row")],
    )?;

    let store = Store::open(&dir)?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store.clone());
    let state_for_test = state.clone();
    let registry = std::sync::Arc::clone(&state.registry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut request = format!("ws://{addr}/agent").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [
                    { "id": "corrupt-session", "kind": "parent", "cwd": "/tmp" },
                    { "id": "corrupt-fence", "kind": "parent", "cwd": "/tmp" }
                ]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");
    // The hello broadcast is the baseline; a phone is not needed because
    // `broadcast_catalog` counts attempts.
    assert!(
        wait_catalog_broadcasts(&state_for_test, 1).await,
        "hello must broadcast one catalog"
    );
    assert!(registry
        .read()
        .await
        .sessions
        .contains_key(&corrupt_session_id));
    assert!(registry
        .read()
        .await
        .sessions
        .contains_key(&corrupt_fence_id));

    let baseline = state_for_test
        .metrics
        .catalog_broadcasts
        .load(std::sync::atomic::Ordering::Relaxed);
    agent
        .send(Message::Text(
            json!({"type": "session-remove", "sessionId": "corrupt-session"})
                .to_string()
                .into(),
        ))
        .await?;
    assert!(
        wait_catalog_broadcasts(&state_for_test, baseline + 1).await,
        "a corrupt-session remove must still broadcast a catalog"
    );
    assert!(
        !registry
            .read()
            .await
            .sessions
            .contains_key(&corrupt_session_id),
        "the registry row is removed before the store decides"
    );
    assert!(
        store.get_session(&user.id, &corrupt_session_id).is_err(),
        "the undecodable store row must be left untouched"
    );

    let baseline = state_for_test
        .metrics
        .catalog_broadcasts
        .load(std::sync::atomic::Ordering::Relaxed);
    agent
        .send(Message::Text(
            json!({"type": "session-remove", "sessionId": "corrupt-fence"})
                .to_string()
                .into(),
        ))
        .await?;
    assert!(
        wait_catalog_broadcasts(&state_for_test, baseline + 1).await,
        "a corrupt-writer remove must still broadcast a catalog"
    );
    let row = store
        .get_session(&user.id, &corrupt_fence_id)?
        .expect("a corrupt writer must not delete the row");
    assert!(row.online, "the store row still claims online");
    assert!(row.deleted_at.is_none());
    assert!(
        store.session_writer_row(&corrupt_fence_id).is_err(),
        "the corrupt fence must not be repaired by a discarded delete"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Audit P2 regression: an rpc response with no pending entry (timed out,
/// superseded, or a forged id) used to fall through the `if let Some(pending)`
/// into the status cache, the replay ring and the subscriber broadcast. It must
/// be dropped at the origin and never reach a subscriber.
#[tokio::test]
async fn unmatched_rpc_response_is_dropped_instead_of_broadcast() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-unmatched-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let mut request = format!("ws://{addr}/agent").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {device_token}"))?,
    );
    let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
    agent
        .send(Message::Text(
            json!({
                "type": "hello",
                "version": 1,
                "deviceId": device.id,
                "deviceName": "test-device",
                "platform": "test",
                "sessions": [{ "id": "parent-session", "kind": "parent", "cwd": "/tmp" }]
            })
            .to_string()
            .into(),
        ))
        .await?;
    assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");

    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let session_id = catalog["data"]["sessions"][0]["id"]
        .as_str()
        .expect("catalog session id")
        .to_owned();
    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;

    // No client/http command is pending for this id.
    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "rpc",
                    "payload": {
                        "type": "response",
                        "id": "f-forged",
                        "command": "prompt",
                        "success": true,
                        "data": {}
                    }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    // Sentinel broadcast: after the fix, the forged response never takes a
    // sequence slot or reaches the subscriber, so this is the only frame the
    // client sees (besides incidental catalog refreshes).
    agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "parent-session",
                "payload": {
                    "channel": "server",
                    "event": "status",
                    "data": { "isStreaming": false }
                }
            })
            .to_string()
            .into(),
        ))
        .await?;

    let mut leaked = Vec::new();
    loop {
        let value = next_json(&mut client).await?;
        if value["channel"] == "rpc" && value["payload"]["type"] == "response" {
            leaked.push(value["payload"]["id"].as_str().unwrap_or("").to_owned());
        }
        if value["channel"] == "server" && value["event"] == "status" {
            break;
        }
    }
    assert!(
        !leaked.iter().any(|id| id == "f-forged"),
        "an unmatched rpc response leaked to subscribers: {leaked:?}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Audit P1-2 regression: a phone still subscribed to a POOL child
/// (`active-session-N`) got no fresh snapshot across an agent reconnect. The
/// agent's automatic reconnect refresh is parent-only and the relay requested
/// `resync` only on `session-select`, so a turn that completed while the agent
/// link was down left the child view stale (and could latch its spinner). The
/// relay must ask the NEW agent connection for a resync of every session that
/// still has subscribers, and the resulting snapshot must reach the phone.
#[tokio::test]
async fn agent_reconnect_resyncs_still_selected_pool_child() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-resync-child-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let registry = std::sync::Arc::clone(&state.registry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let hello = json!({
        "type": "hello",
        "version": 1,
        "deviceId": device.id,
        "deviceName": "test-device",
        "platform": "test",
        "sessions": [
            { "id": "parent-session", "label": "parent", "kind": "parent", "cwd": "/tmp" },
            { "id": "active-session-1", "label": "child", "kind": "parallel", "cwd": "/tmp" }
        ]
    })
    .to_string();
    let connect_agent = || {
        let device_token = device_token.clone();
        let hello = hello.clone();
        async move {
            let mut request = format!("ws://{addr}/agent").into_client_request()?;
            request.headers_mut().insert(
                "Authorization",
                HeaderValue::from_str(&format!("Bearer {device_token}"))?,
            );
            let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
            agent.send(Message::Text(hello.into())).await?;
            let hello_ok = next_json(&mut agent).await?;
            anyhow::ensure!(hello_ok["type"] == "hello-ok", "agent hello: {hello_ok}");
            anyhow::Ok(agent)
        }
    };

    let mut first_agent = connect_agent().await?;
    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let child_id = format!("{}:active-session-1", device.id);
    assert!(
        catalog_lists_session(&catalog, &child_id),
        "the pool child must be selectable: {catalog}"
    );
    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": child_id})
                .to_string()
                .into(),
        ))
        .await?;
    next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;
    // The select itself asks the agent for a resync; drain it so the check
    // after the reconnect cannot match this earlier request.
    let join_resync = next_until(&mut first_agent, |value| value["type"] == "resync").await?;
    assert_eq!(join_resync["sessionId"], "active-session-1");

    // Drop the agent link; the phone keeps its subscription across the drop.
    first_agent.close(None).await?;
    drop(first_agent);
    next_until(&mut client, |value| {
        value["channel"] == "server" && value["event"] == "device-offline"
    })
    .await?;
    assert_eq!(
        registry.read().await.sessions[&child_id].subscribers.len(),
        1,
        "the phone stays subscribed while the agent is offline"
    );

    // Reconnect: the new connection must be asked to refresh the child even
    // though no new `session-select` happened.
    let mut second_agent = connect_agent().await?;
    let resync = next_until(&mut second_agent, |value| value["type"] == "resync").await?;
    assert_eq!(
        resync["sessionId"], "active-session-1",
        "the reconnected agent must resync the still-selected pool child: {resync}"
    );
    // Only subscribed sessions are requested: the parent had no subscriber.
    let extra = tokio::time::timeout(Duration::from_millis(300), second_agent.next()).await;
    if let Ok(Some(Ok(Message::Text(text)))) = extra {
        let value: Value = serde_json::from_str(&text)?;
        assert!(
            value["type"] != "resync" || value["sessionId"] != "parent-session",
            "an unsubscribed parent must not be resynced: {value}"
        );
    }

    // The agent's answer to that resync repairs the phone's view.
    second_agent
        .send(Message::Text(
            json!({
                "type": "frame",
                "sessionId": "active-session-1",
                "payload": {
                    "channel": "snapshot",
                    "state": { "isStreaming": false, "messageCount": 1 },
                    "messages": [{
                        "role": "assistant",
                        "timestamp": 1,
                        "content": [{ "type": "text", "text": "fresh-after-reconnect" }]
                    }],
                    "commands": [],
                    "liveAssistantMessage": null,
                    "liveTools": [],
                    "historyTruncated": false,
                    "totalMessageCount": 1
                }
            })
            .to_string()
            .into(),
        ))
        .await?;
    let snapshot = next_until(&mut client, |value| value["channel"] == "snapshot").await?;
    assert_eq!(
        snapshot["messages"][0]["content"][0]["text"],
        "fresh-after-reconnect"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// Audit P2-2 regression: a fast reconnect replaced the old agent socket
/// before its loop ran `remove_pending_for_device`, so an in-flight command sat
/// until the 90 s sweep while its late response was dropped as a stale
/// connection. Replacing the device must fail its pending commands at once.
#[tokio::test]
async fn fast_agent_reconnect_fails_pending_command_promptly() -> anyhow::Result<()> {
    let dir =
        std::env::temp_dir().join(format!("pir-phone-fast-reconnect-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let device = store.create_device(&user.id, "test-device", None)?;
    let (device_token, _) =
        store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let registry = std::sync::Arc::clone(&state.registry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, http::router(state)).await;
    });

    let hello = json!({
        "type": "hello",
        "version": 1,
        "deviceId": device.id,
        "deviceName": "test-device",
        "platform": "test",
        "sessions": [{ "id": "parent-session", "label": "parent", "kind": "parent", "cwd": "/tmp" }]
    })
    .to_string();
    let connect_agent = || {
        let device_token = device_token.clone();
        let hello = hello.clone();
        async move {
            let mut request = format!("ws://{addr}/agent").into_client_request()?;
            request.headers_mut().insert(
                "Authorization",
                HeaderValue::from_str(&format!("Bearer {device_token}"))?,
            );
            let (mut agent, _) = tokio_tungstenite::connect_async(request).await?;
            agent.send(Message::Text(hello.into())).await?;
            let hello_ok = next_json(&mut agent).await?;
            anyhow::ensure!(hello_ok["type"] == "hello-ok", "agent hello: {hello_ok}");
            anyhow::Ok(agent)
        }
    };

    let mut first_agent = connect_agent().await?;
    let encoded = URL_SAFE_NO_PAD.encode(user_token.as_bytes());
    let mut client_request = format!("ws://{addr}/ws").into_client_request()?;
    client_request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("pi-phone.v1, bearer.{encoded}"))?,
    );
    let (mut client, _) = tokio_tungstenite::connect_async(client_request).await?;
    let catalog = next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "catalog"
    })
    .await?;
    let session_id = catalog["data"]["sessions"][0]["id"]
        .as_str()
        .expect("catalog session id")
        .to_owned();
    client
        .send(Message::Text(
            json!({"kind": "session-select", "sessionId": session_id})
                .to_string()
                .into(),
        ))
        .await?;
    next_until(&mut client, |value| {
        value["channel"] == "sessions" && value["event"] == "selected"
    })
    .await?;
    // The select's resync is an agent-bound frame; drain it so the next agent
    // frame the test reads is the forwarded command.
    next_until(&mut first_agent, |value| value["type"] == "resync").await?;

    client
        .send(Message::Text(
            json!({
                "kind": "rpc",
                "command": { "type": "prompt", "message": "hello", "id": "c1" }
            })
            .to_string()
            .into(),
        ))
        .await?;
    let command = next_until(&mut first_agent, |value| value["type"] == "command").await?;
    assert_eq!(command["sessionId"], "parent-session");
    assert_eq!(
        registry.read().await.pending_commands(),
        1,
        "the forwarded rpc command is in flight"
    );

    // Fast reconnect: the replacement registers while the first socket is
    // still open, so the old loop's cleanup never sees itself as current.
    let _second_agent = connect_agent().await?;

    let error = tokio::time::timeout(
        Duration::from_secs(3),
        next_until(&mut client, |value| {
            value["channel"] == "server"
                && value["event"] == "error"
                && value["data"]["code"] == "agent-offline"
        }),
    )
    .await
    .expect("the phone must fail promptly instead of waiting for the 90 s sweep")?;
    assert_eq!(
        error["data"]["requestId"], "c1",
        "the error must correlate with the phone's command: {error}"
    );
    assert_eq!(
        registry.read().await.pending_commands(),
        0,
        "the replaced connection's pending command is removed immediately"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
