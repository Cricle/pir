use super::*;

// ---------------------------------------------------------------------------
// Binding
// ---------------------------------------------------------------------------

/// One session's live service set plus the deferred session handle.
pub(crate) struct LiveSessionServices {
    state: Arc<LiveSessionState>,
    services: PluginServices,
}

impl LiveSessionServices {
    /// Point the service adapters at the session `Arc` (called before the
    /// context is bound, so `on_context` observes a live session).
    pub(crate) fn bind_session(&self, session: &Arc<AgentSession>) {
        *self
            .state
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(session));
    }

    /// Finish the context. The caller hands this to `PluginHost::bind_context`.
    pub(crate) fn into_context(self) -> PluginContext {
        self.services.build()
    }
}

/// Build the live service set for `session`/`host`. Every captured field is a
/// small `Arc` clone (or a `Weak`); the session itself is not kept alive.
pub(crate) fn live_services(session: &AgentSession, host: &Arc<PluginHost>) -> LiveSessionServices {
    let config = session.extensions.as_ref().map(ExtensionHandle::config);
    let perf_trace = std::env::var_os("PIR_PERF_TRACE").is_some();
    let perf_t0 = std::time::Instant::now();
    // The native renderer/completion registries are HOST-owned: keyed by the
    // `PluginHost` address and held weakly process-wide, so a rebind of the
    // same host reuses them (a plugin's `on_context` re-registration is
    // idempotent under the first-wins / compose rules) while the session and
    // its host can still drop without a cycle or a leaked strong reference.
    let native = shared_native_registries(host);
    let state = Arc::new(LiveSessionState {
        cwd: Arc::from(session.cwd.as_path()),
        agent_dir: Arc::from(session.agent_dir.as_path()),
        registry: Arc::clone(&session.registry),
        tools: Arc::clone(&session.tools),
        session_state: Arc::clone(&session.session_state),
        idle_notify: Arc::clone(&session.idle_notify),
        pending_messages: Arc::clone(&session.pending_messages),
        active_tools_override: Arc::clone(&session.active_tools_override),
        tool_selection: session
            .tool_selection
            .as_ref()
            .map(|selection| selection.enabled.clone()),
        uses_default_tools: session.uses_default_tools(),
        default_tool_exclusions: Arc::from(
            session
                .default_tool_exclusions()
                .into_iter()
                .map(Arc::<str>::from)
                .collect::<Vec<_>>(),
        ),
        context_derived_prompt: session.context_derived_prompt,
        mode: config
            .as_ref()
            .map(|config| ExtensionMode::from_mode(&config.mode))
            .unwrap_or_default(),
        has_ui: config.as_ref().is_some_and(|config| config.has_ui),
        // Resolved lazily by `is_project_trusted` with the same order the
        // run gate used (`runtime_loader::load_settings_for_in`): operator
        // override, extension decision recorded/pinned by the startup host,
        // then the persisted store / `defaultProjectTrust` policy.
        project_trusted: std::sync::OnceLock::new(),
        js: session.extensions.clone(),
        host: Arc::downgrade(host),
        factories: Arc::clone(&native),
        status: Arc::new(NativeStatusService::default()),
        events: Arc::new(NativeEventBus::default()),
        session: RwLock::new(None),
        session_id: session.session_id(),
        session_path: session.session_path(),
        auth: Arc::new(Mutex::new(AuthCache::default())),
        commands_cache: Mutex::new(None),
        tools_cache: Mutex::new(None),
        static_widgets: Mutex::new(std::collections::HashSet::new()),
    });
    if perf_trace {
        eprintln!("[perf]     trust-resolve {:?}", perf_t0.elapsed());
    }
    let mut services = PluginServices::new()
        .with_session(Arc::new(LiveSessionService {
            state: Arc::clone(&state),
        }))
        .with_providers(Arc::new(LiveProviderService {
            state: Arc::clone(&state),
            session_key: state.provider_session_key(),
            registered_auth_hooks: Mutex::new(HashMap::new()),
            binding_id: next_provider_binding_id(),
            binding_lifetime: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            registered_json_providers: Mutex::new(HashMap::new()),
            registered_virtual_models: Mutex::new(HashMap::new()),
        }))
        .with_events(state.events.clone())
        .with_status(state.status.clone())
        .with_flags(Arc::new(LiveFlagService {
            state: Arc::clone(&state),
        }))
        // Message/Tool services share the session's live cells and enqueue
        // through the exact JS wire payloads (see the module docs).
        .with_messages(Arc::new(LiveMessageService {
            state: Arc::clone(&state),
        }))
        .with_tools(Arc::new(LiveToolService {
            state: Arc::clone(&state),
            next_call: AtomicU64::new(0),
        }))
        .with_renderers(Arc::new(NativeRendererService {
            registries: Arc::clone(&native),
            js: state.js.clone(),
        }))
        .with_completions(Arc::new(NativeCompletionService { registries: native }));
    // UI service: bound only when a presentation sink exists — the JS
    // runtime's bounded notification queue, which is the one queue the TUI
    // drain, the headless native mirror, and `PluginHost::take_notifications`
    // share. Without a runtime handle there is no queue to write and no
    // projection to mirror, so the accessor stays `None` (dialogs and every
    // other UI capability fail closed).
    if state.js.is_some() {
        services = services.with_ui(Arc::new(LiveUiService {
            state: Arc::clone(&state),
        }));
    }
    LiveSessionServices { state, services }
}

/// The small, shareable session state every adapter reads.
pub(super) struct LiveSessionState {
    pub(super) cwd: Arc<Path>,
    /// The session's agent-directory identity. Kept beside `cwd` so the lazy
    /// project-trust read below resolves against the same directory the
    /// session was built with, not a mid-process `PIR_AGENT_DIR`.
    pub(super) agent_dir: Arc<Path>,
    pub(super) registry: Arc<ProviderRegistry>,
    pub(super) tools: Arc<ToolRegistry>,
    /// Run claim (`SESSION_IDLE` / `SESSION_RUNNING` / compacting).
    pub(super) session_state: Arc<AtomicU8>,
    /// The session's claim-release signal (the same `Notify` its own
    /// `wait_until_idle` uses): `wait_for_idle` awaits it instead of polling.
    pub(super) idle_notify: Arc<Notify>,
    /// Queued steering/follow-up count.
    pub(super) pending_messages: Arc<AtomicUsize>,
    /// `setActiveTools` override written by tools/extensions.
    pub(super) active_tools_override: Arc<RwLock<Option<Vec<String>>>>,
    /// Host-resolved tool selection (the lowest-precedence active override).
    pub(super) tool_selection: Option<Vec<String>>,
    /// Whether that selection is the DEFAULT-tools derivation
    /// ([`AgentSession::uses_default_tools`]): an explicit `--tools` /
    /// `--no-tools` selection is authoritative and plugins must not widen the
    /// active set past it. Immutable for the session's lifetime, so it is
    /// copied once here instead of re-read through the weak session handle.
    pub(super) uses_default_tools: bool,
    /// `-name` exclusions of a default-tools selection (empty for an explicit
    /// one). Read by the `mcp` builtin before it re-activates a registered
    /// bridge: an explicit exclusion outranks registration-time activation.
    pub(super) default_tool_exclusions: Arc<[Arc<str>]>,
    /// Whether the system prompt came from the context builder (so the stored
    /// prompt is not a caller-supplied custom prompt).
    pub(super) context_derived_prompt: bool,
    pub(super) mode: ExtensionMode,
    pub(super) has_ui: bool,
    /// Resolved on first query, not at session construction: building a
    /// session does not need the trust store, and the eager load ran a full
    /// settings read (plus lock retries) on every AgentSession construction.
    pub(super) project_trusted: std::sync::OnceLock<bool>,
    /// The JS runtime handle, for `pi.getFlag` (CLI value > default).
    pub(super) js: Option<ExtensionHandle>,
    pub(super) host: Weak<PluginHost>,
    /// The host-scoped native registries shared with [`NativeRendererService`]
    /// and [`NativeCompletionService`]. The UI service writes the factory
    /// slots here; the renderer service resolves them for the TUI.
    pub(super) factories: Arc<NativeRegistries>,
    pub(super) status: Arc<NativeStatusService>,
    pub(super) events: Arc<NativeEventBus>,
    /// Filled by [`LiveSessionServices::bind_session`] on the `Arc`
    /// construction path only.
    pub(super) session: RwLock<Option<Weak<AgentSession>>>,
    /// Construction-time identity fallback for by-value hosts (the TUI builds
    /// an `AgentSession` without an `Arc`): a plugin that runs before the
    /// first session-context push can still address the session file.
    pub(super) session_id: Option<String>,
    pub(super) session_path: Option<PathBuf>,
    /// Bounded-staleness credential-environment snapshot. Shared with the
    /// background refresh task, which is why the cell itself is an `Arc`.
    pub(super) auth: Arc<Mutex<AuthCache>>,
    /// `commands()` memo keyed on the host registry generation (`None` = the
    /// host is gone, so the typed command set is empty).
    pub(super) commands_cache: CommandsCache,
    /// `all_tools()` memo keyed on the host registry generation (`None` = no
    /// host). The core tool set is immutable for the session's lifetime.
    pub(super) tools_cache: ToolsCache,
    /// Static widget keys this service currently owns. Static widgets do not
    /// register a native factory, so this is what lets `clear_widget` emit
    /// the TUI removal payload without spamming a Null for every clear on a
    /// session that never displayed the widget.
    pub(super) static_widgets: Mutex<std::collections::HashSet<String>>,
}

/// Credential-environment snapshot plus the single-flight refresh flag.
#[derive(Default)]
pub(super) struct AuthCache {
    /// Last completed read `(completed_at, authenticated provider ids)`.
    pub(super) snapshot: Option<(Instant, Arc<[Arc<str>]>)>,
    /// True while a cold read or a background refresh owns the disk read.
    pub(super) refreshing: bool,
}

impl LiveSessionState {
    pub(super) fn session(&self) -> Option<Arc<AgentSession>> {
        self.session
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// This session's provider-resolution identity in its registry (SNAP8
    /// P2-1): the native `ProviderService` registrations and `complete` path
    /// use the same key as the session's provider sync and request dispatch.
    pub(super) fn provider_session_key(&self) -> crate::ai::provider::ProviderSessionKey {
        crate::ai::provider::ProviderSessionKey::new(
            self.registry.refresh_scope_id(),
            &self.session_state,
        )
    }

    pub(super) fn host(&self) -> Option<Arc<PluginHost>> {
        self.host.upgrade()
    }

    /// The live active-tool override, in the session's documented precedence
    /// order (`setActiveTools` cell, plugin-host override, `--tools`
    /// selection). `None` means the exposure defaults decide.
    ///
    /// Applies the same direct-MCP-bridge union as the session's own
    /// [`AgentSession::resolve_active_override`]
    /// ([`mcp_direct_tool_names_for`]): the `mcp` builtin reads this value
    /// when it recomputes the active set, so a discrepancy here would make the
    /// recompute write a set the loadout then re-expands differently.
    pub(super) fn active_override(&self) -> Option<Vec<String>> {
        // `mut` is used only by the `mcp` direct-bridge union below; without
        // that feature the binding is read-only. Keeping the cfg block (rather
        // than two bindings) keeps the precedence order single-sourced.
        #[allow(unused_mut)]
        let mut names = self
            .active_tools_override
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .or_else(|| self.host().and_then(|host| host.active_tools_override()))
            .or_else(|| self.tool_selection.clone())?;
        #[cfg(feature = "mcp")]
        {
            let exclusions: Vec<String> = self
                .default_tool_exclusions
                .iter()
                .map(|name| name.to_string())
                .collect();
            let host = self.host();
            for name in crate::agent_session::tools::mcp_direct_tool_names_for(
                self.uses_default_tools,
                &exclusions,
                host.as_deref(),
            ) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        Some(names)
    }

    /// The typed tool definitions of the session's merged callable surface:
    /// core tools first, then the unified plugin registry's resolved defs
    /// (first name wins). Memoized per host registry generation, so both
    /// [`SessionService::all_tools`] and [`ToolService::callable_tools`] share
    /// ONE materialization — the schema-building `parameters()` pass runs once
    /// per generation, not once per read and not once per service.
    pub(super) fn all_tools(&self) -> Arc<[ToolInfo]> {
        let host = self.host();
        let generation = host.as_ref().map(|host| host.registry_generation());
        if let Some((cached_generation, defs)) = self
            .tools_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if *cached_generation == generation {
                return Arc::clone(defs);
            }
        }
        // Core tools first, then the unified plugin registry's resolved defs
        // (first name wins) — the same precedence the session context push
        // applies for the JS facades. Only typed definitions are produced, and
        // the schema-building `parameters()` pass runs once per generation.
        let mut defs: Vec<ToolInfo> = crate::coding_agent::tools::tool_definitions(&self.tools)
            .into_iter()
            .map(|tool| ToolInfo::core(tool.name, tool.description, tool.parameters))
            .collect();
        if let Some(host) = &host {
            let mut seen: BTreeSet<String> = defs.iter().map(|def| def.name.clone()).collect();
            for def in host.tool_defs() {
                if seen.insert(def.name.clone()) {
                    defs.push(def);
                }
            }
        }
        let defs: Arc<[ToolInfo]> = Arc::from(defs);
        *self
            .tools_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((generation, Arc::clone(&defs)));
        defs
    }
}
