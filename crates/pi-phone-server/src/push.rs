//! Web Push (RFC 8291 `aes128gcm` + VAPID) for the relay.
//!
//! The relay only needs one direction: encrypt a small JSON payload for one
//! browser subscription and POST it to the push service. Implementing the two
//! RFCs here keeps the dependency set to crates the workspace already builds
//! (`p256`, `hkdf`, `aes-gcm`, `sha2`, `reqwest`) instead of pulling a second
//! HTTP stack into the relay.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2_11::Sha256;

use crate::metrics::Metrics;
use crate::store::Store;

const VAPID_FILE: &str = "vapid.json";
const VAPID_SUBJECT_FALLBACK: &str = "mailto:admin@localhost";
const PUSH_TTL_SECONDS: u32 = 86_400;
const RECORD_SIZE: u32 = 4096;

#[derive(Debug, Clone)]
pub struct Vapid {
    secret: SecretKey,
    /// Uncompressed P-256 point, base64url (the value browsers pass as
    /// `applicationServerKey` and the `k=` half of the VAPID header).
    public: String,
    subject: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct VapidFile {
    private: String,
    public: String,
}

impl Vapid {
    /// Load the keypair from the data directory, auto-generating it on first
    /// start. `PIR_PHONE_VAPID_PRIVATE_KEY` (base64url scalar) and
    /// `PIR_PHONE_VAPID_SUBJECT` override the file/default.
    pub fn load_or_generate(data_dir: &Path) -> Result<Self, String> {
        let subject = std::env::var("PIR_PHONE_VAPID_SUBJECT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| VAPID_SUBJECT_FALLBACK.to_owned());
        let file_path = data_dir.join(VAPID_FILE);

        let private_bytes = if let Ok(raw) = std::env::var("PIR_PHONE_VAPID_PRIVATE_KEY") {
            URL_SAFE_NO_PAD
                .decode(raw.trim())
                .map_err(|error| format!("PIR_PHONE_VAPID_PRIVATE_KEY is not base64url: {error}"))?
        } else {
            match std::fs::read_to_string(&file_path) {
                Ok(text) => {
                    let file: VapidFile = serde_json::from_str(&text)
                        .map_err(|error| format!("vapid.json is invalid: {error}"))?;
                    URL_SAFE_NO_PAD
                        .decode(file.private.trim())
                        .map_err(|error| {
                            format!("vapid.json private key is not base64url: {error}")
                        })?
                }
                // Only a MISSING file generates a key. An unreadable or
                // partially-written file must fail loudly: silently generating
                // a new key would invalidate every browser subscription.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let mut bytes = [0_u8; 32];
                    getrandom::fill(&mut bytes)
                        .map_err(|error| format!("vapid key generation failed: {error}"))?;
                    let secret = SecretKey::from_slice(&bytes)
                        .map_err(|error| format!("vapid key generation failed: {error}"))?;
                    let public =
                        URL_SAFE_NO_PAD.encode(secret.public_key().to_sec1_point(false).as_bytes());
                    let file = VapidFile {
                        private: URL_SAFE_NO_PAD.encode(bytes),
                        public,
                    };
                    write_vapid_file(&file_path, &file)?;
                    bytes.to_vec()
                }
                Err(error) => {
                    return Err(format!("cannot read {}: {error}", file_path.display()));
                }
            }
        };

        let secret = SecretKey::from_slice(&private_bytes)
            .map_err(|error| format!("vapid private key is invalid: {error}"))?;
        let public = URL_SAFE_NO_PAD.encode(secret.public_key().to_sec1_point(false).as_bytes());
        Ok(Self {
            secret,
            public,
            subject,
        })
    }

    pub fn public_key(&self) -> &str {
        &self.public
    }

    /// A VAPID `Authorization` value for one push endpoint.
    fn authorization(&self, endpoint: &str) -> Result<String, String> {
        let audience = endpoint_origin(endpoint)?;
        let header = serde_json::json!({"typ": "JWT", "alg": "ES256"});
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let payload = serde_json::json!({
            "aud": audience,
            "exp": now + 12 * 60 * 60,
            "sub": self.subject,
        });
        let header =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).map_err(|error| error.to_string())?);
        let payload = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).map_err(|error| error.to_string())?);
        let signing_input = format!("{header}.{payload}");
        let signing_key = SigningKey::from_slice(&self.secret.to_bytes())
            .map_err(|error| format!("vapid signing key is invalid: {error}"))?;
        let signature: p256::ecdsa::Signature = signing_key.sign(signing_input.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(signature.to_bytes());
        Ok(format!(
            "vapid t={signing_input}.{signature}, k={}",
            self.public
        ))
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {
    // Windows ACLs are the data directory's responsibility (the relay already
    // warns about this for its other secret files).
}

/// Persist the VAPID keypair atomically: write a temp file in the same
/// directory, fsync it, restrict its mode, then rename it over the target.
/// A crash can leave the temp file behind but never a truncated
/// `vapid.json` (which would either fail the next start or, worse, be
/// mistaken for a missing file and silently rotate the key).
fn write_vapid_file(path: &Path, file: &VapidFile) -> Result<(), String> {
    let body = serde_json::to_string_pretty(file)
        .map_err(|error| format!("vapid.json encode failed: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    let result = (|| -> std::io::Result<()> {
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        handle.write_all(body.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        restrict_permissions(&tmp);
        std::fs::rename(&tmp, path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

#[derive(Debug)]
pub enum PushError {
    /// The push service said the subscription is gone (404/410).
    Gone,
    /// Non-success status. The response BODY is deliberately not carried: the
    /// endpoint is caller-supplied, so echoing its body back through
    /// `lastError` is an internal-response exfiltration primitive.
    Status(u16),
    Crypto(String),
    Http(String),
}

impl std::fmt::Display for PushError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => write!(formatter, "push subscription is gone"),
            Self::Status(status) => write!(formatter, "push service returned HTTP {status}"),
            Self::Crypto(message) => write!(formatter, "push encryption failed: {message}"),
            Self::Http(message) => write!(formatter, "push request failed: {message}"),
        }
    }
}

impl std::error::Error for PushError {}

/// Validate a caller-supplied Web Push endpoint.
///
/// A string-prefix check is not a URL check: `http://localhost@10.0.0.5/…`
/// passes `starts_with("http://localhost")` while the URL's host is
/// `10.0.0.5`, and a bare `https://` prefix accepts every internal hostname.
/// The relay POSTs to this value, so it must not carry userinfo, must use
/// https (plain http only for an exact loopback host, for local development),
/// and must not name a private/loopback IP literal.
///
/// DNS names that resolve to private addresses are not resolved here; the
/// push client's redirect policy is `none()`, so a public endpoint cannot
/// bounce the POST into an internal one.
pub fn validate_push_endpoint(endpoint: &str) -> Result<(), String> {
    if endpoint.len() > 2048 {
        return Err("push endpoint is too long".to_owned());
    }
    let url = reqwest::Url::parse(endpoint)
        .map_err(|error| format!("push endpoint is not a valid URL: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("push endpoint must not carry userinfo".to_owned());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "push endpoint has no host".to_owned())?;
    // A fully-qualified trailing dot is the same host (`localhost.` routes to
    // loopback); normalize before the loopback/literal checks.
    let host = host.strip_suffix('.').unwrap_or(host);
    match url.scheme() {
        "https" => {
            if host.eq_ignore_ascii_case("localhost") {
                return Err("push endpoint host is not a public address".to_owned());
            }
            // `host_str` keeps the brackets on an IPv6 literal.
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
                if !is_public_ip(ip) {
                    return Err("push endpoint host is not a public address".to_owned());
                }
            }
        }
        "http" => {
            // Exact loopback only: a suffix or userinfo trick is not enough.
            let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
            if !loopback {
                return Err(
                    "push endpoint must be https (http is allowed only for localhost)".to_owned(),
                );
            }
        }
        scheme => return Err(format!("unsupported push endpoint scheme: {scheme}")),
    }
    Ok(())
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.is_multicast())
        }
        std::net::IpAddr::V6(ip) => {
            if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                return false;
            }
            // `::ffff:127.0.0.1` (and IPv4-compatible `::a.b.c.d`) routes to
            // IPv4: judge the embedded address by the same private/link-local
            // rules, otherwise an IPv4-mapped literal bypasses the SSRF guard.
            if let Some(ipv4) = ip.to_ipv4() {
                return is_public_ip(std::net::IpAddr::V4(ipv4));
            }
            !(ip.is_unique_local() || ip.is_unicast_link_local())
        }
    }
}

fn endpoint_origin(endpoint: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(endpoint).map_err(|error| format!("invalid push endpoint: {error}"))?;
    let host = url
        .host_str()
        .ok_or_else(|| "push endpoint has no host".to_owned())?;
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Ok(format!("{}://{host}{port}", url.scheme()))
}

/// Host-only form of a push endpoint for logs and persisted `lastError`
/// values. A push endpoint's path/query is the capability the push service
/// accepts, so the full URL must never be written anywhere.
#[doc(hidden)]
pub fn redacted_endpoint(endpoint: &str) -> String {
    match reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    {
        Some(host) => host,
        None => "push endpoint (unparseable)".to_owned(),
    }
}

/// Turn a failed POST into a message safe for logs and `lastError`.
///
/// `reqwest::Error`'s `Display` embeds the full request URL (including the
/// endpoint's query capability), so only the error class and the endpoint host
/// are kept.
#[doc(hidden)]
pub fn http_failure_message(endpoint: &str, error: &reqwest::Error) -> String {
    let reason = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect failed"
    } else if error.is_body() {
        "body failed"
    } else {
        "request failed"
    };
    format!("{reason} contacting {}", redacted_endpoint(endpoint))
}

/// RFC 8291 payload encryption into the `aes128gcm` body the push service
/// forwards to the service worker.
pub fn encrypt(subscription: &PushSubscription, payload: &[u8]) -> Result<Vec<u8>, PushError> {
    // One aes128gcm record is advertised as RECORD_SIZE bytes; the ciphertext
    // is the payload plus the 0x02 delimiter and the 16-byte tag. A larger
    // payload cannot be parsed by the receiver even if the push service
    // accepts the POST.
    if payload.len().saturating_add(17) > RECORD_SIZE as usize {
        return Err(PushError::Crypto(format!(
            "push payload is {} bytes; at most {} fit one {RECORD_SIZE}-byte record",
            payload.len(),
            RECORD_SIZE as usize - 17
        )));
    }
    let auth = URL_SAFE_NO_PAD
        .decode(subscription.auth.trim())
        .map_err(|error| PushError::Crypto(format!("invalid auth secret: {error}")))?;
    if auth.len() != 16 {
        return Err(PushError::Crypto(format!(
            "auth secret must be 16 bytes, got {}",
            auth.len()
        )));
    }
    let ua_bytes = URL_SAFE_NO_PAD
        .decode(subscription.p256dh.trim())
        .map_err(|error| PushError::Crypto(format!("invalid p256dh: {error}")))?;
    let ua_public = PublicKey::from_sec1_bytes(&ua_bytes)
        .map_err(|error| PushError::Crypto(format!("invalid p256dh key: {error}")))?;

    let mut ephemeral_bytes = [0_u8; 32];
    getrandom::fill(&mut ephemeral_bytes)
        .map_err(|error| PushError::Crypto(format!("ephemeral key generation failed: {error}")))?;
    let ephemeral = SecretKey::from_slice(&ephemeral_bytes)
        .map_err(|error| PushError::Crypto(format!("ephemeral key is invalid: {error}")))?;
    let as_public = ephemeral.public_key().to_sec1_point(false);
    let shared = diffie_hellman(ephemeral.to_nonzero_scalar(), ua_public.as_affine());

    let mut key_info = Vec::with_capacity(14 + ua_bytes.len() + as_public.as_bytes().len());
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(&ua_bytes);
    key_info.extend_from_slice(as_public.as_bytes());

    let mut ikm = [0_u8; 32];
    Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes().as_slice())
        .expand(&key_info, &mut ikm)
        .map_err(|error| PushError::Crypto(format!("ikm derivation failed: {error}")))?;

    let mut salt = [0_u8; 16];
    getrandom::fill(&mut salt)
        .map_err(|error| PushError::Crypto(format!("salt generation failed: {error}")))?;
    let hkdf = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0_u8; 16];
    hkdf.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .map_err(|error| PushError::Crypto(format!("cek derivation failed: {error}")))?;
    let mut nonce = [0_u8; 12];
    hkdf.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|error| PushError::Crypto(format!("nonce derivation failed: {error}")))?;

    let mut plaintext = payload.to_vec();
    // RFC 8188 padding delimiter: the last record is padded with 0x02.
    plaintext.push(0x02);
    let cipher = Aes128Gcm::new_from_slice(&cek)
        .map_err(|error| PushError::Crypto(format!("aes key invalid: {error}")))?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), plaintext.as_slice())
        .map_err(|error| PushError::Crypto(format!("aes encrypt failed: {error}")))?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.as_bytes().len() + ciphertext.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.as_bytes().len() as u8);
    body.extend_from_slice(as_public.as_bytes());
    body.extend_from_slice(&ciphertext);
    Ok(body)
}

pub async fn send(
    client: &reqwest::Client,
    vapid: &Vapid,
    subscription: &PushSubscription,
    payload: &[u8],
) -> Result<(), PushError> {
    let body = encrypt(subscription, payload)?;
    let authorization = vapid
        .authorization(&subscription.endpoint)
        .map_err(PushError::Crypto)?;
    let response = client
        .post(&subscription.endpoint)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", PUSH_TTL_SECONDS.to_string())
        .header("Authorization", authorization)
        .body(body)
        .send()
        .await
        .map_err(|error| PushError::Http(http_failure_message(&subscription.endpoint, &error)))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // Do NOT read the response body: the endpoint is caller-supplied, and its
    // body used to be persisted as `lastError` and returned to the client (an
    // authenticated SSRF read of whatever the target answered).
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Err(PushError::Gone);
    }
    Err(PushError::Status(status.as_u16()))
}

/// Per-process sender: VAPID key, one HTTP client, and a small de-dupe window.
pub struct PushService {
    vapid: Vapid,
    client: reqwest::Client,
    recent: Mutex<HashMap<String, Instant>>,
}

/// The HTTP client used for push delivery.
///
/// Redirects are NOT followed: the relay POSTs to a caller-supplied URL, and
/// the default reqwest policy would let a public endpoint bounce the request
/// (and its VAPID authorization header) into an internal address. Exposed for
/// the integration test that pins the policy.
#[doc(hidden)]
pub fn push_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

impl PushService {
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        let vapid = Vapid::load_or_generate(data_dir)?;
        let client =
            push_http_client().map_err(|error| format!("push client build failed: {error}"))?;
        Ok(Self {
            vapid,
            client,
            recent: Mutex::new(HashMap::new()),
        })
    }

    pub fn public_key(&self) -> &str {
        self.vapid.public_key()
    }

    /// Encrypt and deliver one notification to every subscription of `user_id`.
    /// Best effort: errors update the subscription row and the metrics, never
    /// the caller.
    ///
    /// The argument list is the notification's identity (session, title, body,
    /// tag, dedupe) plus its dependencies (store/metrics); a builder would add
    /// ceremony without making the call sites clearer.
    #[allow(clippy::too_many_arguments)]
    pub async fn notify(
        &self,
        store: &Store,
        metrics: &Metrics,
        user_id: &str,
        session_id: &str,
        title: &str,
        body: &str,
        tag: &str,
        dedupe_key: &str,
    ) {
        let dedupe = if dedupe_key.trim().is_empty() {
            tag
        } else {
            dedupe_key
        };
        let dedupe = dedupe.trim();
        if !dedupe.is_empty() {
            // Namespaced by user: one user's key (or a blank-key caller that
            // falls back to a constant tag) must never suppress another
            // user's notification.
            let key = format!("{user_id}\u{1f}{dedupe}");
            let now = Instant::now();
            let mut recent = self
                .recent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(previous) = recent.get(&key) {
                if now.duration_since(*previous) < PUSH_DEDUPE_WINDOW {
                    return;
                }
            }
            recent.insert(key, now);
            recent.retain(|_, seen| now.duration_since(*seen) < PUSH_DEDUPE_RETENTION);
            // Hard bound: the 5-minute sweep alone lets a burst of distinct
            // keys grow the map without limit.
            while recent.len() > MAX_PUSH_DEDUPE_KEYS {
                let Some(oldest) = recent
                    .iter()
                    .min_by_key(|(_, seen)| **seen)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                recent.remove(&oldest);
            }
        }

        // redb is synchronous; keep its I/O off the async worker.
        let store_handle = store.clone();
        let user = user_id.to_owned();
        let subscriptions =
            match tokio::task::spawn_blocking(move || store_handle.list_push_subscriptions(&user))
                .await
            {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => {
                    tracing::warn!(user_id, "push subscription read failed: {error}");
                    return;
                }
                Err(error) => {
                    tracing::warn!(user_id, "push subscription read task failed: {error}");
                    return;
                }
            };
        if subscriptions.is_empty() {
            return;
        }
        let payload = build_push_payload(title, body, session_id, tag);

        let mut gone = Vec::new();
        let mut failed = Vec::new();
        for row in subscriptions {
            let subscription = PushSubscription {
                endpoint: row.endpoint.clone(),
                p256dh: row.p256dh.clone(),
                auth: row.auth.clone(),
            };
            match send(&self.client, &self.vapid, &subscription, &payload).await {
                Ok(()) => Metrics::incr(&metrics.push_sent),
                Err(PushError::Gone) => {
                    gone.push(row.endpoint);
                    Metrics::incr(&metrics.push_pruned);
                }
                Err(error) => {
                    Metrics::incr(&metrics.push_failed);
                    // Never log the capability URL: host only, like lastError.
                    tracing::debug!(
                        user_id,
                        endpoint = redacted_endpoint(&row.endpoint),
                        "push delivery failed: {error}"
                    );
                    failed.push((row.endpoint, error.to_string()));
                }
            }
        }
        if !gone.is_empty() || !failed.is_empty() {
            let store_handle = store.clone();
            let user = user_id.to_owned();
            let _ = tokio::task::spawn_blocking(move || {
                for endpoint in gone {
                    let _ = store_handle.remove_push_subscription(&user, &endpoint);
                }
                for (endpoint, error) in failed {
                    let _ = store_handle.mark_push_error(&user, &endpoint, &error);
                }
            })
            .await;
        }
    }
}

/// The dedupe window for one `(user, key)` pair.
const PUSH_DEDUPE_WINDOW: Duration = Duration::from_secs(30);
const PUSH_DEDUPE_RETENTION: Duration = Duration::from_secs(300);
/// Hard cap on the process-wide dedupe map.
const MAX_PUSH_DEDUPE_KEYS: usize = 1024;

const MAX_PUSH_TITLE_BYTES: usize = 128;
const MAX_PUSH_BODY_BYTES: usize = 2048;
const MAX_PUSH_SESSION_BYTES: usize = 128;
const MAX_PUSH_TAG_BYTES: usize = 64;

/// Truncate at a UTF-8 boundary without splitting a code point.
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Build a notification body that fits the RFC 8188 single-record limit.
///
/// The advertised `RECORD_SIZE` bounds the ciphertext (payload + delimiter +
/// tag), so the JSON body is shrunk until it fits. JSON escaping can expand a
/// control-heavy body several times, which is why this measures the ENCODED
/// bytes instead of trusting the input caps.
fn build_push_payload(title: &str, body: &str, session_id: &str, tag: &str) -> Vec<u8> {
    let max_payload = RECORD_SIZE as usize - 17; // 0x02 delimiter + 16-byte tag
    let mut body_budget = MAX_PUSH_BODY_BYTES.min(max_payload);
    loop {
        let encoded = serde_json::to_vec(&serde_json::json!({
            "title": truncate_utf8(title, MAX_PUSH_TITLE_BYTES),
            "body": truncate_utf8(body, body_budget),
            "sessionId": truncate_utf8(session_id, MAX_PUSH_SESSION_BYTES),
            "tag": truncate_utf8(tag, MAX_PUSH_TAG_BYTES),
        }))
        .unwrap_or_default();
        if encoded.len() <= max_payload || body_budget == 0 {
            return encoded;
        }
        body_budget /= 2;
    }
}
