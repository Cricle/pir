use super::*;

// ---------------------------------------------------------------------------
// Plugin event helpers
// ---------------------------------------------------------------------------

/// Resolve a virtual selection to the physical model that handles the request
/// (upstream `ModelRuntime.resolveModel`, static-routing form): the physical
/// model must exist in the catalog and not itself be virtual. Returns
/// `Ok(None)` when the virtual model is not registered (the request then
/// fails at the provider with "must be routed").
pub(in crate::agent_session) fn route_virtual_model(
    registry: &ProviderRegistry,
    model: &Model,
) -> Result<Option<(crate::ai::virtual_::VirtualModelRegistration, Model)>, String> {
    let Some(registration) = registry
        .virtual_model_registry()
        .get(&model.provider, &model.id)
    else {
        return Ok(None);
    };
    let physical = registry
        .get_physical_model(&registration.physical.provider, &registration.physical.id)
        .ok_or_else(|| {
            format!(
                "virtual model {} routes to {}/{}, which is not a physical model",
                registration.key(),
                registration.physical.provider,
                registration.physical.id
            )
        })?;
    Ok(Some((registration, physical)))
}

/// The one virtual-selection request projection shared by the session's
/// `prepare_request` hook and `ProviderService::complete`.
///
/// It resolves the static physical route, consults the per-request `route`
/// callback (falling back to the static route on a callback error or an
/// invalid target), and prepends the registration's `systemPrompt` to the
/// request context. `thinking_level` is the request's selected level, carried
/// into [`crate::ai::virtual_::VirtualRouteRequest`] exactly as upstream does.
///
/// Returns `Ok(None)` when `model` is not virtual or its `(provider, id)` pair
/// is no longer registered; `Err` when the static route is registered but its
/// physical model no longer exists (the session logs and leaves the request
/// unrouted, preserving the pre-existing failure surface).
pub async fn resolve_virtual_request(
    registry: &ProviderRegistry,
    model: &Model,
    context: &mut Arc<pir_ai_types::Context>,
    thinking_level: Option<&str>,
) -> Result<Option<(crate::ai::virtual_::VirtualModelRegistration, Model)>, String> {
    if !crate::ai::virtual_::is_virtual_model(model) {
        return Ok(None);
    }
    let Some((registration, static_physical)) = route_virtual_model(registry, model)? else {
        return Ok(None);
    };
    let mut physical = match registry
        .virtual_model_registry()
        .route_callback(&model.provider, &model.id)
    {
        Some(callback) => {
            let route_request = crate::ai::virtual_::VirtualRouteRequest {
                model: serde_json::to_value(model).unwrap_or(JsonValue::Null),
                thinking_level: thinking_level.map(str::to_owned),
                messages: serde_json::to_value(&context.messages).unwrap_or(JsonValue::Null),
            };
            match callback(route_request).await {
                Ok(decision) => registry
                    .get_physical_model(&decision.physical.provider, &decision.physical.id)
                    .unwrap_or_else(|| {
                        crate::ext_diag!(
                            "[ext] virtual model {} route callback target {}/{} is not a physical model; using the static route",
                            registration.key(),
                            decision.physical.provider,
                            decision.physical.id
                        );
                        static_physical.clone()
                    }),
                Err(error) => {
                    crate::ext_diag!(
                        "[ext] virtual model {} route callback failed; using the static route: {error}",
                        registration.key()
                    );
                    static_physical.clone()
                }
            }
        }
        None => static_physical,
    };
    if let Some(extra) = &registration.system_prompt {
        // The registration's prompt is prepended clone-on-write: the shared
        // context is cloned only when the routing actually rewrites the
        // prompt.
        let mut routed_context = Arc::clone(context);
        let shared = Arc::make_mut(&mut routed_context);
        shared.system_prompt = Some(match shared.system_prompt.take() {
            Some(existing) => format!("{extra}\n\n{existing}"),
            None => extra.clone(),
        });
        *context = routed_context;
    }
    apply_virtual_model_overrides(&registration, &mut physical);
    Ok(Some((registration, physical)))
}

/// Apply the virtual registration's `modelOverride` to the routed physical
/// model. This is the shared projection both request paths use: the session's
/// `prepare_request` returns this physical model to the loop, and
/// `ProviderService::complete` streams it — so `maxTokens` (and the context
/// window used for the request clamp) cannot disagree between an AgentSession
/// prompt and an explicit completion of the same virtual model. Caller-level
/// completion options still win over the registration default in `complete`.
pub(in crate::agent_session) fn apply_virtual_model_overrides(
    registration: &crate::ai::virtual_::VirtualModelRegistration,
    physical: &mut Model,
) {
    let Some(overrides) = registration.model_override else {
        return;
    };
    if let Some(max_tokens) = overrides.max_tokens {
        physical.max_tokens = max_tokens;
    }
    if let Some(context_window) = overrides.context_window {
        physical.context_window = context_window;
    }
}
/// Restore the virtual models persisted on the session branch
/// (`pi.virtual-model-state` custom entries) into the provider registry's
/// overlay so a resumed session keeps its virtual selection routable.
///
/// `prefix_entries` are the registration entries the caller already STREAMED
/// out of a tail-first (`open_paged`) session's skipped prefix — the session
/// build collects them in its ONE construction-time prefix pass, next to the
/// recorded system declarations, so the same prefix is not parsed twice.
/// Non-paged sessions pass an empty vec; resident entries are walked here.
pub(in crate::agent_session) fn restore_session_virtual_models(
    registry: &ProviderRegistry,
    session: &Option<SessionManager>,
    prefix_entries: Vec<crate::session_manager::FileEntry>,
) {
    if let Some(session) = session {
        restore_virtual_models_from_entries(registry, session, prefix_entries);
    }
}

/// [`restore_session_virtual_models`] for one BORROWED manager: the shared body,
/// also called by hosts that must restore a resumed session's registrations
/// BEFORE resolving the recorded selection (the SDK builder, `attach_session`,
/// and the server's lazy rebuild) — the constructor-time restore runs after
/// those hosts have already looked the model up.
///
/// Returns the `(provider, id)` keys the branch DECLARES via its
/// `pi.virtual-model-state` entries, restored or not: a host that resolves the
/// recorded `projection.model` to nothing can then tell an unresolvable VIRTUAL
/// selection (a missing extension registration — surface an error) from a stale
/// physical id (keep the default, as before).
#[cfg_attr(not(any(feature = "sdk", feature = "server")), allow(dead_code))]
pub fn restore_virtual_models_from(
    registry: &ProviderRegistry,
    session: &SessionManager,
) -> Vec<(String, String)> {
    let mut prefix_entries = Vec::new();
    if session.is_paged() {
        // `for_each_prefix_entry` skips entries that fail to parse, like the
        // full loader's `unparsed_raw` lines do. Only registrations are kept:
        // the walk streams a 100 MB prefix, and retaining message entries
        // would defeat its bounded memory.
        let _ = session.for_each_prefix_entry(|entry| {
            if is_virtual_model_entry(&entry) {
                prefix_entries.push(entry);
            }
        });
    }
    restore_virtual_models_from_entries(registry, session, prefix_entries)
}

/// The restore sequence over already-collected prefix registrations plus the
/// resident window: prefix entries in FILE order first, then resident entries
/// oldest first — the same order the two separate walks produced.
fn restore_virtual_models_from_entries(
    registry: &ProviderRegistry,
    session: &SessionManager,
    prefix_entries: Vec<crate::session_manager::FileEntry>,
) -> Vec<(String, String)> {
    let mut declared = Vec::new();
    for entry in &prefix_entries {
        if let Some(key) = restore_virtual_model_entry(registry, entry) {
            declared.push(key);
        }
    }
    // Borrowed walk: `entries()` cloned every resident entry (messages/tool
    // results included). The header cannot carry a registration, so skipping
    // it leaves the same restore sequence without the clones.
    for entry in session.resident_entries() {
        if entry.is_header() {
            continue;
        }
        if let Some(key) = restore_virtual_model_entry(registry, entry.as_ref()) {
            declared.push(key);
        }
    }
    declared
}

/// Whether `entry` is a `pi.virtual-model-state` registration — the only entry
/// kind [`restore_virtual_model_entry`] acts on (the construction-time prefix
/// pass keeps only these instead of retaining every custom entry).
pub(in crate::agent_session) fn is_virtual_model_entry(
    entry: &crate::session_manager::FileEntry,
) -> bool {
    matches!(
        entry,
        crate::session_manager::FileEntry::Custom(custom)
            if custom.custom_type == crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY
    )
}

/// Restore one entry's virtual-model registration, when it is one (the shared
/// body of the prefix stream and the resident walk). Returns the `(provider,
/// id)` key the entry declares, even when the registration itself is rejected.
pub(in crate::agent_session) fn restore_virtual_model_entry(
    registry: &ProviderRegistry,
    entry: &crate::session_manager::FileEntry,
) -> Option<(String, String)> {
    let crate::session_manager::FileEntry::Custom(custom) = entry else {
        return None;
    };
    if custom.custom_type != crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY {
        return None;
    }
    // The persisted shape is `{provider, modelId, state}`; fall back to the
    // definition's own fields so a hand-written or partially malformed entry
    // still names the selection it intended.
    let declared = custom.data.as_ref().and_then(|data| {
        let state = data.get("state");
        let provider = data
            .get("provider")
            .and_then(JsonValue::as_str)
            .or_else(|| state?.get("provider").and_then(JsonValue::as_str))?;
        let id = data
            .get("modelId")
            .and_then(JsonValue::as_str)
            .or_else(|| state?.get("id").and_then(JsonValue::as_str))?;
        Some((provider.to_owned(), id.to_owned()))
    });
    let definition = custom
        .data
        .as_ref()
        .and_then(|data| data.get("state"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    match crate::ai::virtual_::VirtualModelRegistration::from_wire(&definition, "session") {
        Ok(registration) => {
            if let Err(error) = registry.register_virtual_model(registration) {
                crate::ext_diag!("[ext] virtual model restore failed: {error}");
            }
        }
        Err(error) => {
            crate::ext_diag!(
                "[ext] ignoring malformed {entry_type} entry: {error}",
                entry_type = crate::ai::virtual_::VIRTUAL_MODEL_STATE_ENTRY
            )
        }
    }
    declared
}
