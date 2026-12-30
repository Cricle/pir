use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{self, AuthContext};
use crate::metrics::Metrics;
use crate::outbound::{outbound_channel, OutboundSender};
use crate::protocol::{
    json_line, AgentEnvelope, AgentHello, ClientEnvelope, ModelDescriptor, SessionDescriptor,
};
use crate::registry::{AttachRejection, AttachRequest, ClientId, PendingReply};
use crate::state::AppState;
use crate::store::{
    SessionBatchReport, SessionDeleteOutcome, SessionDiscardReason, SessionOfflineReport,
    SessionWriteOutcome, SessionWriter,
};

#[derive(Debug, Deserialize)]
pub struct WsQuery {
    pub ticket: Option<String>,
}

pub async fn agent_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !auth::origin_allowed(&headers, &state.config.allowed_origins) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let auth = match auth::authenticate_bearer(&state.store, &headers, "device") {
        Ok(auth) => auth,
        Err(error) => {
            return crate::http::error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                &error.to_string(),
            )
        }
    };
    // Count the socket, not the registration: `agent_loop` parks a pre-hello
    // socket for up to 10 s, and the device only appears in the registry
    // after `hello`, so a registry count can never bound these.
    let Some(connection_permit) = state.try_acquire_connection() else {
        tracing::warn!(
            limit = state.config.max_connections,
            "refusing agent websocket upgrade: inbound connection limit reached"
        );
        return crate::http::error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "connection-limit",
            "server connection limit reached",
        );
    };
    let max = state.config.max_ws_message_bytes;
    ws.max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| agent_loop(state, auth, socket, connection_permit))
}

async fn agent_loop(
    state: AppState,
    auth: AuthContext,
    socket: WebSocket,
    _connection_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = outbound_channel(
        state.config.max_agent_queue,
        state.config.max_outbound_queue_bytes,
    );
    Metrics::incr(&state.metrics.ws_connections);

    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if sender
                .send(Message::Text(line.as_ref().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let first = tokio::time::timeout(Duration::from_secs(10), receiver.next()).await;
    let hello = match first {
        Ok(Some(Ok(Message::Text(text)))) => {
            let value: Value = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(error) => {
                    let _ = tx
                        .send(json_line(json!({"type":"hello-error","error":{"code":"invalid-json","message":error.to_string()}})))
                        .await;
                    drop(tx);
                    let _ = writer.await;
                    return;
                }
            };
            if value.get("type").and_then(Value::as_str) != Some("hello") {
                let _ = tx
                    .send(json_line(json!({"type":"hello-error","error":{"code":"expected-hello","message":"first frame must be hello"}})))
                    .await;
                drop(tx);
                let _ = writer.await;
                return;
            }
            match serde_json::from_value::<AgentHello>(value) {
                Ok(hello) => hello,
                Err(error) => {
                    let _ = tx
                        .send(json_line(json!({"type":"hello-error","error":{"code":"invalid-hello","message":error.to_string()}})))
                        .await;
                    drop(tx);
                    let _ = writer.await;
                    return;
                }
            }
        }
        _ => {
            drop(tx);
            let _ = writer.await;
            return;
        }
    };

    if hello.version != crate::protocol::PROTOCOL_VERSION {
        let _ = tx
            .send(json_line(json!({"type":"hello-error","error":{"code":"version-mismatch","message":"unsupported protocol version"}})))
            .await;
        drop(tx);
        let _ = writer.await;
        return;
    }
    if let Err(message) = crate::protocol::validate_agent_hello(&hello) {
        let _ = tx
            .send(json_line(
                json!({"type":"hello-error","error":{"code":"invalid-hello","message":message}}),
            ))
            .await;
        drop(tx);
        let _ = writer.await;
        return;
    }
    if hello.sessions.len() > state.config.max_sessions_per_user {
        let _ = tx
            .send(json_line(json!({"type":"hello-error","error":{"code":"session-quota","message":"too many sessions in hello"}})))
            .await;
        drop(tx);
        let _ = writer.await;
        return;
    }
    // Both catalog reads fail closed. `.ok().flatten()` used to turn a store
    // error into "no device row", the quota count into 0, and the hello was
    // admitted anyway once the DB recovered: a fail-open device quota.
    let existing_device = match state.store.find_device_by_id(&hello.device_id) {
        Ok(device) => device,
        Err(error) => {
            tracing::warn!(
                device_id = hello.device_id.as_str(),
                "device lookup failed; refusing hello: {error}"
            );
            let _ = tx
                .send(json_line(json!({"type":"hello-error","error":{"code":"store-unavailable","message":"relay store is unavailable"}})))
                .await;
            drop(tx);
            let _ = writer.await;
            return;
        }
    };
    if existing_device.is_none() {
        let active_devices = match state.store.list_devices(&auth.user_id) {
            Ok(devices) => devices
                .iter()
                .filter(|device| device.revoked_at.is_none())
                .count(),
            Err(error) => {
                tracing::warn!(
                    user_id = auth.user_id.as_str(),
                    "device quota check failed; refusing hello: {error}"
                );
                let _ = tx
                    .send(json_line(json!({"type":"hello-error","error":{"code":"store-unavailable","message":"relay store is unavailable"}})))
                    .await;
                drop(tx);
                let _ = writer.await;
                return;
            }
        };
        if active_devices >= state.config.max_devices_per_user {
            let _ = tx
                .send(json_line(json!({"type":"hello-error","error":{"code":"device-quota","message":"device quota exceeded"}})))
                .await;
            drop(tx);
            let _ = writer.await;
            return;
        }
    }
    if let Some(bound_device) = auth.device_id.as_deref() {
        if !bound_device.is_empty() && bound_device != hello.device_id {
            let _ = tx
                .send(json_line(json!({"type":"hello-error","error":{"code":"device-mismatch","message":"token is bound to another device"}})))
                .await;
            drop(tx);
            let _ = writer.await;
            return;
        }
    }

    let device_name = hello
        .device_name
        .clone()
        .unwrap_or_else(|| hello.device_id.clone());
    if let Err(error) = state.store.ensure_device(
        &auth.user_id,
        &hello.device_id,
        &device_name,
        hello.platform.as_deref(),
    ) {
        // Store detail (table names, absolute data_dir paths) stays in the
        // log; the agent gets a stable code and a constant message.
        tracing::warn!(
            device_id = hello.device_id.as_str(),
            "device registration failed: {error}"
        );
        let _ = tx
            .send(json_line(json!({"type":"hello-error","error":{"code":"device-registration-failed","message":"device registration failed"}})))
            .await;
        drop(tx);
        let _ = writer.await;
        return;
    }
    let (close_tx, mut close_rx) = tokio::sync::oneshot::channel::<()>();
    let registration = {
        let mut registry = state.registry.write().await;
        if registry.can_add_sessions(
            &auth.user_id,
            &hello.device_id,
            &hello.sessions,
            state.config.max_sessions_per_user,
        ) {
            Some(registry.register_device(&auth.user_id, &hello, tx.clone(), Some(close_tx)))
        } else {
            None
        }
    };
    let Some((session_ids, connection_id, stale_session_ids)) = registration else {
        let _ = tx
            .send(json_line(json!({"type":"hello-error","error":{"code":"session-quota","message":"user session quota exceeded"}})))
            .await;
        drop(tx);
        let _ = writer.await;
        return;
    };
    // Fencing identity for every store write this connection makes. Registry
    // connection ids are monotonic, so a superseded socket sorts below the
    // reconnect that replaced it and its writes are discarded by the store
    // instead of landing on rows the successor already owns.
    let session_writer = state.store.writer(connection_id);
    if !stale_session_ids.is_empty() {
        // One write transaction for the whole stale set (each per-id call
        // committed with immediate durability), then one registry lock. A
        // single undecodable row fails the whole batch, so retry per id:
        // otherwise every stale session stays persisted as online. The mark is
        // fenced by this connection's writer, so a stale socket cannot flip a
        // row its successor already owns offline.
        match state.store.mark_sessions_offline_if_current(
            &auth.user_id,
            session_writer,
            &stale_session_ids,
        ) {
            Ok(report) => log_offline_report("stale-session offline mark", &report),
            Err(error) => {
                tracing::warn!(
                    sessions = stale_session_ids.len(),
                    "batch stale-session offline mark failed; retrying per session: {error}"
                );
                for id in &stale_session_ids {
                    match state.store.mark_sessions_offline_if_current(
                        &auth.user_id,
                        session_writer,
                        std::slice::from_ref(id),
                    ) {
                        Ok(report) => log_offline_report("stale-session offline mark", &report),
                        Err(error) => {
                            tracing::warn!("stale-session offline mark failed for {id}: {error}");
                        }
                    }
                }
            }
        }
        let mut registry = state.registry.write().await;
        registry.remove_pending_for_sessions(&stale_session_ids);
    }
    let mut deleted_session_ids: Vec<String> = Vec::new();
    match state.store.upsert_sessions_batch_if_current(
        &auth.user_id,
        &hello.device_id,
        session_writer,
        &hello.sessions,
        true,
    ) {
        Ok(report) => {
            log_batch_report(&report);
            deleted_session_ids = report.discarded_deleted_ids;
        }
        Err(error) => {
            // A bad row fails the whole transaction, so retry per descriptor;
            // each retry stays fenced and a discarded row is simply skipped.
            tracing::warn!("batch session upsert failed: {error}");
            for descriptor in &hello.sessions {
                match state.store.upsert_session_if_current(
                    &auth.user_id,
                    &hello.device_id,
                    session_writer,
                    descriptor,
                    true,
                ) {
                    Ok(SessionWriteOutcome::Written { .. }) => {}
                    Ok(SessionWriteOutcome::Discarded(reason)) => {
                        if reason == SessionDiscardReason::Deleted {
                            deleted_session_ids
                                .push(format!("{}:{}", hello.device_id, descriptor.id));
                        }
                        tracing::debug!(
                            device_id = hello.device_id.as_str(),
                            session_id = descriptor.id.as_str(),
                            ?reason,
                            "hello session upsert discarded"
                        );
                    }
                    Err(error) => {
                        tracing::warn!("session upsert failed for {}: {error}", descriptor.id);
                    }
                }
            }
        }
    }
    // `register_device` mirrored every descriptor into the live registry
    // before the store decided. A `UserDeleted`/`LegacyDeleted` row stays
    // deleted (sticky), so those registry entries are ghosts: drop them so
    // they cannot be counted, subscribed or offered as a selection. The
    // catalog broadcast below (after `hello-ok`) reflects the removal; the
    // removed sessions' subscribers get `session-gone` from
    // `remove_session_id` itself.
    drop_deleted_sessions_from_registry(&state, &deleted_session_ids).await;
    let _ = state.store.touch_device(&hello.device_id);
    state
        .store
        .audit(Some(&auth.user_id), "agent.connect", Some(&hello.device_id));

    let hello_ok = json!({
        "type": "hello-ok",
        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
        "deviceId": hello.device_id,
        "sessionIds": session_ids,
        "capabilities": crate::protocol::SERVER_CAPABILITIES,
    });
    if tx.send(json_line(hello_ok)).await.is_err() {
        drop(tx);
        let _ = writer.await;
        return;
    }
    broadcast_catalog(&state, &auth.user_id).await;

    // A phone that is still subscribed to one of this device's sessions kept
    // its subscription across the reconnect, but the relay forwards no
    // transcript itself and used to ask for a fresh snapshot only on
    // `session-select`. Frames the agent produced while the link was down
    // (notably a turn completing on a POOL child) therefore left the selected
    // view stale, with a spinner latched. Ask the just-registered connection
    // for a snapshot of every session that still has subscribers; the agent
    // turns this into `session-select` (pool children only) + `refresh`
    // (`resync_client_lines`). `try_send` because the registry lock is held and
    // a reconnect must not block on a full agent queue: a dropped request is
    // repaired by the next select or status frame.
    {
        let registry = state.registry.read().await;
        if registry.connection_is_current(&hello.device_id, connection_id) {
            for session in registry.sessions.values() {
                if session.device_id != hello.device_id || session.subscribers.is_empty() {
                    continue;
                }
                let resync = json_line(json!({
                    "type":"resync",
                    "sessionId":session.local_id,
                    "reason":"agent-reconnected"
                }));
                if tx.try_send(resync).is_err() {
                    tracing::debug!(
                        device_id = hello.device_id.as_str(),
                        session_id = session.local_id.as_str(),
                        "reconnect resync not queued (agent queue full or closed)"
                    );
                }
            }
        }
    }

    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_seen = Instant::now();

    loop {
        tokio::select! {
            message = receiver.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if !token_active(&state, &auth.token_id) {
                            break;
                        }
                        last_seen = Instant::now();
                        Metrics::incr(&state.metrics.agent_frames);
                        handle_agent_text(
                            &state,
                            &auth,
                            &hello.device_id,
                            connection_id,
                            session_writer,
                            &text,
                        )
                        .await;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        last_seen = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Binary(_))) => {}
                    Some(Err(_)) => break,
                }
            }
            _ = ping.tick() => {
                if !token_active(&state, &auth.token_id) {
                    break;
                }
                if last_seen.elapsed() > Duration::from_secs(state.config.idle_timeout_secs) {
                    break;
                }
                if tx.try_send(json_line(json!({"type":"ping"}))).is_err() {
                    break;
                }
            }
            _ = &mut close_rx => break,
        }
    }

    let cleanup_current = {
        let mut registry = state.registry.write().await;
        let current = registry
            .devices
            .get(&hello.device_id)
            .is_some_and(|device| device.connection_id == connection_id);
        registry.unregister_device(&hello.device_id, Some(connection_id));
        if current {
            registry.remove_pending_for_device(&hello.device_id);
        }
        current
    };
    if cleanup_current {
        // Fenced by this connection's writer: a reconnect that registered
        // after the registry check above has a newer writer, so its freshly
        // (re)persisted rows are skipped instead of taken offline.
        match state
            .store
            .mark_device_sessions_offline_if_current(&hello.device_id, session_writer)
        {
            Ok(report) => log_offline_report("device disconnect offline mark", &report),
            Err(error) => {
                tracing::warn!(
                    device_id = hello.device_id.as_str(),
                    "device session offline mark failed: {error}"
                );
            }
        }
        state.store.audit(
            Some(&auth.user_id),
            "agent.disconnect",
            Some(&hello.device_id),
        );
        broadcast_catalog(&state, &auth.user_id).await;
    }
    drop(tx);
    writer.abort();
    let _ = writer.await;
}

async fn handle_agent_text(
    state: &AppState,
    auth: &AuthContext,
    device_id: &str,
    connection_id: u64,
    writer: SessionWriter,
    text: &str,
) {
    let Ok(envelope) = serde_json::from_str::<AgentEnvelope>(text) else {
        tracing::debug!(device_id, bytes = text.len(), "agent envelope rejected");
        return;
    };
    {
        let registry = state.registry.read().await;
        if !registry
            .devices
            .get(device_id)
            .is_some_and(|device| device.connection_id == connection_id)
        {
            return;
        }
    }
    match envelope.r#type.as_str() {
        "frame" => {
            Metrics::incr(&state.metrics.event_frames);
            let Some(local_id) = envelope.session_id else {
                return;
            };
            let Some(payload) = envelope.payload else {
                return;
            };
            // The relay owns the `sessions` channel: it synthesizes the catalog
            // (device-prefixed ids, online flags, pending-UI details) and the
            // selected acknowledgement. An agent's own local catalog uses bare
            // ids (`parent-session`, `active-session-N`); forwarding it would
            // overwrite the client's list with rows it can never select.
            if payload.get("channel").and_then(Value::as_str) == Some("sessions") {
                return;
            }
            // Controlled custom-event lane: namespaced, size-bounded, and
            // relayed only for an existing owned session.
            if payload
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with("phone.custom."))
                && serde_json::to_vec(&payload)
                    .map(|bytes| bytes.len() > 64 * 1024)
                    .unwrap_or(true)
            {
                return;
            }
            let catalog_id = format!("{device_id}:{local_id}");
            let custom_event = payload
                .get("type")
                .and_then(Value::as_str)
                .filter(|name| name.starts_with("phone.custom."));
            let (live_connection, owns_session, custom_allowed) = {
                let registry = state.registry.read().await;
                let device = registry.devices.get(device_id);
                let live = device.is_some_and(|device| device.connection_id == connection_id);
                let custom_allowed = custom_event.is_none_or(|name| {
                    device.is_some_and(|device| {
                        device.custom_events.contains(name)
                            || device.custom_events.contains("phone.custom.*")
                    })
                });
                let owned = registry
                    .sessions
                    .get(&catalog_id)
                    .map(|session| {
                        session.device_id == device_id && session.user_id == auth.user_id
                    })
                    .unwrap_or(false);
                (live, owned, custom_allowed)
            };
            if !live_connection || !owns_session || !custom_allowed {
                tracing::debug!(
                    device_id,
                    local_id,
                    live = live_connection,
                    owned = owns_session,
                    custom_allowed,
                    "agent frame dropped"
                );
                return;
            }
            // Browser Web Push runs outside the WebSocket: approval requests,
            // finished turns and background completions are the three events a
            // locked phone must still see. The send is detached so a slow push
            // service can never stall the agent reader.
            if let Some(push) = state.push.clone() {
                let label = {
                    let registry = state.registry.read().await;
                    registry
                        .sessions
                        .get(&catalog_id)
                        .and_then(|session| session.descriptor.label.clone())
                        .filter(|label| !label.trim().is_empty())
                        .unwrap_or_else(|| local_id.clone())
                };
                if let Some((title, body, tag, dedupe)) =
                    push_notice(&payload, &label, &local_id, &catalog_id)
                {
                    let user_id = auth.user_id.clone();
                    let session_id = catalog_id.clone();
                    let store = state.store.clone();
                    let metrics = Arc::clone(&state.metrics);
                    tokio::spawn(async move {
                        push.notify(
                            &store,
                            &metrics,
                            &user_id,
                            &session_id,
                            &title,
                            &body,
                            &tag,
                            &dedupe,
                        )
                        .await;
                    });
                }
            }
            // The agent's status frame carries the live label/model/thinking/
            // streaming state. Keep the catalog row fresh without requiring a
            // separate metadata message.
            if let Some(descriptor) = descriptor_from_status(&payload, &local_id) {
                if let Err(message) = crate::protocol::validate_session_descriptor(&descriptor) {
                    tracing::debug!(
                        device_id,
                        local_id,
                        message,
                        "agent status metadata rejected"
                    );
                    return;
                }
                let changed = {
                    let mut registry = state.registry.write().await;
                    // A reconnect may have replaced this socket since the entry
                    // check; a stale connection must not rewrite the catalog
                    // row its successor already owns.
                    if !registry.connection_is_current(device_id, connection_id) {
                        return;
                    }
                    match registry.upsert_session_limited(
                        &auth.user_id,
                        device_id,
                        &descriptor,
                        true,
                        state.config.max_sessions_per_user,
                    ) {
                        Some((_, changed)) => changed,
                        None => {
                            tracing::warn!(
                                device_id,
                                local_id,
                                "agent status exceeded session quota"
                            );
                            return;
                        }
                    }
                };
                if changed {
                    // Fenced by this connection: a status frame from a socket
                    // a reconnect replaced between the registry check and this
                    // write is discarded, never merged into the row its
                    // successor owns. A discarded write changed no store state,
                    // so no catalog broadcast is due.
                    match state.store.upsert_session_if_current(
                        &auth.user_id,
                        device_id,
                        writer,
                        &descriptor,
                        true,
                    ) {
                        Ok(SessionWriteOutcome::Written { .. }) => {
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                        Ok(SessionWriteOutcome::Discarded(SessionDiscardReason::Deleted)) => {
                            // The row carries a sticky user-delete tombstone,
                            // so the registry row this frame just upserted is
                            // a ghost. Drop it (and its pending commands) and
                            // refresh the catalog once so phones stop offering
                            // it; no "success" catalog is sent.
                            drop_deleted_sessions_from_registry(
                                state,
                                std::slice::from_ref(&catalog_id),
                            )
                            .await;
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                        Ok(SessionWriteOutcome::Discarded(reason)) => {
                            // `StaleWriter` is not a deletion: a reconnect's
                            // registry check already decided that path, so the
                            // registry row is left alone.
                            tracing::debug!(
                                device_id,
                                local_id,
                                ?reason,
                                "agent status store write discarded"
                            );
                        }
                        Err(error) => {
                            // The registry already reflects the frame; keep the
                            // historical best-effort catalog refresh.
                            tracing::warn!(
                                device_id,
                                local_id,
                                "agent status store write failed: {error}"
                            );
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                    }
                }
            }
            // Mode-plugin plan/worker approvals are not extension dialogs:
            // they live in the status cells (`foreman_approvals`). Push once
            // per 0→N transition so a locked phone hears about the first
            // pending approval without a push per status repaint.
            let is_status_frame = payload.get("event").and_then(Value::as_str) == Some("status")
                || payload.get("type").and_then(Value::as_str) == Some("status")
                || payload.pointer("/data/statusCells").is_some()
                || payload.get("statusCells").is_some();
            if is_status_frame {
                let approvals = payload
                    .pointer("/data/statusCells/foreman_approvals")
                    .or_else(|| payload.pointer("/statusCells/foreman_approvals"))
                    .and_then(Value::as_str)
                    .and_then(|text| text.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                let changed = {
                    let mut registry = state.registry.write().await;
                    registry
                        .sessions
                        .get_mut(&catalog_id)
                        .map(|session| {
                            let previous = session.last_approvals;
                            session.last_approvals = approvals;
                            previous != approvals
                        })
                        .unwrap_or(false)
                };
                if changed && approvals > 0 {
                    if let Some(push) = state.push.clone() {
                        let label = {
                            let registry = state.registry.read().await;
                            registry
                                .sessions
                                .get(&catalog_id)
                                .and_then(|session| session.descriptor.label.clone())
                                .filter(|label| !label.trim().is_empty())
                                .unwrap_or_else(|| local_id.clone())
                        };
                        let user_id = auth.user_id.clone();
                        let session_id = catalog_id.clone();
                        let store = state.store.clone();
                        let metrics = Arc::clone(&state.metrics);
                        let body = format!(
                            "{label} has {approvals} pending approval{}.",
                            if approvals == 1 { "" } else { "s" }
                        );
                        let tag = format!("approvals-{local_id}");
                        let dedupe = format!("approvals:{catalog_id}:{approvals}");
                        tokio::spawn(async move {
                            push.notify(
                                &store,
                                &metrics,
                                &user_id,
                                &session_id,
                                "Approval needed",
                                &body,
                                &tag,
                                &dedupe,
                            )
                            .await;
                        });
                    }
                }
            }
            // Snapshot state is authoritative for the transcript size: a
            // status publish can race the session write and leave the catalog
            // row at 0 while get_state already reports the real count. Patch
            // only the count, so the rest of the descriptor is untouched.
            if payload.get("channel").and_then(Value::as_str) == Some("snapshot") {
                let count = payload
                    .get("state")
                    .and_then(|state| state.get("messageCount"))
                    .and_then(Value::as_u64)
                    .or_else(|| payload.get("totalMessageCount").and_then(Value::as_u64));
                if let Some(count) = count {
                    let descriptor = crate::protocol::SessionDescriptor {
                        id: local_id.clone(),
                        message_count: Some(count),
                        ..Default::default()
                    };
                    let changed = {
                        let mut registry = state.registry.write().await;
                        // Same stale-socket guard as the status metadata path:
                        // a replaced connection must not patch the row its
                        // successor just (re)registered.
                        if !registry.connection_is_current(device_id, connection_id) {
                            return;
                        }
                        if !registry.sessions.contains_key(&catalog_id) {
                            false
                        } else {
                            match registry.upsert_session_limited(
                                &auth.user_id,
                                device_id,
                                &descriptor,
                                true,
                                state.config.max_sessions_per_user,
                            ) {
                                Some((_, changed)) => changed,
                                None => false,
                            }
                        }
                    };
                    if changed {
                        // Same fence as the status metadata path: a stale
                        // snapshot must not patch the count of the row its
                        // successor already (re)registered.
                        match state.store.upsert_session_if_current(
                            &auth.user_id,
                            device_id,
                            writer,
                            &descriptor,
                            true,
                        ) {
                            Ok(SessionWriteOutcome::Written { .. }) => {
                                broadcast_catalog(state, &auth.user_id).await;
                            }
                            Ok(SessionWriteOutcome::Discarded(SessionDiscardReason::Deleted)) => {
                                // Same sticky-delete handling as the status
                                // path: the registry copy must not survive.
                                drop_deleted_sessions_from_registry(
                                    state,
                                    std::slice::from_ref(&catalog_id),
                                )
                                .await;
                                broadcast_catalog(state, &auth.user_id).await;
                            }
                            Ok(SessionWriteOutcome::Discarded(reason)) => {
                                tracing::debug!(
                                    device_id,
                                    local_id,
                                    ?reason,
                                    "agent snapshot count write discarded"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    device_id,
                                    local_id,
                                    "agent snapshot count write failed: {error}"
                                );
                                broadcast_catalog(state, &auth.user_id).await;
                            }
                        }
                    }
                }
            }
            // Responses are routed to the originating phone only, never
            // broadcast to every subscriber of the session.
            if let Some(forward_id) = response_forward_id(&payload) {
                let pending = {
                    let mut registry = state.registry.write().await;
                    registry.take_pending_for(&forward_id, &auth.user_id, device_id, &catalog_id)
                };
                let Some(pending) = pending else {
                    // An rpc response with no pending entry (timed out,
                    // superseded, or a forged id) is origin-only: dropping it
                    // here keeps it out of the status cache, the replay ring,
                    // and every subscriber broadcast.
                    tracing::debug!(
                        device_id,
                        local_id,
                        forward_id,
                        "unmatched rpc response dropped"
                    );
                    return;
                };
                let mut corrected = payload;
                match pending.reply {
                    crate::registry::PendingReply::Client {
                        client_id,
                        original_id,
                    } => {
                        if let Some(original) = original_id {
                            if let Some(object) =
                                corrected.get_mut("payload").and_then(Value::as_object_mut)
                            {
                                object.insert("id".to_owned(), Value::String(original));
                            }
                        }
                        let line = json_line(corrected);
                        let registry = state.registry.read().await;
                        if let Some(client) = registry.clients.get(&client_id) {
                            let _ = client.tx.try_send(line);
                        }
                    }
                    crate::registry::PendingReply::Http { tx } => {
                        let _ = tx.send(corrected);
                    }
                }
                return;
            }
            // Only the status channel is cached for late subscribers; every
            // other frame is relay-only. Serialize the cache line only for
            // status (a snapshot is often hundreds of KiB and must not be
            // serialized twice).
            let status_line = if payload.get("channel").and_then(Value::as_str) == Some("server")
                && payload.get("event").and_then(Value::as_str) == Some("status")
            {
                Some(crate::protocol::json_line_ref(&payload))
            } else {
                None
            };
            // Phase 1 (registry lock, O(1)): re-check the connection, reserve
            // this frame's (epoch, seq) and stamp it into the payload. Nothing
            // is serialized here, so a multi-MiB snapshot cannot stall other
            // users' registry reads.
            let pending = {
                let mut registry = state.registry.write().await;
                registry.begin_frame(device_id, &catalog_id, payload, connection_id)
            };
            let Some(frame) = pending else {
                tracing::debug!(device_id, local_id, "agent frame dropped at begin");
                return;
            };
            // Phase 2 (lock released): serialize once for replay + subscribers.
            // The expensive part for snapshots, kept off the registry lock.
            let line: Arc<str> = Arc::from(frame.payload.to_string());
            // Phase 3 (registry lock): publish only if this frame is still the
            // direct successor of the session's published cursor for the live
            // connection. A stale or reordered frame drops without touching
            // the status cache, replay ring or subscribers.
            let committed = {
                let mut registry = state.registry.write().await;
                let reorder_drops = registry.frame_reorder_dropped();
                let committed = registry.commit_frame(frame, line);
                if committed.is_none() && registry.frame_reorder_dropped() > reorder_drops {
                    Metrics::incr(&state.metrics.frame_reorder_dropped);
                }
                if committed.is_some() {
                    // The cache mirrors what late subscribers may receive, so
                    // only a frame that actually published may refresh it.
                    if let Some(line) = &status_line {
                        registry.cache_status_line(&catalog_id, line);
                    }
                }
                committed
            };
            // Counters track published frames, not attempts: a frame dropped
            // at phase 1 or 3 never reached the replay ring or a subscriber.
            if let Some(deliveries) = committed {
                Metrics::incr(&state.metrics.broadcast_frames);
                Metrics::add(&state.metrics.broadcast_deliveries, deliveries as u64);
            }
        }
        "session-upsert" => {
            if let Some(descriptor) = envelope.session {
                if let Err(message) = crate::protocol::validate_session_descriptor(&descriptor) {
                    tracing::debug!(
                        device_id,
                        session_id = descriptor.id.as_str(),
                        message,
                        "agent session metadata rejected"
                    );
                    return;
                }
                let changed = {
                    let mut registry = state.registry.write().await;
                    if !registry.connection_is_current(device_id, connection_id) {
                        return;
                    }
                    match registry.upsert_session_limited(
                        &auth.user_id,
                        device_id,
                        &descriptor,
                        true,
                        state.config.max_sessions_per_user,
                    ) {
                        Some((_, changed)) => changed,
                        None => {
                            tracing::warn!(
                                device_id,
                                session_id = descriptor.id.as_str(),
                                "agent session quota exceeded"
                            );
                            return;
                        }
                    }
                };
                tracing::debug!(
                    device_id,
                    session_id = descriptor.id.as_str(),
                    kind = descriptor.kind.as_deref().unwrap_or(""),
                    changed,
                    "agent session upsert"
                );
                if changed {
                    // Only a fence-passing write may refresh the catalog; a
                    // discarded one changed nothing (the successor's row wins).
                    match state.store.upsert_session_if_current(
                        &auth.user_id,
                        device_id,
                        writer,
                        &descriptor,
                        true,
                    ) {
                        Ok(SessionWriteOutcome::Written { .. }) => {
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                        Ok(SessionWriteOutcome::Discarded(SessionDiscardReason::Deleted)) => {
                            // `session-upsert` has no `owns_session` gate, so
                            // this is the one metadata frame that can re-add a
                            // user-deleted session to the registry; drop it
                            // again and refresh the catalog once.
                            let catalog_id = format!("{device_id}:{}", descriptor.id);
                            drop_deleted_sessions_from_registry(
                                state,
                                std::slice::from_ref(&catalog_id),
                            )
                            .await;
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                        Ok(SessionWriteOutcome::Discarded(reason)) => {
                            tracing::debug!(
                                device_id,
                                session_id = descriptor.id.as_str(),
                                ?reason,
                                "agent session upsert discarded"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                device_id,
                                session_id = descriptor.id.as_str(),
                                "agent session upsert failed: {error}"
                            );
                            // Preserve the historical best-effort refresh: the
                            // registry row is already updated.
                            broadcast_catalog(state, &auth.user_id).await;
                        }
                    }
                }
            }
        }
        "session-remove" => {
            if let Some(session_id) = envelope.session_id {
                let catalog_id = format!("{device_id}:{session_id}");
                {
                    let mut registry = state.registry.write().await;
                    // A replaced connection must not delete the session its
                    // successor may already own/report.
                    if !registry.connection_is_current(device_id, connection_id) {
                        return;
                    }
                    registry.remove_session(device_id, &session_id);
                    registry.remove_pending_for_session(&catalog_id);
                }
                // The store tombstone is written outside the registry lock: a
                // reconnect's `register_device` may interleave between the
                // check above and this write, and the conditional delete
                // discards a superseded writer instead of tombstoning the row
                // the new connection just (re)persisted. `AlreadyDeleted` keeps
                // the previous no-op fan-out; `Discarded(StaleWriter)` only
                // concerns the store row — the registry row was already removed
                // above under the connection check, so there is nothing left to
                // broadcast.
                match state
                    .store
                    .soft_delete_session_if_current(&auth.user_id, writer, &catalog_id)
                {
                    Ok(SessionDeleteOutcome::Deleted { .. })
                    | Ok(SessionDeleteOutcome::AlreadyDeleted) => {
                        broadcast_catalog(state, &auth.user_id).await;
                    }
                    Ok(SessionDeleteOutcome::Discarded(reason))
                        if matches!(
                            reason,
                            SessionDiscardReason::CorruptWriter
                                | SessionDiscardReason::CorruptSession
                        ) =>
                    {
                        // The store row (including its persisted `online` flag)
                        // was left untouched because it cannot be decoded, so
                        // the catalog may keep offering it as online while the
                        // registry row is already gone. Warn and refresh once
                        // instead of silently swallowing the discard.
                        tracing::warn!(
                            device_id,
                            session_id,
                            ?reason,
                            "agent session delete discarded on a corrupt store row; catalog may still show it online"
                        );
                        broadcast_catalog(state, &auth.user_id).await;
                    }
                    Ok(SessionDeleteOutcome::Discarded(reason)) => {
                        tracing::debug!(
                            device_id,
                            session_id,
                            ?reason,
                            "agent session delete discarded"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            device_id,
                            session_id,
                            "agent session delete failed: {error}"
                        );
                        // Preserve the historical best-effort refresh: the
                        // registry row is already gone.
                        broadcast_catalog(state, &auth.user_id).await;
                    }
                }
            }
        }
        "pong" | "ping" => {}
        _ => {}
    }
}

/// Drop catalog ids the store reports as user-deleted from the live registry.
///
/// The metadata paths (`hello`, `status`, `snapshot`, `session-upsert`)
/// mirror a descriptor into the registry before the fenced store write
/// decides. When that write answers `Discarded(Deleted)` the row carries a
/// sticky `UserDeleted`/`LegacyDeleted` tombstone, so the in-memory copy is a
/// ghost: counted against quotas, subscribable, and offered by the catalog
/// while the store will never serve it. `remove_session_id` also updates the
/// subscribers/online/cache counters, drops the id from its device, and sends
/// `session-gone` to its subscribers; pending commands fail the same way.
///
/// The caller must not hold the registry lock, and the store must never be
/// called from inside it (this helper takes only the registry lock).
async fn drop_deleted_sessions_from_registry(state: &AppState, catalog_ids: &[String]) {
    if catalog_ids.is_empty() {
        return;
    }
    {
        let mut registry = state.registry.write().await;
        for catalog_id in catalog_ids {
            registry.remove_session_id(catalog_id);
            registry.remove_pending_for_session(catalog_id);
        }
    }
    tracing::info!(
        count = catalog_ids.len(),
        "user-deleted sessions dropped from the live registry"
    );
}

/// Log a fenced offline mark. Skips/corruption mean some stale rows stayed
/// persisted as online (or an agent fence failed closed), so they are worth a
/// warning; a clean tally stays at debug.
fn log_offline_report(context: &'static str, report: &SessionOfflineReport) {
    if report.skipped_stale > 0
        || report.skipped_deleted > 0
        || report.corrupt > 0
        || report.missing > 0
    {
        tracing::warn!(
            context,
            changed = report.changed,
            claimed = report.claimed,
            skipped_stale = report.skipped_stale,
            skipped_deleted = report.skipped_deleted,
            missing = report.missing,
            corrupt = report.corrupt,
            "session offline mark partially applied"
        );
    } else {
        tracing::debug!(
            context,
            changed = report.changed,
            claimed = report.claimed,
            "session offline mark applied"
        );
    }
}

/// Log the fenced hello batch upsert. Discarded rows are expected only when a
/// stale connection raced a successor (or a deleted row is re-reported), so
/// the tally is surfaced at warn but never broadcast.
fn log_batch_report(report: &SessionBatchReport) {
    if report.discarded_stale > 0 || report.discarded_deleted > 0 || report.corrupt > 0 {
        tracing::warn!(
            written = report.written,
            revived = report.revived,
            discarded_stale = report.discarded_stale,
            discarded_deleted = report.discarded_deleted,
            corrupt = report.corrupt,
            "hello session batch partially applied"
        );
    } else {
        tracing::debug!(
            written = report.written,
            revived = report.revived,
            "hello sessions persisted"
        );
    }
}

fn response_forward_id(payload: &Value) -> Option<String> {
    if payload.get("channel").and_then(Value::as_str) != Some("rpc") {
        return None;
    }
    let inner = payload.get("payload")?;
    if inner.get("type").and_then(Value::as_str) != Some("response") {
        return None;
    }
    inner.get("id").and_then(Value::as_str).map(str::to_owned)
}

pub async fn client_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !auth::origin_allowed(&headers, &state.config.allowed_origins) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (user_id, token_id) = if let Some(ticket) = query.ticket.as_deref() {
        let identity = match state.tickets.redeem(ticket) {
            Some(identity) => identity,
            None => {
                return crate::http::error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid-ticket",
                    "invalid or expired WebSocket ticket",
                )
            }
        };
        match state.store.find_token_by_id(&identity.token_id) {
            Ok(Some(row)) if row.user_id == identity.user_id && row.kind == "user" => {
                if row.revoked_at.is_some()
                    || state
                        .store
                        .find_user_by_id(&identity.user_id)
                        .ok()
                        .flatten()
                        .is_none_or(|user| user.disabled_at.is_some())
                {
                    return crate::http::error_response(
                        StatusCode::FORBIDDEN,
                        "unauthorized",
                        "ticket credential is no longer active",
                    );
                }
                (identity.user_id, identity.token_id)
            }
            _ => {
                return crate::http::error_response(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "ticket credential is invalid",
                )
            }
        }
    } else if let Some(token) = auth::bearer_from_subprotocol(&headers)
        .or_else(|| auth::bearer_token(&headers).map(str::to_owned))
    {
        match auth::authenticate_token(&state.store, &token, "user") {
            Ok(auth) => (auth.user_id, auth.token_id),
            Err(error) => {
                return crate::http::error_response(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    &error.to_string(),
                )
            }
        }
    } else {
        return crate::http::error_response(
            StatusCode::UNAUTHORIZED,
            "missing-token",
            "user token is required",
        );
    };

    // Same inbound-socket budget as `/agent`: the phone socket is counted from
    // the upgrade, not from `alloc_client`, so a connection that stalls before
    // registering cannot slip past the limit.
    let Some(connection_permit) = state.try_acquire_connection() else {
        tracing::warn!(
            limit = state.config.max_connections,
            "refusing phone websocket upgrade: inbound connection limit reached"
        );
        return crate::http::error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "connection-limit",
            "server connection limit reached",
        );
    };
    let max = state.config.max_ws_message_bytes;
    ws.max_message_size(max)
        .max_frame_size(max)
        .protocols(["pi-phone.v1"])
        .on_upgrade(move |socket| {
            client_loop(state, user_id, token_id, socket, connection_permit)
        })
}

/// Cached per-frame liveness. A raw `Store::token_active` opened a read
/// transaction and decoded the token + user rows on every inbound text frame
/// of every socket; the cache revalidates at most once per
/// [`crate::auth::TOKEN_LIVENESS_TTL`] and administrative revokes evict it.
fn token_active(state: &AppState, token_id: &str) -> bool {
    state.token_is_active(token_id)
}
async fn client_loop(
    state: AppState,
    user_id: String,
    token_id: String,
    socket: WebSocket,
    _connection_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = outbound_channel(
        state.config.max_client_queue,
        state.config.max_outbound_queue_bytes,
    );
    Metrics::incr(&state.metrics.ws_connections);
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if sender
                .send(Message::Text(line.as_ref().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let (close_tx, mut close_rx) = tokio::sync::oneshot::channel();
    let client_id: ClientId = {
        let mut registry = state.registry.write().await;
        let id = registry.alloc_client(&user_id, tx.clone());
        registry.set_client_close(id, close_tx);
        id
    };

    let _ = tx.try_send(json_line(build_status(&state, &user_id).await));
    let _ = tx.try_send(json_line(
        build_catalog(&state, &user_id, None, 0, 50, None, None).await,
    ));

    let mut active_session: Option<String> = None;
    let mut ping = tokio::time::interval(Duration::from_secs(60));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            // The relay evicted this client as a slow consumer (its outbound
            // queue rejected a transcript/control frame). Close the socket so
            // the browser reconnects and reselects for a fresh snapshot,
            // instead of appearing connected while receiving no session data.
            _ = &mut close_rx => {
                break;
            }
            message = receiver.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if !token_active(&state, &token_id) {
                            break;
                        }
                        Metrics::incr(&state.metrics.client_frames);
                        handle_client_text(
                            &state,
                            &user_id,
                            client_id,
                            &tx,
                            &mut active_session,
                            &text,
                        )
                        .await;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Binary(_))) => {}
                    Some(Err(_)) => break,
                }
            }
            _ = ping.tick() => {
                if !token_active(&state, &token_id) {
                    break;
                }
                if tx.try_send(json_line(json!({"channel":"server","event":"ping","data":{}}))).is_err() {
                    break;
                }
            }
        }
    }

    {
        let mut registry = state.registry.write().await;
        if let Some(session_id) = &active_session {
            registry.unsubscribe(client_id, session_id);
        }
        registry.remove_pending_for_client(client_id);
        registry.remove_client(client_id);
    }
    drop(tx);
    writer.abort();
    let _ = writer.await;
}

async fn handle_client_text(
    state: &AppState,
    user_id: &str,
    client_id: ClientId,
    tx: &OutboundSender,
    active_session: &mut Option<String>,
    text: &str,
) {
    let Ok(envelope) = serde_json::from_str::<ClientEnvelope>(text) else {
        let _ = tx.try_send(server_error("invalid-json", "invalid JSON"));
        return;
    };
    match envelope.kind.as_str() {
        "sessions/list" => {
            let offset = envelope
                .cursor
                .as_deref()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = envelope.limit.unwrap_or(50).clamp(1, 200);
            let catalog = build_catalog(
                state,
                user_id,
                active_session.as_deref(),
                offset,
                limit,
                envelope.q.as_deref(),
                envelope.device_id.as_deref(),
            )
            .await;
            let _ = tx.try_send(json_line(catalog));
        }
        "session-select" => {
            let Some(session_id) = envelope.session_id else {
                let _ = tx.try_send(server_error("missing-session", "sessionId is required"));
                return;
            };
            let owned = state
                .store
                .get_session(user_id, &session_id)
                .ok()
                .flatten()
                .is_some();
            if !owned {
                tracing::debug!("session-select rejected (not owned): {session_id}");
                let _ = tx.try_send(server_error("session-not-found", "session not found"));
                return;
            }
            // Pre-serialize every control frame this selection may need. The
            // registry call below queues them under ONE write lock, so a live
            // frame broadcast by the agent cannot slip between the ack and the
            // replay, and replay cannot duplicate or overtake live frames.
            let selected_line = json_line(json!({
                "channel": "sessions",
                "event": "selected",
                "data": { "sessionId": session_id }
            }));
            let gap_line = server_error(
                "resume-gap",
                "resume cursor is stale; a fresh snapshot follows",
            );
            let cursor = envelope.after_seq.zip(envelope.epoch);
            let attached = {
                let mut registry = state.registry.write().await;
                registry.attach_subscriber(AttachRequest {
                    client_id,
                    session_id: &session_id,
                    previous_session: active_session.as_deref(),
                    max_clients_per_session: state.config.max_clients_per_session,
                    cursor,
                    selected_ack: selected_line,
                    gap_notice: gap_line,
                })
            };
            let outcome = match attached {
                Ok(outcome) => outcome,
                Err(AttachRejection::UnknownClient) => {
                    // The socket is already gone; nothing left to serve.
                    return;
                }
                Err(AttachRejection::ClientLimit) => {
                    let _ = tx.try_send(server_error(
                        "session-client-limit",
                        "too many phones subscribed to this session",
                    ));
                    return;
                }
                Err(AttachRejection::NotOnline) => {
                    tracing::debug!("session-select rejected (not online): {session_id}");
                    let _ = tx.try_send(server_error("session-not-found", "session is not online"));
                    return;
                }
            };
            tracing::debug!("session-select accepted: {session_id}");
            // The cursor outcome was decided under the same lock that queued
            // the frames; mirror it into the metrics now.
            if outcome.gap {
                Metrics::incr(&state.metrics.replay_gaps);
            }
            Metrics::add(&state.metrics.replayed_frames, outcome.replayed as u64);
            *active_session = Some(session_id.clone());
            if outcome.evicted {
                // The outbound queue rejected the ack or a replayed frame: the
                // client was detached and its close signal fired. Skip the
                // resync; the browser reconnects and reselects for a snapshot.
                tracing::debug!("session-select evicted slow client: {session_id}");
                return;
            }
            // Never serve transcript content from server memory: ask the
            // owning agent for a fresh snapshot instead. Clone the device
            // sender under a short read lock and send outside it.
            let resync = json_line(json!({
                "type":"resync","sessionId":outcome.local_id,"reason":"client-joined"
            }));
            let device_tx = {
                let registry = state.registry.read().await;
                registry
                    .devices
                    .get(&outcome.device_id)
                    .map(|device| device.tx.clone())
            };
            if let Some(device_tx) = device_tx {
                let _ = device_tx.try_send(resync);
            }
        }
        "refresh"
        | "rpc"
        | "local-command"
        | "load-earlier-messages"
        | "session-parent-new"
        | "session-spawn" => {
            let Some(session_id) = active_session.clone() else {
                tracing::debug!("command rejected: no active session");
                let _ = tx.try_send(server_error("no-session", "select a session first"));
                return;
            };
            forward_command(state, user_id, client_id, &session_id, text).await;
        }
        "ping" => {
            let _ = tx.try_send(json_line(
                json!({"channel":"server","event":"pong","data":{}}),
            ));
        }
        other => {
            let _ = tx.try_send(server_error(
                "unknown-message",
                &format!("unknown message kind: {other}"),
            ));
        }
    }
}

async fn forward_command(
    state: &AppState,
    user_id: &str,
    client_id: ClientId,
    session_id: &str,
    text: &str,
) {
    let (device_id, local_id, online) = {
        let registry = state.registry.read().await;
        let Some(session) = registry.sessions.get(session_id) else {
            return;
        };
        if session.user_id != user_id {
            return;
        }
        (
            session.device_id.clone(),
            session.local_id.clone(),
            session.online,
        )
    };
    if !online {
        let registry = state.registry.read().await;
        if let Some(client) = registry.clients.get(&client_id) {
            let _ = client
                .tx
                .try_send(server_error("agent-offline", "device is offline"));
        }
        return;
    }

    let mut value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return,
    };
    let mut original_id = None;
    let forward_id = {
        let mut registry = state.registry.write().await;
        registry.next_forward_id()
    };

    if value.get("kind").and_then(Value::as_str) == Some("rpc") {
        original_id = apply_forward_id(&mut value, &forward_id);
    } else if value.get("kind").and_then(Value::as_str) == Some("local-command") {
        // The phone bridge reads the correlation id from the forwarded line;
        // without this field it invents a cli-N id and the relay pending entry
        // can never be matched.
        original_id = value
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        value["requestId"] = Value::String(forward_id.clone());
    } else if value.get("kind").and_then(Value::as_str) == Some("load-earlier-messages") {
        if let Some(existing) = value
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            original_id = Some(existing);
        }
        value["requestId"] = Value::String(forward_id.clone());
    }

    let expects_response = !matches!(
        value.get("kind").and_then(Value::as_str),
        Some("refresh" | "load-earlier-messages" | "session-parent-new" | "session-spawn")
    );
    if expects_response {
        let mut registry = state.registry.write().await;
        let admitted = registry.add_pending(
            forward_id.clone(),
            crate::registry::PendingReply::Client {
                client_id,
                original_id,
            },
            user_id,
            &device_id,
            session_id,
        );
        if !admitted {
            if let Some(client) = registry.clients.get(&client_id) {
                let _ = client
                    .tx
                    .try_send(server_error("server-busy", "pending command limit reached"));
            }
            return;
        }
    }
    Metrics::incr(&state.metrics.commands);
    let line: Arc<str> = Arc::from(value.to_string());
    let device_tx = {
        let registry = state.registry.read().await;
        registry
            .devices
            .get(&device_id)
            .map(|device| device.tx.clone())
    };
    if let Some(device_tx) = device_tx {
        if device_tx
            .try_send(json_line(json!({
                "type":"command","sessionId":local_id,"forwardId":forward_id,"line":line.as_ref()
            })))
            .is_err()
        {
            if expects_response {
                let mut registry = state.registry.write().await;
                registry.take_pending(&forward_id);
            }
            let registry = state.registry.read().await;
            if let Some(client) = registry.clients.get(&client_id) {
                let _ = client
                    .tx
                    .try_send(server_error("agent-offline", "device is offline"));
            }
        }
    } else {
        if expects_response {
            let mut registry = state.registry.write().await;
            registry.take_pending(&forward_id);
        }
        let registry = state.registry.read().await;
        if let Some(client) = registry.clients.get(&client_id) {
            let _ = client
                .tx
                .try_send(server_error("agent-offline", "device is offline"));
        }
    }
}

/// Build the push notification for one agent frame, if the frame is one of
/// the three actionable event classes.
///
/// Exposed for the integration suite that pins the three trigger classes.
#[doc(hidden)]
pub fn push_notice_for_tests(
    payload: &Value,
    label: &str,
    local_id: &str,
    catalog_id: &str,
) -> Option<(String, String, String, String)> {
    push_notice(payload, label, local_id, catalog_id)
}

fn push_notice(
    payload: &Value,
    label: &str,
    local_id: &str,
    catalog_id: &str,
) -> Option<(String, String, String, String)> {
    let inner = payload.get("payload").unwrap_or(payload);
    let kind = inner.get("type").and_then(Value::as_str)?;
    let label = if label.trim().is_empty() {
        local_id
    } else {
        label
    };
    match kind {
        "extension_ui_request" => {
            let id = inner.get("id").and_then(Value::as_str).unwrap_or("");
            let method = inner
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("approval");
            let message = inner
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| inner.get("title").and_then(Value::as_str))
                .unwrap_or("Needs your answer.");
            Some((
                "Approval needed".to_owned(),
                format!("{label} · {method}: {message}"),
                format!("ui-{local_id}-{id}"),
                format!("ui:{catalog_id}:{id}:{method}"),
            ))
        }
        "agent_end" => Some((
            "Reply ready".to_owned(),
            format!("{label} finished a turn."),
            format!("session-{local_id}"),
            format!("end:{catalog_id}"),
        )),
        "background_tool_end" => {
            let tool = inner
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("background task");
            let call = inner.get("callId").and_then(Value::as_str).unwrap_or("");
            Some((
                "Background task finished".to_owned(),
                format!("{label} · {tool}"),
                format!("bg-{local_id}-{call}"),
                format!("bg:{catalog_id}:{call}"),
            ))
        }
        _ => None,
    }
}

/// Stamp the relay's request/response correlation id onto one client command
/// and return the phone's original `id` (restored on the response).
///
/// Ordinary rpc commands use `command.id` only for correlation, so it is
/// replaced with `forward_id`. `extension_ui_response` is different: its `id`
/// addresses the pending dialog inside the agent session and must reach the
/// agent unchanged (the phone bridge and the extension runtime both match on
/// it). The correlation id travels as the envelope's `requestId` instead; the
/// phone bridge reads it back when emitting the response.
pub fn apply_forward_id(value: &mut Value, forward_id: &str) -> Option<String> {
    let original_id;
    let keep_dialog_id;
    {
        let command = value.get_mut("command").and_then(Value::as_object_mut)?;
        let command_type = command
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned);
        original_id = command.get("id").and_then(Value::as_str).map(str::to_owned);
        keep_dialog_id = command_type.as_deref() == Some("extension_ui_response");
        if !keep_dialog_id {
            command.insert("id".to_owned(), Value::String(forward_id.to_owned()));
        }
    }
    if keep_dialog_id {
        if let Some(object) = value.as_object_mut() {
            object.insert("requestId".to_owned(), Value::String(forward_id.to_owned()));
        }
    }
    original_id
}

async fn build_status(state: &AppState, user_id: &str) -> Value {
    let user = state.store.find_user_by_id(user_id).ok().flatten();
    // A store failure used to report `deviceCount: 0` with no trace. Report
    // both the count and whether it could be read, so a broken store is
    // visible to the user and the log instead of looking like an empty account.
    let (device_count, store_error) = match state.store.list_devices(user_id) {
        Ok(devices) => (devices.len(), false),
        Err(error) => {
            tracing::warn!(user_id, "status device count unavailable: {error}");
            (0, true)
        }
    };
    let registry = state.registry.read().await;
    json!({
        "channel": "server",
        "event": "status",
        "data": {
            "serverVersion": env!("CARGO_PKG_VERSION"),
            "protocolVersion": crate::protocol::PROTOCOL_VERSION,
            "capabilities": crate::protocol::SERVER_CAPABILITIES,
            "user": user,
            "deviceCount": device_count,
            // Clients must not treat a failed read as "this account has no
            // devices"; the count is unknown, not zero.
            "deviceCountAvailable": !store_error,
            "onlineDevices": registry.online_devices(),
            "onlineSessions": registry.online_sessions(),
            "connectedClients": registry.client_count(),
            // Compatibility fields for the existing PWA header/status card.
            "hasToken": true,
            "isRunning": true,
            "serverRunning": true,
            "singleClientMode": false,
            "serverUrl": state.config.public_url.clone(),
            // Relay-owned status has no agent queue/theme: the boot frame
            // reports an empty queue so the PWA does not clear chips with an
            // undefined value. Agent `server/status` frames that follow a
            // session selection carry the authoritative `pendingMessages`.
            // `theme` is intentionally absent (optional for the relay).
            "pendingMessages": [],
            "host": state.config.listen.ip().to_string(),
            "port": state.config.listen.port(),
            "cwd": Value::Null,
            "model": Value::Null,
            "isStreaming": false,
            "controlOwner": "server",
        }
    })
}

/// Why an HTTP request could not be answered by an agent.
///
/// This used to be a bare `String` of ad-hoc codes (`"agent-offline"`,
/// `"store-error"`, …) that HTTP re-classified with `match error.as_str()`
/// and finally echoed as `error_response(status, &error, &error)` — the
/// machine code landed in the human `message` field, and a new failure mode
/// silently fell into `502`.
///
/// Each variant now owns its status, code and fixed human message. Store
/// detail stays in the log: `Store` carries a redb/serde error with table
/// names and absolute `data_dir` paths.
#[derive(Debug)]
pub enum AgentRpcError {
    /// The session's device has no live socket.
    Offline,
    /// Unknown session, another user's session, or a catalog row the store no
    /// longer serves (the registry ghost is dropped before answering).
    SessionNotFound,
    /// The relay's own store could not be read (fails closed).
    Store(anyhow::Error),
    /// The agent did not answer within the request deadline.
    Timeout,
    /// The relay is at its global pending-command budget.
    Busy,
    /// The agent's reply channel closed before the reply arrived.
    Disconnected,
}

impl AgentRpcError {
    /// Stable machine code. HTTP and the WS envelope share these names, and
    /// the PWA already matches `agent-offline`/`session-not-found`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Offline => "agent-offline",
            Self::SessionNotFound => "session-not-found",
            Self::Store(_) => "store-error",
            Self::Timeout => "agent-timeout",
            Self::Busy => "server-busy",
            Self::Disconnected => "agent-disconnected",
        }
    }

    /// Fixed human message. Never the code, never store internals.
    pub fn message(&self) -> &'static str {
        match self {
            Self::Offline => "the agent is offline",
            Self::SessionNotFound => "session not found",
            Self::Store(_) => "internal relay error",
            Self::Timeout => "the agent did not answer in time",
            Self::Busy => "too many pending commands; try again shortly",
            Self::Disconnected => "the agent disconnected before answering",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::Offline => StatusCode::SERVICE_UNAVAILABLE,
            Self::SessionNotFound => StatusCode::NOT_FOUND,
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
            // The agent is online but too slow / the queue is full: these are
            // retryable, and they are not "the upstream said something
            // invalid" (502).
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Self::Busy => StatusCode::TOO_MANY_REQUESTS,
            Self::Disconnected => StatusCode::BAD_GATEWAY,
        }
    }
}

/// Send one RPC command to the agent that owns `session_id` and await its
/// response. Used by the HTTP history/model endpoints; the PWA still uses the
/// WebSocket path for interactive commands.
///
/// Compatibility wrapper over [`request_agent_typed`] for callers (and tests)
/// that still compare the machine code as a string.
pub async fn request_agent(
    state: &AppState,
    user_id: &str,
    session_id: &str,
    value: Value,
    timeout: Duration,
) -> Result<Value, String> {
    request_agent_typed(state, user_id, session_id, value, timeout)
        .await
        .map_err(|error| error.code().to_owned())
}

/// Typed variant of [`request_agent`]: the HTTP layer maps the variant to a
/// status/code/message triple instead of matching magic strings.
pub async fn request_agent_typed(
    state: &AppState,
    user_id: &str,
    session_id: &str,
    mut value: Value,
    timeout: Duration,
) -> Result<Value, AgentRpcError> {
    let (device_id, local_id, connection_id, online) = {
        let registry = state.registry.read().await;
        let session = registry
            .sessions
            .get(session_id)
            .ok_or(AgentRpcError::SessionNotFound)?;
        if session.user_id != user_id {
            return Err(AgentRpcError::SessionNotFound);
        }
        let connection_id = registry
            .devices
            .get(&session.device_id)
            .map(|device| device.connection_id);
        (
            session.device_id.clone(),
            session.local_id.clone(),
            connection_id,
            session.online,
        )
    };
    // The registry can outlive the store row for a short window (a user
    // delete racing an agent report, a hello whose eviction did not land):
    // never forward an HTTP command for a session the catalog no longer
    // serves. `get_session` answers `None` for a missing row and for a
    // soft-deleted one (the tombstone is checked below the registry).
    match state.store.get_session(user_id, session_id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            // Drop the registry ghost under the write lock, but only while
            // the device connection that owned our snapshot is still current:
            // a reconnect may have re-registered the session in the meantime.
            let mut registry = state.registry.write().await;
            if connection_id.is_none_or(|connection_id| {
                registry.connection_is_current(&device_id, connection_id)
            }) {
                registry.remove_session_id(session_id);
                registry.remove_pending_for_session(session_id);
            }
            return Err(AgentRpcError::SessionNotFound);
        }
        Err(error) => {
            // Fail closed: a store read error must not turn into a forward
            // the catalog cannot account for.
            tracing::warn!(session_id, "request-agent session lookup failed: {error}");
            return Err(AgentRpcError::Store(error));
        }
    }
    if !online {
        return Err(AgentRpcError::Offline);
    }

    let forward_id = {
        let mut registry = state.registry.write().await;
        let forward_id = registry.next_forward_id();
        if value.get("kind").and_then(Value::as_str) == Some("rpc") {
            if let Some(command) = value.get_mut("command").and_then(Value::as_object_mut) {
                command.insert("id".to_owned(), Value::String(forward_id.clone()));
            }
        }
        let Some(device_tx) = registry
            .devices
            .get(&device_id)
            .map(|device| device.tx.clone())
        else {
            return Err(AgentRpcError::Offline);
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let admitted = registry.add_pending(
            forward_id.clone(),
            PendingReply::Http { tx },
            user_id,
            &device_id,
            session_id,
        );
        if !admitted {
            return Err(AgentRpcError::Busy);
        }
        let envelope = json!({
            "type": "command",
            "sessionId": local_id,
            "forwardId": forward_id,
            "line": value.to_string(),
        });
        if device_tx.try_send(json_line(envelope)).is_err() {
            registry.take_pending(&forward_id);
            return Err(AgentRpcError::Offline);
        }
        (forward_id, rx)
    };

    match tokio::time::timeout(timeout, forward_id.1).await {
        Ok(Ok(payload)) => Ok(payload),
        Ok(Err(_)) => Err(AgentRpcError::Disconnected),
        Err(_) => {
            let mut registry = state.registry.write().await;
            registry.take_pending(&forward_id.0);
            Err(AgentRpcError::Timeout)
        }
    }
}

pub(crate) async fn broadcast_catalog(state: &AppState, user_id: &str) {
    // Count attempts, not successful fan-outs: the historical metric meant
    // "a catalog broadcast was requested", and callers/tests size load from
    // it even when no phone happens to be connected.
    Metrics::incr(&state.metrics.catalog_broadcasts);
    // Nobody can receive it: skip the store page read and the 50-row
    // serialize/fan-out entirely (status frames arrive at a high rate even
    // when no phone is connected).
    {
        let registry = state.registry.read().await;
        if !registry
            .clients
            .values()
            .any(|client| client.user_id == user_id)
        {
            return;
        }
    }
    let catalog = json_line(build_catalog(state, user_id, None, 0, 50, None, None).await);
    let registry = state.registry.read().await;
    for client in registry.clients.values() {
        if client.user_id == user_id {
            let _ = client.tx.try_send(Arc::clone(&catalog));
        }
    }
}

async fn build_catalog(
    state: &AppState,
    user_id: &str,
    active: Option<&str>,
    offset: usize,
    limit: usize,
    query: Option<&str>,
    device_id: Option<&str>,
) -> Value {
    // Same fail-open shape as the old `.unwrap_or_default()`: a store error
    // used to produce an empty catalog with no trace. Report the failure so
    // the phone can distinguish "no sessions" from "relay could not read".
    let (mut sessions, store_error) = match state.store.list_sessions(
        user_id,
        offset,
        limit.saturating_add(1),
        query,
        device_id,
    ) {
        Ok(sessions) => (sessions, false),
        Err(error) => {
            tracing::warn!(user_id, "catalog read failed: {error}");
            (Vec::new(), true)
        }
    };
    let has_more = sessions.len() > limit;
    sessions.truncate(limit);
    let next_cursor = has_more.then(|| (offset + sessions.len()).to_string());
    let registry = state.registry.read().await;
    let rows: Vec<Value> = sessions
        .into_iter()
        .map(|session| {
            let runtime = registry.sessions.get(&session.id);
            let online = runtime
                .map(|runtime| runtime.online)
                .unwrap_or(session.online);
            let mut row = catalog_row(&session, online);
            // Pending-UI details are live-only (never persisted): read them
            // from the registry's in-memory descriptor.
            if let Some(pending) =
                runtime.and_then(|runtime| runtime.descriptor.pending_ui_request.as_ref())
            {
                row["pendingUiRequest"] = serde_json::to_value(pending).unwrap_or(Value::Null);
                row["hasPendingUiRequest"] = Value::Bool(true);
            }
            row
        })
        .collect();
    let mut workspaces: Vec<Value> = Vec::new();
    for device in registry
        .devices
        .values()
        .filter(|device| device.user_id == user_id)
    {
        for workspace in &device.workspaces {
            workspaces.push(json!({
                "deviceId": device.device_id,
                "deviceName": device.name,
                "id": workspace.id,
                "path": workspace.path,
                "label": workspace.label.clone().unwrap_or_else(|| workspace.path.clone()),
                "isDefault": workspace.is_default,
            }));
        }
    }
    json!({
        "channel": "sessions",
        "event": "catalog",
        "data": {
            "activeSessionId": active,
            "sessions": rows,
            "workspaces": workspaces,
            "nextCursor": next_cursor,
            "hasMore": has_more,
            // False when the store read failed: the empty `sessions` list is
            // "unavailable", not "this account has no sessions".
            "storeError": store_error,
        }
    })
}

/// One `sessions/catalog` row. The PWA reads `lastActivityAt` and
/// `hasPendingUiRequest` (`sheets-view.js`), so both are always present:
/// `lastActivityAt` falls back to the relay's `updatedAt`, and
/// `hasPendingUiRequest` defaults to false when the agent does not report it.
pub fn catalog_row(session: &crate::protocol::SessionRow, online: bool) -> Value {
    let model = match (session.model_provider.clone(), session.model_id.clone()) {
        (Some(provider), id) => Some(json!({
            "provider": provider,
            "id": id,
            "name": session.model_name.clone(),
        })),
        _ => None,
    };
    json!({
        "id": session.id,
        "deviceId": session.device_id,
        "localId": session.local_id,
        "sessionId": session.session_id,
        "label": session.label,
        "kind": session.kind,
        "cwd": session.cwd,
        "model": model,
        "thinkingLevel": session.thinking_level,
        "isStreaming": session.is_streaming,
        "isCompacting": session.is_compacting,
        "hasPendingUiRequest": session.has_pending_ui_request.unwrap_or(false),
        // Always present (null when no dialog waits), matching the catalog
        // contract other clients read.
        "pendingUiRequest": Value::Null,
        "messageCount": session.message_count,
        "lastError": session.last_error,
        "online": online,
        "lastActivityAt": session.last_activity_at.unwrap_or(session.updated_at),
        "updatedAt": session.updated_at,
    })
}

pub fn descriptor_from_status(payload: &Value, local_id: &str) -> Option<SessionDescriptor> {
    if payload.get("channel").and_then(Value::as_str) != Some("server")
        || payload.get("event").and_then(Value::as_str) != Some("status")
    {
        return None;
    }
    let data = payload.get("data")?;
    let model = data.get("model").and_then(|model| {
        let provider = model
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = model
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = model.get("name").and_then(Value::as_str).map(str::to_owned);
        (!provider.is_empty() || !id.is_empty()).then_some(ModelDescriptor { provider, id, name })
    });
    Some(SessionDescriptor {
        id: local_id.to_owned(),
        session_id: data
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        has_pending_ui_request: data.get("hasPendingUiRequest").and_then(Value::as_bool),
        pending_ui_request: data
            .get("pendingUiRequest")
            .filter(|value| value.is_object())
            .and_then(|value| {
                serde_json::from_value::<crate::protocol::PendingUiRequestInfo>(value.clone()).ok()
            }),
        last_activity_at: data.get("lastActivityAt").and_then(Value::as_i64),
        label: data
            .get("sessionName")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| data.get("cwd").and_then(Value::as_str).map(str::to_owned)),
        kind: None,
        cwd: data.get("cwd").and_then(Value::as_str).map(str::to_owned),
        model,
        thinking_level: data
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_streaming: data.get("isStreaming").and_then(Value::as_bool),
        is_compacting: data.get("isCompacting").and_then(Value::as_bool),
        message_count: data.get("messageCount").and_then(Value::as_u64),
        last_error: data
            .get("lastError")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    })
}

fn server_error(code: &str, message: &str) -> Arc<str> {
    json_line(json!({
        "channel": "server",
        "event": "error",
        "data": { "code": code, "message": message }
    }))
}
