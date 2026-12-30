use super::*;

// ---------------------------------------------------------------------------
// SessionService
// ---------------------------------------------------------------------------

pub(super) struct LiveSessionService {
    pub(super) state: Arc<LiveSessionState>,
}

impl LiveSessionService {
    /// Run one session operation on the caller's tokio runtime without
    /// blocking the caller.
    ///
    /// Returns `false` (and schedules nothing) when the weak session no longer
    /// upgrades or no runtime is current — never panics. A panic inside the
    /// spawned task is contained by tokio (`JoinError` on the discarded
    /// handle), so it cannot unwind into the plugin that made the call.
    fn schedule<F, Fut>(&self, work: F) -> bool
    where
        F: FnOnce(Arc<AgentSession>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Some(session) = self.state.session() else {
            return false;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        // Detached by design: the service method is synchronous. Dropping the
        // join handle is the documented "fire and forget" form.
        drop(runtime.spawn(work(session)));
        true
    }

    /// Record one command-context action for THIS session's host.
    ///
    /// Mirrors the JS `commandAction` host fn's origin stamp: the runtime's
    /// mode plus this binding's live session id. A storage-less session has no
    /// id, so it records nothing (the JS face refuses the same call with
    /// `no attached session storage`); every recorded action waits for the
    /// owning host's settle drain, exactly like a JS-face action.
    fn record_command_action(&self, action: SessionCommandAction) {
        let Some(session) = self.state.session() else {
            return;
        };
        let Some(session_id) = session.session_id() else {
            return;
        };
        let origin = SessionOrigin::for_runtime_mode(self.state.mode.as_str(), Some(session_id));
        if let Err(error) = record_session_command_action(origin, action) {
            crate::ext_diag!("[ext] {error}");
        }
    }
}

impl SessionService for LiveSessionService {
    fn snapshot(&self) -> Option<Arc<SessionContextSnapshot>> {
        // The host retains the exact `Arc` it pushed: repeated reads are one
        // weak upgrade plus a refcount bump, never a rebuild/re-serialization.
        self.state.host()?.session_context_snapshot()
    }

    fn entries(&self) -> Option<Arc<JsonValue>> {
        // The `entries` field of the retained snapshot, as its own `Arc` (one
        // clone per push), so this read does not deep-clone JSON either.
        self.state.host()?.session_entries_snapshot()
    }

    fn session_id(&self) -> Option<Arc<str>> {
        self.state
            .session()
            .and_then(|session| session.session_id())
            .map(Arc::from)
            .or_else(|| {
                self.snapshot()
                    .and_then(|snapshot| snapshot.session_id.as_deref().map(Arc::from))
            })
            .or_else(|| self.state.session_id.as_deref().map(Arc::from))
    }

    fn session_path(&self) -> Option<Arc<Path>> {
        // An empty path is "no session file", the same reading the SDK's
        // `Agent::session_path` and the snapshot's `session_persisted` give
        // it: an in-memory session has no transcript to hang a sidecar
        // (`.mode.json`, `.plan.json`, ...) off, and handing the empty
        // placeholder to `sidecar_path_for` turned it into a relative name
        // in the process's cwd.
        self.state
            .session()
            .and_then(|session| session.session_path())
            .map(|path| Arc::from(path.as_path()))
            .or_else(|| {
                self.snapshot().and_then(|snapshot| {
                    snapshot
                        .session_path
                        .as_deref()
                        .map(|path| Arc::from(Path::new(path)))
                })
            })
            .or_else(|| self.state.session_path.as_deref().map(Arc::from))
            .filter(|path: &Arc<Path>| !path.as_os_str().is_empty())
    }

    fn cwd(&self) -> Option<Arc<Path>> {
        // One shared `Arc<Path>` for the whole binding: an `Arc` clone per
        // read, no allocation and no string conversion.
        Some(Arc::clone(&self.state.cwd))
    }

    fn mode(&self) -> ExtensionMode {
        self.state.mode.clone()
    }

    fn has_ui(&self) -> bool {
        self.state.has_ui
    }

    fn is_idle(&self) -> bool {
        // Idle means NEITHER a run NOR a manual compaction owns the session
        // (`SESSION_COMPACTING` is busy: the transcript is being cut).
        self.state.session_state.load(Ordering::SeqCst) == SESSION_IDLE
    }

    fn is_project_trusted(&self) -> bool {
        *self.state.project_trusted.get_or_init(|| {
            crate::extensions::project_trust::resolve_project_trust(
                &self.state.cwd,
                &self.state.agent_dir,
            )
        })
    }

    /// `ctx.reload()` (upstream `ExtensionCommandContext.reload`): schedule
    /// the session's resource reload (extensions, native plugins, tools,
    /// skills, prompts, themes) on the caller's runtime.
    ///
    /// Fire-and-forget by contract (the trait returns no result, the same
    /// convention `compact`/`shutdown` follow). A refusal — a run or
    /// compaction in flight — is logged, never silently dropped; the next
    /// settle drain still applies a JS-face reload recorded as an action.
    fn reload(&self) {
        self.schedule(|session| async move {
            if let Err(error) = session.reload().await {
                crate::ext_diag!("[plugins] native ctx.reload() failed: {error}");
            }
        });
    }

    /// `ctx.newSession` (native face): queue a
    /// [`SessionCommandAction::NewSession`] stamped with this binding's
    /// origin. The trait cannot carry a `setup`/`withSession` callback token,
    /// so the action always runs with both `None`.
    fn new_session(&self, options: NewSessionOptions) {
        self.record_command_action(SessionCommandAction::NewSession {
            parent_session: options.parent_session.as_deref().map(str::to_owned),
            setup: None,
            with_session: None,
        });
    }

    /// `ctx.fork` (native face): queue a [`SessionCommandAction::Fork`].
    /// `entry_id: None` is fork-at-current (new file, storage replaced);
    /// `Some(id)` branches at the entry, with `options.position` following
    /// upstream's `before` default when absent.
    fn fork(&self, entry_id: Option<&str>, options: ForkOptions) {
        self.record_command_action(SessionCommandAction::Fork {
            entry_id: entry_id.map(str::to_owned),
            position: options
                .position
                .map(|position| position.as_str().to_owned()),
            with_session: None,
        });
    }

    /// `ctx.navigateTree` (native face): queue a
    /// [`SessionCommandAction::NavigateTree`], including summarization and the
    /// post-move label.
    fn navigate_tree(&self, target_id: &str, options: NavigateTreeOptions) {
        self.record_command_action(SessionCommandAction::NavigateTree {
            target_id: target_id.to_owned(),
            summarize: options.summarize,
            custom_instructions: options.custom_instructions,
            replace_instructions: options.replace_instructions,
            label: options.label,
        });
    }

    /// `ctx.switchSession` (native face): queue a
    /// [`SessionCommandAction::SwitchSession`] for the target session file.
    fn switch_session(&self, path: &Path) {
        self.record_command_action(SessionCommandAction::SwitchSession {
            session_path: path.to_string_lossy().into_owned(),
            with_session: None,
        });
    }

    fn has_pending_messages(&self) -> bool {
        self.state.pending_messages.load(Ordering::SeqCst) > 0
    }

    fn model(&self) -> Option<Arc<Model>> {
        // The session stores `RwLock<Model>`; the typed clone is wrapped in
        // one `Arc` for the plugin boundary (no JSON hop).
        self.state
            .session()
            .map(|session| Arc::new(session.current_model()))
    }

    fn scoped_models(&self) -> Arc<[ScopedModel]> {
        match self.state.session() {
            // The session's `Vec<ScopedModel>` moves into the shared slice.
            Some(session) => Arc::from(session.scoped_models()),
            None => Arc::from(Vec::new()),
        }
    }

    fn thinking_level(&self) -> ThinkingLevel {
        self.state
            .session()
            .map(|session| session.current_thinking())
            .unwrap_or(ThinkingLevel::Off)
    }

    fn system_prompt(&self) -> Arc<str> {
        self.state
            .session()
            .map(|session| {
                Arc::from(
                    session
                        .system_prompt_snapshot()
                        .unwrap_or_default()
                        .as_str(),
                )
            })
            .unwrap_or_else(|| Arc::from(""))
    }

    fn system_prompt_options(&self) -> SystemPromptOptions {
        let custom_prompt = if self.state.context_derived_prompt {
            None
        } else {
            self.state
                .session()
                .and_then(|session| session.system_prompt_snapshot())
                .map(Arc::from)
        };
        SystemPromptOptions {
            cwd: Some(Arc::clone(&self.state.cwd)),
            custom_prompt,
        }
    }

    fn commands(&self) -> Arc<[CommandInfo]> {
        let host = self.state.host();
        // `registry_generation` is bumped after a rebuild publishes its
        // snapshot (Release/Acquire), so a cache entry stamped with a
        // generation always describes that generation's registry (a read
        // racing a rebuild either hits the old pair or misses on the new one).
        let generation = host.as_ref().map(|host| host.registry_generation());
        if let Some((cached_generation, commands)) = self
            .state
            .commands_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if *cached_generation == generation {
                return Arc::clone(commands);
            }
        }
        let commands: Arc<[CommandInfo]> = match &host {
            // Typed `CommandDef`s straight from the live unified registry (the
            // same rows the JS `getCommands()` facade receives).
            Some(host) => Arc::from(
                host.registry()
                    .resolved_commands()
                    .into_iter()
                    .map(|command| command.def)
                    .collect::<Vec<_>>(),
            ),
            None => Arc::from(Vec::new()),
        };
        *self
            .state
            .commands_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((generation, Arc::clone(&commands)));
        commands
    }

    fn all_tools(&self) -> Arc<[ToolInfo]> {
        self.state.all_tools()
    }

    fn uses_default_tools(&self) -> bool {
        self.state.uses_default_tools
    }

    fn default_tool_exclusions(&self) -> Arc<[Arc<str>]> {
        Arc::clone(&self.state.default_tool_exclusions)
    }

    fn active_tools(&self) -> Arc<[Arc<str>]> {
        let override_names = self.state.active_override();
        // With the live session `Arc` the merged-registry cache answers with
        // the exact loadout surface. The by-value construction paths have no
        // session handle, but they still have the host: derive the same set
        // from `all_tools()` (core definitions first, then the host registry)
        // instead of the base registry alone — the base registry would drop
        // every default-active plugin tool as soon as an override (for
        // example the MCP discovery activation) is written.
        let names: Vec<String> = match (self.state.session(), self.state.host()) {
            (Some(session), Some(host)) => {
                let registry = session.merged_tool_registry(&host);
                session.resolve_active_names(&registry, Some(&host))
            }
            _ => {
                let defs = self.state.all_tools();
                let exposure = |def: &ToolInfo| {
                    ToolExposure::parse(&def.exposure).unwrap_or(ToolExposure::Direct)
                };
                let mut names: Vec<String> = match override_names.as_deref() {
                    Some(wanted) => {
                        let by_name: std::collections::BTreeMap<&str, &ToolInfo> =
                            defs.iter().map(|def| (def.name.as_str(), def)).collect();
                        let mut seen = std::collections::BTreeSet::new();
                        wanted
                            .iter()
                            .filter(|name| seen.insert((*name).clone()))
                            .filter_map(|name| by_name.get(name.as_str()).copied())
                            .filter(|def| exposure(def) != ToolExposure::Hidden)
                            .map(|def| def.name.clone())
                            .collect()
                    }
                    None => {
                        // Same default rule as `ToolRegistry::active_names(None)`:
                        // the upstream `DEFAULT_TOOL_NAMES` that register active,
                        // plus every extension/custom tool (non-core) that
                        // activates on registration.
                        let core = crate::config::settings::DEFAULT_TOOL_NAMES;
                        let core_names = crate::coding_agent::tools::CORE_TOOL_NAMES;
                        let mut names: Vec<String> = core
                            .iter()
                            .filter(|name| {
                                defs.iter().any(|def| {
                                    def.name == **name
                                        && exposure(def).active_on_registration(def.default_active)
                                })
                            })
                            .map(|name| (*name).to_owned())
                            .collect();
                        let mut extras: Vec<String> = defs
                            .iter()
                            .filter(|def| !core_names.contains(&def.name.as_str()))
                            .filter(|def| exposure(def).active_on_registration(def.default_active))
                            .map(|def| def.name.clone())
                            .collect();
                        extras.sort();
                        names.extend(extras);
                        names
                    }
                };
                // Same required-tool union as the session path: a mode contract
                // (an approved plan's `plan_step`, a foreman session's
                // `subagent`) is not a profile's to strip. A default-inactive
                // required tool is absent from both branches above.
                if self.state.uses_default_tools {
                    if let Some(host) = self.state.host() {
                        for name in host.required_active_tools() {
                            if !names.iter().any(|existing| existing == &name)
                                && defs.iter().any(|def| def.name == name)
                            {
                                names.push(name);
                            }
                        }
                    }
                }
                names
            }
        };
        Arc::from(names.into_iter().map(Arc::<str>::from).collect::<Vec<_>>())
    }

    // -- writes / scheduled actions -----------------------------------------

    fn abort(&self) {
        // Synchronous by contract: `AgentSession::abort` only fires the run
        // signal and the per-call latches. A dropped session is a no-op.
        if let Some(session) = self.state.session() {
            session.abort();
        }
    }

    fn set_active_tools(&self, names: &[Arc<str>]) {
        // Write the session's live override cell (the adapter already holds
        // it), so the next tool-loadout rebuild observes the new set. An empty
        // slice stays `Some(empty)` — "no active tools" — never `None`
        // ("defaults").
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        *self
            .state
            .active_tools_override
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(names);
    }

    fn set_model(&self, model: &Model) -> bool {
        let model = model.clone();
        self.schedule(move |session| async move {
            let _ = session.set_model(model).await;
        })
    }

    fn set_thinking_level(&self, level: ThinkingLevel) {
        let _ = self.schedule(move |session| async move {
            let _ = session.set_thinking_level(level).await;
        });
    }

    fn set_session_name(&self, name: Option<&str>) {
        let name = name.map(str::to_owned);
        let _ = self.schedule(move |session| async move {
            // Same mutator as the TUI/RPC/SDK paths: a clear persists an empty
            // `session_info` entry and emits `session_info_changed` on both
            // faces; with no storage the name cell is the only store.
            let _ = session.set_session_name_opt(name.as_deref()).await;
        });
    }

    fn set_label(&self, entry_id: &str, label: Option<&str>) {
        let entry_id = entry_id.to_owned();
        let label = label.map(str::to_owned);
        let _ = self.schedule(move |session| async move {
            // Labels live on the persisted session manager; an ephemeral
            // session has no entry to attach one to (quiet no-op).
            let Some(manager) = &session.session else {
                return;
            };
            let mut manager = manager.lock().await;
            let _ = manager.set_label(&entry_id, label.as_deref());
        });
    }

    fn compact(&self, custom_instructions: Option<&str>) {
        let instructions = custom_instructions.map(str::to_owned);
        let _ = self.schedule(move |session| async move {
            // The compaction events report the outcome; the trait has no
            // result slot for it.
            let _ = session.compact(instructions.as_deref()).await;
        });
    }

    fn shutdown(&self) {
        let _ = self.schedule(|session| async move {
            session.shutdown().await;
        });
    }

    fn wait_for_idle(&self) -> ServiceFuture<'static, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            loop {
                // A dropped session ends the wait instead of spinning on its
                // last claim state.
                if state.session().is_none()
                    || state.session_state.load(Ordering::SeqCst) == SESSION_IDLE
                {
                    return;
                }
                wait_for_claim_change(&state.session_state, &state.idle_notify).await;
            }
        })
    }
}

/// Wait for ONE run-claim change, event-driven.
///
/// The run claim's release notifies `idle_notify` (`SessionStreamingGuard` /
/// the manual-compaction claim), so a busy session costs ZERO wake-ups; the
/// coarse `IDLE_WAIT_FALLBACK` timer is a liveness net for a session dropped
/// without a release, never a poll loop. The notification is registered before
/// the claim is re-read, so a release racing the registration cannot be
/// missed.
async fn wait_for_claim_change(state: &AtomicU8, notify: &Notify) {
    if state.load(Ordering::SeqCst) == SESSION_IDLE {
        return;
    }
    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if state.load(Ordering::SeqCst) == SESSION_IDLE {
        return;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            // Create the fallback timer while entered in the runtime (the
            // constructor needs the timer context); awaiting it afterwards
            // only needs its waker.
            let fallback = {
                let _runtime = handle.enter();
                tokio::time::sleep(IDLE_WAIT_FALLBACK)
            };
            tokio::select! {
                _ = notified => {}
                _ = fallback => {}
            }
        }
        // No timer context: `Notify` is executor-agnostic, so the wait still
        // works without a runtime timer or a busy spin.
        Err(_) => notified.await,
    }
}

/// Test seam: observe one run-claim wait (integration tests live in `tests/`;
/// inline test modules are forbidden in `src/`).
#[doc(hidden)]
pub async fn wait_for_claim_change_for_tests(state: &AtomicU8, notify: &Notify) {
    wait_for_claim_change(state, notify).await
}
