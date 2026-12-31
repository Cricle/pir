//! Lazy handles for the built-in catalog providers.
//!
//! Registering the built-in catalog used to parse every embedded provider file
//! and build all 43 runtime providers (protocol adapters included) before a
//! single request or listing could start. A cold start that resolves one model
//! paid for the whole catalog: the parse of 43 JSON resources (~860 KB) and,
//! for each provider, a model-list copy plus an adapter per api id.
//!
//! [`LazyCatalogProvider`] defers all of it. `register_builtin_catalog`
//! registers one cheap handle per [`CATALOG_FILES`](super::catalog::CATALOG_FILES)
//! id; the provider's JSON resource is parsed on the first call that actually
//! needs it and shared process-wide through
//! [`load_provider_static`](super::catalog::load_provider_static); the
//! streaming entry (api adapters) is built only when that provider is asked to
//! stream. Consumers that enumerate the catalog (`--list-models`, the
//! extension-runtime model catalog, `list-models`) still see every provider and
//! model in the same order — they just pay the parse once per file.
//!
//! Everything observable is preserved: ids, display names, model lists and
//! their order, api-key auth methods, OAuth flows, credential model filtering
//! and the refresh capability all match the eagerly built
//! [`CatalogProviderEntry`](super::construction::CatalogProviderEntry) /
//! [`RadiusProvider`](super::radius::RadiusProvider) they replace.

use std::sync::{Arc, OnceLock};

use pir_ai_types::event_stream::AssistantMessageEventStream;
use pir_ai_types::{Context, Model, StreamOptions};

use crate::ai::auth::ApiKeyAuth;
use crate::ai::provider::{Provider, ProviderBox};

use super::catalog::{self, BuiltinProvider};
use super::construction;

/// The catalog provider whose runtime entry owns dynamic (refreshable) state.
///
/// Radius ships a baseline catalog but the gateway's account catalog replaces
/// it via refresh, so its provider — not the static entry — is the source of
/// truth for its model list.
const RADIUS_PROVIDER_ID: &str = "radius";

/// One lazily materialized built-in catalog provider.
pub struct LazyCatalogProvider {
    /// The [`catalog::CATALOG_FILES`] id (a `'static` declaration, so `id()`
    /// and the caches never copy it).
    provider_id: &'static str,
    /// The runtime provider (models + api adapters), built on first use.
    ///
    /// `Err` carries the catalog parse/construction error: registration cannot
    /// fail any more (nothing is parsed there), so a broken embedded resource
    /// surfaces on the first consumer instead — listings degrade to an empty
    /// model list and a stream request terminates with a typed error event.
    /// The embedded catalog is compile-time data validated by tests, so this
    /// arm only exists for a corrupted build.
    inner: OnceLock<Result<ProviderBox, String>>,
}

impl LazyCatalogProvider {
    /// The registration handle for one catalog provider id. Nothing is parsed
    /// or constructed here.
    pub fn new(provider_id: &'static str) -> Self {
        Self {
            provider_id,
            inner: OnceLock::new(),
        }
    }

    /// The parsed catalog entry (models + display name), shared process-wide.
    fn builtin(&self) -> Option<&'static BuiltinProvider> {
        catalog::load_provider_static(self.provider_id)
            .ok()
            .flatten()
    }

    /// The runtime provider, built on first use.
    fn inner(&self) -> &Result<ProviderBox, String> {
        self.inner.get_or_init(|| self.build_inner())
    }

    fn build_inner(&self) -> Result<ProviderBox, String> {
        let entry = self
            .builtin()
            .ok_or_else(|| format!("provider {} is missing from the catalog", self.provider_id))?;
        let provider = if self.provider_id == RADIUS_PROVIDER_ID {
            super::radius::RadiusProvider::from_catalog(entry)
        } else {
            construction::CatalogProviderEntry::from_catalog(entry)
        };
        provider.map_err(|error| error.to_string())
    }
}

impl Provider for LazyCatalogProvider {
    fn id(&self) -> &str {
        self.provider_id
    }

    fn name(&self) -> &str {
        match self.inner.get() {
            Some(Ok(provider)) => provider.name(),
            Some(Err(_)) => self.provider_id,
            // No models requested yet: the label must not force a full parse,
            // so read it from the display-name cache (or a name-only parse).
            None => catalog::provider_display_name(self.provider_id).unwrap_or(self.provider_id),
        }
    }

    fn get_models(&self) -> Vec<Model> {
        if self.provider_id == RADIUS_PROVIDER_ID {
            // Radius owns dynamic state; its provider is the source of truth.
            return match self.inner() {
                Ok(provider) => provider.get_models(),
                Err(_) => Vec::new(),
            };
        }
        // Listing reads the shared parsed entry: building the streaming entry
        // here would construct every api adapter (and copy the model list
        // again) for a call that only enumerates.
        match self.builtin() {
            Some(entry) => entry.models.clone(),
            None => Vec::new(),
        }
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        if self.provider_id == RADIUS_PROVIDER_ID {
            return match self.inner() {
                Ok(provider) => provider.api_key_auth(),
                Err(_) => Vec::new(),
            };
        }
        construction::catalog_api_key_auth(self.provider_id, self.name())
    }

    fn oauth_flow(&self) -> Option<crate::ai::auth::OAuthFlowBox> {
        if self.provider_id == RADIUS_PROVIDER_ID {
            // Radius's flow carries the resolved gateway, which only its
            // runtime provider knows.
            return match self.inner() {
                Ok(provider) => provider.oauth_flow(),
                Err(_) => None,
            };
        }
        crate::ai::auth::oauth_flow_for(self.provider_id, None)
    }

    /// Credential-specific availability (upstream `filterModels`). Answered
    /// without materializing the provider: the filter only inspects the
    /// provider id and the credential.
    fn filter_models(
        &self,
        models: Vec<Model>,
        credential: Option<&crate::ai::auth::StoredCredential>,
    ) -> Vec<Model> {
        construction::catalog_filter_models(self.provider_id, models, credential)
    }

    /// Only the Radius gateway entry refreshes its catalog; every other
    /// catalog provider is a static list. Answered statically so a registry
    /// wide refresh does not materialize all 43 providers to ask.
    fn supports_refresh(&self) -> bool {
        self.provider_id == RADIUS_PROVIDER_ID
    }

    fn refresh_models(
        &self,
        context: crate::ai::provider::RefreshModelsContext,
    ) -> Option<crate::ai::provider::ProviderFuture<pir_ai_types::error::AiResult<()>>> {
        if self.provider_id != RADIUS_PROVIDER_ID {
            return None;
        }
        match self.inner() {
            Ok(provider) => provider.refresh_models(context),
            Err(_) => None,
        }
    }

    fn stream(
        &self,
        model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        match self.inner() {
            Ok(provider) => provider.stream(model, context, options),
            Err(error) => construction::catalog_stream_error(
                model,
                format!(
                    "the built-in catalog for provider {} could not be loaded: {error}",
                    self.provider_id
                ),
            ),
        }
    }

    fn stream_shared(
        &self,
        model: &Model,
        context: Arc<Context>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        match self.inner() {
            Ok(provider) => provider.stream_shared(model, context, options),
            Err(error) => construction::catalog_stream_error(
                model,
                format!(
                    "the built-in catalog for provider {} could not be loaded: {error}",
                    self.provider_id
                ),
            ),
        }
    }

    /// Forwarded instead of left to the trait default: the entry it wraps may
    /// override the simple path (`RadiusProvider::stream_simple` applies its
    /// own thinking-budget derivation), and the wrapper must not change which
    /// implementation runs.
    fn stream_simple(
        &self,
        model: &Model,
        context: Arc<Context>,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        match self.inner() {
            Ok(provider) => provider.stream_simple(model, context, options),
            Err(error) => construction::catalog_stream_error(
                model,
                format!(
                    "the built-in catalog for provider {} could not be loaded: {error}",
                    self.provider_id
                ),
            ),
        }
    }
}
