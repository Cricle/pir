use super::*;

/// Minimum interval between two `provider:refreshModels` dispatches for the
/// same provider definition. The hook performs a network refresh (and a model
/// store write), and `sync_plugin_providers` runs on every prompt; without
/// this gate every prompt paid one refresh round trip even though the model
/// list changes on the order of hours. A changed definition (different JSON
/// fingerprint) bypasses the window.
pub(in crate::agent_session) const REFRESH_MODELS_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Last refresh of one provider id: the definition fingerprint it was
/// refreshed for, when that happened, and the model list the refresh returned
/// (the wire `models` array, `None` when the refresh produced no usable list).
///
/// The cache is scoped to one session's `ProviderRegistry` (its pointer is the
/// map key): every session has its own registry and its own JS refresh
/// callbacks, so a second session must dispatch again and receive that
/// session's `context.stored`, even when the provider id and definition are
/// identical. Sharing the stamp process-wide leaked one session's refresh into
/// a concurrent session (and skipped the callback entirely).
pub(in crate::agent_session) struct RefreshStamp {
    /// Weak registry identity: the stamp is only meaningful while the
    /// registry that produced it is alive. `refresh_stamps` is process-global
    /// and keyed by the monotonic `refresh_scope_id`, so without this handle a
    /// dead registry's stamp (including its full refreshed model-list JSON)
    /// could never be recognized and pruned (rv-core-a P2).
    pub(in crate::agent_session) registry: std::sync::Weak<ProviderRegistry>,
    pub(in crate::agent_session) fingerprint: u64,
    pub(in crate::agent_session) last_refresh: std::time::Instant,
    pub(in crate::agent_session) models: Option<JsonValue>,
}

pub(in crate::agent_session) fn refresh_stamps(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, RefreshStamp>> {
    static STAMPS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, RefreshStamp>>,
    > = std::sync::OnceLock::new();
    STAMPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Drop stamps whose registry has been dropped (the same `Weak` pruning the
/// sibling maps in this file use). Called on every refresh-stamp insert and
/// lookup, so a process that creates one registry per session cannot retain
/// dead registries' model-list JSON.
pub(in crate::agent_session) fn retain_live_refresh_stamps(
    stamps: &mut std::collections::HashMap<String, RefreshStamp>,
) {
    stamps.retain(|_, stamp| stamp.registry.strong_count() > 0);
}

pub(in crate::agent_session) fn refresh_stamp_key(scope: usize, id: &str) -> String {
    format!("{scope}:{id}")
}

/// Fingerprint of one provider definition: any change to the definition (new
/// models, baseUrl, auth, a replaced callback marker) must re-run the refresh.
pub(in crate::agent_session) fn provider_config_fingerprint(config: &JsonValue) -> u64 {
    use std::hash::{Hash as _, Hasher as _};

    let text = serde_json::to_string(config).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Whether `id`'s `refreshModels` hook should run now: first sight, a changed
/// definition, or a window older than [`REFRESH_MODELS_WINDOW`]. Dead
/// registries' stamps are pruned on the way (rv-core-a P2).
pub(in crate::agent_session) fn refresh_models_due(
    registry: &std::sync::Arc<ProviderRegistry>,
    id: &str,
    fingerprint: u64,
) -> bool {
    let now = std::time::Instant::now();
    let scope = registry.refresh_scope_id() as usize;
    let mut stamps = refresh_stamps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    retain_live_refresh_stamps(&mut stamps);
    match stamps.get(&refresh_stamp_key(scope, id)) {
        Some(stamp) => {
            stamp.fingerprint != fingerprint
                || now.duration_since(stamp.last_refresh) >= REFRESH_MODELS_WINDOW
        }
        None => true,
    }
}

/// Last successful provider-definition sync for one `(ProviderRegistry,
/// AgentSession)` pair: the resolved definition-set fingerprint, the model
/// content each definition installed, and the exact provider allocations this
/// session left in the dynamic map. When all still match,
/// [`AgentSession::sync_plugin_providers`] returns without rebuilding the
/// dynamic provider `Arc`s (P2-新-1): re-registering an unchanged definition
/// used to replace every provider allocation on every prompt, which in turn
/// invalidated the session catalog fingerprint by address.
///
/// The key carries the SESSION identity in addition to
/// `ProviderRegistry::refresh_scope_id()`: a subagent child shares the
/// parent's `Arc<ProviderRegistry>` (and therefore its scope id) but installs
/// its own `extension_api_keys` and OAuth wrappers in `sync_plugin_providers`.
/// A registry-only stamp let the child's first sync short-circuit on the
/// parent's stamp, silently leaving the child without its plugin API keys.
pub(in crate::agent_session) struct ProviderSyncStamp {
    /// Weak registry identity: a dead registry's stamp is pruned on the next
    /// insert instead of accumulating for every registry in the process.
    pub(in crate::agent_session) registry: std::sync::Weak<ProviderRegistry>,
    /// Weak session identity (the second half of the map key). Kept separate
    /// from the registry weak: a child session dies while the parent's shared
    /// registry (and its other stamps) stays alive, and must still be pruned.
    pub(in crate::agent_session) session: std::sync::Weak<std::sync::atomic::AtomicU8>,
    pub(in crate::agent_session) definitions: u64,
    /// `(provider id, installed model list hash)` in definition order. A
    /// runtime registration that replaced or removed a provider between two
    /// syncs changes this, so the fast path cannot hide an external update.
    pub(in crate::agent_session) models: Vec<(String, u64)>,
    /// Whether this stamp came from a fully-applied, non-live pass and may be
    /// used to skip the next sync. Cleanup-only stamps (written by a live or
    /// partially-applied pass solely to record `installed` for child
    /// teardown) are always `false`, so they can never short-circuit.
    pub(in crate::agent_session) fast_path: bool,
    /// The exact dynamic provider allocation this session installed for each
    /// definition, as `Weak`s, plus the entry the installation displaced. A
    /// shared `ProviderRegistry` lets a subagent child overwrite the parent's
    /// entries (and vice versa); comparing only definitions/models would keep
    /// the parent's fast path green while its `OAuthFlowOverlay` still points
    /// at the child's extension handle. The `Weak` does not extend provider
    /// lifetimes (SNAP4 P2-新-1).
    pub(in crate::agent_session) installed: Vec<(String, ProviderInstallation)>,
}

/// One dynamic provider a session installed, plus the chain of entries the
/// installation displaced (nearest first).
///
/// `previous` is a STRONG reference chain on purpose: the parent provider is
/// no longer in the shared map once the child overwrote it, so only this
/// record keeps the exact allocation alive for the child-teardown restore
/// (SNAP6 P1-1). The provider itself only holds weak runtime bindings
/// (SNAP4), so the extra strong reference cannot pin the parent's extension
/// runtime.
///
/// Each node records the session that owned it (when its installation could
/// be found in a live stamp). Teardown walks the chain and skips nodes whose
/// owner has torn down, so two parallel children that finish out of order
/// restore the live parent instead of re-installing the already-finished
/// sibling's wrapper (SNAP7 P2-3).
#[derive(Clone)]
pub(in crate::agent_session) struct ProviderInstallation {
    pub(in crate::agent_session) installed: std::sync::Weak<dyn crate::ai::provider::Provider>,
    pub(in crate::agent_session) previous: Vec<PreviousProvider>,
}

/// One displaced dynamic entry in a [`ProviderInstallation`] restore chain.
#[derive(Clone)]
pub struct PreviousProvider {
    pub(in crate::agent_session) provider: crate::ai::provider::ProviderBox,
    /// The installation that owned `provider`, when known. `None` means the
    /// entry did not belong to any tracked session or live native binding when
    /// it was displaced (e.g. an external/static-overlay registration), so it
    /// has no teardown that could invalidate it.
    pub(in crate::agent_session) owner: Option<PreviousInstallationOwner>,
}

/// Who installed one displaced entry (SNAP7's owner/liveness stamp, extended
/// with the native `ProviderService` binding token the PROVIDER3 lane needs
/// for runtime JSON/JSON-backed virtual registrations).
#[derive(Clone)]
pub(in crate::agent_session) enum PreviousInstallationOwner {
    /// A session's provider-sync pass.
    Session {
        key: ProviderSyncStampKey,
        session: std::sync::Weak<std::sync::atomic::AtomicU8>,
    },
    /// A live [`crate::plugins::services::ProviderService`] binding, which
    /// records its own dynamic installs in [`native_dynamic_installations`].
    Binding {
        scope: u64,
        binding: std::sync::Weak<std::sync::atomic::AtomicU8>,
    },
}

/// One live native runtime-JSON provider installation: the exact allocation
/// this binding owns, its liveness token, and the restore chain it displaced.
/// Mirrors the session stamp's `installed` record so a parent/sibling native
/// service can be recognized as the owner of an entry it installed (SNAP7
/// P2-S7-2: a native registration used to look like `owner=None`, i.e.
/// permanently live).
pub(in crate::agent_session) struct NativeDynamicInstallation {
    pub(in crate::agent_session) installed: std::sync::Weak<dyn crate::ai::provider::Provider>,
    pub(in crate::agent_session) owner: std::sync::Weak<std::sync::atomic::AtomicU8>,
    pub(in crate::agent_session) previous: Vec<PreviousProvider>,
}

pub(in crate::agent_session) type NativeDynamicKey = (u64, String, usize);
pub(in crate::agent_session) type NativeDynamicInstallations =
    std::sync::Mutex<std::collections::HashMap<NativeDynamicKey, NativeDynamicInstallation>>;

pub(in crate::agent_session) fn native_dynamic_installations() -> &'static NativeDynamicInstallations
{
    static INSTALLATIONS: std::sync::OnceLock<NativeDynamicInstallations> =
        std::sync::OnceLock::new();
    INSTALLATIONS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(in crate::agent_session) fn retain_live_native_dynamic_installations(
    installations: &mut std::collections::HashMap<NativeDynamicKey, NativeDynamicInstallation>,
) {
    installations.retain(|_, installation| installation.owner.strong_count() > 0);
}

/// One virtual-model installation installed by a native binding. The route
/// callback is part of the entry: `VirtualModelRegistry::register` does not
/// touch callbacks, so restoring only the registration would leave a dead
/// owner's callback routing live requests.
#[derive(Clone)]
pub struct PreviousVirtualModel {
    pub registration: crate::ai::virtual_::VirtualModelRegistration,
    pub route: Option<crate::ai::virtual_::VirtualRouteFn>,
    pub(in crate::agent_session) owner: Option<PreviousInstallationOwner>,
}

pub(in crate::agent_session) struct NativeVirtualModelInstallation {
    pub(in crate::agent_session) owner: std::sync::Weak<std::sync::atomic::AtomicU8>,
    pub(in crate::agent_session) registration: crate::ai::virtual_::VirtualModelRegistration,
    pub(in crate::agent_session) previous: Vec<PreviousVirtualModel>,
}

pub(in crate::agent_session) type NativeVirtualModelKey = (u64, String, String, usize);
pub(in crate::agent_session) type NativeVirtualModelInstallations = std::sync::Mutex<
    std::collections::HashMap<NativeVirtualModelKey, NativeVirtualModelInstallation>,
>;

pub(in crate::agent_session) fn native_virtual_model_installations(
) -> &'static NativeVirtualModelInstallations {
    static INSTALLATIONS: std::sync::OnceLock<NativeVirtualModelInstallations> =
        std::sync::OnceLock::new();
    INSTALLATIONS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(in crate::agent_session) fn retain_live_native_virtual_model_installations(
    installations: &mut std::collections::HashMap<
        NativeVirtualModelKey,
        NativeVirtualModelInstallation,
    >,
) {
    installations.retain(|_, installation| installation.owner.strong_count() > 0);
}

pub(in crate::agent_session) type ProviderSyncStampKey = (u64, usize);
pub(in crate::agent_session) type ProviderSyncStamps =
    std::sync::Mutex<std::collections::HashMap<ProviderSyncStampKey, ProviderSyncStamp>>;

pub(in crate::agent_session) fn provider_sync_stamps() -> &'static ProviderSyncStamps {
    static STAMPS: std::sync::OnceLock<ProviderSyncStamps> = std::sync::OnceLock::new();
    STAMPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Process-unique identity of THIS session (never of its provider registry).
/// `session_state` is a per-`AgentSession` `Arc` created by the build and
/// never replaced; unlike `session_id` it exists for ephemeral sessions
/// (including the subagent child) too.
pub(in crate::agent_session) fn provider_sync_session_identity(session: &AgentSession) -> usize {
    std::sync::Arc::as_ptr(&session.session_state) as usize
}

pub(in crate::agent_session) fn provider_sync_session_handle(
    session: &AgentSession,
) -> std::sync::Weak<std::sync::atomic::AtomicU8> {
    std::sync::Arc::downgrade(&session.session_state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_registry() -> std::sync::Arc<ProviderRegistry> {
        std::sync::Arc::new(ProviderRegistry::new(
            std::sync::Arc::new(crate::ai::auth::InMemoryCredentialStore::new()),
            std::sync::Arc::new(crate::ai::auth::EnvAuthContext::new()),
        ))
    }

    fn stamps() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, RefreshStamp>>
    {
        refresh_stamps()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// rv-core-a P2: a dropped registry's stamp (and its model-list JSON) is
    /// pruned on the next insert/lookup instead of living for the process
    /// lifetime; a live registry's stamp survives.
    #[test]
    fn dropped_registry_stamp_is_pruned_on_lookup_and_insert() {
        let dead = test_registry();
        mark_refresh_models(
            &dead,
            "prune-probe",
            7,
            Some(serde_json::json!([{"id": "probe-model"}])),
        );
        let dead_key = refresh_stamp_key(dead.refresh_scope_id() as usize, "prune-probe");
        assert!(stamps().contains_key(&dead_key));
        drop(dead);

        // A live registry's lookup prunes the dead entry.
        let live = test_registry();
        assert!(
            refresh_models_due(&live, "prune-probe", 7),
            "the live registry has no stamp of its own"
        );
        assert!(
            !stamps().contains_key(&dead_key),
            "a dead registry's refresh stamp must be pruned on lookup"
        );
        assert!(
            cached_refresh_models(&live, "prune-probe", 7).is_none(),
            "the dead registry's cached model list must be gone"
        );

        // A live registry's stamp survives inserts/lookups.
        mark_refresh_models(&live, "prune-probe", 7, None);
        let live_key = refresh_stamp_key(live.refresh_scope_id() as usize, "prune-probe");
        assert!(stamps().contains_key(&live_key));
        assert!(!refresh_models_due(&live, "prune-probe", 7));
        assert!(stamps().contains_key(&live_key), "live stamps stay");
    }
}
