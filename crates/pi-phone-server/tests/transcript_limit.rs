//! Regression: `/api/sessions/{id}/messages` makes the relay materialise the
//! WHOLE transcript (one agent reply, up to `max_ws_message_bytes`) per
//! request. Nothing limited how many such requests one user could have in
//! flight, so a single authenticated phone could make the relay hold N full
//! transcripts at once while the agent serialised the same transcript N times.
//!
//! These tests pin the two halves of the fix:
//! * the HTTP response is bounded (`limit` clamp, page only, totals reported);
//! * concurrent transcript requests per user are admission controlled, and the
//!   slots are released when the replies land.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use pir_phone_server::config::Config;
use pir_phone_server::http;
use pir_phone_server::state::AppState;
use pir_phone_server::store::Store;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

const TOTAL_MESSAGES: usize = 1_200;
const MESSAGE_TEXT_BYTES: usize = 1_024;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_json(ws: &mut Ws) -> anyhow::Result<Value> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .map_err(|_| anyhow::anyhow!("timeout"))?;
        match message {
            Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => anyhow::bail!("closed: {frame:?}"),
            Some(Err(error)) => return Err(error.into()),
            None => anyhow::bail!("ended"),
            _ => {}
        }
    }
}

async fn http_get(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
) -> anyhow::Result<(u16, String)> {
    let raw = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\n\r\n"
    );
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw.as_bytes()).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response"))?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("missing status line"))?;
    Ok((status, body.to_owned()))
}

fn big_transcript() -> Value {
    let text = "y".repeat(MESSAGE_TEXT_BYTES);
    let messages: Vec<Value> = (0..TOTAL_MESSAGES)
        .map(|index| {
            json!({
                "role": if index % 2 == 0 { "user" } else { "assistant" },
                "content": [{ "type": "text", "text": text }],
            })
        })
        .collect();
    json!({ "messages": messages })
}

struct Fixture {
    dir: std::path::PathBuf,
    user_token: String,
    session_id: String,
    addr: std::net::SocketAddr,
    responder: tokio::task::JoinHandle<()>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start() -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("pir-phone-tx-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir)?;
        let user = store.create_user("alice", None)?;
        let device = store.create_device(&user.id, "device", None)?;
        let (device_token, _) =
            store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
        let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
        let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
        let state = AppState::new(config, store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = http::serve(listener, state).await;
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
                    "deviceName": "device",
                    "platform": "test",
                    "sessions": [{
                        "id": "parent-session",
                        "label": "test",
                        "kind": "parent",
                        "cwd": "/tmp"
                    }]
                })
                .to_string()
                .into(),
            ))
            .await?;
        assert_eq!(next_json(&mut agent).await?["type"], "hello-ok");
        let session_id = format!("{}:parent-session", device.id);

        // Answer every forwarded `get_messages` with the whole (large)
        // transcript after a short delay, so several HTTP requests can be in
        // flight at the same time.
        let responder = tokio::spawn(async move {
            while let Some(message) = agent.next().await {
                let Ok(Message::Text(text)) = message else {
                    break;
                };
                let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if value["type"] != "command" {
                    continue;
                }
                let line: Value = serde_json::from_str(value["line"].as_str().unwrap_or("{}"))
                    .unwrap_or(Value::Null);
                let forward_id = line["command"]["id"].as_str().unwrap_or("f-0").to_owned();
                let command = line["command"]["type"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_owned();
                tokio::time::sleep(Duration::from_millis(250)).await;
                let data = if command == "get_messages" {
                    big_transcript()
                } else {
                    json!({})
                };
                let frame = json!({
                    "type": "frame",
                    "sessionId": "parent-session",
                    "payload": {
                        "channel": "rpc",
                        "payload": {
                            "type": "response",
                            "id": forward_id,
                            "command": command,
                            "success": true,
                            "data": data
                        }
                    }
                });
                if agent
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        Ok(Self {
            dir,
            user_token,
            session_id,
            addr,
            responder,
            server,
        })
    }

    fn stop(self) {
        self.responder.abort();
        self.server.abort();
        let _ = std::fs::remove_dir_all(self.dir);
    }
}

/// A huge session must still produce a bounded body: one page (`limit`
/// clamped to 200) plus totals, never the whole transcript.
#[tokio::test]
async fn huge_transcript_response_is_bounded() -> anyhow::Result<()> {
    let fixture = Fixture::start().await?;
    let path = format!("/api/sessions/{}/messages?limit=1000", fixture.session_id);
    let (status, body) = http_get(fixture.addr, &path, &fixture.user_token).await?;
    assert_eq!(status, 200);
    let page: Value = serde_json::from_str(&body)?;
    let messages = page["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 200, "limit must clamp to 200 messages");
    assert_eq!(
        page["hasMore"],
        json!(true),
        "older messages must be flagged"
    );
    assert_eq!(
        page["totalMessageCount"],
        json!(TOTAL_MESSAGES),
        "the total must be reported without shipping the whole transcript"
    );
    assert!(
        body.len() < 512 * 1024,
        "one page must stay small even for a {TOTAL_MESSAGES}-message transcript, got {} bytes",
        body.len()
    );
    fixture.stop();
    Ok(())
}

/// More concurrent transcript requests than the per-user budget must be
/// refused (`429`), and the budget must be released when the replies land.
#[tokio::test]
async fn concurrent_transcript_requests_are_limited_per_user() -> anyhow::Result<()> {
    let fixture = Fixture::start().await?;
    let path = format!("/api/sessions/{}/messages?limit=5", fixture.session_id);
    let mut tasks = Vec::new();
    for _ in 0..3 {
        let path = path.clone();
        let token = fixture.user_token.clone();
        let addr = fixture.addr;
        tasks.push(tokio::spawn(
            async move { http_get(addr, &path, &token).await },
        ));
    }
    let mut statuses = Vec::new();
    let mut bodies = Vec::new();
    for task in tasks {
        let (status, body) = task.await??;
        statuses.push(status);
        bodies.push(body);
    }
    let rejected = statuses.iter().filter(|status| **status == 429).count();
    assert_eq!(
        rejected, 1,
        "exactly one of three concurrent requests must be refused, got {statuses:?}"
    );
    assert_eq!(statuses.iter().filter(|status| **status == 200).count(), 2);
    let rejection = bodies
        .iter()
        .zip(&statuses)
        .find(|(_, status)| **status == 429)
        .map(|(body, _)| body)
        .expect("rejection body");
    assert!(
        rejection.contains("transcript-busy") || rejection.contains("server-busy"),
        "the rejection must name the admission limit, got: {rejection}"
    );

    // The two in-flight requests held the budget; once answered, a fresh
    // request must be admitted again.
    let (status, _) = http_get(fixture.addr, &path, &fixture.user_token).await?;
    assert_eq!(status, 200, "released transcript slots must be reusable");
    fixture.stop();
    Ok(())
}
