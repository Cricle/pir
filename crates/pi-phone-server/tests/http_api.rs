use pir_phone_server::config::Config;
use pir_phone_server::http;
use pir_phone_server::protocol::SessionDescriptor;
use pir_phone_server::state::AppState;
use pir_phone_server::store::{SessionDiscardReason, SessionWriteOutcome, Store};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn request(addr: std::net::SocketAddr, raw: String) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.expect("read");
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text.split_once("\r\n\r\n").expect("http response");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .expect("status");
    let body = serde_json::from_str(body).unwrap_or(Value::Null);
    (status, body)
}

fn get(path: &str, token: Option<&str>) -> String {
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}\r\n")
}

fn delete(path: &str, token: Option<&str>) -> String {
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    format!("DELETE {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}\r\n")
}

async fn raw_request(addr: std::net::SocketAddr, raw: String) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.expect("read");
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text.split_once("\r\n\r\n").expect("http response");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .expect("status");
    (status, head.to_string(), body.to_string())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

#[tokio::test]
async fn http_surface_and_device_creation() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-http-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = http::serve(listener, state).await;
    });

    let (status, health) = request(addr, get("/api/health", None)).await;
    assert_eq!(status, 200);
    assert_eq!(health["protocolVersion"], 1);
    assert!(health.get("users").is_none());

    let (status, _) = request(addr, get("/api/metrics", None)).await;
    assert_eq!(status, 404);

    let (status, me) = request(addr, get("/api/me", Some(&token))).await;
    assert_eq!(status, 200);
    assert_eq!(me["user"]["username"], "alice");

    let (status, _) = request(addr, get("/api/me", None)).await;
    assert_eq!(status, 401);

    let body = r#"{"name":"MacBook","platform":"test"}"#;
    let create = format!(
        "POST /api/devices HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (status, created) = request(addr, create).await;
    assert_eq!(status, 200);
    assert!(created["token"].as_str().unwrap().starts_with("pp_"));
    assert_eq!(created["device"]["name"], "MacBook");

    let (status, devices) = request(addr, get("/api/devices", Some(&token))).await;
    assert_eq!(status, 200);
    assert_eq!(devices["devices"].as_array().unwrap().len(), 1);

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn delete_session_is_sticky_against_agent_hello() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-http-delete-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let user = store.create_user("alice", None)?;
    let (token, _) = store.create_token(&user.id, "user", Some("test"), None)?;

    // Seed a live catalog row exactly the way agent hello lands one: a
    // conditional upsert fenced by the first relay connection.
    let device_id = "device-1";
    let local_id = "s1";
    let session_id = format!("{device_id}:{local_id}");
    let descriptor = SessionDescriptor {
        id: local_id.to_owned(),
        label: Some("seed".to_owned()),
        ..SessionDescriptor::default()
    };
    let seeded =
        store.upsert_session_if_current(&user.id, device_id, store.writer(1), &descriptor, true)?;
    assert!(
        matches!(seeded, SessionWriteOutcome::Written { .. }),
        "seed upsert must land: {seeded:?}"
    );
    assert!(store.get_session(&user.id, &session_id)?.is_some());

    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = http::serve(listener, state).await;
    });

    let path = format!("/api/sessions/{session_id}");
    let (status, body) = request(addr, delete(&path, Some(&token))).await;
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);

    // A user delete is idempotent at the store but reported as 404 by the
    // HTTP surface: the row is already gone from the client's perspective.
    let (status, body) = request(addr, delete(&path, Some(&token))).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "session-not-found");

    // Agent hello on a newer connection must not resurrect the row: the
    // `UserDeleted` tombstone is sticky even for a writer above the fence.
    let hello =
        store.upsert_session_if_current(&user.id, device_id, store.writer(2), &descriptor, true)?;
    assert!(
        matches!(
            hello,
            SessionWriteOutcome::Discarded(SessionDiscardReason::Deleted)
        ),
        "agent hello must be discarded as Deleted: {hello:?}"
    );
    assert!(
        store.get_session(&user.id, &session_id)?.is_none(),
        "session must stay deleted in the catalog"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn static_assets_revalidate_with_etag() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-static-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
    let state = AppState::new(config, store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = http::serve(listener, state).await;
    });

    let (status, head, body) = raw_request(addr, get("/app/state.js", None)).await;
    assert_eq!(status, 200);
    assert!(body.contains("showLocalCommands"));
    assert_eq!(
        header_value(&head, "cache-control").as_deref(),
        Some("no-cache")
    );
    let etag = header_value(&head, "etag").expect("etag header");
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert_eq!(etag.len(), 18);

    let conditional = format!(
        "GET /app/state.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         If-None-Match: {etag}\r\n\r\n"
    );
    let (status, head, body) = raw_request(addr, conditional).await;
    assert_eq!(status, 304);
    assert!(body.is_empty());
    assert_eq!(header_value(&head, "etag").as_deref(), Some(etag.as_str()));

    let wildcard = "GET /app/state.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
                    If-None-Match: *\r\n\r\n";
    let (status, _, _) = raw_request(addr, wildcard.to_string()).await;
    assert_eq!(status, 304);

    // A CDN may hand the client a weak form of our strong validator; RFC 9110
    // If-None-Match uses weak comparison, so it must still revalidate.
    let weak = format!(
        "GET /app/state.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         If-None-Match: W/{etag}\r\n\r\n"
    );
    let (status, _, body) = raw_request(addr, weak).await;
    assert_eq!(status, 304);
    assert!(body.is_empty());

    let (status, head, body) = raw_request(addr, get("/missing-asset.js", None)).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("<html") || body.contains("<!doctype") || body.contains("<!DOCTYPE"),
        "fallback should serve the shell"
    );
    assert_eq!(
        header_value(&head, "cache-control").as_deref(),
        Some("no-store")
    );
    assert!(header_value(&head, "etag").is_none());

    server.abort();
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
