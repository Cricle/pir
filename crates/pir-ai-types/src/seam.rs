//! The provider HTTP transport seam.
//!
//! Only the *interface* lives here so the value types in this crate can
//! reference it (`StreamOptions::fetch` accepts an `Arc<dyn HttpTransport>`,
//! `ProviderStreamHooks` owns the request/response hooks). The built-in
//! `reqwest` implementation, the retry loop and the streaming body plumbing
//! stay in `pir-core`'s `ai::transport`, which re-exports these items.
//!
//! The request method and header types come from `http`, the crate `reqwest`
//! re-exports them from — so this seam does not make every embedder of the
//! value types link hyper and a TLS stack just to name a verb and a header map.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::Stream;
use http::header::HeaderMap;
use http::Method;

use crate::error::{AiError, AiResult};
use crate::messages::Context;
use crate::stream::ProviderStreamHooks;
use crate::BoxFuture;

/// The agent loop's compaction hook.
///
/// SHARED context (pir extension, the memory lane's completion of the loop's
/// copy-on-write shape): the hook is handed the loop's own `Arc<Context>` and
/// returns it untouched when the threshold is not met — no deep clone of the
/// transcript per turn, and the loop's "did it compact?" check is an
/// [`Arc::ptr_eq`] instead of a whole-context structural comparison. A hook
/// that compacts returns a NEW `Arc` (the rebuilt context).
///
/// The type lives in this crate because the loop and the compaction
/// implementation now sit on opposite sides of a crate boundary: the loop
/// names the hook, and the compaction crate produces one. Neither has to know
/// the other. `pir-core`'s `agent::agent_loop::CompactionFn` and the
/// compaction module's `CompleteFn` both name this alias.
pub type CompactionFn =
    Box<dyn Fn(Arc<Context>) -> BoxFuture<'static, Arc<Context>> + Send + Sync>;

/// The summarizer's non-streaming completion callback (the `CompleteFn` a
/// compaction run is injected with).
///
/// The mechanism is the caller's: the engine drains a provider stream, tests
/// inject fakes. Returning `Err` fails the compaction. Declared here with the
/// other seams because it is a pure signature over this crate's types — the
/// compaction algorithms are behind a feature, this alias is not.
pub type CompleteFn =
    Box<dyn Fn(Context) -> BoxFuture<'static, Result<crate::AssistantMessage, String>> + Send + Sync>;

/// Awaitable sink for streamed response body chunks.
///
/// `request_streaming` historically took a synchronous `FnMut(&[u8])`
/// callback, which cannot pause the body read loop. Providers whose per-chunk
/// work can apply backpressure implement this trait instead, so a full
/// downstream event queue stops reading from the socket instead of buffering.
pub trait ChunkSink: Send {
    /// Deliver one body chunk. The read loop stays paused until the returned
    /// future resolves; an `Err` aborts the request.
    fn send<'a>(&'a mut self, chunk: &'a [u8]) -> BoxFuture<'a, AiResult<()>>;
}

/// Async payload hook: receives the parsed request payload, returns the
/// (possibly replaced) payload.
pub type BeforeProviderRequestHook =
    Arc<dyn Fn(serde_json::Value) -> BoxFuture<'static, serde_json::Value> + Send + Sync>;

/// Async observer: receives the final response status and headers.
pub type AfterProviderResponseHook =
    Arc<dyn Fn(u16, BTreeMap<String, String>) -> BoxFuture<'static, ()> + Send + Sync>;

/// One byte block of a streamed response body.
///
/// Boxed so the crate does not need a direct `bytes` dependency: boxing a
/// `Bytes` value is a refcounted-handle move, not a payload copy, so the
/// streaming path keeps the allocation behavior of a direct `bytes_stream()`.
pub struct HttpBodyChunk(Box<dyn AsRef<[u8]> + Send + 'static>);

impl HttpBodyChunk {
    /// Wrap one byte block (the reqwest implementation passes a `Bytes`).
    pub fn new(bytes: impl AsRef<[u8]> + Send + 'static) -> Self {
        Self(Box::new(bytes))
    }

    /// The chunk bytes.
    pub fn as_bytes(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

impl From<Vec<u8>> for HttpBodyChunk {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl std::fmt::Debug for HttpBodyChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HttpBodyChunk({} bytes)", self.as_bytes().len())
    }
}

/// One prepared HTTP request handed to [`HttpTransport::execute`]: headers
/// already validated, body owned by the attempt.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    /// Request method.
    pub method: Method,
    /// Absolute request URL.
    pub url: String,
    /// Validated request headers.
    pub headers: HeaderMap,
    /// Serialized request body.
    pub body: Vec<u8>,
}

/// One executed response: status, headers, and the body as a stream of
/// [`HttpBodyChunk`]s.
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers.
    pub headers: HeaderMap,
    /// Streamed response body.
    pub body: HttpBodyStream,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

/// The streamed response body.
pub type HttpBodyStream =
    std::pin::Pin<Box<dyn Stream<Item = Result<HttpBodyChunk, AiError>> + Send + 'static>>;

/// The transport execution seam.
///
/// Object safe (`Arc<dyn HttpTransport>`) and `Send + Sync + 'static` so the
/// provider adapters keep spawning their request future unchanged.
pub trait HttpTransport: Send + Sync + 'static {
    /// Execute one request. An `Err` is a pre-body failure (connect error,
    /// TLS, malformed URL) and flows through the retry loop's classification.
    fn execute(&self, request: HttpRequest) -> BoxFuture<'_, AiResult<HttpResponse>>;
}

/// Notify the per-request observer, when installed, that
/// an HTTP response was received.
///
/// Fires once per response that carries a status — including 4xx/5xx and every
/// retried attempt (upstream `retryProviderRequest` calls `onErrorResponse` per
/// failed attempt before deciding to retry, provider-retry.ts:126-133). A
/// pre-body network failure has no status and never fires. Awaited so handlers
/// complete before the body stream flows.
pub async fn apply_after_provider_response(
    status: u16,
    headers: &BTreeMap<String, String>,
    hooks: &ProviderStreamHooks,
) {
    if let Some(hook) = hooks.after_provider_response.as_ref() {
        hook(status, headers.clone()).await;
    }
}
