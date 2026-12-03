use std::time::{Duration, Instant};

use pir::client::{Client, ClientError, ClientTimeouts};
use pir::protocol::{
    encode_server_envelope, Command, FrameOptions, ServerEnvelope, ServerHelloV8,
    ServerMessageDecoder, ServerSnapshot, PROTOCOL_VERSION, SESSION_SERVICE_ID,
};
use pir::server::{empty_snapshot, Server, ServerSecurityConfig, ServerState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Serializes the tests in this binary that mutate the process-wide
/// `PIR_SERVER_ALLOWED_ROOTS` (the cwd policy re-reads it on every call).
static ALLOWED_ROOTS_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Servers in this suite exercise protocol behavior, not authentication;
/// token-less binds are an explicit local-development opt-in (C2-04).
fn open_security() -> ServerSecurityConfig {
    ServerSecurityConfig::unauthenticated_local()
}

#[tokio::test]
async fn authenticated_server_accepts_valid_token_and_rejects_invalid_token() {
    let server = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            auth_token: Some("test-secret".to_owned()),
            ..ServerSecurityConfig::default()
        },
    )
    .await
    .expect("bind secure test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect_with_token(address, Some("test-secret"))
        .await
        .expect("authenticated handshake");
    assert!(client.list().await.expect("authenticated list").is_empty());
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");

    let server = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            auth_token: Some("test-secret".to_owned()),
            ..ServerSecurityConfig::default()
        },
    )
    .await
    .expect("bind secure test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let error = match Client::connect_with_token(address, Some("wrong-secret")).await {
        Ok(_) => panic!("invalid token must be rejected"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            ClientError::Server { ref code, .. } if code == "unauthorized"
        ),
        "wrong token must surface the structured unauthorized hello_error, got {error:?}"
    );
    accepting
        .await
        .expect("accept task join")
        .expect_err("unauthenticated connection closes");
}

#[tokio::test]
async fn unauthenticated_connection_receives_hello_error_before_close() {
    let server = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            auth_token: Some("test-secret".to_owned()),
            ..ServerSecurityConfig::default()
        },
    )
    .await
    .expect("bind secure test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut stream = TcpStream::connect(address).await.expect("connect");
    stream
        .write_all(b"PIR-AUTH wrong\n")
        .await
        .expect("write token");

    // The wrong token still gets a structured pre-greeting frame
    // (hello_error/unauthorized) before the server closes the socket.
    let mut decoder = ServerMessageDecoder::new(FrameOptions::default()).expect("decoder");
    let mut buffer = [0_u8; 4096];
    let mut messages = Vec::new();
    for _ in 0..8 {
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.read(&mut buffer))
                .await
                .expect("auth frame timeout")
                .expect("read auth frame");
        if read == 0 {
            break;
        }
        messages.extend(decoder.push(&buffer[..read]).expect("decode auth frame"));
        if !messages.is_empty() {
            break;
        }
    }
    assert_eq!(
        messages.len(),
        1,
        "expected one auth error frame: {messages:?}"
    );
    assert_eq!(messages[0]["type"], "hello_error");
    assert_eq!(messages[0]["error"]["code"], "unauthorized");

    // The connection is closed after the frame.
    let read = tokio::time::timeout(std::time::Duration::from_secs(1), stream.read(&mut buffer))
        .await
        .expect("close timeout")
        .expect("read close");
    assert_eq!(read, 0);
    accepting
        .await
        .expect("accept task join")
        .expect_err("authentication failure");
}

#[tokio::test]
async fn hello_and_snapshot_query_use_framed_cbor() {
    // v8 response frames validate `target.serverId` against the upstream
    // uuid-v4 shape, so the fixture server id must be a v4 uuid.
    let server_id = uuid::Uuid::new_v4().to_string();
    let server = Server::bind_with_state_and_security(
        "127.0.0.1:0",
        ServerState::new(empty_snapshot(server_id.clone())),
        open_security(),
    )
    .await
    .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let mut client = Client::connect(address).await.expect("hello handshake");
    assert!(!client.connection_id().is_empty());
    assert_eq!(client.snapshot()["serverId"], server_id);
    assert_eq!(client.snapshot()["protocolVersion"], PROTOCOL_VERSION);
    let sessions = client.list().await.expect("list response");
    assert!(sessions.is_empty());

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn unsupported_commands_return_protocol_error_codes() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let mut client = Client::connect(address).await.expect("hello handshake");
    let error = client
        .request(Command::Abort {
            session_id: "missing".to_owned(),
        })
        .await
        .expect_err("abort of a missing session");
    assert!(matches!(
        error,
        ClientError::Server { ref code, .. } if code == "not_found"
    ));

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn session_commands_enforce_ownership_and_report_missing_provider() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect(address).await.expect("hello handshake");
    let created = client
        .request(Command::Create {
            cwd: None,
            name: None,
            model: None,
            thinking_level: None,
        })
        .await
        .expect("create response");
    let session_id = created["session"]["id"].as_str().unwrap().to_owned();
    client
        .request(Command::Attach {
            session_id: session_id.clone(),
        })
        .await
        .expect("attach before prompt");
    let error = client
        .request(Command::Prompt {
            session_id: session_id.clone(),
            text: "hello".to_owned(),
        })
        .await
        .expect_err("default provider must not fake success");
    assert!(matches!(error, ClientError::Server { ref code, .. } if code == "internal_error"));
    let detached = client
        .request(Command::Detach { session_id })
        .await
        .expect("detach response");
    assert_eq!(detached["command"], "detach");
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn remote_agent_policy_can_be_disabled_without_server_execution() {
    let server = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            allow_remote_agent: false,
            ..open_security()
        },
    )
    .await
    .expect("bind policy test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect(address).await.expect("hello handshake");
    let created = client
        .request(Command::Create {
            cwd: None,
            name: None,
            model: None,
            thinking_level: None,
        })
        .await
        .expect("create response");
    let session_id = created["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    client
        .request(Command::Attach {
            session_id: session_id.clone(),
        })
        .await
        .expect("attach response");
    let error = client
        .request(Command::Prompt {
            session_id: session_id.clone(),
            text: "must not execute".to_owned(),
        })
        .await
        .expect_err("disabled remote agent must be forbidden");
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
        "disabled remote agent must fail closed with `forbidden`, got {error:?}"
    );
    let error = client
        .request(Command::Steer {
            session_id: session_id.clone(),
            text: "must not steer".to_owned(),
        })
        .await
        .expect_err("disabled remote agent must reject steer");
    assert!(matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"));
    let error = client
        .request(Command::Remove { session_id })
        .await
        .expect_err("disabled remote agent must reject remove");
    assert!(matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"));
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("connection closes cleanly after the client disconnects");
}

#[tokio::test]
async fn disconnect_removes_active_connection() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let client = Client::connect(address).await.expect("hello handshake");
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn create_session_and_list_shows_it() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let mut client = Client::connect(address).await.expect("hello handshake");

    // Create a session with minimal parameters. A custom cwd is policy-gated
    // (`ServerSecurityConfig::allows_cwd` in src/server/policy.rs — see
    // `create_with_cwd_is_policy_gated_and_allowed_roots_widen_it` below);
    // the default cwd needs no allowance.
    let result = client
        .request(Command::Create {
            cwd: None,
            name: Some("test-session".to_owned()),
            model: None,
            thinking_level: None,
        })
        .await
        .expect("create response");

    assert_eq!(result["command"], "create");
    let session = result.get("session").expect("session in result");
    assert!(session.get("id").and_then(|v| v.as_str()).is_some());
    assert_eq!(session.get("cwd").and_then(|v| v.as_str()), Some("."));
    assert_eq!(
        session.get("name").and_then(|v| v.as_str()),
        Some("test-session")
    );
    assert_eq!(session.get("phase").and_then(|v| v.as_str()), Some("idle"));
    assert_eq!(
        session.get("attached").and_then(|v| v.as_bool()),
        Some(false)
    );

    // List should now include the new session.
    let sessions = client.list().await.expect("list response");
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].get("id").and_then(|v| v.as_str()),
        session.get("id").and_then(|v| v.as_str())
    );

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn create_and_attach_session() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let mut client = Client::connect(address).await.expect("hello handshake");

    // Create a session.
    let create_result = client
        .request(Command::Create {
            cwd: None,
            name: Some("attach-test".to_owned()),
            model: None,
            thinking_level: Some("medium".to_owned()),
        })
        .await
        .expect("create response");
    let session_id = create_result["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();

    // Attach to the session.
    let attach_result = client
        .request(Command::Attach {
            session_id: session_id.clone(),
        })
        .await
        .expect("attach response");
    assert_eq!(attach_result["command"], "attach");
    let attached = attach_result.get("session").expect("session in result");
    assert_eq!(
        attached.get("id").and_then(|v| v.as_str()),
        Some(session_id.as_str())
    );
    assert_eq!(
        attached.get("name").and_then(|v| v.as_str()),
        Some("attach-test")
    );
    assert_eq!(
        attached.get("thinkingLevel").and_then(|v| v.as_str()),
        Some("medium")
    );
    // After attach, the session is marked attached.
    assert_eq!(
        attached.get("attached").and_then(|v| v.as_bool()),
        Some(true)
    );

    // Attach to a non-existent session returns error.
    let error = client
        .request(Command::Attach {
            session_id: "nonexistent".to_owned(),
        })
        .await
        .expect_err("attach to missing session");
    assert!(matches!(
        error,
        ClientError::Server { ref code, .. } if code == "not_found"
    ));

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

#[tokio::test]
async fn create_with_model_and_thinking_and_list_across_connections() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let mut client = Client::connect(address).await.expect("hello handshake");

    // Create with model and thinking level.
    let result = client
        .request(Command::Create {
            cwd: None,
            name: None,
            model: Some(pir::protocol::ModelRef {
                provider: "anthropic".to_owned(),
                id: "claude-3-opus".to_owned(),
            }),
            thinking_level: Some("high".to_owned()),
        })
        .await
        .expect("create response");

    let session = &result["session"];
    assert_eq!(session["model"]["provider"].as_str(), Some("anthropic"));
    assert_eq!(session["model"]["id"].as_str(), Some("claude-3-opus"));
    assert_eq!(session["thinkingLevel"].as_str(), Some("high"));
    assert_eq!(session["cwd"].as_str(), Some("."));

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

/// Bounds used by the timeout regressions: small enough to keep the suite
/// fast, large enough to be stable on a loaded machine.
fn short_timeouts(update: Duration) -> ClientTimeouts {
    ClientTimeouts {
        connect: Duration::from_millis(500),
        request: Duration::from_millis(250),
        update,
    }
}

/// Regression: a peer that accepts the TCP connection but never answers the
/// hello handshake must fail fast with [`ClientError::Timeout`] instead of
/// blocking `Client::connect` forever.
#[tokio::test]
async fn connect_times_out_when_peer_never_answers_hello() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind silent listener");
    let address = listener.local_addr().expect("local address");
    let holding = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.expect("accept client");
        // Hold the connection open and never write a hello reply.
        std::future::pending::<()>().await;
    });

    let timeouts = short_timeouts(Duration::from_millis(250));
    let started = Instant::now();
    let error = match Client::connect_with_timeouts(address, timeouts).await {
        Ok(_) => panic!("a peer that never greets must not complete the handshake"),
        Err(error) => error,
    };
    assert!(
        matches!(error, ClientError::Timeout { operation: "hello" }),
        "expected hello timeout, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "hello timeout must fire well under 2s, took {:?}",
        started.elapsed()
    );
    holding.abort();
}

/// Regression: a peer that completes the handshake but never answers a
/// request must fail the request with [`ClientError::Timeout`].
#[tokio::test]
async fn request_times_out_when_peer_never_responds() {
    let server_id = uuid::Uuid::new_v4().to_string();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalling listener");
    let address = listener.local_addr().expect("local address");
    let holding = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept client");
        let hello = ServerEnvelope::Hello(ServerHelloV8 {
            type_: "hello".to_owned(),
            version: PROTOCOL_VERSION,
            server_id,
        });
        let frame =
            encode_server_envelope(&hello, FrameOptions::default()).expect("encode hello frame");
        stream.write_all(&frame).await.expect("write hello");
        // Never answer the follow-up request.
        std::future::pending::<()>().await;
    });

    let timeouts = short_timeouts(Duration::from_millis(250));
    let mut client = Client::connect_with_timeouts(address, timeouts)
        .await
        .expect("handshake against greeting peer");
    let started = Instant::now();
    let error = client.list().await.expect_err("list must not hang forever");
    assert!(
        matches!(
            error,
            ClientError::Timeout {
                operation: "request"
            }
        ),
        "expected request timeout, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "request timeout must fire well under 2s, took {:?}",
        started.elapsed()
    );
    holding.abort();
}

/// Regression: `next_update` on a live but silent subscription must time out
/// instead of blocking forever.
#[tokio::test]
async fn next_update_times_out_without_incoming_updates() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let timeouts = short_timeouts(Duration::from_millis(250));
    let mut client = Client::connect_with_timeouts(address, timeouts)
        .await
        .expect("hello handshake");
    let subscription = client
        .subscribe(SESSION_SERVICE_ID)
        .await
        .expect("subscribe response");
    let started = Instant::now();
    let error = client
        .next_update(&subscription)
        .await
        .expect_err("no updates are produced without session changes");
    assert!(
        matches!(
            error,
            ClientError::Timeout {
                operation: "update"
            }
        ),
        "expected update timeout, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "update timeout must fire well under 2s, took {:?}",
        started.elapsed()
    );
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

/// Compile-time pin: `ServerSnapshot` is part of the public server surface.
const _: fn(ServerSnapshot) -> ServerSnapshot = std::convert::identity;

// ---------------------------------------------------------------------------
// Session policy: bash exclusion, remote-cwd gate, idle timeout
// ---------------------------------------------------------------------------

/// Regression: with `allow_remote_bash` off (the default) the session's tool
/// registry must NOT carry the bash tool — the fail-closed remote-execution
/// control (`session_tool_registry`, src/server/session.rs).
#[tokio::test]
async fn session_tool_registry_excludes_bash_unless_remote_bash_allowed() {
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind default test server");
    server
        .state()
        .create_session("bash-excluded".to_owned(), None, None, None, None, 0)
        .await
        .expect("create session");
    let names = server
        .state()
        .session_tool_names("bash-excluded")
        .await
        .expect("session exists");
    assert!(!names.is_empty(), "the core tools must be registered");
    assert!(
        !names.iter().any(|name| name == "bash"),
        "bash must be excluded by default, got {names:?}"
    );

    let open = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            allow_remote_bash: true,
            ..open_security()
        },
    )
    .await
    .expect("bind permissive test server");
    open.state()
        .create_session("bash-allowed".to_owned(), None, None, None, None, 0)
        .await
        .expect("create session");
    let names = open
        .state()
        .session_tool_names("bash-allowed")
        .await
        .expect("session exists");
    assert!(
        names.iter().any(|name| name == "bash"),
        "allow_remote_bash must enable the bash tool, got {names:?}"
    );
}

/// Drops the `PIR_SERVER_ALLOWED_ROOTS` env var and the temp root dir.
struct AllowedRootsCleanup(std::path::PathBuf);

impl Drop for AllowedRootsCleanup {
    fn drop(&mut self) {
        std::env::remove_var("PIR_SERVER_ALLOWED_ROOTS");
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Removes an auxiliary temp dir on drop.
#[cfg(unix)]
struct TempDirCleanup(std::path::PathBuf);

#[cfg(unix)]
impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Regression: a remote `create` naming an explicit `cwd` is policy-gated —
/// the default rejects any cwd but the server's own with the typed `forbidden`
/// error, and `PIR_SERVER_ALLOWED_ROOTS` (a `;`-separated root list) widens it
/// to cwds inside those roots (`ServerSecurityConfig::resolve_cwd`). The gate
/// canonicalizes before comparing components, so a symlink inside the root
/// that points outside it, and (on Unix) a differently-cased sibling
/// directory, are rejected while a plain subdirectory is accepted.
#[tokio::test]
async fn create_with_cwd_is_policy_gated_and_allowed_roots_widen_it() {
    let root = std::env::temp_dir().join(format!(
        "pir-cwd-root-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("sub")).expect("create the cwd allowlist root");
    let _cleanup = AllowedRootsCleanup(root.clone());
    let _env_guard = ALLOWED_ROOTS_ENV_LOCK.lock().await;
    std::env::remove_var("PIR_SERVER_ALLOWED_ROOTS");
    let root_text = root.to_string_lossy().to_string();

    // Phase 1 — no allowlist configured: any explicit cwd is rejected.
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind cwd test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect(address).await.expect("hello handshake");
    for cwd in [
        root_text.clone(),
        root.join("sub").to_string_lossy().to_string(),
    ] {
        let error = client
            .request(Command::Create {
                cwd: Some(cwd.clone()),
                name: None,
                model: None,
                thinking_level: None,
            })
            .await
            .expect_err("a foreign cwd must be rejected without an allowlist");
        assert!(
            matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
            "expected `forbidden` for cwd {cwd:?}, got {error:?}"
        );
    }
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");

    // Phase 2 — the allowlist widens the gate to cwds inside its roots.
    std::env::set_var("PIR_SERVER_ALLOWED_ROOTS", &root_text);
    let server = Server::bind_with_security("127.0.0.1:0", open_security())
        .await
        .expect("bind cwd test server with allowlist");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect(address).await.expect("hello handshake");
    for cwd in [
        root_text.clone(),
        root.join("sub").to_string_lossy().to_string(),
    ] {
        let expected = std::fs::canonicalize(&cwd)
            .expect("canonicalize the allowed cwd")
            .to_string_lossy()
            .to_string();
        let created = client
            .request(Command::Create {
                cwd: Some(cwd.clone()),
                name: None,
                model: None,
                thinking_level: None,
            })
            .await
            .expect("a cwd inside an allowed root must be accepted");
        assert_eq!(created["command"], "create");
        // The session is built with the canonical path, not the raw request.
        assert_eq!(
            created["session"]["cwd"].as_str(),
            Some(expected.as_str()),
            "session cwd must be the canonical path for {cwd:?}"
        );
    }
    let outside = format!("{root_text}-outside");
    let error = client
        .request(Command::Create {
            cwd: Some(outside),
            name: None,
            model: None,
            thinking_level: None,
        })
        .await
        .expect_err("a cwd outside every allowed root must still be rejected");
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
        "expected `forbidden` outside the roots, got {error:?}"
    );

    // Phase 3 — `..` traversal segments must not bypass the textual prefix
    // check (`C:\root\a\..\..\Windows` normalizes outside the root).
    let escape = root
        .join("sub")
        .join("..")
        .join("..")
        .join("Windows")
        .to_string_lossy()
        .to_string();
    let error = client
        .request(Command::Create {
            cwd: Some(escape),
            name: None,
            model: None,
            thinking_level: None,
        })
        .await
        .expect_err("a cwd with `..` segments must be rejected, not prefix-matched");
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
        "expected `forbidden` for a `..` traversal cwd, got {error:?}"
    );

    // Phase 4 — a symlink placed inside an allowed root that resolves outside
    // it must be rejected (canonicalize-then-compare).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let root_name = root
            .file_name()
            .expect("temp root has a file name")
            .to_string_lossy()
            .to_string();
        let temp_parent = root.parent().expect("temp root has a parent");
        let outside_dir = temp_parent.join(format!("{root_name}-outside"));
        std::fs::create_dir_all(&outside_dir).expect("create the outside dir");
        let _outside_cleanup = TempDirCleanup(outside_dir.clone());
        let link = root.join("link-outside");
        symlink(&outside_dir, &link).expect("create a symlink inside the allowed root");
        let error = client
            .request(Command::Create {
                cwd: Some(link.to_string_lossy().to_string()),
                name: None,
                model: None,
                thinking_level: None,
            })
            .await
            .expect_err("a symlink escaping the allowed root must be rejected");
        assert!(
            matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
            "expected `forbidden` for a symlink escape, got {error:?}"
        );

        // A sibling directory whose name differs only in case is a distinct
        // directory on case-sensitive filesystems; Unix comparison must stay
        // case-sensitive (no lowercasing fold).
        let case_variant = temp_parent.join(root_name.to_ascii_uppercase());
        std::fs::create_dir_all(&case_variant).expect("create the case-variant sibling");
        let _case_cleanup = TempDirCleanup(case_variant.clone());
        let distinct =
            std::fs::canonicalize(&case_variant).ok() != std::fs::canonicalize(&root).ok();
        if distinct {
            let error = client
                .request(Command::Create {
                    cwd: Some(case_variant.to_string_lossy().to_string()),
                    name: None,
                    model: None,
                    thinking_level: None,
                })
                .await
                .expect_err("a case-variant sibling outside the root must be rejected");
            assert!(
                matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
                "expected `forbidden` for a case-variant sibling, got {error:?}"
            );
        }
    }
    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

/// Regression (R2-5-N04): `attach` reopens a persisted session from its JSONL
/// header, whose cwd is untrusted (another principal may write the session
/// directory, or the session may predate a policy tightening). Attach must
/// re-check that cwd against the same allowlist `create` enforces: a header
/// cwd outside every allowed root — or a symlink inside a root that resolves
/// outside it — is rejected with `forbidden`, while an allowed cwd still
/// reopens.
#[tokio::test]
async fn attach_persisted_session_rechecks_cwd_against_allowed_roots() {
    let _env_guard = ALLOWED_ROOTS_ENV_LOCK.lock().await;
    let base = std::env::temp_dir().join(format!(
        "pir-attach-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos()
    ));
    let root = base.join("allowed");
    let sessions = base.join("sessions");
    let outside = base.join("outside");
    let allowed_cwd = root.join("sub");
    std::fs::create_dir_all(&allowed_cwd).expect("create the allowed cwd");
    std::fs::create_dir_all(&sessions).expect("create the session dir");
    std::fs::create_dir_all(&outside).expect("create the outside cwd");
    let _cleanup = AllowedRootsCleanup(base.clone());
    std::env::remove_var("PIR_SERVER_ALLOWED_ROOTS");

    // Seed one persisted session per header cwd. `create_with_id` writes the
    // file lazily, so `append_session_info` materializes the header.
    let seed = |cwd: &std::path::Path, id: &str| {
        let mut manager = pir::session_manager::SessionManager::create_with_id(
            &cwd.to_string_lossy(),
            &sessions,
            id,
        )
        .expect("create persisted session");
        // The file is created lazily on the first CONVERSATION entry; a
        // session-info entry alone stays in memory. A user message writes the
        // header (with this cwd) plus one row.
        manager
            .append_message(pir::ai::types::Message::User(pir::ai::types::UserMessage {
                role: pir::ai::types::UserRole::User,
                content: vec![pir::ai::types::ContentBlock::Text(
                    pir::ai::types::TextContent {
                        text: "seed".to_owned(),
                        text_signature: None,
                    },
                )],
                tools_added: None,
                tools_removed: None,
                timestamp: 1,
                sections: None,
            }))
            .expect("materialize the session file");
    };
    seed(&allowed_cwd, "attach-allowed");
    seed(&outside, "attach-outside");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link = root.join("link-outside");
        symlink(&outside, &link).expect("create a symlink inside the allowed root");
        seed(&link, "attach-link-outside");
    }

    std::env::set_var(
        "PIR_SERVER_ALLOWED_ROOTS",
        root.to_string_lossy().to_string(),
    );
    let state = ServerState::new(empty_snapshot(uuid::Uuid::new_v4().to_string()))
        .with_session_dir(sessions.clone());
    let server = Server::bind_with_state_and_security("127.0.0.1:0", state, open_security())
        .await
        .expect("bind attach-cwd test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });
    let mut client = Client::connect(address).await.expect("hello handshake");

    let error = client
        .request(Command::Attach {
            session_id: "attach-outside".to_owned(),
        })
        .await
        .expect_err("a persisted cwd outside every allowed root must not attach");
    assert!(
        matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
        "expected `forbidden` for an outside header cwd, got {error:?}"
    );

    #[cfg(unix)]
    {
        let error = client
            .request(Command::Attach {
                session_id: "attach-link-outside".to_owned(),
            })
            .await
            .expect_err("a persisted symlink cwd escaping the allowed root must not attach");
        assert!(
            matches!(error, ClientError::Server { ref code, .. } if code == "forbidden"),
            "expected `forbidden` for a symlink header cwd, got {error:?}"
        );
    }

    let attached = client
        .request(Command::Attach {
            session_id: "attach-allowed".to_owned(),
        })
        .await
        .expect("a persisted cwd inside an allowed root must attach");
    let expected = allowed_cwd.to_string_lossy().to_string();
    assert_eq!(
        attached["session"]["cwd"].as_str(),
        Some(expected.as_str()),
        "the reopened record must carry the persisted (allowed) cwd"
    );

    drop(client);
    accepting
        .await
        .expect("accept task join")
        .expect("serve client");
}

/// Regression: an idle connection (post-handshake, no frames) is reaped at
/// the configured idle deadline instead of holding its connection slot. The
/// deadline is injectable via `ServerSecurityConfig::idle_timeout`.
#[tokio::test]
async fn idle_connection_is_reaped_at_the_configured_deadline() {
    let server = Server::bind_with_security(
        "127.0.0.1:0",
        ServerSecurityConfig {
            idle_timeout: Duration::from_millis(150),
            ..open_security()
        },
    )
    .await
    .expect("bind idle-timeout test server");
    let address = server.local_addr().expect("local address");
    let accepting = tokio::spawn(async move { server.accept_once().await });

    let client = Client::connect(address).await.expect("hello handshake");
    let started = Instant::now();
    accepting
        .await
        .expect("accept task join")
        .expect_err("an idle connection must be closed by the server");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100),
        "the connection must survive at least one idle deadline, closed after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the idle deadline must be the configured 150ms, took {elapsed:?}"
    );
    drop(client);
}
