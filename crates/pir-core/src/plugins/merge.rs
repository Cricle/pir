//! The shared event-outcome merge layer.
//!
//! ONE ordered dispatch walks every plugin — Rust builtins and the QuickJS
//! JS runtime alike — and merges their typed [`PluginEventOutcome`]s with
//! the upstream `runner.ts` semantics:
//!
//! - `tool_call`: the first `{block: true}` short-circuits the dispatch; a
//!   throwing handler is fail-closed (the call is blocked); non-block
//!   results chain (last result wins, matching `emitToolCall`'s
//!   `result = handlerResult` overwrite); `input` mutations happen in place
//!   so later handlers observe earlier rewrites.
//! - `before_agent_start`: `systemPrompt`/`message` overlays, last wins;
//!   messages accumulate in handler order.
//! - `input`: `handled` short-circuits; `transform` overlays `text`/`images`
//!   field-wise (an omitted field keeps the value an earlier handler set).
//! - `session_before_*`: a `cancel: true` short-circuits. The tree variant
//!   keeps its full result object (preparation overrides) while cancelled
//!   handlers still stop the list; the compact variant keeps the optional
//!   replacement `compaction` object beside the cancel flag.
//! - `resources_discover`: path lists accumulate across handlers.
//! - `tool_result`: field-wise overlay (`content`/`details`/`isError`/
//!   `usage`).
//! - `turn_end` / `agent_before_settle`: boundary results COMPOSE across
//!   handlers — `continue` is OR'ed and `entries` concatenate — so one
//!   plugin requesting the continuation cannot drop another plugin's drafts
//!   (or vice versa). `Null` is no opinion.
//! - everything else: results are informational (upstream's generic `emit`
//!   ignores them); the last non-null result is surfaced for hosts that
//!   read one (e.g. `project_trust`).
//!
//! Handler errors are isolated into `MergedEmit::errors` and never abort
//! the dispatch (except the fail-closed `tool_call` case).

use serde_json::Value as JsonValue;

use crate::extensions::EventError;

use super::plugin::{InputAction, PluginEventOutcome};

/// Accumulator for one event dispatch across the ordered plugin list.
#[derive(Debug, Default)]
pub struct MergedEmit {
    /// Merged event result (event-specific shape; `Null` when no handler
    /// produced one).
    pub result: JsonValue,
    /// Handler errors (isolated, attributed to the plugin path).
    pub errors: Vec<EventError>,
    /// Whether a short-circuiting outcome ended the dispatch.
    pub stop: bool,
}

impl MergedEmit {
    /// Start a dispatch accumulator.
    pub fn new() -> Self {
        Self {
            result: JsonValue::Null,
            errors: Vec::new(),
            stop: false,
        }
    }

    /// Merge one plugin's outcome. `plugin_path` attributes errors. A
    /// handler-level transport failure surfaces as
    /// [`PluginEventOutcome::Error`] (for `tool_call` that is fail-closed,
    /// matching upstream's "extension failed, blocking execution").
    pub fn merge(&mut self, event: &str, plugin_path: &str, outcome: PluginEventOutcome) {
        if let PluginEventOutcome::Error { error, timed_out } = &outcome {
            self.errors.push(EventError {
                ext_id: 0,
                event: event.to_owned(),
                error: format!("{plugin_path}: {error}"),
                timed_out: *timed_out,
            });
            if event == "tool_call" {
                // Upstream: a throwing tool_call handler blocks the call.
                self.result = serde_json::json!({
                    "block": true,
                    "reason": format!("extension handler failed: {error}"),
                    "terminate": false,
                });
                self.stop = true;
            }
            return;
        }

        match outcome {
            PluginEventOutcome::None => {}
            PluginEventOutcome::Handled => {
                // A protocol plugin consumed the event without a wire result.
                // Stop dispatch, but leave `result` untouched so consumers
                // never read a boolean/object where this event has no shape.
                self.stop = true;
            }
            // Already converted into an isolated error above.
            PluginEventOutcome::Error { .. } => {}
            PluginEventOutcome::Js { result, errors } => {
                // A JS handler that THROWS is isolated per handler and the
                // dispatch continues (docs/hooks.md: a failed dispatch is
                // logged and skipped). Log every isolated error at error level
                // — the same level `console.error` maps to — so the diagnostic
                // survives RUST_LOG=error, and attribute the RETAINED entry to
                // its plugin exactly like the transport path above
                // (`format!("{plugin_path}: {error}")`): consumers of
                // `EmitOutcome.errors` used to see unattributed JS errors
                // (rv-core-b P3).
                for mut error in errors {
                    crate::ext_diag_fatal!(
                        "{}",
                        js_handler_error_message(event, plugin_path, &error)
                    );
                    error.error = format!("{plugin_path}: {}", error.error);
                    self.errors.push(error);
                }
                self.merge(event, plugin_path, *result);
            }
            PluginEventOutcome::ToolCall {
                block,
                reason,
                terminate,
            } => {
                self.result = serde_json::json!({
                    "block": block,
                    "reason": reason,
                    "terminate": terminate,
                });
                if block {
                    self.stop = true;
                }
            }
            PluginEventOutcome::BeforeAgentStart {
                system_prompt,
                message,
                messages,
            } => {
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                if let Some(system_prompt) = system_prompt {
                    next["systemPrompt"] = JsonValue::String(system_prompt);
                }
                // Upstream runner.ts accumulates every handler's message in
                // `messages` (in handler order) and keeps the LAST one in the
                // legacy single `message` field. The loop injects the
                // accumulated list, falling back to `message`; merging only
                // `message` used to drop all but the last handler's
                // injection.
                //
                // `messages`, when present, is the COMPLETE list (the JS
                // runtime's merged outcome carries both fields, and its
                // `messages` already contains `message`). Appending `message`
                // on top of a non-empty list would duplicate that injection;
                // the single field is the fallback for handlers that only
                // return `message` (the Rust `BeforeAgentStart` shape).
                let mut accumulated = next
                    .get("messages")
                    .and_then(JsonValue::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !messages.is_empty() {
                    accumulated.extend(messages);
                } else if let Some(message) = &message {
                    accumulated.push(message.clone());
                }
                if let Some(message) = message {
                    next["message"] = message;
                }
                if !accumulated.is_empty() {
                    next["messages"] = JsonValue::Array(accumulated);
                }
                self.result = next;
            }
            PluginEventOutcome::Input {
                action,
                text,
                images,
            } => match action {
                InputAction::Handled => {
                    self.result = serde_json::json!({ "action": "handled" });
                    self.stop = true;
                }
                InputAction::Transform => {
                    // Field-wise overlay, not a fresh object: upstream's
                    // prelude keeps `payload` (which already carries the
                    // prompt's current text/images) and only writes the
                    // fields a handler returned. A later handler that
                    // transforms the text without touching `images` must not
                    // drop an earlier handler's replacement images — the
                    // former `json!({action,text})` rebuild here did exactly
                    // that.
                    let mut next = if self.result.is_object() {
                        self.result.clone()
                    } else {
                        serde_json::Map::new().into()
                    };
                    next["action"] = JsonValue::String("transform".to_owned());
                    if let Some(text) = text {
                        next["text"] = JsonValue::String(text);
                    }
                    // `images` is optional: an absent value leaves the
                    // prompt's current images untouched (upstream
                    // `result.images ?? currentImages`), so it is only
                    // written when a handler supplied one.
                    if let Some(images) = images {
                        next["images"] = images;
                    }
                    self.result = next;
                }
                InputAction::Continue => {}
            },
            PluginEventOutcome::SessionBefore { cancel } => {
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                next["cancel"] = JsonValue::Bool(cancel);
                self.result = next;
                if cancel {
                    self.stop = true;
                }
            }
            PluginEventOutcome::SessionBeforeCompact { cancel, compaction } => {
                // Preserve the optional replacement compaction: the compact
                // host reads `result.compaction` and uses it verbatim instead
                // of running the summarizer (upstream
                // `SessionBeforeCompactResult.compaction`). Omitting it here
                // was what made a JS `session_before_compact` replacement
                // ineffective even though the prelude produced it.
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                next["cancel"] = JsonValue::Bool(cancel);
                if let Some(compaction) = compaction {
                    next["compaction"] = compaction;
                }
                self.result = next;
                if cancel {
                    self.stop = true;
                }
            }
            PluginEventOutcome::Discover {
                skill_paths,
                prompt_paths,
                theme_paths,
            } => {
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                let accumulate = |next: &mut JsonValue, key: &str, paths: Vec<String>| {
                    if paths.is_empty() {
                        return;
                    }
                    let mut list = next
                        .get(key)
                        .and_then(JsonValue::as_array)
                        .cloned()
                        .unwrap_or_default();
                    list.extend(paths.into_iter().map(JsonValue::String));
                    next[key] = JsonValue::Array(list);
                };
                accumulate(&mut next, "skillPaths", skill_paths);
                accumulate(&mut next, "promptPaths", prompt_paths);
                accumulate(&mut next, "themePaths", theme_paths);
                self.result = next;
            }
            PluginEventOutcome::ToolResult {
                content,
                details,
                structured_content,
                is_error,
                usage,
            } => {
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                if let Some(content) = content {
                    next["content"] = content;
                    // Upstream rule: replacing `content` without replacing
                    // `structuredContent` drops the old structured value (it
                    // may no longer match). `Null` is an explicit drop, which
                    // the host reads as "direction absent".
                    if structured_content.is_none() {
                        next["structuredContent"] = JsonValue::Null;
                    }
                }
                if let Some(details) = details {
                    next["details"] = details;
                }
                if let Some(structured_content) = structured_content {
                    next["structuredContent"] = structured_content;
                }
                if let Some(is_error) = is_error {
                    next["isError"] = JsonValue::Bool(is_error);
                }
                if let Some(usage) = usage {
                    next["usage"] = usage;
                }
                self.result = next;
            }
            PluginEventOutcome::TerminalInput { consume, data } => {
                // Upstream `TerminalInputHandler` semantics: a later handler
                // never runs once one consumes; a `data` replacement chains
                // into the next handler (the host writes it back into the
                // payload). The merged result mirrors the wire shape the JS
                // bridge returns.
                let mut next = if self.result.is_object() {
                    self.result.clone()
                } else {
                    serde_json::Map::new().into()
                };
                next["consume"] = JsonValue::Bool(consume);
                if let Some(data) = data {
                    next["data"] = JsonValue::String(data);
                }
                self.result = next;
                if consume {
                    self.stop = true;
                }
            }
            PluginEventOutcome::Generic(value) => {
                // Informational events ignore results; hosts that read one
                // (project_trust) get last-wins. `session_before_*` rides this
                // arm for the variants without a dedicated typed outcome
                // (`session_before_tree` preparation overrides, or a native
                // handler's raw wire result), so a later object result must
                // OVERLAY the fields already merged from earlier handlers:
                // replacing the whole result would drop an earlier JS typed
                // `SessionBeforeCompact { compaction }` (or a tree's
                // preparation) merely because a later plugin answered
                // `{cancel: false}`.
                let cancellable = event.starts_with("session_before_");
                let boundary = matches!(event, "turn_end" | "agent_before_settle");
                if boundary {
                    // Boundary handlers COMPOSE: one plugin may request the
                    // continuation while another contributes entries (or both
                    // do). Last-wins here would silently drop a request or a
                    // draft whenever two plugins observe the same settle.
                    if value.is_null() {
                        return;
                    }
                    if self.result.is_object() && value.is_object() {
                        let mut next = self.result.clone();
                        let existing_continue = next
                            .get("continue")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false);
                        let new_continue = value
                            .get("continue")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false);
                        next["continue"] = JsonValue::Bool(existing_continue || new_continue);
                        let mut entries = next
                            .get("entries")
                            .and_then(JsonValue::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if let Some(new_entries) =
                            value.get("entries").and_then(JsonValue::as_array)
                        {
                            entries.extend(new_entries.iter().cloned());
                        }
                        if !entries.is_empty()
                            || next.get("entries").is_some()
                            || value.get("entries").is_some()
                        {
                            next["entries"] = JsonValue::Array(entries);
                        }
                        if let Some(value) = value.as_object() {
                            for (key, field) in value {
                                if key != "continue" && key != "entries" {
                                    next[key.as_str()] = field.clone();
                                }
                            }
                        }
                        self.result = next;
                    } else {
                        self.result = value;
                    }
                    return;
                }
                if cancellable && self.result.is_object() && value.is_object() {
                    let mut next = self.result.clone();
                    if let (Some(next), Some(value)) = (next.as_object_mut(), value.as_object()) {
                        for (key, field) in value {
                            next.insert(key.clone(), field.clone());
                        }
                    }
                    self.result = next;
                } else {
                    self.result = value;
                }
                if cancellable
                    && self.result.get("cancel").and_then(JsonValue::as_bool) == Some(true)
                {
                    self.stop = true;
                }
            }
        }
    }
}

/// The diagnostic line for one isolated JS-handler error.
///
/// Formatted separately so the message shape is unit-testable; the caller
/// logs it at ERROR level (`ext_diag_fatal!`), the same level a sibling
/// `console.error` maps to, so a thrown handler error survives
/// `RUST_LOG=error` instead of vanishing (r2 (b)).
fn js_handler_error_message(event: &str, plugin_path: &str, error: &EventError) -> String {
    format!(
        "[ext] {} handler failed for {}{}: {}",
        event,
        plugin_path,
        if error.timed_out { " (timed out)" } else { "" },
        error.error
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn js_error(event: &str, error: &str) -> EventError {
        EventError {
            ext_id: 0,
            event: event.to_owned(),
            error: error.to_owned(),
            timed_out: false,
        }
    }

    /// A thrown JS handler error is retained WITH plugin attribution, the
    /// same shape the transport path produces: `EmitOutcome.errors` consumers
    /// see `"{plugin_path}: {error}"` for both faces (rv-core-b P3), and the
    /// logged diagnostic still carries the event and the marker.
    #[test]
    fn js_handler_throw_is_attributed_like_the_transport_path() {
        let path = "C:/proj/.pi/extensions/hook_throw.js";
        let mut js = MergedEmit::new();
        js.merge(
            "session_start",
            path,
            PluginEventOutcome::Js {
                result: Box::new(PluginEventOutcome::None),
                errors: vec![js_error("session_start", "Error: HOOK_BOOM_MARKER")],
            },
        );
        let mut transport = MergedEmit::new();
        transport.merge(
            "session_start",
            path,
            PluginEventOutcome::Error {
                error: "Error: HOOK_BOOM_MARKER".to_owned(),
                timed_out: false,
            },
        );
        assert_eq!(js.errors.len(), 1);
        assert_eq!(transport.errors.len(), 1);
        assert_eq!(
            js.errors[0].error,
            format!("{path}: Error: HOOK_BOOM_MARKER"),
            "a JS handler error must be prefixed with its plugin like a transport error"
        );
        assert_eq!(
            js.errors[0].error, transport.errors[0].error,
            "both error shapes carry the same attributed text"
        );
        assert_eq!(js.errors[0].event, "session_start");
        // The logged line attributes the path once (the retained copy adds
        // the same prefix, the log formats it from the raw error).
        let raw = js_error("session_start", "Error: HOOK_BOOM_MARKER");
        let line = js_handler_error_message("session_start", path, &raw);
        assert!(line.contains("session_start"), "{line}");
        assert!(line.contains(path), "{line}");
        assert!(line.contains("HOOK_BOOM_MARKER"), "{line}");
    }

    /// A timed-out handler is named as such in the diagnostic.
    #[test]
    fn js_handler_timeout_is_named() {
        let mut error = js_error("tool_call", "timeout");
        error.timed_out = true;
        let line = js_handler_error_message("tool_call", "ext", &error);
        assert!(line.contains("(timed out)"), "{line}");
    }
}
