use super::*;

impl McpPlugin {
    /// Enabled servers, in registry order.
    pub(crate) fn enabled_servers(&self) -> Vec<McpServerEntry> {
        self.manager
            .registry()
            .list()
            .into_iter()
            .filter(|entry| entry.config.is_enabled())
            .collect()
    }

    /// Refresh the cached resource-server snapshot (upstream
    /// `syncResourceTools` runs on every connection change). Returns whether
    /// the set changed, so a caller can request a registry rebuild.
    ///
    /// The `has_resources` probe needs the live client, and asking for it can
    /// reconnect a dropped transport — so the probe only runs when the set of
    /// CONNECTED servers changed since the last refresh (a fresh connection's
    /// transport is live, so this never reconnects). Between transitions the
    /// cached exposure stands; a server that gained resources surfaces at the
    /// next plugin-registry rebuild.
    pub async fn refresh_resource_servers(&self) -> bool {
        use crate::mcp::manager::ConnectionState;
        let states = self.manager.connection_states().await;
        let connected: Vec<String> = self
            .enabled_servers()
            .into_iter()
            .filter(|entry| matches!(states.get(&entry.name), Some(ConnectionState::Connected)))
            .map(|entry| entry.name)
            .collect();
        {
            let probe = self
                .resource_probe_state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *probe == connected {
                return false;
            }
        }
        *self
            .resource_probe_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = connected.clone();
        let mut servers = Vec::new();
        for name in &connected {
            if let Ok(client) = self.manager.get_client(name).await {
                if client.has_resources() {
                    servers.push(name.clone());
                }
            }
        }
        servers.sort();
        let next: BTreeSet<String> = servers.into_iter().collect();
        let mut cached = self
            .resource_servers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = *cached != next;
        if changed {
            *cached = next;
        }
        changed
    }

    /// The exposure the aggregate resource tools register with (upstream
    /// `syncResourceTools`): the widest BASE exposure (`exposureOf`, the
    /// per-tool overrides do not count there) among the servers that have
    /// resources — `direct` beats `codemode` beats `deferred` — and `hidden`
    /// while no server has any.
    pub fn resource_tool_exposure(&self) -> ToolExposure {
        let servers = self
            .resource_servers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let configs: Vec<(McpServerConfig, bool)> = servers
            .iter()
            .filter_map(|name| {
                self.manager.registry().get(name).map(|entry| {
                    let builtin_tools = self.state.builtin_tools_for(name);
                    (entry.config, builtin_tools)
                })
            })
            .collect();
        crate::config::mcp::effective_resource_exposure_for(
            configs
                .iter()
                .map(|(config, builtin_tools)| (config, *builtin_tools)),
        )
        .map(tool_exposure)
        .unwrap_or(ToolExposure::Hidden)
    }

    /// The enabled servers a call that reaches `reach` may need (upstream
    /// `readyServers.filter(server => reachesServer(reach, server.entry.name))`,
    /// plus the D23 namespace-alias rule [`reaches_server_by_alias`] so a
    /// reach that names the server finds it too).
    pub fn servers_for_reach(&self, reach: &ToolReach) -> Vec<String> {
        self.enabled_servers()
            .into_iter()
            .filter(|entry| {
                reaches_server(reach, &entry.name) || reaches_server_by_alias(reach, &entry.name)
            })
            .map(|entry| entry.name)
            .collect()
    }

    /// Recompute and apply this session's discovery activation (the
    /// **stateful** counterpart of [`Self::discovery_activation`]).
    ///
    /// Unlike the pure decision, which only reports names to append, this
    /// writes the session's active set through the bound
    /// [`PluginContext`] and tracks ownership:
    ///
    /// - an enabled server with `codemode` exposure (and registrations that
    ///   declare a reach) adds `codemode` unless `autoEnableCodemode` is
    ///   false; a `deferred` exposure adds `tool_search`;
    /// - the names are unioned into the **effective** active set, so an
    ///   explicit `--tools`/`setActiveTools` selection keeps every tool it
    ///   chose (activation never replaces the user's set);
    /// - a name this plugin added is removed when no enabled server needs it
    ///   anymore; a name the user chose (or another extension activated) is
    ///   left alone;
    /// - the write is skipped when the set is unchanged, so repeated rebuilds
    ///   are stable and never duplicate entries.
    ///
    /// Returns the resulting active set (or `None` without a bound context).
    /// Called from `register()` (every rebuild), `on_context` (first bind and
    /// every rebind), the rebuild-tail [`Self::flush_server_changes`], and the
    /// `/mcp` handler after a toggle.
    pub fn recompute_discovery_activation(&self) -> Option<Vec<String>> {
        self.state.recompute(&self.manager)
    }

    /// Test/diagnostic seam: the effective `builtinTools` flag (default
    /// `true`), i.e. whether an entry without an explicit `exposure` resolves
    /// to `direct`.
    #[doc(hidden)]
    pub fn builtin_tools(&self) -> bool {
        self.state.builtin_tools()
    }

    /// Test seam: apply an exposure change through the same path the
    /// interactive manager's exposure picker uses (persist or session
    /// override, live entry update, dirty flag). The `/mcp` text syntax has no
    /// exposure subcommand (upstream exposes it only through the menu), so a
    /// command-refresh test reaches the action through this seam.
    #[doc(hidden)]
    pub fn set_exposure_for_test(
        &self,
        name: &str,
        exposure: crate::config::mcp::McpExposure,
    ) -> Result<String, String> {
        set_server_exposure(&self.manager, &self.state, name, exposure)
    }

    /// Test/diagnostic seam: the discovery tools this plugin currently owns
    /// (`Owned`), i.e. the names it would remove when their last enabled
    /// server disappears.
    #[doc(hidden)]
    pub fn auto_activated_tools(&self) -> Vec<String> {
        let ownership = self
            .state
            .discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names = Vec::new();
        if ownership.codemode == DiscoveryToolOwnership::Owned {
            names.push(crate::plugins::builtin::CODEMODE_TOOL_NAME.to_owned());
        }
        if ownership.tool_search == DiscoveryToolOwnership::Owned {
            names.push(crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME.to_owned());
        }
        names
    }

    /// Test/diagnostic seam: the direct MCP bridges this plugin currently owns
    /// in the session's active set, i.e. the names it would prune when their
    /// server is disabled or no longer exposes them directly.
    #[doc(hidden)]
    pub fn auto_activated_bridges(&self) -> Vec<String> {
        self.state
            .bridge_owned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Test/diagnostic seam: the session's effective active-tool names, when a
    /// context is bound.
    #[doc(hidden)]
    pub fn active_tools_snapshot(&self) -> Option<Vec<String>> {
        let context = self
            .state
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        Some(
            context
                .session()?
                .active_tools()
                .iter()
                .map(|name| name.to_string())
                .collect(),
        )
    }

    /// The discovery tools the configured exposures ask for and the registry
    /// does not have active (upstream `ensureDiscoveryActive`,
    /// index.ts:498-537): `codemode` when some enabled server exposes
    /// `codemode` (unless the `mcp.json` `autoEnableCodemode` flag is false,
    /// default true), `tool_search` for `deferred`. Each is activated only
    /// when a REGISTERED tool of that name declares a reach (`reachesTools`),
    /// so another extension's tool of the same name is never activated; the
    /// names are appended to `active`, never replacing it.
    ///
    /// The presence probe calls the tool's hook with an empty input object
    /// (upstream tests that the hook exists, not what it returns; for both
    /// reaching builtins every input yields `Some`).
    pub fn discovery_tools_to_activate(
        &self,
        registry: &ToolRegistry,
        active: &[String],
    ) -> Vec<String> {
        self.discovery_activation(registry, active).activate
    }

    /// The full [`Self::discovery_tools_to_activate`] decision (upstream's
    /// `ensureDiscoveryActive` locals): the names to activate plus the flags
    /// its one-shot unreachable warning reads. `active` is the EFFECTIVE
    /// active set (upstream `pi.getActiveTools()`).
    pub fn discovery_activation(
        &self,
        registry: &ToolRegistry,
        active: &[String],
    ) -> DiscoveryActivation {
        let auto_enable_codemode = self.state.auto_enable_codemode();
        let exposures: Vec<McpExposure> = self
            .enabled_servers()
            .iter()
            .flat_map(|entry| {
                configured_exposures_with_builtin_tools(
                    &entry.config,
                    self.state.builtin_tools_for(&entry.name),
                )
            })
            .collect();
        let needs_codemode = exposures.contains(&McpExposure::Codemode);
        let needs_tool_search = exposures.contains(&McpExposure::Deferred);
        let declares_reach = |name: &str| {
            registry.get(name).is_some_and(|tool| {
                tool.reaches_tools(&JsonValue::Object(Default::default()))
                    .is_some()
            })
        };
        let has_codemode = declares_reach(crate::plugins::builtin::CODEMODE_TOOL_NAME);
        let has_tool_search = declares_reach(crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME);
        let mut activate = Vec::new();
        if !needs_codemode && !needs_tool_search {
            return DiscoveryActivation {
                activate,
                needs_codemode,
                needs_tool_search,
                has_codemode,
                has_tool_search,
                auto_enable_codemode,
            };
        }
        if needs_codemode
            && auto_enable_codemode
            && has_codemode
            && !active
                .iter()
                .any(|name| name == crate::plugins::builtin::CODEMODE_TOOL_NAME)
        {
            activate.push(crate::plugins::builtin::CODEMODE_TOOL_NAME.to_owned());
        }
        if needs_tool_search
            && has_tool_search
            && !active
                .iter()
                .any(|name| name == crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME)
        {
            activate.push(crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME.to_owned());
        }
        DiscoveryActivation {
            activate,
            needs_codemode,
            needs_tool_search,
            has_codemode,
            has_tool_search,
            auto_enable_codemode,
        }
    }

    /// The servers a tool call waits for before it runs (upstream the mcp
    /// `tool_call` handler, index.ts:1191-1209): the servers the called tool's
    /// reach matches, every enabled server for the aggregate resource tools
    /// ([`crate::mcp::registry::MCP_RESOURCE_TOOLS`], upstream
    /// `RESOURCE_TOOL_NAMES`), else only the server that owns the called MCP
    /// tool (upstream `toolOwners`). Empty for a tool that reaches no MCP tool.
    ///
    /// The reach comes from the registry's synchronous mirror
    /// ([`AgentTool::reaches_tools`]): for a JS extension tool that is the
    /// registry-export snapshot, so a host with the runtime at hand resolves
    /// the LIVE per-call value instead and calls
    /// [`Self::waiting_servers_for_reach`]
    /// (see [`Self::wait_for_tool_call`]).
    pub fn waiting_servers(
        &self,
        registry: &ToolRegistry,
        tool_name: &str,
        input: &JsonValue,
    ) -> Vec<String> {
        let Some(tool) = registry.get(tool_name) else {
            return Vec::new();
        };
        let reach = tool.reaches_tools(input);
        self.waiting_servers_for_reach(tool_name, reach.as_ref())
    }

    /// [`Self::waiting_servers`] with the call's reach already resolved
    /// (upstream `const reach = tool.reachesTools?.(event.input)`): the servers
    /// the reach matches, else every enabled server for the aggregate resource
    /// tools, else only the server that owns the called MCP tool. `None` is
    /// upstream's `undefined` — the tool declares no reach for this call — and
    /// falls through to the resource/owner rules.
    pub fn waiting_servers_for_reach(
        &self,
        tool_name: &str,
        reach: Option<&ToolReach>,
    ) -> Vec<String> {
        if let Some(reach) = reach {
            return self.servers_for_reach(reach);
        }
        if crate::mcp::registry::MCP_RESOURCE_TOOLS.contains(&tool_name) {
            return self
                .enabled_servers()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
        }
        if crate::mcp::registry::is_mcp_tool_name(tool_name) {
            let discovered = self.manager.discovered_tools();
            if let Some(owner) = mcp_tool_owner(&discovered, tool_name) {
                return vec![owner];
            }
        }
        Vec::new()
    }

    /// Await the servers of [`Self::waiting_servers`], so their tools are
    /// registered before the call runs (upstream `waitForServers`).
    ///
    /// The wait is READINESS-CACHED ([`McpManager::ensure_server_ready`]): a
    /// server that is already connected and whose tool list is current — no
    /// `notifications/tools/list_changed` and no reconnect since the last
    /// successful discovery — is skipped without a `tools/list` round trip.
    /// The per-server cache key and invalidation points live in
    /// [`crate::mcp::manager`]; concurrent calls serialize on the per-server
    /// single-flight discovery, and a failed server is returned from a
    /// bounded error backoff instead of paying its connect timeout on every
    /// call. The waits run CONCURRENTLY, so one unreachable server does not
    /// serialize the healthy ones behind it.
    ///
    /// A discovery that actually runs is PUBLISHED
    /// (`McpManager::ensure_server_ready` replaces the server's discovered
    /// snapshot entry and marks the plugin registry dirty when the tool set
    /// changed), so the rebuild the wait hooks anchor right after this loop
    /// (`crate::agent_session::AgentSession::tool_call_wait_hook`, print's
    /// `crate::coding_agent::print::print_tool_call_wait`) registers the
    /// fresh `mcp__*` bridges for the next loadout. A ready server publishes
    /// nothing: its bridges are already registered.
    ///
    /// A JS extension tool's reach hook is a function of the call's input and
    /// lives in QuickJS, so it is evaluated here for THIS call through the
    /// attached runtime (upstream evaluates it in the same `tool_call` handler,
    /// which is in JS); the registry-export snapshot answers when no runtime is
    /// attached or the probe fails.
    ///
    /// Returns the servers that were covered by the wait (observability/tests):
    /// ready servers included, so the set stays the same as
    /// [`Self::waiting_servers`]. pir note: the run's tool list is seeded once
    /// per run (`crate::agent::agent_loop`), so a server discovered here
    /// contributes its tools to the NEXT loadout rebuild, not to the call
    /// already in flight; the awaited connection is what makes that call's
    /// nested MCP dispatches succeed (`McpManager::call_tool` is lazy anyway).
    pub async fn wait_for_tool_call(
        &self,
        registry: &ToolRegistry,
        tool_name: &str,
        input: &JsonValue,
    ) -> Vec<String> {
        // Upstream's `const tool = pi.getAllTools().find(...); if (!tool) return;`
        let Some(tool) = registry.get(tool_name) else {
            return Vec::new();
        };
        let live = self.live_js_reach(tool.as_ref(), tool_name, input).await;
        let reach = live.unwrap_or_else(|| tool.reaches_tools(input));
        let waiting = self.waiting_servers_for_reach(tool_name, reach.as_ref());
        // Publish, not just probe: the wait hook's tail rebuild
        // (`PluginHost::refresh_registry_if_changed`) only re-runs the
        // registration pass when the discovery marked the registry dirty, so
        // a server first reached here (failed session-start discovery, or
        // registered mid-session) needs the snapshot write to have its tools
        // registered. `ensure_server_ready` does that only when it actually
        // discovers; a cached-ready server is a no-op.
        let waits = waiting
            .iter()
            .map(|server| self.manager.ensure_server_ready(server));
        // The waits must not block the call (a dead server never stalls the
        // batch), but a failure must not vanish either: it is recorded on the
        // server's connection state and in `mcp.log` by the manager. The
        // backoff-cached error returns here too, so this is the one place a
        // per-call failure is visible — report it once per distinct message
        // (the diagnostic router collapses repeats).
        let outcomes = futures_util::future::join_all(waits).await;
        for (server, outcome) in waiting.iter().zip(outcomes) {
            if let Err(error) = outcome {
                crate::ext_diag!(
                    "[ext] MCP server \"{}\" is unavailable: {}",
                    server,
                    crate::mcp::manager::bounded_reason(&error.to_string())
                );
            }
        }
        waiting
    }

    /// The live reach of a JS extension tool call (`None` when the tool is not
    /// a JS tool declaring a `reachesTools` hook — then the registry's
    /// synchronous mirror answers — or when the probe could not run).
    pub(crate) async fn live_js_reach(
        &self,
        tool: &dyn AgentTool,
        tool_name: &str,
        input: &JsonValue,
    ) -> Option<Option<ToolReach>> {
        let extension = tool
            .as_any()?
            .downcast_ref::<crate::agent::tool_execution::ExtensionTool>()?;
        if !extension.declares_js_reach() {
            return None;
        }
        let runtime = self.js_handle()?;
        js_call_reach(&runtime, tool_name, input).await.ok()
    }

    /// The attached JS runtime handle, when extensions are loaded.
    pub(crate) fn js_handle(&self) -> Option<crate::extensions::ExtensionHandle> {
        self.js
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
