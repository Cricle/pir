//! RFC 8291 `aes128gcm` wire-format check: encrypt through the relay's delivery
//! path and decrypt the body with the subscription's private key, proving the
//! salt/key-id/header layout a browser will parse.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use pir_phone_server::push::{encrypt, PushSubscription};
use sha2_11::Sha256;

/// Decrypt an `aes128gcm` body with the subscription's private key.
fn decrypt_for_test(body: &[u8], auth: &[u8], ua_secret: &SecretKey) -> Result<Vec<u8>, String> {
    if body.len() < 16 + 4 + 1 {
        return Err("body too short".to_owned());
    }
    let salt = &body[..16];
    let id_len = body[20] as usize;
    if body.len() < 21 + id_len {
        return Err("body truncated".to_owned());
    }
    let as_public =
        PublicKey::from_sec1_bytes(&body[21..21 + id_len]).map_err(|error| error.to_string())?;
    let ciphertext = &body[21 + id_len..];
    let shared = diffie_hellman(ua_secret.to_nonzero_scalar(), as_public.as_affine());
    let ua_public = ua_secret.public_key().to_sec1_point(false);
    let mut key_info = Vec::new();
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(ua_public.as_bytes());
    key_info.extend_from_slice(as_public.to_sec1_point(false).as_bytes());
    let mut ikm = [0_u8; 32];
    Hkdf::<Sha256>::new(Some(auth), shared.raw_secret_bytes().as_slice())
        .expand(&key_info, &mut ikm)
        .map_err(|error| error.to_string())?;
    let hkdf = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0_u8; 16];
    hkdf.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .map_err(|error| error.to_string())?;
    let mut nonce = [0_u8; 12];
    hkdf.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|error| error.to_string())?;
    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|error| error.to_string())?;
    let mut plaintext = cipher
        .decrypt(&Nonce::from(nonce), ciphertext)
        .map_err(|error| error.to_string())?;
    if plaintext.last() == Some(&0x02) {
        plaintext.pop();
    }
    Ok(plaintext)
}

#[test]
fn aes128gcm_round_trip_matches_rfc8291_layout() {
    let mut ua_bytes = [0_u8; 32];
    getrandom::fill(&mut ua_bytes).unwrap();
    let ua_secret = SecretKey::from_slice(&ua_bytes).unwrap();
    let ua_public = ua_secret.public_key().to_sec1_point(false);
    let mut auth = [0_u8; 16];
    getrandom::fill(&mut auth).unwrap();
    let subscription = PushSubscription {
        endpoint: "https://push.example.test/send/abc".to_owned(),
        p256dh: URL_SAFE_NO_PAD.encode(ua_public.as_bytes()),
        auth: URL_SAFE_NO_PAD.encode(auth),
    };
    let payload = br#"{"title":"Approval needed","body":"Plan-A"}"#;
    let body = encrypt(&subscription, payload).unwrap();
    let decoded = decrypt_for_test(&body, &auth, &ua_secret).unwrap();
    assert_eq!(decoded, payload);
}

// ---------------------------------------------------------------------------
// Delivery hardening: endpoint validation, no redirects, no response-body
// echo (the endpoint is caller-supplied, so the relay must not be a generic
// POST proxy into internal services).
// ---------------------------------------------------------------------------

use std::path::PathBuf;
use std::time::Duration;

use pir_phone_server::push::{
    http_failure_message, push_http_client, redacted_endpoint, send, validate_push_endpoint,
    PushError, Vapid,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-push-security-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

async fn spawn_once(response: &'static [u8]) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock push service");
    let port = listener.local_addr().expect("local addr").port();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buffer = vec![0_u8; 4096];
        let read = socket.read(&mut buffer).await.unwrap_or(0);
        socket
            .write_all(response)
            .await
            .expect("write mock response");
        buffer[..read].to_vec()
    });
    (port, handle)
}

fn subscription(endpoint: String) -> PushSubscription {
    let mut ua_bytes = [0_u8; 32];
    getrandom::fill(&mut ua_bytes).unwrap();
    let ua_secret = SecretKey::from_slice(&ua_bytes).unwrap();
    let ua_public = ua_secret.public_key().to_sec1_point(false);
    let mut auth = [0_u8; 16];
    getrandom::fill(&mut auth).unwrap();
    PushSubscription {
        endpoint,
        p256dh: URL_SAFE_NO_PAD.encode(ua_public.as_bytes()),
        auth: URL_SAFE_NO_PAD.encode(auth),
    }
}

#[test]
fn push_endpoint_validation_rejects_userinfo_and_internal_hosts() {
    // Userinfo tricks: the URL host is 10.0.0.5, not localhost.
    assert!(validate_push_endpoint("http://localhost@10.0.0.5/x").is_err());
    assert!(validate_push_endpoint("http://localhost:8080@127.0.0.1:9/x").is_err());
    // Prefix tricks are not loopback hosts.
    assert!(validate_push_endpoint("http://localhost.evil.tld/x").is_err());
    assert!(validate_push_endpoint("http://127.0.0.1.evil.tld/x").is_err());
    // Loopback / private literals are not valid https targets.
    assert!(validate_push_endpoint("https://127.0.0.1/x").is_err());
    assert!(validate_push_endpoint("https://localhost/x").is_err());
    assert!(validate_push_endpoint("https://[::1]/x").is_err());
    assert!(validate_push_endpoint("https://192.168.1.4/x").is_err());
    // IPv4-mapped/compatible IPv6 literals must be judged as their IPv4
    // address, and a fully-qualified trailing dot is still loopback.
    assert!(validate_push_endpoint("https://[::ffff:127.0.0.1]/x").is_err());
    assert!(validate_push_endpoint("https://[::ffff:169.254.169.254]/x").is_err());
    assert!(validate_push_endpoint("https://[::ffff:10.0.0.5]/x").is_err());
    assert!(validate_push_endpoint("https://localhost./x").is_err());
    assert!(validate_push_endpoint("ftp://example.com/x").is_err());
    // The real shapes still pass.
    assert!(validate_push_endpoint("https://updates.push.services.mozilla.com/x").is_ok());
    assert!(validate_push_endpoint("http://localhost:8080/x").is_ok());
    assert!(validate_push_endpoint("http://127.0.0.1:9/x").is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn push_delivery_does_not_follow_redirects() {
    // The redirect target: if the client follows the 302 it will connect here.
    let target = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind redirect target");
    let target_port = target.local_addr().expect("target addr").port();
    let response: &'static [u8] = Box::leak(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
        .into_boxed_slice(),
    );
    let (port, server) = spawn_once(response).await;

    let dir = temp_dir("redirect");
    let vapid = Vapid::load_or_generate(&dir).expect("vapid");
    let client = push_http_client().expect("push client");
    let error = send(
        &client,
        &vapid,
        &subscription(format!("http://127.0.0.1:{port}/push")),
        b"payload",
    )
    .await
    .expect_err("a 302 is not success");
    assert!(
        matches!(error, PushError::Status(302)),
        "expected Status(302), got {error}"
    );
    server.await.expect("mock server");

    let followed = tokio::time::timeout(Duration::from_millis(300), target.accept()).await;
    assert!(
        followed.is_err(),
        "the push client must not follow a redirect into another host"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn push_error_never_carries_the_remote_response_body() {
    let response: &'static [u8] = b"HTTP/1.1 500 Internal Server Error\r\n\
        Content-Length: 16\r\nConnection: close\r\n\r\nSECRET-INTERNAL!";
    let (port, server) = spawn_once(response).await;

    let dir = temp_dir("no-echo");
    let vapid = Vapid::load_or_generate(&dir).expect("vapid");
    let client = push_http_client().expect("push client");
    let error = send(
        &client,
        &vapid,
        &subscription(format!("http://127.0.0.1:{port}/push")),
        b"payload",
    )
    .await
    .expect_err("a 500 is not success");
    server.await.expect("mock server");
    assert!(
        matches!(error, PushError::Status(500)),
        "expected Status(500), got {error}"
    );
    let text = error.to_string();
    assert_eq!(text, "push service returned HTTP 500");
    assert!(
        !text.contains("SECRET-INTERNAL"),
        "the target's response body must never reach lastError/API clients"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `lastError` and DEBUG logs must never contain the endpoint path/query: it
/// is the push service capability. The reqwest error is classified instead of
/// formatted (its `Display` embeds the full URL).
#[tokio::test(flavor = "current_thread")]
async fn push_http_error_text_never_carries_the_endpoint_capability() {
    let endpoint = "https://example.invalid/push?token=SECRET";
    assert_eq!(redacted_endpoint(endpoint), "example.invalid");
    assert_eq!(
        redacted_endpoint("not a url"),
        "push endpoint (unparseable)"
    );

    // An unparseable URL makes reqwest fail in the builder, so no socket or
    // DNS lookup happens: this exercises the conversion offline.
    let error = reqwest::Client::new()
        .post("ht!tp://unparseable")
        .send()
        .await
        .expect_err("an unparseable request URL must fail before I/O");
    let message = http_failure_message(endpoint, &error);
    assert_eq!(message, "request failed contacting example.invalid");
    assert!(!message.contains("SECRET"));
    assert!(!message.contains("token"));
    assert!(!message.contains("/push"));
}

/// Revoking a token must purge the push subscriptions that token registered:
/// otherwise a lost/revoked phone keeps receiving session titles and approval
/// text through its still-installed browser subscription.
#[test]
fn revoking_a_token_purges_its_push_subscriptions() -> anyhow::Result<()> {
    use pir_phone_server::store::Store;

    let dir = temp_dir("token-purge");
    let store = Store::open(&dir)?;
    let user = store.create_user("push-user", None)?;
    let (_, phone_token) = store.create_token(&user.id, "user", Some("phone"), None)?;
    let (_, tablet_token) = store.create_token(&user.id, "user", Some("tablet"), None)?;
    store.upsert_push_subscription(
        &user.id,
        Some(&phone_token.id),
        "https://push.example.test/phone",
        "p256dh",
        "auth",
    )?;
    store.upsert_push_subscription(
        &user.id,
        Some(&tablet_token.id),
        "https://push.example.test/tablet",
        "p256dh",
        "auth",
    )?;
    assert_eq!(store.list_push_subscriptions(&user.id)?.len(), 2);

    assert!(store.revoke_token(&user.id, &phone_token.id)?);
    let rows = store.list_push_subscriptions(&user.id)?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].endpoint, "https://push.example.test/tablet");

    assert!(store.revoke_token(&user.id, &tablet_token.id)?);
    assert!(store.list_push_subscriptions(&user.id)?.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The produced body must advertise the RFC 8188/8291 layout the receiver
/// parses: a 16-byte salt, the 4096-byte record size, a 65-byte uncompressed
/// application-server key, and a last-record `0x02` delimiter.
#[test]
fn aes128gcm_body_advertises_the_rfc8291_layout() {
    let mut ua_bytes = [0_u8; 32];
    getrandom::fill(&mut ua_bytes).expect("ua key");
    let ua_secret = SecretKey::from_slice(&ua_bytes).expect("ua secret");
    let ua_public = ua_secret.public_key().to_sec1_point(false);
    let mut auth = [0_u8; 16];
    getrandom::fill(&mut auth).expect("auth secret");
    let subscription = PushSubscription {
        endpoint: "https://push.example/subscription".to_owned(),
        p256dh: URL_SAFE_NO_PAD.encode(ua_public.as_bytes()),
        auth: URL_SAFE_NO_PAD.encode(auth),
    };
    let payload = br#"{"title":"hi","body":"there"}"#;
    let body = pir_phone_server::push::encrypt(&subscription, payload).expect("encrypt");
    assert!(body.len() > 21 + 65, "body too short: {}", body.len());

    let salt = &body[0..16];
    let record_size = u32::from_be_bytes(body[16..20].try_into().expect("record size"));
    assert_eq!(record_size, 4096, "the advertised record size");
    let id_len = body[20] as usize;
    assert_eq!(id_len, 65, "one uncompressed P-256 point");
    let as_public_bytes = &body[21..21 + id_len];
    let as_public = PublicKey::from_sec1_bytes(as_public_bytes).expect("as public");
    let ciphertext = &body[21 + id_len..];

    let shared = diffie_hellman(ua_secret.to_nonzero_scalar(), as_public.as_affine());
    let mut key_info = Vec::new();
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(ua_public.as_bytes());
    key_info.extend_from_slice(as_public_bytes);
    let hkdf = Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes().as_slice());
    let mut ikm = [0_u8; 32];
    hkdf.expand(&key_info, &mut ikm).expect("ikm");
    let hkdf = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0_u8; 16];
    hkdf.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .expect("cek");
    let mut nonce = [0_u8; 12];
    hkdf.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .expect("nonce");

    let cipher = Aes128Gcm::new_from_slice(&cek).expect("cipher");
    let mut plaintext = cipher
        .decrypt(&Nonce::from(nonce), ciphertext)
        .expect("decrypt");
    assert_eq!(plaintext.pop(), Some(0x02), "last-record delimiter");
    assert_eq!(plaintext, payload);
}

const OK_RESPONSE: &[u8] =
    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// The 30-second dedupe window is per user: one user's key (or a blank key
/// that falls back to a constant tag) must not suppress another's push.
#[tokio::test(flavor = "current_thread")]
async fn push_dedupe_is_scoped_per_user() -> anyhow::Result<()> {
    use pir_phone_server::metrics::Metrics;
    use pir_phone_server::push::PushService;
    use pir_phone_server::store::Store;

    let dir = temp_dir("dedupe-users");
    let store = Store::open(&dir)?;
    let alice = store.create_user("dedupe-alice", None)?;
    let bob = store.create_user("dedupe-bob", None)?;
    let (_, alice_token) = store.create_token(&alice.id, "user", None, None)?;
    let (_, bob_token) = store.create_token(&bob.id, "user", None, None)?;
    let (alice_port, alice_server) = spawn_once(OK_RESPONSE).await;
    let (bob_port, bob_server) = spawn_once(OK_RESPONSE).await;
    let alice_sub = subscription(format!("http://127.0.0.1:{alice_port}/push"));
    let bob_sub = subscription(format!("http://127.0.0.1:{bob_port}/push"));
    store.upsert_push_subscription(
        &alice.id,
        Some(&alice_token.id),
        &alice_sub.endpoint,
        &alice_sub.p256dh,
        &alice_sub.auth,
    )?;
    store.upsert_push_subscription(
        &bob.id,
        Some(&bob_token.id),
        &bob_sub.endpoint,
        &bob_sub.p256dh,
        &bob_sub.auth,
    )?;

    let push = PushService::new(&dir).map_err(anyhow::Error::msg)?;
    let metrics = Metrics::default();
    // Same constant tag + blank dedupe key for both users: without a
    // user-scoped key the second notify would be suppressed.
    push.notify(
        &store, &metrics, &alice.id, "s", "title", "body", "turn", "",
    )
    .await;
    push.notify(&store, &metrics, &bob.id, "s", "title", "body", "turn", "")
        .await;

    let alice_request = tokio::time::timeout(Duration::from_secs(2), alice_server)
        .await
        .expect("alice push must not be deduped away")
        .expect("alice server task");
    let bob_request = tokio::time::timeout(Duration::from_secs(2), bob_server)
        .await
        .expect("bob push must not be deduped away")
        .expect("bob server task");
    assert!(alice_request.starts_with(b"POST "), "alice got a POST");
    assert!(bob_request.starts_with(b"POST "), "bob got a POST");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A long notification body is truncated until the single encrypted record
/// fits the advertised size; the record header still says 4096.
#[tokio::test(flavor = "current_thread")]
async fn oversized_notification_body_is_shrunk_to_one_record() -> anyhow::Result<()> {
    use pir_phone_server::metrics::Metrics;
    use pir_phone_server::push::PushService;
    use pir_phone_server::store::Store;

    let dir = temp_dir("body-cap");
    let store = Store::open(&dir)?;
    let user = store.create_user("body-cap-user", None)?;
    let (_, token) = store.create_token(&user.id, "user", None, None)?;
    let (port, server) = spawn_once(OK_RESPONSE).await;
    let sub = subscription(format!("http://127.0.0.1:{port}/push"));
    store.upsert_push_subscription(
        &user.id,
        Some(&token.id),
        &sub.endpoint,
        &sub.p256dh,
        &sub.auth,
    )?;

    let push = PushService::new(&dir).map_err(anyhow::Error::msg)?;
    let metrics = Metrics::default();
    push.notify(
        &store,
        &metrics,
        &user.id,
        "session",
        "title",
        &"x".repeat(50_000),
        "tag",
        "",
    )
    .await;
    let request = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("push must arrive")
        .expect("server task");
    let split = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header terminator")
        + 4;
    let body = &request[split..];
    assert!(body.len() > 21 + 65, "body: {}", body.len());
    let record_size = u32::from_be_bytes(body[16..20].try_into().expect("record size"));
    assert_eq!(record_size, 4096);
    assert!(
        body.len() <= 16 + 4 + 1 + 65 + 4096,
        "one record only, got {} bytes",
        body.len()
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn encrypt_rejects_a_payload_over_one_record() {
    let sub = subscription("https://push.example.test/x".to_owned());
    // 4096-byte record = payload + 0x02 + 16-byte tag.
    let over = vec![0_u8; 4096];
    let error = pir_phone_server::push::encrypt(&sub, &over).expect_err("oversized");
    assert!(error.to_string().contains("record"), "{error}");
    let fits = vec![0_u8; 4096 - 17];
    assert!(pir_phone_server::push::encrypt(&sub, &fits).is_ok());
}

/// A partially-written or unreadable key file must fail loudly, never be
/// replaced by a freshly generated key (that would invalidate every browser
/// subscription).
#[test]
fn a_corrupt_vapid_file_is_not_silently_rotated() {
    let dir = temp_dir("vapid-corrupt");
    let path = dir.join("vapid.json");
    std::fs::write(&path, b"").expect("empty file");
    assert!(Vapid::load_or_generate(&dir).is_err());
    assert_eq!(
        std::fs::read(&path).expect("read"),
        b"",
        "the corrupt file must not be overwritten"
    );

    // A generated key persists and reloads unchanged (atomic write).
    let dir = temp_dir("vapid-stable");
    let first = Vapid::load_or_generate(&dir).expect("generate");
    let second = Vapid::load_or_generate(&dir).expect("reload");
    assert_eq!(first.public_key(), second.public_key());
    assert!(
        !dir.join("vapid.json.tmp").exists(),
        "temp file renamed away"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The three actionable agent events map to a push notification; everything
/// else stays silent. The tag/dedupe keys are what keeps a locked phone from
/// buzzing twice for the same approval and let one session's turn finish
/// without suppressing another's.
#[test]
fn push_notice_covers_the_three_actionable_events() {
    use pir_phone_server::ws::push_notice_for_tests;
    use serde_json::json;

    let approval = json!({
        "type": "extension_ui_request",
        "id": "req-1",
        "method": "select",
        "message": "Pick a plan",
    });
    let (title, body, tag, dedupe) = push_notice_for_tests(
        &approval,
        "Session A",
        "parent-session",
        "dev:parent-session",
    )
    .expect("approval push");
    assert_eq!(title, "Approval needed");
    assert!(body.contains("Session A"), "{body}");
    assert!(
        body.contains("select") && body.contains("Pick a plan"),
        "{body}"
    );
    assert!(tag.contains("req-1"), "{tag}");
    assert!(dedupe.contains("select"), "{dedupe}");

    let (title, body, tag, dedupe) = push_notice_for_tests(
        &json!({ "type": "agent_end" }),
        "Session A",
        "parent-session",
        "dev:parent-session",
    )
    .expect("reply push");
    assert_eq!(title, "Reply ready");
    assert!(body.contains("Session A"), "{body}");
    assert!(tag.contains("parent-session"), "{tag}");
    assert!(dedupe.contains("dev:parent-session"), "{dedupe}");

    let (title, body, tag, _) = push_notice_for_tests(
        &json!({ "type": "background_tool_end", "toolName": "bash", "callId": "call-9" }),
        "",
        "active-session-1",
        "dev:active-session-1",
    )
    .expect("background push");
    assert_eq!(title, "Background task finished");
    assert!(body.contains("bash"), "{body}");
    assert!(tag.contains("call-9"), "{tag}");

    // A bare envelope (`payload` wrapper) is unwrapped too.
    assert!(push_notice_for_tests(
        &json!({ "payload": { "type": "agent_end" } }),
        "S",
        "s",
        "c"
    )
    .is_some());
    // Non-actionable events do not notify.
    assert!(push_notice_for_tests(&json!({ "type": "message_update" }), "S", "s", "c").is_none());
}
