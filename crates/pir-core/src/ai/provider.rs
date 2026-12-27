//! Provider trait and provider registry.
//!
//! A provider is the concrete runtime unit: it owns id/name metadata, model
//! listing, and stream behavior. The `ProviderRegistry` resolves auth and
//! delegates each request to the provider that owns the model.
//!
//! Rust equivalent of the upstream `packages/ai/src/models.ts`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use futures_util::StreamExt;
use tracing::Instrument;

use crate::ai::auth::ApiKeyAuth;
use crate::ai::auth::OAuthFlowBox;
use crate::ai::auth::{
    resolve_provider_auth, AuthContext, AuthInteraction, CredentialStore, LoginOptions,
    StoredCredential,
};
use crate::ai::providers::models_store::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};
use crate::plugins::services::ProviderAuth;
use crate::telemetry::{
    AttributeValue, Attributes, Counter, Histogram, HistogramOptions, InstrumentOptions,
    Propagator, Span, SpanError, SpanOptions, SpanStatus, TelemetrySpan, TraceContext,
    W3cPropagator,
};
use pir_ai_types::error::{AiError, AiResult};
use pir_ai_types::event_stream::AssistantMessageEventStream;
use pir_ai_types::{
    calculate_cost, AssistantMessage, AssistantMessageEvent, AuthCheck, AuthType, ClientIdentity,
    Context, Credential, DeferredHandle, ErrorReason, Model, ProviderHeaders, StopReason,
    StreamOptions,
};

/// A boxed provider future (object-safe async provider hooks).
pub type ProviderFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// One provider's catalog publication during a refresh (upstream
/// `ModelsPublication`).
#[derive(Clone, Default)]
pub struct ModelsPublication {
    /// Persistence decision: `None` leaves storage unchanged, `Some(None)`
    /// deletes the provider's entry, `Some(Some(entry))` writes it.
    pub persist: Option<Option<ModelsStoreEntry>>,
    /// Synchronous provider-private state update, run after a successful
    /// persistence step.
    pub update: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ModelsPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelsPublication")
            .field("persist", &self.persist)
            .field("update", &self.update.is_some())
            .finish()
    }
}

/// Generation-checked publication callback handed to a provider refresh
/// (upstream `RefreshModelsContext.publish`). Resolves `false` when the refresh
/// was aborted or superseded.
pub type ModelsPublisher = Arc<dyn Fn(ModelsPublication) -> ProviderFuture<bool> + Send + Sync>;

/// Context for one provider refresh phase (upstream `RefreshModelsContext`).
pub struct RefreshModelsContext {
    /// Effective credential for the provider, when one resolved. `OAuth`
    /// credentials are already refreshed.
    pub credential: Option<StoredCredential>,
    /// Immutable provider-scoped catalog snapshot captured before this phase.
    pub stored: Option<ModelsStoreEntry>,
    /// Generation-checked persistence + state publication.
    pub publisher: ModelsPublisher,
    /// False during offline/cache-only initialization.
    pub allow_network: bool,
    /// Bypass provider freshness checks when network access is allowed.
    pub force: bool,
    /// Always present: aborted when the refresh is cancelled or superseded.
    pub signal: pir_ai_types::AbortSignal,
    /// Registered provider base URL (including configuration overrides).
    pub base_url: Option<String>,
}

impl std::fmt::Debug for RefreshModelsContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshModelsContext")
            .field("credential", &self.credential)
            .field("stored", &self.stored)
            .field("allow_network", &self.allow_network)
            .field("force", &self.force)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl RefreshModelsContext {
    /// Publish a catalog update.
    pub async fn publish(&self, publication: ModelsPublication) -> bool {
        (self.publisher)(publication).await
    }
}

/// Options for [`ProviderRegistry::refresh`] (upstream
/// `ModelsRefreshOptions`).
#[derive(Debug, Clone)]
pub struct ModelsRefreshOptions {
    /// Whether providers may reach the network. Default: true.
    pub allow_network: bool,
    /// Restrict the refresh to these provider ids (unknown/static providers
    /// are ignored). `None` refreshes every refreshable provider.
    pub providers: Option<Vec<String>>,
    /// Bypass provider freshness checks.
    pub force: bool,
    /// Cancels the refresh; also encoded in the context signals.
    pub signal: Option<pir_ai_types::AbortSignal>,
}

impl Default for ModelsRefreshOptions {
    fn default() -> Self {
        Self {
            allow_network: true,
            providers: None,
            force: false,
            signal: None,
        }
    }
}

/// Result of [`ProviderRegistry::refresh`] (upstream `ModelsRefreshResult`):
/// provider errors and cancellation never reject the call.
#[derive(Debug, Clone, Default)]
pub struct ModelsRefreshResult {
    pub aborted: bool,
    pub errors: BTreeMap<String, String>,
}

/// A runtime provider.
///
/// # Implementing a provider
///
/// The required methods are [`Self::id`], [`Self::name`],
/// [`Self::get_models`], [`Self::stream`], and [`Self::api_key_auth`];
/// [`Self::stream_shared`] and [`Self::oauth_flow`] have defaults. A minimal
/// scripted/mock provider needs no network and no credential: return one
/// [`Model`] whose `provider` matches [`Self::id`], answer each request from
/// [`Self::stream`] by pushing [`AssistantMessageEvent`]s and terminating
/// with
/// [`AssistantMessageEventStream::done_event`](pir_ai_types::event_stream::AssistantMessageEventStream::done_event),
/// and return an empty [`Self::api_key_auth`] list when no credential is
/// needed. `docs/sdk.md` has a complete scripted-mock quickstart; the same
/// idiom is exercised by `tests/sdk_consumer_embed.rs` and
/// `tests/sdk_extensibility.rs`.
pub trait Provider: Send + Sync {
    /// Unique provider id.
    fn id(&self) -> &str;

    /// Display name.
    fn name(&self) -> &str;

    /// Current known models. Must not throw; an ill-behaved provider yields no
    /// models.
    fn get_models(&self) -> Vec<Model>;

    /// Stream an assistant message from the model.
    ///
    /// Request/model/runtime failures must be encoded in the returned stream,
    /// not thrown: error termination produces an `AssistantMessage` with
    /// `stop_reason` `Error` or `Aborted` plus an `error_message`, emitted via
    /// the stream protocol.
    fn stream(
        &self,
        model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream;

    /// Stream an assistant message from a SHARED transcript handle.
    ///
    /// This is the loop's provider boundary: a run keeps its transcript behind
    /// one `Arc` for its whole lifetime, so a provider that only reads the
    /// context (every adapter does) streams straight from the shared
    /// allocation instead of materializing a transcript-sized owned copy.
    ///
    /// Adapters that own their streaming entry point override this (their
    /// [`Self::stream`] delegates here with a fresh `Arc`). The default exists
    /// for providers that only implement [`Self::stream`]: it materializes the
    /// owned context once — zero-copy when this is the last handle — and
    /// delegates to the owned method.
    fn stream_shared(
        &self,
        model: &Model,
        context: Arc<Context>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let context = Arc::try_unwrap(context).unwrap_or_else(|shared| (*shared).clone());
        self.stream(model, context, options)
    }

    /// Simple stream entry point (upstream `ProviderStreams.streamSimple`).
    ///
    /// Applies the model-derived simple-request defaults
    /// ([`simple_stream_options`]: the requested thinking level is clamped to
    /// the levels the model supports) and delegates to
    /// [`Self::stream_shared`]. Adapters whose upstream `streamSimple` maps
    /// more (thinking budgets into `max_tokens`, provider-specific effort
    /// defaults) override this.
    fn stream_simple(
        &self,
        model: &Model,
        context: Arc<Context>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let options = simple_stream_options_for_context(model, &context, options);
        self.stream_shared(model, context, options)
    }

    /// Return the api-key auth methods supported by this provider, in the
    /// order [`ProviderRegistry::get_auth`] / [`ProviderRegistry::stream`]
    /// should try them.
    ///
    /// An empty vector is valid for a keyless provider — a local server or a
    /// mock driven through the SDK's `with_registry` path. That path dispatches
    /// with [`ProviderRegistry::stream_unchecked`], which needs no credential
    /// and reads no environment variables. An [`ApiKeyAuth`] with an empty
    /// env-var list also performs no environment lookup, but it resolves to
    /// `Ok(None)`; [`ProviderRegistry::stream`] reports that as "Provider is
    /// not configured", whereas `stream_unchecked` streams without auth.
    fn api_key_auth(&self) -> Vec<ApiKeyAuth>;

    /// The provider's OAuth login flow, when it has one (upstream
    /// `ProviderAuth.oauth`). Absent for api-key-only and ambient providers.
    fn oauth_flow(&self) -> Option<OAuthFlowBox> {
        None
    }

    /// Current known models of every type (upstream `Provider.getAllModels`).
    /// Providers with only chat models keep the default.
    fn get_all_models(&self) -> Vec<Model> {
        self.get_models()
    }

    /// Provider policy for credential-specific model availability (upstream
    /// `Provider.filterModels`). Applied by
    /// [`ProviderRegistry::get_available`] after auth is confirmed.
    fn filter_models(
        &self,
        models: Vec<Model>,
        _credential: Option<&StoredCredential>,
    ) -> Vec<Model> {
        models
    }

    /// Credential-specific availability policy across every model type
    /// (upstream `Provider.filterAllModels`). Defaults to
    /// [`Self::filter_models`].
    fn filter_all_models(
        &self,
        models: Vec<Model>,
        credential: Option<&StoredCredential>,
    ) -> Vec<Model> {
        self.filter_models(models, credential)
    }

    /// Provider-level static request headers (upstream `Provider.headers`).
    fn headers(&self) -> Option<ProviderHeaders> {
        None
    }

    /// Whether this provider supports [`Self::refresh_models`].
    fn supports_refresh(&self) -> bool {
        false
    }

    /// Restore and/or fetch this provider's model list (upstream
    /// `Provider.refreshModels`). `None` = no refresh implementation.
    ///
    /// A refresh runs in two phases: restore the cached catalog with
    /// `allow_network = false`, then (when allowed) fetch a newer list. A
    /// failure must retain the previous list; state changes go through
    /// `context.publish()`.
    fn refresh_models(
        &self,
        _context: RefreshModelsContext,
    ) -> Option<ProviderFuture<AiResult<()>>> {
        None
    }

    /// Fetch a deferred response and stream it (upstream
    /// `Provider.fetchDeferred`). `None` = the provider does not support
    /// deferred responses.
    fn fetch_deferred(
        &self,
        _model: &Model,
        _handle: DeferredHandle,
        _options: StreamOptions,
    ) -> Option<AssistantMessageEventStream> {
        None
    }

    /// Cancel a deferred response (upstream `Provider.cancelDeferred`). `None`
    /// = unsupported.
    fn cancel_deferred(
        &self,
        _model: &Model,
        _handle: DeferredHandle,
        _options: StreamOptions,
    ) -> Option<ProviderFuture<AiResult<()>>> {
        None
    }
}

/// Convenience alias for a boxed provider.
pub type ProviderBox = Arc<dyn Provider>;

/// Runtime collection of providers plus auth application and stream
/// convenience.
///
/// Rust equivalent of the upstream `Models` interface. This slice covers the
/// synchronous model listing and the stream path; deferred responses and
/// OAuth login flows are added in later slices.
pub struct ProviderRegistry {
    providers: BTreeMap<String, ProviderBox>,
    /// Process-unique identity for per-registry caches (provider refresh
    /// stamps). Unlike an `Arc` address, this cannot be reused while an old
    /// registry is still referenced by a cache entry.
    scope_id: u64,
    /// Runtime-registered (extension) providers, held behind an interior lock
    /// so a shared `Arc<ProviderRegistry>` can gain providers at runtime
    /// (upstream `registerProvider`). Consulted before `providers` on every
    /// lookup; see
    /// [`crate::ai::providers::RegisterDynamicProviderShared`].
    pub dynamic: std::sync::RwLock<BTreeMap<String, ProviderBox>>,
    /// Session-scoped dynamic overlay (SNAP8 P2-1): each session that shares
    /// this registry records the dynamic/OAuth providers it built in its own
    /// slot. A lookup made with that session's [`ProviderSessionKey`] consults
    /// the slot first, so a subagent child overwriting the process-shared
    /// `dynamic` map cannot change which provider (and OAuth flow/runtime) the
    /// parent's `/login`, credential refresh, or model request resolves while
    /// the child is alive.
    session_dynamic: std::sync::RwLock<BTreeMap<ProviderSessionKey, SessionDynamicProviders>>,
    /// Last session that installed each dynamic id into the process-shared
    /// map, plus the exact allocation it installed. A session-aware lookup
    /// skips a shared entry whose recorded owner is a DIFFERENT live session
    /// (and which is still the recorded allocation); entries installed by
    /// external/registry-wide code (owner record stale, dead, or missing)
    /// remain visible to every session.
    session_dynamic_owners: std::sync::RwLock<BTreeMap<String, SessionDynamicOwner>>,
    /// Typed providers registered by plugins through
    /// [`crate::plugins::services::ProviderService::register_provider_impl`].
    ///
    /// Each registration records the owning binding, so a parent and a child
    /// session sharing this registry can register the same provider id without
    /// one session's teardown deleting the other's entry. Entries stack per
    /// id in registration order; the newest registration wins while it is
    /// live, and removing it reveals the previous owner's entry.
    ///
    /// This table is consulted BEFORE [`Self::dynamic`] and the static map: an
    /// explicit `Provider` implementation outranks a JSON/config overlay for
    /// the same id. A JS/plugin JSON definition therefore never silently
    /// replaces a typed native provider.
    plugin_owned: std::sync::RwLock<BTreeMap<String, Vec<PluginProviderEntry>>>,
    /// Virtual-model overlay (upstream `ModelRuntime.virtualModels`):
    /// extension-registered catalog entries that route every request to a
    /// physical model. Additive to `providers`/`dynamic`; see
    /// [`crate::ai::virtual`].
    pub virtual_models: crate::ai::virtual_::VirtualModelRegistry,
    credentials: Arc<dyn CredentialStore>,
    auth_context: Arc<dyn AuthContext>,
    /// The app-owned `auth.json` store. When attached, request-time auth reads
    /// the FULL stored credential (OAuth included) through this file instead of
    /// the api-key-only [`CredentialStore`] view, mirroring upstream where the
    /// model runtime reads the app's credential store.
    auth_storage: Option<Arc<crate::ai::auth::FileAuthStorage>>,
    /// Persisted catalogs for dynamic provider refreshes (upstream
    /// `ModelsStore`). Defaults to an in-memory store.
    models_store: Arc<dyn ModelsStore>,
    /// Registry-wide default client identity; a request's
    /// [`StreamOptions::identity`] overrides it field by field.
    identity: Option<ClientIdentity>,
    /// Whether install telemetry (upstream pi attribution) is enabled for
    /// requests dispatched through this registry. A registry built for an
    /// explicit agent dir records that dir's setting here, so header assembly
    /// never re-reads the process environment; `None` keeps the ambient
    /// fallback for registries built by hand.
    install_telemetry: Option<bool>,
    /// Per-provider refresh generations and cancellation controllers
    /// (upstream `refreshGenerations` / `refreshControllers`).
    refresh_state: Arc<std::sync::Mutex<BTreeMap<String, RefreshState>>>,
    /// Live remote-catalog overlays, keyed by provider id.
    ///
    /// Owning the overlays here is what keeps their background refresh tasks
    /// alive: the task only holds a `Weak` overlay, and the overlay only a
    /// `Weak` registry. Dropping the registry drops the overlays, each
    /// aborts its task, and the task's next `upgrade` fails, so an SDK/env
    /// rebuild cannot leak one infinite refresh loop per provider.
    remote_catalogs:
        std::sync::Mutex<BTreeMap<String, Arc<crate::ai::providers::RemoteCatalogOverlay>>>,
}

/// One plugin-owned provider registration.
#[derive(Clone)]
struct PluginProviderEntry {
    /// Process-unique owner binding (the live `ProviderService` that
    /// registered it). Teardown removes exactly this owner's entries.
    owner: u64,
    /// The session whose provider service registered this entry. `None` keeps
    /// the pre-SNAP8 registry-wide visibility (programmatic registrations that
    /// do not belong to a session), while a child/service entry is invisible
    /// to a lookup made for a different session.
    session: Option<ProviderSessionKey>,
    provider: ProviderBox,
}

/// The identity of one `AgentSession` for provider resolution.
///
/// The key is scoped by the registry's process-unique id plus the session's
/// `session_state` allocation. Two sessions sharing a registry (a parent and
/// its subagent children, or parallel siblings) therefore have distinct keys,
/// while each session keeps the same key for its whole lifetime. The `Weak`
/// liveness token lets the registry prune a dead session's overlay instead of
/// pinning its provider (and extension runtime) forever.
#[derive(Clone)]
pub struct ProviderSessionKey {
    scope: u64,
    session: std::sync::Weak<std::sync::atomic::AtomicU8>,
    session_ptr: usize,
}

impl std::fmt::Debug for ProviderSessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSessionKey")
            .field("scope", &self.scope)
            .field("session", &self.session_ptr)
            .finish()
    }
}

impl PartialEq for ProviderSessionKey {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope && self.session_ptr == other.session_ptr
    }
}

impl Eq for ProviderSessionKey {}

impl PartialOrd for ProviderSessionKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProviderSessionKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.scope, self.session_ptr).cmp(&(other.scope, other.session_ptr))
    }
}

impl std::hash::Hash for ProviderSessionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.scope.hash(state);
        self.session_ptr.hash(state);
    }
}

impl ProviderSessionKey {
    /// Build the key for `session` in a registry with `scope`.
    pub fn new(scope: u64, session: &Arc<std::sync::atomic::AtomicU8>) -> Self {
        Self {
            scope,
            session: Arc::downgrade(session),
            session_ptr: Arc::as_ptr(session) as usize,
        }
    }

    /// Whether the owning session is still alive.
    pub fn is_live(&self) -> bool {
        self.session.strong_count() > 0
    }
}

/// A standalone provider-session scope for hosts without an `AgentSession`
/// (the print host).
///
/// Holds the liveness token the key only weakly references, so a key cloned
/// out of [`Self::key`] stays resolvable for as long as the scope lives. The
/// key has no overlay of its own: lookups fall through to the shared dynamic
/// map and the static registry, while entries owned by another live session
/// are skipped exactly like an `AgentSession` request.
pub struct ProviderSessionScope {
    _liveness: Arc<std::sync::atomic::AtomicU8>,
    key: ProviderSessionKey,
}

impl ProviderSessionScope {
    /// The scoped key for [`ProviderRegistry::stream_resolving_auth_for`].
    pub fn key(&self) -> &ProviderSessionKey {
        &self.key
    }
}

/// One live session's dynamic provider slot.
#[derive(Clone)]
struct SessionDynamicProviders {
    /// Liveness token mirrors the key; a dead session's slot is pruned on the
    /// next registry access so a provider cannot be pinned after its owner
    /// session is gone.
    session: std::sync::Weak<std::sync::atomic::AtomicU8>,
    providers: BTreeMap<String, ProviderBox>,
    /// Ids installed by the session's definition sync. Only these are subject
    /// to the sync's "definition removed" sweep; native service registrations
    /// sharing the same session overlay must survive a prompt sync that does
    /// not know about them.
    sync_ids: std::collections::BTreeSet<String>,
}

/// The last session that wrote one id into the process-shared dynamic map.
#[derive(Clone)]
struct SessionDynamicOwner {
    session: std::sync::Weak<std::sync::atomic::AtomicU8>,
    provider: std::sync::Weak<dyn Provider>,
}

fn retain_live_session_dynamic(
    overlays: &mut BTreeMap<ProviderSessionKey, SessionDynamicProviders>,
) {
    overlays.retain(|key, overlay| key.is_live() && overlay.session.strong_count() > 0);
}

fn retain_live_session_dynamic_owners(owners: &mut BTreeMap<String, SessionDynamicOwner>) {
    owners.retain(|_, owner| owner.session.strong_count() > 0);
}

/// One provider's in-flight refresh bookkeeping.
#[derive(Clone)]
struct RefreshState {
    generation: u64,
    controller: pir_ai_types::AbortSignal,
}

/// Inputs for one [`ProviderRegistry::refresh_context`] phase.
struct RefreshContextInput<'a> {
    provider_id: &'a str,
    provider: &'a ProviderBox,
    credential: Option<StoredCredential>,
    stored: Option<ModelsStoreEntry>,
    allow_network: bool,
    force: Option<bool>,
    generation: u64,
    signal: &'a pir_ai_types::AbortSignal,
}

impl ProviderRegistry {
    /// Create an empty registry.
    pub fn new(credentials: Arc<dyn CredentialStore>, auth_context: Arc<dyn AuthContext>) -> Self {
        static NEXT_SCOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            providers: BTreeMap::new(),
            scope_id: NEXT_SCOPE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            dynamic: std::sync::RwLock::new(BTreeMap::new()),
            session_dynamic: std::sync::RwLock::new(BTreeMap::new()),
            session_dynamic_owners: std::sync::RwLock::new(BTreeMap::new()),
            plugin_owned: std::sync::RwLock::new(BTreeMap::new()),
            virtual_models: crate::ai::virtual_::VirtualModelRegistry::new(),
            credentials,
            auth_context,
            auth_storage: None,
            models_store: Arc::new(InMemoryModelsStore::new()),
            identity: None,
            install_telemetry: None,
            refresh_state: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            remote_catalogs: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Create a standalone session scope for a host without an
    /// [`AgentSession`](crate::agent_session::AgentSession) (print).
    ///
    /// The returned scope owns the liveness token; pass
    /// [`ProviderSessionScope::key`] to [`Self::stream_resolving_auth_for`] so
    /// a provider entry owned by another live session cannot redirect this
    /// host's request. Entries with no session owner (print's own shared
    /// registrations, static providers) stay visible.
    pub fn standalone_provider_session(&self) -> ProviderSessionScope {
        let liveness = Arc::new(std::sync::atomic::AtomicU8::new(0));
        ProviderSessionScope {
            key: ProviderSessionKey::new(self.scope_id, &liveness),
            _liveness: liveness,
        }
    }

    /// Test seam: install one provider as another live session's shared
    /// dynamic entry (the shape `AgentSession::sync_plugin_providers` leaves
    /// behind). Used to pin cross-session request isolation.
    #[doc(hidden)]
    pub fn register_session_owned_dynamic_provider_for_test(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        provider: ProviderBox,
    ) {
        self.dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned(), provider.clone());
        self.note_session_dynamic_owner(session, id, &provider);
    }

    /// Attach the catalog store used by [`Self::refresh`] (upstream
    /// `CreateModelsOptions.modelsStore`). The default is in-memory.
    pub fn with_models_store(mut self, store: Arc<dyn ModelsStore>) -> Self {
        self.models_store = store;
        self
    }

    /// Set the registry-wide client identity (upstream
    /// `CreateModelsOptions.identity`).
    pub fn with_identity(mut self, identity: ClientIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Record whether install telemetry is enabled for this registry's agent
    /// dir. Header assembly prefers this over re-reading the process
    /// environment, so an SDK/embedder registry built for an explicit
    /// directory reports that directory's setting.
    pub fn with_install_telemetry(mut self, enabled: bool) -> Self {
        self.install_telemetry = Some(enabled);
        self
    }

    /// The attached catalog store.
    pub fn models_store(&self) -> &Arc<dyn ModelsStore> {
        &self.models_store
    }

    /// Process-unique identity used as the key scope for refresh stamps.
    pub fn refresh_scope_id(&self) -> u64 {
        self.scope_id
    }

    /// The registry-wide default client identity.
    pub fn identity(&self) -> Option<&ClientIdentity> {
        self.identity.as_ref()
    }

    /// Attach the file-backed `auth.json` credential store used by
    /// request-time auth resolution (upstream: the app-owned
    /// `CredentialStore` the model runtime reads). Without it the registry
    /// only sees the injected [`CredentialStore`] — the default is in-memory,
    /// so a `/login` that wrote `auth.json` would never reach a request.
    pub fn with_auth_storage(mut self, storage: Arc<crate::ai::auth::FileAuthStorage>) -> Self {
        self.auth_storage = Some(storage);
        self
    }

    /// The attached `auth.json` storage, when any.
    pub fn auth_storage(&self) -> Option<&Arc<crate::ai::auth::FileAuthStorage>> {
        self.auth_storage.as_ref()
    }

    /// Look up a provider by id: plugin-owned typed entries win over dynamic
    /// (extension JSON) entries, which win over statically registered ones.
    ///
    /// With a [`ProviderSessionKey`], the lookup is session-scoped: the
    /// requester's own dynamic slot wins over entries installed for another
    /// session (SNAP8 P2-1). Entries that belong to no session (static,
    /// registry-wide dynamic, or programmatic plugin registrations) keep their
    /// usual visibility.
    pub(crate) fn provider_box(&self, id: &str) -> Option<ProviderBox> {
        self.provider_box_for(None, id)
    }

    /// [`Self::provider_box`] with an optional requester session.
    fn provider_box_for(
        &self,
        session: Option<&ProviderSessionKey>,
        id: &str,
    ) -> Option<ProviderBox> {
        // An explicitly named session whose liveness token is gone resolves
        // nothing: falling through to the global map would hand a finished
        // child (or a stale key) another session's provider.
        let session_requested = session.is_some();
        let session = session.filter(|session| session.is_live());
        if session_requested && session.is_none() {
            return None;
        }
        {
            let plugin_owned = self
                .plugin_owned
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = plugin_owned.get(id).and_then(|entries| {
                entries
                    .iter()
                    .rev()
                    .find(|entry| match (&entry.session, session) {
                        (None, _) => true,
                        (Some(owner), Some(requester)) => owner.is_live() && owner == requester,
                        (Some(owner), None) => owner.is_live(),
                    })
            }) {
                return Some(entry.provider.clone());
            }
        }
        if let Some(session) = session {
            if let Some(provider) = self.session_dynamic_provider(session, id) {
                return Some(provider);
            }
        }
        if let Some(provider) = self
            .dynamic
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
        {
            let foreign = session
                .is_some_and(|session| self.dynamic_owned_by_other_session(session, id, provider));
            if !foreign {
                return Some(provider.clone());
            }
        }
        self.providers.get(id).cloned()
    }

    /// Test seam: resolve a provider exactly like the request path
    /// ([`Self::stream_resolving_auth`]) does. Used to pin that a subagent
    /// child's teardown restores the parent's dynamic provider for the
    /// parent's next model request (SNAP6 P1-1).
    #[doc(hidden)]
    pub fn provider_box_for_test(&self, id: &str) -> Option<ProviderBox> {
        self.provider_box(id)
    }

    /// Test seam: resolve a provider as a specific live session's request /
    /// `/login` / credential refresh would (SNAP8 P2-1).
    #[doc(hidden)]
    pub fn provider_box_for_session_for_test(
        &self,
        session: &ProviderSessionKey,
        id: &str,
    ) -> Option<ProviderBox> {
        self.provider_box_for(Some(session), id)
    }

    /// Record one provider in a session's dynamic overlay. The process-shared
    /// map is left untouched: the session-aware paths see this entry first,
    /// while session-aware lookups for other sessions skip the shared entries
    /// this session owns.
    pub fn register_session_dynamic_provider(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        provider: &ProviderBox,
    ) {
        self.register_session_dynamic_provider_inner(session, id, provider, false);
    }

    /// [`Self::register_session_dynamic_provider`] for the per-prompt
    /// definition sync. The id is recorded as sync-owned so a later full pass
    /// can drop it when the definition disappears without touching native
    /// service entries in the same overlay.
    pub fn record_session_sync_dynamic_provider(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        provider: &ProviderBox,
    ) {
        self.register_session_dynamic_provider_inner(session, id, provider, true);
    }

    fn register_session_dynamic_provider_inner(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        provider: &ProviderBox,
        sync_owned: bool,
    ) {
        self.note_session_dynamic_owner(session, id, provider);
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        let overlay = overlays
            .entry(session.clone())
            .or_insert_with(|| SessionDynamicProviders {
                session: session.session.clone(),
                providers: BTreeMap::new(),
                sync_ids: std::collections::BTreeSet::new(),
            });
        overlay.providers.insert(id.to_owned(), provider.clone());
        if sync_owned {
            overlay.sync_ids.insert(id.to_owned());
        }
    }

    /// Remove one id from a session's dynamic overlay (service/provider
    /// unregister).
    /// Remove a session overlay entry only while it is still `installed`.
    /// A native service unregistering its runtime JSON registration must not
    /// delete the session sync's own provider for the same id.
    pub fn remove_session_dynamic_provider_if_installed(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        installed: &std::sync::Weak<dyn Provider>,
    ) {
        let Some(installed) = installed.upgrade() else {
            return;
        };
        self.remove_session_dynamic_provider_if(session, id, |current| {
            Arc::ptr_eq(current, &installed)
        });
    }

    fn remove_session_dynamic_provider_if(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        matches: impl FnOnce(&ProviderBox) -> bool,
    ) {
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        if let Some(overlay) = overlays.get_mut(session) {
            if overlay.providers.get(id).is_some_and(matches) {
                overlay.providers.remove(id);
                overlay.sync_ids.remove(id);
            }
            if overlay.providers.is_empty() {
                overlays.remove(session);
            }
        }
    }

    /// Drop every dynamic overlay entry a session installed (session
    /// teardown).
    pub fn clear_session_dynamic_providers(&self, session: &ProviderSessionKey) {
        self.clear_session_dynamic_owners(session);
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        overlays.remove(session);
    }

    /// Keep only the ids a completed sync pass installed. Called after a
    /// fully-applied non-live pass, so a definition removed from the plugin
    /// registry no longer shadows the static/global fallback.
    pub fn retain_session_dynamic_providers(&self, session: &ProviderSessionKey, keep: &[String]) {
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        let Some(overlay) = overlays.get_mut(session) else {
            return;
        };
        overlay
            .providers
            .retain(|id, _| !overlay.sync_ids.contains(id) || keep.iter().any(|kept| kept == id));
        overlay
            .sync_ids
            .retain(|id| keep.iter().any(|kept| kept == id));
        if overlay.providers.is_empty() {
            overlays.remove(session);
        }
    }

    /// One session's dynamic provider for `id`, when its overlay is live.
    pub fn session_dynamic_provider(
        &self,
        session: &ProviderSessionKey,
        id: &str,
    ) -> Option<ProviderBox> {
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        overlays
            .get(session)
            .and_then(|overlay| overlay.providers.get(id))
            .cloned()
    }

    /// Every id this session currently overlays.
    fn session_dynamic_ids(&self, session: &ProviderSessionKey) -> Vec<String> {
        let mut overlays = self
            .session_dynamic
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic(&mut overlays);
        overlays
            .get(session)
            .map(|overlay| overlay.providers.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Remember that `session` wrote `provider` into the process-shared
    /// dynamic map. The exact allocation is recorded so a later external
    /// overwrite invalidates the record instead of hiding that entry.
    pub fn note_session_dynamic_owner(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        provider: &ProviderBox,
    ) {
        let mut owners = self
            .session_dynamic_owners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic_owners(&mut owners);
        owners.insert(
            id.to_owned(),
            SessionDynamicOwner {
                session: session.session.clone(),
                provider: Arc::downgrade(provider),
            },
        );
    }

    /// Whether the shared dynamic entry for `id` is currently owned by a
    /// different live session. External/registry-wide overwrites leave the
    /// owner record stale (dead weak or a different allocation), which keeps
    /// them visible to every session.
    fn dynamic_owned_by_other_session(
        &self,
        session: &ProviderSessionKey,
        id: &str,
        current: &ProviderBox,
    ) -> bool {
        let mut owners = self
            .session_dynamic_owners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_live_session_dynamic_owners(&mut owners);
        let Some(owner) = owners.get(id) else {
            return false;
        };
        if owner.session.strong_count() == 0
            || std::sync::Weak::ptr_eq(&owner.session, &session.session)
        {
            return false;
        }
        owner
            .provider
            .upgrade()
            .is_some_and(|installed| Arc::ptr_eq(&installed, current))
    }

    fn clear_session_dynamic_owners(&self, session: &ProviderSessionKey) {
        let mut owners = self
            .session_dynamic_owners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|_, owner| {
            owner.session.strong_count() > 0
                && !std::sync::Weak::ptr_eq(&owner.session, &session.session)
        });
    }

    /// The dynamic (extension/JSON) overlay entry currently installed for
    /// `id`, if any. A session-owned registration captures the allocation it
    /// is about to displace so teardown can restore it when parent and child
    /// share this registry (SNAP6's previous-entry pattern).
    pub fn dynamic_provider(&self, id: &str) -> Option<ProviderBox> {
        self.dynamic
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Register a provider (upsert by provider id). An in-flight refresh for
    /// the same id is superseded (upstream `setProvider`).
    pub fn set_provider(&mut self, provider: ProviderBox) {
        let id = provider.id().to_string();
        self.supersede_refresh(&id);
        self.providers.insert(id, provider);
    }

    /// Register a typed provider owned by one plugin-service binding.
    ///
    /// Registrations stack per id: the newest owner wins, and a
    /// re-registration by the same owner replaces that owner's slot instead of
    /// growing the stack. Unlike [`Self::set_provider`], this does not touch
    /// the static map, so a later sibling/parent registration is never
    /// mistaken for a static catalog entry. The returned box is the exact
    /// allocation stored in the table.
    ///
    /// An in-flight refresh for the same id is superseded, matching the other
    /// provider-registration paths.
    pub fn register_plugin_provider(&self, owner: u64, provider: ProviderBox) -> ProviderBox {
        self.register_plugin_provider_entry(owner, None, provider)
    }

    /// [`Self::register_plugin_provider`] for a session-owned service binding:
    /// a lookup made for a different session skips this entry while its owner
    /// is alive (SNAP8 P2-1: parent and child/siblings never see each other's
    /// typed providers).
    pub fn register_plugin_provider_for_session(
        &self,
        owner: u64,
        session: &ProviderSessionKey,
        provider: ProviderBox,
    ) -> ProviderBox {
        self.register_plugin_provider_entry(owner, Some(session.clone()), provider)
    }

    fn register_plugin_provider_entry(
        &self,
        owner: u64,
        session: Option<ProviderSessionKey>,
        provider: ProviderBox,
    ) -> ProviderBox {
        let id = provider.id().to_string();
        self.supersede_refresh(&id);
        let mut entries = self
            .plugin_owned
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slots = entries.entry(id).or_default();
        if let Some(slot) = slots.iter_mut().find(|entry| entry.owner == owner) {
            slot.session = session;
            slot.provider = provider.clone();
        } else {
            slots.push(PluginProviderEntry {
                owner,
                session,
                provider: provider.clone(),
            });
        }
        provider
    }

    /// Remove one owner's typed registration for `id`.
    ///
    /// Only the named owner's slot is removed: a parent/sibling registration
    /// of the same id (another owner, or a later re-registration by this
    /// owner) is left untouched. Returns whether an entry was removed.
    pub fn unregister_plugin_provider(&self, owner: u64, id: &str) -> bool {
        let mut entries = self
            .plugin_owned
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(slots) = entries.get_mut(id) else {
            return false;
        };
        let before = slots.len();
        slots.retain(|entry| entry.owner != owner);
        let removed = slots.len() != before;
        if slots.is_empty() {
            entries.remove(id);
        }
        removed
    }

    /// Remove every typed registration installed by `owner` (session/service
    /// teardown). Returns the number of entries removed.
    pub fn unregister_plugin_provider_owner(&self, owner: u64) -> usize {
        let mut entries = self
            .plugin_owned
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut removed = 0;
        entries.retain(|_, slots| {
            let before = slots.len();
            slots.retain(|entry| entry.owner != owner);
            removed += before - slots.len();
            !slots.is_empty()
        });
        removed
    }

    /// The typed provider currently winning for `id`, when one is registered.
    pub fn plugin_provider(&self, id: &str) -> Option<ProviderBox> {
        self.plugin_owned
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .and_then(|entries| entries.last())
            .map(|entry| entry.provider.clone())
    }

    /// Register a typed native provider-auth hook (login/refresh/logout) for
    /// a provider id.
    ///
    /// This is the non-plugin registration path: a provider implementation
    /// assembled outside a plugin context can install the same seam the live
    /// `ProviderService` exposes. Registration is process-wide and last-wins;
    /// [`crate::ai::auth::login_and_store`] /
    /// [`crate::ai::auth::refresh_stored_oauth_credential`] consult it before
    /// the builtin or JS flow.
    pub fn register_auth_hooks(
        &self,
        provider_id: &str,
        hooks: Arc<dyn crate::plugins::services::ProviderAuthHooks>,
    ) {
        crate::plugins::services::provider_auth_hook_registry().register(provider_id, hooks);
    }

    /// Remove the native auth hook for a provider id.
    pub fn unregister_auth_hooks(&self, provider_id: &str) -> bool {
        crate::plugins::services::provider_auth_hook_registry().unregister(provider_id)
    }

    /// The native auth hook registered for a provider id, when any.
    pub fn auth_hooks(
        &self,
        provider_id: &str,
    ) -> Option<Arc<dyn crate::plugins::services::ProviderAuthHooks>> {
        crate::plugins::services::provider_auth_hook_registry().get(provider_id)
    }

    /// All registered providers (plugin-owned typed entries first, then
    /// dynamic/extension providers, then the static catalog).
    pub fn providers(&self) -> Vec<ProviderBox> {
        let plugin_owned = self
            .plugin_owned
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plugin_winners: BTreeMap<String, ProviderBox> = plugin_owned
            .iter()
            .filter_map(|(id, entries)| {
                entries
                    .last()
                    .map(|entry| (id.clone(), entry.provider.clone()))
            })
            .collect();
        let dynamic = self
            .dynamic
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dynamic_ids: std::collections::HashSet<String> = dynamic
            .values()
            .map(|provider| provider.id().to_owned())
            .collect();
        let mut providers = plugin_winners.values().cloned().collect::<Vec<_>>();
        // A dynamic/extension registration overrides the static catalog entry
        // for the same id; returning both would duplicate every model in
        // `get_models`/`get_available` and let the stale static entry win some
        // lookups. Plugin-owned typed entries outrank both.
        providers.extend(
            dynamic
                .values()
                .filter(|provider| !plugin_winners.contains_key(provider.id()))
                .cloned(),
        );
        providers.extend(
            self.providers
                .iter()
                .filter(|(id, _)| {
                    !plugin_winners.contains_key(id.as_str()) && !dynamic_ids.contains(id.as_str())
                })
                .map(|(_, provider)| provider.clone()),
        );
        providers
    }

    /// All models from all providers (best-effort). Virtual overlay entries
    /// are appended per provider (upstream `withVirtualModels`).
    pub fn get_models(&self) -> Vec<Model> {
        let mut models = Vec::new();
        for provider in self.providers().iter() {
            models.extend(provider.get_models());
        }
        for registration in self.virtual_models.all() {
            if !models
                .iter()
                .any(|model| model.provider == registration.provider && model.id == registration.id)
            {
                let physical = self
                    .get_physical_model(&registration.physical.provider, &registration.physical.id);
                models.push(registration.catalog_model(physical.as_ref()));
            }
        }
        models
    }

    /// Models from a single provider.
    pub fn get_provider_models(&self, provider_id: &str) -> Vec<Model> {
        match self.provider_box(provider_id) {
            Some(provider) => provider.get_models(),
            None => Vec::new(),
        }
    }

    /// [`Self::get_provider_models`] for one session: the provider is
    /// resolved through the session overlay and its session-tagged typed
    /// entries first, so parent and child registering the same provider id
    /// with different model ids each see their own catalog (SNAP9
    /// P2-S8-3).
    pub fn get_provider_models_for_session(
        &self,
        session: &ProviderSessionKey,
        provider_id: &str,
    ) -> Vec<Model> {
        match self.provider_box_for(Some(session), provider_id) {
            Some(provider) => provider.get_models(),
            None => Vec::new(),
        }
    }

    /// All models of every type from every provider, or from one provider
    /// (upstream `Models.getAllModels`, sync + best-effort). Virtual overlay
    /// entries are appended like [`Self::get_models`].
    pub fn get_all_models(&self, provider_id: Option<&str>) -> Vec<Model> {
        if let Some(provider_id) = provider_id {
            return self
                .provider_box(provider_id)
                .map(|provider| provider.get_all_models())
                .unwrap_or_default();
        }
        let mut models = Vec::new();
        for provider in self.providers().iter() {
            models.extend(provider.get_all_models());
        }
        for registration in self.virtual_models.all() {
            if !models
                .iter()
                .any(|model| model.provider == registration.provider && model.id == registration.id)
            {
                let physical = self
                    .get_physical_model(&registration.physical.provider, &registration.physical.id);
                models.push(registration.catalog_model(physical.as_ref()));
            }
        }
        models
    }

    /// Runtime model lookup against last-known lists.
    pub fn get_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        // Virtual overlay first: a virtual model hides a physical chat model
        // with the same id (upstream `withVirtualModels`).
        if let Some(registration) = self.virtual_models.get(provider_id, model_id) {
            let physical =
                self.get_physical_model(&registration.physical.provider, &registration.physical.id);
            return Some(registration.catalog_model(physical.as_ref()));
        }
        self.get_provider_models(provider_id)
            .into_iter()
            .find(|m| m.id == model_id)
    }

    /// [`Self::get_model`] for one session: the existence/catalog check is
    /// made against the session's own provider allocation, not the
    /// process-shared last writer. A native `ProviderService::complete`
    /// called from the parent must not report the child's different model id
    /// as "unknown model" (SNAP9 P2-S8-3).
    pub fn get_model_for_session(
        &self,
        session: &ProviderSessionKey,
        provider_id: &str,
        model_id: &str,
    ) -> Option<Model> {
        // Virtual models are registry-wide catalog entries (not session
        // registrations), so keep the same overlay precedence as
        // `get_model`; only the physical provider lookup is session-scoped.
        if let Some(registration) = self.virtual_models.get(provider_id, model_id) {
            let physical =
                self.get_physical_model(&registration.physical.provider, &registration.physical.id);
            return Some(registration.catalog_model(physical.as_ref()));
        }
        self.get_provider_models_for_session(session, provider_id)
            .into_iter()
            .find(|m| m.id == model_id)
    }

    /// Register a virtual model (upsert by `(provider, id)`; upstream
    /// `registerVirtualModel`). Returns `Err` when the definition is invalid
    /// or its id belongs to a physical model of that provider.
    pub fn register_virtual_model(
        &self,
        registration: crate::ai::virtual_::VirtualModelRegistration,
    ) -> Result<(), String> {
        let existing = self
            .get_provider_models(&registration.provider)
            .into_iter()
            .find(|model| model.id == registration.id);
        if existing.is_some_and(|model| !crate::ai::virtual_::is_virtual_model(&model)) {
            return Err(format!(
                "virtual model {}/{id} conflicts with a physical model.",
                registration.provider,
                id = registration.id
            ));
        }
        self.virtual_models.register(registration)
    }

    /// Remove a virtual model (upstream `unregisterVirtualModel`). Returns
    /// whether one was registered.
    pub fn unregister_virtual_model(&self, provider: &str, id: &str) -> bool {
        self.virtual_models.unregister(provider, id)
    }

    /// Every registered virtual model, in registration-key order.
    pub fn virtual_models(&self) -> Vec<crate::ai::virtual_::VirtualModelRegistration> {
        self.virtual_models.all()
    }

    /// The virtual-model overlay registry.
    pub fn virtual_model_registry(&self) -> &crate::ai::virtual_::VirtualModelRegistry {
        &self.virtual_models
    }

    /// A catalog model that is not virtual (upstream `getPhysicalModel`).
    /// Virtual overlay entries never come back.
    pub fn get_physical_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        self.get_provider_models(provider_id)
            .into_iter()
            .find(|m| m.id == model_id)
            .filter(|model| !crate::ai::virtual_::is_virtual_model(model))
    }

    /// Resolve provider-scoped auth for a model request.
    ///
    /// Precedence (upstream `auth/resolve.ts`): a credential stored in
    /// `auth.json` owns the provider. A stored OAuth credential resolves
    /// through the provider's OAuth flow, refreshing inside the store lock when
    /// it expires soon; a stored api-key credential resolves through the
    /// provider's api-key auth; a stored credential without a matching handler
    /// is unconfigured and does NOT fall back to ambient environment values.
    /// Only a missing credential falls back to ambient sources.
    ///
    /// Resolves to `Err` when the provider is unknown, or to `Ok(None)` when
    /// the provider is unconfigured.
    pub async fn get_auth(&self, model: &Model) -> AiResult<Option<pir_ai_types::AuthResult>> {
        self.resolve_auth(model, None).await
    }

    /// [`Self::get_auth`] for one session: the provider is resolved through
    /// the session overlay first, so a child/sibling that overwrote the shared
    /// dynamic map cannot change which OAuth flow (and extension runtime) a
    /// parent request refreshes (SNAP8 P2-1).
    pub async fn get_auth_for_session(
        &self,
        session: &ProviderSessionKey,
        model: &Model,
    ) -> AiResult<Option<pir_ai_types::AuthResult>> {
        self.resolve_auth_for(Some(session), model, None).await
    }

    /// [`Self::get_auth`] with the request's explicit api-key override
    /// (upstream `AuthResolutionOverrides.apiKey`): an override resolves
    /// through the provider's api-key auth and BYPASSES the stored credential,
    /// so a `--api-key`/models.json key keeps working even when `auth.json`
    /// holds an expired OAuth entry for the same provider.
    async fn resolve_auth(
        &self,
        model: &Model,
        api_key_override: Option<&str>,
    ) -> AiResult<Option<pir_ai_types::AuthResult>> {
        self.resolve_auth_for(None, model, api_key_override).await
    }

    /// [`Self::resolve_auth`] with an optional requester session used for
    /// provider-box resolution.
    async fn resolve_auth_for(
        &self,
        session: Option<&ProviderSessionKey>,
        model: &Model,
        api_key_override: Option<&str>,
    ) -> AiResult<Option<pir_ai_types::AuthResult>> {
        let Some(provider) = self.provider_box_for(session, &model.provider) else {
            return Err(AiError::UnknownProvider(model.provider.clone()));
        };
        if let Some(key) = api_key_override.filter(|key| !key.trim().is_empty()) {
            if !provider.api_key_auth().is_empty() {
                let credential = pir_ai_types::ApiKeyCredential::new(Some(key.to_string()));
                return resolve_provider_auth(
                    provider.as_ref(),
                    Some(&pir_ai_types::Credential::ApiKey(credential)),
                    self.auth_context.as_ref(),
                )
                .await;
            }
        }
        let Some(storage) = &self.auth_storage else {
            let credential = self.credentials.read(&model.provider)?;
            return resolve_provider_auth(
                provider.as_ref(),
                credential.as_ref(),
                self.auth_context.as_ref(),
            )
            .await;
        };
        match storage.read_stored(&model.provider)? {
            Some(crate::ai::auth::StoredCredential::OAuth(credential)) => {
                // A stored credential without a matching handler stays
                // unconfigured: no silent env fallback (upstream resolve.ts).
                let Some(flow) = provider.oauth_flow() else {
                    return Ok(None);
                };
                let credential = crate::ai::auth::resolve::resolve_oauth_credential_for_session(
                    session,
                    storage.clone(),
                    &model.provider,
                    flow.clone(),
                    credential,
                )
                .await?;
                let auth = flow.to_auth(&credential).map_err(|error| {
                    AiError::Authentication(format!(
                        "OAuth auth derivation failed for {}: {error}",
                        model.provider
                    ))
                })?;
                Ok(Some(pir_ai_types::AuthResult {
                    auth,
                    env: None,
                    source: Some("OAuth".to_string()),
                }))
            }
            Some(crate::ai::auth::StoredCredential::ApiKey(credential)) => {
                resolve_provider_auth(
                    provider.as_ref(),
                    Some(&pir_ai_types::Credential::ApiKey(credential)),
                    self.auth_context.as_ref(),
                )
                .await
            }
            None => {
                resolve_provider_auth(provider.as_ref(), None, self.auth_context.as_ref()).await
            }
        }
    }

    /// Run a provider forwarding body on a spawned task, turning a panic into a
    /// terminal `Error` event on `producer`.
    ///
    /// Every `stream*` entry point below bridges the provider's inner stream to
    /// the outer `AssistantMessageEventStream` the agent loop consumes, and does
    /// it from a detached `tokio::spawn`. Two things make a bare spawn unsafe:
    ///
    /// - The `JoinHandle` is dropped, so a panic is unobserved.
    /// - Abandonment is signalled only by dropping the last CONSUMER handle
    ///   (`AssistantMessageEventStream`'s `Drop`). A panicking producer never
    ///   drops a consumer and never calls `end`, so a consumer parked in
    ///   `next()` waits forever: `request_timeout` is `None` here and the
    ///   agent loop's `while let Some(event) = stream.next().await` has no
    ///   deadline of its own.
    ///
    /// Catching the unwind and pushing an error event before `end` guarantees the
    /// consumer observes a terminal event exactly like a provider setup failure
    /// does.
    fn spawn_isolated_forwarder<F>(
        producer: AssistantMessageEventStream,
        panic_model: Model,
        body: F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(async move {
            use futures_util::FutureExt;
            if let Err(payload) = std::panic::AssertUnwindSafe(body).catch_unwind().await {
                let message = crate::agent::tool_execution::panic_payload_message(payload.as_ref());
                tracing::error!(panic = %message, "provider forwarding task panicked; ending the stream");
                producer.push(AssistantMessageEventStream::error_event(
                    ErrorReason::Error,
                    error_message(
                        &panic_model,
                        &format!("Provider stream task panicked: {message}"),
                    ),
                ));
                producer.end(None);
            }
        });
    }

    /// Stream a model request through its provider.
    ///
    /// Auth is resolved asynchronously before dispatch; auth or provider
    /// failures are encoded as an `Error` event on the returned stream so
    /// callers never see a thrown error from this method.
    ///
    /// The forwarding task runs through [`Self::spawn_isolated_forwarder`], so a
    /// panic inside it becomes a terminal error event instead of leaving the
    /// consumer parked in `stream.next()` forever.
    pub fn stream(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let context = context.into();
        let outer = AssistantMessageEventStream::new();
        // A producer handle (not a consumer clone): the forwarding task must
        // not keep the outer stream "consumed" on its own behalf, otherwise a
        // consumer that abandons the stream is unobservable and this task (and
        // the provider body read loop behind it) would park in `push_await`
        // forever. With a producer handle the task stops as soon as the last
        // consumer handle drops.
        let outer_events = outer.producer();
        let self_ = self.clone();
        let dispatch_model = model.clone();
        // Upstream `observeModelRequest(model, options, false)`: the request
        // span is started when the logical request is issued, before auth
        // resolution and provider setup. `None` when no telemetry span was
        // supplied, so the disabled path allocates nothing and every per-event
        // hook below is one `Option` check.
        let mut observer = ModelRequestObserver::start(&dispatch_model, &options);
        let trace_context = observer
            .as_ref()
            .map(|observer| observer.span.trace_context().clone());

        Self::spawn_isolated_forwarder(
            outer_events.producer(),
            dispatch_model.clone(),
            async move {
                match self_
                    .resolve_and_dispatch(model, context, options, trace_context.as_ref())
                    .await
                {
                    Ok(inner) => {
                        let cost_model = dispatch_model.clone();
                        let mut inner = std::pin::pin!(inner);
                        // Accumulate the deltas, so the terminal message of a
                        // failed/aborted stream keeps the content the provider had
                        // already streamed (see [`StreamedContent`]).
                        let mut streamed = StreamedContent::default();
                        while let Some(event) = inner.next().await {
                            streamed.observe(&event);
                            let event = apply_model_cost(&cost_model, streamed.finalize(event));
                            if let Some(observer) = observer.as_mut() {
                                observer.observe(&event);
                            }
                            // Producer backpressure: a slow consumer parks this
                            // forwarding task (and, through the provider's body
                            // read loop, the network) instead of letting the outer
                            // queue retain frozen snapshots without bound.
                            // `false` means every consumer handle is gone: stop
                            // forwarding instead of parking forever, and terminate
                            // the inner stream so ITS producer (the transport body
                            // read loop) is released too rather than left parked on
                            // a queue nobody drains any more.
                            if !outer_events.push_await(event).await {
                                inner.as_mut().end(None);
                                break;
                            }
                        }
                        // A stream that ended without a terminal event still ends
                        // its span (upstream `observeResult(undefined)`).
                        if let Some(observer) = observer.as_mut() {
                            observer.finish();
                        }
                        outer_events.end(None);
                    }
                    Err(boxed) => {
                        let (message, reason) = *boxed;
                        let event =
                            AssistantMessageEventStream::error_event(reason, message.clone());
                        // Setup failures are part of the logical request: observe
                        // the terminal error like upstream's lazyStream catch path.
                        if let Some(observer) = observer.as_mut() {
                            observer.observe(&event);
                            observer.finish();
                        }
                        outer_events.push(event);
                        outer_events.end(Some(Arc::new(message)));
                    }
                }
            },
        );

        outer
    }

    /// Stream a model request directly through the registered provider.
    ///
    /// This is intended for locally configured providers (for example Ollama)
    /// whose endpoint is intentionally keyless. Hosted requests should use
    /// [`Self::stream`], which enforces the normal auth resolver.
    pub fn stream_unchecked(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let context = context.into();
        let outer = AssistantMessageEventStream::new();
        // Producer handle, not a consumer clone: see `stream` above — an
        // abandoned consumer must stop this task instead of parking it.
        let output = outer.producer();
        let mut observer = ModelRequestObserver::start(&model, &options);
        let trace_context = observer
            .as_ref()
            .map(|observer| observer.span.trace_context().clone());
        let Some(provider) = self.provider_box(&model.provider) else {
            let event = AssistantMessageEventStream::error_event(
                ErrorReason::Error,
                error_message(&model, &format!("Unknown provider: {}", model.provider)),
            );
            if let Some(observer) = observer.as_mut() {
                observer.observe(&event);
                observer.finish();
            }
            output.push(event);
            return outer;
        };
        let self_ = self.clone();
        Self::spawn_isolated_forwarder(output.producer(), model.clone(), async move {
            let mut options = options;
            match self_
                .assemble_dispatch_headers(provider.as_ref(), &model, &options, None)
                .await
            {
                Ok(headers) => options.headers = headers,
                Err(boxed) => {
                    let (message, reason) = *boxed;
                    let event = AssistantMessageEventStream::error_event(reason, message.clone());
                    if let Some(observer) = observer.as_mut() {
                        observer.observe(&event);
                        observer.finish();
                    }
                    output.push(event);
                    output.end(Some(Arc::new(message)));
                    return;
                }
            }
            options.headers = inject_trace_headers(options.headers, trace_context.as_ref());
            let mut inner = provider.stream_shared(&model, context, options);
            // Same terminal-message alignment as [`Self::stream`]: a failed or
            // aborted stream keeps the content it had already streamed.
            let mut streamed = StreamedContent::default();
            while let Some(event) = inner.next().await {
                streamed.observe(&event);
                let event = apply_model_cost(&model, streamed.finalize(event));
                if let Some(observer) = observer.as_mut() {
                    observer.observe(&event);
                }
                // `false`: every consumer handle is gone — drop the rest of the
                // stream rather than parking this task forever; terminating the
                // inner stream releases its producer the same way.
                if !output.push_await(event).await {
                    inner.end(None);
                    return;
                }
            }
            if let Some(observer) = observer.as_mut() {
                observer.finish();
            }
            if !output.is_done() {
                output.end(None);
            }
        });
        outer
    }

    /// Stream a request through its provider, resolving auth when one is
    /// configured but NOT requiring it.
    ///
    /// This is the agent session's request path (upstream `agent-session.ts`
    /// calls `getAuth` and streams regardless of the result): a credential in
    /// `auth.json` (OAuth or api key), a models.json `apiKey`, or ambient env
    /// auth is merged into the request; a provider with no credential at all
    /// still dispatches keyless, which is what local servers and scripted
    /// providers need. Auth resolution FAILURES (an expired OAuth credential
    /// that cannot refresh) are encoded as an `Error` event, like
    /// [`Self::stream`].
    ///
    /// Unlike [`Self::stream`], an unconfigured provider is not an error: the
    /// request goes out without auth and the endpoint decides.
    pub fn stream_resolving_auth(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.stream_resolving_auth_for(None, model, context, options)
    }

    /// [`Self::stream_resolving_auth`] for one session: provider lookup and
    /// the auth-resolution step that may refresh an OAuth credential both use
    /// the session overlay (SNAP8 P2-1).
    ///
    /// Every request through this entry carries the model-derived simple
    /// options: upstream's agent loop and compaction both call
    /// `models.streamSimple` / `completeSimple` (`sdk.ts:422`,
    /// `compaction.ts:636`), whose `buildBaseOptions` always resolves
    /// `maxTokens: clampMaxTokensToContext(model, context, options?.maxTokens
    /// ?? model.maxTokens)` (`simple-options.ts:78-84`). Applying it here — the
    /// session's single dispatch seam — makes the summarizer budget fit the
    /// window the compaction just decided to relieve, and fills the adapter's
    /// `max_output_tokens` / `max_completion_tokens` for every host (TUI, RPC,
    /// print, compaction, cache warming). The clamp only lowers the budget, so
    /// a caller that already resolved a smaller one keeps it.
    pub fn stream_resolving_auth_for(
        &self,
        session: Option<&ProviderSessionKey>,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let session = session.cloned();
        let context = context.into();
        let options = simple_stream_options_for_context(&model, &context, options);
        let outer = AssistantMessageEventStream::new();
        let output = outer.producer();
        let mut observer = ModelRequestObserver::start(&model, &options);
        let trace_context = observer
            .as_ref()
            .map(|observer| observer.span.trace_context().clone());
        let Some(provider) = self.provider_box_for(session.as_ref(), &model.provider) else {
            let event = AssistantMessageEventStream::error_event(
                ErrorReason::Error,
                error_message(&model, &format!("Unknown provider: {}", model.provider)),
            );
            if let Some(observer) = observer.as_mut() {
                observer.observe(&event);
                observer.finish();
            }
            output.push(event);
            return outer;
        };
        let self_ = self.clone();
        Self::spawn_isolated_forwarder(output.producer(), model.clone(), async move {
            let (request_model, options) = match self_
                .resolve_auth_for(session.as_ref(), &model, options.api_key.as_deref())
                .await
            {
                Ok(Some(auth)) => merge_resolved_auth(model.clone(), options, auth),
                Ok(None) => (model.clone(), options),
                Err(error) => {
                    let event = AssistantMessageEventStream::error_event(
                        ErrorReason::Error,
                        error_message(&model, &error.user_message()),
                    );
                    if let Some(observer) = observer.as_mut() {
                        observer.observe(&event);
                        observer.finish();
                    }
                    output.push(event);
                    return;
                }
            };
            let mut options = options;
            match self_
                .assemble_dispatch_headers(provider.as_ref(), &request_model, &options, None)
                .await
            {
                Ok(headers) => options.headers = headers,
                Err(boxed) => {
                    let (message, reason) = *boxed;
                    let event = AssistantMessageEventStream::error_event(reason, message.clone());
                    if let Some(observer) = observer.as_mut() {
                        observer.observe(&event);
                        observer.finish();
                    }
                    output.push(event);
                    return;
                }
            }
            options.headers = inject_trace_headers(options.headers, trace_context.as_ref());
            let mut inner = provider.stream_shared(&request_model, context, options);
            // Same terminal-message alignment as [`Self::stream`]: a failed or
            // aborted stream keeps the content it had already streamed.
            let mut streamed = StreamedContent::default();
            while let Some(event) = inner.next().await {
                streamed.observe(&event);
                let event = apply_model_cost(&model, streamed.finalize(event));
                if let Some(observer) = observer.as_mut() {
                    observer.observe(&event);
                }
                if !output.push_await(event).await {
                    inner.end(None);
                    return;
                }
            }
            if let Some(observer) = observer.as_mut() {
                observer.finish();
            }
            if !output.is_done() {
                output.end(None);
            }
        });
        outer
    }
    ///
    /// Drains the event stream while waiting
    /// ([`AssistantMessageEventStream::drain_and_result`]): this consumer only
    /// wants the final message, and with a bounded queue a consumer that never
    /// pops an event would park the producer forever.
    pub async fn complete(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AiResult<Arc<AssistantMessage>> {
        let stream = self.stream(model, context, options);
        stream
            .drain_and_result()
            .await
            .ok_or(AiError::StreamNotTerminated)
    }

    /// Simple stream entry point (upstream `Models.streamSimple`,
    /// models.ts:929-939): applies the model-derived simple defaults
    /// ([`simple_stream_options`]) and streams through the normal auth path.
    pub fn stream_simple(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let context = context.into();
        let options = simple_stream_options_for_context(&model, &context, options);
        self.stream(model, context, options)
    }

    /// Simple completion (upstream `Models.completeSimple`, models.ts:941-948):
    /// [`Self::stream_simple`] drained to its terminal message.
    pub async fn complete_simple(
        &self,
        model: Model,
        context: impl Into<Arc<Context>>,
        options: StreamOptions,
    ) -> AiResult<Arc<AssistantMessage>> {
        let stream = self.stream_simple(model, context, options);
        stream
            .drain_and_result()
            .await
            .ok_or(AiError::StreamNotTerminated)
    }

    async fn resolve_and_dispatch(
        &self,
        model: Model,
        context: Arc<Context>,
        options: StreamOptions,
        trace_context: Option<&TraceContext>,
    ) -> Result<AssistantMessageEventStream, Box<(AssistantMessage, ErrorReason)>> {
        // Dispatch span (upstream `TelemetryContext.startSpan` around provider
        // dispatch): carries the resolved provider/model/api identity. The span
        // covers auth resolution and header merging only — stream consumption
        // stays span-free to avoid per-event noise.
        let span = tracing::info_span!(
            "provider.dispatch",
            provider = %model.provider,
            model = %model.id,
            api = %model.api
        );
        self.resolve_and_dispatch_in_span(model, context, options, trace_context)
            .instrument(span)
            .await
    }

    /// Body of [`Self::resolve_and_dispatch`], executed inside the
    /// `provider.dispatch` span.
    async fn resolve_and_dispatch_in_span(
        &self,
        model: Model,
        context: Arc<Context>,
        options: StreamOptions,
        trace_context: Option<&TraceContext>,
    ) -> Result<AssistantMessageEventStream, Box<(AssistantMessage, ErrorReason)>> {
        let provider = self.provider_box(&model.provider).ok_or_else(|| {
            tracing::warn!(
                error = %format!("Unknown provider: {}", model.provider),
                "provider dispatch failed"
            );
            Box::new((
                error_message(&model, &format!("Unknown provider: {}", model.provider)),
                ErrorReason::Error,
            ))
        })?;

        let auth = match self.resolve_auth(&model, options.api_key.as_deref()).await {
            Ok(Some(auth)) => auth,
            Ok(None) => {
                tracing::warn!(
                    error = "provider is not configured",
                    "provider dispatch failed"
                );
                return Err(Box::new((
                    error_message(&model, "Provider is not configured"),
                    ErrorReason::Error,
                )));
            }
            Err(error) => {
                tracing::warn!(error = %error.user_message(), "provider dispatch failed");
                return Err(Box::new((
                    error_message(&model, &error.user_message()),
                    ErrorReason::Error,
                )));
            }
        };

        // Explicit request options win per-field. When the caller supplied an
        // explicit api key (models.json `apiKey`, `--api-key`, a stored key),
        // drop a resolved `Authorization` header from ambient bearer env vars
        // (`ANTHROPIC_AUTH_TOKEN`): the explicit key must be the credential
        // that wins, not a second header the provider may honor first.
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
        // Materialize the Cloudflare Workers AI / AI Gateway endpoint
        // placeholders from the resolved auth env, exactly like
        // `merge_resolved_auth` does for the non-strict streaming path: the
        // adapters send `model.base_url` verbatim, so an unresolved
        // `{CLOUDFLARE_ACCOUNT_ID}`/`{CLOUDFLARE_GATEWAY_ID}` would otherwise
        // reach the wire.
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

        // Provider/model/identity layers under the resolved auth headers and
        // the caller's explicit headers, then the models-level header
        // transform and trace propagation.
        let mut options = StreamOptions {
            api_key,
            env,
            ..options
        };
        options.headers = self
            .assemble_dispatch_headers(
                provider.as_ref(),
                &request_model,
                &options,
                auth_headers.as_ref(),
            )
            .await?;
        options.headers = inject_trace_headers(options.headers, trace_context);
        Ok(provider.stream_shared(&request_model, context, options))
    }

    /// Assemble the outgoing header set for one request from every layer:
    /// identity, provider-static, model-static, session/attribution, resolved
    /// auth headers, the caller's explicit headers, then the caller's header
    /// transform. Suppression markers (empty values) are preserved so the
    /// transport can drop the header.
    async fn assemble_dispatch_headers(
        &self,
        provider: &dyn Provider,
        model: &Model,
        options: &StreamOptions,
        auth_headers: Option<&ProviderHeaders>,
    ) -> Result<Option<ProviderHeaders>, Box<(AssistantMessage, ErrorReason)>> {
        let identity = ClientIdentity::merge(self.identity.as_ref(), options.identity.as_ref());
        let mut layers = ProviderHeaders::new();
        if let Some(identity) = identity.as_ref() {
            extend_headers(
                &mut layers,
                &pir_ai_types::identity_headers(&model.provider, &model.base_url, Some(identity)),
            );
        }
        if let Some(provider_headers) = provider.headers() {
            extend_headers(&mut layers, &provider_headers);
        }
        if let Some(model_headers) = model.headers.as_ref() {
            extend_headers(&mut layers, model_headers);
        }
        if let Some(session) = session_headers(model, options.session_id.as_deref()) {
            extend_headers(&mut layers, &session);
        }
        if identity.is_none() {
            // Prefer the setting the registry was built with; only a registry
            // constructed by hand (no agent dir of its own) re-reads the
            // process environment.
            let enabled = self
                .install_telemetry
                .unwrap_or_else(install_telemetry_enabled);
            if let Some(attribution) = default_attribution_headers(model, enabled) {
                extend_headers(&mut layers, &attribution);
            }
        }
        if let Some(auth_headers) = auth_headers {
            extend_headers(&mut layers, auth_headers);
        }
        if let Some(explicit) = options.headers.as_ref() {
            extend_headers(&mut layers, explicit);
        }
        let headers = if layers.is_empty() {
            None
        } else {
            Some(layers)
        };
        // Extension `before_provider_headers`: run on the caller/model/
        // provider layers BEFORE auth is applied, so handlers can add proxy or
        // attribution headers but never observe the resolved API key. This is
        // the per-request seam shared by prompts, compaction/branch summaries
        // and print.
        let headers = match options.hooks.before_provider_headers.as_ref() {
            Some(hook) => Some(hook(headers.unwrap_or_default()).await),
            None => headers,
        };
        let mut headers = apply_auth_header(
            model,
            headers,
            options.headers.as_ref(),
            options.api_key.as_deref(),
        );
        if let Some(transform) = options.transform_headers.hook() {
            let assembled = headers.take().unwrap_or_default();
            headers = Some(transform(assembled).await.map_err(|error| {
                Box::new((
                    error_message(model, &error.user_message()),
                    ErrorReason::Error,
                ))
            })?);
        }
        Ok(headers)
    }
}

mod registry_models;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use registry_models::*;
mod attribution;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use attribution::*;
mod telemetry;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use telemetry::*;
