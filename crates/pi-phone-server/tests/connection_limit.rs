//! Regression: inbound sockets must count against `max_connections` from the
//! moment the upgrade is accepted, not from the moment the agent registers via
//! `hello` (or a phone allocates a client).
//!
//! Before the fix the cap compared `registry.devices.len()` /
//! `registry.client_count()`, so every socket between `on_upgrade` and the
//! first `hello` was invisible: `agent_loop` parks an unauthenticated socket
//! for up to 10 s while the registry still reports zero devices, so N
//! pre-hello sockets were unbounded.

use std::time::Duration;

use pir_phone_server::config::Config;
use pir_phone_server::http;
use pir_phone_server::state::AppState;
use pir_phone_server::store::Store;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(
    addr: std::net::SocketAddr,
    path: &str,
    token: &str,
) -> anyhow::Result<Ws> {
    let mut request = format!("ws://{addr}{path}").into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    let (ws, _) = tokio_tungstenite::connect_async(request).await?;
    Ok(ws)
}

/// `Some((status, body))` for a rejected handshake, `None` when it was
/// accepted.
fn rejection(error: &anyhow::Error) -> Option<(u16, String)> {
    match error.downcast_ref::<tokio_tungstenite::tungstenite::Error>() {
        Some(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let body = response
                .body()
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default();
            Some((response.status().as_u16(), body))
        }
        _ => None,
    }
}

struct Fixture {
    dir: std::path::PathBuf,
    user_token: String,
    device_token: String,
    addr: std::net::SocketAddr,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start(max_connections: usize) -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("pir-phone-conn-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir)?;
        let user = store.create_user("alice", None)?;
        let device = store.create_device(&user.id, "device", None)?;
        let (device_token, _) =
            store.create_token(&user.id, "device", Some("test"), Some(&device.id))?;
        let (user_token, _) = store.create_token(&user.id, "user", Some("test"), None)?;
        let mut config = Config::load(dir.clone(), "127.0.0.1:0".parse()?, None, vec![])?;
        config.max_connections = max_connections;
        let state = AppState::new(config, store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = http::serve(listener, state).await;
        });
        Ok(Self {
            dir,
            user_token,
            device_token,
            addr,
            server,
        })
    }

    fn stop(self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(self.dir);
    }
}

/// Two authenticated agent sockets that never send `hello` occupy the whole
/// budget (the registry still counts zero devices), and the third upgrade is
/// refused with an explicit 429 `connection-limit`.
#[tokio::test]
async fn pre_hello_agent_sockets_count_against_the_cap() -> anyhow::Result<()> {
    let fixture = Fixture::start(2).await?;
    let mut idle = Vec::new();
    for _ in 0..2 {
        idle.push(connect(fixture.addr, "/agent", &fixture.device_token).await?);
    }

    let error = match connect(fixture.addr, "/agent", &fixture.device_token).await {
        Ok(_) => panic!("a third pre-hello socket must be refused while two are idle"),
        Err(error) => error,
    };
    let (status, body) = rejection(&error).expect("expected a handshake rejection");
    assert_eq!(status, 429, "over-cap upgrade must be refused with 429");
    assert!(
        body.contains("connection-limit"),
        "the rejection must name the limit, got: {body}"
    );

    // One closed socket frees exactly one slot again.
    idle.pop();
    let mut reopened = None;
    for _ in 0..100 {
        match connect(fixture.addr, "/agent", &fixture.device_token).await {
            Ok(ws) => {
                reopened = Some(ws);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    assert!(
        reopened.is_some(),
        "a released connection slot must be reusable"
    );

    fixture.stop();
    Ok(())
}

/// Phones and agents draw from the same budget: with both agent slots taken,
/// a client upgrade is refused the same way.
#[tokio::test]
async fn phone_sockets_share_the_agent_socket_budget() -> anyhow::Result<()> {
    let fixture = Fixture::start(2).await?;
    let _first = connect(fixture.addr, "/agent", &fixture.device_token).await?;
    let _second = connect(fixture.addr, "/agent", &fixture.device_token).await?;

    let error = match connect(fixture.addr, "/ws", &fixture.user_token).await {
        Ok(_) => panic!("a phone socket must not bypass the agent-held budget"),
        Err(error) => error,
    };
    let (status, body) = rejection(&error).expect("expected a handshake rejection");
    assert_eq!(status, 429);
    assert!(body.contains("connection-limit"), "got: {body}");

    fixture.stop();
    Ok(())
}
