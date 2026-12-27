use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::outbound::OutboundSender;
use crate::protocol::{json_line, SessionDescriptor};

pub type ClientId = u64;

// Status metadata is the only thing the relay caches. Transcripts, snapshots
// and images are forwarded and then dropped; clients resync through the agent.
const MAX_TOTAL_CACHE_BYTES: usize = 64 * 1024 * 1024;
const REPLAY_MAX_LINES: usize = 256;
const REPLAY_MAX_BYTES: usize = 2 * 1024 * 1024;

pub struct DeviceRuntime {
    pub device_id: String,
    pub user_id: String,
    pub name: String,
    pub platform: Option<String>,
    pub tx: OutboundSender,
    pub close: Option<tokio::sync::oneshot::Sender<()>>,
    pub connection_id: u64,
    pub sessions: HashSet<String>,
    pub custom_events: HashSet<String>,
    pub workspaces: Vec<crate::protocol::WorkspaceDescriptor>,
    pub last_seen: Instant,
    /// Last mode-plugin approval count reported by status; used to push once
    /// per 0→N transition.
    pub last_approvals: u32,
    /// Monotonic frame sequence for this agent epoch.
    pub seq: u64,
    /// Agent connection generation: a reconnect resets `seq` and the replay
    /// ring, so cursors from an older connection cannot mix transcripts.
    pub epoch: u64,
    /// Bounded replay ring of sequenced session frames (events/snapshots).
    pub replay: VecDeque<(u64, Arc<str>)>,
    pub replay_bytes: usize,
}

pub struct SessionRuntime {
    pub id: String,
    pub user_id: String,
    pub device_id: String,
    pub local_id: String,
    pub descriptor: SessionDescriptor,
    pub online: bool,
    pub subscribers: HashMap<ClientId, OutboundSender>,
    pub cached_status: Option<Arc<str>>,
    pub cache_size: usize,
    pub last_seen: Instant,
    /// Last mode-plugin approval count reported by status; used to push once
    /// per 0→N transition.
    pub last_approvals: u32,
    /// Monotonic frame sequence for this agent epoch.
    pub seq: u64,
    /// Agent connection generation: a reconnect resets `seq` and the replay
    /// ring, so cursors from an older connection cannot mix transcripts.
    pub epoch: u64,
    /// Bounded replay ring of sequenced session frames (events/snapshots).
    pub replay: VecDeque<(u64, Arc<str>)>,
    pub replay_bytes: usize,
}

pub enum PendingReply {
    Client {
        client_id: ClientId,
        original_id: Option<String>,
    },
    Http {
        tx: tokio::sync::oneshot::Sender<Value>,
    },
}

pub struct PendingCommand {
    pub reply: PendingReply,
    pub created_at: Instant,
    pub user_id: String,
    pub device_id: String,
    pub session_id: String,
}

pub struct ClientRuntime {
    pub user_id: String,
    pub tx: OutboundSender,
    pub subscriptions: HashSet<String>,
    /// Closed when the relay evicted this client as a slow consumer. The
    /// client loop breaks and the browser reconnects + reselects for a fresh
    /// snapshot instead of looking connected while receiving no transcript.
    pub close: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Default)]
pub struct Registry {
    pub devices: HashMap<String, DeviceRuntime>,
    pub sessions: HashMap<String, SessionRuntime>,
    pub clients: HashMap<ClientId, ClientRuntime>,
    pub pending: HashMap<String, PendingCommand>,
    next_client_id: ClientId,
    next_forward_id: u64,
    next_connection_id: u64,
    total_cache_bytes: usize,
    online_session_count: usize,
    cached_session_count: usize,
    subscriber_count_total: usize,
    cache_order: VecDeque<String>,
    /// 0 = no high-water eviction (historical behavior).
    max_resident_sessions: usize,
    max_pending_commands: usize,
    /// Slow consumers disconnected because their outbound queue rejected a
    /// session frame. Exposed by `/api/metrics` for the soak.
    slow_client_evictions: usize,
    /// In-flight commands whose agent never answered before the 90 s sweep.
    pending_timeouts: usize,
    /// In-flight commands dropped because their session/device disappeared.
    pending_failures: usize,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            next_client_id: 1,
            next_forward_id: 1,
            next_connection_id: 1,
            max_resident_sessions: 100_000,
            max_pending_commands: 100_000,
            ..Self::default()
        }
    }

    pub fn set_max_resident_sessions(&mut self, max: usize) {
        self.max_resident_sessions = max;
        self.evict_offline_sessions();
    }

    pub fn set_max_pending_commands(&mut self, max: usize) {
        self.max_pending_commands = max.max(1);
        if self.pending.len() > self.max_pending_commands {
            let excess = self.pending.len() - self.max_pending_commands;
            let keys: Vec<String> = self.pending.keys().take(excess).cloned().collect();
            for key in keys {
                self.pending.remove(&key);
            }
        }
    }

    /// Keep the registry bounded without changing online sessions: only
    /// offline sessions with no subscribers are eligible, oldest first.
    fn evict_offline_sessions(&mut self) {
        if self.max_resident_sessions == 0 || self.sessions.len() <= self.max_resident_sessions {
            return;
        }
        let mut candidates: Vec<(String, Instant)> = self
            .sessions
            .iter()
            .filter(|(_, session)| !session.online && session.subscribers.is_empty())
            .map(|(id, session)| (id.clone(), session.last_seen))
            .collect();
        candidates.sort_by_key(|(_, last_seen)| *last_seen);
        for (id, _) in candidates {
            if self.sessions.len() <= self.max_resident_sessions {
                break;
            }
            if let Some(session) = self.sessions.remove(&id) {
                self.total_cache_bytes = self.total_cache_bytes.saturating_sub(session.cache_size);
                if session.cache_size > 0 {
                    self.cached_session_count = self.cached_session_count.saturating_sub(1);
                }
                self.cache_order.retain(|cached| cached != &id);
                for device in self.devices.values_mut() {
                    device.sessions.remove(&id);
                }
            }
        }
    }

    pub fn alloc_client(&mut self, user_id: &str, tx: OutboundSender) -> ClientId {
        let id = self.next_client_id;
        self.next_client_id = self.next_client_id.saturating_add(1);
        self.clients.insert(
            id,
            ClientRuntime {
                user_id: user_id.to_owned(),
                tx,
                subscriptions: HashSet::new(),
                close: None,
            },
        );
        id
    }

    /// Install the close signal for a client allocated by [`Self::alloc_client`]
    /// (tests allocate clients without a socket and keep `None`).
    pub fn set_client_close(
        &mut self,
        client_id: ClientId,
        close: tokio::sync::oneshot::Sender<()>,
    ) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.close = Some(close);
        }
    }

    fn close_client(&mut self, client_id: ClientId) {
        if let Some(close) = self
            .clients
            .get_mut(&client_id)
            .and_then(|client| client.close.take())
        {
            self.slow_client_evictions = self.slow_client_evictions.saturating_add(1);
            let _ = close.send(());
        }
    }

    pub fn remove_client(&mut self, client_id: ClientId) {
        let Some(client) = self.clients.remove(&client_id) else {
            return;
        };
        for session_id in client.subscriptions {
            let removed = self
                .sessions
                .get_mut(&session_id)
                .and_then(|session| session.subscribers.remove(&client_id))
                .is_some();
            if removed {
                self.subscriber_count_total = self.subscriber_count_total.saturating_sub(1);
            }
        }
    }

    pub fn register_device(
        &mut self,
        user_id: &str,
        hello: &crate::protocol::AgentHello,
        tx: OutboundSender,
        close: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<String>, u64, Vec<String>) {
        let device_id = hello.device_id.clone();
        let now = Instant::now();
        let connection_id = self.next_connection_id;
        self.next_connection_id = self.next_connection_id.saturating_add(1);

        let mut catalog_ids = Vec::with_capacity(hello.sessions.len());
        for descriptor in &hello.sessions {
            catalog_ids.push(self.upsert_session(user_id, &device_id, descriptor, true).0);
        }

        let mut stale = Vec::new();
        let mut evicted_clients = Vec::new();
        if let Some(device) = self.devices.get_mut(&device_id) {
            // A reconnecting agent replaces the old socket. Close the old loop
            // before installing the new sender so it cannot linger indefinitely
            // after its connection-id checks make it stale.
            if let Some(old_close) = device.close.take() {
                let _ = old_close.send(());
            }
            // A reconnecting agent replaces the old socket. Keep the session
            // records but drop sessions the new hello no longer reports, and
            // tell their subscribers why the selection disappeared.
            let keep: HashSet<String> = catalog_ids.iter().cloned().collect();
            stale = device
                .sessions
                .iter()
                .filter(|id| !keep.contains(*id))
                .cloned()
                .collect();
            for id in &stale {
                if let Some(session) = self.sessions.remove(id) {
                    if session.online {
                        self.online_session_count = self.online_session_count.saturating_sub(1);
                    }
                    self.subscriber_count_total = self
                        .subscriber_count_total
                        .saturating_sub(session.subscribers.len());
                    if session.cache_size > 0 {
                        self.cached_session_count = self.cached_session_count.saturating_sub(1);
                    }
                    self.total_cache_bytes =
                        self.total_cache_bytes.saturating_sub(session.cache_size);
                    self.cache_order.retain(|cached| cached != id);
                    // Same notification the generic `remove_session_id` path
                    // sends; this branch removed the row directly.
                    let mut subscribers = session.subscribers;
                    let line = json_line(json!({
                        "channel": "server",
                        "event": "session-gone",
                        "data": { "sessionId": id },
                    }));
                    let (_, evicted) = broadcast_to(&mut subscribers, &line);
                    evicted_clients.extend(evicted);
                }
            }
            device.user_id = user_id.to_owned();
            device.name = hello
                .device_name
                .clone()
                .unwrap_or_else(|| device_id.clone());
            device.platform = hello.platform.clone();
            device.tx = tx;
            device.close = close;
            device.connection_id = connection_id;
            device.sessions = keep;
            device.custom_events = hello
                .custom_events
                .iter()
                .filter(|name| {
                    name.starts_with("phone.custom.") || name.as_str() == "phone.custom.*"
                })
                .cloned()
                .collect();
            device.workspaces = hello.workspaces.clone();
            device.last_seen = now;
        } else {
            self.devices.insert(
                device_id.clone(),
                DeviceRuntime {
                    device_id: device_id.clone(),
                    user_id: user_id.to_owned(),
                    name: hello
                        .device_name
                        .clone()
                        .unwrap_or_else(|| device_id.clone()),
                    platform: hello.platform.clone(),
                    tx,
                    close,
                    connection_id,
                    sessions: catalog_ids.iter().cloned().collect(),
                    custom_events: hello
                        .custom_events
                        .iter()
                        .filter(|name| {
                            name.starts_with("phone.custom.") || name.as_str() == "phone.custom.*"
                        })
                        .cloned()
                        .collect(),
                    workspaces: hello.workspaces.clone(),
                    last_seen: now,
                    last_approvals: 0,
                    seq: 0,
                    epoch: 0,
                    replay: VecDeque::new(),
                    replay_bytes: 0,
                },
            );
        }
        for client_id in evicted_clients {
            self.close_client(client_id);
        }

        (catalog_ids, connection_id, stale)
    }

    /// Remove a device connection. `connection_id = None` forces removal
    /// (admin revoke); an agent cleanup must pass its own connection id so a
    /// stale socket cannot remove its newer replacement.
    pub fn unregister_device(&mut self, device_id: &str, connection_id: Option<u64>) {
        if let Some(connection_id) = connection_id {
            if self
                .devices
                .get(device_id)
                .is_some_and(|device| device.connection_id != connection_id)
            {
                return;
            }
        }
        if let Some(device) = self.devices.remove(device_id) {
            if let Some(close) = device.close {
                let _ = close.send(());
            }
            let mut cache_bytes = 0usize;
            let mut cached_count = 0usize;
            let mut evicted_clients = Vec::new();
            let session_ids: Vec<String> = device.sessions.into_iter().collect();
            for session_id in &session_ids {
                if let Some(session) = self.sessions.get_mut(session_id) {
                    if session.online {
                        session.online = false;
                        self.online_session_count = self.online_session_count.saturating_sub(1);
                    }
                    if session.cache_size > 0 {
                        cache_bytes = cache_bytes.saturating_add(session.cache_size);
                        cached_count += 1;
                        session.cache_size = 0;
                        session.cached_status = None;
                    }
                    let line = json_line(serde_json::json!({
                        "channel": "server",
                        "event": "device-offline",
                        "data": { "deviceId": device_id, "name": device.name },
                    }));
                    let (_, evicted) = broadcast_to(&mut session.subscribers, &line);
                    self.subscriber_count_total =
                        self.subscriber_count_total.saturating_sub(evicted.len());
                    evicted_clients.extend(evicted);
                }
            }
            for client_id in evicted_clients {
                self.close_client(client_id);
            }
            self.total_cache_bytes = self.total_cache_bytes.saturating_sub(cache_bytes);
            self.cached_session_count = self.cached_session_count.saturating_sub(cached_count);
            if cache_bytes > 0 {
                for session_id in &session_ids {
                    self.cache_order.retain(|cached| cached != session_id);
                }
            }
            self.evict_offline_sessions();
        }
    }

    pub fn user_session_count(&self, user_id: &str) -> usize {
        self.sessions
            .values()
            .filter(|session| session.user_id == user_id)
            .count()
    }

    /// Check the aggregate resident catalog quota before a hello adds rows.
    /// Existing ids from the same user's registry do not consume new slots.
    pub fn can_add_sessions(
        &self,
        user_id: &str,
        device_id: &str,
        descriptors: &[SessionDescriptor],
        limit: usize,
    ) -> bool {
        let mut additions = HashSet::new();
        let keep: HashSet<String> = descriptors
            .iter()
            .map(|descriptor| format!("{device_id}:{}", descriptor.id))
            .collect();
        let stale_existing = self
            .devices
            .get(device_id)
            .map(|device| {
                device
                    .sessions
                    .iter()
                    .filter(|id| !keep.contains(*id))
                    .filter(|id| {
                        self.sessions
                            .get(*id)
                            .is_some_and(|session| session.user_id == user_id)
                    })
                    .count()
            })
            .unwrap_or(0);
        for descriptor in descriptors {
            let id = format!("{device_id}:{}", descriptor.id);
            if !self
                .sessions
                .get(&id)
                .is_some_and(|session| session.user_id == user_id)
            {
                additions.insert(id);
            }
        }
        self.user_session_count(user_id)
            .saturating_sub(stale_existing)
            .saturating_add(additions.len())
            <= limit
    }

    /// Insert or update a live session. Returns the catalog id and whether the
    /// descriptor/online state actually changed. Status frames are noisy; the
    /// changed flag keeps unchanged frames out of redb and the catalog fan-out.
    pub fn upsert_session(
        &mut self,
        user_id: &str,
        device_id: &str,
        descriptor: &SessionDescriptor,
        online: bool,
    ) -> (String, bool) {
        let catalog_id = format!("{device_id}:{}", descriptor.id);
        let now = Instant::now();
        let (changed, online_delta) = if let Some(session) = self.sessions.get_mut(&catalog_id) {
            let was_online = session.online;
            let descriptor_changed = merge_descriptor(&mut session.descriptor, descriptor);
            let changed = descriptor_changed || was_online != online;
            if changed {
                session.online = online;
                session.last_seen = now;
            }
            (
                changed,
                (if online { 1i32 } else { 0 }) - (if was_online { 1i32 } else { 0 }),
            )
        } else {
            self.sessions.insert(
                catalog_id.clone(),
                SessionRuntime {
                    id: catalog_id.clone(),
                    user_id: user_id.to_owned(),
                    device_id: device_id.to_owned(),
                    local_id: descriptor.id.clone(),
                    descriptor: descriptor.clone(),
                    online,
                    subscribers: HashMap::new(),
                    cached_status: None,
                    cache_size: 0,
                    last_seen: now,
                    last_approvals: 0,
                    seq: 0,
                    epoch: 0,
                    replay: VecDeque::new(),
                    replay_bytes: 0,
                },
            );
            (true, if online { 1i32 } else { 0 })
        };
        if online_delta > 0 {
            self.online_session_count = self
                .online_session_count
                .saturating_add(online_delta as usize);
        } else if online_delta < 0 {
            self.online_session_count = self
                .online_session_count
                .saturating_sub((-online_delta) as usize);
        }
        if let Some(device) = self.devices.get_mut(device_id) {
            device.sessions.insert(catalog_id.clone());
        }
        (catalog_id, changed)
    }

    /// Insert a session only when the user's aggregate session quota permits
    /// it. The caller holds the registry write lock across this check/update.
    pub fn upsert_session_limited(
        &mut self,
        user_id: &str,
        device_id: &str,
        descriptor: &SessionDescriptor,
        online: bool,
        limit: usize,
    ) -> Option<(String, bool)> {
        let catalog_id = format!("{device_id}:{}", descriptor.id);
        let is_new_for_user = !self
            .sessions
            .get(&catalog_id)
            .is_some_and(|session| session.user_id == user_id);
        if is_new_for_user && self.user_session_count(user_id) >= limit {
            return None;
        }
        Some(self.upsert_session(user_id, device_id, descriptor, online))
    }

    pub fn remove_session(&mut self, device_id: &str, local_id: &str) {
        let catalog_id = format!("{device_id}:{local_id}");
        self.remove_session_id(&catalog_id);
    }

    pub fn remove_session_id(&mut self, catalog_id: &str) {
        if let Some(session) = self.sessions.remove(catalog_id) {
            if session.online {
                self.online_session_count = self.online_session_count.saturating_sub(1);
            }
            self.subscriber_count_total = self
                .subscriber_count_total
                .saturating_sub(session.subscribers.len());
            if session.cache_size > 0 {
                self.cached_session_count = self.cached_session_count.saturating_sub(1);
            }
            self.total_cache_bytes = self.total_cache_bytes.saturating_sub(session.cache_size);
            self.cache_order.retain(|id| id != catalog_id);
            if let Some(device) = self.devices.get_mut(&session.device_id) {
                device.sessions.remove(catalog_id);
            }
            let line = json_line(serde_json::json!({
                "channel": "server",
                "event": "session-gone",
                "data": { "sessionId": catalog_id },
            }));
            // The session (and ALL of its subscribers) is being dropped: the
            // counter was already reduced by `session.subscribers.len()` above,
            // so the eviction count from this last broadcast must NOT be
            // subtracted again.
            let mut subscribers = session.subscribers;
            let (_, evicted) = broadcast_to(&mut subscribers, &line);
            for client_id in evicted {
                self.close_client(client_id);
            }
        }
    }

    pub fn subscribe(&mut self, client_id: ClientId, session_id: &str) -> Option<&SessionRuntime> {
        if !self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.online)
        {
            return None;
        }
        let tx = {
            let client = self.clients.get_mut(&client_id)?;
            client.subscriptions.insert(session_id.to_owned());
            client.tx.clone()
        };
        let session = self.sessions.get_mut(session_id)?;
        if !session.online {
            return None;
        }
        if session.subscribers.insert(client_id, tx).is_none() {
            self.subscriber_count_total = self.subscriber_count_total.saturating_add(1);
        }
        Some(session)
    }

    pub fn unsubscribe(&mut self, client_id: ClientId, session_id: &str) {
        let removed = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.subscribers.remove(&client_id))
            .is_some();
        if removed {
            self.subscriber_count_total = self.subscriber_count_total.saturating_sub(1);
        }
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.subscriptions.remove(session_id);
        }
    }

    /// Cache only the latest metadata status line. Transcript/snapshot frames
    /// are relayed to current subscribers and immediately dropped.
    pub fn cache_frame(&mut self, session_id: &str, payload: &Value, line: &Arc<str>) {
        if payload.get("channel").and_then(Value::as_str) != Some("server")
            || payload.get("event").and_then(Value::as_str) != Some("status")
        {
            return;
        }

        let (old_size, new_size) = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return;
            };
            let old_size = session.cache_size;
            let was_cached = old_size > 0;
            session.cached_status = Some(Arc::clone(line));
            let new_size = line.len();
            session.cache_size = new_size;
            if !was_cached && new_size > 0 {
                self.cached_session_count = self.cached_session_count.saturating_add(1);
            } else if was_cached && new_size == 0 {
                self.cached_session_count = self.cached_session_count.saturating_sub(1);
            }
            (old_size, new_size)
        };

        self.total_cache_bytes = self
            .total_cache_bytes
            .saturating_sub(old_size)
            .saturating_add(new_size);
        self.cache_order.retain(|id| id != session_id);
        self.cache_order.push_back(session_id.to_owned());
        while self.total_cache_bytes > MAX_TOTAL_CACHE_BYTES {
            let Some(oldest) = self.cache_order.pop_front() else {
                break;
            };
            let Some(session) = self.sessions.get_mut(&oldest) else {
                continue;
            };
            if session.cache_size > 0 {
                self.cached_session_count = self.cached_session_count.saturating_sub(1);
            }
            self.total_cache_bytes = self.total_cache_bytes.saturating_sub(session.cache_size);
            session.cache_size = 0;
            session.cached_status = None;
        }
    }

    /// Broadcast one pre-serialized line. Returns the number of subscribers
    /// that accepted the frame.
    pub fn broadcast(&mut self, session_id: &str, line: &Arc<str>) -> usize {
        let (delivered, evicted) = if let Some(session) = self.sessions.get_mut(session_id) {
            broadcast_to(&mut session.subscribers, line)
        } else {
            return 0;
        };
        self.subscriber_count_total = self.subscriber_count_total.saturating_sub(evicted.len());
        for client_id in evicted {
            self.close_client(client_id);
        }
        delivered
    }

    /// Sequence + broadcast one agent frame and append it to the replay ring.
    /// A new agent connection (`epoch`) resets the sequence and cache.
    pub fn broadcast_frame_sequenced(
        &mut self,
        session_id: &str,
        payload: &Value,
        epoch: u64,
    ) -> usize {
        let (delivered, evicted) = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return 0;
            };
            if session.epoch != epoch {
                session.epoch = epoch;
                session.seq = 0;
                session.replay.clear();
                session.replay_bytes = 0;
            }
            session.seq = session.seq.saturating_add(1);
            let seq = session.seq;
            let mut value = payload.clone();
            if let Some(object) = value.as_object_mut() {
                object.insert("seq".to_owned(), json!(seq));
                object.insert("epoch".to_owned(), json!(epoch));
            }
            let line: Arc<str> = Arc::from(value.to_string());
            session.replay.push_back((seq, Arc::clone(&line)));
            session.replay_bytes = session.replay_bytes.saturating_add(line.len());
            while session.replay.len() > REPLAY_MAX_LINES || session.replay_bytes > REPLAY_MAX_BYTES
            {
                let Some((_, dropped)) = session.replay.pop_front() else {
                    break;
                };
                session.replay_bytes = session.replay_bytes.saturating_sub(dropped.len());
            }
            broadcast_to(&mut session.subscribers, &line)
        };
        self.subscriber_count_total = self.subscriber_count_total.saturating_sub(evicted.len());
        for client_id in evicted {
            self.close_client(client_id);
        }
        delivered
    }

    /// Cached frames newer than `after_seq` for `epoch`.
    ///
    /// `None` means the cursor is unusable (epoch changed, the client is ahead,
    /// or the gap predates the ring): the caller must let the existing
    /// resync/snapshot path repair the view.
    pub fn replay_after(
        &self,
        session_id: &str,
        after_seq: u64,
        epoch: u64,
    ) -> Option<Vec<Arc<str>>> {
        let session = self.sessions.get(session_id)?;
        if session.epoch != epoch || after_seq > session.seq {
            return None;
        }
        if after_seq == session.seq {
            return Some(Vec::new());
        }
        let oldest = session
            .replay
            .front()
            .map(|(seq, _)| *seq)
            .unwrap_or(session.seq.saturating_add(1));
        if after_seq.saturating_add(1) < oldest {
            return None;
        }
        Some(
            session
                .replay
                .iter()
                .filter(|(seq, _)| *seq > after_seq)
                .map(|(_, line)| Arc::clone(line))
                .collect(),
        )
    }

    pub fn next_forward_id(&mut self) -> String {
        let sequence = self.next_forward_id;
        self.next_forward_id = self.next_forward_id.saturating_add(1);
        // Object-capability style ID: sequence makes logs readable, UUID makes
        // cross-tenant guessing impractical.
        format!("f-{sequence}-{}", uuid::Uuid::new_v4())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_pending(
        &mut self,
        forward_id: String,
        reply: PendingReply,
        user_id: &str,
        device_id: &str,
        session_id: &str,
    ) -> bool {
        if self.pending.len() >= self.max_pending_commands {
            return false;
        }
        self.pending.insert(
            forward_id,
            PendingCommand {
                reply,
                created_at: Instant::now(),
                user_id: user_id.to_owned(),
                device_id: device_id.to_owned(),
                session_id: session_id.to_owned(),
            },
        );
        true
    }

    pub fn take_pending(&mut self, forward_id: &str) -> Option<PendingCommand> {
        self.pending.remove(forward_id)
    }

    /// Only the agent that owns the originating session may complete a
    /// command. This prevents another tenant from spraying sequential IDs.
    pub fn take_pending_for(
        &mut self,
        forward_id: &str,
        user_id: &str,
        device_id: &str,
        session_id: &str,
    ) -> Option<PendingCommand> {
        let matches = self.pending.get(forward_id).is_some_and(|pending| {
            pending.user_id == user_id
                && pending.device_id == device_id
                && pending.session_id == session_id
        });
        if matches {
            self.pending.remove(forward_id)
        } else {
            None
        }
    }

    pub fn remove_pending_for_client(&mut self, client_id: ClientId) {
        self.pending.retain(|_, pending| {
            !matches!(
                &pending.reply,
                PendingReply::Client { client_id: id, .. } if *id == client_id
            )
        });
    }

    /// Tell the originating phone why its in-flight command will never answer.
    /// `try_send` keeps this usable while the registry lock is held; a full
    /// queue will be evicted by the existing slow-consumer path, which is
    /// itself a reason to reconnect.
    fn reply_pending_error(&self, pending: &PendingCommand, code: &str, message: &str) {
        let PendingReply::Client {
            client_id,
            original_id,
        } = &pending.reply
        else {
            return;
        };
        let Some(client) = self.clients.get(client_id) else {
            return;
        };
        let mut data = json!({ "code": code, "message": message });
        if let Some(id) = original_id {
            data["requestId"] = json!(id);
        }
        let _ = client.tx.try_send(json_line(
            json!({ "channel": "server", "event": "error", "data": data }),
        ));
    }

    pub fn remove_pending_for_session(&mut self, session_id: &str) {
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(pending) = self.pending.remove(&id) {
                self.pending_failures = self.pending_failures.saturating_add(1);
                self.reply_pending_error(
                    &pending,
                    "session-gone",
                    "The session is no longer available.",
                );
            }
        }
    }

    pub fn remove_pending_for_device(&mut self, device_id: &str) {
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.device_id == device_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(pending) = self.pending.remove(&id) {
                self.pending_failures = self.pending_failures.saturating_add(1);
                self.reply_pending_error(
                    &pending,
                    "agent-offline",
                    "The device connection was replaced or went offline.",
                );
            }
        }
    }

    pub fn expire_pending(&mut self, older_than: std::time::Duration) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| now.duration_since(pending.created_at) >= older_than)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(pending) = self.pending.remove(&id) {
                self.pending_timeouts = self.pending_timeouts.saturating_add(1);
                self.reply_pending_error(
                    &pending,
                    "command-timeout",
                    "The agent did not answer the command in time.",
                );
            }
        }
    }

    pub fn online_sessions(&self) -> usize {
        self.online_session_count
    }

    pub fn online_devices(&self) -> usize {
        self.devices.len()
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn cache_bytes(&self) -> usize {
        self.total_cache_bytes
    }

    pub fn cached_sessions(&self) -> usize {
        self.cached_session_count
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscriber_count_total
    }

    pub fn pending_commands(&self) -> usize {
        self.pending.len()
    }

    pub fn slow_client_evictions(&self) -> usize {
        self.slow_client_evictions
    }

    pub fn pending_timeouts(&self) -> usize {
        self.pending_timeouts
    }

    pub fn pending_failures(&self) -> usize {
        self.pending_failures
    }
}

/// Merge a (possibly partial) status descriptor into the authoritative hello /
/// session-upsert descriptor. Missing fields mean "unchanged", not "clear".
fn merge_descriptor(dst: &mut SessionDescriptor, src: &SessionDescriptor) -> bool {
    let mut changed = false;
    macro_rules! merge_option {
        ($field:ident) => {
            if let Some(value) = &src.$field {
                if dst.$field.as_ref() != Some(value) {
                    dst.$field = Some(value.clone());
                    changed = true;
                }
            }
        };
    }
    merge_option!(session_id);
    merge_option!(label);
    merge_option!(kind);
    merge_option!(cwd);
    merge_option!(thinking_level);
    merge_option!(last_error);
    merge_option!(last_activity_at);
    if let Some(model) = &src.model {
        if dst.model.as_ref() != Some(model) {
            dst.model = Some(model.clone());
            changed = true;
        }
    }
    macro_rules! merge_bool {
        ($field:ident) => {
            if let Some(value) = src.$field {
                if dst.$field != Some(value) {
                    dst.$field = Some(value);
                    changed = true;
                }
            }
        };
    }
    merge_bool!(has_pending_ui_request);
    merge_bool!(is_streaming);
    merge_bool!(is_compacting);
    // A pending-UI summary lives only while the flag is true: `false` clears
    // it, a newer summary replaces it, and a missing one means "unchanged".
    if src.has_pending_ui_request == Some(false) {
        if dst.pending_ui_request.take().is_some() {
            changed = true;
        }
    } else if src.pending_ui_request.is_some() && dst.pending_ui_request != src.pending_ui_request {
        dst.pending_ui_request = src.pending_ui_request.clone();
        changed = true;
    }
    if let Some(value) = src.message_count {
        if dst.message_count != Some(value) {
            dst.message_count = Some(value);
            changed = true;
        }
    }
    changed
}

/// Broadcast one frame to a session's subscribers.
///
/// Returns `(delivered, evicted)`. `evicted` matters to the caller: a
/// subscriber whose queue rejects the frame is REMOVED here, and
/// `subscriber_count_total` is only decremented by `unsubscribe` — so a caller
/// that ignores the eviction count leaks a permanent +1 in `/api/metrics` for
/// every slow client.
fn broadcast_to(
    subscribers: &mut HashMap<ClientId, OutboundSender>,
    line: &Arc<str>,
) -> (usize, Vec<ClientId>) {
    let mut slow = Vec::new();
    let mut delivered = 0;
    for (id, tx) in subscribers.iter() {
        if tx.try_send(Arc::clone(line)).is_err() {
            slow.push(*id);
        } else {
            delivered += 1;
        }
    }
    for id in &slow {
        subscribers.remove(id);
    }
    (delivered, slow)
}
