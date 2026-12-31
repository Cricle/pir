use super::*;

/// The paths derived from one resolved agent directory.
///
/// Held behind [`McpManager::root`] and replaced as ONE value by
/// [`McpManager::re_root`]: config discovery, the log and the OAuth
/// credential store cannot move independently.
#[derive(Clone)]
struct ManagerRoot {
    /// The resolved agent directory, empty for a manager built without one
    /// ([`McpManager::without_log`]).
    agent_dir: PathBuf,
    log: Arc<McpLog>,
    oauth: crate::mcp::oauth::McpOAuthCredentialStore,
}

/// Registry + connections + discovered tools.
pub struct McpManager {
    pub(in crate::mcp) registry: Arc<McpServerRegistry>,
    pub(in crate::mcp) connections: tokio::sync::Mutex<BTreeMap<String, Arc<ServerConnection>>>,
    pub(in crate::mcp) discovered: RwLock<BTreeMap<String, Vec<DiscoveredTool>>>,
    /// Set when the discovered tools changed in anything the plugin registry
    /// re-registration consumes (the per-server entry's tool names, their
    /// order, or the per-tool definitions: description/title, input schema,
    /// output schema, exposure) and the registry needs a rebuild; consumed
    /// (cleared) by the host seam.
    pub(in crate::mcp) tools_dirty: AtomicBool,
    pub(in crate::mcp) cwd: PathBuf,
    /// The one configured agent directory every derived path shares: the
    /// global `mcp.json` source (see [`McpManager::load_config_files`]), the
    /// log next to it, and the OAuth credential store next to that. It also
    /// feeds status messages ("Add them to <agentDir>/mcp.json or
    /// .pi/mcp.json"). Empty for a manager built without one
    /// ([`McpManager::without_log`]).
    ///
    /// Resolved by the caller at construction and never re-read from the
    /// environment; a changed directory is adopted as one unit by
    /// [`McpManager::re_root`]. See the module docs ("One root per manager")
    /// for the runtime-change policy.
    pub(in crate::mcp) root: RwLock<ManagerRoot>,
    /// The parse/validation problems of the last config load (upstream
    /// `configErrors`, index.ts:284/1116). Written by
    /// [`McpManager::load_config_files`] and by the plugin's config pass via
    /// [`McpManager::set_config_errors`]; read by [`McpManager::status_snapshot`].
    pub(in crate::mcp) config_errors: RwLock<Vec<String>>,
    /// Set for the whole [`McpManager::shutdown`] teardown (before the
    /// connection map is drained, cleared once every drained connection is
    /// closed): no path may open a transport while the teardown runs.
    ///
    /// Without it, a `connection()` blocked on the connections-map lock across
    /// the drain builds a NEW connection object — not in the drained map, so
    /// the teardown can never close its child — and spawns a child after
    /// `shutdown` returned. Checked in [`McpManager::connection`] (before and
    /// again under the map lock), and in [`ServerConnection::get_client`]
    /// before each connect attempt, through the shared `Arc`.
    ///
    /// Cleared at the end rather than kept forever: `/reload` calls
    /// [`McpManager::re_root`], which runs this teardown and then reuses the
    /// same manager, so a permanent flag would disable MCP for the rest of the
    /// session. A use that starts after the teardown returned is a legitimate
    /// fresh start — it builds a connection the NEXT teardown reaches.
    ///
    /// The flag alone closes the *entry* window (a caller that checks it before
    /// the drain sees `true`). The *in-flight* window — a connect already past
    /// its checks when the teardown starts, whose `install` lands after the
    /// drain — is closed by [`Self::shutdown_epoch`]: `shutdown` bumps it, and
    /// the install refuses a client whose connect began under an older epoch
    /// and closes it, so the child never outlives the teardown.
    pub(in crate::mcp) shutting_down: Arc<AtomicBool>,
    /// The manager's synchronous state mirror (`name` -> last
    /// [`ConnectionState`] published by [`ServerConnection::set_state`]).
    ///
    /// The tokio-mutex connections map can only be read from a future; the
    /// system prompt's `mcp_servers` section is built from synchronous code
    /// (session build/reload, print's per-prompt cache) and must not do IO or
    /// block a prompt. Every `set_state` writes this mirror under a std
    /// `RwLock`, so a reader sees the same state the async status surface
    /// would — one prompt behind at worst when a transition lands mid-prompt.
    pub(in crate::mcp) states_mirror: Arc<RwLock<BTreeMap<String, ConnectionState>>>,
    /// Bumped by every [`McpManager::shutdown`], read when a connect attempt
    /// starts: an install whose epoch is stale (the teardown began while the
    /// transport was opening) is refused and the fresh client is closed.
    pub(in crate::mcp) shutdown_epoch: Arc<AtomicU64>,
    /// The background continuations of a bounded STARTUP discovery
    /// ([`McpManager::discover_all_bounded`]): one task per server that was
    /// still connecting when the aggregate budget elapsed. Aborted by
    /// [`McpManager::shutdown`] before the connection drain (aborting drops
    /// the task's future, which owns any transport it opened) and pruned of
    /// finished entries on every new batch, so the list cannot grow across a
    /// session.
    pub(in crate::mcp) background_discovery: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl McpManager {
    /// Build a manager rooted at `cwd` with the log at `<agentDir>/mcp.log`.
    ///
    /// `agent_dir` is resolved ONCE, by the caller: it roots the log, the
    /// OAuth credential store (`<agentDir>/mcp-auth.json`) and the global
    /// `mcp.json` discovery until [`Self::re_root`] replaces all three
    /// together. Callers that want the process's current agent directory
    /// resolve it once (`crate::coding_agent::context::agent_dir()`) and pass
    /// it in; the manager itself never re-reads the environment (see the
    /// module docs, "One root per manager").
    pub fn new(agent_dir: &Path, cwd: &Path) -> Arc<Self> {
        Self::build(
            Arc::new(McpLog::new(agent_dir.join("mcp.log"))),
            crate::mcp::oauth::McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json")),
            cwd,
            agent_dir,
        )
    }

    /// Build a manager with an explicit log path (the OAuth store and the
    /// global `mcp.json` root live next to it, like the log lives next to the
    /// agent dir it is given).
    pub fn with_log(log_path: PathBuf, cwd: &Path) -> Arc<Self> {
        let parent = log_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let auth_path = log_path
            .parent()
            .map(|dir| dir.join("mcp-auth.json"))
            .unwrap_or_else(crate::mcp::oauth::McpOAuthCredentialStore::default_path);
        Self::build(
            Arc::new(McpLog::new(log_path)),
            crate::mcp::oauth::McpOAuthCredentialStore::new(auth_path),
            cwd,
            &parent,
        )
    }

    /// A manager with a no-op log (tests).
    ///
    /// The OAuth store still points at the default agent dir (a rootless
    /// manager never loads config from it), so a caller that must not name
    /// that directory uses [`Self::without_log_at`].
    pub fn without_log(cwd: &Path) -> Arc<Self> {
        Self::build(
            Arc::new(McpLog::disabled()),
            crate::mcp::oauth::McpOAuthCredentialStore::default_store(),
            cwd,
            Path::new(""),
        )
    }

    /// [`Self::without_log`] with the OAuth credential store rooted at an
    /// EXPLICIT directory.
    ///
    /// The rootless form takes no config root, but its credential store is
    /// still a real file path; resolving it from the process environment makes
    /// a test (or an embedder running several scenarios side by side) name a
    /// directory it does not own. Passing the directory keeps the manager
    /// entirely inside the caller's scratch tree.
    pub fn without_log_at(auth_dir: &Path, cwd: &Path) -> Arc<Self> {
        Self::build(
            Arc::new(McpLog::disabled()),
            crate::mcp::oauth::McpOAuthCredentialStore::new(auth_dir.join("mcp-auth.json")),
            cwd,
            Path::new(""),
        )
    }

    pub(in crate::mcp) fn build(
        log: Arc<McpLog>,
        oauth: crate::mcp::oauth::McpOAuthCredentialStore,
        cwd: &Path,
        agent_dir: &Path,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry: McpServerRegistry::new(),
            connections: tokio::sync::Mutex::new(BTreeMap::new()),
            discovered: RwLock::new(BTreeMap::new()),
            tools_dirty: AtomicBool::new(false),
            cwd: cwd.to_path_buf(),
            root: RwLock::new(ManagerRoot {
                agent_dir: agent_dir.to_path_buf(),
                log,
                oauth,
            }),
            config_errors: RwLock::new(Vec::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            states_mirror: Arc::new(RwLock::new(BTreeMap::new())),
            shutdown_epoch: Arc::new(AtomicU64::new(0)),
            background_discovery: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// One consistent snapshot of the root-derived paths: a re-root either
    /// happened before this read or after it, never halfway.
    pub(in crate::mcp) fn root(&self) -> ManagerRoot {
        self.root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The MCP OAuth credential store (`<agentDir>/mcp-auth.json`), cloned
    /// from the manager's current root.
    pub fn oauth_store(&self) -> crate::mcp::oauth::McpOAuthCredentialStore {
        self.root().oauth
    }

    /// The server registry.
    pub fn registry(&self) -> &Arc<McpServerRegistry> {
        &self.registry
    }

    /// The MCP log (`<agentDir>/mcp.log`) for the manager's current root.
    pub fn log(&self) -> Arc<McpLog> {
        self.root().log
    }

    /// The working directory transports resolve relative paths against.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Whether the discovered tools changed since the last rebuild request
    /// (tool names, their order, or the per-tool definitions re-registration
    /// feeds the model); clears the flag.
    pub fn take_tools_dirty(&self) -> bool {
        self.tools_dirty.swap(false, Ordering::SeqCst)
    }

    /// Mark the discovered tool snapshot as changed so the next host refresh
    /// rebuilds and re-registers the `mcp__*` bridges.
    ///
    /// Discovery sets this itself when a published list differs; the `/mcp`
    /// enable/disable/exposure/remove actions set it explicitly because their
    /// rebuild input changes WITHOUT a new tool list (a disabled server's
    /// bridges must re-register hidden, an enabled one's exposure must move
    /// back, a removed server's bridges must disappear).
    pub fn mark_tools_dirty(&self) {
        self.tools_dirty.store(true, Ordering::SeqCst);
    }

    /// Snapshot of the discovered tools, server by server.
    pub fn discovered_tools(&self) -> BTreeMap<String, Vec<DiscoveredTool>> {
        self.discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Snapshot of the connection states.
    pub async fn connection_states(&self) -> BTreeMap<String, ConnectionState> {
        let mut states = BTreeMap::new();
        for (name, connection) in self.connections.lock().await.iter() {
            let state = connection
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            states.insert(name.clone(), state);
        }
        states
    }

    /// The SYNCHRONOUS connection-state snapshot (see
    /// [`McpManager::states_mirror`]): the last state each connection
    /// published, readable without the async connections lock.
    ///
    /// This is the seam the system prompt's `mcp_servers` section uses: the
    /// session build/reload and print's per-prompt cache are synchronous and
    /// must never do IO or block a prompt, so they read this mirror instead of
    /// [`Self::connection_states`]. A transition that lands while a prompt is
    /// being assembled shows on the NEXT prompt, never mid-prompt.
    pub fn connection_states_snapshot(&self) -> BTreeMap<String, ConnectionState> {
        self.states_mirror
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Forget one server's mirrored state (a removed entry must not leave a
    /// stale row behind for the prompt section). Called by
    /// [`McpManager::disconnect`] and the [`McpManager::shutdown`] drain.
    pub(in crate::mcp) fn forget_mirrored_state(&self, server: &str) {
        self.states_mirror
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(server);
    }

    /// The `mcp_servers` prompt-section rows for one prompt build: every
    /// ENABLED server, sorted by name, with how its tools are reached, its
    /// readiness from the synchronous mirror, and its published tool count.
    ///
    /// Cheap and IO-free (two short std locks plus the registry snapshot), so
    /// the session build/reload and print's per-prompt cache can call it
    /// without doing disk or network work per prompt:
    ///
    /// - `Ready` = the connection published `Connected` AND the discovered
    ///   snapshot has an entry: a connected server always lists its tools at
    ///   least once, but the snapshot is the model-visible evidence;
    /// - `Pending` = the startup budget elapsed (`Connecting`, `Idle`) or the
    ///   connection was never opened;
    /// - `Failed` = `Failed` / `NeedsAuth` / `Closed` / a `Disconnected` with
    ///   a cause, each with its bounded one-line reason.
    ///
    /// `builtin_tools` is the plugin's per-server `builtinTools` default
    /// resolution, so the reach label matches the exposure the registration
    /// pass applied.
    pub fn prompt_server_listings(
        &self,
        builtin_tools: impl Fn(&str) -> bool,
    ) -> Vec<crate::system_prompt::McpServerListing> {
        use crate::system_prompt::{McpServerListing, McpServerState};
        let states = self.connection_states_snapshot();
        // Only the discovered tool COUNT is needed: read the snapshot under
        // the lock and keep the lengths, never cloning the tool definitions
        // (schemas included) for a prompt render.
        let counts: BTreeMap<String, usize> = self
            .discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(server, tools)| (server.clone(), tools.len()))
            .collect();
        let mut listings: Vec<McpServerListing> = self
            .registry
            .list()
            .into_iter()
            .filter(|entry| entry.config.is_enabled())
            .map(|entry| {
                let applies = builtin_tools(&entry.name);
                let reach = exposure_label(entry.config.effective_exposure(applies));
                let state = match states.get(&entry.name) {
                    // A connected server is `ready` even when its tool list
                    // has not been published yet (`pir mcp check` probes
                    // without publishing): the model needs the state, and
                    // the count is what is known right now.
                    Some(ConnectionState::Connected) => McpServerState::Ready {
                        tool_count: counts.get(&entry.name).copied().unwrap_or_default(),
                    },
                    Some(ConnectionState::Failed { error }) => McpServerState::Failed {
                        reason: bounded_reason(error),
                    },
                    Some(ConnectionState::NeedsAuth { message }) => McpServerState::Failed {
                        reason: bounded_reason(message),
                    },
                    Some(ConnectionState::Disconnected { error: Some(error) }) => {
                        McpServerState::Failed {
                            reason: bounded_reason(error),
                        }
                    }
                    // `Closed` only appears after the drain (which also clears
                    // the mirror); treat it like a not-yet-open connection.
                    Some(ConnectionState::Idle | ConnectionState::Connecting)
                    | Some(ConnectionState::Disconnected { error: None })
                    | Some(ConnectionState::Closed)
                    | None => McpServerState::Pending,
                };
                McpServerListing {
                    name: entry.name,
                    reach,
                    state,
                }
            })
            .collect();
        listings.sort_by(|left, right| left.name.cmp(&right.name));
        listings
    }

    /// The agent directory this manager is currently rooted at (empty when it
    /// was built without one): the ONE root behind its global `mcp.json`, its
    /// log and its OAuth credential store. See the module docs, "One root per
    /// manager".
    pub fn agent_dir(&self) -> PathBuf {
        self.root().agent_dir
    }

    /// Re-root the manager at `agent_dir` (the plugin `/reload` path).
    ///
    /// Runs the same teardown as [`Self::shutdown`] FIRST — every drained
    /// connection is closed, so no live transport keeps logging to, or
    /// refreshing credentials from, the old directory — and only then
    /// replaces the root, its log (`<agent_dir>/mcp.log`) and its OAuth
    /// credential store (`<agent_dir>/mcp-auth.json`) as ONE value. That
    /// ordering is what keeps the two faces together: after this returns,
    /// config discovery, diagnostics and sign-in state all name the new
    /// directory, and before it returns they all named the old one.
    ///
    /// A same-directory call still performs the shutdown (the historical
    /// `/reload` semantics) and keeps the existing log writer, so a reload
    /// that did not move the directory does not rotate or truncate `mcp.log`.
    ///
    /// The caller follows with its normal config pass; the registry and the
    /// discovered snapshot are not cleared here, so that pass can diff the
    /// new files against them and release only what the new root dropped
    /// (`McpPlugin::sync_config_files`).
    pub async fn re_root(&self, agent_dir: &Path) {
        self.shutdown().await;
        if same_dir(agent_dir, &self.agent_dir()) {
            return;
        }
        let root = ManagerRoot {
            agent_dir: agent_dir.to_path_buf(),
            log: Arc::new(McpLog::new(agent_dir.join("mcp.log"))),
            oauth: crate::mcp::oauth::McpOAuthCredentialStore::new(agent_dir.join("mcp-auth.json")),
        };
        *self
            .root
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = root;
    }

    /// Resolve a caller's requested agent directory against this manager's
    /// single root: [`Self::agent_dir`] for a manager built with one, the
    /// request itself for a manager built without one
    /// ([`Self::without_log`], which has no log or credential path to stay
    /// consistent with).
    ///
    /// Every config-discovery path that must not split from the manager's log
    /// and credential store resolves the directory here instead of reading the
    /// environment again — [`Self::load_config_files`] does, and the `mcp`
    /// builtin's config pass ([`crate::plugins::builtin::McpPlugin`]) does, so
    /// a runtime `PIR_AGENT_DIR` change cannot make servers come from one
    /// directory while sign-in state goes to another.
    pub fn resolve_config_root(&self, requested: &Path) -> PathBuf {
        let root = self.agent_dir();
        if root.as_os_str().is_empty() {
            requested.to_path_buf()
        } else {
            root
        }
    }

    /// The whole status surface in one cheap, non-blocking snapshot: every
    /// registered server with its state, exposure, tool count and error, plus
    /// the config problems (upstream `/mcp`'s `servers` + `configErrors`,
    /// index.ts:1017-1042).
    ///
    /// No network and no connection handshake: a server with no live
    /// connection object reports [`McpServerStatus::state`] `Idle`
    /// (rendered "configured"/lazy), never a connect. The only lock taken
    /// outside a `std::sync::RwLock` is one short `connections` map lock
    /// — no per-connection await, no `tools/list`. Exposure comes from the
    /// entry's current config through
    /// [`crate::config::mcp::McpServerConfig::effective_exposure`] (the same
    /// resolution [`crate::config::mcp::McpServerConfig::effective_tool_exposure`]
    /// applies per tool), so a UI never has to re-read `mcp.json`.
    ///
    /// `builtin_tools` is the file-level `builtinTools` default for a server
    /// (see [`crate::config::mcp::McpServerConfigBase::effective_exposure`]);
    /// an entry with no per-server value gets `false`, upstream's `codemode`
    /// default.
    pub async fn status_snapshot(&self, builtin_tools: impl Fn(&str) -> bool) -> McpStatusSnapshot {
        let discovered = self.discovered_tools();
        let states = self.connection_states().await;
        let servers = self
            .registry
            .list()
            .into_iter()
            .map(|entry| {
                let enabled = entry.config.is_enabled();
                let state = states
                    .get(&entry.name)
                    .cloned()
                    .unwrap_or(ConnectionState::Idle);
                let tools: Vec<String> = discovered
                    .get(&entry.name)
                    .map(|tools| tools.iter().map(|tool| tool.tool.name.clone()).collect())
                    .unwrap_or_default();
                let applies = builtin_tools(&entry.name);
                McpServerStatus {
                    exposure: entry.config.effective_exposure(applies),
                    builtin_tools: applies,
                    tools,
                    transport: transport_label(&entry.config).to_owned(),
                    source: entry.source.clone(),
                    enabled,
                    state,
                    name: entry.name,
                    config: entry.config,
                }
            })
            .collect();
        McpStatusSnapshot {
            servers,
            config_errors: self.config_errors(),
            agent_dir: self.agent_dir(),
            overridden: Vec::new(),
        }
    }

    /// Whether a connection object exists for the server - the lazy-connect
    /// assertion used by tests (`connect` objects are only created on first
    /// use; the underlying transport only on `get_client`).
    pub async fn has_connection(&self, server: &str) -> bool {
        self.connections.lock().await.contains_key(server)
    }

    /// Register every server from the global + (trust-gated) project
    /// `mcp.json` files. Returns the config problems found and records them
    /// for [`McpManager::status_snapshot`] (upstream `configErrors`).
    ///
    /// The global file is read from the manager's ONE root
    /// ([`Self::agent_dir`]) — the same directory its log and OAuth
    /// credential store were derived from. `agent_dir` is the caller's
    /// request; a manager built with a root ignores a different value and
    /// records the divergence instead of discovering servers from one
    /// directory while writing sign-in state and diagnostics to another (the
    /// split-brain this method used to allow). A manager built without a root
    /// ([`Self::without_log`]) has nothing to stay consistent with and follows
    /// the request.
    pub fn load_config_files(&self, agent_dir: &Path, project_trusted: bool) -> Vec<String> {
        // One snapshot: the root, the log line and the credential store this
        // call may touch all come from the same re-root generation.
        let state = self.root();
        let root = if state.agent_dir.as_os_str().is_empty() {
            agent_dir.to_path_buf()
        } else {
            state.agent_dir.clone()
        };
        let mut errors = Vec::new();
        if !same_dir(agent_dir, &root) {
            let text = format!(
                "{}: ignored; this MCP manager is rooted at {} (its config, log and credentials stay together; a changed agent dir takes effect on /reload)",
                agent_dir.display(),
                root.display()
            );
            state.log.write_event("(config)", &text);
            errors.push(text);
        }
        let global_path = crate::config::mcp::global_mcp_path(&root);
        let loaded = crate::config::mcp::load_mcp_configs(&root, &self.cwd, project_trusted);
        for file in loaded {
            let is_global = file.path == global_path;
            for error in &file.errors {
                let text = format!("{}: {error}", file.path.display());
                state.log.write_event("(config)", &text);
                errors.push(text);
            }
            for (name, config) in file.servers {
                let source = if is_global {
                    crate::mcp::registry::McpServerSource::GlobalConfig(file.path.clone())
                } else {
                    crate::mcp::registry::McpServerSource::ProjectConfig(file.path.clone())
                };
                state
                    .log
                    .write_event(&name, &format!("registered from {}", file.path.display()));
                self.registry.register(McpServerEntry {
                    name,
                    config,
                    source,
                });
            }
        }
        self.set_config_errors(errors.clone());
        errors
    }

    /// Replace the recorded config problems (upstream `configErrors`): the
    /// plugin's config pass calls this with the problems of every reloaded
    /// `mcp.json`, since it loads the files itself (it also needs the
    /// per-file `builtinTools` / wrapper shape).
    pub fn set_config_errors(&self, errors: Vec<String>) {
        *self
            .config_errors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = errors;
    }

    /// The parsed `mcp.json` documents for a config pass that registers the
    /// entries itself (the `mcp` builtin's [`crate::plugins::builtin::McpPlugin`]
    /// pass: it needs the per-file `builtinTools` / wrapper shape, which
    /// [`Self::load_config_files`] flattens away).
    ///
    /// The files are loaded from [`Self::resolve_config_root`] — the same root
    /// the log and the OAuth credential store were derived from — and the
    /// returned diagnostics carry the divergence line when `requested` is a
    /// different directory, so such a pass cannot discover servers from one
    /// agent dir while sign-in state and diagnostics go to another. A pass
    /// that loads the files through
    /// [`crate::config::mcp::load_mcp_configs`] with a live-resolved directory
    /// instead re-opens exactly that split.
    pub fn load_config_documents(
        &self,
        requested: &Path,
        project_trusted: bool,
    ) -> (Vec<crate::config::mcp::LoadedMcpConfig>, Vec<String>) {
        let state = self.root();
        let root = if state.agent_dir.as_os_str().is_empty() {
            requested.to_path_buf()
        } else {
            state.agent_dir.clone()
        };
        let mut errors = Vec::new();
        if !same_dir(requested, &root) {
            let text = format!(
                "{}: ignored; this MCP manager is rooted at {} (its config, log and credentials stay together; a changed agent dir takes effect on /reload)",
                requested.display(),
                root.display()
            );
            state.log.write_event("(config)", &text);
            errors.push(text);
        }
        (
            crate::config::mcp::load_mcp_configs(&root, &self.cwd, project_trusted),
            errors,
        )
    }

    /// The parse/validation problems of the last config load, as formatted
    /// `"<path>: <problem>"` lines (upstream `configErrors`).
    pub fn config_errors(&self) -> Vec<String> {
        self.config_errors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The connection for `server`, created (not connected) on demand.
    ///
    /// Fails closed once [`McpManager::shutdown`] has begun: a connection
    /// object (and the child its `get_client` would spawn) created after the
    /// drain outlives the teardown, which can no longer reach it.
    pub(in crate::mcp) async fn connection(
        &self,
        server: &str,
    ) -> Result<Arc<ServerConnection>, McpError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        let entry = self
            .registry
            .get(server)
            .ok_or_else(|| McpError::UnknownServer(server.to_owned()))?;
        if !entry.config.is_enabled() {
            return Err(McpError::ServerDisabled(server.to_owned()));
        }
        let mut connections = self.connections.lock().await;
        // Re-check under the map lock: `shutdown` sets the flag before taking
        // the map, so a torn read here can only see either "not shutting down"
        // with a still-present map entry, or the flag already set.
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        if let Some(existing) = connections.get(server) {
            return Ok(existing.clone());
        }
        // The connection captures the log and credential store it was opened
        // with; take both from ONE root snapshot so a concurrent `re_root`
        // cannot hand it the new log with the old credentials (re_root shuts
        // every connection down before swapping, so this is belt and braces).
        let root = self.root();
        let (settled, _) = tokio::sync::watch::channel(0u64);
        let connection = Arc::new(ServerConnection {
            name: server.to_owned(),
            entry: tokio::sync::RwLock::new(entry),
            client: tokio::sync::Mutex::new(None),
            connecting: AtomicBool::new(false),
            settled,
            discovery: tokio::sync::Mutex::new(()),
            client_instance: AtomicU64::new(0),
            readiness: AtomicU8::new(ServerReadiness::Idle.code()),
            ready_generation: AtomicU64::new(0),
            ready_client_instance: AtomicU64::new(0),
            ready_invalidation: RwLock::new(None),
            readiness_failure: RwLock::new(None),
            closing: AtomicBool::new(false),
            state: RwLock::new(ConnectionState::Idle),
            detached: AtomicBool::new(false),
            cwd: self.cwd.clone(),
            log: root.log,
            agent_dir: root.agent_dir,
            oauth: root.oauth,
            last_auth_token: std::sync::Mutex::new(None),
            stderr_tail: std::sync::Mutex::new(None),
            shutting_down: Arc::clone(&self.shutting_down),
            mirror: Arc::clone(&self.states_mirror),
            shutdown_epoch: Arc::clone(&self.shutdown_epoch),
        });
        connections.insert(server.to_owned(), connection.clone());
        Ok(connection)
    }

    /// The live client for `server`, connecting lazily with HTTP retry
    /// backoff (upstream `getClient`).
    pub async fn get_client(&self, server: &str) -> Result<Arc<McpClient>, McpError> {
        let connection = self.connection(server).await?;
        connection.get_client().await
    }

    /// Connect to every enabled registered server and refresh the discovered
    /// tool snapshot. Per-server failures are recorded (and logged), not
    /// fatal. Discovery runs sequentially: each server's connect is bounded
    /// by its configured timeout, and tool lists are small.
    pub async fn discover_all(&self) -> BTreeMap<String, Vec<DiscoveredTool>> {
        let names: Vec<String> = self
            .registry
            .list()
            .into_iter()
            .filter(|entry| entry.config.is_enabled())
            .map(|entry| entry.name)
            .collect();
        let mut snapshot = self.discovered_tools();
        // Any server added/removed, or gaining/losing/reordering tools, or
        // keeping its names while a tool's re-registration input changed
        // (description, schemas, exposure), marks the plugin registry dirty
        // (the host seam rebuilds and re-registers the tools). The comparison
        // is incremental per server, so unchanged servers cost nothing.
        let mut changed = false;
        for name in names {
            match self.discover_server(&name).await {
                Ok(tools) => {
                    changed |= match snapshot.get(&name) {
                        Some(previous) => tool_definitions_differ(previous, &tools),
                        None => true,
                    };
                    snapshot.insert(name, tools);
                }
                Err(error) => {
                    self.log()
                        .write_event(&name, &format!("discovery failed: {error}"));
                    changed |= snapshot.remove(&name).is_some();
                }
            }
        }
        self.set_discovered_snapshot(snapshot.clone());
        if changed {
            self.tools_dirty.store(true, Ordering::SeqCst);
        }
        snapshot
    }

    /// The SESSION-START discovery: connect every enabled server
    /// CONCURRENTLY and wait at most `budget` for the whole batch (upstream
    /// `waitForDirectServers`' `DEFAULT_STARTUP_WAIT_MS`,
    /// `extensions/mcp/index.ts:93,1157-1174`).
    ///
    /// The per-server timeout ([`McpServerEntry::timeout_ms`]) still bounds
    /// each connect; the aggregate budget bounds the FIRST PROMPT. Servers
    /// that are still connecting when it elapses are cancelled (their pending
    /// future owns the spawned child, so cancelling it kills the child) and
    /// reported as [`StartupDiscoveryReport::pending`]; a background
    /// continuation ([`Self::background_discovery`]) retries each of them
    /// through [`McpManager::ensure_server_ready`], so their tools become
    /// available once connected instead of being silently disabled. The tool
    /// call wait path ([`McpManager::ensure_server_ready`] via
    /// `McpPlugin::wait_for_tool_call`) covers them in the meantime.
    ///
    /// Failures inside the budget are recorded exactly like
    /// [`McpManager::discover_all`] does (the manager log keeps the full error)
    /// and returned as a bounded one-line reason, so the host can report
    /// which server failed instead of surfacing only a later
    /// "Tool not found in registry".
    pub async fn discover_all_bounded(
        self: &Arc<Self>,
        budget: Duration,
    ) -> StartupDiscoveryReport {
        let entries: Vec<McpServerEntry> = self
            .registry
            .list()
            .into_iter()
            .filter(|entry| entry.config.is_enabled())
            .collect();
        // Startup failures are remembered for a bounded window
        // (`mcp-fail-cache.json`, [`MCP_FAILURE_CACHE_TTL`]): a server whose
        // command does not exist must not pay the spawn/exit diagnostic on
        // every start, and its warning should carry the recorded reason
        // immediately. The cache is keyed by name + config fingerprint, so an
        // edited entry is retried; explicit discovery and lazy tool-call waits
        // always attempt the real connect.
        let now_ms = failure_cache::now_ms();
        let mut cache = McpFailureCache::load(&self.agent_dir());
        let mut fingerprints: BTreeMap<String, String> = BTreeMap::new();
        let mut sources: BTreeMap<String, String> = BTreeMap::new();
        let mut cached_failures: BTreeMap<String, String> = BTreeMap::new();
        let mut runnable: Vec<String> = Vec::new();
        for entry in &entries {
            let fingerprint = McpFailureCache::fingerprint(&entry.config);
            if let Some(reason) = cache.lookup(&entry.name, &fingerprint, now_ms) {
                cached_failures.insert(entry.name.clone(), reason);
            } else {
                runnable.push(entry.name.clone());
            }
            fingerprints.insert(entry.name.clone(), fingerprint);
            sources.insert(entry.name.clone(), source_of(entry));
        }
        let started = Instant::now();
        let deadline = started + budget;
        let mut report = StartupDiscoveryReport::default();
        let mut unfinished: std::collections::BTreeSet<String> = runnable.iter().cloned().collect();
        // A cached failure is a KNOWN failed server: publish it as such (so
        // `/mcp` and the prompt section show the reason) and report it without
        // opening a transport.
        for (server, reason) in &cached_failures {
            if let Ok(connection) = self.connection(server).await {
                connection.set_state(ConnectionState::Failed {
                    error: format!("MCP server \"{server}\" failed to connect: {reason}"),
                });
            }
            report.failed.push(StartupDiscoveryProblem {
                server: server.clone(),
                message: reason.clone(),
                source: sources.get(server).cloned(),
                cached: true,
            });
        }
        let mut tasks: tokio::task::JoinSet<(String, Result<(), McpError>)> =
            tokio::task::JoinSet::new();
        for name in runnable {
            let manager = Arc::clone(self);
            // `ensure_server_ready` is the PUBLISHING path (the lazy wait's
            // own), so a server that finishes after the first prompt still
            // lands in the discovered snapshot and marks the registry dirty.
            tasks.spawn(async move {
                let outcome = manager.ensure_server_ready(&name).await;
                (name, outcome)
            });
        }
        let mut record =
            |result: Result<(String, Result<(), McpError>), tokio::task::JoinError>| {
                match result {
                    Ok((name, Ok(()))) => {
                        unfinished.remove(&name);
                        cache.clear(&name);
                    }
                    Ok((name, Err(error))) => {
                        unfinished.remove(&name);
                        self.log()
                            .write_event(&name, &format!("discovery failed: {error}"));
                        // Like the unbounded [`Self::discover_all`]: a failed
                        // startup discovery releases the server's previous
                        // snapshot entry, so no bridge outlives a failed connect.
                        if self.has_snapshot_entry(&name) {
                            self.forget_discovered(&name);
                            self.tools_dirty.store(true, Ordering::SeqCst);
                        }
                        // The connection state carries the RICH message (the
                        // stderr tail and the exit status `connect_once`
                        // recorded); the bare `McpError` text is only the
                        // fallback. This is what makes the warning name the
                        // cause instead of collapsing to "connection closed".
                        let detail = self
                            .connection_states_snapshot()
                            .get(&name)
                            .and_then(|state| state.error().map(str::to_owned));
                        let message =
                            startup_failure_reason(&name, detail.as_deref(), &error.to_string());
                        if let Some(fingerprint) = fingerprints.get(&name) {
                            cache.record(&name, fingerprint, &message, now_ms);
                        }
                        report.failed.push(StartupDiscoveryProblem {
                            source: sources.get(&name).cloned(),
                            server: name,
                            message,
                            cached: false,
                        });
                    }
                    // A panicked task (or one cancelled by a concurrent teardown):
                    // its server stays pending and is retried in the background.
                    Err(join_error) => {
                        crate::ext_diag!("[ext] MCP startup discovery task failed: {join_error}");
                    }
                }
            };
        while !tasks.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, tasks.join_next()).await {
                Ok(Some(result)) => record(result),
                Ok(None) => break,
                Err(_) => break,
            }
        }
        // A task may have completed between the last timeout poll and the
        // deadline break. Drain those results before `abort_all`/drop discards
        // them; otherwise the report calls an already-ready server "pending".
        while let Some(result) = tasks.try_join_next() {
            record(result);
        }
        drop(record);
        // Persist this batch's outcomes (a no-op when the cache is disabled or
        // nothing changed). Best-effort: a read-only agent directory only
        // costs the next start's retry.
        cache.save();
        // Still running at the deadline: cancel them (dropping the future
        // drops the transport it opened, killing a spawned child) and hand
        // them to the background continuation.
        tasks.abort_all();
        drop(tasks);
        report.pending = unfinished.into_iter().collect();
        report
            .failed
            .sort_by(|left, right| left.server.cmp(&right.server));
        report.snapshot = self.discovered_tools();
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        self.spawn_background_discovery(&report.pending);
        report
    }

    /// Retry the servers a bounded startup discovery left pending, one
    /// background task each, so a slow server never delays a fast sibling.
    ///
    /// The tasks are tracked ([`Self::background_discovery`]) and aborted by
    /// [`McpManager::shutdown`] BEFORE its drain: aborting drops the task's
    /// future, which owns any transport it opened, so a continuation can
    /// never spawn a child past the teardown. A task also refuses to start
    /// when a teardown was requested (the flag) or completed (the epoch)
    /// since the batch began.
    pub(in crate::mcp) fn spawn_background_discovery(self: &Arc<Self>, servers: &[String]) {
        if servers.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // No runtime to continue on (a synchronous harness): the servers
            // stay lazy and the tool-call wait path retries them on use.
            return;
        };
        let mut tasks = self
            .background_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.retain(|task| !task.is_finished());
        let epoch = self.shutdown_epoch.load(Ordering::SeqCst);
        let weak = Arc::downgrade(self);
        for server in servers {
            let weak = weak.clone();
            let server = server.clone();
            tasks.push(handle.spawn(async move {
                // A WEAK handle: the tracked `JoinHandle` lives on the
                // manager, so an `Arc` here would be a cycle that outlives
                // every drop of the manager (the task would keep the child
                // alive until its own connect timeout). The manager going
                // away ends the continuation.
                let Some(manager) = weak.upgrade() else {
                    return;
                };
                if manager.shutting_down.load(Ordering::SeqCst)
                    || manager.shutdown_epoch.load(Ordering::SeqCst) != epoch
                {
                    return;
                }
                if let Err(error) = manager.ensure_server_ready(&server).await {
                    // The lazy path is best effort: the failure is already on
                    // the connection state and the next use retries it.
                    manager.log().write_event(
                        &server,
                        &format!(
                            "background discovery failed: {}",
                            bounded_reason(&error.to_string())
                        ),
                    );
                }
            }));
        }
    }

    /// Connect to one server and list its tools WITHOUT touching the
    /// discovered snapshot: the pure probe used by [`McpManager::discover_all`]
    /// (which writes the whole batch) and `pir mcp check`
    /// ([`McpManager::check_server`] / [`McpManager::check_server_report`]).
    /// Publication is the caller's move: the lazy tool-call wait path calls
    /// [`McpManager::ensure_server_ready`], the notification refresh
    /// [`McpManager::refresh_discovered_tools`].
    ///
    /// The discovery runs under the connection's single-flight lock and
    /// VALIDATES the readiness cache: a successful list records the client
    /// epoch and the `tools/list_changed` generation it listed under, so the
    /// next [`McpManager::ensure_server_ready`] can skip the round trip.
    pub async fn discover_server(&self, server: &str) -> Result<Vec<DiscoveredTool>, McpError> {
        let connection = self.connection(server).await?;
        let _flight = connection.discovery.lock().await;
        let _guard = connection.begin_discovery();
        match self.list_server_tools(server, &connection).await {
            Ok(tools) => Ok(tools),
            Err(error) => {
                connection.mark_failed(error.clone());
                Err(error)
            }
        }
    }

    /// Make `server` ready for a tool call with the readiness cache: a server
    /// that is already `Ready` (connected and unchanged since its last
    /// `tools/list`) returns with only the atomic/generation check — no
    /// `tools/list` round trip and no tool-list clone.
    ///
    /// A server whose last discovery failed inside
    /// [`READINESS_FAILURE_BACKOFF`] returns the recorded error immediately;
    /// the wait path swallows it (a failing server never blocks the call), so
    /// an unreachable server pays its connect timeout once, not on every
    /// call. Concurrent callers serialize on the per-server discovery lock
    /// (single flight): one lists, the rest observe `Ready`.
    ///
    /// A successful lazy discovery is PUBLISHED (the snapshot entry is
    /// replaced and the plugin registry is marked dirty when the tools
    /// changed), exactly like [`McpManager::discover_server_and_publish`]: the
    /// wait hook's tail rebuild registers the fresh `mcp__*` bridges.
    pub async fn ensure_server_ready(&self, server: &str) -> Result<(), McpError> {
        let connection = self.connection(server).await?;
        if connection.readiness() == ServerReadiness::Ready && self.has_snapshot_entry(server) {
            return Ok(());
        }
        if let Some(error) = connection.failure_backoff_error() {
            return Err(error);
        }
        let _flight = connection.discovery.lock().await;
        // Another caller may have completed the discovery while this one
        // waited for the flight.
        if connection.readiness() == ServerReadiness::Ready && self.has_snapshot_entry(server) {
            return Ok(());
        }
        if let Some(error) = connection.failure_backoff_error() {
            return Err(error);
        }
        let _guard = connection.begin_discovery();
        match self.list_server_tools(server, &connection).await {
            Ok(tools) => {
                self.publish_discovered_tools(server, &tools);
                Ok(())
            }
            Err(error) => {
                connection.mark_failed(error.clone());
                Err(error)
            }
        }
    }

    /// The current readiness of `server` (transitioning an expired `Failed`
    /// backoff to `Idle` and a stale `Ready` to `Stale`), or `None` when no
    /// connection object exists yet.
    pub async fn server_readiness(&self, server: &str) -> Option<ServerReadiness> {
        self.connections
            .lock()
            .await
            .get(server)
            .map(|connection| connection.readiness())
    }

    /// Whether `server` has a discovered snapshot entry. A readiness record
    /// only counts as cached for the lazy path when the tools were also
    /// published: a pure probe (`discover_server`, `pir mcp check`) records
    /// readiness but never publishes, so the next tool call must still list
    /// and publish. This is a map lookup, not a tool-list clone.
    pub(in crate::mcp) fn has_snapshot_entry(&self, server: &str) -> bool {
        self.discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(server)
    }

    /// The shared body of [`McpManager::discover_server`] and
    /// [`McpManager::ensure_server_ready`]; the caller holds the connection's
    /// discovery flight and has marked the readiness `Discovering`.
    pub(in crate::mcp) async fn list_server_tools(
        &self,
        server: &str,
        connection: &ServerConnection,
    ) -> Result<Vec<DiscoveredTool>, McpError> {
        let client = connection.get_client().await?;
        let invalidation = Arc::clone(client.discovery_invalidation());
        // The generation the list below is expected to reflect. Any event
        // recorded after this read but not covered by the list leaves the
        // generation newer than the recorded one, i.e. the server stale.
        let mut generation = invalidation.tools_generation();
        let mut tools = client.list_all_tools().await?;
        // A `tools/list_changed` recorded WHILE connecting/listing means the
        // list just read may already be stale: re-list once (upstream
        // `refreshTools` on the notification). A notification that was
        // already recorded before this discovery is not a reason to list
        // twice — it is what made the readiness stale in the first place; the
        // generation captured above already covers it.
        let after = invalidation.tools_generation();
        if after != generation {
            generation = after;
            tools = client.list_all_tools().await?;
        }
        // Drain `notifications/message` into the server log (and drop any
        // recorded list_changed whose effect the re-list above already
        // covered: its generation is <= `after`).
        let _ = self.consume_recorded_notifications(server, &client).await;
        let entry = connection.entry.read().await.clone();
        if connection.detached.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        let discovered: Vec<DiscoveredTool> = tools
            .into_iter()
            .map(|tool| DiscoveredTool {
                server: server.to_owned(),
                exposure: get_mcp_tool_exposure(&entry.config, &tool.name),
                tool,
            })
            .collect();
        connection.mark_ready(&client, generation);
        Ok(discovered)
    }

    /// [`McpManager::discover_server`] plus publication: the listed tools
    /// replace `server`'s entry in the discovered snapshot, and the plugin
    /// registry is marked dirty when the published entry differs from the
    /// previous one — the tool names (and their order) or any tool's
    /// description/title, schemas, or exposure (the host seam rebuilds and
    /// re-registers the `mcp__*` bridges).
    ///
    /// This is the EXPLICIT refresh (the config-sync follow-up after a
    /// release, tests, tooling): it always lists. The lazy tool-call path
    /// uses the readiness cache ([`McpManager::ensure_server_ready`]) so an
    /// unchanged connected server does not pay a `tools/list` per call.
    pub async fn discover_server_and_publish(
        &self,
        server: &str,
    ) -> Result<Vec<DiscoveredTool>, McpError> {
        let tools = self.discover_server(server).await?;
        self.publish_discovered_tools(server, &tools);
        Ok(tools)
    }

    /// Call `server`'s tool `tool` with `arguments`.
    ///
    /// `signal` is the caller's abort signal (upstream `McpClient`'s
    /// per-request signal, #10598): the retry loop checks it before every
    /// dispatch, so a call whose caller gave up while a shared OAuth refresh
    /// was in flight does not reach the server. The refresh itself is not
    /// aborted — other requests waiting on it still succeed.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: &JsonValue,
        signal: Option<&pir_ai_types::AbortSignal>,
    ) -> Result<CallToolResult, McpError> {
        let connection = self.connection(server).await?;
        let result = connection.call_tool(tool, arguments, signal).await;
        // React to notifications that arrived while the call ran (upstream
        // runtime.ts:386-404): log messages land in `mcp.log`, and a
        // `tools/list_changed` refreshes the discovered snapshot before the
        // next plugin-registry rebuild.
        if let Some(client) = connection.current_client().await {
            if self.consume_recorded_notifications(server, &client).await {
                self.refresh_discovered_tools(server).await;
            }
        }
        result
    }

    #[doc(hidden)]
    /// Test seam for the identity-checked close: runs the same
    /// [`ServerConnection::drop_client_if`] the `get_client` dead-client and
    /// 401/403 error paths use. Not part of pir's supported surface.
    pub async fn drop_client_if_for_tests(&self, server: &str, expected: &Arc<McpClient>) -> bool {
        match self.connection(server).await {
            Ok(connection) => connection.drop_client_if(expected).await,
            Err(_) => false,
        }
    }

    /// Drain the notifications the client recorded and react (upstream
    /// runtime.ts `onNotification` wiring): `notifications/message` appends
    /// to the server log (`log.write`, line 386). Returns whether a
    /// `notifications/tools/list_changed` was seen, i.e. the caller should
    /// refresh (upstream `refreshTools`, lines 399-401).
    /// `resources/list_changed` / `prompts/list_changed` /
    /// `resources/updated` are recorded by the client but have no consumer
    /// here: pir exposes tools only, and upstream reacts to
    /// `resources/list_changed` solely by refreshing its resources surface.
    pub(in crate::mcp) async fn consume_recorded_notifications(
        &self,
        server: &str,
        client: &McpClient,
    ) -> bool {
        let mut tools_changed = false;
        for event in client.take_notifications().await {
            match event {
                ServerEvent::ToolsListChanged => tools_changed = true,
                ServerEvent::LoggingMessage(message) => {
                    self.log().write_notification(server, &message);
                }
                _ => {}
            }
        }
        tools_changed
    }

    /// Re-list `server`'s tools, replace its discovered snapshot, and mark
    /// the plugin registry dirty when the published entry differs from the
    /// previous one — names, order, or a tool definition re-registration
    /// reads (upstream `refreshTools` -> `onTools`/`changed`,
    /// runtime.ts:458-468). The write shape lives in
    /// [`McpManager::publish_discovered_tools`], shared with the lazy wait
    /// path ([`McpManager::discover_server_and_publish`]).
    pub(in crate::mcp) async fn refresh_discovered_tools(&self, server: &str) {
        match self.discover_server(server).await {
            Ok(tools) => {
                self.publish_discovered_tools(server, &tools);
            }
            Err(error) => {
                // Upstream records the failure and keeps the old list.
                self.log()
                    .write_event(server, &format!("tool refresh failed: {error}"));
            }
        }
    }

    /// Test-connect `server` with a bounded overall deadline and report its
    /// tool names (`pir mcp check`).
    pub async fn check_server(
        &self,
        server: &str,
        deadline: Duration,
    ) -> Result<Vec<String>, McpError> {
        match tokio::time::timeout(deadline, self.discover_server(server)).await {
            Ok(Ok(tools)) => Ok(tools.iter().map(|tool| tool.tool.name.clone()).collect()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(McpError::Timeout {
                timeout_ms: deadline.as_millis() as u64,
            }),
        }
    }

    /// Test-connect `server` (same bounded deadline as
    /// [`McpManager::check_server`]) and report its tool names plus whether it
    /// offers resources, for the `pir mcp check` report (upstream `list()`'s
    /// `resources: true` flag). The resources themselves are never listed
    /// while connecting (upstream #10526): the lists only fed the counts, and
    /// a slow listing kept the server's tools out of the first prompt.
    pub async fn check_server_report(
        &self,
        server: &str,
        deadline: Duration,
    ) -> Result<(Vec<String>, bool), McpError> {
        match tokio::time::timeout(deadline, self.discover_server(server)).await {
            Ok(Ok(tools)) => {
                let has_resources = match self.get_client(server).await {
                    Ok(client) => client.has_resources(),
                    Err(_) => false,
                };
                Ok((
                    tools.iter().map(|tool| tool.tool.name.clone()).collect(),
                    has_resources,
                ))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(McpError::Timeout {
                timeout_ms: deadline.as_millis() as u64,
            }),
        }
    }

    /// Shut every connection down (plugin `on_shutdown` / host teardown).
    /// Child processes are killed and reaped by the transports. Each drained
    /// connection is detached (see [`ServerConnection::detached`]), so a call
    /// still holding one of their `Arc`s fails closed instead of reconnecting
    /// a child this method could no longer reach.
    pub async fn shutdown(&self) {
        // Set the flag BEFORE the drain: a `connection()`/`get_client()` that
        // arrives after this point must fail closed rather than build a
        // connection (and spawn a child) the drain could no longer reach. The
        // flag is a plain atomic, so no busy-wait and no map lock is needed to
        // observe it.
        self.shutting_down.store(true, Ordering::SeqCst);
        // Bump the epoch BEFORE the drain: a connect already past its entry
        // checks (its transport is opening) reads the epoch when it starts, so
        // the bump makes its install refuse the client and close it — the
        // "started before, finishes after the drain" window, which the flag
        // alone cannot close.
        self.shutdown_epoch.fetch_add(1, Ordering::SeqCst);
        // Abort the bounded-startup continuations BEFORE the drain: each is a
        // task whose future owns a transport a later batch started, so
        // aborting it drops the transport (and kills a spawned child) instead
        // of leaving a connection this teardown cannot reach.
        self.abort_background_discovery();
        // Drain the map under the lock BEFORE the shutdown loop: a connection
        // registered while the loop is running is taken by the drain instead
        // of leaking past the old snapshot-then-clear sequence (a snapshot
        // could miss it, and the trailing clear would drop it un-shut-down).
        let drained: BTreeMap<String, Arc<ServerConnection>> =
            std::mem::take(&mut *self.connections.lock().await);
        for connection in drained.into_values() {
            connection.shutdown().await;
        }
        // Every drained connection published `Closed` into the mirror on its
        // way out (`ServerConnection::shutdown` -> `set_state`); a torn-down
        // manager must not keep rows for a prompt section to render.
        self.states_mirror
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        // Cleared only after every drained connection is down: the flag's job
        // is to fail closed for callers racing THIS teardown (they would build
        // a connection the drain already passed). A caller that starts after
        // this point builds a connection the next teardown reaches — which is
        // what the plugin `/reload` path (`on_reload` -> `shutdown`, then
        // re-discovery on the same manager) depends on.
        self.shutting_down.store(false, Ordering::SeqCst);
    }

    /// Abort every background continuation of a bounded startup discovery
    /// (see [`Self::spawn_background_discovery`]). Called at the START of the
    /// teardown, before the connection drain.
    pub(in crate::mcp) fn abort_background_discovery(&self) {
        let mut tasks = self
            .background_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in tasks.drain(..) {
            task.abort();
        }
    }

    /// Number of live background discovery continuations (diagnostics/tests).
    pub fn background_discovery_count(&self) -> usize {
        let mut tasks = self
            .background_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.retain(|task| !task.is_finished());
        tasks.len()
    }

    /// Drop one server's live connection (its registry entry was removed or
    /// changed, see [`crate::plugins::builtin::McpPlugin`]'s config sync).
    /// The child process is killed and reaped by the transport; the next use
    /// connects again from the registry's CURRENT entry, so a config change
    /// takes effect and a re-added entry never runs the removed entry's
    /// command. A no-op without a live connection.
    ///
    /// The connection is DETACHED before it leaves the map (see
    /// [`ServerConnection::detached`]): a call already holding its `Arc` must
    /// not reconnect through it — `McpManager::shutdown` cannot reach an
    /// object that is no longer in the map, so that child would outlive the
    /// session. The flag is set BEFORE the removal, both under the same
    /// `connections` lock, so no observer can obtain a fresh connection for
    /// the name before the old object stopped being reconnectable.
    pub async fn disconnect(&self, server: &str) {
        let connection = {
            let mut connections = self.connections.lock().await;
            if let Some(connection) = connections.get(server) {
                connection.detach();
            }
            connections.remove(server)
        };
        if let Some(connection) = connection {
            connection.shutdown().await;
        }
        // The row belonged to the connection that just left the map; the next
        // use builds a fresh one from the registry's CURRENT entry, so the
        // prompt section must not keep reporting the old state.
        self.forget_mirrored_state(server);
    }

    /// Drop `server`'s discovered snapshot entry: the removal of a registry
    /// entry must release the state derived from it (the entry's absence
    /// keeps the next rebuild's registration pass from re-registering
    /// `mcp__*` bridges for a server that no longer exists, and a re-added
    /// entry must be discovered afresh instead of inheriting the removed
    /// entry's tools).
    ///
    /// The flag stays untouched: the only caller is the plugin's config sync,
    /// which runs inside a registry rebuild whose registration pass reads the
    /// snapshot right after — that rebuild already reflects the removal, and
    /// marking dirty would only schedule a redundant one.
    pub fn forget_discovered(&self, server: &str) {
        self.discovered
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(server);
    }

    pub(in crate::mcp) fn set_discovered_snapshot(
        &self,
        snapshot: BTreeMap<String, Vec<DiscoveredTool>>,
    ) {
        *self
            .discovered
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
    }

    /// Publish one server's freshly listed tools: replace its entry in the
    /// discovered snapshot and mark the plugin registry dirty when the
    /// published entry differs from the previous one (the host seam consumes
    /// the flag and rebuilds). Returns whether it differed.
    ///
    /// "Differs" covers everything the re-registration pass feeds to the
    /// model, not just the tool-name set: the entry appearing at all, its
    /// ordered tool names, and each tool's description (its title fallback
    /// included), input schema, output schema and exposure — the fields
    /// [`crate::plugins::builtin::McpToolBridge`] bakes into the registered
    /// tool. A server that keeps its names while a schema changes must
    /// therefore rebuild too; comparing names alone would leave the model on
    /// the stale definitions until some other change.
    ///
    /// The comparison is per server and per tool index (order-sensitive, like
    /// the name-set comparison it replaces) and runs under the same
    /// `discovered` write lock that publishes, which no await is held across:
    /// the cost is this server's tool list, not the whole snapshot.
    pub(in crate::mcp) fn publish_discovered_tools(
        &self,
        server: &str,
        tools: &[DiscoveredTool],
    ) -> bool {
        let changed = {
            let mut snapshot = self
                .discovered
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = match snapshot.get(server) {
                Some(previous) => tool_definitions_differ(previous, tools),
                // A server without an entry always joins the registry, even
                // with an empty tool list (the entry itself is new).
                None => true,
            };
            snapshot.insert(server.to_owned(), tools.to_vec());
            changed
        };
        if changed {
            self.tools_dirty.store(true, Ordering::SeqCst);
        }
        changed
    }
}

#[cfg(test)]
mod startup_cache_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-mcp-startup-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn broken_entry(dir: &Path, command: &str) -> McpServerEntry {
        McpServerEntry {
            name: "probe".to_owned(),
            config: McpServerConfig::Stdio(McpStdioServerConfig {
                command: command.to_owned(),
                ..McpStdioServerConfig::default()
            }),
            source: McpServerSource::ProjectConfig(dir.join(".pi").join("mcp.json")),
        }
    }

    /// Regression for the misleading startup diagnostic + the missing
    /// negative cache: the first start reports the real spawn cause and the
    /// config path, the second start is a cache hit that does not re-spawn, and
    /// an edited command invalidates the cache.
    #[tokio::test]
    async fn broken_server_reports_spawn_cause_then_is_served_from_the_cache() {
        let dir = scratch("spawn");
        let manager = McpManager::new(&dir, &dir);
        manager
            .registry
            .register(broken_entry(&dir, "definitely-not-a-real-cmd-xyz"));

        let first = manager.discover_all_bounded(Duration::from_secs(10)).await;
        assert_eq!(first.failed.len(), 1, "{first:?}");
        let problem = &first.failed[0];
        assert!(!problem.cached, "the first attempt must be a real connect");
        assert!(
            problem.message.contains("failed to spawn"),
            "the warning must name the spawn failure: {}",
            problem.message
        );
        assert!(
            problem.message.contains("definitely-not-a-real-cmd-xyz"),
            "the warning must name the configured command: {}",
            problem.message
        );
        let source = problem.source.as_deref().unwrap_or_default();
        assert!(
            source.ends_with("mcp.json"),
            "config path in the warning: {source}"
        );
        assert!(problem.diagnostic_line().contains("config:"));

        let second = manager.discover_all_bounded(Duration::from_secs(10)).await;
        assert_eq!(second.failed.len(), 1, "{second:?}");
        assert!(
            second.failed[0].cached,
            "a known-broken server must not be re-attempted on the next start"
        );
        assert_eq!(second.failed[0].message, first.failed[0].message);

        // Editing the entry changes the fingerprint, so the next start tries
        // the new command again (and reports ITS cause).
        manager
            .registry
            .register(broken_entry(&dir, "another-missing-command"));
        manager.disconnect("probe").await;
        let third = manager.discover_all_bounded(Duration::from_secs(10)).await;
        assert_eq!(third.failed.len(), 1, "{third:?}");
        assert!(!third.failed[0].cached);
        assert!(
            third.failed[0].message.contains("another-missing-command"),
            "edited config is retried: {}",
            third.failed[0].message
        );
    }
}
