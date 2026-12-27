use super::*;

impl AgentSession {
    /// Arm a `Drop` guard that restores (or removes) the dynamic provider
    /// entries THIS session installed in its (possibly parent-shared)
    /// registry when the guard is dropped. The subagent child holds it for the
    /// whole run so a cancelled `run_child` future cleans up too, not only the
    /// normal `shutdown` tail.
    ///
    /// Each entry is changed only while it is still identical to the `Weak`
    /// recorded by this session's last provider sync; a parent/sibling that
    /// re-registered the id afterwards keeps its entry. When the entry is
    /// still ours, the nearest still-live provider in the captured restore
    /// chain is put back instead of deleting the id, so the parent's next
    /// model request in the same prompt keeps resolving its own provider
    /// (SNAP6 P1-1). Entries whose owner session has already torn down are
    /// skipped (SNAP7 P2-3).
    pub fn provider_sync_cleanup_guard(&self) -> impl Drop {
        ProviderSyncCleanupGuard {
            registry: Arc::clone(&self.registry),
            scope: self.registry.refresh_scope_id(),
            session: provider_sync_session_identity(self),
            provider_session: self.provider_session_key(),
        }
    }

    /// `/login` for THIS session: resolves the provider through the session
    /// overlay before the shared dynamic map, so a live subagent child's
    /// OAuth flow (wrong session/cwd) is never executed (SNAP8 P2-1).
    pub async fn login_provider(
        &self,
        provider_id: &str,
        auth_type: pir_ai_types::AuthType,
        interaction: &dyn crate::ai::auth::AuthInteraction,
        options: &crate::ai::auth::LoginOptions,
    ) -> pir_ai_types::error::AiResult<crate::plugins::services::ProviderAuth> {
        self.registry
            .login_for_session(
                &self.provider_session_key(),
                provider_id,
                auth_type,
                interaction,
                options,
            )
            .await
    }

    /// Model/credential refresh for THIS session: provider lookup (and the
    /// OAuth credential refresh inside it) uses the session overlay first
    /// (SNAP8 P2-1).
    pub async fn refresh_provider_models(
        &self,
        options: crate::ai::provider::ModelsRefreshOptions,
    ) -> crate::ai::provider::ModelsRefreshResult {
        self.registry
            .refresh_for_session(&self.provider_session_key(), options)
            .await
    }

    /// The OAuth flow of one provider as THIS session sees it (SNAP10
    /// P2-S8-2). The TUI uses it for `/login` rows and subscription labels:
    /// a live child's overlay entry can never answer for the parent, while a
    /// session-less caller keeps [`crate::ai::auth::oauth_flow_for`]'s static
    /// behavior.
    pub fn oauth_flow_for_provider(
        &self,
        provider_id: &str,
    ) -> Option<crate::ai::auth::OAuthFlowBox> {
        self.registry
            .provider_box_for_session_for_test(&self.provider_session_key(), provider_id)
            .and_then(|provider| provider.oauth_flow())
    }

    /// Resolve a provider's request auth through THIS session (SNAP10
    /// P2-S8-2): `ProviderRegistry::get_auth_for_session` uses the session
    /// overlay for the provider/OAuth flow and refreshes an expiring stored
    /// credential inside the store lock. Used by the TUI `/share` Radius token
    /// path; `None`/`Err` means the provider is unknown or unconfigured.
    pub async fn get_auth_for_provider(
        &self,
        provider_id: &str,
    ) -> pir_ai_types::error::AiResult<Option<pir_ai_types::AuthResult>> {
        let session = self.provider_session_key();
        let model = self
            .registry
            .get_provider_models_for_session(&session, provider_id)
            .into_iter()
            .next()
            .or_else(|| {
                (self.current_model().provider == provider_id).then(|| self.current_model())
            })
            .ok_or_else(|| {
                pir_ai_types::error::AiError::UnknownProvider(provider_id.to_string())
            })?;
        self.registry.get_auth_for_session(&session, &model).await
    }

    /// `(provider, model)` pairs visible to THIS session, for the TUI model
    /// selectors (SNAP10 P2-S8-2). Provider ids come from the live registry
    /// (catalog + plugin/dynamic entries); each list is resolved through the
    /// session overlay, so a child's same-id provider cannot replace the
    /// parent's models. Virtual overlay entries are appended like
    /// `ProviderRegistry::get_models`.
    pub fn provider_model_pairs(&self) -> Vec<(String, String)> {
        let session = self.provider_session_key();
        let mut pairs = std::collections::BTreeSet::new();
        for provider in self.registry.providers() {
            let id = provider.id().to_string();
            for model in self.registry.get_provider_models_for_session(&session, &id) {
                pairs.insert((model.provider, model.id));
            }
        }
        for registration in self.registry.virtual_models() {
            pairs.insert((registration.provider, registration.id));
        }
        pairs.into_iter().collect()
    }

    /// Test seam for the child-teardown cleanup guard: dropping the returned
    /// value runs exactly the synchronous cleanup `run_child` performs when
    /// its child session ends (SNAP4 review P2-1 / SNAP6 P1-1).
    #[doc(hidden)]
    pub fn provider_sync_cleanup_guard_for_test(&self) -> impl Drop {
        self.provider_sync_cleanup_guard()
    }

    /// Convert `pi.registerProvider` definitions 鈥?from the unified plugin
    /// registry (JS extensions and Rust builtins alike) 鈥?into real registry
    /// providers. Idempotent: definitions are upserted by provider id, and an
    /// unchanged definition set with unchanged installed model content short-
    /// circuits before any dynamic provider `Arc` is rebuilt. Async: a
    /// `refreshModels` hook (upstream
    /// `ProviderConfig.refreshModels`) refreshes the model list through a
    /// bounded JS round trip at registration.
    pub(in crate::agent_session) async fn sync_plugin_providers(&self, plugins: &PluginHost) {
        let defs = plugins.registry().provider_defs();
        // Idempotent fast path (P2-新-1): re-applying an unchanged definition
        // set used to rebuild every dynamic provider `Arc` on every prompt,
        // which invalidated the session catalog cache by address even though
        // the catalog was identical. The stamp is scoped to this session
        // (registry scope + session identity) and records both the resolved
        // definition set and the model content it installed; a changed
        // definition, a changed credential env value, or
        // an external provider replacement/removal falls through to the full
        // loop. Definitions with per-prompt semantics (`refreshModels` window,
        // `streamSimple` JS handle) always take the full loop.
        let needs_live_pass = defs.iter().any(provider_def_needs_live_pass);
        let sync_signature = provider_sync_signature(&defs);
        let scope = self.registry.refresh_scope_id();
        let session = provider_sync_session_identity(self);
        let provider_session = self.provider_session_key();
        // Keep the previous pass's ownership records (including the entries it
        // displaced) available to the full pass: a partial/cancelled pass must
        // still leave a cleanup record for definitions it does not reach, and
        // a removed definition must stay removable at teardown (SNAP6 P2-2).
        let prior_installations = provider_sync_session_installations(scope, session);
        if needs_live_pass {
            // A live pass installs per-prompt state (`refreshModels` window,
            // `streamSimple` JS handle) and may not write a fast-path stamp.
            // Demote any stamp from an earlier plain pass so a later reversion
            // to the same plain definition cannot short-circuit and leave the
            // JS-stream provider installed (P2-2). The pass keeps the
            // installed ownership records and writes cleanup stubs as it
            // installs, so a cancelled pass is still reclaimable by child
            // teardown.
            demote_provider_sync_stamp(scope, session);
        } else if let Some(signature) = sync_signature {
            let models = provider_sync_models(self, &defs);
            let candidate = {
                let mut stamps = provider_sync_stamps()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Prune dead sessions before the lookup: a dead child's stamp
                // must not be observable even if the allocator reuses its
                // identity address for a new child of the same shared registry
                // (the Weak still reports zero strong references for the old
                // allocation).
                retain_live_provider_sync_stamps(&mut stamps);
                stamps.get(&(scope, session)).map(|stamp| {
                    (
                        stamp.definitions,
                        stamp.models.clone(),
                        stamp.installed.clone(),
                        stamp.fast_path,
                    )
                })
            };
            // The dynamic map is shared across sessions; a matching stamp only
            // means this session's last pass installed the same definitions,
            // not that its allocations are still the ones the registry
            // resolves. A subagent child's pass replaces them (and binds its
            // own OAuth flow), so verify the exact `Arc`s before short-
            // circuiting (SNAP4 P2-新-1). The check runs after dropping the
            // stamp lock to keep the lock order off the dynamic-map lock.
            if let Some((stamped_signature, stamped_models, installed, fast_path)) = candidate {
                if fast_path
                    && stamped_signature == signature
                    && stamped_models == models
                    && provider_sync_installations_match(&self.registry, &installed)
                {
                    return;
                }
            }
        }
        // The shared map as it is BEFORE this pass installs anything: the
        // entry each successful registration displaces is the `previous` that
        // child teardown restores (SNAP6 P1-1).
        let dynamic_before = self
            .registry
            .dynamic
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut applied_all = true;
        // The providers THIS pass installed, as identity witnesses for the
        // fast path. Kept per pass (not snapshotted from the shared map): the
        // map is last-writer-wins across sessions sharing this registry, so a
        // post-pass read could observe a sibling's replacement.
        let mut installed: Vec<(String, std::sync::Weak<dyn crate::ai::provider::Provider>)> =
            Vec::new();
        for def in &defs {
            let Some(id) = def.get("id").and_then(JsonValue::as_str) else {
                applied_all = false;
                continue;
            };
            let config = def.get("config").cloned().unwrap_or(JsonValue::Null);
            // Provider-level `headers`/`authHeader` (upstream ProviderConfig
            // headers/authHeader, #22): provider headers merge under per-model
            // headers (model entries win), and `authHeader: true` stamps
            // `Authorization: Bearer <key>` with the resolved API key
            // (upstream withConfiguredAuth). The merge runs AFTER the refresh
            // below: `refreshModels` replaces the model list wholesale, so
            // merging only the configured entries would drop the provider's
            // Authorization/custom headers from every refreshed model.
            let provider_headers = apply_provider_headers(&config);
            let auth_header = config
                .get("authHeader")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            let mut models = match parse_provider_models(&config) {
                Ok(models) => models,
                Err(error) => {
                    crate::ext_diag!("[ext] provider `{id}` skipped: {error}");
                    applied_all = false;
                    continue;
                }
            };
            let resolved_key = config
                .get("apiKey")
                .and_then(JsonValue::as_str)
                .map(interpolate_api_key)
                .filter(|key| !key.is_empty());
            if auth_header && resolved_key.is_none() {
                crate::ext_diag!(
                    "[ext] provider `{id}`: authHeader requires a resolved API key; requests will fail auth"
                );
            }
            // `refreshModels: true` marker (upstream
            // `ProviderConfig.refreshModels`, types.ts:1941): the registered
            // JS callback refreshes the model list through the
            // `provider:refreshModels` synthetic event; a non-empty result
            // replaces the configured models (upstream refreshModels
            // semantics).
            if config.get("refreshModels").and_then(JsonValue::as_bool) == Some(true) {
                let fingerprint = provider_config_fingerprint(&config);
                let stamp_scope = self.registry.refresh_scope_id() as usize;
                if !refresh_models_due(stamp_scope, id, fingerprint) {
                    // Inside the window with an unchanged definition: do not
                    // pay the network refresh again, and do not overwrite the
                    // previously refreshed list with the configured (stale)
                    // one. The cached list is the refresh's own outcome; a
                    // session whose registry was never populated (a second
                    // session in this process sharing the stamp) restores it
                    // instead of falling through to the configured models.
                    let cached = cached_refresh_models(stamp_scope, id, fingerprint)
                        .and_then(|models| parse_refreshed_models(&config, &models));
                    let restored = cached.or_else(|| {
                        read_provider_catalog(self, id)
                            .and_then(|entry| restore_models_from_store(&config, id, &entry))
                            .or_else(|| {
                                let existing = self.registry.get_provider_models(id);
                                (!existing.is_empty()).then_some(existing)
                            })
                    });
                    if let Some(restored) = restored {
                        models = restored;
                    }
                } else {
                    // The persisted catalog is the provider-scoped snapshot the
                    // refresh callback sees as `context.stored` (upstream
                    // `ModelsStore.read` -> `RefreshModelsContext.stored`). It is
                    // also the cross-restart fallback when the refresh yields no
                    // usable models (offline start / callback failure).
                    //
                    // The wire copy exists only for the JS refresh callback. A host
                    // whose dispatch has no JS handler for the synthetic event (a
                    // builtin-only plan, or a native provider definition that never
                    // installed a JS callback) never reads `context.stored`, so the
                    // store is not even read here; the restore paths below read it
                    // on demand, and the store's stamp cache makes a repeat read a
                    // metadata probe rather than a file parse.
                    let js_reads_stored = plugins.has_handlers("provider:refreshModels");
                    let mut payload = serde_json::json!({ "providerId": id });
                    if js_reads_stored {
                        if let Some(entry) = read_provider_catalog(self, id) {
                            // The entry is owned here, so move its model list into
                            // the payload instead of deep-copying it.
                            payload["stored"] = entry.into_wire();
                        }
                    }
                    // The wire list a successful refresh produced. Cached on the
                    // stamp so a later session inside the window restores the
                    // refreshed models instead of the configured (stale) ones;
                    // a failed/empty refresh caches `None` (there is no fresh
                    // list to serve).
                    let mut refreshed_wire: Option<JsonValue> = None;
                    match plugins.emit("provider:refreshModels", &mut payload).await {
                        Ok(outcome) => {
                            // `publish({persist})` persistence (upstream
                            // `ModelsPublication.persist`): `null` deletes the
                            // provider entry, an object upserts it. The JS side
                            // records the last publication on the event outcome;
                            // writing it here keeps ModelsStore the single owner
                            // of the file lock.
                            let mut persisted_in_refresh = false;
                            if let Some(publication) = outcome.result.get("persist") {
                                persisted_in_refresh = true;
                                persist_provider_catalog(self, id, publication);
                            }
                            let refreshed_config = serde_json::json!({
                                "baseUrl": config.get("baseUrl").cloned().unwrap_or(JsonValue::Null),
                                "api": config.get("api").cloned().unwrap_or(JsonValue::Null),
                                "models": outcome
                                    .result
                                    .get("models")
                                    .cloned()
                                    .unwrap_or(JsonValue::Null),
                            });
                            match parse_provider_models(&refreshed_config) {
                                Ok(refreshed) if !refreshed.is_empty() => {
                                    refreshed_wire = outcome.result.get("models").cloned();
                                    models = refreshed;
                                }
                                _ => {
                                    // Keep the persisted catalog when the refresh
                                    // returned nothing usable (the callback may be
                                    // offline or have failed). A publish that
                                    // already provided models is authoritative, so
                                    // it does not fall back to the pre-refresh
                                    // stored snapshot.
                                    let restored = (!persisted_in_refresh)
                                        .then(|| {
                                            read_provider_catalog(self, id).and_then(|entry| {
                                                restore_models_from_store(&config, id, &entry)
                                            })
                                        })
                                        .flatten();
                                    if let Some(restored) = restored {
                                        models = restored;
                                    } else {
                                        crate::ext_diag!(
                                        "[ext] provider `{id}`: refreshModels returned no usable models; keeping the configured list"
                                    );
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            // Dispatch failure is not persisted away: restore the
                            // cached catalog when one exists.
                            let restored = read_provider_catalog(self, id)
                                .and_then(|entry| restore_models_from_store(&config, id, &entry));
                            let restored_from_store = restored.is_some();
                            if let Some(restored) = restored {
                                models = restored;
                            }
                            crate::ext_diag!(
                                "[ext] provider `{id}`: refreshModels dispatch failed: {error}{}",
                                if restored_from_store {
                                    "; restored the persisted catalog"
                                } else {
                                    "; keeping the configured list"
                                }
                            );
                        }
                    }
                    mark_refresh_models(stamp_scope, id, fingerprint, refreshed_wire);
                }
            }
            // Re-apply the configured provider/model headers and authHeader to
            // whichever list won (configured, refreshed, or restored).
            apply_configured_headers(
                &mut models,
                provider_headers.as_ref(),
                auth_header,
                resolved_key.as_deref(),
            );
            // `streamSimple: true` marker (upstream `ProviderConfig.streamSimple`):
            // the provider streams through the extension's JS callback via the
            // reserved `__pir_stream:` hook channel (providers/js_stream.rs).
            if config.get("streamSimple").and_then(JsonValue::as_bool) == Some(true) {
                let Some(js) = plugins.js_handle().cloned() else {
                    crate::ext_diag!(
                        "[ext] provider `{id}` skipped: streamSimple requires the JS extension runtime"
                    );
                    applied_all = false;
                    continue;
                };
                match crate::ai::providers::RegisterJsStreamProviderShared::register_js_stream_provider_shared(
                    self.registry.as_ref(),
                    id.to_string(),
                    models,
                    js,
                ) {
                    Ok(registered) => {
                        // The live pass writes only a cleanup-only stamp, but
                        // it must record this installation for child teardown.
                        record_provider_installation(
                            &self.registry,
                            &provider_session,
                            &mut installed,
                            id,
                            &registered,
                        );
                        persist_provider_sync_installations(
                            self,
                            scope,
                            &dynamic_before,
                            &prior_installations,
                            &installed,
                        );
                    }
                    Err(error) => {
                        crate::ext_diag!("[ext] provider `{id}` registration failed: {error}");
                        applied_all = false;
                    }
                }
                continue;
            }
            if models.is_empty() {
                // Upstream `applyExtension` (provider-composer.ts:341-351): a
                // model-less definition with a `baseUrl` OVERRIDES the URL for
                // the provider's existing models (e.g. rewriting the anthropic
                // baseUrl); the dynamic overlay wins over the static registry
                // entry on every lookup, and unregistering restores the
                // built-in. Without a `baseUrl` the definition carries no
                // applicable change.
                let Some(base_url) = config
                    .get("baseUrl")
                    .and_then(JsonValue::as_str)
                    .filter(|url| !url.is_empty())
                else {
                    // Nothing was installed for this definition, so this pass
                    // must not write a stamp that claims every definition is
                    // fully applied (review-snap3 P3-5).
                    applied_all = false;
                    continue;
                };
                let existing = self.registry.get_provider_models(id);
                if existing.is_empty() {
                    crate::ext_diag!(
                        "[ext] provider `{id}` skipped: baseUrl-only override but the provider has no known models"
                    );
                    applied_all = false;
                    continue;
                }
                let overridden: Vec<pir_ai_types::Model> = existing
                    .into_iter()
                    .map(|mut model| {
                        model.base_url = base_url.to_string();
                        model
                    })
                    .collect();
                let compat = match parse_provider_compat(&config) {
                    Ok(compat) => compat,
                    Err(error) => {
                        crate::ext_diag!("[ext] provider `{id}` baseUrl override failed: {error}");
                        applied_all = false;
                        continue;
                    }
                };
                let dynamic = DynamicProviderConfig {
                    base_url: base_url.to_string(),
                    models: overridden,
                    compat,
                    ..DynamicProviderConfig::default()
                };
                match self
                    .registry
                    .register_dynamic_provider_shared(id.to_string(), dynamic)
                {
                    Ok(registered) => {
                        record_provider_installation(
                            &self.registry,
                            &provider_session,
                            &mut installed,
                            id,
                            &registered,
                        );
                        persist_provider_sync_installations(
                            self,
                            scope,
                            &dynamic_before,
                            &prior_installations,
                            &installed,
                        );
                    }
                    Err(error) => {
                        crate::ext_diag!("[ext] provider `{id}` baseUrl override failed: {error}");
                        applied_all = false;
                    }
                }
                continue;
            }
            // The wire API id routes through `build_provider_from_models`
            // (providers/construction.rs), which maps `google-generative-ai`
            // to the dedicated Google adapter — the same adapter the built-in
            // catalog provider uses (upstream routes by model.api).
            let api = config
                .get("api")
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_string();
            let compat = match parse_provider_compat(&config) {
                Ok(compat) => compat,
                Err(error) => {
                    crate::ext_diag!("[ext] provider `{id}` skipped: {error}");
                    applied_all = false;
                    continue;
                }
            };
            let dynamic = DynamicProviderConfig {
                base_url: config
                    .get("baseUrl")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string(),
                api_key: config
                    .get("apiKey")
                    .and_then(JsonValue::as_str)
                    .map(interpolate_api_key),
                api,
                models,
                compat,
                refresh: None,
            };
            match self
                .registry
                .register_dynamic_provider_shared(id.to_string(), dynamic)
            {
                Ok(registered) => {
                    let mut installed_provider = registered;
                    if let Some(api_key) = config
                        .get("apiKey")
                        .and_then(JsonValue::as_str)
                        .map(interpolate_api_key)
                        .filter(|key| !key.is_empty())
                    {
                        self.extension_api_keys
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(id.to_string(), api_key);
                    }
                    // Upstream ProviderConfig.oauth (#12): attach the
                    // extension's OAuth flow so `/login` and the auth-status
                    // surfaces discover it through `Provider::oauth_flow` (the
                    // flow executes the JS login/refresh callbacks; the /login
                    // TUI seam drives it via the standard flow interface).
                    if config
                        .get("oauth")
                        .and_then(|oauth| oauth.get("login"))
                        .and_then(JsonValue::as_bool)
                        == Some(true)
                    {
                        if let Some(js) = plugins.js_handle() {
                            let display_name = config
                                .get("oauth")
                                .and_then(|oauth| oauth.get("name"))
                                .and_then(JsonValue::as_str)
                                .unwrap_or(id)
                                .to_string();
                            let is_subscription = config
                                .get("oauth")
                                .and_then(|oauth| oauth.get("isSubscription"))
                                .and_then(JsonValue::as_bool)
                                .unwrap_or(false);
                            // Bind the flow to this session's runtime through a
                            // WEAK handle (SNAP4 P2-新-1): the overlay is kept
                            // in the (possibly parent-shared) registry, and a
                            // strong `ExtensionHandle` clone here used to pin
                            // the child's actor/QuickJS runtime after the
                            // child session and its `ChildRuntime` dropped.
                            // The flow re-binds a fresh `JsOAuthFlow` per
                            // login/refresh and fails cleanly once the owning
                            // runtime is gone.
                            if let Some(flow) =
                                js.weak_oauth_flow(id.to_string(), display_name, is_subscription)
                            {
                                // Wrap the provider this pass registered, not
                                // whatever the shared map holds now (another
                                // session may have replaced it between the
                                // registration and this wrap).
                                let wrapped = crate::ai::providers::js_stream::with_oauth_flow(
                                    installed_provider.clone(),
                                    flow,
                                );
                                self.registry
                                    .dynamic
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .insert(id.to_string(), wrapped.clone());
                                // The stamp must witness the overlay actually
                                // left in the map, not the inner provider it
                                // wraps; both are ours, but only the overlay
                                // is what the fast-path lookup compares.
                                installed_provider = wrapped;
                            }
                        }
                    }
                    record_provider_installation(
                        &self.registry,
                        &provider_session,
                        &mut installed,
                        id,
                        &installed_provider,
                    );
                    persist_provider_sync_installations(
                        self,
                        scope,
                        &dynamic_before,
                        &prior_installations,
                        &installed,
                    );
                }
                Err(error) => {
                    crate::ext_diag!("[ext] provider `{id}` registration failed: {error}");
                    applied_all = false;
                }
            }
        }
        // A fully-applied plain pass writes the reusable fast-path stamp. Any
        // other pass that installed providers (live `streamSimple`/
        // `refreshModels`, or a pass with a skipped definition) still writes a
        // cleanup-only stamp: it records the allocations this session owns so
        // child teardown can restore/remove them, while `fast_path: false`
        // guarantees it can never short-circuit a later sync. Both branches
        // carry prior ownership records for definitions this pass did not
        // reinstall (removed definitions, cancelled partial passes).
        let final_installations = merge_provider_installations(
            scope,
            session,
            &dynamic_before,
            &prior_installations,
            &installed,
        );
        // A fully-applied non-live pass is the authoritative definition set:
        // drop overlay entries whose definition disappeared (the legacy
        // cleanup stamp still carries them until teardown for the shared map,
        // but a live session must resolve the static/global fallback again).
        if applied_all && !needs_live_pass {
            let keep: Vec<String> = installed.iter().map(|(id, _)| id.clone()).collect();
            self.registry
                .retain_session_dynamic_providers(&provider_session, &keep);
        }
        let fast_path_eligible = applied_all && !needs_live_pass;
        match (fast_path_eligible, sync_signature) {
            (true, Some(signature)) => {
                let models = provider_sync_models(self, &defs);
                write_provider_sync_stamp(
                    self,
                    scope,
                    signature,
                    models,
                    true,
                    final_installations,
                );
            }
            _ if !final_installations.is_empty() => {
                write_provider_sync_stamp(self, scope, 0, Vec::new(), false, final_installations);
            }
            _ => {}
        }
    }

    /// Apply `pi.registerVirtualModel` definitions (unified plugin registry:
    /// JS extensions and Rust plugins alike) to the provider registry's
    /// virtual-model overlay. Idempotent: the plugin-sourced slice is
    /// re-synced each prompt, and entries whose plugin went away are dropped.
    /// New registrations persist as `pi.virtual-model-state` custom entries so
    /// they survive resume (upstream persists router state on the branch).
    pub(in crate::agent_session) async fn sync_plugin_virtual_models(&self, plugins: &PluginHost) {
        let provider_of = |def: &JsonValue| -> String {
            def.get("provider")
                .and_then(JsonValue::as_str)
                .or_else(|| {
                    def.get("physical")
                        .and_then(|physical| physical.get("provider"))
                        .and_then(JsonValue::as_str)
                })
                .unwrap_or_default()
                .to_owned()
        };
        let defs = plugins.registry().virtual_model_defs();
        let desired: std::collections::BTreeSet<(String, String)> = defs
            .iter()
            .map(|def| {
                (
                    provider_of(def),
                    def.get("id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        for stale in self.registry.virtual_model_registry().all() {
            if stale.source.starts_with("plugin:")
                && !desired.contains(&(stale.provider.clone(), stale.id.clone()))
            {
                self.registry
                    .unregister_virtual_model(&stale.provider, &stale.id);
            }
        }
        for def in &defs {
            let source = def
                .get("source")
                .and_then(JsonValue::as_str)
                .unwrap_or("plugin");
            let registration =
                match crate::ai::virtual_::VirtualModelRegistration::from_wire(def, source) {
                    Ok(registration) => registration,
                    Err(error) => {
                        crate::ext_diag!("[ext] virtual model definition skipped: {error}");
                        continue;
                    }
                };
            let known = self
                .registry
                .virtual_model_registry()
                .is_registered(&registration.provider, &registration.id);
            if let Err(error) = self.registry.register_virtual_model(registration.clone()) {
                crate::ext_diag!(
                    "[ext] virtual model `{}` registration failed: {error}",
                    registration.key()
                );
                continue;
            }
            // Install/drop the per-request route callback (`route: true`
            // marker set by the JS prelude; upstream
            // `VirtualModelDefinition.route`). The callback round-trips to the
            // JS hook through the reserved `__pir_route:` channel
            // (providers/js_stream.rs); failures fall back to the static
            // route at request time.
            let route_callback = if def.get("route").and_then(JsonValue::as_bool) == Some(true) {
                plugins.js_handle().cloned().map(|js| {
                    crate::ai::providers::js_virtual_route_callback(
                        js,
                        registration.provider.clone(),
                        registration.id.clone(),
                    )
                })
            } else {
                None
            };
            self.registry.virtual_model_registry().set_route_callback(
                &registration.provider,
                &registration.id,
                route_callback,
            );
            if !known {
                self.persist_virtual_model_state(&registration).await;
            }
        }
    }

    /// Persist a virtual-model registration as a `pi.virtual-model-state`
    /// custom entry (data `{provider, modelId, state: definition}`), skipping
    /// an identical entry already on the branch.
    pub(in crate::agent_session) async fn persist_virtual_model_state(
        &self,
        registration: &crate::ai::virtual_::VirtualModelRegistration,
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let Ok(definition) = serde_json::to_value(registration) else {
            return;
        };
        let mut session = session.lock().await;
        // Borrowed lookup: `entries()` clones every entry (the whole
        // transcript) just to compare custom data. The resident list is the
        // same sequence `entries()` covers, and a header can never be the
        // custom entry being searched for.
        let exists = session.resident_entries().iter().any(|entry| {
            matches!(
                entry.as_ref(),
                crate::session_manager::FileEntry::Custom(custom)
                    if custom.custom_type == crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY
                        && custom.data.as_ref().and_then(|data| data.get("state"))
                            == Some(&definition)
            )
        });
        if exists {
            return;
        }
        let data = serde_json::json!({
            "provider": registration.provider,
            "modelId": registration.id,
            "state": definition,
        });
        // Upstream appends the route/registration state entry and emits
        // `entry_appended` for the persisted entry (agent-session.ts:830-834).
        let appended = match session
            .append_custom_entry(crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY, Some(data))
        {
            Ok(entry_id) => session
                .entry(&entry_id)
                .and_then(|entry| serde_json::to_value(entry).ok()),
            Err(error) => {
                crate::ext_diag!("[ext] failed to persist virtual-model state: {error}");
                None
            }
        };
        // Never dispatch a plugin event under the storage lock.
        drop(session);
        if let Some(entry) = appended {
            crate::agent_session::notifications::emit_entry_appended_wire(
                self.plugins.as_deref(),
                &self.session_events,
                entry,
            )
            .await;
        }
    }
    /// The session's internal `prepare_request` projection (upstream
    /// `_installAgentRequestProjection`): the host hook runs first, then a
    /// virtual selection routes the request to its physical model — the
    /// physical model handles the request while messages/usage keep the
    /// VIRTUAL identity. A registration carrying a `systemPrompt` prepends it
    /// to the request's system prompt. `routed_registration` records the
    /// registration the last request routed under.
    pub(in crate::agent_session) fn virtual_routing_prepare_request(
        &self,
        routed_registration: Arc<
            std::sync::Mutex<Option<crate::ai::virtual_::VirtualModelRegistration>>,
        >,
    ) -> Option<PrepareRequestHook> {
        let host_hook = self
            .prepare_request
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let registry = Arc::clone(&self.registry);
        Some(Arc::new(
            move |mut request: agent_loop::PrepareRequestContext| {
                let registry = Arc::clone(&registry);
                let routed_registration = Arc::clone(&routed_registration);
                let host_hook = host_hook.clone();
                Box::pin(async move {
                    // Host hook first (upstream `previousPrepareRequest`); its
                    // update must survive even when no routing happens. The
                    // context is SHARED through the hook chain (`Arc`), so a
                    // transcript-sized context is not re-cloned per request.
                    let mut updated = false;
                    if let Some(host) = host_hook {
                        if let Some(update) = host(agent_loop::PrepareRequestContext {
                            context: Arc::clone(&request.context),
                            model: request.model.clone(),
                            thinking_level: request.thinking_level,
                        })
                        .await
                        {
                            if let Some(context) = update.context {
                                request.context = context;
                            }
                            if let Some(model) = update.model {
                                request.model = Some(model);
                            }
                            if let Some(level) = update.thinking_level {
                                request.thinking_level = level;
                            }
                            updated = true;
                        }
                    }
                    // Virtual routing: only a virtual selection routes. The
                    // projection is shared with `ProviderService::complete`
                    // (`resolve_virtual_request`), so an explicit completion
                    // and a session prompt produce the same physical route,
                    // route-callback decision and system prompt.
                    let model = request.model.clone()?;
                    if crate::ai::virtual_::is_virtual_model(&model) {
                        let thinking_level = request.thinking_level.to_string();
                        match resolve_virtual_request(
                            &registry,
                            &model,
                            &mut request.context,
                            Some(&thinking_level),
                        )
                        .await
                        {
                            Ok(Some((registration, physical))) => {
                                *routed_registration
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(registration);
                                return Some(agent_loop::PrepareRequestUpdate {
                                    // Shared through the chain: a refcount bump,
                                    // not a transcript-sized copy.
                                    context: Some(Arc::clone(&request.context)),
                                    model: Some(physical),
                                    thinking_level: Some(request.thinking_level),
                                });
                            }
                            Ok(None) => {
                                crate::ext_diag!(
                                    "[ext] virtual model {}/{} is not registered; the request will fail to stream",
                                    model.provider, model.id
                                );
                            }
                            Err(error) => {
                                crate::ext_diag!("[ext] virtual model routing failed: {error}");
                            }
                        }
                    }
                    // No routing: surface a host-hook update when one applied.
                    updated.then_some(agent_loop::PrepareRequestUpdate {
                        context: Some(request.context),
                        model: request.model,
                        thinking_level: Some(request.thinking_level),
                    })
                })
            },
        ))
    }

    /// Register a virtual model (upstream `registerVirtualModel`; embedder
    /// seam). Returns `Err` for invalid definitions and physical-id
    /// conflicts.
    pub fn register_virtual_model(
        &self,
        registration: crate::ai::virtual_::VirtualModelRegistration,
    ) -> Result<(), String> {
        self.registry.register_virtual_model(registration)
    }

    /// Remove a virtual model (upstream `unregisterVirtualModel`). Returns
    /// whether one was registered.
    pub fn unregister_virtual_model(&self, provider: &str, id: &str) -> bool {
        self.registry.unregister_virtual_model(provider, id)
    }

    /// The registered virtual models.
    pub fn virtual_models(&self) -> Vec<crate::ai::virtual_::VirtualModelRegistration> {
        self.registry.virtual_models()
    }

    /// A physical (non-virtual) catalog model (upstream `getPhysicalModel`).
    pub fn get_physical_model(&self, provider: &str, id: &str) -> Option<Model> {
        self.registry.get_physical_model(provider, id)
    }
}
