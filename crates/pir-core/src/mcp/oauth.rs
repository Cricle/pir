//! MCP OAuth: discovery, the PKCE authorization-code sign-in, token
//! persistence, and refresh.
//!
//! Rust port of upstream `packages/mcp/src/oauth/{types,discovery,flow,
//! provider,callback}.ts` plus the application glue in
//! `packages/coding-agent/src/extensions/mcp/oauth.ts` (the
//! `<agent-dir>/mcp-auth.json` credential store, `signInMcpServer`, and the
//! token/refresh provider the connections use).
//!
//! The flow is an OAuth authorization code flow with PKCE S256 over a
//! loopback redirect (RFC 8252): OAuth Protected Resource Metadata
//! (RFC 9728) and Authorization Server Metadata (RFC 8414 / OpenID Connect)
//! discovery, dynamic client registration (or a Client ID Metadata
//! Document), the browser authorization with a pasted-URL fallback, and a
//! refresh-token path used before sign-in and before expiring tokens.
//! Credentials live in `<agent-dir>/mcp-auth.json`, keyed by server name and
//! URL (upstream `McpOAuthCredentialStore`).
//!
//! pir reuses its provider OAuth infrastructure instead of re-implementing
//! it: PKCE from [`crate::ai::auth::pkce`], the loopback callback server from
//! [`crate::ai::auth::callback_server`], the browser opener and the bounded
//! OAuth HTTP helpers from [`crate::ai::auth`].

use std::collections::BTreeMap;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use super::error::McpError;
use super::registry::mcp_namespace;
use crate::ai::auth::callback_server::{query_param, CallbackWait, OAuthCallbackServer};
use crate::ai::auth::pkce::generate_pkce;
use crate::config::mcp::{McpClientRegistration, McpHttpServerConfig, McpServerConfig};

/// Loopback address the callback server binds (upstream
/// `extensions/mcp/oauth.ts:39` `CALLBACK_HOST`).
pub const DEFAULT_CALLBACK_HOST: &str = "127.0.0.1";
/// Callback route (upstream `CALLBACK_PATH`, oauth.ts:40).
pub const DEFAULT_CALLBACK_PATH: &str = "/callback";
/// Where upstream pi serves its Client ID Metadata Documents: `client.json`
/// and `<callback ID>/client.json` (upstream oauth.ts:42).
const CLIENT_METADATA_BASE_URL: &str = "https://pi.dev/oauth";
/// Redirect URI used for refreshes when none is stored (upstream oauth.ts:44).
const FALLBACK_REDIRECT_URL: &str = "http://127.0.0.1/callback";

/// Render a secret field for `Debug`: `[REDACTED]` when set, `"None"` otherwise.
///
/// These OAuth payload types are `Serialize`/`Deserialize` and reach `{:?}` on
/// failure paths (a token endpoint answering an error, a registry dump, a panic
/// payload). A derived `Debug` printed the access/refresh/id token and the client
/// secret verbatim, so one log line could expose a live credential. The
/// credential types in `ai::auth` (`OAuthCredential`, `ApiKeyCredential`) already
/// redact themselves; this applies the same rule to the MCP side.
fn redacted(value: &Option<String>) -> &'static str {
    if value.is_some() {
        "[REDACTED]"
    } else {
        "None"
    }
}

/// [`redacted`] for a non-optional secret: always present, so always masked.
fn redacted_str(_value: &str) -> &'static str {
    "[REDACTED]"
}
/// Access tokens this close to expiry are refreshed before they are sent
/// (upstream oauth.ts:46 `REFRESH_SKEW_MS`).
pub const REFRESH_SKEW_MS: i64 = 30_000;
/// A refresh lock must outlive one bounded provider request. A stale
/// threshold shorter than the HTTP timeout lets a second process take over a
/// healthy lock while the first request is still in flight.
const REFRESH_LOCK_STALE: Duration = Duration::from_secs(120);
/// How long to wait for another process's refresh (upstream oauth.ts:55).
const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(25);
/// Lock retry delay (upstream oauth.ts:56).
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);
/// The credential-store file lock: bounded acquire with stale takeover.
const STORE_LOCK_STALE: Duration = Duration::from_secs(30);
const STORE_LOCK_WAIT: Duration = Duration::from_secs(30);

mod types;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use types::*;
mod parse;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use parse::*;
mod discovery;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use discovery::*;
mod flow;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use flow::*;
mod store;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use store::*;
mod connection;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use connection::*;
