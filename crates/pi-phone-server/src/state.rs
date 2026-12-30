use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore};

use crate::auth::{TicketStore, TokenLiveness};
use crate::config::Config;
use crate::metrics::Metrics;
use crate::registry::Registry;
use crate::store::Store;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub store: Store,
    pub registry: Arc<RwLock<Registry>>,
    pub tickets: Arc<TicketStore>,
    pub metrics: Arc<Metrics>,
    pub started_at: Instant,
    /// Web Push sender; None when VAPID setup failed (the rest of the relay
    /// keeps working, the PWA just shows push as unavailable).
    pub push: Option<Arc<crate::push::PushService>>,
    /// One permit per accepted WebSocket (agent or phone), acquired before the
    /// HTTP upgrade is answered and held for the life of the connection loop.
    /// The registry only counts *registered* agents/clients, so this is the
    /// only bound that includes sockets still waiting for `hello` (or for
    /// `client_loop` to allocate a client).
    connections: Arc<Semaphore>,
    /// Per-user admission for whole-transcript reads.
    transcripts: Arc<TranscriptLimiter>,
    /// TTL cache for the per-frame token liveness check on both sockets.
    token_liveness: Arc<TokenLiveness>,
}

/// Per-user semaphores for transcript reads.
///
/// A transcript request makes the relay hold one whole agent reply (up to
/// `max_ws_message_bytes`) and makes the agent serialize the complete
/// session, so one authenticated phone may only have a couple in flight. The
/// map holds one small semaphore per user that ever read a transcript; that
/// is bounded by the number of registered users.
struct TranscriptLimiter {
    limit: usize,
    by_user: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl TranscriptLimiter {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            by_user: Mutex::new(HashMap::new()),
        }
    }

    fn try_acquire(&self, user_id: &str) -> Option<OwnedSemaphorePermit> {
        let semaphore = {
            let mut by_user = self
                .by_user
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(
                by_user
                    .entry(user_id.to_owned())
                    .or_insert_with(|| Arc::new(Semaphore::new(self.limit))),
            )
        };
        semaphore.try_acquire_owned().ok()
    }
}

impl AppState {
    pub fn new(config: Config, store: Store) -> Self {
        let mut registry = Registry::new();
        registry.set_max_resident_sessions(config.max_resident_sessions);
        registry.set_max_pending_commands(config.max_pending_commands);
        let push = crate::push::PushService::new(&store.data_dir)
            .map(Arc::new)
            .map_err(|error| tracing::warn!("web push disabled: {error}"))
            .ok();
        let connection_limit = config.max_connections.clamp(1, Semaphore::MAX_PERMITS);
        let transcript_limit = config.max_transcript_requests_per_user;
        Self {
            config: Arc::new(config),
            store,
            registry: Arc::new(RwLock::new(registry)),
            tickets: Arc::new(TicketStore::default()),
            metrics: Arc::new(Metrics::default()),
            started_at: Instant::now(),
            push,
            connections: Arc::new(Semaphore::new(connection_limit)),
            transcripts: Arc::new(TranscriptLimiter::new(transcript_limit)),
            token_liveness: Arc::new(TokenLiveness::default()),
        }
    }

    /// Reserve one inbound-socket slot. `None` means the server is already at
    /// `max_connections`; the caller must refuse the upgrade (never queue it,
    /// or the queue itself becomes the unbounded resource).
    pub fn try_acquire_connection(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.connections).try_acquire_owned().ok()
    }

    /// Reserve one in-flight transcript slot for `user_id`. `None` means the
    /// user already has the configured maximum of transcript reads in flight.
    pub fn try_acquire_transcript(&self, user_id: &str) -> Option<OwnedSemaphorePermit> {
        self.transcripts.try_acquire(user_id)
    }

    /// Whether `token_id` may still use its socket. Cached for a few seconds;
    /// see [`TokenLiveness`] for why the WS hot path must not open a redb read
    /// transaction per frame.
    pub fn token_is_active(&self, token_id: &str) -> bool {
        self.token_liveness.is_active(&self.store, token_id)
    }

    /// Drop every cached liveness answer. Called after an administrative
    /// credential change (device revoke revokes its tokens without naming
    /// them here) so affected sockets close on their next frame.
    pub fn invalidate_token_liveness(&self) {
        self.token_liveness.invalidate_all();
    }
}

#[cfg(test)]
mod transcript_limiter_tests {
    use super::*;

    #[test]
    fn per_user_transcript_limit_is_enforced_and_isolated() {
        let limiter = TranscriptLimiter::new(2);
        let first = limiter.try_acquire("user-a");
        let second = limiter.try_acquire("user-a");
        assert!(first.is_some() && second.is_some());
        assert!(
            limiter.try_acquire("user-a").is_none(),
            "a third concurrent read for the same user must be refused"
        );
        assert!(
            limiter.try_acquire("user-b").is_some(),
            "another user gets its own quota"
        );
        drop(first);
        drop(second);
        assert!(
            limiter.try_acquire("user-a").is_some(),
            "permits are released on drop"
        );
    }
}
