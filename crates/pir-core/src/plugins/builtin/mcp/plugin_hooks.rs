use super::*;

impl AgentPlugin for McpPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    /// The `mcp` builtin's handle seam, routed through the generic
    /// [`AgentPlugin::on_runtime_attached`] hook instead of a host-side
    /// downcast: `register()` reads the handle for `pi.registerMcpServer`
    /// definitions, so it must be attached before registration.
    fn on_runtime_attached(&self, js: Option<crate::extensions::ExtensionHandle>) {
        self.attach_js(js);
    }

    fn mcp_capability(&self) -> Option<&dyn crate::plugins::capabilities::McpCapability> {
        Some(self)
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // Server sources: global + trust-gated project mcp.json, then JS
        // registrations. The config pass re-registers ONLY content changes:
        // this method runs on every registry rebuild, and re-registering an
        // unchanged entry would queue a fabricated `replaced`
        // `mcp_servers_change` per server per rebuild (see
        // [`Self::sync_config_files`]).
        //
        // The plugin's ONE resolved agent directory: not a live environment
        // read, so config discovery and the manager's log/credential paths can
        // never come from different directories (env audit §D5). A moved
        // `PIR_AGENT_DIR` is reported by `sync_config_files` and adopted by
        // `on_reload`, never followed in place.
        let requested_agent_dir = self.resolved_agent_dir();
        let cwd = self.manager.cwd().to_path_buf();
        // The trust anchor is the SAME root the config pass will read from:
        // asking the manager keeps it from following a live `PIR_AGENT_DIR`
        // read the manager rejected (its log and credential store stay on the
        // construction-time root). Identical to the live value when nothing
        // moved; a rootless manager still follows the request.
        let root = self.manager.resolve_config_root(&requested_agent_dir);
        // `resolve_cwd_trust` applies the run's PINNED decision first (the
        // startup gate's `--approve`/`--no-approve`), so a resolved denial
        // cannot be reopened by `PIR_TRUST_PROJECT=1` or an old trust entry
        // when the project `mcp.json` is loaded.
        let trusted = crate::config::trust::resolve_cwd_trust(&cwd, &root);
        let config_changed = self.sync_config_files(trusted);
        *self
            .config_changed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config_changed;
        if let Some(js) = self
            .js
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            self.apply_js_server_defs(&js.mcp_server_defs());
        }

        // The `/mcp` command claim (upstream `pi.registerCommand("mcp", ...)`,
        // index.ts:1258): it makes the builtin replaceable by a JS extension
        // registering the same command. The handler carries upstream's
        // subcommands (`login`/`logout`/`reconnect`) and opens the interactive
        // manager in the TUI; `on_context` attaches the argument completions
        // (upstream `getArgumentCompletions`), which need the host-scoped
        // completion service and therefore cannot be registered here.
        let manager = Arc::clone(&self.manager);
        let state = Arc::clone(&self.state);
        // The handler carries the same resolution the pass above used, so the
        // `/mcp enable` restore path reads the manager's root rather than a
        // fresh environment value. A reload re-registers this command with the
        // re-rooted directory.
        let agent_dir = self.resolved_agent_dir();
        // Captured OUTSIDE the closure: reading `self` inside it would tie the
        // handler to `&self`'s lifetime, and a `CommandHandler` must be
        // `'static`.
        let env_scoped_agent_dir = self.env_scoped_agent_dir;
        let handler: crate::plugins::CommandHandler = Arc::new(move |args: &str| {
            let manager = Arc::clone(&manager);
            let state = Arc::clone(&state);
            let agent_dir = agent_dir.clone();
            let args = args.to_owned();
            Box::pin(async move {
                run_mcp_command(&manager, &state, &agent_dir, env_scoped_agent_dir, &args).await
            })
        });
        ctx.register_command_full(
            "mcp",
            Some("Manage MCP servers: sign in, reconnect, enable or disable, and change exposure"),
            Some("[status|login|logout|enable|disable|expose]"),
            true,
            Some(crate::plugins::CommandBackend::Rust(handler)),
        );

        // Discovered tools (empty until a server connected) become registry
        // tools; a later rebuild after discovery picks them up. Names are
        // assigned per server with order-independent collision handling.
        // A server the passes above REMOVED has no snapshot entry left (the
        // removal released it), so its bridges are gone with this rebuild; a
        // server they ADDED has none yet, and one they CHANGED still carries
        // the previous discovery until the rebuild-tail flush
        // ([`Self::reconcile_config_servers`]) re-discovers it. The
        // registry-membership check below covers the removal whose release a
        // concurrent publication raced.
        for (server, tools) in self.manager.discovered_tools() {
            // A snapshot entry whose server is not in the registry is a
            // leftover of a removal (a publication that landed after
            // `McpManager::forget_discovered`): registering its bridges would
            // resurrect a removed server for the session. Registry entries
            // persist for disabled servers, so only a genuinely removed name
            // is skipped here; the concurrent-publish race itself is not
            // addressed at this point.
            let Some(entry) = self.manager.registry().get(&server) else {
                continue;
            };
            // Resolve each tool's exposure against the entry's CURRENT config
            // and the file-level `builtinTools` default: the manager's
            // snapshot carries upstream's `codemode` default, which the
            // `builtinTools` flag may have replaced with `direct`.
            let builtin_tools = self.state.builtin_tools_for(&server);
            let server_names: Vec<String> =
                tools.iter().map(|tool| tool.tool.name.clone()).collect();
            let assigned = crate::mcp::registry::assign_mcp_tool_names(&server, &server_names);
            for (discovered, registered) in tools.into_iter().zip(assigned) {
                // A disabled server's tools stay REGISTERED but hidden
                // (upstream `hideTools`): the snapshot entry survives the
                // disconnect, so without this the bridges would keep their
                // exposure — declaring (and calling) tools of a server the
                // user turned off. A re-enable restores the configured
                // exposure on the next rebuild (the discovery snapshot is
                // retained).
                let exposure = if entry.config.is_enabled() {
                    entry
                        .config
                        .effective_tool_exposure(&discovered.tool.name, builtin_tools)
                } else {
                    McpExposure::Hidden
                };
                ctx.register_tool(Arc::new(McpToolBridge::with_effective_exposure(
                    self.manager.clone(),
                    discovered,
                    registered,
                    exposure,
                )));
            }
        }

        // The aggregate resource tools (upstream `syncResourceTools`): always
        // registered, with the widest base exposure among the servers that
        // currently offer resources and `hidden` (registered but unreachable)
        // while none does.
        let exposure = self.resource_tool_exposure();
        for kind in [
            McpResourceToolKind::ListResources,
            McpResourceToolKind::ListResourceTemplates,
            McpResourceToolKind::ReadResource,
        ] {
            ctx.register_tool(Arc::new(McpResourceTool::new(
                self.manager.clone(),
                kind,
                exposure,
            )));
        }
        // Re-run the discovery activation against the pass that just ran:
        // `register()` is a rebuild point, and a server enabled/disabled/
        // removed by an `mcp.json` edit (or by a `/reload`) must move the
        // active set with it. The bound context is only present after host
        // construction — `on_context` performs the initial activation.
        self.recompute_discovery_activation();
        Ok(())
    }

    /// Capture the bound session context so the plugin can write the active
    /// set through [`SessionService::set_active_tools`]
    /// ([`crate::plugins::services::SessionService`]) and recompute the
    /// discovery activation before the first loadout.
    ///
    /// The clone is cheap and the session service holds a `Weak` handle to the
    /// session, so this adds no cycle. Binding is the documented invalidation
    /// point (`/reload`, `newSession`, `fork`, ...): the fresh context replaces
    /// the stale one and the activation is recomputed against the new session.
    fn on_context(&self, ctx: &PluginContext) {
        *self
            .state
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
        // Upstream attaches `getArgumentCompletions` to `registerCommand`; the
        // native face keeps one provider per command name in the host-scoped
        // completion registry (first registration wins, so a rebind is
        // idempotent). Registered here rather than in `register()` because the
        // service only exists once a context is bound.
        if let Some(completions) = ctx.completions() {
            completions.register_argument(
                "mcp",
                Arc::new(McpArgumentCompletions {
                    manager: Arc::clone(&self.manager),
                    state: Arc::clone(&self.state),
                }),
            );
        }
        self.recompute_discovery_activation();
    }

    fn events(&self) -> EventInterest {
        // The only event with plugin work is `session_start` (the discovery
        // connect that publishes the servers' tools). The `mcp_servers_change`
        // flush is anchored to the registry rebuild that queues the change
        // (`PluginHost::refresh_registry_if_changed` / `PluginHost::reload`
        // call [`Self::flush_server_changes`]; the refresh tail also flushes
        // the entries queued at host build after the first `session_start`).
        // A wildcard interest here would make `PluginHost::has_handlers` true
        // for every event in the session — turning every caller's
        // "no consumer, skip the emission" gate into a no-op — for work that
        // no longer rides the event dispatch.
        EventInterest::List(vec!["session_start".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            // Cheap gate first: `session_start` is the only inbound event the
            // plugin handles (its declared interest). The host fans every
            // event out to every native plugin, so without this check
            // `input`, `tool_result`, `message_update`, ... each paid
            // `refresh_resource_servers` (connection + registry snapshots).
            // Returning before any lock keeps unrelated events at one string
            // comparison.
            if event.name.as_ref() != "session_start" {
                return PluginEventOutcome::None;
            }
            // `/reload` is a TEARDOWN, not a first use.
            // `PluginHost::reload` emits `session_start {reason: "reload"}`
            // right after the `on_reload` pass, whose `McpManager::re_root`
            // already ran `McpManager::shutdown`: every connection was closed
            // precisely so no live transport keeps logging to (or refreshing
            // credentials from) the directory the reload left behind.
            // Re-discovering here would rebuild the children that teardown
            // just killed before anything asked for them, so `reload()` would
            // hand back a manager whose connections are live again and the
            // teardown would be unobservable.
            //
            // Staying lazy costs nothing: the discovered snapshot survives the
            // teardown, so the `mcp__*` bridges stay registered and the next
            // tool call (or wait hook) connects from the reloaded entry. The
            // ONE case that must reconnect eagerly is an entry the reload's
            // config pass added or changed: the previous connection was built
            // from an entry that no longer applies, and the rebuild tail
            // (`flush_server_changes` -> `reconcile_config_servers`) releases
            // and re-discovers it.
            let is_reload_start = event.str_field("reason") == Some("reload");
            if !is_reload_start {
                // First use: connect the configured servers and refresh the
                // discovered tool snapshot (the host rebuilds the registry
                // after this dispatch when the tool set changed). The refresh
                // tail flushes the `mcp_servers_change` entries queued at host
                // build, so no flush happens here — a flush inside the dispatch
                // could not reach the native fan-out (the plugin holds no host
                // handle) and would split the two faces.
                //
                // BOUNDED (upstream `waitForDirectServers`' 10 s
                // `DEFAULT_STARTUP_WAIT_MS`, index.ts:93,1157-1174): the first
                // prompt cannot block on a server that never answers. The
                // per-server timeout still applies; a server still connecting
                // when the aggregate budget elapses is cancelled, reported as
                // pending, and retried by the manager's background continuation.
                let report = self.manager.discover_all_bounded(self.startup_budget).await;
                self.report_startup_problems(&report);
                *self
                    .state
                    .startup_report
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report);
                // Upstream `reportProblems` (index.ts:646-659): one warning
                // after startup listing the servers that need the user, ending
                // in the exact remedy pointer `Run /mcp to fix.`.
                self.report_problems().await;
            }
            // The resource tools' exposure is derived from the servers that
            // have resources (upstream `syncResourceTools` on connection
            // changes); refresh before the host's post-dispatch rebuild so
            // this dispatch's connections are reflected in the registration
            // pass that follows.
            self.refresh_resource_servers().await;
            PluginEventOutcome::None
        })
    }

    fn on_shutdown(&self) -> PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.manager.shutdown().await;
            Ok(())
        })
    }

    fn on_reload(&self) -> PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            // Reload is the ONE place a changed agent directory takes effect.
            // Resolve it once, then move BOTH faces from the same value: the
            // manager keeps its shutdown-first teardown and swaps its config
            // root, log and OAuth store as one unit, and this plugin's stored
            // directory (read by the registry rebuild that follows this hook)
            // gets the same resolution. Neither face can be left on the old
            // directory while the other serves the new one.
            //
            // Only an ENV-SCOPED plugin (built by `new()`) can MOVE its root
            // just by reading the environment. A caller that named its
            // directory (`McpPlugin::with_cwd`) keeps that directory unless it
            // states a new one through `set_reload_agent_dir` —
            // re-resolving would silently move an isolated session onto the
            // ambient agent dir (and its `mcp.json`) on the first reload.
            //
            // Either way the reload keeps its historical teardown semantics:
            // `re_root` shuts every drained connection down FIRST and leaves
            // the log writer intact for a same-directory call, so the caller's
            // config pass below re-discovers against the same root with no live
            // transport pinning it.
            let explicit = self
                .reload_agent_dir
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let agent_dir = match explicit {
                Some(dir) => dir,
                None if self.env_scoped_agent_dir => crate::coding_agent::context::agent_dir(),
                None => self
                    .agent_dir
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            };
            self.manager.re_root(&agent_dir).await;
            *self
                .agent_dir
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = agent_dir;
            Ok(())
        })
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// Factory for [`super::builtin::BUILTIN_EXTENSION_FACTORIES`].
pub fn new_mcp_plugin() -> Arc<dyn AgentPlugin> {
    Arc::new(McpPlugin::new())
}

/// The `mcp` builtin's host capability (see
/// [`super::capabilities::McpCapability`]).
impl crate::plugins::capabilities::McpCapability for McpPlugin {
    fn mcp_manager_handle(&self) -> crate::plugins::host::McpManagerHandle {
        Arc::clone(&self.manager)
    }

    fn flush_mcp_server_changes<'a>(
        &'a self,
        host: &'a crate::plugins::PluginHost,
    ) -> crate::plugins::PluginFuture<'a, ()> {
        Box::pin(async move {
            self.flush_server_changes(host).await;
        })
    }

    fn discovery_activation(
        &self,
        registry: &crate::agent::tool_execution::ToolRegistry,
        active: &[String],
    ) -> DiscoveryActivation {
        McpPlugin::discovery_activation(self, registry, active)
    }

    fn refresh_resource_servers(&self) -> crate::plugins::PluginFuture<'_, bool> {
        Box::pin(async move { McpPlugin::refresh_resource_servers(self).await })
    }

    fn wait_for_tool_call<'a>(
        &'a self,
        registry: &'a crate::agent::tool_execution::ToolRegistry,
        tool_name: &'a str,
        input: &'a serde_json::Value,
    ) -> crate::plugins::PluginFuture<'a, Vec<String>> {
        Box::pin(
            async move { McpPlugin::wait_for_tool_call(self, registry, tool_name, input).await },
        )
    }

    fn prompt_section(&self) -> Option<String> {
        McpPlugin::prompt_section(self)
    }
}

// ---------------------------------------------------------------------------
// Reach-driven server readiness (upstream `extensions/mcp/index.ts`)
// ---------------------------------------------------------------------------
//
// A tool that reaches other tools declares it on its definition
// (`reachesTools`, the Rust mirror is [`AgentTool::reaches_tools`]): `codemode`
// names the tools a script may call, `tool_search` reaches every tool. The MCP
// side reads that declaration to
//
//   - wait for the servers a call may reach, so their tools are registered
//     before the call runs (upstream `tool_call` handler, index.ts:1191-1209),
//     and
//   - activate the discovery tool a server's configured exposure asks for
//     (upstream `ensureDiscoveryActive`, index.ts:498-537): `codemode` for
//     `codemode` exposure, `tool_search` for `deferred`.
//
// Both decisions live here (the MCP side, as upstream) and are pure functions
// of the tool registry plus the server registry, so a host can call them
// without the plugin owning the session's activation store. The consumers in
// pir are the session host / tool-call gate; see the `UPDATING.md` ledger (D23) for the
// wiring status.
