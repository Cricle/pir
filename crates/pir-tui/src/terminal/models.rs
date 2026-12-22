use super::*;

/// Distinct provider ids in the configured catalog, for the footer's
/// "available providers" count (upstream `updateAvailableProviderCount`).
///
/// Computed from the provider list plus the virtual-model overlay instead of
/// [`pir_core::ai::provider::ProviderRegistry::get_models`]: that materializes a
/// fresh `Vec<Model>` and clones every provider's catalog, and the footer
/// refreshes on every assistant/usage event. Every in-tree provider stamps
/// its own id on its catalog entries and a virtual registration contributes
/// its own `provider`, so the union is exactly the `get_models()` provider
/// set. Public for the display-layer tests.
pub fn distinct_catalog_providers(registry: &pir_core::ai::provider::ProviderRegistry) -> usize {
    let providers = registry.providers();
    let mut ids: std::collections::BTreeSet<&str> =
        providers.iter().map(|provider| provider.id()).collect();
    let virtual_models = registry.virtual_models();
    ids.extend(
        virtual_models
            .iter()
            .map(|registration| registration.provider.as_str()),
    );
    ids.len()
}

/// `(provider, id)` pairs for the selector and `/model <term>` matching.
///
/// The live session's registry is authoritative once the worker has published
/// it (D8; same snapshot the session streams with) and its pairs resolve each
/// provider through the session overlay. Before that (startup, no worker) the
/// configured snapshot is used exactly as before.
pub(crate) fn model_pairs(app: &App) -> Vec<(String, String)> {
    if let Some(session) = live_session(app) {
        return session.provider_model_pairs();
    }
    app.configured
        .as_ref()
        .map(|configured| {
            configured
                .registry
                .get_models()
                .iter()
                .map(|m| (m.provider.clone(), m.id.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Keep only models whose provider has configured auth: a `models.json` API
/// key, a provider environment variable, or a stored `auth.json` credential
/// (upstream `ModelRuntime.getAvailableSnapshot`'s `configuredProviders`
/// filter / `hasConfiguredAuth`). This is the catalog the model selector's
/// "Only showing models from configured providers" header promises; without
/// it every built-in catalog row is listed even when its provider is not
/// configured.
pub fn configured_model_pairs(
    models: &[(String, String)],
    api_keys: &std::collections::BTreeMap<String, String>,
) -> Vec<(String, String)> {
    // One auth check per PROVIDER, not per model: `has_configured_auth`
    // reads `auth.json` from disk, and the built-in catalog has >1600 models
    // across a handful of providers.
    let mut configured: std::collections::BTreeMap<&str, bool> = std::collections::BTreeMap::new();
    models
        .iter()
        .filter(|(provider, _)| {
            let provider = provider.as_str();
            *configured
                .entry(provider)
                .or_insert_with(|| pir_core::ai::providers::has_configured_auth(provider, api_keys))
        })
        .cloned()
        .collect()
}

/// [`configured_model_pairs`] over the app's loaded `models.json` key map.
pub(crate) fn app_configured_model_pairs(
    app: &App,
    models: Vec<(String, String)>,
) -> Vec<(String, String)> {
    match app.configured.as_ref() {
        Some(configured) => {
            let mut api_keys = configured.api_keys.clone();
            // `--api-key` is a transient credential for the selected
            // provider: it never enters `models.json`'s key map, but that
            // provider IS configured for this run.
            if configured.api_key.is_some() {
                api_keys
                    .entry(configured.model.provider.clone())
                    .or_default();
            }
            configured_model_pairs(&models, &api_keys)
        }
        None => Vec::new(),
    }
}

/// `provider/id` → display name for the selectors. The registry entries carry
/// the names `models.json` overrides rename (upstream `model.name`).
pub(crate) fn model_names(app: &App) -> std::collections::BTreeMap<String, String> {
    let models = if let Some(session) = live_session(app) {
        session.available_models()
    } else {
        app.configured
            .as_ref()
            .map(|configured| configured.registry.get_models())
            .unwrap_or_default()
    };
    models
        .into_iter()
        .map(|model| (format!("{}/{}", model.provider, model.id), model.name))
        .collect()
}

/// Refresh the live session's provider model lists through the session-aware
/// registry entry (`AgentSession::refresh_provider_models` →
/// `ProviderRegistry::refresh_for_session`), then return the session's current
/// pairs. Returns `None` when no live session exists, leaving the caller on
/// the static catalog path.
pub(crate) fn refresh_session_provider_models(
    session: &Option<std::sync::Weak<pir_core::agent_session::AgentSession>>,
) -> Option<Vec<(String, String)>> {
    let session = session.as_ref()?.upgrade()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let _ = runtime.block_on(
        session.refresh_provider_models(pir_core::ai::provider::ModelsRefreshOptions::default()),
    );
    Some(session.provider_model_pairs())
}

/// The thinking levels the ACTIVE model supports, as wire names in ladder
/// order (upstream `session.getAvailableThinkingLevels()`).
///
/// The thinking selector and `/thinking` must offer/accept exactly these: a
/// static seven-level ladder offered `medium` on models whose
/// `thinkingLevelMap` marks it `null`, and `setThinkingLevel` then clamped the
/// pick to `high` — the reported "selected medium, log shows high".
///
/// Falls back to the full ladder only when no model is configured (the
/// selector must still open so the user can see the levels before `/login`).
#[doc(hidden)]
pub fn active_thinking_levels(model: Option<&pir_core::ai::types::Model>) -> Vec<String> {
    match model {
        Some(model) => pir_core::ai::types::get_supported_thinking_levels(model)
            .iter()
            .map(|level| level.wire_key().to_string())
            .collect(),
        None => pir_core::ai::types::EXTENDED_THINKING_LEVELS
            .iter()
            .map(|level| level.wire_key().to_string())
            .collect(),
    }
}

pub(crate) fn thinking_levels_for_active_model(app: &App) -> Vec<String> {
    active_thinking_levels(app.configured.as_ref().map(|configured| &configured.model))
}

/// Apply a thinking level chosen by a command to the session and the footer.
/// `/thinking <level>` and a `/model <ref>:<level>` suffix both come through
/// here, so a level picked either way is validated and applied identically.
///
/// The level is checked against the ACTIVE model's supported ladder first:
/// accepting a level the model maps to null would silently clamp
/// (medium → high). `requested` is the text echoed in the rejection notice —
/// the raw argument for `/thinking`, the level key for a `/model` suffix.
pub(crate) fn apply_thinking_level_command(
    app: &App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    level: pir_core::ai::types::ThinkingLevel,
    requested: &str,
) {
    let key = level.wire_key();
    let levels = thinking_levels_for_active_model(app);
    if levels.iter().any(|candidate| candidate == key) {
        worker.set_thinking(key.to_string(), true);
        app.apply_local_thinking(key);
    } else {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Error,
            text: format!(
                "Unknown thinking level \"{}\". Available levels: {}.",
                requested,
                levels.join(", ")
            ),
        });
    }
}

/// Refresh the `/model` argument candidates from the current scope (upstream
/// `getArgumentCompletions` uses `session.scopedModels` when a scope is
/// active, the whole catalog otherwise). Called after startup scope install
/// and after every scope change.
///
/// `startup_pairs` lets the startup call reuse the model list the environment
/// already materialized; [`model_pairs`] would deep-clone every `Model` out of
/// the registry again just to keep two strings per entry.
pub(crate) fn refresh_model_completions(app: &App, startup_pairs: Option<Vec<(String, String)>>) {
    let pairs = if has_model_scope(app) {
        let registry = startup_pairs.unwrap_or_else(|| model_pairs(app));
        let scoped = app
            .scoped_refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        filter_scoped_pairs(&scoped, &registry)
    } else {
        startup_pairs.unwrap_or_else(|| model_pairs(app))
    };
    if pairs.is_empty() {
        return;
    }
    app.autocomplete_provider
        .set_argument_candidates("model", crate::autocomplete::model_argument_items(&pairs));
}

/// `(provider, id)` pairs the `--models` scope names, filtered to what the
/// registry still serves (upstream `session.scopedModels`). Empty when no
/// scope is configured.
pub(crate) fn scoped_model_pairs(app: &App) -> Vec<(String, String)> {
    let scoped = app
        .scoped_refs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if scoped.is_empty() {
        return Vec::new();
    }
    filter_scoped_pairs(&scoped, &model_pairs(app))
}

/// Keep only the `scoped_refs` (`provider/id`) entries present in `registry`.
fn filter_scoped_pairs(scoped: &[String], registry: &[(String, String)]) -> Vec<(String, String)> {
    scoped
        .iter()
        .filter_map(|reference| {
            let (provider, id) = reference.split_once('/')?;
            registry
                .iter()
                .find(|(pair_provider, pair_id)| pair_provider == provider && pair_id == id)
                .cloned()
        })
        .collect()
}

/// `(provider, id)` pairs the model selector's default `scoped` catalog is
/// filtered from: the session's scoped models when a scope is active
/// (upstream model-selector narrows to `session.scopedModels`); otherwise the
/// registry catalog narrowed to providers with configured auth (upstream
/// `ModelRuntime.getAvailableSnapshot()`), so the selector's
/// "configured providers" header is true.
pub(crate) fn selector_model_pairs(app: &App) -> Vec<(String, String)> {
    if !has_model_scope(app) {
        return app_configured_model_pairs(app, model_pairs(app));
    }
    scoped_model_pairs(app)
}

/// Whether the session has an active model scope (drives the selector's
/// `Scope: scoped` row and keeps `/model <term>` matching inside the scope).
pub(crate) fn has_model_scope(app: &App) -> bool {
    !app.scoped_refs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty()
}

/// One key chord rendered as a settings-style spec (`ctrl+shift+p`,
/// upstream `keyDisplayText`).
pub(crate) fn combo_text(combo: &crate::keybindings::KeyCombo) -> String {
    let mut spec = String::new();
    if combo.ctrl {
        spec.push_str("ctrl+");
    }
    if combo.alt {
        spec.push_str("alt+");
    }
    if combo.shift {
        spec.push_str("shift+");
    }
    match combo.code {
        crossterm::event::KeyCode::Enter => spec.push_str("enter"),
        crossterm::event::KeyCode::Esc => spec.push_str("esc"),
        crossterm::event::KeyCode::Tab => spec.push_str("tab"),
        crossterm::event::KeyCode::BackTab => spec.push_str("backtab"),
        crossterm::event::KeyCode::Backspace => spec.push_str("backspace"),
        crossterm::event::KeyCode::Delete => spec.push_str("delete"),
        crossterm::event::KeyCode::Insert => spec.push_str("insert"),
        crossterm::event::KeyCode::Up => spec.push_str("up"),
        crossterm::event::KeyCode::Down => spec.push_str("down"),
        crossterm::event::KeyCode::Left => spec.push_str("left"),
        crossterm::event::KeyCode::Right => spec.push_str("right"),
        crossterm::event::KeyCode::Home => spec.push_str("home"),
        crossterm::event::KeyCode::End => spec.push_str("end"),
        crossterm::event::KeyCode::PageUp => spec.push_str("pageup"),
        crossterm::event::KeyCode::PageDown => spec.push_str("pagedown"),
        crossterm::event::KeyCode::Char(ch) => spec.push(ch),
        crossterm::event::KeyCode::F(number) => {
            // Round-trips through `parse_key` (`f1`..`f12`), so a
            // function-key override also displays and canonicalizes.
            spec.push_str(&format!("f{number}"));
        }
        crossterm::event::KeyCode::Null
        | crossterm::event::KeyCode::CapsLock
        | crossterm::event::KeyCode::ScrollLock
        | crossterm::event::KeyCode::NumLock
        | crossterm::event::KeyCode::PrintScreen
        | crossterm::event::KeyCode::Pause
        | crossterm::event::KeyCode::Menu
        | crossterm::event::KeyCode::KeypadBegin
        | crossterm::event::KeyCode::Media(_)
        | crossterm::event::KeyCode::Modifier(_) => spec.push('?'),
    }
    spec
}
