use super::*;

impl AgentSession {
    /// This session's provider-resolution identity inside its registry
    /// (SNAP8 P2-1). Shared by provider sync, `/login`, credential refresh and
    /// request dispatch so all four consult the same per-session overlay.
    pub fn provider_session_key(&self) -> crate::ai::provider::ProviderSessionKey {
        crate::ai::provider::ProviderSessionKey::new(
            self.registry.refresh_scope_id(),
            &self.session_state,
        )
    }

    /// Test seam: the key a test passes to the session-scoped registry
    /// lookups/`/login`/refresh entry points.
    #[doc(hidden)]
    pub fn provider_session_key_for_test(&self) -> crate::ai::provider::ProviderSessionKey {
        self.provider_session_key()
    }

    /// Session-scoped completion callback for compaction runs driven from the
    /// prompt loop. The legacy callback calls
    /// `ProviderRegistry::stream_resolving_auth` without a session, so while a
    /// subagent child is alive the parent's threshold/overflow compaction can
    /// resolve the child's provider (and API key/runtime). This variant keeps
    /// the same request options but resolves the provider and credential
    /// through THIS session's overlay (SNAP9 P2-S8-4).
    pub(in crate::agent_session) fn complete_fn_session_scoped(
        &self,
    ) -> Arc<crate::compaction::CompleteFn> {
        let signal = self
            .signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.complete_fn_for_signal_session_scoped(&self.current_model(), signal)
    }

    /// [`Self::complete_fn_session_scoped`] against an explicit model (the
    /// routed model of a virtual selection). `signal` is the compaction or
    /// branch-summary abort signal, carried on the same request options the
    /// legacy path uses.
    pub(in crate::agent_session) fn complete_fn_for_signal_session_scoped(
        &self,
        model: &Model,
        signal: AbortSignal,
    ) -> Arc<crate::compaction::CompleteFn> {
        let options = self.stream_options_with_actor_hooks(model, Some(signal), true);
        self.complete_closure_session_scoped(
            model,
            options,
            "summarization stream did not terminate",
        )
    }

    /// Session-scoped `ctx.modelRegistry.complete` host op. Same
    /// `actor_hooks: false` contract as
    /// [`Self::stream_options_with_actor_hooks`](crate::agent_session::stream):
    /// the call runs inside the extension actor, so inline provider hooks
    /// would re-enter it.
    pub(in crate::agent_session) fn complete_fn_for_host_op_session_scoped(
        &self,
        model: &Model,
    ) -> Arc<crate::compaction::CompleteFn> {
        let options = self.stream_options_with_actor_hooks(model, None, false);
        self.complete_closure_session_scoped(model, options, "completion stream did not terminate")
    }

    /// Shared tail of the session-scoped completion callbacks: stream through
    /// `stream_resolving_auth_for(Some(session))` so provider/credential
    /// resolution never falls back to the process-shared last writer.
    pub(in crate::agent_session) fn complete_closure_session_scoped(
        &self,
        model: &Model,
        options: StreamOptions,
        missing_message: &'static str,
    ) -> Arc<crate::compaction::CompleteFn> {
        let registry = Arc::clone(&self.registry);
        let session_key = self.provider_session_key();
        let model = model.clone();
        Arc::new(Box::new(move |context| {
            let registry = Arc::clone(&registry);
            let session_key = session_key.clone();
            let model = model.clone();
            let options = options.clone();
            Box::pin(async move {
                let stream =
                    registry.stream_resolving_auth_for(Some(&session_key), model, context, options);
                // Completion consumer: drain while waiting. With the bounded
                // event queue, a consumer that never pops an event parks the
                // provider producer forever (`drain_and_result` discards the
                // events this caller will never read).
                match stream.drain_and_result().await {
                    Some(message) => Ok((*message).clone()),
                    None => Err(missing_message.to_owned()),
                }
            })
        }))
    }
}

/// Registry-backed stream callback scoped to one session (SNAP8 P2-1).
///
/// Mirrors [`crate::agent_session::events::registry_event_stream`] but
/// resolves the provider (and any OAuth credential refresh) through
/// `session_key`'s overlay first, so a subagent child sharing the registry
/// cannot redirect the parent's in-flight model request to its own extension
/// runtime. `block_images` applies `settings.images.blockImages` request-local
/// (the run transcript keeps the real images).
pub(in crate::agent_session) fn session_registry_event_stream(
    registry: Arc<ProviderRegistry>,
    session_key: crate::ai::provider::ProviderSessionKey,
    model: pir_ai_types::Model,
    options: pir_ai_types::StreamOptions,
    block_images: bool,
) -> EventStreamFn {
    let base_thinking = options
        .reasoning
        .unwrap_or(pir_ai_types::ThinkingLevel::Off);
    Box::new(move |request: ProviderRequest| {
        let model = request.model.unwrap_or_else(|| model.clone());
        let mut options = options.clone();
        if request.thinking_level != base_thinking {
            options.reasoning = Some(request.thinking_level);
        }
        let mut context = crate::agent::agent_loop::context_into_owned(request.context);
        if block_images {
            context = crate::agent_session::block_images::apply_block_images(context);
        }
        let stream =
            registry.stream_resolving_auth_for(Some(&session_key), model, context, options);
        Box::pin(async move { stream })
    })
}

pub(in crate::agent_session) fn retain_live_provider_sync_stamps(
    stamps: &mut std::collections::HashMap<ProviderSyncStampKey, ProviderSyncStamp>,
) {
    stamps.retain(|_, stamp| stamp.registry.strong_count() > 0 && stamp.session.strong_count() > 0);
}

/// Find the live installation that currently claims `provider` for `id` in
/// this registry scope: its owner (session stamp or native binding token) and
/// the restore chain that installation recorded.
pub(in crate::agent_session) fn provider_installation_owner(
    scope: u64,
    id: &str,
    provider: &crate::ai::provider::ProviderBox,
) -> Option<(PreviousInstallationOwner, Vec<PreviousProvider>)> {
    let session_owner = {
        let mut stamps = provider_sync_stamps()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_provider_sync_stamps(&mut stamps);
        stamps
            .iter()
            .filter(|((stamp_scope, _), _)| *stamp_scope == scope)
            .find_map(|(key, stamp)| {
                stamp
                    .installed
                    .iter()
                    .find_map(|(installed_id, installation)| {
                        (installed_id == id
                            && installation.installed.upgrade().is_some_and(|installed| {
                                std::sync::Arc::ptr_eq(&installed, provider)
                            }))
                        .then(|| {
                            (
                                PreviousInstallationOwner::Session {
                                    key: *key,
                                    session: stamp.session.clone(),
                                },
                                installation.previous.clone(),
                            )
                        })
                    })
            })
    };
    if session_owner.is_some() {
        return session_owner;
    }
    native_dynamic_installation_owner(scope, id, provider)
}

/// The native `ProviderService` installation that claims `provider` for `id`.
pub(in crate::agent_session) fn native_dynamic_installation_owner(
    scope: u64,
    id: &str,
    provider: &crate::ai::provider::ProviderBox,
) -> Option<(PreviousInstallationOwner, Vec<PreviousProvider>)> {
    let mut installations = native_dynamic_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_native_dynamic_installations(&mut installations);
    installations.iter().find_map(
        |((installed_scope, installed_id, binding_ptr), installation)| {
            if *installed_scope != scope || installed_id != id {
                return None;
            }
            let installed = installation.installed.upgrade()?;
            if !std::sync::Arc::ptr_eq(&installed, provider) {
                return None;
            }
            let binding = installation.owner.upgrade()?;
            if std::sync::Arc::as_ptr(&binding) as usize != *binding_ptr {
                return None;
            }
            Some((
                PreviousInstallationOwner::Binding {
                    scope,
                    binding: installation.owner.clone(),
                },
                installation.previous.clone(),
            ))
        },
    )
}

/// Build the restore chain for one displaced dynamic entry: the entry itself
/// when a live session stamp or native binding claims it, followed by that
/// installation's own chain. Entries installed by the current session are
/// dropped (a session must never restore its own stale wrapper); the older
/// entries they displaced are kept.
pub(in crate::agent_session) fn provider_previous_chain(
    scope: u64,
    session: usize,
    id: &str,
    displaced: &crate::ai::provider::ProviderBox,
) -> Vec<PreviousProvider> {
    let mut chain = Vec::new();
    match provider_installation_owner(scope, id, displaced) {
        Some((owner, nested)) => {
            chain.push(PreviousProvider {
                provider: displaced.clone(),
                owner: Some(owner),
            });
            chain.extend(nested);
        }
        None => chain.push(PreviousProvider {
            provider: displaced.clone(),
            owner: None,
        }),
    }
    chain.retain(|entry| {
        entry
            .owner
            .as_ref()
            .is_none_or(|owner| !owner.belongs_to_session(session))
    });
    dedup_provider_chain(chain)
}

pub(in crate::agent_session) fn dedup_provider_chain(
    chain: Vec<PreviousProvider>,
) -> Vec<PreviousProvider> {
    let mut deduped: Vec<PreviousProvider> = Vec::with_capacity(chain.len());
    for entry in chain {
        if deduped
            .iter()
            .any(|existing| std::sync::Arc::ptr_eq(&existing.provider, &entry.provider))
        {
            continue;
        }
        deduped.push(entry);
    }
    deduped
}

/// Build the restore chain for one entry displaced by a NATIVE binding's
/// runtime registration. Re-registering the same id from the same binding
/// keeps the chain recorded by its FIRST installation, so teardown can never
/// unwind into a dead intermediate the binding itself installed.
pub fn native_dynamic_previous_chain(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    id: &str,
    displaced: Option<&crate::ai::provider::ProviderBox>,
) -> Vec<PreviousProvider> {
    let Some(displaced) = displaced else {
        return Vec::new();
    };
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    {
        let mut installations = native_dynamic_installations()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_native_dynamic_installations(&mut installations);
        if let Some(installation) = installations.get(&(scope, id.to_owned(), binding_ptr)) {
            if installation
                .installed
                .upgrade()
                .is_some_and(|installed| std::sync::Arc::ptr_eq(&installed, displaced))
            {
                return installation.previous.clone();
            }
        }
    }
    let mut chain = Vec::new();
    match provider_installation_owner(scope, id, displaced) {
        Some((owner, nested)) => {
            chain.push(PreviousProvider {
                provider: displaced.clone(),
                owner: Some(owner),
            });
            chain.extend(nested);
        }
        None => chain.push(PreviousProvider {
            provider: displaced.clone(),
            owner: None,
        }),
    }
    chain.retain(|entry| {
        entry
            .owner
            .as_ref()
            .is_none_or(|owner| !owner.belongs_to_binding(scope, binding_ptr))
    });
    dedup_provider_chain(chain)
}

/// Record (or replace) one native binding's runtime-JSON installation. The
/// chain doubles as the cross-binding ownership ledger consulted by another
/// native service's [`native_dynamic_previous_chain`].
pub fn record_native_dynamic_installation(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    id: &str,
    installed: std::sync::Weak<dyn crate::ai::provider::Provider>,
    previous: Vec<PreviousProvider>,
) {
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    let mut installations = native_dynamic_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_native_dynamic_installations(&mut installations);
    installations.insert(
        (scope, id.to_owned(), binding_ptr),
        NativeDynamicInstallation {
            installed,
            owner: std::sync::Arc::downgrade(binding),
            previous,
        },
    );
}

/// Drop one native binding's ownership record (teardown decided the dynamic
/// entry; the restore itself is identity-checked by the registry).
pub fn forget_native_dynamic_installation(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    id: &str,
) {
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    let mut installations = native_dynamic_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    installations.remove(&(scope, id.to_owned(), binding_ptr));
    retain_live_native_dynamic_installations(&mut installations);
}

/// Remove every JSON/virtual ownership record of one binding (defensive Drop
/// sweep; the per-entry restore paths already remove their own records).
pub fn forget_native_binding_installations(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
) {
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    {
        let mut installations = native_dynamic_installations()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        installations.retain(|(record_scope, _, record_binding), _| {
            *record_scope != scope || *record_binding != binding_ptr
        });
        retain_live_native_dynamic_installations(&mut installations);
    }
    {
        let mut installations = native_virtual_model_installations()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        installations.retain(|(record_scope, _, _, record_binding), _| {
            *record_scope != scope || *record_binding != binding_ptr
        });
        retain_live_native_virtual_model_installations(&mut installations);
    }
}

impl PreviousInstallationOwner {
    /// Whether this chain node may still be installed: its session/binding is
    /// alive AND its installation record still claims this exact allocation.
    /// A sibling that finished first removed its record (and its liveness
    /// token dies with the child), so the restore walk continues to the next
    /// parent entry instead of resurrecting the finished sibling.
    pub(in crate::agent_session) fn is_live(
        &self,
        id: &str,
        provider: &crate::ai::provider::ProviderBox,
    ) -> bool {
        match self {
            Self::Session { key, session } => {
                if session.strong_count() == 0 {
                    return false;
                }
                let mut stamps = provider_sync_stamps()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                retain_live_provider_sync_stamps(&mut stamps);
                stamps.get(key).is_some_and(|stamp| {
                    stamp.installed.iter().any(|(installed_id, installation)| {
                        installed_id == id
                            && installation.installed.upgrade().is_some_and(|installed| {
                                std::sync::Arc::ptr_eq(&installed, provider)
                            })
                    })
                })
            }
            Self::Binding { scope, binding } => {
                if binding.strong_count() == 0 {
                    return false;
                }
                native_dynamic_installation_owner(*scope, id, provider)
                    .is_some_and(|(owner, _)| owner.is_same_binding(*scope, binding))
            }
        }
    }

    pub(in crate::agent_session) fn belongs_to_session(&self, session: usize) -> bool {
        matches!(self, Self::Session { key, .. } if key.1 == session)
    }

    pub(in crate::agent_session) fn belongs_to_binding(&self, scope: u64, binding: usize) -> bool {
        matches!(
            self,
            Self::Binding {
                scope: owner_scope,
                binding: owner_binding,
            } if *owner_scope == scope
                && owner_binding.strong_count() > 0
                && owner_binding.as_ptr() as usize == binding
        )
    }

    pub(in crate::agent_session) fn is_same_binding(
        &self,
        scope: u64,
        binding: &std::sync::Weak<std::sync::atomic::AtomicU8>,
    ) -> bool {
        match self {
            Self::Binding {
                scope: owner_scope,
                binding: owner_binding,
            } => *owner_scope == scope && owner_binding.ptr_eq(binding),
            Self::Session { .. } => false,
        }
    }

    /// Virtual registrations have no provider allocation; liveness re-checks
    /// the owner's recorded registration (and route callback identity) so a
    /// re-registration by the same binding invalidates its older chain node.
    pub(in crate::agent_session) fn is_live_virtual(
        &self,
        provider: &str,
        id: &str,
        registration: &crate::ai::virtual_::VirtualModelRegistration,
        route: &Option<crate::ai::virtual_::VirtualRouteFn>,
    ) -> bool {
        match self {
            Self::Session { session, .. } => {
                // Session-bound virtual registrations are tracked only when a
                // native binding installs them; a bare session owner means
                // the session still exists.
                session.strong_count() > 0
            }
            Self::Binding { scope, binding } => {
                if binding.strong_count() == 0 {
                    return false;
                }
                native_virtual_model_installation_owner(*scope, provider, id, registration, route)
                    .is_some_and(|(owner, _)| owner.is_same_binding(*scope, binding))
            }
        }
    }
}

pub(in crate::agent_session) fn native_virtual_model_installation_owner(
    scope: u64,
    provider: &str,
    id: &str,
    registration: &crate::ai::virtual_::VirtualModelRegistration,
    route: &Option<crate::ai::virtual_::VirtualRouteFn>,
) -> Option<(PreviousInstallationOwner, Vec<PreviousVirtualModel>)> {
    let mut installations = native_virtual_model_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_native_virtual_model_installations(&mut installations);
    installations.iter().find_map(
        |((installed_scope, installed_provider, installed_id, binding_ptr), installation)| {
            if *installed_scope != scope
                || installed_provider != provider
                || installed_id != id
                || &installation.registration != registration
            {
                return None;
            }
            let binding = installation.owner.upgrade()?;
            if std::sync::Arc::as_ptr(&binding) as usize != *binding_ptr {
                return None;
            }
            // The registration carries this binding's `native-plugin:<id>`
            // source, so it identifies the installer even when a caller
            // installed/replaced the route callback out-of-band.
            let _ = route;
            Some((
                PreviousInstallationOwner::Binding {
                    scope,
                    binding: installation.owner.clone(),
                },
                installation.previous.clone(),
            ))
        },
    )
}

pub(in crate::agent_session) fn same_virtual_route(
    left: &Option<crate::ai::virtual_::VirtualRouteFn>,
    right: &Option<crate::ai::virtual_::VirtualRouteFn>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => std::sync::Arc::ptr_eq(left, right),
        _ => false,
    }
}

/// Build the restore chain for one virtual-model entry displaced by a NATIVE
/// binding. Re-registering the same key from the same binding keeps the
/// original chain (the ledger record's registration matches the displaced
/// value).
pub fn native_virtual_previous_chain(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    provider: &str,
    id: &str,
    displaced: Option<&crate::ai::virtual_::VirtualModelRegistration>,
    displaced_route: Option<&crate::ai::virtual_::VirtualRouteFn>,
) -> Vec<PreviousVirtualModel> {
    let Some(displaced) = displaced else {
        return Vec::new();
    };
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    let route = displaced_route.cloned();
    {
        let mut installations = native_virtual_model_installations()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_native_virtual_model_installations(&mut installations);
        if let Some(installation) =
            installations.get(&(scope, provider.to_owned(), id.to_owned(), binding_ptr))
        {
            if &installation.registration == displaced {
                return installation.previous.clone();
            }
        }
    }
    let mut chain = Vec::new();
    match native_virtual_model_installation_owner(scope, provider, id, displaced, &route) {
        Some((owner, nested)) => {
            chain.push(PreviousVirtualModel {
                registration: displaced.clone(),
                route,
                owner: Some(owner),
            });
            chain.extend(nested);
        }
        None => chain.push(PreviousVirtualModel {
            registration: displaced.clone(),
            route,
            owner: None,
        }),
    }
    chain.retain(|entry| {
        entry
            .owner
            .as_ref()
            .is_none_or(|owner| !owner.belongs_to_binding(scope, binding_ptr))
    });
    dedup_virtual_chain(chain)
}

pub(in crate::agent_session) fn dedup_virtual_chain(
    chain: Vec<PreviousVirtualModel>,
) -> Vec<PreviousVirtualModel> {
    let mut deduped: Vec<PreviousVirtualModel> = Vec::with_capacity(chain.len());
    for entry in chain {
        if deduped.iter().any(|existing| {
            existing.registration == entry.registration
                && same_virtual_route(&existing.route, &entry.route)
        }) {
            continue;
        }
        deduped.push(entry);
    }
    deduped
}

pub fn record_native_virtual_installation(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    provider: &str,
    id: &str,
    registration: crate::ai::virtual_::VirtualModelRegistration,
    previous: Vec<PreviousVirtualModel>,
) {
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    let mut installations = native_virtual_model_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_native_virtual_model_installations(&mut installations);
    installations.insert(
        (scope, provider.to_owned(), id.to_owned(), binding_ptr),
        NativeVirtualModelInstallation {
            owner: std::sync::Arc::downgrade(binding),
            registration,
            previous,
        },
    );
}

pub fn forget_native_virtual_installation(
    registry: &ProviderRegistry,
    binding: &std::sync::Arc<std::sync::atomic::AtomicU8>,
    provider: &str,
    id: &str,
) {
    let scope = registry.refresh_scope_id();
    let binding_ptr = std::sync::Arc::as_ptr(binding) as usize;
    let mut installations = native_virtual_model_installations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    installations.remove(&(scope, provider.to_owned(), id.to_owned(), binding_ptr));
    retain_live_native_virtual_model_installations(&mut installations);
}

/// The nearest still-live entry in a virtual restore chain, including its
/// route callback. `None` means every displaced owner has torn down, so
/// teardown removes the key (and its callback).
pub fn resolve_previous_virtual_model(
    previous: &[PreviousVirtualModel],
) -> Option<(
    crate::ai::virtual_::VirtualModelRegistration,
    Option<crate::ai::virtual_::VirtualRouteFn>,
)> {
    previous
        .iter()
        .find(|entry| match &entry.owner {
            None => true,
            Some(owner) => owner.is_live_virtual(
                &entry.registration.provider,
                &entry.registration.id,
                &entry.registration,
                &entry.route,
            ),
        })
        .map(|entry| (entry.registration.clone(), entry.route.clone()))
}

/// The nearest still-live entry in a restore chain. `None` means every
/// displaced owner has torn down, so teardown removes the dynamic entry.
pub fn resolve_previous_provider(
    id: &str,
    previous: &[PreviousProvider],
) -> Option<crate::ai::provider::ProviderBox> {
    previous
        .iter()
        .find(|entry| match &entry.owner {
            None => true,
            Some(owner) => owner.is_live(id, &entry.provider),
        })
        .map(|entry| entry.provider.clone())
}

/// Record the provider allocation THIS pass installed for `id`. Recorded at
/// registration time instead of re-reading the shared dynamic map at the end
/// of the pass: a concurrent sibling sync can replace the entry between the
/// registration and a post-pass snapshot, which would otherwise stamp the
/// sibling's wrapper as "ours" and defeat the identity check (SNAP4 P2-新-1).
/// A duplicate definition id keeps the last installation, matching the
/// dynamic map's last-writer-wins registration.
pub(in crate::agent_session) fn record_provider_installation(
    registry: &ProviderRegistry,
    session: &crate::ai::provider::ProviderSessionKey,
    installed: &mut Vec<(String, std::sync::Weak<dyn crate::ai::provider::Provider>)>,
    id: &str,
    provider: &crate::ai::provider::ProviderBox,
) {
    // Session overlay first: the model request, `/login` and credential
    // refresh paths resolve this allocation for THIS session even if a
    // sibling/child later overwrites the process-shared dynamic map.
    registry.record_session_sync_dynamic_provider(session, id, provider);
    let entry = (id.to_owned(), std::sync::Arc::downgrade(provider));
    match installed.iter_mut().find(|(existing, _)| existing == id) {
        Some(slot) => *slot = entry,
        None => installed.push(entry),
    }
}

/// Whether every provider this session installed is still the exact
/// allocation the shared dynamic map resolves to. A child session sharing the
/// parent's registry replaces these entries on its own sync; the mismatch
/// forces the parent (and any sibling child) to re-install its own OAuth
/// wrapper/keys instead of short-circuiting into another session's state.
pub(in crate::agent_session) fn provider_sync_installations_match(
    registry: &ProviderRegistry,
    installed: &[(String, ProviderInstallation)],
) -> bool {
    let dynamic = registry
        .dynamic
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    installed.iter().all(|(id, installation)| {
        let Some(current) = dynamic.get(id) else {
            return false;
        };
        installation
            .installed
            .upgrade()
            .is_some_and(|installed| std::sync::Arc::ptr_eq(current, &installed))
    })
}

/// Demote one session's stamp to a cleanup-only record before a live pass.
/// The pass may replace the installed provider kind (`streamSimple` installs
/// a `JsStreamProvider`; `refreshModels` replaces the model list), so its
/// `fast_path` must stop short-circuiting: keeping it would let a later
/// reversion to the same plain definition keep the JS provider (P2-2).
///
/// The `installed` ownership records stay in place. A cancelled live pass
/// then still has a cleanup stamp for everything the session already
/// installed (SNAP6 P2-2), and a definition removed by the pass remains in
/// the record until teardown.
pub(in crate::agent_session) fn demote_provider_sync_stamp(scope: u64, session: usize) {
    let mut stamps = provider_sync_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(stamp) = stamps.get_mut(&(scope, session)) {
        stamp.fast_path = false;
    }
    retain_live_provider_sync_stamps(&mut stamps);
}

/// The ownership records one session's last pass left behind. Read before a
/// full pass so a partial/cancelled pass can carry forward entries whose
/// definitions were removed (SNAP6 P2-2).
pub(in crate::agent_session) fn provider_sync_session_installations(
    scope: u64,
    session: usize,
) -> Vec<(String, ProviderInstallation)> {
    let mut stamps = provider_sync_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_provider_sync_stamps(&mut stamps);
    stamps
        .get(&(scope, session))
        .map(|stamp| stamp.installed.clone())
        .unwrap_or_default()
}

/// Combine a pass's fresh installations with the session's previous ownership
/// records and the dynamic map as it was before the pass.
///
/// For a freshly installed id the displaced entry is the pre-pass `dynamic`
/// value. When that value is still the allocation this SAME session installed
/// in an earlier pass, keep the earlier record's `previous` (the true owner
/// before this session first took the id) instead of recording the session's
/// own stale wrapper. Otherwise the displaced entry is turned into a restore
/// chain that also carries the chain of the session that installed it, so
/// teardown can skip a sibling that has already ended (SNAP7 P2-3). Entries
/// not reinstalled in this pass (removed definitions, a cancelled partial
/// pass) are carried over unchanged so teardown can still find them.
pub(in crate::agent_session) fn merge_provider_installations(
    scope: u64,
    session: usize,
    dynamic_before: &std::collections::BTreeMap<String, crate::ai::provider::ProviderBox>,
    prior: &[(String, ProviderInstallation)],
    installed_now: &[(String, std::sync::Weak<dyn crate::ai::provider::Provider>)],
) -> Vec<(String, ProviderInstallation)> {
    let mut merged = Vec::with_capacity(prior.len().max(installed_now.len()));
    for (id, installed) in installed_now {
        let displaced = dynamic_before.get(id).cloned();
        let previous = match prior.iter().find(|(old_id, _)| old_id == id) {
            Some((_, old)) => {
                let displaced_is_ours = displaced.as_ref().is_some_and(|candidate| {
                    old.installed.upgrade().is_some_and(|old_installed| {
                        std::sync::Arc::ptr_eq(candidate, &old_installed)
                    })
                });
                if displaced_is_ours {
                    old.previous.clone()
                } else {
                    displaced
                        .as_ref()
                        .map(|candidate| provider_previous_chain(scope, session, id, candidate))
                        .unwrap_or_default()
                }
            }
            None => displaced
                .as_ref()
                .map(|candidate| provider_previous_chain(scope, session, id, candidate))
                .unwrap_or_default(),
        };
        merged.push((
            id.clone(),
            ProviderInstallation {
                installed: installed.clone(),
                previous,
            },
        ));
    }
    for (id, old) in prior {
        if !installed_now.iter().any(|(new_id, _)| new_id == id) {
            merged.push((id.clone(), old.clone()));
        }
    }
    merged
}

/// Persist the ownership record after one successful installation. The stamp
/// is cleanup-only (`fast_path: false`) until the pass completes, so the
/// record is available even if the pass is cancelled at a later `await`
/// (SNAP6 P2-2). The final successful pass overwrites it with the reusable
/// fast-path stamp.
pub(in crate::agent_session) fn persist_provider_sync_installations(
    session: &AgentSession,
    scope: u64,
    dynamic_before: &std::collections::BTreeMap<String, crate::ai::provider::ProviderBox>,
    prior: &[(String, ProviderInstallation)],
    installed_now: &[(String, std::sync::Weak<dyn crate::ai::provider::Provider>)],
) {
    let merged = merge_provider_installations(
        scope,
        provider_sync_session_identity(session),
        dynamic_before,
        prior,
        installed_now,
    );
    write_provider_sync_stamp(session, scope, 0, Vec::new(), false, merged);
}

/// Remove or restore the dynamic provider entries one session installed. Each
/// id is changed only while the shared registry still resolves it to the
/// exact allocation that session's last sync installed (SNAP6 P1-1).
///
/// Why this exists (SNAP4 review P2-1): a subagent child shares the parent's
/// `Arc<ProviderRegistry>` but runs its own `sync_plugin_providers`, which
/// replaces the parent's dynamic entries with child-built ones — including
/// `OAuthFlowOverlay`s bound (weakly) to the child's extension runtime. The
/// weak binding stops the registry from pinning the child actor, but the
/// entry itself survived the child's end, so the parent's `/login` or OAuth
/// credential refresh between the child's end and the parent's next prompt
/// still resolved the child's flow: executing the child's JS callback while
/// the child lives (wrong session/cwd) or failing with "the extension runtime
/// has exited" after it is gone.
///
/// Deleting the child's entry was not enough (SNAP5 review P1-1): the parent
/// session may issue another model request in the SAME prompt after a
/// subagent tool returns, and `sync_plugin_providers` only runs at the start
/// of `run_prompt`. The parent's provider had been overwritten in the shared
/// map, so deleting the child's entry left `provider_box` with nothing and
/// the request failed with `Unknown provider`. The stamp therefore records
/// the entry each installation displaced; cleanup restores that allocation
/// (the parent's/external owner's provider) and only deletes when there was
/// no previous owner.
///
/// The session's [`ProviderSyncStamp`] is the ownership record: its
/// `installed` list holds the `Weak`s this session's own registration passes
/// returned plus the strong `previous` allocations. Removing the stamp first
/// makes the cleanup one-shot; each entry is then changed through
/// [`crate::ai::providers::RegisterDynamicProviderShared::restore_dynamic_provider_shared_if_installed`],
/// whose `Arc` identity check leaves a later parent/sibling/external
/// registration of the same id untouched. Synchronous on purpose: the caller
/// is a `Drop` guard in the child teardown path.
pub fn cleanup_provider_sync_session(
    registry: &ProviderRegistry,
    scope: u64,
    session: usize,
    provider_session: &crate::ai::provider::ProviderSessionKey,
) {
    // Session-scoped overlay first: after this session ends no request may
    // resolve its dynamic/OAuth providers through the shared registry, even
    // when the process-shared map still temporarily holds them.
    registry.clear_session_dynamic_providers(provider_session);
    let installed = {
        let mut stamps = provider_sync_stamps()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let installed = stamps
            .remove(&(scope, session))
            .map(|stamp| stamp.installed)
            .unwrap_or_default();
        retain_live_provider_sync_stamps(&mut stamps);
        installed
    };
    for (id, installation) in installed {
        use crate::ai::providers::RegisterDynamicProviderShared as _;
        let previous = resolve_previous_provider(&id, &installation.previous);
        registry.restore_dynamic_provider_shared_if_installed(
            &id,
            &installation.installed,
            previous.as_ref(),
        );
    }
}

/// Synchronous cleanup for one session's dynamic provider entries, run when
/// the guard drops. See [`cleanup_provider_sync_session`].
pub(in crate::agent_session) struct ProviderSyncCleanupGuard {
    pub(in crate::agent_session) registry: Arc<ProviderRegistry>,
    pub(in crate::agent_session) scope: u64,
    pub(in crate::agent_session) session: usize,
    pub(in crate::agent_session) provider_session: crate::ai::provider::ProviderSessionKey,
}

impl Drop for ProviderSyncCleanupGuard {
    fn drop(&mut self) {
        // No await: `Drop` only touches entries whose exact `Arc` this
        // session installed. `ProviderSyncStamp` uses `Weak`s for the
        // installed allocation and a strong restore chain, so a provider that
        // was already replaced is left to its current owner while the nearest
        // still-live displaced owner is restored otherwise.
        cleanup_provider_sync_session(
            &self.registry,
            self.scope,
            self.session,
            &self.provider_session,
        );
    }
}

/// Store one session's provider-sync stamp. `fast_path == false` stamps exist
/// only so child teardown can find the allocations a live/partial pass
/// installed; they can never skip a later sync.
pub(in crate::agent_session) fn write_provider_sync_stamp(
    session: &AgentSession,
    scope: u64,
    definitions: u64,
    models: Vec<(String, u64)>,
    fast_path: bool,
    installed: Vec<(String, ProviderInstallation)>,
) {
    let mut stamps = provider_sync_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_provider_sync_stamps(&mut stamps);
    stamps.insert(
        (scope, provider_sync_session_identity(session)),
        ProviderSyncStamp {
            registry: std::sync::Arc::downgrade(&session.registry),
            session: provider_sync_session_handle(session),
            definitions,
            models,
            fast_path,
            installed,
        },
    );
}

/// Hash of the ordered `(id, config)` definition set with the `$ENV`
/// references `sync_plugin_providers` interpolates resolved. `None` when a
/// definition has no string id (the sync loop skips it, so the fast path must
/// not treat the set as stable).
pub(in crate::agent_session) fn provider_sync_signature(defs: &[JsonValue]) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for def in defs {
        let id = def.get("id").and_then(JsonValue::as_str)?;
        id.hash(&mut hasher);
        let config = def.get("config").cloned().unwrap_or(JsonValue::Null);
        provider_config_fingerprint(&config).hash(&mut hasher);
        // `apiKey` and `headers` values expand `$VAR` / `${VAR}` from the
        // process environment at registration time; an env change must re-run
        // the pass even when the raw definition is byte-identical.
        if let Some(key) = config.get("apiKey").and_then(JsonValue::as_str) {
            interpolate_api_key(key).hash(&mut hasher);
        }
        if let Some(headers) = config.get("headers").and_then(JsonValue::as_object) {
            for (name, value) in headers {
                name.hash(&mut hasher);
                value.as_str().map(interpolate_api_key).hash(&mut hasher);
            }
        }
    }
    Some(hasher.finish())
}

/// `(id, model content hash)` for the registry state each definition should
/// have produced. `Debug` is a deterministic, complete dump of the plain
/// `Model` data (all collections are ordered maps); only the hash is kept.
pub(in crate::agent_session) fn provider_sync_models(
    session: &AgentSession,
    defs: &[JsonValue],
) -> Vec<(String, u64)> {
    use std::hash::{Hash as _, Hasher as _};

    defs.iter()
        .filter_map(|def| def.get("id").and_then(JsonValue::as_str))
        .map(|id| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for model in session.registry.get_provider_models(id) {
                format!("{model:?}").hash(&mut hasher);
            }
            (id.to_owned(), hasher.finish())
        })
        .collect()
}

/// Whether a definition needs the synchronous per-prompt pass even when its
/// config is unchanged: `refreshModels` owns a time window evaluated inside the
/// loop, and `streamSimple` binds the provider to the live JS handle.
pub(in crate::agent_session) fn provider_def_needs_live_pass(def: &JsonValue) -> bool {
    def.get("config").is_some_and(|config| {
        config.get("refreshModels").and_then(JsonValue::as_bool) == Some(true)
            || config.get("streamSimple").and_then(JsonValue::as_bool) == Some(true)
    })
}

pub(in crate::agent_session) fn mark_refresh_models(
    registry: &std::sync::Arc<ProviderRegistry>,
    id: &str,
    fingerprint: u64,
    models: Option<JsonValue>,
) {
    // The stamps are process-global and keyed by session/registry identity;
    // bound them so a long-lived process with many sessions cannot retain a
    // stamp per (session, provider) forever. Dead registries' entries are
    // pruned first (Weak, like the sibling maps in `stamps.rs`), so the cap
    // only evicts LIVE registries' oldest stamps.
    const MAX_REFRESH_STAMPS: usize = 256;
    let scope = registry.refresh_scope_id() as usize;
    let key = refresh_stamp_key(scope, id);
    let mut stamps = refresh_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_refresh_stamps(&mut stamps);
    if !stamps.contains_key(&key) && stamps.len() >= MAX_REFRESH_STAMPS {
        if let Some(oldest) = stamps
            .iter()
            .min_by_key(|(_, stamp)| stamp.last_refresh)
            .map(|(key, _)| key.clone())
        {
            stamps.remove(&oldest);
        }
    }
    stamps.insert(
        key,
        RefreshStamp {
            registry: std::sync::Arc::downgrade(registry),
            fingerprint,
            last_refresh: std::time::Instant::now(),
            models,
        },
    );
}

/// The last successful refresh's model list for `id`, when the stamp belongs
/// to the same definition. `None` after a failed/empty refresh (or a changed
/// definition), so the caller falls back to the persisted catalog / registry.
/// Dead registries' stamps are pruned on the way (rv-core-a P2).
pub(in crate::agent_session) fn cached_refresh_models(
    registry: &std::sync::Arc<ProviderRegistry>,
    id: &str,
    fingerprint: u64,
) -> Option<JsonValue> {
    let scope = registry.refresh_scope_id() as usize;
    let mut stamps = refresh_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_refresh_stamps(&mut stamps);
    stamps
        .get(&refresh_stamp_key(scope, id))
        .filter(|stamp| stamp.fingerprint == fingerprint)
        .and_then(|stamp| stamp.models.clone())
}

/// Parse a wire `models` array against the provider's `baseUrl`/`api` (the
/// same shape the refresh result is parsed with). `None` when the list has no
/// usable entries.
pub(in crate::agent_session) fn parse_refreshed_models(
    config: &JsonValue,
    models: &JsonValue,
) -> Option<Vec<Model>> {
    let refreshed_config = serde_json::json!({
        "baseUrl": config.get("baseUrl").cloned().unwrap_or(JsonValue::Null),
        "api": config.get("api").cloned().unwrap_or(JsonValue::Null),
        "models": models,
    });
    parse_provider_models(&refreshed_config)
        .ok()
        .filter(|models| !models.is_empty())
}
