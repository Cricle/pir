use super::*;

impl McpSessionState {
    pub(crate) fn new() -> Self {
        Self {
            context: RwLock::new(None),
            auto_enable_codemode: AtomicBool::new(true),
            builtin_tools: AtomicBool::new(true),
            server_builtin_tools: RwLock::new(BTreeMap::new()),
            discovery: Mutex::new(DiscoveryOwnership::default()),
            bridge_owned: Mutex::new(BTreeSet::new()),
            overrides: RwLock::new(BTreeMap::new()),
            overridden: RwLock::new(Vec::new()),
            startup_report: RwLock::new(None),
            project_config: RwLock::new(None),
        }
    }

    /// The trusted project's `mcp.json` path, where `/mcp` saves project
    /// overrides (upstream `projectConfig`); `None` for an untrusted project.
    pub(crate) fn project_config(&self) -> Option<std::path::PathBuf> {
        self.project_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record the trusted project's `mcp.json` path for the manager's
    /// project-override actions.
    pub(crate) fn set_project_config(&self, path: Option<std::path::PathBuf>) {
        *self
            .project_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    pub(crate) fn auto_enable_codemode(&self) -> bool {
        self.auto_enable_codemode.load(Ordering::SeqCst)
    }

    /// The effective `builtinTools` flag (default `true`): a server without
    /// an explicit `exposure` defaults to `direct`.
    pub(crate) fn builtin_tools(&self) -> bool {
        self.builtin_tools.load(Ordering::SeqCst)
    }

    /// Whether the `builtinTools` default applies to `server`: the per-file
    /// applicability recorded by the config pass, else the file-level flag
    /// (extension registrations have no file shape of their own).
    pub(crate) fn builtin_tools_for(&self, server: &str) -> bool {
        self.server_builtin_tools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(server)
            .copied()
            .unwrap_or_else(|| self.builtin_tools())
    }

    /// The context bound by [`AgentPlugin::on_context`], if any.
    pub(crate) fn context(&self) -> Option<PluginContext> {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn override_for(&self, name: &str) -> Option<ServerOverride> {
        self.overrides
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .copied()
    }

    /// Merge one session-only change into the server's override (creating it
    /// when absent). Used for the extension-registered servers, which have no
    /// file to persist to.
    pub(crate) fn update_override(&self, name: &str, update: impl FnOnce(&mut ServerOverride)) {
        let mut overrides = self
            .overrides
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let patch = overrides.entry(name.to_owned()).or_default();
        update(patch);
        let empty = !patch.removed && patch.enabled.is_none() && patch.exposure.is_none();
        if empty {
            overrides.remove(name);
        }
    }

    pub(crate) fn clear_override(&self, name: &str) {
        self.overrides
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }

    /// Replace the shadowed-extension lines (upstream `overridden`),
    /// rebuilt by every JS-def pass.
    pub(crate) fn set_overridden(&self, lines: Vec<String>) {
        *self
            .overridden
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = lines;
    }

    /// The shadowed-extension lines of the latest JS-def pass.
    pub(crate) fn overridden(&self) -> Vec<String> {
        self.overridden
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Resolve a bare manager snapshot into this plugin's status surface: the
    /// per-server `builtinTools` applicability (only this cell knows that a
    /// legacy flat file's servers keep upstream's `codemode` while a wrapper
    /// file's follow the flag) and the `overridden` lines.
    pub(crate) fn enrich(&self, snapshot: &mut McpStatusSnapshot) {
        let applicability = self
            .server_builtin_tools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fallback = self.builtin_tools();
        for server in &mut snapshot.servers {
            server.builtin_tools = applicability.get(&server.name).copied().unwrap_or(fallback);
            server.exposure = server.config.effective_exposure(server.builtin_tools);
        }
        snapshot.overridden = self.overridden();
    }

    /// Recompute and (when needed) apply the session's discovery activation.
    ///
    /// Returns the resulting active set, or `None` before a context is bound
    /// (a standalone [`crate::plugins::PluginHost`] has no session to write).
    ///
    /// Reads the **effective** active set from the bound session service, so
    /// the write is a union: `--tools`, the JS `setActiveTools` store and the
    /// session cell are all preserved. The write only happens when the set
    /// actually changes, so repeated rebuilds neither churn the loadout cache
    /// nor duplicate entries.
    ///
    /// For a **default-tools** session ([`SessionService::uses_default_tools`])
    /// the server's DIRECT-exposure bridges are unioned in as well: upstream
    /// activates `direct` tools on registration, and a JS `setActiveTools`
    /// snapshot written by an unrelated extension (an extension reload's own
    /// tool list) names only that extension's tools. Without the union the
    /// connected server's registered `mcp__*` bridges stayed inactive, so every
    /// MCP call failed with "Tool not found" until something rewrote the store.
    /// An explicit `--tools`/`--no-tools` selection is authoritative and gets
    /// nothing added.
    ///
    /// The union is PRUNABLE: the names it materializes into the cell are
    /// owned by this plugin ([`McpSessionState::bridge_owned`]) and removed
    /// again when the bridge stops qualifying — its server is disabled or
    /// removed, its configured exposure no longer resolves to `direct`
    /// (upstream `setExposure` filters exactly those out of the active set), or
    /// a default-tools exclusion matches it (upstream consults
    /// `_excludedTools` at registration time). Without the prune a stale
    /// `mcp__docs__*` name stayed DECLARED after `/mcp disable docs` and every
    /// call failed with [`crate::mcp::error::McpError::ServerDisabled`].
    /// Whether this plugin currently owns any name in the session's active
    /// set — an auto-activated discovery tool or a direct bridge it unioned
    /// in. With no ownership and no configured server, [`Self::recompute`]
    /// cannot write the set (nothing to add, nothing to prune).
    pub(crate) fn owns_active_names(&self) -> bool {
        let discovery_owned = {
            let discovery = self
                .discovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            discovery.codemode == DiscoveryToolOwnership::Owned
                || discovery.tool_search == DiscoveryToolOwnership::Owned
        };
        discovery_owned
            || !self
                .bridge_owned
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    pub(crate) fn recompute(&self, manager: &McpManager) -> Option<Vec<String>> {
        let context = self.context()?;
        let session = context.session()?;
        let active: Vec<String> = session
            .active_tools()
            .iter()
            .map(|name| name.to_string())
            .collect();
        // Fast path: with no configured server AND no activation this plugin
        // owns, this pass cannot change the active set. Both discovery gates
        // are false (no enabled exposure), the default-tools bridge union is
        // empty (no registry entry can qualify), and no owned name needs
        // pruning — so return without materializing the session's tool
        // surface. `all_tools()` builds the merged typed definitions and
        // caches them; at build time it is pure startup cost when no MCP
        // server exists (measured: ~17.6 KB live).
        if manager.registry().list().is_empty() && !self.owns_active_names() {
            return Some(active);
        }
        let tools = session.all_tools();
        let exposures: Vec<McpExposure> = manager
            .registry()
            .list()
            .into_iter()
            .filter(|entry| entry.config.is_enabled())
            .flat_map(|entry| {
                configured_exposures_with_builtin_tools(
                    &entry.config,
                    self.builtin_tools_for(&entry.name),
                )
            })
            .collect();
        let needs_codemode = exposures.contains(&McpExposure::Codemode);
        let needs_tool_search = exposures.contains(&McpExposure::Deferred);
        // A `--exclude-tools` / `-name` exclusion outranks discovery
        // activation: upstream resolves `_excludedTools` at registration, so
        // the excluded tool is not registered at all and `has_*` is false.
        let discovery_exclusions: Vec<String> = session
            .default_tool_exclusions()
            .iter()
            .map(|name| name.to_string())
            .collect();
        let discovery_excluded = |name: &str| {
            crate::coding_agent::tool_selection::tool_excluded_by(&discovery_exclusions, name)
        };
        // Upstream never activates another extension's same-named tool: the
        // registered tool must declare a reach (`reachesTools`).
        let declares_reach = |name: &str| {
            tools
                .iter()
                .any(|tool| tool.name == name && tool.reaches_tools.is_some())
        };
        let has_codemode = declares_reach(crate::plugins::builtin::CODEMODE_TOOL_NAME)
            && !discovery_excluded(crate::plugins::builtin::CODEMODE_TOOL_NAME);
        let has_tool_search = declares_reach(crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME)
            && !discovery_excluded(crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME);
        let mut next = active.clone();
        let mut bridge_owned = self
            .bridge_owned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Direct-exposure bridges activate on registration (upstream), so a
        // default-tools session keeps them active even when an extension's
        // `setActiveTools` snapshot enumerates only its own tools. This is the
        // source-distinguishing half of the rule: an explicit `--tools` /
        // `--no-tools` selection stays exactly as chosen. The session applies
        // the same union to its resolution and run registry
        // ([`AgentSession::resolve_active_override`]), so the names written
        // here are always resolvable; writing them keeps the cell (the winning
        // store) in step with what the loadout already sees.
        if session.uses_default_tools() {
            let exclusions: Vec<String> = session
                .default_tool_exclusions()
                .iter()
                .map(|name| name.to_string())
                .collect();
            let registered: BTreeSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
            let registered_direct: BTreeSet<&str> = tools
                .iter()
                .filter(|tool| tool.exposure == ToolExposure::Direct.as_str())
                .map(|tool| tool.name.as_str())
                .collect();
            let eligible =
                self.direct_bridge_names(manager, &registered, &registered_direct, &exclusions);
            // Remove the bridges this plugin previously unioned when they no
            // longer qualify. A name the user/another extension placed in the
            // set is NOT owned (it was never added here), so it survives; the
            // solver's direct-bridge union
            // ([`crate::agent_session::tools::mcp_direct_tool_names_for`])
            // applies the same eligibility, so a re-read cannot resurrect the
            // pruned name either.
            bridge_owned.retain(|name| {
                if eligible.contains(name) {
                    return true;
                }
                next.retain(|active| active != name);
                false
            });
            // Keep every eligible bridge active and record ownership: the cell
            // only holds names, so this set is the plugin's memory of which
            // ones it may prune later.
            for name in eligible {
                if !next.iter().any(|active| active == &name) {
                    next.push(name.clone());
                }
                bridge_owned.insert(name);
            }
        } else {
            // An explicit selection is authoritative: nothing is added and
            // nothing is removed. Ownership from a previous default-tools
            // binding (a rebind) is released without touching the names.
            bridge_owned.clear();
        }
        drop(bridge_owned);
        {
            let mut ownership = self
                .discovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ownership.codemode.reconcile(
                &mut next,
                crate::plugins::builtin::CODEMODE_TOOL_NAME,
                needs_codemode && self.auto_enable_codemode() && has_codemode,
            );
            ownership.tool_search.reconcile(
                &mut next,
                crate::plugins::builtin::TOOL_SEARCH_TOOL_NAME,
                needs_tool_search && has_tool_search,
            );
        }
        // Stable set: first occurrence wins, so a duplicate already in the
        // session's set is not carried forward.
        let mut seen = BTreeSet::new();
        next.retain(|name| seen.insert(name.clone()));
        if next != active {
            let names: Vec<Arc<str>> = next.iter().map(|name| Arc::from(name.as_str())).collect();
            session.set_active_tools(&names);
        }
        Some(next)
    }

    /// The direct-exposure bridge names the manager's ENABLED servers resolve
    /// right now, restricted to the registered tool surface and the
    /// default-tools exclusions.
    ///
    /// The exposure is resolved from each live ENTRY exactly like the
    /// registration pass ([`McpServerConfig::effective_tool_exposure`] with the
    /// server's `builtinTools` default), not from the registered tool's
    /// exposure: `/mcp disable` and `/mcp setExposure` update the entry and
    /// recompute BEFORE the next registry rebuild re-registers the bridges, and
    /// pruning must happen in that same step (upstream `hideTools` /
    /// `setExposure`). The registered-name gate preserves "activation happens
    /// on registration": a discovered tool the current registry does not carry
    /// yet is not activated early.
    ///
    /// A disabled server contributes nothing even though its discovered
    /// snapshot entry survives the disconnect (disabling does not forget), and
    /// a default-tools exclusion (exact name or `*` pattern, upstream
    /// `_excludedTools`) removes a bridge discovered after the selection was
    /// resolved.
    pub(crate) fn direct_bridge_names(
        &self,
        manager: &McpManager,
        registered: &BTreeSet<&str>,
        registered_direct: &BTreeSet<&str>,
        exclusions: &[String],
    ) -> BTreeSet<String> {
        let mut eligible = BTreeSet::new();
        let discovered = manager.discovered_tools();
        for entry in manager.registry().list() {
            if !entry.config.is_enabled() {
                continue;
            }
            let Some(tools) = discovered.get(&entry.name) else {
                // No discovery snapshot: a bridge registered for this server
                // by ANOTHER registration path (an extension's `registerTool`,
                // the unit fixtures). Its registered `direct` exposure is the
                // only exposure fact, exactly like the namespace-based union
                // this replaces; the config cannot describe a tool it never
                // listed.
                let namespace = crate::mcp::registry::mcp_namespace(&entry.name);
                for name in registered_direct {
                    if name
                        .strip_prefix(namespace.as_str())
                        .is_some_and(|rest| rest.starts_with("__"))
                        && !crate::coding_agent::tool_selection::tool_excluded_by(exclusions, name)
                    {
                        eligible.insert((*name).to_owned());
                    }
                }
                continue;
            };
            let builtin_tools = self.builtin_tools_for(&entry.name);
            let tool_names: Vec<String> = tools.iter().map(|tool| tool.tool.name.clone()).collect();
            let assigned = crate::mcp::registry::assign_mcp_tool_names(&entry.name, &tool_names);
            for (discovered, assigned) in tools.iter().zip(assigned) {
                if entry
                    .config
                    .effective_tool_exposure(&discovered.tool.name, builtin_tools)
                    != McpExposure::Direct
                {
                    continue;
                }
                if !registered.contains(assigned.as_str()) {
                    continue;
                }
                if crate::coding_agent::tool_selection::tool_excluded_by(exclusions, &assigned) {
                    continue;
                }
                eligible.insert(assigned);
            }
        }
        eligible
    }
}
