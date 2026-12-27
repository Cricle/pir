use super::*;

/// A prompt-start projection with the branch snapshot built alongside it and
/// the R3 [`ParkToken`](crate::session_manager::projection::ParkToken) the
/// run-end park validates against.
///
/// The token travels WITH the projection: whenever a projection is discarded
/// for a moved leaf (gate prebuilt check, D4) and rebuilt, its stale token is
/// dropped with it, so the park only ever sees the proof of the projection the
/// run's context was actually built from.
pub(in crate::agent_session) type PromptProjection = (
    crate::session_manager::SessionProjection,
    Vec<crate::compaction::PathEntryShared>,
    Option<crate::session_manager::projection::ParkToken>,
);

/// Inputs of one shared `before_agent_start` dispatch.
pub struct BeforeAgentStartDispatch<'a> {
    /// The user prompt text (`messageType: "user"`), or `None` for a custom
    /// message run.
    pub prompt: Option<&'a str>,
    /// The custom message wire shape for a `messageType: "custom"` run.
    pub message: Option<JsonValue>,
    /// The system prompt the run is currently prepared to send.
    pub system_prompt: String,
    /// The mutable `systemPromptOptions` object (null when the host has no
    /// structured options snapshot).
    pub system_prompt_options: JsonValue,
    /// Images attached to the starting user message (omitted when empty).
    pub images: &'a [ContentBlock],
}

/// What a `before_agent_start` dispatch decided for the run.
#[derive(Default)]
pub struct BeforeAgentStartOutcome {
    /// A handler-replaced or options-rendered system prompt for this run.
    pub system_prompt: Option<String>,
    /// The structured sections behind [`Self::system_prompt`] when the prompt
    /// came from a handler-mutated `systemPromptOptions` (PIR-BIN-119). The
    /// host records THIS shape as the run's system declaration so a later
    /// resume replays what the model actually saw, not the pre-dispatch
    /// snapshot. `None` when no handler changed the options (the host keeps
    /// its own cached sections) or when a handler returned opaque forced text
    /// (upstream records no sections for a forced prompt).
    pub system_prompt_sections: Option<crate::system_prompt::SystemPromptSections>,
    /// The active tool names a handler explicitly chose for this run
    /// (PIR-BIN-120). Upstream `_prepareRun` compares the post-dispatch
    /// `systemPromptOptions.selectedTools` with the pre-dispatch snapshot; an
    /// explicit edit wins over the live loadout, and
    /// `_preparePromptAndToolLoadout` then applies it via `_applyToolLoadout`,
    /// so the request's declarations follow the same list. `Some` also when a
    /// handler called `pi.setActiveTools()` during the dispatch (the live
    /// override store changed): upstream then uses `getActiveToolNames()`,
    /// which is that store. The host writes the list into its active-set cell
    /// before deriving this run's loadout.
    pub selected_tools: Option<Vec<String>>,
    /// Custom messages handlers injected ahead of the turn. The caller
    /// delivers them through its own queue/preamble (AgentSession enqueues
    /// steering; print appends them to the starting context).
    pub injected_messages: Vec<String>,
}

/// Shared `before_agent_start` dispatch used by AgentSession and the print
/// host: identical payload shape (`messageType` union, optional `images`,
/// `systemPromptOptions`), in-place options mutation followed by a render with
/// the ordered prompt builder, and both the modern `messages` array and the
/// legacy single `message` result shape.
/// [`dispatch_before_agent_start_with_rules`] keeps the payload/render
/// contract; the production hosts pass `self_check = false` on the `efficient`
/// profile.
pub async fn dispatch_before_agent_start_with_rules(
    plugins: &PluginHost,
    request: BeforeAgentStartDispatch<'_>,
    package_dir: Option<&std::path::Path>,
    self_check: bool,
) -> BeforeAgentStartOutcome {
    use crate::extensions::system_prompt_options::SystemPromptOptions;

    let mut payload = match request.prompt {
        Some(prompt) => serde_json::json!({
            "type": "before_agent_start",
            "messageType": "user",
            "prompt": prompt,
            "systemPrompt": request.system_prompt,
            "systemPromptOptions": request.system_prompt_options,
        }),
        None => serde_json::json!({
            "type": "before_agent_start",
            "messageType": "custom",
            "message": request.message,
            "systemPrompt": request.system_prompt,
            "systemPromptOptions": request.system_prompt_options,
        }),
    };
    // `images` is optional upstream: an absent key, never null.
    if !request.images.is_empty() {
        payload["images"] =
            serde_json::to_value(request.images).unwrap_or(JsonValue::Array(Vec::new()));
    }
    // The plugin-level declaration filter BEFORE the handlers run. The `mode`
    // builtin chooses the task lane during this same emit, so its hidden set
    // grows here; a handler that also mutates `systemPromptOptions` would
    // otherwise re-render the prompt from the pre-dispatch `hiddenTools` and
    // advertise tools the lane just hid (PIR-BIN-118). Upstream corrects
    // `options.hiddenTools = [..._hiddenDeclarations]` AFTER the handlers
    // (`_preparePromptAndToolLoadout`), then renders.
    let plugin_hidden_before = plugins.hidden_tool_declarations();
    // PIR-BIN-120: `pi.setActiveTools()` called from a handler writes the
    // runtime's override store (never the options object). Upstream treats
    // that store as the run's loadout when the handler did not edit
    // `selectedTools` explicitly (`result.systemPromptOptions.selectedTools =
    // this.getActiveToolNames()`). Capture it before the emit to tell a call
    // made by this dispatch from an earlier session-level one.
    let plugin_tools_before = plugins.active_tools_override();
    let outcome = match plugins.emit("before_agent_start", &mut payload).await {
        Ok(outcome) => outcome,
        Err(error) => {
            crate::ext_diag!("[ext] before_agent_start dispatch failed: {error}");
            return BeforeAgentStartOutcome::default();
        }
    };
    // A timed-out/stuck handler is isolated per handler and must not be
    // silent: the run proceeds, but the warning names the event and the
    // (sanitized) error.
    for error in &outcome.errors {
        crate::ext_diag!("[ext] before_agent_start handler error: {}", error.error);
    }
    let mut system_prompt = outcome
        .result
        .get("systemPrompt")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let mut system_prompt_sections: Option<crate::system_prompt::SystemPromptSections> = None;
    // PIR-BIN-120: an explicit handler edit of `selectedTools` is the run's
    // active set (upstream `_prepareRun` compares against the pre-dispatch
    // snapshot and `_preparePromptAndToolLoadout` applies the result through
    // `_applyToolLoadout`). Detect it from the final options object before the
    // plugin-hidden correction below; the host turns it into its active-set
    // cell so the request declarations follow the same names the prompt does.
    let mut selected_tools: Option<Vec<String>> = None;
    if let Some(options) = payload.get("systemPromptOptions") {
        if options != &request.system_prompt_options && request.system_prompt_options.is_object() {
            let before_selected =
                SystemPromptOptions::from_json(&request.system_prompt_options).selected_tools;
            let after_selected = SystemPromptOptions::from_json(options).selected_tools;
            if after_selected != before_selected {
                selected_tools = Some(after_selected);
            }
        }
    }
    if selected_tools.is_none() {
        let plugin_tools_after = plugins.active_tools_override();
        if plugin_tools_after != plugin_tools_before {
            if let Some(names) = plugin_tools_after {
                selected_tools = Some(names);
            }
        }
    }
    // The mutable options object is shared across handlers and rides the
    // payload home (in-place edits and full replacements alike). When it
    // changed, this run renders its prompt from the final object with the
    // ordered section builder (upstream `_preparePromptAndToolLoadout(result.
    // systemPromptOptions)`).
    if let Some(options) = payload.get("systemPromptOptions") {
        if options != &request.system_prompt_options {
            // PIR-BIN-118: the render must use the POST-dispatch declaration
            // filter. Replace only the plugin-level contribution: names the
            // pre-dispatch snapshot already carried leave, the current set
            // joins; any other hidden entry (registry-non-declared,
            // `prepareLoadout` hides) the host put there is preserved.
            let mut options = options.clone();
            let plugin_hidden_after = plugins.hidden_tool_declarations();
            if let Some(object) = options.as_object_mut() {
                let mut hidden: Vec<String> = object
                    .get("hiddenTools")
                    .and_then(JsonValue::as_array)
                    .map(|names| {
                        names
                            .iter()
                            .filter_map(JsonValue::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                hidden.retain(|name| !plugin_hidden_before.contains(name));
                for name in plugin_hidden_after {
                    if !hidden.iter().any(|existing| existing == &name) {
                        hidden.push(name);
                    }
                }
                object.insert(
                    "hiddenTools".to_owned(),
                    JsonValue::Array(hidden.into_iter().map(JsonValue::String).collect()),
                );
            }
            let mut parsed = SystemPromptOptions::from_json(&options);
            // PIR-BIN-120: when the handler chose a new selection, the
            // snapshot's `hiddenTools` still describes the OLD active set — a
            // tool the handler switched ON is listed there only because it
            // was inactive before, and would be filtered out of the prompt
            // even though the request now declares it. Upstream rewrites
            // `hiddenTools = [..._hiddenDeclarations]` from the applied
            // loadout BEFORE rendering. Drop the newly-selected names, minus
            // the ones the plugin-level declaration filter still hides (the
            // `mode` lane's narrowing stays authoritative: a selected name
            // outside the lane is declared nowhere, so the prompt must not
            // advertise it either).
            if let Some(selected) = selected_tools.as_deref() {
                let plugin_hidden_after = plugins.hidden_tool_declarations();
                parsed.hidden_tools.retain(|name| {
                    !selected.iter().any(|selected| selected == name)
                        || plugin_hidden_after.iter().any(|hidden| hidden == name)
                });
            }
            // PIR-BIN-119: record the sections this render produces, so the
            // host's system declaration stores the prompt the model actually
            // sees (a `memory_brief` section added by a handler included),
            // not the pre-dispatch cache snapshot. A forced prompt is opaque
            // and records no sections, like upstream `buildSystemPromptState`.
            if parsed.forced_prompt().is_none() {
                system_prompt_sections = Some(parsed.sections_with_rules(package_dir, self_check));
            }
            system_prompt = Some(parsed.render_with_rules(package_dir, self_check));
        }
    }
    // Handlers may inject custom messages ahead of the turn. Upstream
    // accumulates a `messages` ARRAY across handlers while a single `message`
    // is the legacy shape: consume both.
    let mut injected_messages: Vec<String> = Vec::new();
    if let Some(messages) = outcome.result.get("messages").and_then(JsonValue::as_array) {
        for message in messages {
            if let Some(text) = extract_custom_message_text(message) {
                injected_messages.push(text);
            }
        }
    }
    if injected_messages.is_empty() {
        if let Some(message) = extract_custom_message_text(&outcome.result) {
            injected_messages.push(message);
        }
    }
    BeforeAgentStartOutcome {
        system_prompt,
        system_prompt_sections,
        selected_tools,
        injected_messages,
    }
}
