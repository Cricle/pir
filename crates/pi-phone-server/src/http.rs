use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use include_dir::{include_dir, Dir};
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::auth::{self, AuthContext, AuthError};
use crate::metrics;
use crate::protocol::CreateDeviceRequest;
use crate::state::AppState;
use crate::ws;

static ASSETS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../clients/pi-phone-pwa");

pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> anyhow::Result<()> {
    serve_with_shutdown(listener, state, std::future::pending()).await
}

pub async fn serve_with_shutdown<F>(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let sweep_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let mut registry = sweep_state.registry.write().await;
            registry.expire_pending(Duration::from_secs(90));
        }
    });
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

pub fn router(state: AppState) -> Router {
    let cors = {
        let origins: Vec<HeaderValue> = state
            .config
            .allowed_origins
            .iter()
            .filter_map(|origin| HeaderValue::from_str(origin).ok())
            .collect();
        if origins.is_empty() {
            CorsLayer::new()
        } else {
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
                .allow_headers([
                    axum::http::header::AUTHORIZATION,
                    axum::http::header::CONTENT_TYPE,
                ])
        }
    };
    Router::new()
        .route("/api/health", get(health))
        .route("/api/metrics", get(metrics_handler))
        .route("/api/version", get(version))
        .route("/api/me", get(me))
        .route("/api/devices", get(list_devices).post(create_device))
        .route("/api/devices/{id}", delete(delete_device))
        .route("/api/sessions", get(list_sessions))
        .route(
            "/api/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/messages", get(session_messages))
        .route("/api/models", get(list_models))
        .route("/api/quota", get(quota))
        .route("/api/auth/ws-ticket", post(create_ws_ticket))
        .route("/api/push/vapid", get(push_vapid))
        .route(
            "/api/push/subscribe",
            post(push_subscribe).delete(push_unsubscribe),
        )
        .route("/api/push/subscriptions", get(push_subscriptions))
        .route("/ws", get(ws::client_ws))
        .route("/agent", get(ws::agent_ws))
        .fallback(static_handler)
        .layer(cors)
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http().make_span_with(trace_span))
        .with_state(state)
}

/// Request span for `TraceLayer` with the query string stripped.
///
/// The default span records the full URI, and `/ws?ticket=…` carries a
/// single-use WebSocket credential that must never reach DEBUG logs.
fn trace_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %request.uri().path(),
        version = ?request.version(),
    )
}

async fn health(State(state): State<AppState>) -> Response {
    let response = Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
        // Compatibility fields for the existing PWA shell. Detailed relay
        // counters stay behind the authenticated metrics endpoint.
        "hasToken": true,
        "isRunning": true,
        "serverRunning": true,
        "singleClientMode": false,
        "serverUrl": state.config.public_url.clone(),
    }))
    .into_response();
    no_store(response)
}

async fn metrics_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(expected) = state.config.metrics_token.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(received) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !auth::constant_time_eq(expected, received) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let memory = metrics::memory_snapshot();
    let counters = state.metrics.snapshot();
    let registry = state.registry.read().await;
    let response = Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSeconds": state.started_at.elapsed().as_secs(),
        "memory": memory,
        "counters": counters,
        "registry": {
            "devices": registry.online_devices(),
            "onlineSessions": registry.online_sessions(),
            "clients": registry.client_count(),
            "subscribers": registry.subscriber_count(),
            "pendingCommands": registry.pending_commands(),
            "cacheBytes": registry.cache_bytes(),
            "cachedSessions": registry.cached_sessions(),
            "slowClientEvictions": registry.slow_client_evictions(),
            "pendingTimeouts": registry.pending_timeouts(),
            "pendingFailures": registry.pending_failures(),
        }
    }))
    .into_response();
    no_store(response)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn version() -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
    }))
}

async fn me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let user = state.store.find_user_by_id(&auth.user_id).ok().flatten();
    match user {
        Some(user) => Json(json!({ "user": user })).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "user-not-found", "user not found"),
    }
}

#[derive(Debug, Deserialize)]
struct DeviceListQuery {
    cursor: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn list_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DeviceListQuery>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let devices = match state.store.list_devices(&auth.user_id) {
        Ok(devices) => devices,
        Err(error) => return store_error_response("list devices", error),
    };
    // `cursor` is the opaque offset emitted as `nextCursor` (same contract as
    // `/api/sessions`); `offset` is accepted for direct page addressing.
    let offset = query
        .cursor
        .as_deref()
        .and_then(|value| value.parse::<usize>().ok())
        .or(query.offset)
        .unwrap_or(0);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let total = devices.len();
    let has_more = offset.saturating_add(limit) < total;
    let next_cursor = has_more.then(|| (offset + limit).to_string());
    let devices = devices.into_iter().skip(offset).take(limit);
    let registry = state.registry.read().await;
    let mut session_counts: HashMap<&str, usize> = HashMap::new();
    for session in registry.sessions.values() {
        *session_counts
            .entry(session.device_id.as_str())
            .or_default() += 1;
    }
    let rows: Vec<Value> = devices
        .map(|device| {
            let online = registry.devices.contains_key(&device.id);
            let session_count = session_counts.get(device.id.as_str()).copied().unwrap_or(0);
            json!({
                "id": device.id,
                "name": device.name,
                "platform": device.platform,
                "createdAt": device.created_at,
                "lastSeenAt": device.last_seen_at,
                "revokedAt": device.revoked_at,
                "online": online,
                "sessionCount": session_count,
            })
        })
        .collect();
    Json(json!({ "devices": rows, "nextCursor": next_cursor, "hasMore": has_more })).into_response()
}

#[derive(Debug, Deserialize)]
struct PushSubscriptionRequest {
    endpoint: String,
    p256dh: String,
    auth: String,
}

#[derive(Debug, Deserialize)]
struct PushEndpointRequest {
    endpoint: String,
}

async fn push_vapid(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let _auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    match state.push.as_ref() {
        Some(push) => {
            Json(json!({ "enabled": true, "publicKey": push.public_key() })).into_response()
        }
        None => Json(json!({ "enabled": false, "publicKey": Value::Null })).into_response(),
    }
}

async fn push_subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<PushSubscriptionRequest>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    if state.push.is_none() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "push-disabled",
            "web push is not configured on this relay",
        );
    }
    let endpoint = request.endpoint.trim();
    if let Err(error) = crate::push::validate_push_endpoint(endpoint) {
        return error_response(StatusCode::BAD_REQUEST, "invalid-subscription", &error);
    }
    let p256dh = request.p256dh.trim();
    let auth_secret = request.auth.trim();
    if p256dh.is_empty() || p256dh.len() > 256 || auth_secret.is_empty() || auth_secret.len() > 128
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid-subscription",
            "push subscription keys are missing or too long",
        );
    }
    if let Err(error) = state.store.upsert_push_subscription(
        &auth.user_id,
        Some(&auth.token_id),
        endpoint,
        p256dh,
        auth_secret,
    ) {
        return store_error_response("upsert push subscription", error);
    }
    Json(json!({ "ok": true })).into_response()
}

async fn push_unsubscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<PushEndpointRequest>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let endpoint = request.endpoint.trim();
    if endpoint.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid-subscription",
            "endpoint is required",
        );
    }
    match state
        .store
        .remove_push_subscription(&auth.user_id, endpoint)
    {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(error) => store_error_response("remove push subscription", error),
    }
}

async fn push_subscriptions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let subscriptions = match state.store.list_push_subscriptions(&auth.user_id) {
        Ok(rows) => rows,
        Err(error) => return store_error_response("list push subscriptions", error),
    };
    let rows: Vec<Value> = subscriptions
        .iter()
        .map(|row| {
            json!({
                "createdAt": row.created_at,
                "lastError": row.last_error,
            })
        })
        .collect();
    Json(json!({ "enabled": state.push.is_some(), "count": rows.len(), "subscriptions": rows }))
        .into_response()
}

async fn create_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateDeviceRequest>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    // Fail closed: a failing store used to read as "0 devices", so the quota
    // passed and the next create succeeded once the DB recovered. A quota the
    // relay cannot evaluate must refuse, not admit.
    let existing = match state.store.list_devices(&auth.user_id) {
        Ok(devices) => devices,
        Err(error) => {
            tracing::warn!(
                user_id = %auth.user_id,
                "device quota check failed; refusing create: {error}"
            );
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "store-unavailable",
                "device quota cannot be verified right now",
            );
        }
    };
    if existing
        .iter()
        .filter(|device| device.revoked_at.is_none())
        .count()
        >= state.config.max_devices_per_user
    {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "device-quota",
            "device quota exceeded",
        );
    }
    let device =
        match state
            .store
            .create_device(&auth.user_id, &request.name, request.platform.as_deref())
        {
            Ok(device) => device,
            Err(error) => return store_error_response("create device", error),
        };
    let (token, _) = match state.store.create_token(
        &auth.user_id,
        "device",
        Some(&request.name),
        Some(&device.id),
    ) {
        Ok(token) => token,
        Err(error) => return store_error_response("issue device token", error),
    };
    state
        .store
        .audit(Some(&auth.user_id), "device.create", Some(&device.id));
    Json(json!({ "device": device, "token": token })).into_response()
}

async fn delete_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    match state.store.revoke_device(&auth.user_id, &id) {
        Ok(true) => {
            // The revoke just revoked this device's tokens, but the per-frame
            // liveness cache may still hold a `true` for them. Evict so the
            // device's socket closes on its next frame instead of up to one
            // TTL later.
            state.invalidate_token_liveness();
            {
                let mut registry = state.registry.write().await;
                registry.unregister_device(&id, None);
                registry.remove_pending_for_device(&id);
            }
            // Admin revoke: the cleanup must outrank every connection this
            // process can still have open on the device. The current store
            // epoch plus the maximum connection id does that (registry
            // connection ids are monotonic and seeded below 2^53 so the PWA
            // can round-trip them, leaving u64::MAX unreachable), so a status
            // frame already in flight carries a lower writer and its upsert is
            // discarded as stale instead of rewriting the row `online = true`
            // after the device is gone. `revoke_device` also revokes the
            // device's tokens, so no new connection can claim it and no
            // legitimate writer ever sorts above this fence. Rows that are
            // already deleted stay untouched.
            match state
                .store
                .mark_device_sessions_offline_if_current(&id, state.store.writer(u64::MAX))
            {
                Ok(report) => tracing::debug!(
                    device_id = id.as_str(),
                    changed = report.changed,
                    claimed = report.claimed,
                    skipped_stale = report.skipped_stale,
                    skipped_deleted = report.skipped_deleted,
                    "device sessions marked offline"
                ),
                Err(error) => tracing::warn!(
                    device_id = id.as_str(),
                    "device session offline mark failed: {error}"
                ),
            }
            state
                .store
                .audit(Some(&auth.user_id), "device.revoke", Some(&id));
            crate::ws::broadcast_catalog(&state, &auth.user_id).await;
            Json(json!({ "ok": true })).into_response()
        }
        // DELETE is idempotent: a device that is already revoked (but owned
        // by this user) is a successful no-op. Unknown and cross-user ids stay
        // 404 so ownership is never disclosed.
        Ok(false) => match state.store.find_device(&auth.user_id, &id) {
            Ok(Some(device)) if device.revoked_at.is_some() => {
                Json(json!({ "ok": true })).into_response()
            }
            _ => error_response(
                StatusCode::NOT_FOUND,
                "device-not-found",
                "device not found",
            ),
        },
        Err(error) => store_error_response("revoke device", error),
    }
}

#[derive(Debug, Deserialize)]
struct SessionListQuery {
    cursor: Option<String>,
    limit: Option<usize>,
    q: Option<String>,
    #[serde(rename = "deviceId")]
    device_id: Option<String>,
}

async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SessionListQuery>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let offset = query
        .cursor
        .as_deref()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let mut sessions = match state.store.list_sessions(
        &auth.user_id,
        offset,
        limit.saturating_add(1),
        query.q.as_deref(),
        query.device_id.as_deref(),
    ) {
        Ok(sessions) => sessions,
        Err(error) => return store_error_response("list sessions", error),
    };
    let has_more = sessions.len() > limit;
    sessions.truncate(limit);
    let next_cursor = has_more.then(|| (offset + sessions.len()).to_string());
    Json(json!({
        "sessions": sessions,
        "nextCursor": next_cursor,
        "hasMore": has_more,
    }))
    .into_response()
}

async fn get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    match state.store.get_session(&auth.user_id, &id) {
        Ok(Some(session)) => Json(json!({ "session": session })).into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "session-not-found",
            "session not found",
        ),
        Err(error) => store_error_response("get session", error),
    }
}

async fn delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    match state.store.soft_delete_session_by_user(&auth.user_id, &id) {
        Ok(crate::store::SessionDeleteOutcome::Deleted { .. }) => {
            {
                let mut registry = state.registry.write().await;
                if registry
                    .sessions
                    .get(&id)
                    .is_some_and(|session| session.user_id == auth.user_id)
                {
                    registry.remove_session_id(&id);
                    registry.remove_pending_for_session(&id);
                }
            }
            state
                .store
                .audit(Some(&auth.user_id), "session.delete", Some(&id));
            crate::ws::broadcast_catalog(&state, &auth.user_id).await;
            Json(json!({ "ok": true })).into_response()
        }
        // A corrupt catalog row is not "session not found": the delete was
        // refused because the relay cannot decode the row it would delete.
        // Surface it as a store error so the failure is visible instead of
        // masquerading as a missing session.
        Ok(crate::store::SessionDeleteOutcome::Discarded(
            crate::store::SessionDiscardReason::CorruptSession,
        )) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store-error",
            "session row is corrupt; delete refused",
        ),
        Ok(crate::store::SessionDeleteOutcome::AlreadyDeleted)
        | Ok(crate::store::SessionDeleteOutcome::Discarded(_)) => error_response(
            StatusCode::NOT_FOUND,
            "session-not-found",
            "session not found",
        ),
        Err(error) => store_error_response("delete session", error),
    }
}

#[derive(Debug, Deserialize)]
struct MessagesQuery {
    before: Option<usize>,
    limit: Option<usize>,
}

async fn session_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<MessagesQuery>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    // The agent answers `get_messages` with the complete transcript in one
    // reply and the relay holds that reply until the page is sliced out, so
    // concurrency is the only unbounded term here. Admission control caps how
    // many transcripts one authenticated user can make the relay hold at once.
    let Some(_transcript_slot) = state.try_acquire_transcript(&auth.user_id) else {
        tracing::warn!(
            user_id = %auth.user_id,
            session_id = %id,
            "transcript request refused: per-user in-flight limit reached"
        );
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "transcript-busy",
            "too many concurrent transcript requests",
        );
    };
    let payload = match ws::request_agent_typed(
        &state,
        &auth.user_id,
        &id,
        json!({"kind":"rpc","command":{"type":"get_messages"}}),
        Duration::from_secs(30),
    )
    .await
    {
        Ok(payload) => payload,
        Err(error) => {
            // A client-supplied id that does not exist (or belongs to an
            // offline worker) is not a gateway failure; the variant owns the
            // status, the machine code and a fixed human message.
            return agent_rpc_error_response(&error);
        }
    };
    // Move the messages array out of the owned agent reply instead of cloning
    // it twice (a 10 MB transcript used to cost ~30 MB of copies per request).
    let mut payload = payload;
    let messages = payload
        .pointer_mut("/payload/data/messages")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let total = messages.len();
    let limit = query.limit.unwrap_or(60).clamp(1, 200);
    let before = query.before.unwrap_or(total).min(total);
    let start = before.saturating_sub(limit);
    let page: Vec<Value> = messages
        .into_iter()
        .skip(start)
        .take(before.saturating_sub(start))
        .collect();
    let truncated = page.len() < total;
    Json(json!({
        "messages": page,
        // `hasMore`: older messages remain before this page (page back with
        // `before`). `truncated`: this body is a window, not the transcript.
        "hasMore": start > 0,
        "truncated": truncated,
        "totalMessageCount": total,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ModelQuery {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

async fn first_online_session(state: &AppState, user_id: &str) -> Option<String> {
    let registry = state.registry.read().await;
    registry
        .sessions
        .values()
        .find(|session| session.user_id == user_id && session.online)
        .map(|session| session.id.clone())
}

async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ModelQuery>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let Some(session_id) = query
        .session_id
        .or(first_online_session(&state, &auth.user_id).await)
    else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent-offline",
            "no online session",
        );
    };
    match ws::request_agent_typed(
        &state,
        &auth.user_id,
        &session_id,
        json!({"kind":"rpc","command":{"type":"get_available_models"}}),
        Duration::from_secs(30),
    )
    .await
    {
        Ok(payload) => {
            let data = payload
                .get("payload")
                .and_then(|payload| payload.get("data"))
                .cloned()
                .unwrap_or(Value::Null);
            Json(json!({ "models": data.get("models").cloned().unwrap_or(json!([])) }))
                .into_response()
        }
        Err(error) => agent_rpc_error_response(&error),
    }
}

#[derive(Debug, Deserialize)]
struct QuotaQuery {
    provider: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

async fn quota(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<QuotaQuery>,
) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let Some(session_id) = query
        .session_id
        .or(first_online_session(&state, &auth.user_id).await)
    else {
        return Json(json!({ "visible": false })).into_response();
    };
    let payload = ws::request_agent(
        &state,
        &auth.user_id,
        &session_id,
        json!({
            "kind": "rpc",
            "command": {
                "type": "get_quota",
                "provider": query.provider,
                "modelId": query.model_id,
            }
        }),
        Duration::from_secs(30),
    )
    .await;
    match payload {
        Ok(payload) => Json(
            payload
                .get("payload")
                .and_then(|payload| payload.get("data"))
                .cloned()
                .unwrap_or_else(|| json!({ "visible": false })),
        )
        .into_response(),
        // Quota is optional; a provider/agent failure must not break the chat.
        Err(_) => Json(json!({ "visible": false })).into_response(),
    }
}

async fn create_ws_ticket(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth = match require_user(&state, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    let ticket = match state.tickets.issue(&auth.user_id, &auth.token_id) {
        Some(ticket) => ticket,
        None => {
            let mut response = error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "ticket-limit",
                "too many active WebSocket tickets",
            );
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                HeaderValue::from_static("30"),
            );
            return response;
        }
    };
    let mut response = Json(json!({ "ticket": ticket, "expiresInSeconds": 30 })).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn static_handler(method: Method, uri: Uri, headers: HeaderMap) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            "static assets only support GET and HEAD",
        );
    }
    let path = uri.path().trim_start_matches('/');
    // Never let an unknown API/WS path fall back to the SPA shell; clients
    // need a real 404 rather than HTML with status 200.
    if path.starts_with("api/") || path == "ws" || path == "agent" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = if path.is_empty() { "index.html" } else { path };
    let exact = ASSETS.get_file(path);
    // Unknown static paths still serve the shell (deep links keep working),
    // but they must not be cached under the missing path.
    let fallback = exact.is_none();
    let Some(file) = exact.or_else(|| ASSETS.get_file("index.html")) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(file.path())
        .first_or_octet_stream()
        .to_string();
    let asset_path = file.path().to_string_lossy();
    let cache = if fallback {
        "no-store"
    } else if asset_path.ends_with(".html")
        || asset_path.ends_with("sw.js")
        || asset_path.ends_with(".webmanifest")
        || asset_path.ends_with(".js")
        || asset_path.ends_with(".mjs")
        || asset_path.ends_with(".css")
    {
        "no-cache"
    } else {
        "public, max-age=300"
    };
    let etag = (!fallback).then(|| asset_etag(file.contents()));
    if let Some(etag) = etag.as_deref() {
        if etag_matches(headers.get(axum::http::header::IF_NONE_MATCH), etag) {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            if let Ok(value) = HeaderValue::from_str(etag) {
                response
                    .headers_mut()
                    .insert(axum::http::header::ETAG, value);
            }
            insert_static_cache_headers(&mut response, cache);
            return response;
        }
    }
    let mut response = axum::body::Body::from(Bytes::from_static(file.contents())).into_response();
    if let Ok(content_type) = HeaderValue::from_str(&mime) {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, content_type);
    }
    insert_static_cache_headers(&mut response, cache);
    if let Some(etag) = etag {
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response
                .headers_mut()
                .insert(axum::http::header::ETAG, value);
        }
    }
    response
}

/// Cache headers for one embedded asset. Cloudflare rewrites `no-cache` to its
/// Browser Cache TTL when caching static extensions, so `CDN-Cache-Control`
/// keeps a previous deploy from being served at the edge to the service
/// worker; the browser-side validator still makes reloads a cheap 304.
fn insert_static_cache_headers(response: &mut Response, cache: &'static str) {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static(cache),
    );
    response.headers_mut().insert(
        axum::http::header::HeaderName::from_static("cdn-cache-control"),
        HeaderValue::from_static("no-store"),
    );
}

/// Strong validator for an embedded asset. Assets only change with a rebuild,
/// so a content hash is enough and avoids stale-cache bugs between deploys.
fn asset_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:016x}\"")
}

fn weak_etag(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix("W/").unwrap_or(value)
}

fn etag_matches(header: Option<&HeaderValue>, etag: &str) -> bool {
    let Some(value) = header.and_then(|value| value.to_str().ok()) else {
        return false;
    };
    // RFC 9110: If-None-Match uses the weak comparison function. Cloudflare
    // rewrites our strong validator to W/"..." at the edge, so an exact
    // string compare would re-send the whole body on every public reload.
    let target = weak_etag(etag);
    value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || weak_etag(candidate) == target
    })
}

#[allow(clippy::result_large_err)]
fn require_user(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, Response> {
    auth::authenticate_bearer(&state.store, headers, "user").map_err(auth_error_response)
}

fn auth_error_response(error: AuthError) -> Response {
    let status = match error {
        AuthError::Missing | AuthError::Invalid => StatusCode::UNAUTHORIZED,
        AuthError::Revoked | AuthError::Disabled => StatusCode::FORBIDDEN,
        AuthError::WrongKind => StatusCode::FORBIDDEN,
        AuthError::Origin => StatusCode::FORBIDDEN,
    };
    error_response(status, "unauthorized", &error.to_string())
}

/// Answer for a store failure inside an authenticated handler.
///
/// The full error goes to the log: a redb/serde error carries table names,
/// serde diagnostics and absolute `data_dir` paths, and `push.rs` documents
/// exactly that class of leak as the reason it drops response bodies ("an
/// internal-response exfiltration primitive"). The client gets the stable
/// `store-error` code and a constant message.
fn store_error_response(operation: &'static str, error: impl std::fmt::Display) -> Response {
    tracing::warn!(operation, "relay store failure: {error}");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store-error",
        "internal relay error",
    )
}

/// Answer for a failed agent RPC. `AgentRpcError` owns the status/code/message
/// triple; this only renders it (and keeps store detail in the log).
fn agent_rpc_error_response(error: &ws::AgentRpcError) -> Response {
    if let ws::AgentRpcError::Store(inner) = error {
        // Already logged by `request_agent_typed`; still never echo it.
        tracing::debug!("agent rpc store failure: {inner}");
    }
    error_response(error.status(), error.code(), error.message())
}

pub fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response()
}
