use super::*;

/// Connection retry delays for HTTP servers that failed transiently
/// (upstream `CONNECT_RETRY_DELAYS_MS`); stdio servers get one attempt.
pub const CONNECT_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];

/// Characters of a stdio server's stderr kept for a connect-failure message
/// (upstream `STDERR_TAIL_CHARS`, runtime.ts:49).
pub(in crate::mcp) const STDERR_TAIL_CHARS: usize = 2_000;

/// How long an automatic OAuth scope step-up waits for the browser flow.
///
/// Only reached when a server answered `insufficient_scope`: a refresh can
/// never widen a grant, so the alternative is failing the call. Matches the
/// CLI login default (`pir mcp login --timeout 300`); the caller's abort
/// signal cancels the wait.
pub(in crate::mcp) const STEP_UP_TIMEOUT: Duration = Duration::from_secs(300);

/// The headless prompt of an automatic scope step-up (see
/// [`ServerConnection::step_up_oauth_token`]): the authorization URL goes to
/// the server's MCP log and the system browser, and the loopback callback (or
/// the step-up deadline) finishes the flow. A session has no terminal to paste
/// a redirect URL into, so the paste prompt never resolves — the same contract
/// as the CLI's non-interactive prompt.
pub(in crate::mcp) struct StepUpSignInPrompt {
    pub(in crate::mcp) log: Arc<McpLog>,
    pub(in crate::mcp) server: String,
}

impl crate::mcp::oauth::McpSignInPrompt for StepUpSignInPrompt {
    fn show_authorization_url(&self, url: &str) {
        self.log
            .write_event(&self.server, &format!("authorize at {url}"));
        crate::ai::auth::oauth::open_browser(url);
    }

    fn prompt_for_redirect_url(&self) -> crate::mcp::oauth::PromptFuture<'_> {
        Box::pin(std::future::pending())
    }
}

/// The OAuth challenge carried by an authorization-required failure, when the
/// server sent a `WWW-Authenticate` header.
///
/// rmcp renders that header verbatim inside its transport error
/// (`authorization required: Bearer ...`, `insufficient scope: Bearer ...`) and
/// [`http::map_service_error`] keeps the flattened message, so the header is
/// recovered from the typed error's text and parsed with the shared
/// [`crate::mcp::oauth::parse_www_authenticate`]. `None` for a challenge that
/// carries nothing actionable.
pub fn authorization_challenge(error: &McpError) -> Option<crate::mcp::oauth::OAuthChallenge> {
    let text = match error {
        McpError::Http { body, .. } => body.as_str(),
        McpError::Transport(message) => message.as_str(),
        _ => return None,
    };
    // ASCII-lowercasing preserves byte offsets, so the index found here is
    // valid in the original text (a Unicode lowercase could change lengths).
    let lowered = text.to_ascii_lowercase();
    let start = ["bearer ", "dpop "]
        .iter()
        .filter_map(|scheme| lowered.find(scheme))
        .min()?;
    let challenge = crate::mcp::oauth::parse_www_authenticate(Some(&text[start..]));
    (challenge != crate::mcp::oauth::OAuthChallenge::default()).then_some(challenge)
}

/// Whether an authorization failure asks for MORE SCOPE rather than for a
/// fresh token: the `insufficient_scope` error code, or a 403 whose challenge
/// names the scopes it wants. A plain 401/expired-token challenge is not one
/// (a refresh may fix it).
pub fn is_scope_challenge(error: &McpError, challenge: &crate::mcp::oauth::OAuthChallenge) -> bool {
    challenge.error.as_deref() == Some("insufficient_scope")
        || (challenge.scope.is_some() && matches!(error, McpError::Http { status: 403, .. }))
}

/// The last `max` characters of `text` (upstream `slice(-N)` on a JS string).
pub(in crate::mcp) fn stderr_tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    text.chars().skip(count - max).collect()
}

/// Whether two agent directories name the same place.
///
/// Path equality alone misses the same directory spelled differently (a
/// trailing separator, a relative vs absolute form, a symlinked temp root), so
/// the comparison falls back to canonicalization when the plain forms differ.
/// Only used to decide whether a caller's request diverges from the manager's
/// root; a canonicalization failure (a directory that does not exist yet)
/// keeps the paths distinct, which only produces a diagnostic. Also used by the
/// `mcp` builtin to report a live `PIR_AGENT_DIR` that moved away from its
/// resolved root.
pub(crate) fn same_dir(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// How long a failed lazy discovery is not retried.
///
/// The tool-call wait path ([`McpManager::ensure_server_ready`]) caches a
/// failed server for this window and returns the recorded error immediately:
/// an unreachable server pays its connect timeout once, not once per tool
/// call. The window is bounded, so a server that recovers without a config
/// change is retried once it expires; [`McpManager::disconnect`] (config
/// change / reconnect) clears it immediately, and every explicit discovery
/// ([`McpManager::discover_server`], `pir mcp check`) bypasses it.
pub const READINESS_FAILURE_BACKOFF: Duration = Duration::from_secs(30);

/// Default aggregate budget of the SESSION-START discovery (upstream
/// `DEFAULT_STARTUP_WAIT_MS`, `extensions/mcp/index.ts:93`): the first prompt
/// waits at most this long for its servers and then continues, with the ones
/// that are still connecting reported as pending. Their tools become
/// available once they connect (the session's lazy wait path keeps
/// discovering them), so the cap bounds the first prompt without disabling
/// MCP.
pub const DEFAULT_STARTUP_DISCOVERY_BUDGET: Duration = Duration::from_millis(10_000);

/// Maximum characters of a diagnostic reason (see [`bounded_reason`]).
pub(in crate::mcp) const MAX_REASON_CHARS: usize = 200;

/// One-line, length-bounded reason text for diagnostics.
///
/// A diagnostic names the server and the failure; it must not dump a whole
/// server config, a multi-line stderr tail, or a long HTTP body into the UI or
/// the model-visible status. Later lines are dropped (the first line of a
/// connect error carries the cause) and the result is capped at 200 chars.
pub fn bounded_reason(text: &str) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= MAX_REASON_CHARS {
        return first.to_owned();
    }
    let mut bounded: String = first.chars().take(MAX_REASON_CHARS).collect();
    bounded.push('…');
    bounded
}

/// One server problem from a bounded startup discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupDiscoveryProblem {
    /// The server the problem belongs to.
    pub server: String,
    /// The bounded reason (see [`bounded_reason`]).
    pub message: String,
    /// Where the server was configured (`mcp.json` path or the registering
    /// extension), when the registry knows it. The startup warning prints it so
    /// "command not found" names the file to fix.
    pub source: Option<String>,
    /// Whether this problem came from the bounded negative cache
    /// (`mcp-fail-cache.json`): the connect was skipped on this start because
    /// the same config failed recently.
    pub cached: bool,
}

impl StartupDiscoveryProblem {
    /// One `[ext]` diagnostic line for the startup warning.
    ///
    /// Shape: `MCP server "x" failed to start: <reason>` with the config path
    /// appended, and a `(cached)` marker for a remembered failure. The reason
    /// is already bounded by [`bounded_reason`]; the source path is a single
    /// line by construction (a filesystem path).
    pub fn diagnostic_line(&self) -> String {
        let mut line = format!(
            "[ext] MCP server \"{}\" failed to start{}: {}",
            self.server,
            if self.cached { " (cached)" } else { "" },
            self.message
        );
        if let Some(source) = self.source.as_deref().filter(|source| !source.is_empty()) {
            line.push_str(&format!(" (config: {source})"));
        }
        line
    }
}

/// The bounded startup reason for a failed server, preferring the connection
/// state's richer message (it carries the stderr tail and the exit status)
/// over the bare [`McpError`] text.
///
/// `detail` is `ConnectionState::error()`'s message, which the connection
/// builds as `MCP server "<name>" failed to connect: <cause>`; the startup
/// warning already names the server, so that prefix is stripped. Everything
/// after the first line (a stderr tail) stays out of the one-line warning and
/// is available through `/mcp` and `mcp.log`.
pub(in crate::mcp) fn startup_failure_reason(
    server: &str,
    detail: Option<&str>,
    fallback: &str,
) -> String {
    let text = detail.unwrap_or(fallback);
    let prefix = format!("MCP server \"{server}\" failed to connect: ");
    let reason = text.strip_prefix(&prefix).unwrap_or(text);
    bounded_reason(reason)
}

/// Outcome of [`McpManager::discover_all_bounded`].
#[derive(Debug, Clone, Default)]
pub struct StartupDiscoveryReport {
    /// The discovered snapshot the batch published (the unbounded
    /// [`McpManager::discover_all`] returns this value alone).
    pub snapshot: BTreeMap<String, Vec<DiscoveredTool>>,
    /// Servers whose connect or `tools/list` FAILED inside the budget. Each
    /// keeps its `ConnectionState::Failed` record, its bounded reason is
    /// logged, and its previous snapshot entry is released like an unbounded
    /// [`McpManager::discover_all`] failure would.
    pub failed: Vec<StartupDiscoveryProblem>,
    /// Servers skipped because the aggregate budget elapsed while they were
    /// still connecting. Their previous snapshot entry (if any) is kept:
    /// nothing is known to have changed, and the connection attempt was
    /// cancelled, not failed — a later `ensure_server_ready` / tool-call wait
    /// retries it.
    pub pending: Vec<String>,
    /// Total time the batch spent (diagnostics).
    pub elapsed_ms: u64,
}

impl StartupDiscoveryReport {
    /// Whether every server was discovered within the budget.
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty() && self.pending.is_empty()
    }
}

/// Per-server lazy-discovery readiness, the state behind the tool-call wait
/// cache.
///
/// The cache key is `(live client instance, tools/list_changed generation)`:
/// `Ready` is valid only while the connection still carries the client the
/// discovery listed (`McpClient::instance_id`) and no `tools/list_changed`
/// arrived since (`DiscoveryInvalidation::tools_generation`). Both are
/// atomics, so the hot-path check is lock-free apart from one short read lock
/// on the invalidation handle and performs no JSON work.
///
/// Transitions:
/// - `Idle -> Discovering` — a lazy or explicit discovery starts;
/// - `Discovering -> Ready` — connect + `tools/list` succeeded; the client
///   instance and generation are recorded;
/// - `Discovering -> Failed` — connect/list failed; the error is cached for
///   [`READINESS_FAILURE_BACKOFF`];
/// - `Discovering -> Stale` — the discovery future was cancelled;
/// - `Ready -> Stale` — `tools/list_changed` arrived, or the client was
///   replaced/dropped (reconnect);
/// - `Ready/Stale/Failed -> Idle` — the connection is disconnected or shut
///   down, which also clears the failure backoff;
/// - `Failed -> Idle` — the backoff elapsed (checked lazily);
/// - `Stale -> Discovering` — the next call re-lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerReadiness {
    /// No discovery yet (or the connection was reset).
    Idle,
    /// A connect and/or `tools/list` is in flight.
    Discovering,
    /// Connected, tools listed, no invalidation since.
    Ready,
    /// Listed once, but a `tools/list_changed` (or reconnect) invalidated it.
    Stale,
    /// The last discovery failed; retries wait for the failure backoff.
    Failed,
}

impl ServerReadiness {
    pub(in crate::mcp) fn code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Discovering => 1,
            Self::Ready => 2,
            Self::Stale => 3,
            Self::Failed => 4,
        }
    }

    pub(in crate::mcp) fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Discovering,
            2 => Self::Ready,
            3 => Self::Stale,
            4 => Self::Failed,
            _ => Self::Idle,
        }
    }
}

/// The cached failure of one server's last discovery.
pub(in crate::mcp) struct ReadinessFailure {
    pub(in crate::mcp) error: McpError,
    pub(in crate::mcp) retry_after: Instant,
}

/// Model-facing text cap of an MCP result (upstream `MCP_OUTPUT_MAX_BYTES`).
pub const MCP_OUTPUT_MAX_BYTES: usize = 20 * 1024;

/// One tool discovered from a server's `tools/list`.
#[derive(Debug, Clone)]
pub struct DiscoveredTool {
    pub server: String,
    pub tool: McpTool,
    /// The resolved exposure for this tool.
    pub exposure: crate::config::mcp::McpExposure,
}

/// Connection lifecycle states (upstream `ServerState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Not started yet (lazy).
    Idle,
    Connecting,
    Connected,
    /// The connection dropped; the next call reconnects.
    Disconnected {
        error: Option<String>,
    },
    /// The last connect failed.
    Failed {
        error: String,
    },
    /// The last connect was answered with an OAuth challenge no stored
    /// credential satisfies: the user must sign in (upstream
    /// `RuntimeServerState`'s `"needs-auth"`, runtime.ts:326 `markNeedsAuth`,
    /// reached from `connectFailed`, runtime.ts:437-446). Distinct from
    /// [`ConnectionState::Failed`] because the remedy is a sign-in, not a
    /// retry — the manager used to record the sign-in text as a `Failed`
    /// error and lose the distinction.
    NeedsAuth {
        /// The sign-in instruction (upstream `needsSignIn`'s message, the
        /// `LoginRequired` text).
        message: String,
    },
    /// Shut down.
    Closed,
}

impl ConnectionState {
    /// Whether the connection is live right now.
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }

    /// The error text the state carries, when it carries one (upstream
    /// `McpServerConnection.error`). `None` for `Idle`, `Connecting`,
    /// `Connected` and `Closed`, and for a `Disconnected` without a cause.
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Disconnected { error } => error.as_deref(),
            Self::Failed { error } => Some(error.as_str()),
            Self::NeedsAuth { message } => Some(message.as_str()),
            Self::Idle | Self::Connecting | Self::Connected | Self::Closed => None,
        }
    }
}

/// One configured server's live connection.
pub(in crate::mcp) struct ServerConnection {
    /// The server's registry name: the key [`Self::set_state`] writes the
    /// synchronous state mirror under.
    pub(in crate::mcp) name: String,
    pub(in crate::mcp) entry: tokio::sync::RwLock<McpServerEntry>,
    pub(in crate::mcp) client: tokio::sync::Mutex<Option<Arc<McpClient>>>,
    /// Single-flight connect coordination. `connecting` is the token exactly
    /// one caller holds while it performs the connect (the slot mutex is
    /// released for the whole retry/backoff run); `settled` is bumped when a
    /// connect or a close ends, waking the callers that waited instead of
    /// blocking on the slot mutex. The token is cleared by a drop guard, so a
    /// cancelled connect cannot leave the server stuck behind a stale flag.
    pub(in crate::mcp) connecting: AtomicBool,
    pub(in crate::mcp) settled: tokio::sync::watch::Sender<u64>,
    /// Serializes lazy/explicit tool-list discoveries for this server: one
    /// caller connects and lists, concurrent tool calls wait for that flight
    /// instead of issuing their own `tools/list`.
    pub(in crate::mcp) discovery: tokio::sync::Mutex<()>,
    /// The instance id of the live client (`McpClient::instance_id`; 0 while
    /// no client is installed). A readiness record from an older client is
    /// stale by construction (reconnect invalidation).
    pub(in crate::mcp) client_instance: AtomicU64,
    /// [`ServerReadiness`] as a `u8` (see [`ServerReadiness::code`]).
    pub(in crate::mcp) readiness: AtomicU8,
    /// The `tools/list_changed` generation the last successful discovery
    /// listed under.
    pub(in crate::mcp) ready_generation: AtomicU64,
    /// The client instance id the last successful discovery ran on.
    pub(in crate::mcp) ready_client_instance: AtomicU64,
    /// The invalidation signal of the listed client (the generation source of
    /// the readiness cache key).
    pub(in crate::mcp) ready_invalidation: RwLock<Option<Arc<DiscoveryInvalidation>>>,
    /// The last failed discovery and its backoff deadline.
    pub(in crate::mcp) readiness_failure: RwLock<Option<ReadinessFailure>>,
    /// Set while a client taken out of `client` is being closed: callers must
    /// not start the next connect over the still-closing session. Cleared by
    /// a drop guard (a cancelled close cannot leave callers waiting forever).
    pub(in crate::mcp) closing: AtomicBool,
    pub(in crate::mcp) state: RwLock<ConnectionState>,
    /// Set when the connection leaves the manager's map (or is shut down):
    /// the object is then out of every manager path's reach, so it must never
    /// open another transport — a call already holding its `Arc` would
    /// otherwise reconnect through its own stale `entry` (the replaced or
    /// removed entry's config), and `McpManager::shutdown` could never stop
    /// that child, which would outlive the session.
    ///
    /// Ordering requirement (see [`McpManager::disconnect`]): the flag is set
    /// while the `connections` map lock is still held in the critical section
    /// that removes the entry, so no observer can get a fresh connection for
    /// the name before this object has stopped being reconnectable. It is
    /// never cleared: a detached object is dropped, never re-mapped (the next
    /// use builds a NEW connection from the registry's current entry).
    pub(in crate::mcp) detached: AtomicBool,
    pub(in crate::mcp) cwd: PathBuf,
    pub(in crate::mcp) log: Arc<McpLog>,
    /// The manager's agent directory at construction: the OAuth stores live
    /// next to it, and `auth: { provider }` reads that directory's
    /// `auth.json` for the provider token (the same root as every other
    /// credential this connection uses).
    pub(in crate::mcp) agent_dir: PathBuf,
    /// The MCP OAuth credential store (`<agentDir>/mcp-auth.json`).
    pub(in crate::mcp) oauth: crate::mcp::oauth::McpOAuthCredentialStore,
    /// The bearer token the live connection carries — the stored OAuth access
    /// token or the `auth.provider` token — for the 401 stale-check and the
    /// provider re-read (upstream transport `lastToken` / runtime `authProvider`).
    pub(in crate::mcp) last_auth_token: std::sync::Mutex<Option<String>>,
    /// Stderr tail of the last stdio connect attempt (upstream
    /// `stderrTail`): a failed handshake appends it to the error message, then
    /// clears it so a later success does not report stale diagnostics.
    pub(in crate::mcp) stderr_tail: std::sync::Mutex<Option<String>>,
    /// The manager's [`McpManager::shutting_down`] flag: set when the teardown
    /// begins, so a detached-but-still-referenced connection cannot spawn a
    /// child after `shutdown` returned. Checked at [`ServerConnection::get_client`]
    /// entry and again before every connect attempt installs a client.
    pub(in crate::mcp) shutting_down: Arc<AtomicBool>,
    /// The manager's [`McpManager::states_mirror`]: [`Self::set_state`] writes
    /// the new state there so the synchronous `mcp_servers` prompt section
    /// reads the same value without taking the async connections lock.
    pub(in crate::mcp) mirror: Arc<RwLock<BTreeMap<String, ConnectionState>>>,
    /// The manager's [`McpManager::shutdown_epoch`]: read when a connect
    /// attempt starts, re-checked when its client is installed.
    pub(in crate::mcp) shutdown_epoch: Arc<AtomicU64>,
}

#[cfg(test)]
mod startup_reason_tests {
    use super::*;

    /// The startup warning must surface the connection's rich message (spawn
    /// error, exit status) instead of the bare `McpError` text, and must not
    /// repeat the server name the warning already prints.
    #[test]
    fn startup_failure_reason_prefers_the_connection_detail() {
        let detail = "MCP server \"probe\" failed to connect: MCP transport I/O error: \
                      failed to spawn \"missing-cmd\" (in C:/work): program not found";
        assert_eq!(
            startup_failure_reason("probe", Some(detail), "MCP connection closed"),
            "MCP transport I/O error: failed to spawn \"missing-cmd\" (in C:/work): program not found"
        );
        // A multi-line stderr tail stays out of the one-line warning.
        let with_tail =
            "MCP server \"probe\" failed to connect: MCP connection closed (server exited with code 1)\nstderr line";
        assert_eq!(
            startup_failure_reason("probe", Some(with_tail), "MCP connection closed"),
            "MCP connection closed (server exited with code 1)"
        );
    }

    #[test]
    fn startup_failure_reason_falls_back_and_bounds() {
        assert_eq!(
            startup_failure_reason("probe", None, "MCP connection closed"),
            "MCP connection closed"
        );
        let long = "x".repeat(MAX_REASON_CHARS + 50);
        let bounded = startup_failure_reason("probe", None, &long);
        assert_eq!(bounded.chars().count(), MAX_REASON_CHARS + 1);
        assert!(bounded.ends_with('…'));
    }

    /// The warning line names the config file a user has to edit and marks a
    /// remembered failure, while keeping the reason on one line.
    #[test]
    fn diagnostic_line_names_the_config_and_cached_state() {
        let problem = StartupDiscoveryProblem {
            server: "probe".to_owned(),
            message: "failed to spawn \"missing-cmd\": program not found".to_owned(),
            source: Some("C:/proj/.pi/mcp.json".to_owned()),
            cached: true,
        };
        let line = problem.diagnostic_line();
        assert_eq!(
            line,
            "[ext] MCP server \"probe\" failed to start (cached): failed to spawn \
             \"missing-cmd\": program not found (config: C:/proj/.pi/mcp.json)"
        );
        assert!(!line.contains('\n'));
    }
}
