use super::*;

/// Parse the `models` array of a `registerProvider` config into pir `Model`s.
/// Missing optional fields fall back to pir defaults (zero cost, text input,
/// 128k context, 16 384 output — upstream `provider-composer.ts:250-253`).
/// `samplingParams`, `samplingParamsByThinkingLevel` and `compat` are carried
/// onto the model (upstream `Model` fields), and non-positive
/// `contextWindow` / `maxTokens` are rejected like upstream
/// (`provider-composer.ts:224-229`).
pub(in crate::agent_session) fn parse_provider_models(
    config: &serde_json::Value,
) -> Result<Vec<Model>, String> {
    let Some(models) = config.get("models").and_then(serde_json::Value::as_array) else {
        return Ok(Vec::new());
    };
    let base_url = config
        .get("baseUrl")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let provider_api = config.get("api").and_then(serde_json::Value::as_str);
    let mut parsed = Vec::with_capacity(models.len());
    for model in models {
        let Some(id) = model.get("id").and_then(serde_json::Value::as_str) else {
            return Err("model entry is missing `id`".to_string());
        };
        let name = model
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(id)
            .to_string();
        let api = model
            .get("api")
            .and_then(serde_json::Value::as_str)
            .or(provider_api)
            .unwrap_or("openai-completions")
            .to_string();
        let reasoning = model
            .get("reasoning")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let input: Vec<String> = model
            .get("input")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_else(|| vec!["text".to_string()]);
        let context_window = parse_positive_model_field(model, id, "contextWindow", 128_000)?;
        let max_tokens = parse_positive_model_field(model, id, "maxTokens", 16_384)?;
        let base_url = model
            .get("baseUrl")
            .and_then(serde_json::Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| base_url.clone());
        if base_url.is_empty() {
            return Err(format!("model `{id}` has no baseUrl"));
        }
        // Upstream `ProviderModelConfig.type` (provider-composer.ts:54-77):
        // omitted means a chat model; `"image"` / `"classifier"` entries are
        // image-generation / structured-classifier models. The kind decides
        // which catalog operations (stream / generateImages / classify) can
        // reach the model.
        let model_type = match model.get("type").and_then(serde_json::Value::as_str) {
            Some("image") => pir_ai_types::ModelKind::Image,
            Some("classifier") => pir_ai_types::ModelKind::Classifier,
            _ => pir_ai_types::ModelKind::Chat,
        };
        let sampling_params: Option<std::collections::BTreeMap<String, serde_json::Value>> = model
            .get("samplingParams")
            .and_then(serde_json::Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            });
        let sampling_params_by_thinking_level: Option<
            std::collections::BTreeMap<
                String,
                std::collections::BTreeMap<String, serde_json::Value>,
            >,
        > = model
            .get("samplingParamsByThinkingLevel")
            .and_then(serde_json::Value::as_object)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|(level, params)| {
                        params.as_object().map(|params| {
                            (
                                level.clone(),
                                params
                                    .iter()
                                    .map(|(key, value)| (key.clone(), value.clone()))
                                    .collect(),
                            )
                        })
                    })
                    .collect()
            });
        let model_compat: Option<pir_ai_types::OpenAiCompat> = model
            .get("compat")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| format!("model `{id}` has an invalid compat block: {error}"))?;
        parsed.push(Model {
            id: id.to_string(),
            name,
            api,
            // Provider id is stamped by DynamicProviderConfig::normalized_models.
            provider: String::new(),
            base_url,
            reasoning,
            thinking_level_map: parse_thinking_level_map(model),
            input,
            cost: parse_model_cost(model),
            context_window,
            max_tokens,
            sampling_params,
            headers: parse_model_headers(model),
            thinking_token_budget_field: None,
            input_limits: model.get("inputLimits").cloned(),
            prompt_cache: model.get("promptCache").cloned(),
            sampling_params_by_thinking_level,
            model_type: Some(model_type),
            compat: model_compat,
        });
    }
    Ok(parsed)
}

/// Read one required-positive model field (`contextWindow` / `maxTokens`)
/// with the upstream default when absent. A present value that is not a
/// positive integer is an error (upstream `provider-composer.ts:224-229`:
/// `invalid contextWindow` / `invalid maxTokens`).
pub(in crate::agent_session) fn parse_positive_model_field(
    model: &serde_json::Value,
    id: &str,
    field: &str,
    default: u64,
) -> Result<u64, String> {
    match model.get(field) {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(value) => match value.as_u64() {
            Some(amount) if amount > 0 => Ok(amount),
            _ => Err(format!("model `{id}`: invalid {field}")),
        },
    }
}

/// Parse a provider-level `compat` object (upstream
/// `ProviderConfigInput.compat`; `provider-composer.ts:211-213`). `None` when
/// absent or null.
pub(in crate::agent_session) fn parse_provider_compat(
    config: &serde_json::Value,
) -> Result<Option<pir_ai_types::OpenAiCompat>, String> {
    match config.get("compat") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| format!("invalid provider compat block: {error}")),
    }
}

/// Build the runtime `DynamicProviderConfig` for
/// [`ProviderService::register_provider`](crate::plugins::services::ProviderService::register_provider).
///
/// This is the immediate-registration subset of a `pi.registerProvider`
/// config: `models`, `baseUrl`, `api`, `apiKey`, provider/model `headers` and
/// `authHeader`. Callback-driven fields (`streamSimple`, `refreshModels`,
/// `oauth`) are rejected with a clear message: a native plugin that needs
/// them registers a typed [`crate::ai::provider::Provider`] implementation
/// instead, and a declarative Rust definition still gets the full sync pass.
/// A model-less `baseUrl` definition overrides the existing provider models,
/// matching `sync_plugin_providers`' baseUrl-only path.
pub fn runtime_dynamic_provider_config(
    registry: &ProviderRegistry,
    id: &str,
    config: &JsonValue,
) -> Result<DynamicProviderConfig, String> {
    for field in ["streamSimple", "refreshModels"] {
        if config.get(field).and_then(JsonValue::as_bool) == Some(true) {
            return Err(format!(
                "provider `{id}`: runtime `{field}` requires a typed Provider or the plugin-registry sync"
            ));
        }
    }
    if config
        .get("oauth")
        .and_then(|oauth| oauth.get("login"))
        .and_then(JsonValue::as_bool)
        == Some(true)
    {
        return Err(format!(
            "provider `{id}`: runtime `oauth` callbacks require a typed Provider"
        ));
    }

    let provider_headers = apply_provider_headers(config);
    let auth_header = config
        .get("authHeader")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let resolved_key = config
        .get("apiKey")
        .and_then(JsonValue::as_str)
        .map(interpolate_api_key)
        .filter(|key| !key.is_empty());
    let mut models = parse_provider_models(config)?;
    let base_url = config
        .get("baseUrl")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_string();
    if models.is_empty() {
        if base_url.is_empty() {
            return Err(format!(
                "provider `{id}`: runtime registration needs `models` or a `baseUrl` override"
            ));
        }
        let existing = registry.get_provider_models(id);
        if existing.is_empty() {
            return Err(format!(
                "provider `{id}`: baseUrl-only override but the provider has no known models"
            ));
        }
        models = existing
            .into_iter()
            .map(|mut model| {
                model.base_url = base_url.clone();
                model
            })
            .collect();
    }
    let compat = parse_provider_compat(config)?;
    apply_configured_headers(
        &mut models,
        provider_headers.as_ref(),
        auth_header,
        resolved_key.as_deref(),
    );
    Ok(DynamicProviderConfig {
        base_url,
        api_key: resolved_key,
        api: config
            .get("api")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string(),
        models,
        compat,
        refresh: None,
    })
}

/// `thinkingLevelMap` (upstream `Model.thinkingLevelMap`): `{level: wireValue}`
/// with `null` disabling a level.
pub(in crate::agent_session) fn parse_thinking_level_map(
    model: &serde_json::Value,
) -> Option<std::collections::BTreeMap<String, Option<String>>> {
    let map = model.get("thinkingLevelMap")?.as_object()?;
    let mut parsed = std::collections::BTreeMap::new();
    for (level, value) in map {
        parsed.insert(level.clone(), value.as_str().map(String::from));
    }
    Some(parsed)
}

/// Per-model `cost` (upstream `{input, output, cacheRead, cacheWrite}` plus
/// optional request-wide `tiers`).
pub(in crate::agent_session) fn parse_model_cost(
    model: &serde_json::Value,
) -> pir_ai_types::ModelCost {
    let rates = |value: Option<&serde_json::Value>| pir_ai_types::ModelCostRates {
        input: value
            .and_then(|cost| cost.get("input"))
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0),
        output: value
            .and_then(|cost| cost.get("output"))
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0),
        cache_read: value
            .and_then(|cost| cost.get("cacheRead"))
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0),
        cache_write: value
            .and_then(|cost| cost.get("cacheWrite"))
            .and_then(JsonValue::as_f64)
            .unwrap_or(0.0),
    };
    let cost = model.get("cost");
    pir_ai_types::ModelCost {
        rates: rates(cost),
        tiers: cost
            .and_then(|cost| cost.get("tiers"))
            .and_then(JsonValue::as_array)
            .map(|tiers| {
                tiers
                    .iter()
                    .map(|tier| pir_ai_types::ModelCostTier {
                        input_tokens_above: tier
                            .get("inputTokensAbove")
                            .and_then(JsonValue::as_u64)
                            .unwrap_or(0),
                        rates: rates(Some(tier)),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Per-model request `headers` (upstream `Model.headers`).
pub(in crate::agent_session) fn parse_model_headers(
    model: &serde_json::Value,
) -> Option<std::collections::BTreeMap<String, String>> {
    let headers = model.get("headers")?.as_object()?;
    let mut parsed = std::collections::BTreeMap::new();
    for (name, value) in headers {
        if let Some(value) = value.as_str() {
            parsed.insert(name.clone(), value.to_owned());
        }
    }
    Some(parsed)
}

/// Merge the provider-level `headers` and `authHeader` credential into every
/// model (provider headers first, model headers win; `authHeader` writes the
/// final `Authorization`). Re-run after any catalog replacement — a refresh
/// returns bare model configs, so without this pass every refreshed model
/// would lose the configured request headers.
pub(in crate::agent_session) fn apply_configured_headers(
    models: &mut [Model],
    provider_headers: Option<&std::collections::BTreeMap<String, String>>,
    auth_header: bool,
    resolved_key: Option<&str>,
) {
    if provider_headers.is_none() && !auth_header {
        return;
    }
    for model in models {
        let mut merged = provider_headers.cloned().unwrap_or_default();
        for (name, value) in model.headers.iter().flatten() {
            merged.insert(name.clone(), value.clone());
        }
        if auth_header {
            if let Some(key) = resolved_key {
                merged.insert("Authorization".to_string(), format!("Bearer {key}"));
            }
        }
        model.headers = (!merged.is_empty()).then_some(merged);
    }
}

/// The provider's persisted catalog for this session: the registry's injected
/// store first (it is authoritative for the live process), then — when that
/// store is memory-only, as `ProviderRegistry::default()` builds it — this
/// session's agent-dir `models-store.json` so a host that never injected a
/// [`crate::ai::providers::models_store::FileModelsStore`] still restores
/// across restarts.
pub(in crate::agent_session) fn read_provider_catalog(
    session: &AgentSession,
    provider_id: &str,
) -> Option<crate::ai::providers::models_store::ModelsStoreEntry> {
    let store = session.registry.models_store();
    match store.read(provider_id) {
        Ok(Some(entry)) => return Some(entry),
        Ok(None) => {}
        Err(error) => {
            crate::ext_diag!(
                "[ext] provider `{provider_id}`: models-store read failed: {}",
                error.user_message()
            );
        }
    }
    if store.is_file_backed() {
        return None;
    }
    crate::ai::providers::models_store::read_models_store_entry(&session.agent_dir, provider_id)
}

/// Apply one `publish({persist})` decision from the JS refresh callback to the
/// registry's [`crate::ai::providers::models_store::ModelsStore`]
/// (`null` deletes, an object upserts). Persisted model objects are stamped
/// with the provider id when they omit it, so the restored catalog is
/// provider-scoped like every catalog the store holds.
///
/// A memory-only registry store (the default) is mirrored into the session's
/// agent-dir `models-store.json`; a file-backed store already is that file and
/// is not written twice.
pub(in crate::agent_session) fn persist_provider_catalog(
    session: &AgentSession,
    provider_id: &str,
    publication: &serde_json::Value,
) {
    let store = session.registry.models_store();
    if publication.is_null() {
        if let Err(error) = store.delete(provider_id) {
            crate::ext_diag!(
                "[ext] provider `{provider_id}`: models-store delete failed: {}",
                error.user_message()
            );
        }
        if !store.is_file_backed() {
            if let Err(error) = crate::ai::providers::models_store::delete_models_store_entry(
                &session.agent_dir,
                provider_id,
            ) {
                crate::ext_diag!(
                    "[ext] provider `{provider_id}`: models-store file delete failed: {error}"
                );
            }
        }
        return;
    }
    let Some(mut entry) =
        crate::ai::providers::models_store::ModelsStoreEntry::from_wire(publication)
    else {
        crate::ext_diag!(
            "[ext] provider `{provider_id}`: publish persist is not an object; ignoring"
        );
        return;
    };
    for model in &mut entry.models {
        if let Some(object) = model.as_object_mut() {
            let missing = object
                .get("provider")
                .and_then(JsonValue::as_str)
                .is_none_or(str::is_empty);
            if missing {
                object.insert(
                    "provider".to_owned(),
                    JsonValue::String(provider_id.to_owned()),
                );
            }
        }
    }
    if let Err(error) = store.write(provider_id, entry.clone()) {
        crate::ext_diag!(
            "[ext] provider `{provider_id}`: models-store write failed: {}",
            error.user_message()
        );
    }
    if !store.is_file_backed() {
        if let Err(error) = crate::ai::providers::models_store::write_models_store_entry(
            &session.agent_dir,
            provider_id,
            entry,
        ) {
            crate::ext_diag!(
                "[ext] provider `{provider_id}`: models-store file write failed: {error}"
            );
        }
    }
}

/// Decode a persisted catalog into models, falling back to the provider config
/// for every field the store entry omitted. `None` means the entry supplies no
/// usable models.
pub(in crate::agent_session) fn restore_models_from_store(
    config: &serde_json::Value,
    provider_id: &str,
    entry: &crate::ai::providers::models_store::ModelsStoreEntry,
) -> Option<Vec<Model>> {
    if entry.models.is_empty() {
        return None;
    }
    let stored_config = serde_json::json!({
        "baseUrl": config.get("baseUrl").cloned().unwrap_or(JsonValue::Null),
        "api": config.get("api").cloned().unwrap_or(JsonValue::Null),
        "models": entry.models,
    });
    match parse_provider_models(&stored_config) {
        Ok(models) if !models.is_empty() => Some(models),
        Ok(_) => None,
        Err(error) => {
            crate::ext_diag!("[ext] provider `{provider_id}`: persisted catalog ignored: {error}");
            None
        }
    }
}

/// Provider-level request `headers` (upstream `ProviderConfig.headers`):
/// `$VAR`/`${VAR}` references interpolate from the process environment (same
/// expansion as the extension API key; upstream `resolveHeadersOrThrow`).
pub(in crate::agent_session) fn apply_provider_headers(
    config: &serde_json::Value,
) -> Option<std::collections::BTreeMap<String, String>> {
    let headers = config.get("headers")?.as_object()?;
    let mut parsed = std::collections::BTreeMap::new();
    for (name, value) in headers {
        if let Some(value) = value.as_str() {
            parsed.insert(name.clone(), interpolate_api_key(value));
        }
    }
    Some(parsed)
}

/// Expand `${VAR}` / `$VAR` references in an extension-provided API key from
/// the process environment (upstream interpolates credentials).
pub(in crate::agent_session) fn interpolate_api_key(value: &str) -> String {
    crate::util::interpolate_env_vars(value)
}
/// Serialize the session-only model scope for the runtime's `ctx.scopedModels`
/// (upstream `ScopedModel[]`: `{model, thinkingLevel?}` entries carrying the
/// FULL serialized model object; `thinkingLevel` omitted when unset).
pub fn serialize_scoped_models(models: &[crate::ai::providers::ScopedModel]) -> JsonValue {
    JsonValue::Array(
        models
            .iter()
            .map(|scoped| {
                let mut entry = serde_json::Map::new();
                entry.insert(
                    "model".to_owned(),
                    serde_json::to_value(&scoped.model).unwrap_or(JsonValue::Null),
                );
                if let Some(level) = &scoped.thinking_level {
                    entry.insert(
                        "thinkingLevel".to_owned(),
                        JsonValue::String(level.wire_key().to_owned()),
                    );
                }
                JsonValue::Object(entry)
            })
            .collect(),
    )
}
