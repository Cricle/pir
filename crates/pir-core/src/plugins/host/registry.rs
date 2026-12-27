use super::*;

/// Merge native plugin statuses into the JS extension status snapshot.
///
/// `js` is the runtime's ordered status list (the `ctx.ui.setStatus`
/// notifications the TUI upserts by key); `native` is
/// [`PluginHost::statuses`] (plugin registration order, then key). Entries
/// with DISTINCT keys from both sources are kept.
///
/// Same-key precedence: the NATIVE entry wins. A builtin plugin is the
/// authoritative owner of the key it publishes, and the phone builtin is
/// mutually exclusive with its JS face at the loader (a `builtin:phone` plan
/// drops the on-disk JS copy), so a real collision cannot occur in practice;
/// the rule exists so a stale JS text can never shadow the live native state
/// if one ever does. A native entry with a key already claimed by an earlier
/// native plugin keeps the earlier one (see [`PluginHost::statuses`]).
pub fn merge_statuses(
    js: &[(String, String)],
    native: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = js.to_vec();
    for (key, text) in native {
        match merged.iter_mut().find(|(existing, _)| existing == key) {
            Some(slot) => slot.1 = text.clone(),
            None => merged.push((key.clone(), text.clone())),
        }
    }
    merged
}

/// Whether `plugin` is the QuickJS extensions adapter — the one plugin whose
/// [`EventInterest::All`] is a "consult the runtime" marker, not a wildcard
/// handler claim (see [`PluginHost::has_handlers`]).
pub(super) fn is_js_adapter(plugin: &Arc<dyn AgentPlugin>) -> bool {
    plugin
        .as_any()
        .is_some_and(|any| any.is::<JsExtensionsPlugin>())
}

/// Every native fan-out entry (`[`PluginHost::emit`]`, `emit_native`,
/// `emit_read_only_json`, terminal input) uses this table, so they all agree
/// with [`PluginHost::has_native_handlers`]: [`EventInterest::List`] admits
/// exactly the listed names, [`EventInterest::All`] admits every name, and the
/// default [`EventInterest::None`] admits none.
///
/// The one deliberate exception to the declaration fence is
/// [`crate::agent::tool_execution::dispatch_hosted_event`] (`tool_call`,
/// `tool_result`, `user_bash`), which walks every non-JS plugin directly and
/// must keep doing so: `todo`'s idempotent `tool_result` REPLACE arm is
/// reachable only through it.
pub(super) fn js_tool_names(js: &ExtensionHandle) -> Vec<String> {
    let mut names: Vec<String> = js.tool_defs().into_iter().map(|def| def.name).collect();
    names.sort();
    names
}

/// One `{name, description}` fingerprint per exported JS command, in export
/// order (see [`JsDefFingerprints::commands`]).
pub(super) fn js_command_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    js.command_defs()
        .into_iter()
        .map(|def| {
            serde_json::json!({
                "name": def.name,
                "description": def.description,
            })
            .to_string()
        })
        .collect()
}

/// Test seam: the command-definition fingerprint vector the gate compares
/// ([`js_command_fingerprints`]), exposed so a test can pin that it is
/// order-SENSITIVE. Duplicate command names resolve to `name:2`, `name:3`, ...
/// by occurrence, so the same definition set exported in a different order is
/// a real registry change — a set-based (sorted) comparison would miss it.
#[doc(hidden)]
pub fn command_def_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    js_command_fingerprints(js)
}

/// One `{name, type, description, default}` fingerprint per registered JS
/// flag, sorted by name (see [`JsDefFingerprints::flags`]).
pub(super) fn js_flag_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .flags()
        .into_iter()
        .map(|flag| {
            serde_json::json!({
                "name": flag.name,
                "type": flag.flag_type,
                "description": flag.description,
                "default": flag.default,
            })
            .to_string()
        })
        .collect();
    fingerprints.sort();
    fingerprints
}

/// One `{key, description}` fingerprint per registered JS shortcut, sorted by
/// key (see [`JsDefFingerprints::shortcuts`]).
pub(super) fn js_shortcut_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .shortcuts()
        .into_iter()
        .map(|shortcut| {
            serde_json::json!({
                "key": shortcut.key,
                "description": shortcut.description,
            })
            .to_string()
        })
        .collect();
    fingerprints.sort();
    fingerprints
}

/// One `{id, config}` fingerprint per `pi.registerProvider` definition,
/// sorted (see [`JsDefFingerprints::providers`]). Mirrors the registration
/// pass: a def without a string `id` registers nothing and is skipped here
/// too.
pub(super) fn js_provider_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .provider_defs()
        .iter()
        .filter_map(|def| {
            let id = def.get("id").and_then(JsonValue::as_str)?;
            Some(
                serde_json::json!({
                    "id": id,
                    "config": def.get("config").cloned().unwrap_or(JsonValue::Null),
                })
                .to_string(),
            )
        })
        .collect();
    fingerprints.sort();
    fingerprints
}

/// One `{name, config, extensionPath}` fingerprint per `pi.registerMcpServer`
/// definition, sorted (see [`JsDefFingerprints::mcp_servers`]). Mirrors the
/// `mcp` builtin's pass: a def without a string `name` registers nothing and
/// is skipped here too; the config is part of the fingerprint so a same-name
/// config change still rebuilds.
pub(super) fn js_mcp_server_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .mcp_server_defs()
        .iter()
        .filter_map(|def| {
            let name = def.get("name").and_then(JsonValue::as_str)?;
            Some(
                serde_json::json!({
                    "name": name,
                    "config": def.get("config").cloned().unwrap_or(JsonValue::Null),
                    "extensionPath": def
                        .get("extensionPath")
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                })
                .to_string(),
            )
        })
        .collect();
    fingerprints.sort();
    fingerprints
}

/// One full-definition fingerprint per `pi.registerVirtualModel` definition,
/// sorted (see [`JsDefFingerprints::virtual_models`]).
pub(super) fn js_virtual_model_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .virtual_model_defs()
        .iter()
        .map(|definition| definition.to_string())
        .collect();
    fingerprints.sort();
    fingerprints
}

/// One full-definition fingerprint per `pi.registerMode` definition, sorted
/// (see [`JsDefFingerprints::modes`]). The whole definition is the
/// fingerprint: a mode's prompt or evidence spec changing is a real change.
pub(super) fn js_mode_fingerprints(js: &ExtensionHandle) -> Vec<String> {
    let mut fingerprints: Vec<String> = js
        .mode_defs()
        .iter()
        .map(|definition| definition.to_string())
        .collect();
    fingerprints.sort();
    fingerprints
}

/// The JS runtime's current definition snapshot — every class
/// [`JsExtensionsPlugin::register`] imports, in the shape
/// [`PluginHost::refresh_registry_if_changed`] compares and
/// [`PluginHost::rebuild_registry`] commits.
pub(super) fn js_def_fingerprints(js: &ExtensionHandle) -> JsDefFingerprints {
    JsDefFingerprints {
        tools: js_tool_names(js),
        commands: js_command_fingerprints(js),
        flags: js_flag_fingerprints(js),
        shortcuts: js_shortcut_fingerprints(js),
        providers: js_provider_fingerprints(js),
        mcp_servers: js_mcp_server_fingerprints(js),
        virtual_models: js_virtual_model_fingerprints(js),
        modes: js_mode_fingerprints(js),
    }
}
/// Register every plugin and build the registry.
///
/// `plugins` pairs each candidate with its SOURCE index in the host's plugin
/// list. The index is what lets [`PluginHost::build`](super::PluginHost::build)
/// and the rebuild path retain/select survivors by identity instead of by
/// `info.path` (two candidates can share one path).
///
/// Returns the registry plus the registration-failure ledger for THIS pass.
/// The ledger must be computed here, before
/// [`PluginRegistry::build`] takes ownership of `diagnostics`: that call
/// drains the vector into the registry, so a caller reading the shared
/// `diagnostics` afterwards would always see an empty list (the failure this
/// function's return value fixes).
///
/// `diagnostics` may arrive non-empty: a rebuild seeds it with the standing
/// failures of plugins it does not re-run (see
/// [`PluginHost::standing_registration_failures`]). Those seeds are derived
/// back into the ledger by [`registrations_failed`], so seeding is how the
/// ledger and the registry diagnostics stay one set instead of two.
pub(super) fn build_registry(
    plugins: &[(usize, Arc<dyn AgentPlugin>)],
    diagnostics: &mut Vec<PluginDiagnostic>,
) -> (PluginRegistry, Vec<RegistrationFailure>) {
    let mut candidates: Vec<RegisteredPlugin> = Vec::with_capacity(plugins.len());
    for (source, plugin) in plugins {
        let mut registrations = crate::plugins::plugin::PluginRegistrations::default();
        let result = {
            let mut ctx = RegistrationContext::new(&mut registrations);
            // Plugin code runs here: a panicking `register()` must become one
            // failed plugin (skipped by the registry) instead of unwinding the
            // host build/rebuild.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                plugin.register(&mut ctx)
            })) {
                Ok(result) => result,
                Err(payload) => Err(anyhow::anyhow!(
                    "plugin panicked during registration: {}",
                    panic_text(payload)
                )),
            }
        };
        match result {
            Ok(()) => {
                // Compiled builtins are part of the base definitions and are
                // handled by the normal selection (`agent_session/build.rs`
                // filters extension tools by `source != "builtin"`). Their
                // tools were registered with an EMPTY `source_info`, so that
                // filter treated them as extension tools and a resumed session
                // re-activated them on top of the recorded loadout — the
                // 4-tools-then-6 regression. Stamping the builtin identity here
                // fixes the filter for every builtin at once; the MCP plugin
                // still re-activates its own server-derived bridges.
                let builtin_path = plugin.info().path.clone();
                if builtin_path.starts_with(crate::plugins::BUILTIN_PATH_PREFIX) {
                    for (def, _) in &mut registrations.tools {
                        if def.source_info.source.is_empty() {
                            def.source_info.source = "builtin".to_owned();
                        }
                        if def.source_info.path.is_empty() {
                            def.source_info.path = builtin_path.clone();
                        }
                    }
                }
                candidates.push(RegisteredPlugin {
                    info: plugin.info().clone(),
                    registrations,
                    source: *source,
                })
            }
            Err(error) => diagnostics.push(PluginDiagnostic {
                kind: crate::plugins::registry::DiagnosticKind::Error,
                path: plugin.info().path.clone(),
                message: format!("{}{}", REGISTRATION_FAILURE_PREFIX, error),
            }),
        }
    }
    let registration_failures = registrations_failed(diagnostics);
    let registry = PluginRegistry::build(candidates, std::mem::take(diagnostics));
    (registry, registration_failures)
}

/// The diagnostic text [`build_registry`] writes for a failed registration,
/// and the prefix [`registrations_failed`] reads back. One constant so the
/// encode and the decode cannot drift (a rebuild re-encodes a standing
/// [`RegistrationFailure`] with it).
pub(super) const REGISTRATION_FAILURE_PREFIX: &str = "plugin failed to load: ";

/// The load diagnostics that describe a FAILED registration (the same
/// `plugin failed to load:` text [`build_registry`] records), deduped per path
/// in first-failure order. Conflict/replacement diagnostics and unknown
/// `builtin:` names are not registration failures and stay out.
pub(super) fn registrations_failed(diagnostics: &[PluginDiagnostic]) -> Vec<RegistrationFailure> {
    let mut failures: Vec<RegistrationFailure> = Vec::new();
    for diagnostic in diagnostics {
        if diagnostic.kind != crate::plugins::registry::DiagnosticKind::Error {
            continue;
        }
        let Some(message) = diagnostic.message.strip_prefix(REGISTRATION_FAILURE_PREFIX) else {
            continue;
        };
        if failures
            .iter()
            .any(|failure| failure.path == diagnostic.path)
        {
            continue;
        }
        failures.push(RegistrationFailure {
            path: diagnostic.path.clone(),
            message: message.to_owned(),
        });
    }
    failures
}
