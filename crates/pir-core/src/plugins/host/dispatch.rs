use super::*;

// ---------------------------------------------------------------------------
// PluginHost
// ---------------------------------------------------------------------------

/// Precomputed event-interest table for the immutable plugin list.
///
/// [`AgentPlugin::events`] is a declaration made when the plugin joins the
/// host — the same immutability assumption [`PluginHost::build`] already
/// makes for `native_terminal_input`. Snapshotting it once here removes the
/// per-event `events()` call (a fresh `Vec<String>` for every `List` plugin)
/// and the per-plugin JS-adapter downcast from the fan-out paths.
///
/// Every list holds plugin indices in ascending (dispatch) order. Native
/// `All` plugins and the event-specific `List` plugins are separate sorted
/// lists so a lookup for an unlisted event costs one map probe.
#[derive(Default)]
pub(super) struct NativeEventIndex {
    /// Non-JS plugins with [`EventInterest::All`].
    pub(super) all_native: Vec<usize>,
    /// Non-JS plugins with a `List` interest, keyed by event name.
    pub(super) by_event: HashMap<String, Vec<usize>>,
    /// The JS adapter positions (each receives every event).
    pub(super) js_adapters: Vec<usize>,
    /// Whether any native plugin admitted to `message_update` opted into the
    /// cumulative `message.content` payload (see
    /// [`AgentPlugin::wants_message_update_content`]). Computed once at build:
    /// the plugin list and the per-plugin opt-in are immutable.
    pub(super) message_update_full_content: bool,
}

impl NativeEventIndex {
    pub(super) fn build(plugins: &[Arc<dyn AgentPlugin>]) -> Self {
        Self::build_positions(plugins, 0..plugins.len())
    }

    /// Build the index for a registry survivor subset of `plugins`.
    ///
    /// The positions stay indices into the FULL `plugins` slice (dispatch code
    /// indexes that slice directly), so a rebuild can exclude an omitted
    /// plugin without compacting the host's plugin list.
    pub(super) fn build_survivors(plugins: &[Arc<dyn AgentPlugin>], survivors: &[usize]) -> Self {
        Self::build_positions(plugins, survivors.iter().copied())
    }

    fn build_positions(
        plugins: &[Arc<dyn AgentPlugin>],
        positions: impl Iterator<Item = usize>,
    ) -> Self {
        let mut index = Self::default();
        for position in positions {
            let plugin = &plugins[position];
            if is_js_adapter(plugin) {
                index.js_adapters.push(position);
                continue;
            }
            let interest = plugin.events();
            let message_update = match &interest {
                EventInterest::None => false,
                EventInterest::All => true,
                EventInterest::List(names) => names.iter().any(|name| name == "message_update"),
            };
            if message_update && plugin.wants_message_update_content() {
                index.message_update_full_content = true;
            }
            match interest {
                EventInterest::None => {}
                EventInterest::All => index.all_native.push(position),
                EventInterest::List(mut names) => {
                    // A duplicated name in one declaration must still admit
                    // the plugin exactly once per event (`matches` semantics).
                    names.sort();
                    names.dedup();
                    for name in names {
                        index.by_event.entry(name).or_default().push(position);
                    }
                }
            }
        }
        index
    }

    pub(super) fn has_native_handlers(
        &self,
        plugins: &[Arc<dyn AgentPlugin>],
        event: &str,
    ) -> bool {
        // Static interest only says who *subscribed*; a stateful plugin can
        // currently be inert (see `AgentPlugin::handles_event_now`). Walking
        // the (usually tiny) candidate list here lets such a plugin keep its
        // declaration without forcing every caller to build the payload.
        self.dispatch_indices(event, false)
            .any(|index| plugins[index].handles_event_now(event))
    }

    /// Whether any native plugin that would RECEIVE `event` says its handler
    /// could change the payload for `model`
    /// ([`AgentPlugin::handler_active_for_event`]).
    ///
    /// The candidate list is exactly the native half of
    /// [`Self::dispatch_indices`]: declared interest only, no JS adapters.
    /// Every plugin that does not override the predicate answers `true`, so
    /// this is never narrower than [`Self::has_native_handlers`].
    pub(super) fn has_active_native_handlers(
        &self,
        plugins: &[Arc<dyn AgentPlugin>],
        event: &str,
        model: Option<&str>,
    ) -> bool {
        self.dispatch_indices(event, false).any(|index| {
            plugins[index].handles_event_now(event)
                && plugins[index].handler_active_for_event(event, model)
        })
    }

    /// Plugin indices to invoke for `event`, in dispatch order. `include_js`
    /// merges the JS adapter positions (which are handed every event, exactly
    /// like [`EventInterest::All`] native plugins).
    pub(super) fn dispatch_indices(&self, event: &str, include_js: bool) -> DispatchIndices<'_> {
        DispatchIndices {
            lists: [
                self.all_native.as_slice(),
                self.by_event.get(event).map_or(&[], Vec::as_slice),
                if include_js {
                    self.js_adapters.as_slice()
                } else {
                    &[]
                },
            ],
            positions: [0; 3],
            last: None,
        }
    }
}

/// Three-way merge of the sorted index lists in [`NativeEventIndex`],
/// yielding each plugin index once in ascending order.
pub(super) struct DispatchIndices<'a> {
    lists: [&'a [usize]; 3],
    positions: [usize; 3],
    last: Option<usize>,
}

impl Iterator for DispatchIndices<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        loop {
            let mut best: Option<(usize, usize)> = None;
            for (list, position) in self.positions.iter().enumerate() {
                if let Some(&value) = self.lists[list].get(*position) {
                    if best.is_none_or(|(current, _)| value < current) {
                        best = Some((value, list));
                    }
                }
            }
            let (value, list) = best?;
            self.positions[list] += 1;
            // Defensive: an index can only appear in one list today (the
            // variants are exclusive, and the adapter is excluded from both
            // native lists), but the merge contract stays a set either way.
            if self.last == Some(value) {
                continue;
            }
            self.last = Some(value);
            return Some(value);
        }
    }
}
/// Barrier resolving once every session-level event queued before it has
/// been dispatched to the plugin faces (see
/// [`PluginHost::set_session_event_flush`]).
pub type SessionEventFlush = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// One immutable snapshot of every native dispatch table: the event index,
/// the terminal-input fast-path flag, the surviving MCP builtin position and
/// the survivor count.
///
/// The host swaps this as ONE `Arc` after a registry build/rebuild, so a
/// dispatch can never read a half-updated combination (an event index from
/// one registration pass with an MCP position from another). A plugin omitted
/// by a rebuild stops receiving native events and terminal input even though
/// the host's plugin list is not compacted — the positions index that list.
pub(super) struct NativeDispatch {
    pub(super) events: NativeEventIndex,
    pub(super) terminal_input: bool,
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(super) mcp_plugin_index: Option<usize>,
    #[cfg_attr(not(feature = "phone"), allow(dead_code))]
    pub(super) phone_plugin_index: Option<usize>,
    /// Survivors that are not the JS adapter.
    pub(super) native_plugin_count: usize,
    /// Liveness by position in the host's (uncompacted) plugin list: `true`
    /// exactly for the registry survivors of the latest build/rebuild. Raw
    /// walks over `host.plugins` must consult this so a plugin omitted by a
    /// rebuild stops answering lifecycle/status/declaration queries even
    /// though it stays in the list (shutdown/reload deliberately keep walking
    /// the full list to release resources).
    live: Vec<bool>,
}

impl NativeDispatch {
    /// Snapshot a compact plugin list where every position is a survivor.
    pub(super) fn build(plugins: &[Arc<dyn AgentPlugin>]) -> Self {
        let events = NativeEventIndex::build(plugins);
        Self {
            terminal_input: events.has_native_handlers(plugins, "terminal_input"),
            mcp_plugin_index: Self::mcp_index(plugins, 0..plugins.len()),
            phone_plugin_index: Self::phone_index(plugins, 0..plugins.len()),
            native_plugin_count: plugins.len().saturating_sub(events.js_adapters.len()),
            live: vec![true; plugins.len()],
            events,
        }
    }

    /// Snapshot a survivor subset of the UNCOMPACTED `plugins` list.
    pub(super) fn build_survivors(plugins: &[Arc<dyn AgentPlugin>], survivors: &[usize]) -> Self {
        let events = NativeEventIndex::build_survivors(plugins, survivors);
        let mut live = vec![false; plugins.len()];
        for index in survivors {
            if let Some(slot) = live.get_mut(*index) {
                *slot = true;
            }
        }
        Self {
            terminal_input: events.has_native_handlers(plugins, "terminal_input"),
            mcp_plugin_index: Self::mcp_index(plugins, survivors.iter().copied()),
            phone_plugin_index: Self::phone_index(plugins, survivors.iter().copied()),
            native_plugin_count: survivors.len().saturating_sub(events.js_adapters.len()),
            live,
            events,
        }
    }

    /// Whether the plugin at `index` survived the latest registry pass.
    pub(super) fn is_live(&self, index: usize) -> bool {
        self.live.get(index).copied().unwrap_or(false)
    }

    fn mcp_index(
        plugins: &[Arc<dyn AgentPlugin>],
        positions: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        #[cfg(feature = "mcp")]
        {
            positions.into_iter().find(|index| {
                plugins
                    .get(*index)
                    .is_some_and(|plugin| plugin.mcp_capability().is_some())
            })
        }
        #[cfg(not(feature = "mcp"))]
        {
            let _ = (plugins, positions);
            None
        }
    }

    fn phone_index(
        plugins: &[Arc<dyn AgentPlugin>],
        positions: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        #[cfg(feature = "phone")]
        {
            positions.into_iter().find(|index| {
                plugins
                    .get(*index)
                    .is_some_and(|plugin| plugin.phone_capability().is_some())
            })
        }
        #[cfg(not(feature = "phone"))]
        {
            let _ = (plugins, positions);
            None
        }
    }
}

/// Shared nesting state for native `ui_prompt_start` / `ui_prompt_end`:
/// depth, the outermost prompt's `(kind, title)`, and whether that prompt's
/// start actually reached the native face.
#[derive(Default)]
pub(super) struct UiPromptScopeState {
    pub(super) depth: usize,
    pub(super) active: Option<(String, String)>,
    pub(super) start_emitted: bool,
}
/// Upstream `SessionShutdownEvent` payload (`extensions/types.ts:824-831`):
/// `{type, reason, targetSessionFile?}`. The destination file is OMITTED when
/// the teardown has no replacement target (quit) — never emitted as null.
pub(super) fn session_shutdown_payload(
    reason: &str,
    target_session_file: Option<&str>,
) -> JsonValue {
    let mut payload = serde_json::json!({
        "type": "session_shutdown",
        "reason": reason,
    });
    if let Some(target) = target_session_file {
        payload["targetSessionFile"] = JsonValue::String(target.to_owned());
    }
    payload
}

/// Run one native plugin's event handler with panic isolation and a per-call
/// deadline.
///
/// A Rust builtin/inline plugin shares the caller's task; a panic in its
/// future would unwind through the whole agent loop (or the TUI event
/// handler). The plugin boundary is an isolation boundary here: a panic is
/// converted to the same [`PluginEventOutcome::Error`] a returned error takes,
/// so the merge layer reports it and the remaining plugins still run in
/// order. A handler that never resolves is likewise converted to an isolated
/// error once `timeout` elapses, instead of pinning the emitter forever.
///
/// The JS adapter is never routed through this helper (its own actor already
/// isolates engine panics and applies its call-timeout budget).
pub(super) async fn dispatch_native_event(
    plugin: &Arc<dyn AgentPlugin>,
    event: &str,
    payload: &mut JsonValue,
    timeout: Option<Duration>,
) -> PluginEventOutcome {
    let future = std::panic::AssertUnwindSafe(plugin.on_event(PluginEvent::new(event, payload)));
    let isolated = async {
        match future.catch_unwind().await {
            Ok(outcome) => outcome,
            Err(panic) => PluginEventOutcome::Error {
                timed_out: false,
                error: format!(
                    "plugin `{}` panicked: {}",
                    plugin.info().name,
                    panic_text(panic)
                ),
            },
        }
    };
    let Some(timeout) = timeout else {
        return isolated.await;
    };
    match tokio::time::timeout(timeout, isolated).await {
        Ok(outcome) => outcome,
        Err(_) => PluginEventOutcome::Error {
            timed_out: true,
            error: format!(
                "plugin `{}` timed out after {} ms handling `{event}`",
                plugin.info().name,
                timeout.as_millis()
            ),
        },
    }
}

/// Mirror the typed result of one ordered dispatch step back into the event
/// payload, so the NEXT handler in the same walk observes what the previous
/// handler returned. The JS runtime already applies this chaining inside one
/// adapter dispatch (its prelude threads `currentMessage`/`currentMessages`/
/// `toolResultState`); this is the cross-face half, and it is also what makes
/// a later native handler see an earlier JS handler's return value (or a
/// later native handler see an earlier native typed result).
///
/// Only result-shaped events whose return value is part of the event contract
/// are mirrored. Informational results (`Generic` payloads for
/// `project_trust`, `turn_end`, ...) stay in [`EmitOutcome::result`] only.
pub(super) fn apply_merged_result_to_payload(
    event: &str,
    payload: &mut JsonValue,
    result: &JsonValue,
) {
    // A plugin receives `&mut JsonValue` and may replace the whole event with
    // a non-object. `serde_json`'s `IndexMut` panics on that shape, and the
    // panic would unwind the agent loop (only `on_event` itself is isolated).
    // The merge is host-owned, so a non-object payload means "nothing to
    // merge": skip it and leave a diagnostic instead of crashing the run.
    let Some(map) = payload.as_object_mut() else {
        crate::ext_diag!(
            "[plugins] {event} handler replaced the payload with a non-object; merge skipped"
        );
        return;
    };
    match event {
        "message_end" => {
            if let Some(message) = result.get("message").filter(|value| !value.is_null()) {
                map.insert("message".to_owned(), message.clone());
            }
        }
        "context" | "context_with_system" => {
            if let Some(messages) = result.get("messages").filter(|value| !value.is_null()) {
                map.insert("messages".to_owned(), messages.clone());
            }
        }
        "before_agent_start" => {
            if let Some(prompt) = result.get("systemPrompt").and_then(JsonValue::as_str) {
                map.insert(
                    "systemPrompt".to_owned(),
                    JsonValue::String(prompt.to_owned()),
                );
            }
            for key in ["message", "messages"] {
                if let Some(value) = result.get(key).filter(|value| !value.is_null()) {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
        "tool_result" => {
            for key in [
                "content",
                "details",
                "structuredContent",
                "isError",
                "usage",
            ] {
                if let Some(value) = result.get(key) {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
        "before_provider_request" => {
            // The handler's return value is the replacement request body
            // (`outcome.result`), not a field on the event. The JS adapter
            // already mirrors its own replacement into `payload.payload`, and
            // the common native handler (`tool-repair`) mutates that same tree
            // in place and returns it. Only write when the payload still holds
            // a different body, so a later handler still observes a native
            // replacement that did not mutate the event.
            if !result.is_null() && map.get("payload") != Some(result) {
                map.insert("payload".to_owned(), result.clone());
            }
        }
        "input" => {
            if let Some(text) = result.get("text").and_then(JsonValue::as_str) {
                map.insert("text".to_owned(), JsonValue::String(text.to_owned()));
            }
            if let Some(images) = result.get("images").filter(|value| !value.is_null()) {
                map.insert("images".to_owned(), images.clone());
            }
        }
        _ => {}
    }
}

/// Pull the fields a mutation-only handler edited in place back into the
/// merged result. [`apply_merged_result_to_payload`] chains a handler's
/// returned replacement into the payload; without the reverse direction a
/// later handler that mutates the payload and returns
/// [`PluginEventOutcome::None`] would leave `acc.result` holding the earlier
/// replacement, and the final consumer would silently drop the later edit.
/// Only called when a previous handler already produced a result, so the
/// common no-result path stays clone-free.
pub(super) fn sync_payload_into_result(event: &str, payload: &JsonValue, result: &mut JsonValue) {
    if event == "before_provider_request" {
        // The handler's return value is the request body itself.
        if let Some(body) = payload.get("payload") {
            *result = body.clone();
        }
        return;
    }
    if !result.is_object() {
        return;
    }
    // `result` is host-owned and known to be an object (checked above); the
    // `serde_json` index helper still panics on a non-object, so take the map
    // once and write through it.
    let Some(map) = result.as_object_mut() else {
        return;
    };
    match event {
        "message_end" => {
            if let Some(message) = payload.get("message") {
                map.insert("message".to_owned(), message.clone());
            }
        }
        "context" | "context_with_system" => {
            if let Some(messages) = payload.get("messages") {
                map.insert("messages".to_owned(), messages.clone());
            }
        }
        "before_agent_start" => {
            for key in ["systemPrompt", "message", "messages"] {
                if let Some(value) = payload.get(key) {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
        "tool_result" => {
            for key in [
                "content",
                "details",
                "structuredContent",
                "isError",
                "usage",
            ] {
                if let Some(value) = payload.get(key) {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
        "input" => {
            for key in ["text", "images"] {
                if let Some(value) = payload.get(key) {
                    map.insert(key.to_owned(), value.clone());
                }
            }
        }
        _ => {}
    }
}

/// Replace the `data` field of a terminal-input event without panicking when
/// a handler replaced the payload with a non-object (the same hostile shape
/// [`apply_merged_result_to_payload`] guards).
pub(super) fn set_payload_data(payload: &mut JsonValue, data: String) {
    if let Some(map) = payload.as_object_mut() {
        map.insert("data".to_owned(), JsonValue::String(data));
    } else {
        crate::ext_diag!(
            "[plugins] terminal_input handler replaced the payload with a non-object; `data` rewrite dropped"
        );
    }
}

pub(super) fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Run one synchronous plugin callback (`on_context` / `on_session_context` /
/// `statuses`) behind the same panic boundary the event fan-out uses.
///
/// These callbacks are extension code running on the caller's thread (the
/// session loop, a status-snapshot build). A panic there must not unwind the
/// session loop or the TUI, so it is caught, logged through the shared
/// extension diagnostic channel, and the caller continues with the remaining
/// plugins. `AssertUnwindSafe` is sound here: the callbacks receive only
/// shared host state, and a caught panic abandons the call's result, never a
/// half-linked structure.
pub(super) fn run_isolated_sync<R>(
    plugin: &Arc<dyn AgentPlugin>,
    hook: &str,
    callback: impl FnOnce() -> R,
) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        Ok(value) => Some(value),
        Err(panic) => {
            crate::ext_diag!(
                "[plugins] plugin `{}` {hook} panicked: {}",
                plugin.info().path,
                panic_text(panic)
            );
            None
        }
    }
}

/// Await one native lifecycle hook (`on_init` / `on_reload` / `on_shutdown`)
/// behind the same panic boundary `on_event` uses. A returned error and a
/// panic both become one diagnostic string; the caller keeps running the
/// remaining plugins.
pub(super) async fn run_isolated_hook<F>(future: F) -> Result<(), String>
where
    F: std::future::Future<Output = anyhow::Result<()>> + Send,
{
    match std::panic::AssertUnwindSafe(future).catch_unwind().await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(panic) => Err(format!("panicked: {}", panic_text(panic))),
    }
}
