use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub public_url: Option<String>,
    pub allowed_origins: Vec<String>,
    /// Metrics endpoint bearer token; `None` disables `/api/metrics`.
    pub metrics_token: Option<String>,
    pub max_connections: usize,
    pub max_devices_per_user: usize,
    pub max_sessions_per_user: usize,
    pub max_clients_per_session: usize,
    pub max_ws_message_bytes: usize,
    pub max_client_queue: usize,
    pub max_agent_queue: usize,
    pub max_outbound_queue_bytes: usize,
    pub idle_timeout_secs: u64,
    /// Keep at most this many session runtimes resident in memory. Online
    /// sessions and sessions with subscribers are never evicted; offline
    /// metadata remains in redb and catalog pages hydrate from the store.
    /// 0 disables the high-water eviction (historical behavior).
    pub max_resident_sessions: usize,
    pub max_pending_commands: usize,
    /// Concurrent whole-transcript reads (`GET /api/sessions/{id}/messages`)
    /// one user may have in flight. Each one makes the relay hold a full
    /// agent reply and the agent serialize the whole session, so this is the
    /// per-user bound on transcript buffering. Minimum 1.
    pub max_transcript_requests_per_user: usize,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Config")
            .field("data_dir", &self.data_dir)
            .field("listen", &self.listen)
            .field("public_url", &self.public_url)
            .field("allowed_origins", &self.allowed_origins)
            .field(
                "metrics_token",
                &self.metrics_token.as_ref().map(|_| "<redacted>"),
            )
            .field("max_connections", &self.max_connections)
            .field("max_devices_per_user", &self.max_devices_per_user)
            .field("max_sessions_per_user", &self.max_sessions_per_user)
            .field("max_clients_per_session", &self.max_clients_per_session)
            .field("max_ws_message_bytes", &self.max_ws_message_bytes)
            .field("max_client_queue", &self.max_client_queue)
            .field("max_agent_queue", &self.max_agent_queue)
            .field("max_outbound_queue_bytes", &self.max_outbound_queue_bytes)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("max_resident_sessions", &self.max_resident_sessions)
            .field("max_pending_commands", &self.max_pending_commands)
            .field(
                "max_transcript_requests_per_user",
                &self.max_transcript_requests_per_user,
            )
            .finish()
    }
}

impl Config {
    /// Load the runtime configuration.
    ///
    /// The server secret (pepper) is deliberately NOT part of `Config`: it has
    /// exactly one loader, [`crate::store::Store::open`], which reads
    /// `PIR_PHONE_SERVER_PEPPER` / `<data_dir>/secret`, creates the file when
    /// missing and enforces the minimum length. `Config` used to keep a second
    /// copy that was never read for hashing and failed with a different
    /// message (unreachable from `serve`, which opens the store first).
    pub fn load(
        data_dir: PathBuf,
        listen: SocketAddr,
        public_url: Option<String>,
        allowed_origins: Vec<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            data_dir,
            listen,
            public_url,
            allowed_origins,
            metrics_token: std::env::var("PIR_PHONE_SERVER_METRICS_TOKEN")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            max_connections: 20_000,
            max_devices_per_user: 10,
            max_sessions_per_user: 500,
            max_clients_per_session: 256,
            max_ws_message_bytes: 8 * 1024 * 1024,
            max_client_queue: 256,
            max_agent_queue: 512,
            max_outbound_queue_bytes: std::env::var("PIR_PHONE_SERVER_MAX_OUTBOUND_QUEUE_BYTES")
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(16 * 1024 * 1024),
            idle_timeout_secs: 90,
            max_resident_sessions: std::env::var("PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS")
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(100_000),
            max_pending_commands: std::env::var("PIR_PHONE_SERVER_MAX_PENDING_COMMANDS")
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(100_000),
            max_transcript_requests_per_user: std::env::var(
                "PIR_PHONE_SERVER_MAX_TRANSCRIPT_REQUESTS",
            )
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(2)
            .max(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The secret has exactly one loader (`Store::open`). `Config::load` must
    /// neither need nor create `<data_dir>/secret`, so the two copies cannot
    /// drift into different failure modes again.
    #[test]
    fn config_load_does_not_touch_the_server_secret() {
        let dir = std::env::temp_dir().join(format!("pir-phone-config-{}", uuid::Uuid::new_v4()));
        let config = Config::load(
            dir.clone(),
            "127.0.0.1:0".parse().expect("listen addr"),
            None,
            Vec::new(),
        )
        .expect("config loading must not require a pre-existing secret");
        assert_eq!(config.data_dir, dir);
        assert!(
            !dir.join("secret").exists(),
            "Config must neither read nor create the server secret"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
