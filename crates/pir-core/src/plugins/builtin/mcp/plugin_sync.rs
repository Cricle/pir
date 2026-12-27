use super::*;

impl McpPlugin {
    /// Register the servers of the global + (trust-gated) project `mcp.json`
    /// files, re-registering (and thereby queueing a `mcp_servers_change`)
    /// ONLY entries whose content actually differs from the registered one,
    /// and UNREGISTERING entries whose file definition disappeared since the
    /// previous pass.
    ///
    /// pir re-runs every plugin's `register()` on each registry rebuild, and
    /// `McpManager::load_config_files` registers every file entry
    /// unconditionally — so every rebuild queued a fabricated `replaced`
    /// change per configured server. Later files win per server name
    /// (project over global), so the desired entry is resolved per name
    /// first and an unchanged final entry never touches the registry.
    ///
    /// The removal pass is what keeps a DELETED `mcp.json` entry from
    /// shadowing a same-name JS registration forever: a stale config entry
    /// stays `GlobalConfig`/`ProjectConfig`-sourced in the registry, so the
    /// JS pass ([`Self::apply_js_server_defs`]) would treat it as the
    /// winning config source and skip the JS registration on every rebuild
    /// (upstream re-reading `mcp.json` simply loses the server). Only
    /// config-sourced entries are removed here — extension-sourced names are
    /// the JS pass's own bookkeeping — and the removed name is re-registered
    /// by the JS pass in the SAME rebuild when a JS def still claims it
    /// (upstream `unregisterMcpServer` + re-register).
    ///
    /// Both passes also release the manager state derived from the entry they
    /// dropped or replaced, because a rebuild happens mid-session:
    ///
    /// - a REMOVED entry's discovered snapshot entry is dropped here
    ///   ([`McpManager::forget_discovered`]) — the registration pass at the
    ///   end of [`Self::register`] reads the snapshot, so the removed
    ///   server's `mcp__*` bridges are gone with this rebuild instead of
    ///   being re-registered from a stale snapshot — and its live connection
    ///   is queued for release ([`ConfigServerFollowUp`], applied at the
    ///   rebuild tail);
    /// - an ADDED or CHANGED entry is queued for release + re-discovery: its
    ///   live connection was created from the OLD entry (so the new command /
    ///   env / headers would never be used, and a re-added entry would run
    ///   the removed one's command), and the re-discovery republishes the
    ///   tools of the current entry — marking the registry dirty when they
    ///   differ, so the next rebuild point registers bridges that match the
    ///   file. The FIRST pass queues no such re-discovery: its entries are
    ///   the session's initial configuration, already covered by the
    ///   session-start discovery and the lazy wait hooks.
    ///
    /// Returns the names actually (re)registered by this pass; the caller
    /// stores them for the JS pass ([`Self::config_changed`]).
    ///
    /// The directory read here is the plugin's OWN resolution
    /// ([`Self::resolved_agent_dir`]), never a fresh environment read: the
    /// documents come from [`McpManager::load_config_documents`] rooted at the
    /// same directory the manager's log and OAuth credential store were
    /// derived from. A live `PIR_AGENT_DIR` that differs is reported in the
    /// diagnostics, retained by [`McpManager::set_config_errors`] and written
    /// to the manager log, instead of silently discovering servers from a
    /// second directory; it takes effect through [`AgentPlugin::on_reload`],
    /// which re-roots the manager and updates this resolution together.
    pub(crate) fn sync_config_files(&self, project_trusted: bool) -> BTreeSet<String> {
        // The global-vs-project classification must name the file the manager
        // actually loaded, so the root it resolved decides both.
        let resolved_agent_dir = self.resolved_agent_dir();
        let root = self.manager.resolve_config_root(&resolved_agent_dir);
        let global_path = crate::config::mcp::global_mcp_path(&root);
        // Where `/mcp` saves project overrides: the trusted project's
        // `mcp.json` even before the file exists (upstream `projectConfig` is
        // the path whenever the project is trusted, index.ts:308-311).
        self.state.set_project_config(
            project_trusted.then(|| crate::config::mcp::project_mcp_path(self.manager.cwd())),
        );
        let (loaded, diagnostics) = self
            .manager
            .load_config_documents(&resolved_agent_dir, project_trusted);
        // The top-level `autoEnableCodemode` (upstream `loadMcpConfig` reads
        // both files into one state, so the project value overrides the
        // global one; a file without the flag keeps what came before, and no
        // file at all keeps the default `true`).
        let mut auto_enable_codemode = true;
        for file in &loaded {
            if let Some(value) = file.auto_enable_codemode {
                auto_enable_codemode = value;
            }
        }
        self.state
            .auto_enable_codemode
            .store(auto_enable_codemode, Ordering::SeqCst);
        // The top-level `builtinTools` (pir-specific, default true): same
        // merge as `autoEnableCodemode` — the project file overrides the
        // global one, a file without the flag keeps what came before, and no
        // file at all keeps the default `true`.
        let mut builtin_tools = true;
        for file in &loaded {
            if let Some(value) = file.builtin_tools {
                builtin_tools = value;
            }
        }
        self.state
            .builtin_tools
            .store(builtin_tools, Ordering::SeqCst);
        let mut desired: std::collections::BTreeMap<String, McpServerEntry> =
            std::collections::BTreeMap::new();
        // The load problems of every file, formatted like
        // [`McpManager::load_config_files`] (upstream `configErrors`), retained
        // by the manager so a status snapshot can report them. The manager's
        // own diagnostics (a divergent request) come first, then this plugin's
        // live-env divergence line, then the per-file problems in file order.
        let mut config_errors: Vec<String> = diagnostics;
        if let Some(line) = divergent_live_dir_line(&root, self.env_scoped_agent_dir) {
            self.manager.log().write_event("(config)", &line);
            config_errors.push(line);
        }
        // Per-server `builtinTools` applicability (see
        // [`McpSessionState::server_builtin_tools`]): wrapper-shaped files
        // contribute the merged flag, legacy flat files `false`.
        let mut server_builtin_tools: BTreeMap<String, bool> = BTreeMap::new();
        for file in loaded {
            let is_global = file.path == global_path;
            for error in &file.errors {
                let text = format!("{}: {error}", file.path.display());
                self.manager.log().write_event("(config)", &text);
                config_errors.push(text);
            }
            let source = if is_global {
                McpServerSource::GlobalConfig(file.path.clone())
            } else {
                McpServerSource::ProjectConfig(file.path.clone())
            };
            let applies = file.wrapper_shape && builtin_tools;
            for (name, config) in file.servers {
                server_builtin_tools.insert(name.clone(), applies);
                desired.insert(
                    name.clone(),
                    McpServerEntry {
                        name,
                        config,
                        source: source.clone(),
                    },
                );
            }
        }
        self.manager.set_config_errors(config_errors);
        *self
            .state
            .server_builtin_tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = server_builtin_tools;
        // `/mcp` session overrides ride on top of the files (a toggle must not
        // be undone by this pass on the next rebuild). A removal leaves the
        // name out of `desired`, so the removal pass below unregisters it.
        let overrides = self
            .state
            .overrides
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for (name, patch) in &overrides {
            if patch.removed {
                desired.remove(name);
                continue;
            }
            let Some(entry) = desired.get_mut(name) else {
                continue;
            };
            if let Some(enabled) = patch.enabled {
                entry.config = config_with_enabled(&entry.config, enabled);
            }
            if let Some(exposure) = patch.exposure {
                entry.config = config_with_exposure(&entry.config, exposure);
            }
        }
        // Entries whose file definition disappeared since the previous pass:
        // unregister them before anything else, so a JS registration of the
        // same name (the JS pass below, same rebuild) is not blocked by the
        // stale config source. The unregister queues the `unregistered`
        // change event; a name that is both config-sourced and still desired
        // is untouched (the change loop replaces it when its content
        // changed). The manager state derived from the deleted entry is
        // released with it (see the doc comment): the snapshot entry now, the
        // connection at the rebuild tail.
        let mut follow_up = ConfigServerFollowUp::default();
        for entry in self.manager.registry().list() {
            let config_sourced = matches!(
                &entry.source,
                McpServerSource::GlobalConfig(_) | McpServerSource::ProjectConfig(_)
            );
            if !config_sourced || desired.contains_key(&entry.name) {
                continue;
            }
            self.manager
                .log()
                .write_event(&entry.name, "unregistered: removed from mcp.json");
            self.manager.registry().unregister(&entry.name);
            self.manager.forget_discovered(&entry.name);
            follow_up.mark_removed(&entry.name);
        }
        let mut changed = BTreeSet::new();
        for (name, entry) in desired {
            let unchanged = self.manager.registry().get(&name).is_some_and(|existing| {
                existing.config == entry.config && existing.source == entry.source
            });
            // Identical to the registered entry: no register call, so no
            // change event — the rebuild stays silent.
            if unchanged {
                continue;
            }
            let path = match &entry.source {
                McpServerSource::GlobalConfig(path) | McpServerSource::ProjectConfig(path) => {
                    path.display().to_string()
                }
                McpServerSource::Extension(path) => path.clone(),
            };
            self.manager
                .log()
                .write_event(&name, &format!("registered from {path}"));
            self.manager.registry().register(entry);
            // A mid-session addition or change: the connection and the
            // discovered tools still belong to the previous entry, so the
            // rebuild-tail flush releases the connection and re-discovers the
            // server (the FIRST pass is the session's initial configuration
            // and stays with the session-start/wait discovery).
            if self.config_synced.load(Ordering::SeqCst) {
                follow_up.mark_reconnected(&name);
            }
            changed.insert(name);
        }
        self.config_synced.store(true, Ordering::SeqCst);
        self.config_follow_up
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .merge(follow_up);
        changed
    }

    /// Merge the JS-registered MCP servers (`pi.registerMcpServer`) into the
    /// registry. Config-file entries of the same name win (upstream
    /// precedence); extension-registered names that were removed since the
    /// previous rebuild are unregistered (upstream `unregisterMcpServer`),
    /// emitting the `unregistered` change. A name whose `mcp.json` entry was
    /// DELETED was already unregistered by [`Self::sync_config_files`]
    /// (which runs first in [`Self::register`]), so a JS def still claiming
    /// it re-registers here in the same rebuild instead of staying shadowed
    /// by the stale config entry.
    ///
    /// Only entries whose config actually differs touch the registry (a
    /// re-registration would queue a fabricated `replaced` change on every
    /// rebuild); a config-shadowed name reports `overridden` only when the
    /// shadowing `mcp.json` entry changed in this rebuild (see
    /// [`Self::config_changed`]).
    ///
    /// A registration that REPLACES a live extension entry (same name, new
    /// config) or re-adds a name whose removal is still queued in the
    /// manager-state follow-up ([`ConfigServerFollowUp`]: the config pass
    /// dropped the `mcp.json` entry — or an earlier JS pass unregistered it —
    /// and no reconcile has drained that yet) also queues that follow-up: the
    /// live connection and the discovered snapshot still belong to the
    /// previous entry, so without the release the session keeps talking to the
    /// old child and lists its stale tools. A brand-new extension server
    /// queues nothing: like the first config pass's entries it is reached by
    /// the session-start discovery and the lazy wait hooks, and queueing it
    /// would start its server at the rebuild tail (registration never starts
    /// a server).
    pub fn apply_js_server_defs(&self, defs: &[JsonValue]) {
        let previous = std::mem::take(
            &mut *self
                .extension_registered
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let config_changed = self
            .config_changed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut current = BTreeSet::new();
        let mut follow_up = ConfigServerFollowUp::default();
        let mut overridden: Vec<String> = Vec::new();
        for def in defs {
            let Some(name) = def.get("name").and_then(JsonValue::as_str) else {
                continue;
            };
            let config = def.get("config").cloned().unwrap_or(JsonValue::Null);
            // The registering extension's path when the prelude supplied it
            // (`RegisteredMcpServer.extensionPath`, mcp-servers.ts:307-313).
            let extension_path = def.get("extensionPath").and_then(JsonValue::as_str);
            let parsed: Result<McpServerConfig, _> = serde_json::from_value(config);
            match parsed {
                Ok(mut config) => {
                    // A `/mcp` override wins over the extension definition, so
                    // a disabled/removed server stays that way for the rest of
                    // the session (see [`ServerOverride`]).
                    let patch = self.state.override_for(name);
                    if let Some(patch) = patch {
                        if patch.is_removed() {
                            continue;
                        }
                        if let Some(enabled) = patch.enabled {
                            config = config_with_enabled(&config, enabled);
                        }
                        if let Some(exposure) = patch.exposure {
                            config = config_with_exposure(&config, exposure);
                        }
                    }
                    if let Some(problem) = crate::config::mcp::validate_server(name, &config) {
                        self.manager
                            .log()
                            .write_event(name, &format!("invalid registered config: {problem}"));
                        continue;
                    }
                    match self.manager.registry().get(name) {
                        // A config-file entry of the same name takes
                        // precedence (upstream); this rebuild changes nothing
                        // unless the shadowing entry itself just changed —
                        // then the override is reported once.
                        Some(existing)
                            if matches!(
                                existing.source,
                                McpServerSource::GlobalConfig(_)
                                    | McpServerSource::ProjectConfig(_)
                            ) =>
                        {
                            // Upstream `registeredServers` records the losers
                            // (index.ts:349-355); the list is rebuilt by every
                            // pass, so a deleted config entry drops its line.
                            overridden.push(overridden_line(
                                name,
                                extension_path,
                                &existing.source,
                            ));
                            if config_changed.contains(name) {
                                self.register_extension_server(name, config, extension_path);
                            }
                        }
                        // Unchanged extension registration: keep the live
                        // entry without a fabricated `replaced` change.
                        Some(existing) if existing.config == config => {
                            current.insert(name.to_owned());
                        }
                        // An extension entry whose config differs (the arms
                        // above split out the config-sourced and the unchanged
                        // cases): the entry is replaced, so the live
                        // connection, created from the OLD entry, must be
                        // released and the server re-discovered from the new
                        // one — exactly the config pass's change follow-up.
                        Some(_) => {
                            if self.register_extension_server(name, config, extension_path) {
                                current.insert(name.to_owned());
                                follow_up.mark_reconnected(name);
                            }
                        }
                        // No entry yet: a name whose removal is still queued
                        // (the config pass dropped its `mcp.json` entry, or an
                        // earlier JS pass unregistered it, and no reconcile has
                        // drained that follow-up) and the JS def re-adds it
                        // here, or a brand-new extension server. Only the
                        // re-add queues the re-discovery — it cancels the
                        // queued removal, so the re-added server's bridges come
                        // back with this rebuild instead of waiting for the
                        // lazy path; a brand-new name stays lazy.
                        None => {
                            if self.register_extension_server(name, config, extension_path) {
                                current.insert(name.to_owned());
                                let re_added = self
                                    .config_follow_up
                                    .read()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .removed
                                    .contains(name);
                                if re_added {
                                    follow_up.mark_reconnected(name);
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    self.manager
                        .log()
                        .write_event(name, &format!("invalid registered config: {error}"));
                }
            }
        }
        for name in previous.difference(&current) {
            // Only an extension-sourced live entry is unregistered: a name
            // that is config-shadowed in this rebuild keeps its `mcp.json`
            // entry (removing it would be a fabricated unregister); a
            // DELETED config entry was already removed by
            // `sync_config_files`, so a JS def re-registered here in the
            // same rebuild is not a candidate for this loop (it is in
            // `current`).
            let extension_sourced = self
                .manager
                .registry()
                .get(name)
                .is_some_and(|entry| matches!(entry.source, McpServerSource::Extension(_)));
            if !extension_sourced {
                continue;
            }
            self.manager.registry().unregister(name);
            self.manager
                .log()
                .write_event(name, "unregistered extension server");
            // The same release as the removed `mcp.json` entries
            // ([`Self::sync_config_files`]): without it the snapshot entry
            // would keep re-registering the removed server's bridges at this
            // rebuild, and its live connection would outlive the
            // registration (a later re-registration under the same name would
            // then talk to the stale process).
            self.manager.forget_discovered(name);
            follow_up.mark_removed(name);
        }
        *self
            .extension_registered
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = current;
        self.state.set_overridden(overridden);
        self.config_follow_up
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .merge(follow_up);
    }

    /// Register one JS-extension server, translating the outcome to the
    /// `overridden` log line (the change event is queued inside the
    /// registry). `extension_path` is the registering extension's path when
    /// the prelude supplied it (`registerMcpServerJson` carries
    /// `extensionPath`); the historic placeholder is kept otherwise (older
    /// registration shapes / direct callers). Returns whether the
    /// registration landed.
    pub(crate) fn register_extension_server(
        &self,
        name: &str,
        config: McpServerConfig,
        extension_path: Option<&str>,
    ) -> bool {
        let landed = self.manager.registry().register_extension(McpServerEntry {
            name: name.to_owned(),
            config,
            source: McpServerSource::Extension(
                extension_path
                    .filter(|path| !path.is_empty())
                    .unwrap_or("<js-extension>")
                    .to_owned(),
            ),
        });
        if !landed {
            self.manager.log().write_event(
                name,
                "overridden: an mcp.json server of the same name takes precedence",
            );
        }
        landed
    }

    /// Flush the queued `mcp_servers_change` events through the unified
    /// fan-out, after applying the rebuild's manager-state follow-up.
    ///
    /// Upstream payload shape (`McpServersChangeEvent`, types.ts:744-748):
    /// `{type: "mcp_servers_change", servers: RegisteredMcpServer[]}` — the
    /// full post-change list (upstream emits `mcpServers.list()` on every
    /// registry change), each entry `{name, config, extensionPath}`
    /// (mcp-servers.ts:307-313). Config-file (`mcp.json`) entries stay out of
    /// the payload (upstream's registry covers `pi.registerMcpServer()`
    /// registrations only).
    ///
    /// One event per queued registry change (upstream's change listener fires
    /// on every `register`/`unregister`): the queue is drained in order and
    /// each entry produces its own dispatch with the current server list.
    /// Coalescing the queue into one event lost the change cadence upstream
    /// handlers observe (an extension connecting servers on each change saw
    /// only the first batch).
    ///
    /// Delivery is exactly one copy per face: the JS runtime receives the
    /// event through the direct handle (its historic path, unchanged wire
    /// semantics), and native plugins receive the SAME payload through
    /// [`crate::plugins::PluginHost::emit_native`], which skips the host's JS
    /// adapter — [`crate::plugins::PluginHost::emit`] would hand the JS face a
    /// second copy.
    ///
    /// Queue entries are produced by [`Self::register`] (config sync + JS-def
    /// pass) and by [`Self::register_extension_server`], so the host calls
    /// this at every rebuild enqueue point
    /// (`PluginHost::refresh_registry_if_changed`, `PluginHost::reload`) and,
    /// through the unconditional refresh tail, after a `session_start`
    /// dispatch that flushed entries queued at host build.
    ///
    /// That same post-rebuild position is where
    /// [`Self::reconcile_config_servers`] runs: it is the rebuild's first
    /// async step, so a server whose entry the passes just added, changed or
    /// removed has its stale connection released and its tools re-discovered
    /// before anything else observes the new registry.
    pub async fn flush_server_changes(&self, host: &crate::plugins::PluginHost) {
        self.reconcile_config_servers().await;
        // Rebuild-tail activation point: the host registry is the freshly
        // rebuilt one here, so a server that appeared/disappeared (or a
        // discovery that changed its exposure) is reflected before anything
        // else observes the new registry — including a resumed session whose
        // first loadout is built right after `session_start`.
        self.recompute_discovery_activation();
        let changes = self.manager.registry().drain_changes();
        if changes.is_empty() {
            return;
        }
        let servers = self.manager.registry().registered_servers();
        let js = self
            .js
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for _change in changes {
            // One payload per change: handlers may mutate it, and every event
            // carries the current full list like upstream's `list()` call.
            let mut payload = serde_json::json!({
                "type": "mcp_servers_change",
                "servers": servers.clone(),
            });
            if let Some(js) = &js {
                let _ = js.emit("mcp_servers_change", &mut payload).await;
            }
            // Native face: same payload, one dispatch, and only when a native
            // plugin declared interest (the JS copy above already happened).
            if host.has_native_handlers("mcp_servers_change") {
                host.emit_native("mcp_servers_change", &mut payload).await;
            }
        }
    }

    /// Apply the manager-state follow-up of the latest registry rebuild
    /// ([`Self::config_follow_up`], queued by [`Self::sync_config_files`] and
    /// [`Self::apply_js_server_defs`]): release the live connections of the
    /// entries that were changed or removed, then re-discover the enabled
    /// entries that were added or changed.
    ///
    /// A live connection holds the [`McpServerEntry`] it was created with, so
    /// without the release a config change would never take effect (the new
    /// command/env/headers stay unused) and a re-added entry would run the
    /// removed one's command; dropping the connection makes the next use —
    /// the re-discovery below, or a later call — connect from the registry's
    /// CURRENT entry. The re-discovery publishes like the lazy wait path
    /// ([`Self::wait_for_tool_call`]): the entry's snapshot is replaced and
    /// the registry is marked dirty when the tools differ, so the bridges
    /// that match the new entry register at the next rebuild point. A server
    /// whose discovery fails (unreachable, disabled since the pass, …) is
    /// logged by the manager and never blocks the rebuild, exactly like the
    /// wait path's swallowed failures.
    pub(crate) async fn reconcile_config_servers(&self) {
        let follow_up = std::mem::take(
            &mut *self
                .config_follow_up
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for server in &follow_up.reconnected {
            self.manager.disconnect(server).await;
        }
        for server in &follow_up.removed {
            self.manager.disconnect(server).await;
        }
        for server in &follow_up.reconnected {
            let enabled = self
                .manager
                .registry()
                .get(server)
                .is_some_and(|entry| entry.config.is_enabled());
            if enabled {
                let _ = self.manager.discover_server_and_publish(server).await;
            }
        }
    }
}
