//! Bounded persistent negative cache for STARTUP server discovery.
//!
//! A server whose `command` does not exist (or whose process exits during the
//! handshake) fails the same way on every run. The startup discovery used to
//! pay the full spawn/exit diagnostic on each start (and, on Windows, a
//! multi-second `taskkill` sweep of an already-dead child), then warn about the
//! same known-broken entry again. This cache remembers the failure for a
//! bounded window so a repeat start reports it immediately instead of
//! re-attempting the connect.
//!
//! Scope and bounds:
//! - consulted ONLY by the session-start discovery
//!   ([`McpManager::discover_all_bounded`]); explicit discovery
//!   (`pir mcp check`, a lazy tool-call wait, `discover_server`) always
//!   attempts the real connect and clears the entry on success, so the cache
//!   can never make a recovered server unreachable within a session;
//! - entries expire after [`MCP_FAILURE_CACHE_TTL`] (a fixed binary install,
//!   a PATH change, or a network recovery is retried without editing config);
//! - the key is the server name, the fingerprint is the serialized config, so
//!   an edited entry is a cache miss;
//! - at most [`MCP_FAILURE_CACHE_MAX_ENTRIES`] entries survive, oldest
//!   dropped first, and reasons are capped by [`bounded_reason`].
//!
//! The store is the agent directory's `mcp-fail-cache.json`
//! (`<agentDir>/mcp-fail-cache.json`, beside `mcp.log`, `mcp-auth.json` and
//! `extension-fail-cache.json`). It deliberately does NOT reuse
//! `extension-fail-cache.json`: that store keys extension entry files by
//! mtime+size and never expires, while an MCP failure is keyed by a server's
//! CONFIG and must expire so a fixed environment is retried.
//!
//! Writes are best-effort (a read-only agent directory only costs the retry)
//! and the file is replaced atomically through a sibling temp file.

use super::*;

/// How long a recorded startup failure suppresses the next connect.
pub const MCP_FAILURE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Maximum entries retained in the cache file (oldest dropped first).
pub const MCP_FAILURE_CACHE_MAX_ENTRIES: usize = 32;

/// The cache file name inside the agent directory.
pub const MCP_FAILURE_CACHE_FILE: &str = "mcp-fail-cache.json";

const MCP_FAILURE_CACHE_VERSION: u32 = 1;

pub(in crate::mcp) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// One recorded failure.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::mcp) struct CachedMcpFailure {
    /// Fingerprint of the server config the failure belongs to.
    pub(in crate::mcp) fingerprint: String,
    /// Bounded one-line reason (`bounded_reason`).
    pub(in crate::mcp) reason: String,
    /// Unix milliseconds when the failure was recorded.
    pub(in crate::mcp) failed_at_ms: u64,
}

/// On-disk shape: `{ "version": 1, "entries": { "<server>": {...} } }`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct McpFailureCacheFile {
    version: u32,
    entries: std::collections::BTreeMap<String, CachedMcpFailure>,
}

/// The loaded cache plus its file path.
pub(in crate::mcp) struct McpFailureCache {
    path: Option<PathBuf>,
    entries: std::collections::BTreeMap<String, CachedMcpFailure>,
    /// Whether `entries` changed since the load (avoids rewriting the file on
    /// every clean startup).
    dirty: bool,
}

impl McpFailureCache {
    /// Load the cache for `agent_dir` (`None`/empty root disables the cache:
    /// there is nowhere to persist it and no path to keep consistent).
    pub(in crate::mcp) fn load(agent_dir: &Path) -> Self {
        let path =
            (!agent_dir.as_os_str().is_empty()).then(|| agent_dir.join(MCP_FAILURE_CACHE_FILE));
        let mut cache = Self {
            path,
            entries: Default::default(),
            dirty: false,
        };
        let Some(path) = cache.path.as_ref() else {
            return cache;
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            // A missing cache is the normal first run; any other read error
            // only means the next start retries the server.
            Err(_) => return cache,
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let Ok(file) = serde_json::from_str::<McpFailureCacheFile>(text) else {
            // A corrupt cache is discarded, not repaired: it is a
            // best-effort optimization.
            return cache;
        };
        if file.version == MCP_FAILURE_CACHE_VERSION {
            cache.entries = file.entries;
            cache.prune(now_ms());
        }
        cache
    }

    /// Drop expired entries and cap the store at
    /// [`MCP_FAILURE_CACHE_MAX_ENTRIES`] (oldest first).
    fn prune(&mut self, now: u64) {
        let before = self.entries.len();
        self.entries.retain(|_, failure| {
            now.saturating_sub(failure.failed_at_ms) < MCP_FAILURE_CACHE_TTL.as_millis() as u64
        });
        if self.entries.len() > MCP_FAILURE_CACHE_MAX_ENTRIES {
            let mut by_age: Vec<(String, u64)> = self
                .entries
                .iter()
                .map(|(server, failure)| (server.clone(), failure.failed_at_ms))
                .collect();
            by_age.sort_by_key(|(_, failed_at)| *failed_at);
            let excess = self.entries.len() - MCP_FAILURE_CACHE_MAX_ENTRIES;
            for (server, _) in by_age.into_iter().take(excess) {
                self.entries.remove(&server);
            }
        }
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    /// The config fingerprint used to invalidate a cached failure: the
    /// serialized server config (an edited command/args/env/url is a
    /// different fingerprint, hence a retry).
    pub(in crate::mcp) fn fingerprint(config: &McpServerConfig) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        let bytes = serde_json::to_vec(config).unwrap_or_default();
        hasher.update(&bytes);
        let digest = hasher.finalize();
        digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The cached reason for `server` when it matches `fingerprint` and is
    /// still inside the TTL.
    pub(in crate::mcp) fn lookup(
        &mut self,
        server: &str,
        fingerprint: &str,
        now: u64,
    ) -> Option<String> {
        self.prune(now);
        let failure = self.entries.get(server)?;
        (failure.fingerprint == fingerprint).then(|| failure.reason.clone())
    }

    /// Remember (or refresh) one failure.
    pub(in crate::mcp) fn record(
        &mut self,
        server: &str,
        fingerprint: &str,
        reason: &str,
        now: u64,
    ) {
        self.entries.insert(
            server.to_owned(),
            CachedMcpFailure {
                fingerprint: fingerprint.to_owned(),
                reason: bounded_reason(reason),
                failed_at_ms: now,
            },
        );
        self.dirty = true;
        self.prune(now);
    }

    /// A successful connect forgets the server's recorded failure.
    pub(in crate::mcp) fn clear(&mut self, server: &str) {
        if self.entries.remove(server).is_some() {
            self.dirty = true;
        }
    }

    /// Persist the cache (best-effort). No-op when nothing changed or the
    /// cache has no root.
    pub(in crate::mcp) fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        self.prune(now_ms());
        let file = McpFailureCacheFile {
            version: MCP_FAILURE_CACHE_VERSION,
            entries: self.entries.clone(),
        };
        let Ok(text) = serde_json::to_string_pretty(&file) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = path.with_extension("json.tmp");
        if std::fs::write(&temp, text.as_bytes()).is_ok() && std::fs::rename(&temp, path).is_ok() {
            self.dirty = false;
        } else {
            // Keep the in-memory entries so a later save can try again.
            let _ = std::fs::remove_file(&temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp::{McpServerConfig, McpStdioServerConfig};

    fn stdio_config(command: &str) -> McpServerConfig {
        McpServerConfig::Stdio(McpStdioServerConfig {
            command: command.to_owned(),
            ..McpStdioServerConfig::default()
        })
    }

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-mcp-fail-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn recorded_failure_hits_only_for_the_same_config_and_expires() {
        let dir = unique_dir("hit");
        let config = stdio_config("definitely-not-a-real-cmd-xyz");
        let fp = McpFailureCache::fingerprint(&config);
        let mut cache = McpFailureCache::load(&dir);
        assert!(cache.lookup("probe", &fp, 1_000).is_none());

        cache.record("probe", &fp, "failed to spawn: not found", 1_000);
        assert_eq!(
            cache.lookup("probe", &fp, 2_000).as_deref(),
            Some("failed to spawn: not found")
        );
        // An edited entry (different config) is a miss.
        let edited = McpFailureCache::fingerprint(&stdio_config("other-command"));
        assert!(cache.lookup("probe", &edited, 2_000).is_none());
        // Past the TTL the server is retried.
        let expired = 1_000 + MCP_FAILURE_CACHE_TTL.as_millis() as u64 + 1;
        assert!(cache.lookup("probe", &fp, expired).is_none());
    }

    #[test]
    fn cache_round_trips_and_clears() {
        let dir = unique_dir("roundtrip");
        let config = stdio_config("definitely-not-a-real-cmd-xyz");
        let fp = McpFailureCache::fingerprint(&config);
        // Real timestamps: `load` prunes against the wall clock.
        let now = now_ms();
        {
            let mut cache = McpFailureCache::load(&dir);
            cache.record("probe", &fp, "MCP connection closed", now);
            cache.save();
        }
        let mut reloaded = McpFailureCache::load(&dir);
        assert_eq!(
            reloaded.lookup("probe", &fp, now + 1_000).as_deref(),
            Some("MCP connection closed")
        );
        reloaded.clear("probe");
        reloaded.save();
        let mut again = McpFailureCache::load(&dir);
        assert!(again.lookup("probe", &fp, now + 1_000).is_none());
    }

    #[test]
    fn cache_is_bounded_to_the_newest_entries() {
        let dir = unique_dir("bounded");
        let fp = McpFailureCache::fingerprint(&stdio_config("broken"));
        let mut cache = McpFailureCache::load(&dir);
        for index in 0..(MCP_FAILURE_CACHE_MAX_ENTRIES + 5) {
            cache.record(
                &format!("server-{index}"),
                &fp,
                "broken",
                1_000 + index as u64,
            );
        }
        assert_eq!(cache.entries.len(), MCP_FAILURE_CACHE_MAX_ENTRIES);
        assert!(
            cache.lookup("server-0", &fp, 2_000).is_none(),
            "oldest entries are dropped first"
        );
    }
}
