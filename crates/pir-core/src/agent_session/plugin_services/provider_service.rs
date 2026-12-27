use super::*;

// ---------------------------------------------------------------------------
// ProviderService
// ---------------------------------------------------------------------------

/// Process-unique owner id for one live provider service binding.
///
/// The provider registry keys typed registrations by this value, so two
/// sessions sharing a registry (parent + subagent child, or two SDK sessions)
/// can register the same provider id and each teardown removes only its own
/// slot.
pub(super) fn next_provider_binding_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(super) struct LiveProviderService {
    pub(super) state: Arc<LiveSessionState>,
    /// This binding's provider-resolution identity: runtime JSON/typed
    /// registrations are visible only to requests/lookups made for the same
    /// session while it is alive (SNAP8 P2-1).
    pub(super) session_key: crate::ai::provider::ProviderSessionKey,
    /// The native auth hooks this binding registered, kept for teardown.
    ///
    /// The process-wide [`provider_auth_hook_registry`] is the lookup table
    /// auth entry points use; this cell only records what THIS service owns so
    /// dropping the binding removes exactly its registrations (never a newer
    /// session's last-wins replacement).
    pub(super) registered_auth_hooks: Mutex<HashMap<String, Arc<dyn ProviderAuthHooks>>>,
    /// Owner key for the registry's plugin-owned typed provider table. Every
    /// `register_provider_impl` call installs under this id; teardown removes
    /// exactly this owner's entries.
    pub(super) binding_id: u64,
    /// Liveness token for this binding's runtime JSON/virtual installations.
    /// The restore chains in `providers.rs` record a `Weak` to it, so a chain
    /// node installed by a binding that has already torn down is skipped
    /// instead of being restored as a dead parent (the same owner rule the
    /// SNAP7 session stamps use).
    pub(super) binding_lifetime: Arc<std::sync::atomic::AtomicU8>,
    /// Runtime JSON registrations (`register_provider`) this binding installed
    /// into the shared dynamic overlay, with the restore chain each
    /// installation displaced. The map is last-writer-wins across sessions,
    /// so teardown removes/restores an entry only while it is still the exact
    /// allocation this binding installed (SNAP7's owner/chained-previous
    /// pattern, extended to native bindings).
    pub(super) registered_json_providers: Mutex<HashMap<String, JsonProviderInstallation>>,
    /// Virtual models this binding installed, keyed by `(provider, id)`, with
    /// the registration and route-callback restore chain each one displaced.
    /// Teardown restores the nearest still-live owner's entry instead of
    /// leaving the key empty or resurrecting a finished one.
    pub(super) registered_virtual_models:
        Mutex<HashMap<(String, String), VirtualModelInstallation>>,
}

/// One runtime JSON provider installation plus the dynamic-map restore chain
/// it displaced. Each node is a STRONG provider reference: once this binding
/// overwrites the shared map, only the chain keeps the displaced allocations
/// alive until teardown restores the nearest live one.
#[derive(Clone)]
pub(super) struct JsonProviderInstallation {
    pub(super) installed: std::sync::Weak<dyn crate::ai::provider::Provider>,
    pub(super) previous: Vec<crate::agent_session::providers::PreviousProvider>,
}

/// One virtual-model installation plus the registration / route-callback
/// restore chain it displaced. Restoring both keeps a parent or JS definition
/// fully visible after a child/sibling unregisters the same `(provider, id)`
/// key, while skipping owners that already tore down.
#[derive(Clone)]
pub(super) struct VirtualModelInstallation {
    pub(super) registration: VirtualModelRegistration,
    pub(super) previous: Vec<crate::agent_session::providers::PreviousVirtualModel>,
}

impl LiveProviderService {
    /// Undo one runtime JSON installation: restore the displaced dynamic
    /// entry when this binding's allocation is still current, or remove the
    /// entry when it displaced nothing. A later JS/parent/sibling
    /// registration wins over the restore (identity check inside the
    /// registry).
    fn restore_json_provider(&self, id: &str, installation: &JsonProviderInstallation) {
        // Remove this binding's ownership record FIRST (one-shot teardown),
        // then resolve the chain: every node whose session/binding already
        // finished is skipped and only the nearest live displaced entry is
        // restored; an all-dead chain removes the key.
        crate::agent_session::providers::forget_native_dynamic_installation(
            &self.state.registry,
            &self.binding_lifetime,
            id,
        );
        let previous =
            crate::agent_session::providers::resolve_previous_provider(id, &installation.previous);
        let _ = self
            .state
            .registry
            .restore_dynamic_provider_shared_if_installed(
                id,
                &installation.installed,
                previous.as_ref(),
            );
    }

    /// Undo one virtual-model installation under the same ownership rule:
    /// only while the registry still holds this binding's exact registration.
    /// The nearest still-live displaced registration and route callback are
    /// put back; with no live displaced entry the key (and its callback) is
    /// removed.
    fn restore_virtual_model(
        &self,
        provider: &str,
        id: &str,
        installation: &VirtualModelInstallation,
    ) {
        crate::agent_session::providers::forget_native_virtual_installation(
            &self.state.registry,
            &self.binding_lifetime,
            provider,
            id,
        );
        let current = self
            .state
            .registry
            .virtual_model_registry()
            .get(provider, id);
        if current.as_ref() != Some(&installation.registration) {
            return;
        }
        match crate::agent_session::providers::resolve_previous_virtual_model(
            &installation.previous,
        ) {
            Some((previous, previous_route)) => {
                match self.state.registry.register_virtual_model(previous) {
                    Ok(()) => {
                        // `register` leaves the callback untouched. Install
                        // the displaced owner's callback explicitly so a
                        // restored JS route resumes with its registration.
                        self.state
                            .registry
                            .virtual_model_registry()
                            .set_route_callback(provider, id, previous_route);
                    }
                    Err(error) => {
                        crate::ext_diag!(
                            "[ext] virtual model {provider}/{id} restore failed: {error}"
                        );
                        // A failed restore must not leave this binding's dead
                        // registration paired with the previous owner's
                        // callback (P3-REVIEW2-04).
                        self.state.registry.unregister_virtual_model(provider, id);
                    }
                }
            }
            None => {
                self.state.registry.unregister_virtual_model(provider, id);
            }
        }
    }

    /// Provider ids with configured auth, under the host's permissive-empty
    /// convention (no readable environment = "cannot check", `has_auth` then
    /// answers `true`, exactly like the JS `hasConfiguredAuth`).
    ///
    /// The credential-environment read (settings + `models.json` + per-provider
    /// `auth.json` probes) is never performed on a warm call: a cached answer
    /// younger than [`AUTH_CACHE_TTL`] is returned as-is; an expired one is
    /// returned immediately while one background task refreshes it. Only the
    /// very first call (no cached answer) may block on the read. A concurrent
    /// cold caller seeing the in-flight slot answers permissively (`[]` = open)
    /// instead of stacking another blocking read.
    fn authenticated_providers(&self) -> Arc<[Arc<str>]> {
        let (stale, cold) = {
            let mut cache = self
                .state
                .auth
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cache
                .snapshot
                .as_ref()
                .map(|(read_at, providers)| (read_at.elapsed(), Arc::clone(providers)))
            {
                Some((elapsed, providers)) if elapsed < AUTH_CACHE_TTL => {
                    return providers;
                }
                Some((_, providers)) => {
                    if cache.refreshing {
                        return providers;
                    }
                    cache.refreshing = true;
                    (Some(providers), false)
                }
                None => {
                    if cache.refreshing {
                        return Arc::from(Vec::new());
                    }
                    cache.refreshing = true;
                    (None, true)
                }
            }
        };
        if cold {
            // Cold first call: one synchronous read is allowed. The refresh
            // flag is cleared on every exit path, including a panic.
            let providers = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load_authenticated_providers(
                    &self.state.registry,
                    &self.state.cwd,
                    &self.state.agent_dir,
                )
            }))
            .unwrap_or_else(|_| Arc::from(Vec::new()));
            let mut cache = self
                .state
                .auth
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.snapshot = Some((Instant::now(), Arc::clone(&providers)));
            cache.refreshing = false;
            providers
        } else {
            self.spawn_auth_refresh();
            stale.unwrap_or_else(|| Arc::from(Vec::new()))
        }
    }

    /// Refresh the cached credential snapshot off the caller's thread.
    ///
    /// Uses tokio's blocking pool when a runtime is current (the usual async
    /// tool/executor path) and a plain thread for synchronous embedders. At
    /// most one task runs per binding because the caller sets `refreshing`
    /// under the cache lock before spawning; the task clears it on completion
    /// (including a panic in the read, which is caught so the slot cannot stay
    /// wedged).
    fn spawn_auth_refresh(&self) {
        let registry = Arc::clone(&self.state.registry);
        let cwd = Arc::clone(&self.state.cwd);
        let agent_dir = Arc::clone(&self.state.agent_dir);
        let auth = Arc::clone(&self.state.auth);
        // Clear the single-flight slot even when the refresh closure never
        // runs: a failed `std::thread::spawn` and a blocking task dropped by a
        // shutting-down runtime both drop this guard without entering the
        // closure, and a panic inside the read unwinds through it too.
        struct RefreshFlagGuard(Arc<std::sync::Mutex<AuthCache>>);
        impl Drop for RefreshFlagGuard {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .refreshing = false;
            }
        }
        let refresh_guard = RefreshFlagGuard(Arc::clone(&auth));
        let refresh = move || {
            let _refresh_guard = refresh_guard;
            let providers = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load_authenticated_providers(&registry, &cwd, &agent_dir)
            }))
            .unwrap_or_else(|_| Arc::from(Vec::new()));
            let mut cache = auth
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.snapshot = Some((Instant::now(), providers));
            cache.refreshing = false;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // Detached: `has_auth` is synchronous and must not await the
                // refresh. A shutdown runtime simply drops the queued task;
                // the join handle is intentionally discarded.
                drop(handle.spawn_blocking(refresh));
            }
            Err(_) => {
                let _ = std::thread::spawn(refresh);
            }
        }
    }
}

/// One credential-environment read shared by the cold and background paths.
/// Counted by the host's `#[doc(hidden)]` `live_auth_disk_reads` probe so a
/// test can pin "one read for N hot-path calls".
///
/// `agent_dir` is the SESSION's resolved agent directory: the credential scan
/// (`models.json` `apiKey` entries and `auth.json` live there) follows it
/// instead of the process environment, so an embedder or a test that owns its
/// agent dir never observes another agent's credentials.
fn load_authenticated_providers(
    registry: &ProviderRegistry,
    cwd: &Path,
    agent_dir: &Path,
) -> Arc<[Arc<str>]> {
    crate::plugins::host::record_live_auth_disk_read();
    match crate::ai::providers::load_pi_environment_in(agent_dir, Some(cwd)) {
        Ok(environment) => registry
            .providers()
            .iter()
            .filter(|provider| {
                crate::ai::providers::has_configured_auth_in(
                    agent_dir,
                    provider.id(),
                    &environment.api_keys,
                )
            })
            .map(|provider| Arc::<str>::from(provider.id()))
            .collect::<Vec<_>>()
            .into(),
        Err(_) => Arc::from(Vec::new()),
    }
}

impl ProviderService for LiveProviderService {
    fn register_provider(&self, id: &str, config: JsonValue) {
        // Runtime JSON registration is applied immediately to the shared
        // dynamic overlay (the same map JS definitions land in), so a native
        // plugin's `registerProvider` is visible to the very next
        // `models`/stream lookup instead of waiting for the next prompt sync.
        let dynamic = match crate::agent_session::providers::runtime_dynamic_provider_config(
            &self.state.registry,
            id,
            &config,
        ) {
            Ok(dynamic) => dynamic,
            Err(error) => {
                crate::ext_diag!("[ext] provider `{id}` runtime registration skipped: {error}");
                return;
            }
        };
        // Snapshot the entry this installation displaces BEFORE writing the
        // overlay (SNAP7's previous-chain pattern). A parent/sibling or JS
        // definition with the same id is restored on teardown instead of
        // being lost, and the chain records each displaced owner's liveness so
        // a parent that tore down first is skipped. When the displaced entry
        // is this binding's own earlier allocation, the chain recorded by the
        // FIRST install is kept so re-registering cannot make teardown
        // restore a dead intermediate.
        let displaced = self.state.registry.dynamic_provider(id);
        let previous = crate::agent_session::providers::native_dynamic_previous_chain(
            &self.state.registry,
            &self.binding_lifetime,
            id,
            displaced.as_ref(),
        );
        match self
            .state
            .registry
            .register_dynamic_provider_shared(id.to_owned(), dynamic)
        {
            Ok(provider) => {
                crate::agent_session::providers::record_native_dynamic_installation(
                    &self.state.registry,
                    &self.binding_lifetime,
                    id,
                    Arc::downgrade(&provider),
                    previous.clone(),
                );
                // SNAP8 P2-1: the runtime JSON/OAuth provider belongs to THIS
                // session's overlay. Parent/sibling lookups skip the shared
                // entry this session owns while it is alive.
                self.state.registry.register_session_dynamic_provider(
                    &self.session_key,
                    id,
                    &provider,
                );
                self.registered_json_providers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        id.to_owned(),
                        JsonProviderInstallation {
                            installed: Arc::downgrade(&provider),
                            previous,
                        },
                    );
            }
            Err(error) => {
                crate::ext_diag!("[ext] provider `{id}` runtime registration failed: {error}");
            }
        }
    }

    fn unregister_provider(&self, id: &str) {
        // Typed registrations are owner-keyed in the plugin-owned table.
        let _ = self
            .state
            .registry
            .unregister_plugin_provider(self.binding_id, id);
        // Runtime JSON registrations live in the shared dynamic overlay; undo
        // this binding's installation only while it is still the exact
        // allocation this binding installed. The displaced entry (JS
        // definition or parent/sibling pass) is put back; a registration that
        // replaced ours is untouched.
        let owned = self
            .registered_json_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        if let Some(installation) = owned {
            self.restore_json_provider(id, &installation);
            self.state
                .registry
                .remove_session_dynamic_provider_if_installed(
                    &self.session_key,
                    id,
                    &installation.installed,
                );
        }
    }

    fn register_provider_impl(&self, provider: ProviderBox) {
        // Typed providers go into the plugin-owned table keyed by this
        // binding's owner id. Unlike the dynamic overlay, that table stacks
        // registrations per id, so a parent/sibling sharing this registry can
        // register the same id and neither teardown deletes the other's entry.
        // The session tag keeps the entry invisible to other sessions
        // (SNAP8 P2-1).
        self.state.registry.register_plugin_provider_for_session(
            self.binding_id,
            &self.session_key,
            provider,
        );
    }

    fn register_auth_hooks(&self, provider_id: &str, hooks: Arc<dyn ProviderAuthHooks>) {
        // Process-wide table (auth entry points run outside a session) plus a
        // per-binding ownership record for teardown. Registrations are scoped
        // to THIS session key: a live child's hook no longer shadows the
        // parent's for `login_for_session` / `resolve_auth_for`.
        provider_auth_hook_registry().register_for(
            Some(&self.session_key),
            provider_id,
            Arc::clone(&hooks),
        );
        self.registered_auth_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.to_owned(), hooks);
    }

    fn unregister_auth_hooks(&self, provider_id: &str) {
        let owned = self
            .registered_auth_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider_id);
        // Remove this session's exact registration only; a newer binding or
        // the global hook keeps its own entry.
        if let Some(hooks) = owned {
            let _ = provider_auth_hook_registry().unregister_if_for(
                Some(&self.session_key),
                provider_id,
                &hooks,
            );
        }
    }

    fn auth_hooks(&self, provider_id: &str) -> Option<Arc<dyn ProviderAuthHooks>> {
        provider_auth_hook_registry().get_for(Some(&self.session_key), provider_id)
    }

    fn register_virtual_model(&self, definition: JsonValue) {
        // The per-binding source tag keeps this registration out of the
        // plugin-registry sync's `plugin:` stale sweep and makes teardown's
        // value comparison session-specific (two sessions registering the
        // same provider/id never match each other's value).
        let source = format!("native-plugin:{}", self.binding_id);
        let registration = match VirtualModelRegistration::from_wire(&definition, &source) {
            Ok(registration) => registration,
            Err(error) => {
                crate::ext_diag!("[ext] virtual model runtime registration skipped: {error}");
                return;
            }
        };
        let key = (registration.provider.clone(), registration.id.clone());
        // Snapshot what this installation displaces before the upsert: a
        // parent/sibling registration or a JS definition under the same key
        // is restored when this binding unregisters. The route callback is
        // part of the entry: the native upsert leaves it in place, so the
        // registration below explicitly clears it while THIS binding owns the
        // key, and the chain restores the displaced owner's callback on
        // teardown (SNAP7 owner-chain semantics, P2-REVIEW2-02).
        let displaced_registration = self
            .state
            .registry
            .virtual_model_registry()
            .get(&key.0, &key.1);
        let displaced_route = self
            .state
            .registry
            .virtual_model_registry()
            .route_callback(&key.0, &key.1);
        let previous = crate::agent_session::providers::native_virtual_previous_chain(
            &self.state.registry,
            &self.binding_lifetime,
            &key.0,
            &key.1,
            displaced_registration.as_ref(),
            displaced_route.as_ref(),
        );
        match self
            .state
            .registry
            .register_virtual_model(registration.clone())
        {
            Ok(()) => {
                // A native registration carries no route callback. Clearing
                // the displaced callback here prevents a parent/JS route from
                // continuing to decide this binding's requests; teardown
                // restores it from the chain.
                self.state
                    .registry
                    .virtual_model_registry()
                    .set_route_callback(&key.0, &key.1, None);
                crate::agent_session::providers::record_native_virtual_installation(
                    &self.state.registry,
                    &self.binding_lifetime,
                    &key.0,
                    &key.1,
                    registration.clone(),
                    previous.clone(),
                );
                self.registered_virtual_models
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        key,
                        VirtualModelInstallation {
                            registration,
                            previous,
                        },
                    );
            }
            Err(error) => {
                crate::ext_diag!(
                    "[ext] virtual model `{}/{}` runtime registration failed: {error}",
                    registration.provider,
                    registration.id
                );
            }
        }
    }

    fn unregister_virtual_model(&self, provider: &str, id: &str) {
        let key = (provider.to_owned(), id.to_owned());
        let owned = self
            .registered_virtual_models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        // Restore only while the registry still holds this binding's exact
        // registration: a JS/definition sync or a sibling that re-registered
        // the same key keeps its value (and its route callback).
        if let Some(installation) = owned {
            self.restore_virtual_model(provider, id, &installation);
        }
    }

    fn physical_model(&self, provider: &str, id: &str) -> Option<Arc<Model>> {
        // The registry resolves virtual -> physical and returns the typed
        // model; one `Arc` wraps it for the ABI.
        self.state
            .registry
            .get_physical_model(provider, id)
            .map(Arc::new)
    }

    fn has_auth(&self, provider: &str) -> bool {
        let authenticated = self.authenticated_providers();
        authenticated.is_empty() || authenticated.iter().any(|id| id.as_ref() == provider)
    }

    fn complete(
        &self,
        model: &Model,
        context: Arc<pir_ai_types::Context>,
        options: crate::plugins::plugin::services::CompleteOptions,
    ) -> ServiceFuture<'static, ServiceResult<pir_ai_types::AssistantMessage>> {
        let registry = Arc::clone(&self.state.registry);
        let session = self.state.session();
        let session_key = self.session_key.clone();
        let model = model.clone();
        Box::pin(async move {
            // Fail closed for a model the session registry does not know:
            // streaming it would produce a provider-unknown error event and
            // obscure the real boundary. Resolve this through the session
            // when one is live: `registry.get_model` is process-global and
            // compares against the shared last writer, so a parent/child pair
            // registering the same provider id with different model ids made
            // the parent's own model look "unknown" while the child was alive
            // (SNAP9 P2-S8-3). A model installed by `register_provider_impl`
            // is in the session's typed table, so it passes.
            let known = match session.as_ref() {
                Some(_) => registry
                    .get_model_for_session(&session_key, &model.provider, &model.id)
                    .is_some(),
                None => registry.get_model(&model.provider, &model.id).is_some(),
            };
            if !known {
                return Err(PluginServiceError::failed(format!(
                    "providers: cannot complete unknown model {}/{} (register the provider first)",
                    model.provider, model.id
                )));
            }

            // A virtual model is a catalog entry, not a provider. Reuse the
            // session request projection (`resolve_virtual_request`): static
            // physical route, per-request `route` callback with fallback, and
            // the registration's `systemPrompt` prepended to the context. A
            // missing/unresolvable physical model keeps the requested model,
            // which then fails through the normal unknown-provider path
            // instead of silently completing something else.
            let thinking_level = session
                .as_ref()
                .map(|session| session.current_thinking().to_string());
            let mut context = context;
            let request_model = match crate::agent_session::providers::resolve_virtual_request(
                &registry,
                &model,
                &mut context,
                thinking_level.as_deref(),
            )
            .await
            {
                // `resolve_virtual_request` already applies the virtual
                // registration's `modelOverride.maxTokens` to the routed
                // physical model — the same projection the session prompt
                // uses, so the two paths cannot diverge.
                Ok(Some((_registration, physical))) => physical,
                Ok(None) => model.clone(),
                Err(error) => {
                    crate::ext_diag!(
                        "[ext] virtual model {}/{} complete routing failed: {error}",
                        model.provider,
                        model.id
                    );
                    model.clone()
                }
            };
            // Build the request through the session's own option path
            // (explicit API key for THIS provider, retry knobs, session
            // identity, provider stream hooks). `actor_hooks: false` is the
            // `modelRegistry.complete` contract: dispatching provider hooks
            // inline from inside a plugin call would re-enter the extension
            // actor. Without a live session the request still runs on the
            // registry with the caller's options.
            let signal = options
                .signal
                .as_ref()
                .map(CancellationHandle::abort_signal);
            let mut stream_options = match &session {
                Some(session) => {
                    session.stream_options_with_actor_hooks(&request_model, signal, false)
                }
                None => StreamOptions {
                    signal,
                    ..StreamOptions::default()
                },
            };
            if options.max_tokens.is_some() {
                // The caller's explicit cap wins over the registration's
                // `modelOverride.maxTokens` carried by `request_model`.
                stream_options.max_tokens = options.max_tokens;
            }
            if options.temperature.is_some() {
                stream_options.temperature = options.temperature;
            }
            // `stream_resolving_auth` is the session request path: it resolves
            // auth.json/models.json/ambient credentials for THIS model's
            // provider and dispatches keyless providers without requiring a
            // credential. That is the same capability `modelRegistry.complete`
            // has on the JS side.
            let stream = registry.stream_resolving_auth_for(
                Some(&session_key),
                request_model,
                context,
                stream_options,
            );
            match stream.drain_and_result().await {
                Some(message) => Ok((*message).clone()),
                None => Err(PluginServiceError::failed(
                    "providers: completion stream did not terminate",
                )),
            }
        })
    }

    fn mcp_servers(&self) -> Arc<[RegisteredMcpServer]> {
        #[cfg(feature = "mcp")]
        {
            let Some(host) = self.state.host() else {
                return Arc::from(Vec::new());
            };
            let Some(manager) = host.mcp_manager() else {
                return Arc::from(Vec::new());
            };
            // Extension registrations only (upstream `getMcpServers`); the
            // config is inherently JSON and crosses as `Arc<JsonValue>`.
            let servers: Vec<RegisteredMcpServer> = manager
                .registry()
                .list()
                .into_iter()
                .filter_map(|entry| {
                    let path = match &entry.source {
                        crate::mcp::registry::McpServerSource::Extension(path) => path,
                        _ => return None,
                    };
                    Some(RegisteredMcpServer {
                        name: Arc::from(entry.name.as_str()),
                        config: Arc::new(
                            serde_json::to_value(&entry.config).unwrap_or(JsonValue::Null),
                        ),
                        extension_path: Some(Arc::from(Path::new(path))),
                    })
                })
                .collect();
            Arc::from(servers)
        }
        #[cfg(not(feature = "mcp"))]
        {
            Arc::from(Vec::new())
        }
    }
}

impl Drop for LiveProviderService {
    fn drop(&mut self) {
        // Session/plugin-context teardown: remove only the hooks this binding
        // still owns. A later session that registered the same provider id
        // keeps its own (session-scoped) hook.
        let owned = std::mem::take(
            &mut *self
                .registered_auth_hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (provider_id, hooks) in owned {
            let _ = provider_auth_hook_registry().unregister_if_for(
                Some(&self.session_key),
                &provider_id,
                &hooks,
            );
        }

        // Typed providers: remove exactly this binding's owner slots. Other
        // owners' registrations of the same id remain visible.
        self.state
            .registry
            .unregister_plugin_provider_owner(self.binding_id);

        // Runtime JSON registrations: identity-check the shared dynamic map so
        // a JS definition or sibling pass that replaced the entry survives,
        // and restore the entry this binding displaced when it is still ours.
        let json_providers = std::mem::take(
            &mut *self
                .registered_json_providers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (id, installation) in json_providers {
            self.restore_json_provider(&id, &installation);
            self.state
                .registry
                .remove_session_dynamic_provider_if_installed(
                    &self.session_key,
                    &id,
                    &installation.installed,
                );
        }

        // Virtual models: value-check per installation so only this binding's
        // exact entry is undone; the displaced registration and route
        // callback are restored for a parent/JS definition under the same key.
        let virtual_models = std::mem::take(
            &mut *self
                .registered_virtual_models
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for ((provider, id), installation) in virtual_models {
            self.restore_virtual_model(&provider, &id, &installation);
        }

        // Defensive sweep: any ownership record this binding left outside the
        // per-entry maps (a failed mid-registration, a future registration
        // path) must not outlive its liveness token.
        crate::agent_session::providers::forget_native_binding_installations(
            &self.state.registry,
            &self.binding_lifetime,
        );
    }
}
