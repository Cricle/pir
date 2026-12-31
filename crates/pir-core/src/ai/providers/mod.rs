//! Provider construction from pi's `~/.pi/agent/models.json` configuration
//! plus the built-in provider catalog.
//!
//! Two layers feed the registry, mirroring upstream precedence: the embedded
//! built-in catalog (`catalog` — one JSON resource per provider, upstream
//! ids/display names/base URLs) and user-configured custom endpoints
//! (`pi_config` — `~/.pi/agent/models.json`), whose entries win per provider
//! id via the registry's upsert order. `settings` holds the settings.json
//! snapshot, `config_value` resolves `$ENV`/`!command` credential templates,
//! `models_store` caches refreshed remote catalogs, `resolution` implements
//! the upstream model resolution order, and `construction` holds the
//! protocol-adapter selection shared by both.

use pir_ai_types::error::AiResult;

pub mod catalog;
pub mod config_value;
pub mod construction;
mod dynamic;
pub mod js_stream;
mod lazy;
pub mod models_store;
mod pi_config;
pub mod radius;
pub mod resolution;
mod settings;

pub use construction::CatalogProviderEntry;
pub use dynamic::{
    install_remote_catalog_overlays, install_remote_catalog_overlays_with,
    migrate_openrouter_chat_image_api, remote_catalog_initial_delay, remote_catalog_is_newer,
    DynamicProviderConfig, PersonalizeCatalog, RefreshFn, RegisterDynamicProvider,
    RegisterDynamicProviderShared, RemoteCatalogOverlay, RemoteCatalogOverlayConfig,
    REMOTE_CATALOG_DEFAULT_BASE_URL, REMOTE_CATALOG_MAX_BODY_BYTES,
    REMOTE_CATALOG_REFRESH_INTERVAL, REMOTE_CATALOG_REQUEST_TIMEOUT,
};
pub use js_stream::{
    js_virtual_route_callback, JsStreamProvider, RegisterJsStreamProviderShared,
    JS_ROUTE_HOOK_PREFIX, JS_STREAM_HOOK_PREFIX,
};
pub use lazy::LazyCatalogProvider;
pub use models_store::{
    read_models_store_entry, write_models_store_entry, FileModelsStore, InMemoryModelsStore,
    ModelsStore, ModelsStoreEntry,
};
pub use pi_config::{
    has_configured_auth, has_configured_auth_in, load_pi_config, load_pi_config_with,
    load_pi_config_with_in, load_pi_config_with_in_and_override, load_pi_config_with_settings,
    load_pi_environment, load_pi_environment_in, load_pi_environment_in_hermetic,
    load_pi_environment_in_with, load_pi_environment_with_settings, merge_pi_config,
    merge_pi_config_in, models_json_load_error, models_json_load_failures,
    parse_models_json_layer_at, parse_pi_config, record_models_json_load_error, strip_jsonc,
    take_models_json_load_error, take_models_json_load_warning, PiConfiguredModel, PiCostRates,
    PiEnvironment, PiModelConfig, PiModelsConfig, PiModelsJsonError, PiProviderConfig,
};
pub use radius::RadiusProvider;
pub use resolution::{
    default_model_per_provider, find_initial_model, resolve_cli_model, resolve_model_scope,
    ScopedModel,
};
pub use settings::{agent_dir, load_settings, load_settings_in, resolve_agent_dir_at};

/// Register every built-in catalog provider into the registry (upstream
/// `builtinModels()`). Returns the number of registered providers. models.json
/// entries keep winning: they are registered on top and dynamic/registry
/// lookup consults them through the normal upsert order.
///
/// Registration itself does no catalog work: each id in
/// [`catalog::CATALOG_FILES`] becomes a [`LazyCatalogProvider`] whose embedded
/// JSON resource is parsed on first use. A cold start that resolves one model
/// therefore parses one provider file instead of the whole 43-provider /
/// ~1700-model catalog; a consumer that enumerates the catalog still sees
/// every provider and model, in the same order.
pub fn register_builtin_catalog(
    registry: &mut crate::ai::provider::ProviderRegistry,
) -> AiResult<usize> {
    register_builtin_catalog_excluding(registry, |_| false)
}

/// [`register_builtin_catalog`] minus the providers the caller composes itself
/// (a `models.json` entry or the Claude Code anthropic bootstrap registers its
/// own provider for that id right after). The registry is keyed by provider id
/// (`BTreeMap`), so leaving an id out cannot change lookup or enumeration
/// order.
pub(crate) fn register_builtin_catalog_excluding(
    registry: &mut crate::ai::provider::ProviderRegistry,
    excluded: impl Fn(&str) -> bool,
) -> AiResult<usize> {
    let mut registered = 0;
    for (provider_id, _) in catalog::CATALOG_FILES {
        if excluded(provider_id) {
            continue;
        }
        registry.set_provider(std::sync::Arc::new(LazyCatalogProvider::new(provider_id)));
        registered += 1;
    }
    Ok(registered)
}
