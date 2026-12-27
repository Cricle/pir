use super::*;

impl McpPlugin {
    /// Instantiate the plugin with its shared manager. The manager outlives
    /// registry rebuilds (one per plugin instance). The manager root is the
    /// process cwd; the plugin host re-roots via [`Self::with_cwd`] with the
    /// session cwd (a child session its task cwd) so `.pi/mcp.json`
    /// discovery and server spawns follow the session's working directory
    /// (upstream per-session cwd).
    pub fn new() -> Self {
        let agent_dir = crate::coding_agent::context::agent_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let mut plugin = Self::with_cwd(&agent_dir, &cwd);
        // This instance's directory IS the environment's, so it is the one
        // form that can be observed drifting away from the live variable.
        plugin.env_scoped_agent_dir = true;
        plugin
    }

    /// Instantiate the plugin around a manager rooted at an explicit cwd
    /// (the plugin host passes the session cwd — a child session its task
    /// cwd — so `.pi/mcp.json` discovery and stdio spawns follow the
    /// session's working directory, upstream per-session cwd).
    ///
    /// `agent_dir` is resolved ONCE here and stored: it is the manager's log
    /// and OAuth root AND the directory every config pass reads. Nothing in
    /// this plugin re-resolves it from the environment except
    /// [`AgentPlugin::on_reload`], which moves both together.
    pub fn with_cwd(agent_dir: &std::path::Path, cwd: &std::path::Path) -> Self {
        let manager = McpManager::new(agent_dir, cwd);
        let info = crate::plugins::builtin::builtin_plugin_info(pir_plugin_api::builtin_names::MCP);
        Self {
            info,
            manager,
            agent_dir: RwLock::new(agent_dir.to_path_buf()),
            // An explicit directory is the caller's choice; only `new()` (the
            // CLI's environment-derived form) flips this on.
            env_scoped_agent_dir: false,
            reload_agent_dir: RwLock::new(None),
            js: RwLock::new(None),
            extension_registered: RwLock::new(BTreeSet::new()),
            config_changed: RwLock::new(BTreeSet::new()),
            config_follow_up: RwLock::new(ConfigServerFollowUp::default()),
            config_synced: AtomicBool::new(false),
            state: Arc::new(McpSessionState::new()),
            resource_servers: RwLock::new(BTreeSet::new()),
            resource_probe_state: RwLock::new(Vec::new()),
            startup_budget: crate::mcp::manager::DEFAULT_STARTUP_DISCOVERY_BUDGET,
        }
    }

    /// Override the session-start discovery budget (upstream `startupWaitMs`;
    /// tests use a short one so the cap is observable without a 10 s wait).
    pub fn with_startup_budget(mut self, budget: std::time::Duration) -> Self {
        self.startup_budget = budget;
        self
    }

    /// The directory the NEXT [`AgentPlugin::on_reload`] re-roots to.
    ///
    /// A plugin built with an explicit directory ([`Self::with_cwd`]) keeps
    /// that directory across reloads — the process environment cannot move it.
    /// A host whose own agent dir changed (a session that was re-bound, an
    /// embedder switching profiles) states the new directory here instead of
    /// writing `PIR_AGENT_DIR`, which every other session in the process
    /// shares. `None` restores the environment-derived default, which only
    /// applies to a plugin built by [`Self::new`].
    #[doc(hidden)]
    pub fn set_reload_agent_dir(&self, agent_dir: Option<std::path::PathBuf>) {
        *self
            .reload_agent_dir
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = agent_dir;
    }

    /// The session-start discovery budget this plugin applies.
    pub fn startup_budget(&self) -> std::time::Duration {
        self.startup_budget
    }

    /// The outcome of the latest session-start discovery: which servers
    /// failed and which were still connecting when the budget elapsed
    /// (`None` before the first `session_start`).
    pub fn startup_report(&self) -> Option<crate::mcp::manager::StartupDiscoveryReport> {
        self.state
            .startup_report
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The shared manager (the host seam and the CLI reuse it).
    pub fn manager(&self) -> &Arc<McpManager> {
        &self.manager
    }

    /// The `mcp_servers` system-prompt section for one prompt build, or `None`
    /// when MCP is not configured (no enabled servers) — the section is
    /// omitted entirely then, so a prompt without MCP is byte-identical to
    /// one built before this section existed.
    ///
    /// Synchronous and IO-free: it reads the manager's registry, discovered
    /// snapshot and state mirror only (see
    /// [`McpManager::prompt_server_listings`]), so a session build/reload and
    /// print's per-prompt cache can reuse it on every prompt. A status
    /// transition (`pending` -> `ready`) that lands while a prompt is being
    /// assembled shows on the NEXT prompt.
    ///
    /// The per-server `builtinTools` default comes from THIS plugin's config
    /// pass, so the reach label is the exposure the registration pass applied.
    pub fn prompt_section(&self) -> Option<String> {
        let state = Arc::clone(&self.state);
        let listings = self
            .manager
            .prompt_server_listings(|server| state.builtin_tools_for(server));
        crate::system_prompt::render_mcp_servers_section(&listings)
    }

    /// The agent directory this plugin resolved at construction (or at the
    /// last [`AgentPlugin::on_reload`]): the ONE directory behind its config
    /// discovery, its manager's log and its OAuth credential store.
    pub(crate) fn resolved_agent_dir(&self) -> std::path::PathBuf {
        self.agent_dir
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Attach the JS runtime handle (host-side, before the first registry
    /// build).
    pub fn attach_js(&self, js: Option<crate::extensions::ExtensionHandle>) {
        *self
            .js
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = js;
    }
}

impl Default for McpPlugin {
    fn default() -> Self {
        Self::new()
    }
}
