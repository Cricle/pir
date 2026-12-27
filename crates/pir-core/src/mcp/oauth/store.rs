use super::*;

// ---------------------------------------------------------------------------
// Configuration → settings and prompts
// ---------------------------------------------------------------------------

/// The `oauth` configuration of an HTTP MCP server, resolved
/// (upstream `McpOAuthSettings` / `oauthSettings()`).
#[derive(Clone, Default)]
pub struct McpOAuthSettings {
    /// Pre-registered client id; skips dynamic client registration.
    pub client_id: Option<String>,
    /// Already resolved (satisfies `${NAME}` / `!command` templates).
    pub client_secret: Option<String>,
    /// Fixed loopback callback port.
    pub callback_port: Option<u16>,
    /// Loopback redirect URI.
    pub callback_url: Option<String>,
    /// Scopes to request, separated by spaces.
    pub scope: Option<String>,
    /// `client_name` for dynamic client registration. Default: `pir`.
    pub client_name: Option<String>,
    /// Client registration strategy (dynamic registration or a Client ID
    /// Metadata Document).
    pub client_registration: Option<McpClientRegistration>,
    /// Authorization server metadata document to use instead of discovery.
    pub auth_server_metadata_url: Option<String>,
}

/// Redacting `Debug`: `client_secret` is a credential (already template-resolved,
/// so the value on this struct is the real one).
impl std::fmt::Debug for McpOAuthSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOAuthSettings")
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted(&self.client_secret))
            .field("callback_port", &self.callback_port)
            .field("callback_url", &self.callback_url)
            .field("scope", &self.scope)
            .field("client_name", &self.client_name)
            .field("client_registration", &self.client_registration)
            .field("auth_server_metadata_url", &self.auth_server_metadata_url)
            .finish()
    }
}

impl McpOAuthSettings {
    /// Resolve the `oauth` block of an HTTP server config (upstream
    /// `McpServerConnection.oauthSettings`, runtime.ts:238).
    pub fn from_config(config: &McpHttpServerConfig, server_name: &str) -> OAuthResult<Self> {
        let Some(oauth) = &config.oauth else {
            return Ok(Self::default());
        };
        let client_secret = match oauth.client_secret.as_deref() {
            None => None,
            Some(value) => Some(
                crate::ai::providers::config_value::resolve_config_value(value, None).ok_or_else(|| {
                    fatal(format!(
                        "MCP server \"{server_name}\" oauth.clientSecret \"{value}\" does not resolve (missing environment variable or failed command)"
                    ))
                })?,
            ),
        };
        Ok(Self {
            client_id: oauth.client_id.clone(),
            client_secret,
            callback_port: oauth.callback_port,
            callback_url: oauth.callback_url.clone(),
            scope: oauth.scope.clone(),
            client_name: oauth.client_name.clone(),
            client_registration: oauth.client_registration,
            auth_server_metadata_url: oauth.auth_server_metadata_url.clone(),
        })
    }

    /// Where the loopback callback server listens and the redirect URI it
    /// serves (upstream `callbackSettings`, oauth.ts:87).
    pub(in crate::mcp) fn callback_settings(&self) -> OAuthResult<CallbackSettings> {
        let raw = self
            .callback_url
            .clone()
            .unwrap_or_else(|| format!("http://{DEFAULT_CALLBACK_HOST}{DEFAULT_CALLBACK_PATH}"));
        let url = reqwest::Url::parse(&raw)
            .map_err(|error| fatal(format!("invalid oauth.callbackUrl \"{raw}\": {error}")))?;
        let address = url
            .host_str()
            .unwrap_or(DEFAULT_CALLBACK_HOST)
            .trim_matches(|ch| ch == '[' || ch == ']')
            .to_string();
        let port = url.port().or(self.callback_port);
        let fixed_redirect_url = if url.port().is_some() {
            // A configured URI with a port is sent exactly as written, since
            // servers compare it as a string.
            Some(raw.clone())
        } else if let Some(port) = self.callback_port {
            let mut fixed = url.clone();
            fixed
                .set_port(Some(port))
                .map_err(|_| fatal(format!("invalid oauth.callbackUrl \"{raw}\"")))?;
            Some(fixed.to_string())
        } else {
            None
        };
        Ok(CallbackSettings {
            // `localhost` is served on 127.0.0.1; browsers fall back to it.
            host: if address == "localhost" {
                DEFAULT_CALLBACK_HOST.to_string()
            } else {
                address.clone()
            },
            redirect_host: address,
            port,
            path: url.path().to_string(),
            fixed_redirect_url,
        })
    }
}

/// Where the loopback callback server listens and the redirect URI it serves.
pub(in crate::mcp) struct CallbackSettings {
    pub(in crate::mcp) host: String,
    pub(in crate::mcp) redirect_host: String,
    pub(in crate::mcp) port: Option<u16>,
    pub(in crate::mcp) path: String,
    pub(in crate::mcp) fixed_redirect_url: Option<String>,
}

/// The interactive part of a sign-in (upstream `McpSignInPrompt`,
/// oauth.ts:376).
pub trait McpSignInPrompt: Send + Sync {
    /// Show the authorization URL to the user and open it in a browser.
    fn show_authorization_url(&self, url: &str);

    /// Ask for the redirect URL from the browser address bar, for when the
    /// browser cannot reach the loopback callback. `None` cancels the
    /// sign-in; an implementation without a terminal should never resolve
    /// (the callback or the timeout finishes the sign-in instead).
    fn prompt_for_redirect_url(&self) -> PromptFuture<'_>;
}

/// The boxed future returned by [`McpSignInPrompt::prompt_for_redirect_url`].
pub type PromptFuture<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

// ---------------------------------------------------------------------------
// The credential store (upstream extensions/mcp/oauth.ts:114-224)
// ---------------------------------------------------------------------------

/// The stored states: `mcp-auth.json` is one object keyed by server.
pub(in crate::mcp) type StoredStates = BTreeMap<String, McpOAuthState>;

/// `<agent-dir>/mcp-auth.json` (upstream `McpOAuthCredentialStore`).
#[derive(Debug, Clone)]
pub struct McpOAuthCredentialStore {
    pub(in crate::mcp) auth_path: PathBuf,
}

impl McpOAuthCredentialStore {
    /// Open the store at `auth_path`.
    pub fn new(auth_path: PathBuf) -> Self {
        Self { auth_path }
    }

    /// The default store path `<agent-dir>/mcp-auth.json`.
    pub fn default_path() -> PathBuf {
        crate::coding_agent::context::agent_dir().join("mcp-auth.json")
    }

    /// Open the default store.
    pub fn default_store() -> Self {
        Self::new(Self::default_path())
    }

    /// The backing file path.
    pub fn path(&self) -> &Path {
        &self.auth_path
    }

    /// The per-server view of this store (upstream `forServer`).
    pub fn for_server(&self, name: &str, server_url: &str) -> McpOAuthServerStore {
        let legacy_key = reqwest::Url::parse(server_url)
            .map(|url| url.to_string())
            .unwrap_or_else(|_| server_url.to_string());
        McpOAuthServerStore {
            auth_path: self.auth_path.clone(),
            key: format!("{}|{}", mcp_namespace(name), legacy_key),
            legacy_key,
            server_url: reqwest::Url::parse(server_url)
                .map(|url| url.to_string())
                .unwrap_or_else(|_| server_url.to_string()),
        }
    }
}

/// One server's credentials inside an [`McpOAuthCredentialStore`].
#[derive(Debug, Clone)]
pub struct McpOAuthServerStore {
    pub(in crate::mcp) auth_path: PathBuf,
    /// `<mcp namespace>|<url>`.
    pub(in crate::mcp) key: String,
    /// `<url>`, written by older versions (upstream `legacyKey`).
    pub(in crate::mcp) legacy_key: String,
    /// The normalized server URL this state belongs to.
    pub(in crate::mcp) server_url: String,
}

impl McpOAuthServerStore {
    /// The store's file path (for diagnostics).
    pub fn path(&self) -> &Path {
        &self.auth_path
    }

    /// Load this server's state; another server's stored state is ignored so
    /// credentials never leak across servers (upstream `own`,
    /// provider.ts:164).
    pub async fn load(&self) -> OAuthResult<Option<McpOAuthState>> {
        let _lock = acquire_lock(
            &lock_path(&self.auth_path),
            STORE_LOCK_WAIT,
            STORE_LOCK_STALE,
        )
        .await?;
        let mut states = read_states(&self.auth_path)?;
        // The first server to load legacy state takes it over (upstream
        // oauth.ts:154-162).
        if !states.contains_key(&self.key) {
            if let Some(legacy) = states.remove(&self.legacy_key) {
                if legacy.server_url == self.server_url {
                    states.insert(self.key.clone(), legacy);
                    write_states(&self.auth_path, &states)?;
                }
            }
        }
        Ok(states
            .get(&self.key)
            .filter(|state| state.server_url == self.server_url)
            .cloned())
    }

    /// Replace this server's state.
    pub async fn save(&self, state: &McpOAuthState) -> OAuthResult<()> {
        let state = state.clone();
        self.update(move |stored| *stored = state).await
    }

    /// Serialized read-modify-write of this server's state.
    pub async fn update<F>(&self, f: F) -> OAuthResult<()>
    where
        F: FnOnce(&mut McpOAuthState) + Send,
    {
        let _lock = acquire_lock(
            &lock_path(&self.auth_path),
            STORE_LOCK_WAIT,
            STORE_LOCK_STALE,
        )
        .await?;
        let mut states = read_states(&self.auth_path)?;
        let mut state = states
            .remove(&self.key)
            .or_else(|| states.remove(&self.legacy_key))
            .filter(|state| state.server_url == self.server_url)
            .unwrap_or_default();
        state.server_url = self.server_url.clone();
        f(&mut state);
        states.insert(self.key.clone(), state);
        write_states(&self.auth_path, &states)
    }

    /// Remove this server's credentials; returns whether any were stored
    /// (upstream `remove`, oauth.ts:206).
    pub async fn remove(&self) -> OAuthResult<bool> {
        let _lock = acquire_lock(
            &lock_path(&self.auth_path),
            STORE_LOCK_WAIT,
            STORE_LOCK_STALE,
        )
        .await?;
        let mut states = read_states(&self.auth_path)?;
        let stored = if states.contains_key(&self.key) {
            Some(self.key.clone())
        } else if states.contains_key(&self.legacy_key) {
            Some(self.legacy_key.clone())
        } else {
            None
        };
        match stored {
            Some(key) => {
                states.remove(&key);
                write_states(&self.auth_path, &states)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The stored tokens, if any (upstream `tokens`, oauth.ts:199).
    pub async fn tokens(&self) -> Option<OAuthTokens> {
        self.load()
            .await
            .ok()
            .flatten()
            .and_then(|state| state.tokens)
    }

    /// Run `f` while no other process refreshes this server's tokens
    /// (upstream `withRefreshLock`, oauth.ts:175).
    pub(in crate::mcp) async fn with_refresh_lock<T>(
        &self,
        f: impl Future<Output = OAuthResult<T>>,
    ) -> OAuthResult<T> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.key.as_bytes());
        let hash: String = digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let lock_dir = self
            .auth_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let lock = lock_dir.join(format!("mcp-auth-refresh-{hash}"));
        let _guard = acquire_lock(&lock, REFRESH_LOCK_WAIT, REFRESH_LOCK_STALE).await?;
        f.await
    }
}

pub(in crate::mcp) fn lock_path(auth_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.lock", auth_path.display()))
}

pub(in crate::mcp) fn sign_in_lock_path(store: &McpOAuthServerStore) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(store.key.as_bytes());
    let hash: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    store
        .auth_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!("mcp-auth-signin-{hash}"))
}

/// Read every server's stored state.
///
/// A missing, empty, or BOM-only file is an empty table (first run). A
/// non-empty file that does not parse is an ERROR, never a silent reset: a
/// truncated/corrupt `mcp-auth.json` must not wipe every server's credentials
/// on the next refresh write.
pub(in crate::mcp) fn read_states(auth_path: &Path) -> OAuthResult<StoredStates> {
    let contents = match std::fs::read_to_string(auth_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StoredStates::new())
        }
        Err(error) => {
            return Err(fatal(format!(
                "failed to read {}: {error}",
                auth_path.display()
            )))
        }
    };
    let trimmed = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    if trimmed.trim().is_empty() {
        return Ok(StoredStates::new());
    }
    serde_json::from_str::<StoredStates>(trimmed)
        .map_err(|error| fatal(format!("failed to parse {}: {error}", auth_path.display())))
}

/// Pretty JSON with a trailing newline (upstream `serializeStates`), written
/// atomically (same-directory temp + fsync + rename, `0600`).
pub(in crate::mcp) fn write_states(auth_path: &Path, states: &StoredStates) -> OAuthResult<()> {
    let contents = serde_json::to_string_pretty(states)
        .map(|json| json + "\n")
        .map_err(|error| fatal(format!("failed to serialize mcp-auth.json: {error}")))?;
    crate::config::settings::write_private_text_atomic(auth_path, &contents)
        .map_err(|error| fatal(error.to_string()))
}

/// RAII release for a cross-process lock directory.
///
/// The directory itself is the ownership token: stale takeover renames the
/// old directory away before creating a replacement at the original path.
/// Therefore a late `Drop` from the old owner cannot remove the new owner's
/// lock, even if both processes overlap during recovery.
pub(in crate::mcp) struct LockGuard {
    pub(in crate::mcp) path: PathBuf,
    pub(in crate::mcp) owner: String,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let marker = self.path.join("owner");
        let owns_lock = std::fs::read_to_string(&marker)
            .ok()
            .is_some_and(|owner| owner == self.owner);
        if owns_lock {
            let _ = std::fs::remove_file(marker);
            let _ = std::fs::remove_dir(&self.path);
        }
    }
}

/// Acquire a lock directory with a bounded retry loop and stale takeover.
///
/// `create_dir` is atomic across processes. Stale takeover first renames the
/// existing entry to a unique sibling; that makes the old pathname available
/// without an unconditional remove/recreate race. The guard owns the renamed
/// directory if it was the old holder, so its eventual drop is harmless.
/// The `owner` marker's contents for the lock directory at `lock_path`.
pub(in crate::mcp) fn read_lock_owner(lock_path: &Path) -> Option<String> {
    std::fs::read_to_string(lock_path.join("owner"))
        .ok()
        .map(|owner| owner.trim().to_owned())
}

/// Whether the lock directory itself is older than the stale window.
fn lock_dir_old_enough(lock_path: &Path, stale: Duration) -> bool {
    std::fs::metadata(lock_path)
        .and_then(|metadata| metadata.modified())
        .map(|modified| modified.elapsed().unwrap_or_default() > stale)
        .unwrap_or(false)
}

/// The owner string currently recorded in `lock_path`, when the lock is old
/// enough to be a takeover candidate AND that owner is provably gone.
///
/// Returns the observed owner instead of a bare `bool` so the caller can
/// re-read and confirm it is unchanged before renaming the directory: an owner
/// string is the identity of the lock, exactly like the token comparison in
/// `LockGuard::drop`.
pub(in crate::mcp) fn stale_lock_owner(lock_path: &Path, stale: Duration) -> Option<String> {
    if !lock_dir_old_enough(lock_path, stale) {
        return None;
    }
    let owner = read_lock_owner(lock_path)?;
    owner_is_reclaimable(&owner).then_some(owner)
}

/// Whether an `owner` marker names a process that may be displaced.
///
/// Same rule as the agent-dir stores: a provably dead pid, or no readable pid at
/// all (a legacy/partial marker) with age as the only signal. A marker naming
/// THIS process is never stale — it may be a second thread here.
pub(in crate::mcp) fn owner_is_reclaimable(owner: &str) -> bool {
    match crate::config::settings::lock_liveness::lock_owner_pid(owner) {
        Some(pid) if pid == std::process::id() => false,
        Some(pid) => !crate::process_probe::process_is_alive(pid),
        None => true,
    }
}

/// Test seam: the owner decision, without a lock directory or a clock.
#[doc(hidden)]
pub fn owner_is_reclaimable_for_test(owner: &str) -> bool {
    owner_is_reclaimable(owner)
}

/// Test seam: one full takeover attempt against an explicit stale window.
///
/// Returns `(observed_owner_is_stale, second_read_matched)` — the two facts the
/// re-read guard exists to separate. A zero window lets a test exercise the
/// takeover path on a lock it just created, without fake mtimes (Windows will
/// not open a directory for `set_times`).
#[doc(hidden)]
pub fn stale_lock_owner_for_test(lock_path: &Path, stale: Duration) -> Option<String> {
    stale_lock_owner(lock_path, stale)
}

/// Test seam: one acquire attempt against explicit wait/stale windows.
///
/// The returned guard is dropped here; `true` means the lock was acquired and
/// released, `false` means the wait elapsed while another owner held it.
#[doc(hidden)]
pub async fn acquire_lock_for_test(lock_path: &Path, wait: Duration, stale: Duration) -> bool {
    acquire_lock(lock_path, wait, stale).await.is_ok()
}

pub(in crate::mcp) async fn acquire_lock(
    lock_path: &Path,
    wait: Duration,
    stale: Duration,
) -> OAuthResult<LockGuard> {
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| fatal(error.to_string()))?;
        }
    }
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::create_dir(lock_path) {
            Ok(()) => {
                let owner = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
                let marker = lock_path.join("owner");
                if let Err(error) = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                    .and_then(|mut file| {
                        use std::io::Write;
                        file.write_all(owner.as_bytes())
                    })
                {
                    let _ = std::fs::remove_dir(lock_path);
                    return Err(fatal(format!("failed to initialize lock: {error}")));
                }
                return Ok(LockGuard {
                    path: lock_path.to_path_buf(),
                    owner,
                });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                // Two conditions, not one: the lock must be old AND its recorded
                // owner must be provably gone. Age alone let a second process
                // tombstone a healthy lock while the first refresh was still in
                // flight — which is why `REFRESH_LOCK_STALE` had to be stretched
                // past the HTTP timeout instead of being correct. The owner
                // marker already carries the pid (`"{pid}-{uuid}"`).
                //
                // A marker-less stale directory is an interrupted initializer
                // (crash between `create_dir` and the marker write) or a guard
                // that removed the marker but failed to remove the directory.
                // Without this branch `stale_lock_owner` can never reclaim it,
                // so every later acquire waits the full deadline and reports
                // `RefreshLockBusy` forever. `remove_dir` only succeeds on an
                // empty directory, so a peer that publishes its marker between
                // our read and the removal wins (the removal fails and the
                // normal owner path handles it).
                if lock_dir_old_enough(lock_path, stale)
                    && read_lock_owner(lock_path).is_none()
                    && std::fs::remove_dir(lock_path).is_ok()
                {
                    continue;
                }
                if let Some(observed_owner) = stale_lock_owner(lock_path, stale) {
                    let parent = lock_path.parent().unwrap_or_else(|| Path::new("."));
                    let name = lock_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("mcp-lock");
                    let tombstone = parent.join(format!(
                        ".{name}.stale-{}-{}",
                        std::process::id(),
                        uuid::Uuid::new_v4().simple()
                    ));
                    // Rename, rather than remove, so a late drop from the
                    // previous owner cannot delete a newly-created lock. The
                    // owner is re-read first: if a peer reclaimed this lock and
                    // published its own between the decision and the rename, the
                    // rename would move THAT lock into our tombstone.
                    let replaced =
                        read_lock_owner(lock_path).as_deref() != Some(observed_owner.as_str());
                    if !replaced && std::fs::rename(lock_path, &tombstone).is_ok() {
                        if std::fs::metadata(&tombstone).is_ok_and(|metadata| metadata.is_dir()) {
                            let _ = std::fs::remove_dir_all(&tombstone);
                        } else {
                            let _ = std::fs::remove_file(&tombstone);
                        }
                        continue;
                    }
                }
                if Instant::now() >= deadline {
                    return Err(McpOAuthError::RefreshLockBusy);
                }
                tokio::time::sleep(LOCK_RETRY_DELAY).await;
            }
            Err(error) => return Err(fatal(error.to_string())),
        }
    }
}
