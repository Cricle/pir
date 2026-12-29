use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Separates registries constructed back-to-back in one process, where the
/// clock or the OS random source may hand out the same value twice.
static EPOCH_SEED_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Starting value for a registry's agent epoch counter.
///
/// Epochs are opaque to clients (the protocol only compares them), but they
/// must not repeat across relay process lifetimes: a persisted `(epoch, seq)`
/// cursor from a previous process would otherwise look resumable and splice
/// in frames from another agent generation. Randomness separates processes;
/// the low sequence bits separate registries created in one process; the top
/// bit stays clear so the counter has headroom, and the seed is never zero
/// because zero means "no agent epoch recorded yet" on a fresh session row.
fn unique_epoch_seed() -> u64 {
    let mut bytes = [0u8; 8];
    let random = match getrandom::fill(&mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => {
            // Randomness is unavailable; wall clock + pid still separate
            // process lifetimes well enough to avoid a resumed stale cursor.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos() as u64);
            nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29)
                ^ u64::from(std::process::id()).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
        }
    };
    let sequence = EPOCH_SEED_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    // Keep the epoch below 2^53: the PWA round-trips it through a JavaScript
    // Number (localStorage/JSON), where integers above that lose precision and
    // a resumable cursor would never compare equal again. 38 random bits at
    // bit 15 plus 14 sequence bits and the odd low bit stay well inside the
    // safe-integer range.
    let mixed = (random & ((1u64 << 38) - 1)) << 15;
    (mixed ^ ((sequence & 0x3FFF) << 1)) | 1
}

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
    /// Agent epoch the cached status was published in. A new epoch clears the
    /// cache along with this marker, and `attach_subscriber` only serves the
    /// cached line while it matches the session's current epoch, so a fresh
    /// select can never receive a status from an older generation.
    pub cached_status_epoch: Option<u64>,
    pub cache_size: usize,
    pub last_seen: Instant,
    /// Last mode-plugin approval count reported by status; used to push once
    /// per 0→N transition.
    pub last_approvals: u32,
    /// Highest frame sequence handed out by [`Registry::begin_frame`] for this
    /// agent epoch. Sequencing is single-flight (`in_flight`), so this runs at
    /// most one ahead of `published_seq` while a begun frame is still being
    /// serialized outside the registry lock.
    pub seq: u64,
    /// Sequence number reserved by [`Registry::begin_frame`] and not yet
    /// released by [`Registry::commit_frame`]. While set, another begin for
    /// the same epoch is refused, which keeps `seq` from drifting more than
    /// one step past `published_seq`: with several begun frames a dropped
    /// middle one used to leave a hole no future frame could fill, wedging
    /// the epoch permanently.
    pub in_flight: Option<u64>,
    /// Highest frame sequence that actually reached subscribers and the replay
    /// ring. Only this cursor is safe to resume from: a begun frame may still
    /// be dropped (stale connection, reorder), so `seq` can name a frame no
    /// client will ever see.
    pub published_seq: u64,
    /// Agent connection generation: a reconnect resets `seq`, `published_seq`
    /// and the replay ring, so cursors from an older connection cannot mix
    /// transcripts.
    pub epoch: u64,
    /// Bounded replay ring of sequenced session frames (events/snapshots).
    pub replay: VecDeque<(u64, Arc<str>)>,
    pub replay_bytes: usize,
}

impl SessionRuntime {
    /// Move this session to frame generation `epoch`, clearing everything that
    /// belonged to the previous agent connection: the sequence cursors, the
    /// single-flight slot, the replay ring, and the epoch-scoped cached status.
    /// Returns the cached status size that was dropped so the caller can
    /// adjust the registry-wide cache counters and order (this type cannot see
    /// them).
    ///
    /// Shared by [`Registry::reset_session_stream`] (reconnect) and
    /// [`Registry::begin_frame`] (lazy epoch roll), so both paths clear
    /// exactly the same generation-scoped fields; a future field only has to
    /// be added here.
    pub fn reset_generation(&mut self, epoch: u64) -> usize {
        self.epoch = epoch;
        self.seq = 0;
        self.published_seq = 0;
        self.in_flight = None;
        self.replay.clear();
        self.replay_bytes = 0;
        let bytes = self.cache_size;
        self.cached_status = None;
        self.cached_status_epoch = None;
        self.cache_size = 0;
        bytes
    }
}

/// One frame that has been assigned its `(epoch, seq)` under the registry lock
/// but not yet serialized or published. The caller serializes it outside the
/// lock (large snapshots must not stall the registry) and hands it back to
/// [`Registry::commit_frame`].
pub struct PendingFrame {
    pub device_id: String,
    pub session_id: String,
    pub epoch: u64,
    pub seq: u64,
    /// Frame payload with `seq`/`epoch` already inserted.
    pub payload: Value,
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

/// One `session-select` the registry applies atomically: online/quota
/// validation, subscription insert, previous-selection teardown, and the
/// ack/gap/cached/replay enqueue all run under the caller's single registry
/// write lock.
///
/// The queue order is fixed: `selected` ack → `resume-gap` notice (when the
/// cursor is unusable, or when the whole attach batch does not fit the
/// client's bounded outbound queue) → cached status (when no replay frames
/// follow it) → replayed sequenced frames in ascending order. Live frames
/// broadcast under the same lock can therefore never reach the client ahead
/// of its ack, nor duplicate or precede a replayed frame.
pub struct AttachRequest<'a> {
    pub client_id: ClientId,
    pub session_id: &'a str,
    /// The client's current selection. Kept intact when the attach is
    /// rejected; dropped (after the new subscription exists) when it differs
    /// from `session_id`.
    pub previous_session: Option<&'a str>,
    pub max_clients_per_session: usize,
    /// `(after_seq, epoch)` from the client's resume cursor.
    pub cursor: Option<(u64, u64)>,
    /// Pre-serialized `selected` acknowledgement.
    pub selected_ack: Arc<str>,
    /// Pre-serialized `resume-gap` notice.
    pub gap_notice: Arc<str>,
}

/// What [`Registry::attach_subscriber`] queued for the client.
#[derive(Debug)]
pub struct AttachOutcome {
    pub local_id: String,
    pub device_id: String,
    /// Sequenced frames replayed, in ascending order. Zero when there was no
    /// cursor or the ring had nothing newer.
    pub replayed: usize,
    /// A `resume-gap` notice was queued instead of the replay: either the
    /// cursor was unusable or the replay plus control frames did not fit the
    /// client's bounded outbound queue. The subscription stays intact, so the
    /// resync path repairs the view without a reconnect.
    pub gap: bool,
    /// Why [`Self::gap`] was set. `None` when no gap was queued, and a
    /// [`ReplayGap::QueueBudget`] gap still leaves the client subscribed.
    pub gap_reason: Option<ReplayGap>,
    /// The client's outbound queue rejected the ack, gap, cached status or a
    /// replayed frame. The client was unsubscribed and its close signal
    /// fired; the caller must stop serving it (the browser reconnects and
    /// reselects for a fresh snapshot).
    pub evicted: bool,
}

/// Why [`Registry::attach_subscriber`] refused a selection. A rejection
/// mutates nothing: the client keeps its previous subscription intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachRejection {
    /// The client row is already gone (the socket tore down concurrently).
    UnknownClient,
    /// The session is missing or offline.
    NotOnline,
    /// The per-session subscriber cap is full and this client is not already
    /// one of the session's subscribers.
    ClientLimit,
}

/// Why a replay could not be served: the `(after_seq, epoch)` cursor is
/// unusable (the epoch changed, the cursor is ahead of what was actually
/// published, or the missed range predates the ring), or the replay is
/// servable but the whole attach batch does not fit the client's bounded
/// outbound queue. The caller must let the resync / snapshot path repair the
/// view instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayGap {
    /// The cursor cannot be matched against the ring.
    Cursor,
    /// The replay plus control frames do not fit the client's outbound queue
    /// while the registry lock is held. The attach degrades to a resume-gap
    /// and keeps the subscription instead of evicting a client that is merely
    /// slow to drain the ring once.
    QueueBudget,
}

#[derive(Default)]
pub struct Registry {
    pub devices: HashMap<String, DeviceRuntime>,
    pub sessions: HashMap<String, SessionRuntime>,
    pub clients: HashMap<ClientId, ClientRuntime>,
    pub pending: HashMap<String, PendingCommand>,
    next_client_id: ClientId,
    next_forward_id: u64,
    /// Next agent epoch. Seeded per process so an epoch is never reused
    /// across relay restarts, where a persisted cursor would otherwise
    /// resume into another agent generation.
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
    /// Frames begun but dropped at commit because they were not the direct
    /// successor of `published_seq`. Mirrored into `/api/metrics` counters by
    /// the relay and asserted directly by the unit suites.
    frame_reorder_dropped: usize,
}

impl Registry {
    /// Relay registry with a process-unique starting agent epoch.
    pub fn new() -> Self {
        Self::new_with_epoch_seed(unique_epoch_seed())
    }

    /// Registry whose first agent connection gets exactly `epoch_seed` as its
    /// epoch. Production uses [`Self::new`]; tests use this to model a
    /// restarted relay deterministically.
    pub fn new_with_epoch_seed(epoch_seed: u64) -> Self {
        Self {
            next_client_id: 1,
            next_forward_id: 1,
            next_connection_id: epoch_seed,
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
        let mut replaced = false;
        if let Some(device) = self.devices.get_mut(&device_id) {
            replaced = true;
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
                },
            );
        }
        if replaced {
            // The superseded loop's own cleanup cannot do this: by the time it
            // runs, `connection_id` is already stale and `unregister_device`
            // refuses to touch the replacement. Commands forwarded to the old
            // socket will never be answered (its late response is dropped as a
            // stale connection), so fail them now with `agent-offline` and let
            // the phone retry/reselect instead of waiting for the 90 s sweep.
            // No command can have reached the new sender yet: this runs under
            // the caller's registry write lock, before any forward can read it.
            self.remove_pending_for_device(&device_id);
        }
        for client_id in evicted_clients {
            self.close_client(client_id);
        }
        // A reconnect starts a new frame generation immediately: an old
        // cursor must gap and no old status/replay may be served before the
        // new connection's first frame (`begin_frame` would otherwise reset
        // this lazily, leaving a window where `cached_status_epoch` and the
        // replay ring still name the previous generation).
        for session_id in &catalog_ids {
            self.reset_session_stream(session_id, connection_id);
        }

        (catalog_ids, connection_id, stale)
    }

    /// Reset one session's frame generation when a new agent connection owns
    /// it: seq/published/replay, single-flight and the cached status all
    /// belong to the previous connection. No-op when the epoch already
    /// matches. Registry-wide cache counters/order are adjusted after the
    /// session borrow ends.
    fn reset_session_stream(&mut self, session_id: &str, epoch: u64) {
        let cache_bytes = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return;
            };
            if session.epoch == epoch {
                return;
            }
            session.reset_generation(epoch)
        };
        if cache_bytes > 0 {
            self.cached_session_count = self.cached_session_count.saturating_sub(1);
            self.total_cache_bytes = self.total_cache_bytes.saturating_sub(cache_bytes);
        }
        self.cache_order.retain(|cached| cached != session_id);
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
                        session.cached_status_epoch = None;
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
                    cached_status_epoch: None,
                    cache_size: 0,
                    last_seen: now,
                    last_approvals: 0,
                    seq: 0,
                    in_flight: None,
                    published_seq: 0,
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

    /// Insert one client entry into a session's subscriber map (and the
    /// client's subscription set), returning the sender to queue to. Shared by
    /// [`Self::subscribe`] and [`Self::attach_subscriber`] so both paths
    /// maintain the pair of collections and `subscriber_count_total`
    /// identically.
    ///
    /// Validation happens before any mutation: a missing client or a
    /// missing/offline session is refused without leaving the session id in
    /// `client.subscriptions`, which `remove_client` would otherwise consume
    /// later. The session-side insert and its counter increment happen first
    /// (the counter mirrors `session.subscribers`), and the client-side set is
    /// updated last, once the subscription really exists.
    fn insert_subscription(
        &mut self,
        client_id: ClientId,
        session_id: &str,
    ) -> Option<OutboundSender> {
        let tx = self.clients.get(&client_id)?.tx.clone();
        let session = self.sessions.get_mut(session_id)?;
        if !session.online {
            return None;
        }
        if session.subscribers.insert(client_id, tx.clone()).is_none() {
            self.subscriber_count_total = self.subscriber_count_total.saturating_add(1);
        }
        // The client was present above and the registry lock serializes every
        // writer, so this lookup cannot miss.
        self.clients
            .get_mut(&client_id)
            .expect("client checked before the session-side insert")
            .subscriptions
            .insert(session_id.to_owned());
        Some(tx)
    }

    pub fn subscribe(&mut self, client_id: ClientId, session_id: &str) -> Option<&SessionRuntime> {
        if !self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.online)
        {
            return None;
        }
        self.insert_subscription(client_id, session_id)?;
        self.sessions.get(session_id)
    }

    /// Apply one `session-select` atomically under the registry write lock the
    /// caller already holds: validate online/quota, insert the subscription,
    /// drop a different previous selection, then queue the `selected` ack, the
    /// `resume-gap` notice, the cached status and the replay — in that order —
    /// so a live frame can neither overtake the ack nor interleave with (or
    /// duplicate) the replay.
    ///
    /// Every queued line is a `try_send`: the registry lock is held, so the
    /// non-blocking path is the only safe one. The whole attach batch is
    /// pre-checked with [`OutboundSender::can_queue`] first; when it does not
    /// fit, the replay degrades to a [`ReplayGap::QueueBudget`] resume-gap and
    /// the client stays subscribed instead of being evicted for a queue that
    /// is merely too small to hold the ring in one go. A control frame whose
    /// own `try_send` is rejected still evicts the client (unsubscribe +
    /// close signal) exactly once and reports it via
    /// [`AttachOutcome::evicted`].
    pub fn attach_subscriber(
        &mut self,
        request: AttachRequest<'_>,
    ) -> Result<AttachOutcome, AttachRejection> {
        let AttachRequest {
            client_id,
            session_id,
            previous_session,
            max_clients_per_session,
            cursor,
            selected_ack,
            gap_notice,
        } = request;

        // Validation happens before any mutation: an online/quota rejection
        // must leave the client's previous selection and the counters as they
        // were.
        let Some(session) = self.sessions.get(session_id) else {
            return Err(AttachRejection::NotOnline);
        };
        if !self.clients.contains_key(&client_id) {
            return Err(AttachRejection::UnknownClient);
        }
        let already_subscribed = session.subscribers.contains_key(&client_id);
        // Quota before online, mirroring the historical socket checks: a
        // reselect by an existing subscriber is always allowed.
        if !already_subscribed && session.subscribers.len() >= max_clients_per_session {
            return Err(AttachRejection::ClientLimit);
        }
        if !session.online {
            return Err(AttachRejection::NotOnline);
        }
        let local_id = session.local_id.clone();
        let device_id = session.device_id.clone();

        let Some(tx) = self.insert_subscription(client_id, session_id) else {
            // The session vanished between the read above and the insert;
            // nothing was mutated for this client.
            return Err(AttachRejection::NotOnline);
        };
        // The new subscription exists before the old one is dropped, so a
        // client switching sessions is never left without one.
        if let Some(previous) = previous_session {
            if previous != session_id {
                self.unsubscribe(client_id, previous);
            }
        }

        let mut outcome = AttachOutcome {
            local_id,
            device_id,
            replayed: 0,
            gap: false,
            gap_reason: None,
            evicted: false,
        };

        // Resolve the cursor before touching the queue: the replay, the gap
        // notice and the cached-status decision all feed one budget check.
        let replay = match cursor {
            Some((after_seq, epoch)) => self.replay_since(session_id, after_seq, epoch),
            None => Ok(Vec::new()),
        };
        let cursor_gap = replay.is_err();
        // The cached status still carries no `(epoch, seq)` (a fully sequenced
        // CachedStatus is follow-up work), so it cannot be ordered against a
        // replay with certainty. Queue it only where replayed frames cannot
        // overwrite it: with an empty replay (a fresh select or a caught-up
        // cursor) it is the freshest status the client can get, and after a
        // cursor gap no replay follows at all. A non-empty replay already
        // contains at least as new a status frame, so the cached line is
        // skipped. It is also scoped to the epoch it was published in: once a
        // new agent generation began, a fresh attach must not receive the
        // previous generation's status.
        let cached = if replay.as_ref().map_or(true, |frames| frames.is_empty()) {
            self.sessions.get(session_id).and_then(|session| {
                if session.cached_status_epoch == Some(session.epoch) {
                    session.cached_status.clone()
                } else {
                    None
                }
            })
        } else {
            None
        };

        // Pre-check the whole attach batch (ack, optional gap notice, optional
        // cached status, replay) against the client's bounded queue. Every
        // writer of this queue holds the registry write lock, so the free
        // slot/byte counts cannot move between this check and the `try_send`s
        // below. A batch that does not fit downgrades to a resume-gap instead
        // of evicting the client mid-replay.
        let mut slots = 1usize;
        let mut bytes = selected_ack.len();
        if cursor_gap {
            slots = slots.saturating_add(1);
            bytes = bytes.saturating_add(gap_notice.len());
        }
        if let Some(status) = &cached {
            slots = slots.saturating_add(1);
            bytes = bytes.saturating_add(status.len());
        }
        if let Ok(frames) = &replay {
            slots = slots.saturating_add(frames.len());
            bytes = frames
                .iter()
                .fold(bytes, |total, frame| total.saturating_add(frame.len()));
        }
        if !tx.can_queue(slots, bytes) {
            // Queue only the two frames the client needs to resync: without
            // the ack it would attribute live frames to its old selection,
            // and without the gap notice it would keep a cursor pointing into
            // a replay it never received. The subscription stays intact: live
            // frames can be served once the client drains this.
            if tx.try_send(selected_ack).is_err() {
                self.evict_subscription(client_id, session_id);
                outcome.evicted = true;
                return Ok(outcome);
            }
            if tx.try_send(gap_notice).is_err() {
                self.evict_subscription(client_id, session_id);
                outcome.evicted = true;
                return Ok(outcome);
            }
            outcome.gap = true;
            outcome.gap_reason = Some(if cursor_gap {
                ReplayGap::Cursor
            } else {
                ReplayGap::QueueBudget
            });
            return Ok(outcome);
        }

        if tx.try_send(selected_ack).is_err() {
            // Without the ack the client would attribute live frames to its
            // old selection: evict it instead of leaving it connected to a
            // stream it cannot interpret.
            self.evict_subscription(client_id, session_id);
            outcome.evicted = true;
            return Ok(outcome);
        }
        if cursor_gap {
            if tx.try_send(gap_notice).is_err() {
                self.evict_subscription(client_id, session_id);
                outcome.evicted = true;
                return Ok(outcome);
            }
            outcome.gap = true;
            outcome.gap_reason = Some(ReplayGap::Cursor);
        }
        if let Some(status) = cached {
            if tx.try_send(status).is_err() {
                self.evict_subscription(client_id, session_id);
                outcome.evicted = true;
                return Ok(outcome);
            }
        }
        if let Ok(frames) = replay {
            for frame in frames {
                if tx.try_send(frame).is_err() {
                    // The budget pre-check makes this unreachable while the
                    // registry lock serializes every writer; keep the
                    // historical eviction policy for a queue that was closed
                    // or shrank between the check and the send.
                    self.evict_subscription(client_id, session_id);
                    outcome.evicted = true;
                    return Ok(outcome);
                }
                outcome.replayed += 1;
            }
        }
        Ok(outcome)
    }

    /// Detach a client the attach path is evicting: drop the subscription
    /// (the single counter decrement) and fire its close signal so the socket
    /// tears down and the browser reconnects with a fresh select.
    fn evict_subscription(&mut self, client_id: ClientId, session_id: &str) {
        self.unsubscribe(client_id, session_id);
        self.close_client(client_id);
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

    /// Cache one pre-serialized status line. The caller has already checked the
    /// frame is a status; transcript/snapshot frames are relay-only.
    pub fn cache_status_line(&mut self, session_id: &str, line: &Arc<str>) {
        let (old_size, new_size) = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return;
            };
            let old_size = session.cache_size;
            let was_cached = old_size > 0;
            session.cached_status = Some(Arc::clone(line));
            session.cached_status_epoch = Some(session.epoch);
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
            session.cached_status_epoch = None;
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

    /// Whether `connection_id` is still the device's live agent connection.
    /// Used by the agent reader to re-check liveness under the same registry
    /// write lock that mutates the session's epoch/seq/replay ring.
    pub fn connection_is_current(&self, device_id: &str, connection_id: u64) -> bool {
        self.devices
            .get(device_id)
            .is_some_and(|device| device.connection_id == connection_id)
    }

    /// Reserve the next `(epoch, seq)` for one agent frame and stamp it into
    /// the payload. Runs under the registry write lock but stays O(1): the
    /// expensive `payload.to_string()` happens outside the lock, between this
    /// call and [`Self::commit_frame`].
    ///
    /// `device_id` is checked against `epoch` (the caller's connection id)
    /// before any mutation: a reconnect can happen after the reader's entry
    /// liveness check, and a stale socket must not roll the session back to
    /// its old epoch/sequence or clear the live replay ring. The session must
    /// also belong to `device_id`, and the payload must be a JSON object (the
    /// sequence fields are stamped into it); anything else is dropped without
    /// allocating a number or touching the published cursor or the ring.
    ///
    /// Sequencing is single-flight per session and epoch: while a begun frame
    /// holds `in_flight`, a second begin returns `None`. That keeps `seq` at
    /// most one ahead of `published_seq`, so a frame dropped in the middle of
    /// a burst can no longer leave a permanent hole. A new epoch resets the
    /// sequence, the published cursor, the replay ring, the in-flight slot,
    /// and the epoch-scoped cached status.
    pub fn begin_frame(
        &mut self,
        device_id: &str,
        session_id: &str,
        mut payload: Value,
        epoch: u64,
    ) -> Option<PendingFrame> {
        if !self.connection_is_current(device_id, epoch) {
            return None;
        }
        // `commit_frame` only publishes the exact successor of
        // `published_seq`; a payload that cannot carry `seq`/`epoch` would
        // reserve a number no client could ever match, so reject it before
        // anything is allocated.
        let object = payload.as_object_mut()?;
        // `Some(bytes)` when the epoch changed: the caller updates the
        // registry-wide cache counters after the session borrow ends.
        let mut reset_cache = None;
        let seq = {
            let session = self.sessions.get_mut(session_id)?;
            if session.device_id != device_id {
                // Another device's session: never sequence or touch it.
                return None;
            }
            if session.epoch != epoch {
                // The previous generation (and its cached status) belonged to
                // the old connection: a fresh attach in this epoch must not be
                // served it.
                reset_cache = Some(session.reset_generation(epoch));
            } else if session.in_flight.is_some() {
                // Single-flight: the begun frame owns this epoch's number
                // until its commit (or the epoch change above).
                return None;
            }
            session.seq = session.seq.saturating_add(1);
            session.in_flight = Some(session.seq);
            debug_assert!(session.seq >= session.published_seq);
            session.seq
        };
        if let Some(bytes) = reset_cache {
            if bytes > 0 {
                self.cached_session_count = self.cached_session_count.saturating_sub(1);
                self.total_cache_bytes = self.total_cache_bytes.saturating_sub(bytes);
            }
            self.cache_order.retain(|cached| cached != session_id);
        }
        object.insert("seq".to_owned(), json!(seq));
        object.insert("epoch".to_owned(), json!(epoch));
        Some(PendingFrame {
            device_id: device_id.to_owned(),
            session_id: session_id.to_owned(),
            epoch,
            seq,
            payload,
        })
    }

    /// Publish a frame reserved by [`Self::begin_frame`].
    ///
    /// Re-validates under the write lock: the connection must still be the
    /// device's live one, the session must still belong to that device and
    /// exist in the frame's epoch, and the frame must be the exact successor
    /// of `published_seq`. A duplicate/old frame (`seq <= published_seq`) is
    /// dropped without touching the ring; a gap (`seq > published_seq + 1`)
    /// clears the replay ring as well: once a sequence number is skipped the
    /// ring can no longer prove a contiguous history, so resuming clients get
    /// a `resume-gap` resync rather than a silently spliced view.
    ///
    /// Every exit path releases the single-flight slot `begin_frame` reserved
    /// for this frame — success, stale connection, missing session, epoch
    /// mismatch or sequence mismatch — so one dropped frame can never stall
    /// the following ones. A commit for an older epoch leaves the slot alone:
    /// it belongs to the epoch that replaced it.
    ///
    /// Returns `Some(delivered)` when the frame was published, `None` when it
    /// was dropped.
    pub fn commit_frame(&mut self, frame: PendingFrame, line: Arc<str>) -> Option<usize> {
        // Resolved before the mutable session borrow; the method reads the
        // whole registry.
        let current = self.connection_is_current(&frame.device_id, frame.epoch);
        let (delivered, evicted) = {
            let session = self.sessions.get_mut(&frame.session_id)?;
            if session.device_id != frame.device_id {
                // Not this device's session: drop without touching its state.
                return None;
            }
            // Single-flight release: only the frame that owns the slot may
            // free it, never a stray or older-epoch frame.
            if session.epoch == frame.epoch && session.in_flight == Some(frame.seq) {
                session.in_flight = None;
            }
            if !current {
                return None;
            }
            if session.epoch != frame.epoch {
                return None;
            }
            if frame.seq <= session.published_seq {
                // A duplicate/old frame is not a gap: the published ring is
                // still contiguous and resumable, so do not clear it or count
                // a reorder. If this stale frame was somehow the newest
                // assignment, move the allocation cursor past the published
                // watermark so the next begin can make progress.
                if session.seq == frame.seq {
                    session.seq = session.published_seq;
                }
                return None;
            }
            if frame.seq != session.published_seq.saturating_add(1) {
                session.replay.clear();
                session.replay_bytes = 0;
                self.frame_reorder_dropped = self.frame_reorder_dropped.saturating_add(1);
                // Defensive: single-flight keeps this unreachable, but if a
                // dropped frame was the newest assignment, rewind to the
                // published watermark so the next begin reuses
                // `published_seq + 1` (the first missing number) instead of
                // allocating past the hole forever.
                if session.seq == frame.seq {
                    session.seq = session.published_seq;
                }
                debug_assert!(session.seq >= session.published_seq);
                return None;
            }
            session.replay.push_back((frame.seq, Arc::clone(&line)));
            session.replay_bytes = session.replay_bytes.saturating_add(line.len());
            while session.replay.len() > REPLAY_MAX_LINES || session.replay_bytes > REPLAY_MAX_BYTES
            {
                let Some((_, dropped)) = session.replay.pop_front() else {
                    break;
                };
                session.replay_bytes = session.replay_bytes.saturating_sub(dropped.len());
            }
            session.published_seq = frame.seq;
            broadcast_to(&mut session.subscribers, &line)
        };
        self.subscriber_count_total = self.subscriber_count_total.saturating_sub(evicted.len());
        for client_id in evicted {
            self.close_client(client_id);
        }
        Some(delivered)
    }

    /// Sequence + broadcast one agent frame and append it to the replay ring.
    /// Thin begin → serialize → commit wrapper; the lock-holding variant used
    /// by the relay is the two-step pair, which serializes outside the lock.
    /// It shares the single-flight slot with that pair and returns 0 without
    /// allocating while another begun frame is in flight.
    pub fn broadcast_frame_sequenced(
        &mut self,
        device_id: &str,
        session_id: &str,
        payload: Value,
        epoch: u64,
    ) -> usize {
        let Some(frame) = self.begin_frame(device_id, session_id, payload, epoch) else {
            return 0;
        };
        let line: Arc<str> = Arc::from(frame.payload.to_string());
        self.commit_frame(frame, line).unwrap_or(0)
    }

    /// Cached frames newer than `after_seq` for `epoch`, in ascending seq
    /// order.
    ///
    /// [`ReplayGap::Cursor`] means the cursor is unusable (session gone,
    /// epoch changed, the client is ahead of what was actually published, or
    /// the gap predates the ring): the caller must let the existing
    /// resync/snapshot path repair the view.
    pub fn replay_since(
        &self,
        session_id: &str,
        after_seq: u64,
        epoch: u64,
    ) -> Result<Vec<Arc<str>>, ReplayGap> {
        let session = self.sessions.get(session_id).ok_or(ReplayGap::Cursor)?;
        if session.epoch != epoch || after_seq > session.published_seq {
            return Err(ReplayGap::Cursor);
        }
        if after_seq == session.published_seq {
            return Ok(Vec::new());
        }
        let oldest = session
            .replay
            .front()
            .map(|(seq, _)| *seq)
            .unwrap_or(session.published_seq.saturating_add(1));
        if after_seq.saturating_add(1) < oldest {
            return Err(ReplayGap::Cursor);
        }
        Ok(session
            .replay
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .map(|(_, line)| Arc::clone(line))
            .collect())
    }

    /// [`Self::replay_since`] with the gap collapsed into `None`.
    pub fn replay_after(
        &self,
        session_id: &str,
        after_seq: u64,
        epoch: u64,
    ) -> Option<Vec<Arc<str>>> {
        self.replay_since(session_id, after_seq, epoch).ok()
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

    pub fn remove_pending_for_sessions(&mut self, session_ids: &[String]) {
        let wanted: std::collections::HashSet<&str> =
            session_ids.iter().map(String::as_str).collect();
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| wanted.contains(pending.session_id.as_str()))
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

    /// Frames dropped at commit because another frame skipped ahead of them.
    pub fn frame_reorder_dropped(&self) -> usize {
        self.frame_reorder_dropped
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
