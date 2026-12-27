use super::*;

impl ProviderRegistry {
    /// The stored credential for a provider: the full `auth.json` credential
    /// when the app store is attached, else the injected [`CredentialStore`]
    /// view.
    pub(super) fn stored_credential(
        &self,
        provider_id: &str,
    ) -> AiResult<Option<StoredCredential>> {
        match &self.auth_storage {
            Some(storage) => storage.read_stored(provider_id),
            None => Ok(self
                .credentials
                .read(provider_id)?
                .as_ref()
                .map(StoredCredential::from)),
        }
    }

    /// Check one provider's auth without refreshing OAuth tokens (upstream
    /// `checkProviderAuth`).
    pub(super) async fn check_provider_auth(
        &self,
        provider: &dyn Provider,
        credential: Option<&StoredCredential>,
    ) -> AiResult<Option<AuthCheck>> {
        match credential {
            Some(StoredCredential::OAuth(_)) => {
                Ok(provider.oauth_flow().is_some().then(|| AuthCheck {
                    source: Some("OAuth".to_string()),
                    auth_type: AuthType::OAuth,
                }))
            }
            Some(StoredCredential::ApiKey(credential)) => {
                if provider.api_key_auth().is_empty() {
                    return Ok(None);
                }
                let credential = Credential::ApiKey(credential.clone());
                let resolved =
                    resolve_provider_auth(provider, Some(&credential), self.auth_context.as_ref())
                        .await?;
                Ok(resolved.map(|resolved| AuthCheck {
                    source: resolved.source,
                    auth_type: AuthType::ApiKey,
                }))
            }
            None => {
                if provider.api_key_auth().is_empty() {
                    return Ok(None);
                }
                let resolved =
                    resolve_provider_auth(provider, None, self.auth_context.as_ref()).await?;
                Ok(resolved.map(|resolved| AuthCheck {
                    source: resolved.source,
                    auth_type: AuthType::ApiKey,
                }))
            }
        }
    }

    /// Whether a provider has complete auth configuration, without refreshing
    /// OAuth (upstream `Models.checkAuth`). `Ok(None)` for an unknown or
    /// unconfigured provider.
    pub async fn check_auth(&self, provider_id: &str) -> AiResult<Option<AuthCheck>> {
        let Some(provider) = self.provider_box(provider_id) else {
            return Ok(None);
        };
        let credential = self.stored_credential(provider_id)?;
        self.check_provider_auth(provider.as_ref(), credential.as_ref())
            .await
    }

    /// The synchronous form of [`Self::check_auth`] for list-building callers
    /// (PIR-BIN-140: `get_available_models` and the model selectors).
    ///
    /// Uses the same provider and credential resolution as `check_auth` but
    /// answers from what can be decided without awaiting: a stored
    /// `auth.json` credential, or a resolved api-key/bearer environment
    /// variable. `None` means the registry does not know the provider; an
    /// unreadable credential store reports `Some(true)`, because hiding a
    /// provider on a transient read error would be worse than listing it (the
    /// request path reports the real error).
    pub fn check_auth_sync(&self, provider_id: &str) -> Option<bool> {
        let provider = self.provider_box(provider_id)?;
        let credential = match self.stored_credential(provider_id) {
            Ok(credential) => credential,
            Err(_) => return Some(true),
        };
        if credential.is_some() {
            // Stored api-key or OAuth: configured, with the request path
            // responsible for any refresh.
            return Some(true);
        }
        let ctx = self.auth_context.as_ref();
        Some(provider.api_key_auth().iter().any(|auth| {
            auth.resolve(ctx, None)
                .map(|resolved| resolved.is_some())
                .unwrap_or(true)
        }))
    }

    /// Whether a provider declares NO api-key credential source (PIR-BIN-140:
    /// the list-filter caller treats such a provider as usable, because
    /// keyless local endpoints have no credential to configure). `None` for
    /// an unknown provider.
    pub fn provider_api_key_auth_is_empty(&self, provider_id: &str) -> Option<bool> {
        Some(self.provider_box(provider_id)?.api_key_auth().is_empty())
    }

    /// Chat models whose providers have complete auth configuration (upstream
    /// `Models.getAvailable`). Applies each provider's
    /// [`Provider::filter_models`] policy.
    pub async fn get_available(&self, provider_id: Option<&str>) -> AiResult<Vec<Model>> {
        let providers = match provider_id {
            Some(provider_id) => self.provider_box(provider_id).into_iter().collect(),
            None => self.providers(),
        };
        let mut available = Vec::new();
        for provider in providers {
            let credential = self.stored_credential(provider.id())?;
            if self
                .check_provider_auth(provider.as_ref(), credential.as_ref())
                .await?
                .is_none()
            {
                continue;
            }
            let models = provider.get_models();
            available.extend(provider.filter_models(models, credential.as_ref()));
        }
        Ok(available)
    }

    /// Models of every type whose providers have complete auth configuration
    /// (upstream `Models.getAllAvailable`). Applies
    /// [`Provider::filter_all_models`].
    pub async fn get_all_available(&self, provider_id: Option<&str>) -> AiResult<Vec<Model>> {
        let providers = match provider_id {
            Some(provider_id) => self.provider_box(provider_id).into_iter().collect(),
            None => self.providers(),
        };
        let mut available = Vec::new();
        for provider in providers {
            let credential = self.stored_credential(provider.id())?;
            if self
                .check_provider_auth(provider.as_ref(), credential.as_ref())
                .await?
                .is_none()
            {
                continue;
            }
            let models = provider.get_all_models();
            available.extend(provider.filter_all_models(models, credential.as_ref()));
        }
        Ok(available)
    }

    /// Run a provider-owned login flow and persist the credential (upstream
    /// `Models.login`).
    ///
    /// OAuth uses the provider's [`Provider::oauth_flow`] and requires an
    /// attached [`Self::with_auth_storage`] file store. Api-key login prompts
    /// the interaction for a secret and stores it in the attached file store,
    /// or in the injected [`CredentialStore`] when no file store is attached.
    pub async fn login(
        &self,
        provider_id: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
    ) -> AiResult<ProviderAuth> {
        self.login_for_session_impl(None, provider_id, auth_type, interaction, options)
            .await
    }

    /// [`Self::login`] for one session: `/login` resolves the provider through
    /// the session overlay first, so while a subagent child is alive the
    /// parent never runs the child's OAuth flow (wrong session/cwd), and the
    /// child never runs the parent's (SNAP8 P2-1).
    pub async fn login_for_session(
        &self,
        session: &ProviderSessionKey,
        provider_id: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
    ) -> AiResult<ProviderAuth> {
        self.login_for_session_impl(Some(session), provider_id, auth_type, interaction, options)
            .await
    }

    pub(super) async fn login_for_session_impl(
        &self,
        session: Option<&ProviderSessionKey>,
        provider_id: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: &LoginOptions,
    ) -> AiResult<ProviderAuth> {
        let provider = self
            .provider_box_for(session, provider_id)
            .ok_or_else(|| AiError::UnknownProvider(provider_id.to_string()))?;
        match auth_type {
            AuthType::OAuth => {
                let flow = provider.oauth_flow().ok_or_else(|| {
                    AiError::Authentication(format!(
                        "{} does not support OAuth login",
                        provider.name()
                    ))
                })?;
                let storage = self.auth_storage.as_ref().ok_or_else(|| {
                    AiError::Authentication(
                        "no auth storage is attached; OAuth login needs an auth.json store"
                            .to_string(),
                    )
                })?;
                crate::ai::auth::resolve::login_and_store_for_session(
                    session,
                    storage.as_ref(),
                    provider_id,
                    flow.as_ref(),
                    interaction,
                    options,
                )
                .await
            }
            AuthType::ApiKey => {
                if provider.api_key_auth().is_empty() {
                    return Err(AiError::Authentication(format!(
                        "{} does not support api-key login",
                        provider.name()
                    )));
                }
                let key = interaction
                    .prompt(crate::ai::auth::AuthPrompt::Secret {
                        message: format!("Enter {} API key", provider.name()),
                        placeholder: None,
                    })
                    .await?
                    .trim()
                    .to_string();
                if key.is_empty() {
                    return Err(AiError::Authentication(
                        "no API key was entered".to_string(),
                    ));
                }
                let credential = StoredCredential::ApiKey(pir_ai_types::ApiKeyCredential::new(
                    Some(key.clone()),
                ));
                match &self.auth_storage {
                    // The async path yields the file lock instead of sleeping
                    // up to 30 s on a current-thread runtime (the OAuth branch
                    // already uses it).
                    Some(storage) => storage.store_async(provider_id, credential).await?,
                    None => {
                        self.credentials.modify(provider_id, &mut |_| {
                            Ok(Some(Credential::ApiKey(
                                pir_ai_types::ApiKeyCredential::new(Some(key.clone())),
                            )))
                        })?;
                    }
                }
                Ok(ProviderAuth::api_key(key))
            }
        }
    }

    /// Remove the stored credential for a provider (upstream
    /// `Models.logout`). Runs the registered native logout hook first when the
    /// app file store is attached.
    pub async fn logout(&self, provider_id: &str) -> AiResult<()> {
        match &self.auth_storage {
            Some(storage) => {
                crate::ai::auth::cli::logout_stored(storage.clone(), provider_id).await?;
            }
            None => self.credentials.delete(provider_id)?,
        }
        Ok(())
    }

    /// Refresh selected configured dynamic providers concurrently (upstream
    /// `Models.refresh`). Provider errors and cancellation are returned in the
    /// result instead of rejecting; static/unknown/unconfigured providers are
    /// skipped.
    pub async fn refresh(&self, options: ModelsRefreshOptions) -> ModelsRefreshResult {
        self.refresh_for_session_impl(None, options).await
    }

    /// [`Self::refresh`] for one session. Provider enumeration includes the
    /// session's own overlay ids and every provider lookup (including the
    /// OAuth credential refresh inside [`Self::refresh_provider`]) resolves
    /// through that session first, so a live subagent child cannot redirect
    /// the parent's credential refresh to its own extension runtime
    /// (SNAP8 P2-1).
    pub async fn refresh_for_session(
        &self,
        session: &ProviderSessionKey,
        options: ModelsRefreshOptions,
    ) -> ModelsRefreshResult {
        self.refresh_for_session_impl(Some(session), options).await
    }

    pub(super) async fn refresh_for_session_impl(
        &self,
        session: Option<&ProviderSessionKey>,
        options: ModelsRefreshOptions,
    ) -> ModelsRefreshResult {
        let caller_signal = options.signal.clone().unwrap_or_default();
        if caller_signal.is_aborted() {
            return ModelsRefreshResult {
                aborted: true,
                errors: BTreeMap::new(),
            };
        }
        let selected: Option<std::collections::BTreeSet<String>> = options
            .providers
            .as_ref()
            .map(|providers| providers.iter().cloned().collect());
        let mut ids: Vec<String> = self
            .providers()
            .iter()
            .map(|provider| provider.id().to_string())
            .collect();
        if let Some(session) = session {
            ids.extend(self.session_dynamic_ids(session));
        }
        ids.sort();
        ids.dedup();
        let refreshable = ids.into_iter().filter_map(|id| {
            if selected
                .as_ref()
                .is_some_and(|selected| !selected.contains(&id))
            {
                return None;
            }
            self.provider_box_for(session, &id)
                .filter(|provider| provider.supports_refresh())
        });
        let outcomes = futures_util::future::join_all(refreshable.map(|provider| {
            self.refresh_provider(
                provider,
                session,
                &caller_signal,
                options.allow_network,
                options.force,
            )
        }))
        .await;
        let mut errors = BTreeMap::new();
        for (id, outcome) in outcomes {
            if let Err(error) = outcome {
                errors.insert(id, error);
            }
        }
        ModelsRefreshResult {
            aborted: caller_signal.is_aborted(),
            errors,
        }
    }

    /// Refresh one provider through both phases; returns `(provider id,
    /// outcome)` so errors are keyed even on failure.
    pub(super) async fn refresh_provider(
        &self,
        provider: ProviderBox,
        session: Option<&ProviderSessionKey>,
        caller_signal: &pir_ai_types::AbortSignal,
        allow_network: bool,
        force: bool,
    ) -> (String, Result<(), String>) {
        let id = provider.id().to_string();
        let (generation, controller) = self.begin_refresh(&id);
        let signal = pir_ai_types::AbortSignal::any([caller_signal.clone(), controller]);
        let outcome = async {
            let stored = self
                .models_store
                .read(&id)
                .map_err(|error| error.user_message())?;
            let stored_credential = self.stored_credential(&id).ok().flatten();
            // Phase 1: restore the cached catalog before any auth/network work.
            let context = self.refresh_context(RefreshContextInput {
                provider_id: &id,
                provider: &provider,
                credential: stored_credential.clone(),
                stored: stored.clone(),
                allow_network: false,
                force: None,
                generation,
                signal: &signal,
            });
            let refresh = provider
                .refresh_models(context)
                .ok_or_else(|| format!("provider {id} does not support refresh"))?;
            refresh.await.map_err(|error| error.user_message())?;
            if !allow_network || signal.is_aborted() {
                return Ok(());
            }
            // Phase 2: resolve the effective credential, then fetch.
            let Some(credential) = self
                .resolve_refresh_credential(provider.as_ref(), session, stored_credential, &signal)
                .await
            else {
                return Ok(());
            };
            let context = self.refresh_context(RefreshContextInput {
                provider_id: &id,
                provider: &provider,
                credential: Some(credential),
                stored,
                allow_network: true,
                force: Some(force),
                generation,
                signal: &signal,
            });
            let refresh = provider
                .refresh_models(context)
                .ok_or_else(|| format!("provider {id} does not support refresh"))?;
            refresh.await.map_err(|error| error.user_message())
        }
        .await;
        self.end_refresh(&id, generation);
        (id, outcome)
    }

    /// Resolve the credential used for a refresh's network phase (upstream
    /// `resolveRefreshCredential`): a stored OAuth credential is refreshed
    /// when it expired soon; an api-key credential resolves through the
    /// provider's api-key auth. `None` means "do not fetch".
    pub(super) async fn resolve_refresh_credential(
        &self,
        provider: &dyn Provider,
        session: Option<&ProviderSessionKey>,
        stored: Option<StoredCredential>,
        signal: &pir_ai_types::AbortSignal,
    ) -> Option<StoredCredential> {
        match stored {
            Some(StoredCredential::OAuth(credential)) => {
                let flow = provider.oauth_flow()?;
                let now = pir_ai_types::util::now_ms() as i64;
                if now < credential.expires {
                    return Some(StoredCredential::OAuth(credential));
                }
                if signal.is_aborted() {
                    return None;
                }
                let storage = self.auth_storage.clone()?;
                let refreshed =
                    crate::ai::auth::resolve::refresh_stored_oauth_credential_for_session(
                        session,
                        storage,
                        provider.id(),
                        flow,
                        move |current| now >= current.expires,
                    )
                    .await
                    .ok()??;
                Some(StoredCredential::OAuth(refreshed))
            }
            stored => {
                if provider.api_key_auth().is_empty() {
                    return None;
                }
                let credential = stored.and_then(|stored| match stored {
                    StoredCredential::ApiKey(credential) => Some(credential),
                    StoredCredential::OAuth(_) => None,
                });
                let auth_credential = credential
                    .as_ref()
                    .map(|credential| Credential::ApiKey(credential.clone()));
                let resolved = resolve_provider_auth(
                    provider,
                    auth_credential.as_ref(),
                    self.auth_context.as_ref(),
                )
                .await
                .ok()??;
                let key = resolved.auth.api_key?;
                Some(StoredCredential::ApiKey(pir_ai_types::ApiKeyCredential {
                    credential_type: pir_ai_types::CredentialType::ApiKey,
                    key: Some(key),
                    env: resolved.env,
                }))
            }
        }
    }

    /// Build the per-phase refresh context with a generation-checked publisher.
    pub(super) fn refresh_context(&self, input: RefreshContextInput<'_>) -> RefreshModelsContext {
        let RefreshContextInput {
            provider_id,
            provider,
            credential,
            stored,
            allow_network,
            force,
            generation,
            signal,
        } = input;
        let store = self.models_store.clone();
        let state = self.refresh_state.clone();
        let provider_id = provider_id.to_string();
        let publisher_signal = signal.clone();
        let publisher: ModelsPublisher = Arc::new(move |publication| {
            let store = store.clone();
            let state = state.clone();
            let provider_id = provider_id.clone();
            let signal = publisher_signal.clone();
            Box::pin(async move {
                if signal.is_aborted() || !refresh_generation_is(&state, &provider_id, generation) {
                    return false;
                }
                match publication.persist {
                    Some(Some(entry)) => {
                        if store.write(&provider_id, entry).is_err() {
                            return false;
                        }
                    }
                    Some(None) if store.delete(&provider_id).is_err() => {
                        return false;
                    }
                    Some(None) => {}
                    None => {}
                }
                if signal.is_aborted() || !refresh_generation_is(&state, &provider_id, generation) {
                    return false;
                }
                if let Some(update) = publication.update {
                    update();
                }
                true
            })
        });
        let base_url = provider
            .get_models()
            .first()
            .map(|model| model.base_url.clone());
        RefreshModelsContext {
            credential,
            stored,
            publisher,
            allow_network,
            force: force.unwrap_or(false),
            signal: signal.clone(),
            base_url,
        }
    }

    /// Start a refresh: bump the generation and abort the previous controller.
    pub(super) fn begin_refresh(&self, provider_id: &str) -> (u64, pir_ai_types::AbortSignal) {
        let controller = pir_ai_types::AbortSignal::new();
        let mut state = self
            .refresh_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = state
            .get(provider_id)
            .map(|entry| entry.generation)
            .unwrap_or(0)
            + 1;
        if let Some(previous) = state.get(provider_id) {
            previous.controller.abort();
        }
        state.insert(
            provider_id.to_string(),
            RefreshState {
                generation,
                controller: controller.clone(),
            },
        );
        (generation, controller)
    }

    /// Finish a refresh: drop the controller when it is still the current one.
    pub(super) fn end_refresh(&self, provider_id: &str, generation: u64) {
        let mut state = self
            .refresh_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .get(provider_id)
            .is_some_and(|entry| entry.generation == generation)
        {
            state.remove(provider_id);
        }
    }

    /// Invalidate any in-flight refresh for a provider id.
    pub(super) fn supersede_refresh(&self, provider_id: &str) {
        let mut state = self
            .refresh_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.get(provider_id) {
            entry.controller.abort();
        }
        let generation = state
            .get(provider_id)
            .map(|entry| entry.generation)
            .unwrap_or(0)
            + 1;
        state.insert(
            provider_id.to_string(),
            RefreshState {
                generation,
                controller: pir_ai_types::AbortSignal::new(),
            },
        );
    }

    // -----------------------------------------------------------------------
    // Deferred responses (upstream `Models.streamDeferred/fetchDeferred/
    // cancelDeferred`)
    // -----------------------------------------------------------------------

    /// Stream a deferred response through its provider (upstream
    /// `Models.streamDeferred`). Auth is resolved like [`Self::stream`];
    /// setup failures are encoded as an `Error` event.
    pub fn stream_deferred(
        &self,
        model: Model,
        handle: DeferredHandle,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let outer = AssistantMessageEventStream::new();
        let output = outer.producer();
        let mut observer = ModelRequestObserver::start(&model, &options);
        let trace_context = observer
            .as_ref()
            .map(|observer| observer.span.trace_context().clone());
        let self_ = self.clone();
        Self::spawn_isolated_forwarder(output.producer(), model.clone(), async move {
            match self_
                .resolve_deferred_dispatch(model.clone(), handle, options, trace_context.as_ref())
                .await
            {
                Ok(inner) => {
                    let cost_model = model.clone();
                    let mut inner = std::pin::pin!(inner);
                    let mut streamed = StreamedContent::default();
                    while let Some(event) = inner.next().await {
                        streamed.observe(&event);
                        let event = apply_model_cost(&cost_model, streamed.finalize(event));
                        if let Some(observer) = observer.as_mut() {
                            observer.observe(&event);
                        }
                        if !output.push_await(event).await {
                            inner.as_mut().end(None);
                            break;
                        }
                    }
                    if let Some(observer) = observer.as_mut() {
                        observer.finish();
                    }
                    output.end(None);
                }
                Err(boxed) => {
                    let (message, reason) = *boxed;
                    let event = AssistantMessageEventStream::error_event(reason, message.clone());
                    if let Some(observer) = observer.as_mut() {
                        observer.observe(&event);
                        observer.finish();
                    }
                    output.push(event);
                    output.end(Some(Arc::new(message)));
                }
            }
        });
        outer
    }

    /// Fetch a deferred response and wait for its terminal message (upstream
    /// `Models.fetchDeferred`).
    pub async fn fetch_deferred(
        &self,
        model: Model,
        handle: DeferredHandle,
        options: StreamOptions,
    ) -> AiResult<Arc<AssistantMessage>> {
        self.stream_deferred(model, handle, options)
            .drain_and_result()
            .await
            .ok_or(AiError::StreamNotTerminated)
    }

    /// Cancel a deferred response (upstream `Models.cancelDeferred`).
    pub async fn cancel_deferred(
        &self,
        model: Model,
        handle: DeferredHandle,
        options: StreamOptions,
    ) -> AiResult<()> {
        let provider = self
            .provider_box(&model.provider)
            .ok_or_else(|| AiError::UnknownProvider(model.provider.clone()))?;
        let (request_model, options) = match self
            .resolve_auth(&model, options.api_key.as_deref())
            .await?
        {
            Some(auth) => merge_resolved_auth(model.clone(), options, auth),
            None => {
                return Err(AiError::ProviderNotConfigured(model.provider.clone()));
            }
        };
        let Some(cancel) = provider.cancel_deferred(&request_model, handle, options) else {
            return Err(AiError::NonRetryable(format!(
                "Provider {} does not support deferred responses",
                model.provider
            )));
        };
        cancel.await
    }

    /// Resolve auth/headers and dispatch one deferred fetch to its provider.
    pub(super) async fn resolve_deferred_dispatch(
        &self,
        model: Model,
        handle: DeferredHandle,
        options: StreamOptions,
        trace_context: Option<&TraceContext>,
    ) -> Result<AssistantMessageEventStream, Box<(AssistantMessage, ErrorReason)>> {
        let provider = self.provider_box(&model.provider).ok_or_else(|| {
            Box::new((
                error_message(&model, &format!("Unknown provider: {}", model.provider)),
                ErrorReason::Error,
            ))
        })?;
        let auth = match self.resolve_auth(&model, options.api_key.as_deref()).await {
            Ok(Some(auth)) => auth,
            Ok(None) => {
                return Err(Box::new((
                    error_message(&model, "Provider is not configured"),
                    ErrorReason::Error,
                )))
            }
            Err(error) => {
                return Err(Box::new((
                    error_message(&model, &error.user_message()),
                    ErrorReason::Error,
                )))
            }
        };
        let (request_model, mut options) = merge_resolved_auth(model, options, auth);
        options.headers = self
            .assemble_dispatch_headers(provider.as_ref(), &request_model, &options, None)
            .await?;
        options.headers = inject_trace_headers(options.headers, trace_context);
        let Some(stream) = provider.fetch_deferred(&request_model, handle, options) else {
            return Err(Box::new((
                error_message(
                    &request_model,
                    &format!(
                        "Provider {} does not support deferred responses",
                        request_model.provider
                    ),
                ),
                ErrorReason::Error,
            )));
        };
        Ok(stream)
    }
}

/// Whether `provider_id`'s refresh generation still equals `generation`.
pub(super) fn refresh_generation_is(
    state: &std::sync::Mutex<BTreeMap<String, RefreshState>>,
    provider_id: &str,
    generation: u64,
) -> bool {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(provider_id)
        .is_some_and(|entry| entry.generation == generation)
}

impl Clone for ProviderRegistry {
    fn clone(&self) -> Self {
        Self {
            providers: self.providers.clone(),
            scope_id: self.scope_id,
            dynamic: std::sync::RwLock::new(
                self.dynamic
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            session_dynamic: std::sync::RwLock::new(
                self.session_dynamic
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            session_dynamic_owners: std::sync::RwLock::new(
                self.session_dynamic_owners
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            plugin_owned: std::sync::RwLock::new(
                self.plugin_owned
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            virtual_models: self.virtual_models.clone(),
            credentials: self.credentials.clone(),
            auth_context: self.auth_context.clone(),
            auth_storage: self.auth_storage.clone(),
            models_store: self.models_store.clone(),
            identity: self.identity.clone(),
            install_telemetry: self.install_telemetry,
            refresh_state: self.refresh_state.clone(),
            // A clone starts with no overlay ownership: the background
            // refresh tasks belong to the registry they were installed on,
            // not to every registry derived from it. The clone still sees the
            // providers the original registered in `dynamic`.
            remote_catalogs: std::sync::Mutex::new(BTreeMap::new()),
        }
    }
}

impl ProviderRegistry {
    /// Hand a spawned remote-catalog overlay to this registry.
    ///
    /// The registry keeps the overlay alive for as long as it lives, which is
    /// what lets the overlay's refresh task hold only a `Weak` overlay. A
    /// second install for the same provider replaces (and drops) the first,
    /// aborting its task, so repeated installs never accumulate refresh
    /// loops.
    pub fn install_remote_catalog_overlay(
        &self,
        provider_id: impl Into<String>,
        overlay: Arc<crate::ai::providers::RemoteCatalogOverlay>,
    ) {
        self.remote_catalogs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.into(), overlay);
    }

    /// Test seam: the number of remote-catalog overlays this registry owns.
    #[doc(hidden)]
    pub fn remote_catalog_overlay_count(&self) -> usize {
        self.remote_catalogs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new(
            Arc::new(crate::ai::auth::InMemoryCredentialStore::new()),
            Arc::new(crate::ai::auth::EnvAuthContext::new()),
        )
    }
}

/// The process-wide client identity a host registry installs: detailed
/// `User-Agent` with the pir version, plus pi attribution while install
/// telemetry is enabled (upstream `getClientIdentity`).
pub fn pi_client_identity(telemetry_enabled: bool) -> ClientIdentity {
    ClientIdentity {
        user_agent: Some(pir_ai_types::UserAgentMode::Detailed),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        attribution: Some(if telemetry_enabled {
            Some(pir_ai_types::pi_attribution())
        } else {
            None
        }),
    }
}

/// Merge resolved auth into a request's model/options for
/// [`ProviderRegistry::stream_resolving_auth`], mirroring
/// [`ProviderRegistry::resolve_and_dispatch_in_span`]: the request's explicit
/// api key wins over the resolved one, an explicit key drops a resolved
/// `Authorization` header, explicit headers win per name, and a resolved
/// `base_url` (GitHub Copilot) replaces the model's. Cloudflare gateway /
/// workers endpoint placeholders are materialized from the resolved env so
/// every api adapter sees a concrete URL.
pub(super) fn merge_resolved_auth(
    model: Model,
    options: StreamOptions,
    auth: pir_ai_types::AuthResult,
) -> (Model, StreamOptions) {
    let pir_ai_types::ModelAuth {
        api_key: auth_api_key,
        headers: auth_headers,
        base_url: auth_base_url,
    } = auth.auth;
    let api_key = options.api_key.clone().or(auth_api_key);
    let auth_headers = if options.api_key.is_some() {
        auth_headers.map(|headers| {
            headers
                .into_iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case("authorization"))
                .collect()
        })
    } else {
        auth_headers
    };
    let env = options.env.clone().or(auth.env);
    let request_model = match auth_base_url {
        Some(base_url) => Model {
            base_url,
            ..model.clone()
        },
        None => model.clone(),
    };
    let request_model = match env.as_ref() {
        Some(env) => {
            let base_url =
                crate::ai::auth::resolve_cloudflare_base_url(&request_model.base_url, env);
            if base_url == request_model.base_url {
                request_model
            } else {
                Model {
                    base_url,
                    ..request_model
                }
            }
        }
        None => request_model,
    };
    let headers = explicit_headers(options.headers.as_ref(), auth_headers.as_ref());
    (
        request_model,
        StreamOptions {
            api_key,
            env,
            headers,
            ..options
        },
    )
}

pub(super) fn extend_headers(base: &mut ProviderHeaders, overlay: &ProviderHeaders) {
    for (name, value) in overlay {
        pir_ai_types::insert_header(base, name, value.clone());
    }
}

/// Merge explicit headers over resolved auth headers, with explicit entries
/// winning per header name (case-insensitively).
pub(super) fn explicit_headers(
    explicit: Option<&ProviderHeaders>,
    resolved: Option<&ProviderHeaders>,
) -> Option<ProviderHeaders> {
    pir_ai_types::merge_headers(resolved, explicit)
}

/// Apply the models.json `authHeader` flag (upstream
/// `withConfiguredAuth`, provider-composer.ts:374-386): when the model's
/// compat carries `authHeader: true` and a resolved api key exists, the
/// credential is sent as `Authorization: Bearer <apiKey>` instead of (or in
/// addition to) the provider's default header. A caller-supplied
/// `authorization` header still wins. Public for tests/.
pub fn apply_auth_header(
    model: &Model,
    headers: Option<ProviderHeaders>,
    explicit: Option<&ProviderHeaders>,
    api_key: Option<&str>,
) -> Option<ProviderHeaders> {
    let auth_header_enabled = model
        .compat
        .as_ref()
        .and_then(|compat| compat.auth_header)
        .unwrap_or(false);
    if !auth_header_enabled {
        return headers;
    }
    let Some(api_key) = api_key.filter(|key| !key.trim().is_empty()) else {
        return headers;
    };
    let caller_supplied_authorization = explicit
        .into_iter()
        .flat_map(|headers| headers.iter())
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    if caller_supplied_authorization {
        return headers;
    }
    let mut headers = headers.unwrap_or_default();
    headers.insert("authorization".to_string(), format!("Bearer {api_key}"));
    Some(headers)
}
