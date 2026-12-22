//! Agent loop: turn orchestration bridging the AI layer and the tool scheduler.
//!
//! The loop owns the conversation transcript, consumes provider streams, and
//! keeps tool execution deterministic even when the scheduler runs calls in
//! parallel.  The small callback surface is intentional: applications can
//! attach UI/session telemetry without making the agent depend on either.
//!
//! Upstream parity notes (`packages/agent/src/agent-loop.ts` at HEAD):
//! - `finish_turn` (upstream `finishTurn`) runs after a completed turn and its
//!   tool results but BEFORE `turn_end`; `{action: "continue"}` guarantees one
//!   more provider request (tool-result/steering/follow-up scheduling can
//!   satisfy it), `{action: "end"}` ends the run.
//! - `prepare_request` (upstream `prepareRequest`) runs before every
//!   conversational provider request, including the first, and may replace the
//!   context, model, and thinking level for this and later requests.
//! - `message_end` handlers may REPLACE the message they are handed (upstream
//!   `ExtensionRunner.emitMessageEnd` + `agent-session.ts:1318-1336`): the
//!   chained same-role replacement is applied to the message the loop goes on
//!   with — before persistence, before the tool calls are extracted, and
//!   before the native `tool-repair` `message_end_repair` hook runs over it
//!   (see [`emit_message_end`]). A handler that returns nothing, or the same
//!   message, leaves the stream's message untouched.
//! - Nested tool calls (upstream `core/nested-tool-calls.ts`) reuse the same
//!   scheduler path and carry `parentToolCallId` on their events.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures_util::StreamExt;
use tracing::Instrument;

use crate::agent::nested_tool_calls::{
    NestedEventSink, NestedShared, NestedSharedConfig, NestedToolEvent, NestedToolExecutor,
};
use crate::agent::tool_batch::{AgentToolCall, ToolBatchOutcome, ToolResult};
use crate::agent::tool_execution::{
    error_results_for_length, tool_calls_from_message, ToolContext, ToolExposure, ToolHooks,
    ToolRegistry,
};
use crate::agent::tool_scheduler::{ToolScheduler, ToolSchedulerConfig};
use crate::ai::provider::ProviderRegistry;
use pir_ai_types::event_stream::AssistantMessageEventStream;
use pir_ai_types::AbortSignal;
use pir_ai_types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingLevel, Tool, ToolResultMessage, ToolResultRole,
    UserMessage, UserRole,
};

use serde_json::Value as JsonValue;

/// Dispatch one extension event (upstream camelCase payload) through the
/// unified ordered plugin list (P2-01).
///
/// The host owns the order (builtins in path-plan position → JS adapter →
/// inline plugins) and chains every handler's typed result into the payload
/// before the next handler runs. The loop's JS handle is passed explicitly so
/// the adapter is dispatched exactly once at its slot. A bare runtime (no
/// plugin host: print/SDK embedders) keeps the historical JS-only route.
/// Emissions are skipped entirely when neither face wants the event
/// (fast-path registry checks), so extension-free runs pay nothing.
async fn emit_extension(deps: &LoopDeps, event: &str, payload: serde_json::Value) {
    let faces = extension_event_faces(deps, event);
    emit_extension_to_faces(deps, event, faces, payload).await;
}

/// [`emit_extension`] past the face check: `faces` is the
/// [`extension_event_faces`] answer the caller already has, so this path does
/// not pay the registry probes twice.
async fn emit_extension_to_faces(
    deps: &LoopDeps,
    event: &str,
    faces: (bool, bool),
    payload: serde_json::Value,
) {
    let (wants_native, wants_js) = faces;
    if !wants_native && !wants_js {
        return;
    }
    let mut payload = payload;
    if let Some(host) = deps.plugin_events.as_ref() {
        if let Err(error) = host
            .emit_with_runtime(deps.extensions.as_ref(), event, &mut payload)
            .await
        {
            crate::ext_diag!("[ext] {event} dispatch failed: {error}");
        }
        return;
    }
    let Some(runtime) = deps.extensions.as_ref() else {
        return;
    };
    // `wants_js` is this same runtime's `has_handlers(event)` answer from
    // `extension_event_faces`, so the bare-runtime route needs no second probe.
    if !wants_js {
        return;
    }
    if let Err(error) = runtime.emit(event, &mut payload).await {
        crate::ext_diag!("[ext] {event} dispatch failed: {error}");
    }
}

/// Which extension faces want `event`: the native plugin host and the JS
/// runtime, using the same fast-path registry checks every emit helper
/// performs. A hot path can call this before materializing a payload (or the
/// potentially large `args` it would carry) that no face would read.
fn extension_event_faces(deps: &LoopDeps, event: &str) -> (bool, bool) {
    (
        deps.plugin_events
            .as_ref()
            .is_some_and(|host| host.has_native_handlers(event)),
        deps.extensions
            .as_ref()
            .is_some_and(|runtime| runtime.has_handlers(event)),
    )
}

/// [`emit_extension`] with a lazily built payload: `build_payload` runs only
/// when at least one face wants `event` (a native handler is declared, or a JS
/// handler is registered) — the same fast-path checks the eager variant
/// performs. Payload construction here only clones and serializes (no side
/// effects), so not building a payload no handler can read changes nothing but
/// the work done.
async fn emit_extension_lazy<F>(deps: &LoopDeps, event: &str, build_payload: F)
where
    F: FnOnce() -> serde_json::Value,
{
    let faces = extension_event_faces(deps, event);
    if !faces.0 && !faces.1 {
        return;
    }
    emit_extension_to_faces(deps, event, faces, build_payload()).await;
}

/// Dispatch one event through the unified host (when present) or the bare JS
/// runtime, returning the merged outcome. Used by the result-contract events
/// (`message_end`/`context`/`context_with_system`) whose return value the loop
/// applies. Native-only hosts still go through [`PluginHost::emit_with_runtime`]
/// so a native replacement is chained and surfaced exactly like a JS one.
async fn dispatch_event_to_faces(
    deps: &LoopDeps,
    event: &str,
    payload: &mut JsonValue,
) -> Option<crate::extensions::EmitOutcome> {
    if let Some(host) = deps.plugin_events.as_ref() {
        return match host
            .emit_with_runtime(deps.extensions.as_ref(), event, payload)
            .await
        {
            Ok(outcome) => Some(outcome),
            Err(error) => {
                crate::ext_diag!("[ext] {event} dispatch failed: {error}");
                None
            }
        };
    }
    let runtime = deps
        .extensions
        .as_ref()
        .filter(|runtime| runtime.has_handlers(event))?;
    match runtime.emit(event, payload).await {
        Ok(outcome) => Some(outcome),
        Err(error) => {
            crate::ext_diag!("[ext] {event} dispatch failed: {error}");
            None
        }
    }
}

/// `message_end` dispatch whose return value the loop APPLIES.
///
/// Upstream `ExtensionRunner.emitMessageEnd` (runner.ts:1151-1190) chains
/// every `message_end` handler (each sees the previous handler's replacement,
/// the last same-role replacement wins, a role change is dropped with an
/// isolated error) and returns the replacement; `agent-session.ts:1318-1336`
/// then normalizes and copies it back onto the live message object BEFORE the
/// session persists it (persistence happens after `_emitExtensionEvent`, and
/// the loop's `message` reference is the same object), so the transcript, the
/// next provider request, and the tool calls extracted from the message all
/// observe the replacement.
///
/// The JS chaining already lives in the prelude
/// (`extensions/api/js/prelude.js.txt` `dispatchEventToHandlers`
/// `messageEndTouched`): the runtime returns `{message}` only when at least
/// one handler produced one, so an empty/`undefined`/`{message: null}` return
/// — or no replacement at all — reaches this helper as no `message` key and
/// leaves the stream's message untouched (upstream `undefined`).
///
/// The replacement is normalized like upstream's agent-session
/// (agent-session.ts:1324-1332): a user/assistant/toolResult replacement with
/// null/missing `content` becomes `content: []`. A replacement whose role
/// does not match the dispatched message, or that does not deserialize into a
/// conversation message, is dropped with a diagnostic (the chaining layer
/// already dropped role-changing ones; this is defense in depth for a host
/// that dispatches without it). `custom` has no [`Message`] variant in pir
/// (custom messages are transcript entries, not loop messages), so a custom
/// replacement cannot land — reported as a rejected replacement.
async fn emit_message_end<F>(
    deps: &LoopDeps,
    expected_role: &str,
    build_payload: F,
) -> Option<Message>
where
    F: FnOnce() -> JsonValue,
{
    // Both faces observe `message_end` exactly once, in the host's ordered
    // list. The merged result is the last same-role replacement (native or
    // JS); when neither face is interested the payload is never built.
    let wants_native = deps
        .plugin_events
        .as_ref()
        .is_some_and(|host| host.has_native_handlers("message_end"));
    let wants_js = deps
        .extensions
        .as_ref()
        .is_some_and(|runtime| runtime.has_handlers("message_end"));
    if !wants_native && !wants_js {
        return None;
    }
    let mut payload = build_payload();
    let mut outcome = if let Some(host) = deps.plugin_events.as_ref() {
        match host
            .emit_with_runtime(deps.extensions.as_ref(), "message_end", &mut payload)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                crate::ext_diag!("[ext] message_end dispatch failed: {error}");
                return None;
            }
        }
    } else {
        let runtime = deps
            .extensions
            .as_ref()
            .filter(|runtime| runtime.has_handlers("message_end"))?;
        match runtime.emit("message_end", &mut payload).await {
            Ok(outcome) => outcome,
            Err(error) => {
                crate::ext_diag!("[ext] message_end dispatch failed: {error}");
                return None;
            }
        }
    };
    for error in &outcome.errors {
        // Upstream reports each failing handler through `emitError`, then
        // keeps the last valid replacement.
        crate::ext_diag!(
            "[ext] message_end handler (ext {}) failed: {}",
            error.ext_id,
            error.error
        );
    }
    // Take, do not clone: the outcome is dropped right after this.
    let replacement = outcome.result.get_mut("message").map(JsonValue::take)?;
    if replacement.is_null() {
        return None;
    }
    let replacement = normalize_message_end_content(replacement);
    match serde_json::from_value::<Message>(replacement) {
        Ok(message) if message.role() == expected_role => Some(message),
        Ok(message) => {
            crate::ext_diag!(
                "[ext] message_end replacement role `{}` does not match `{expected_role}`; kept the stream's message",
                message.role()
            );
            None
        }
        Err(error) => {
            crate::ext_diag!("[ext] message_end replacement rejected: {error}");
            None
        }
    }
}

/// Upstream `agent-session.ts:1324-1332` (the null-content normalization
/// applied to an `emitMessageEnd` replacement): an untyped handler may return
/// a message whose `content` is null/missing; normalize it to `[]` for the
/// roles that carry content so the null never enters the transcript or the
/// session history. `system`/`developer` keep upstream's non-normalized
/// treatment (their payloads require content here, so such a replacement is
/// rejected by the deserializer instead of being silently reshaped).
fn normalize_message_end_content(mut value: JsonValue) -> JsonValue {
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    if object.get("content").is_none_or(JsonValue::is_null)
        && matches!(
            object.get("role").and_then(JsonValue::as_str),
            Some("user" | "assistant" | "toolResult")
        )
    {
        object.insert("content".to_owned(), JsonValue::Array(Vec::new()));
    }
    value
}

impl<'a> VisibleTranscript<'a> {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &'a Message> {
        self.0
            .iter()
            .filter(|message| !matches!(message, Message::System(_)))
    }
}

impl serde::Serialize for VisibleTranscript<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

/// `context` event: handlers may replace the conversation, but never the
/// prompt or tool state (upstream `ExtensionRunner.emitContext`,
/// runner.ts:1305-1332, and the `ContextEvent` contract,
/// extensions/types.ts:885-893).
///
/// Upstream filters system messages out of `event.messages` before every
/// handler and restores them afterwards: an UNCHANGED return keeps the
/// transcript (and every in-place system delta) exactly as it was, while a
/// changed one is re-headed by [`restore_system_messages`] with the replayed
/// system state, so windowing/pruning handlers cannot drop the tool
/// declarations.
///
/// Both faces observe the event exactly once: the native fan-out first (its
/// in-place `messages` rewrite is visible to the JS handlers), then the JS
/// runtime, whose return value wins when it produced one — the upstream
/// contract for a handler return.
async fn apply_extension_context(deps: &LoopDeps, context: &mut Arc<Context>) {
    let wants_native = deps
        .plugin_events
        .as_ref()
        .is_some_and(|host| host.has_native_handlers("context"));
    let wants_js = deps
        .extensions
        .as_ref()
        .is_some_and(|runtime| runtime.has_handlers("context"));
    if !wants_native && !wants_js {
        return;
    }
    // Upstream `messages.filter((m) => m.role !== "system")`
    // (runner.ts:1312): the prompt and tool state belong to Pi.
    let visible = VisibleTranscript(&context.messages);
    let Ok(messages) = serde_json::to_value(&visible) else {
        return;
    };
    // Move the serialized transcript into the payload: a `json!` literal
    // would route the `Value` through `to_value` again, deep-copying the
    // whole conversation on every request.
    let mut payload_map = serde_json::Map::with_capacity(2);
    payload_map.insert("type".to_owned(), JsonValue::String("context".to_owned()));
    payload_map.insert("messages".to_owned(), messages);
    let mut payload = JsonValue::Object(payload_map);
    let Some(mut outcome) = dispatch_event_to_faces(deps, "context", &mut payload).await else {
        return;
    };
    for error in &outcome.errors {
        crate::ext_diag!("[ext] context handler failed: {}", error.error);
    }
    // The merged replacement wins; otherwise a native in-place rewrite (the
    // only shape a native `on_event` has) is applied.
    let replacement = outcome
        .result
        .get_mut("messages")
        .map(serde_json::Value::take)
        .or_else(|| {
            wants_native
                .then(|| payload.get("messages").cloned())
                .flatten()
        });
    let Some(replacement) = replacement else {
        return;
    };
    let Ok(replaced) = serde_json::from_value::<Vec<Message>>(replacement) else {
        return;
    };
    // Upstream `restoreSystemMessages` (runner.ts:292-300, called at
    // runner.ts:1322): an unchanged conversation keeps every system message
    // in place (`sameMessages`), a changed one gets the replayed prompt/tool
    // state as the leading system message.
    // `sameMessages` comparison over the borrowed visible view: message-wise
    // equality means the transcript allocation can stay shared.
    if replaced.iter().eq(visible.iter()) {
        return;
    }
    let mut restored = pir_ai_types::get_current_system_message(&context.messages)
        .into_iter()
        .collect::<Vec<_>>();
    restored.extend(replaced);
    // Copy-on-write only on an actual replacement: a handler that returns no
    // `messages` (or echoes its input) leaves the transcript allocation
    // shared.
    Arc::make_mut(context).messages = restored;
}

/// `context_with_system` event (upstream runner.ts two-phase emitContext):
/// fired after the `context` handlers, with the full transcript INCLUDING the
/// leading system message. A handler replacement updates both the message list
/// and the system prompt (extracted from a leading system message); losing the
/// leading system message is reported but honored.
async fn apply_extension_context_with_system(deps: &LoopDeps, context: &mut Arc<Context>) {
    let wants_native = deps
        .plugin_events
        .as_ref()
        .is_some_and(|host| host.has_native_handlers("context_with_system"));
    let wants_js = deps
        .extensions
        .as_ref()
        .is_some_and(|runtime| runtime.has_handlers("context_with_system"));
    if !wants_native && !wants_js {
        return;
    }
    // Synthesize the leading system message from the loop's system prompt so
    // the handler sees the same transcript shape upstream does.
    //
    // INVARIANT (no transcript copy): the payload's message array is
    // serialized from the synthesized leading system message plus a BORROWED
    // walk of `context.messages`. The former shape first deep-cloned every
    // message into a temporary `Vec<Message>` (tool-result file contents
    // included) and serialized that — the clone was never read for anything
    // else: the leading-system split below derives the same two facts from
    // `leading_system_message` and `context.messages` directly, and the
    // handler's replacement replaces `context.messages` wholesale.
    let leading_system_message = context
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
        .map(|system_prompt| {
            Message::System(UserMessage {
                role: UserRole::System,
                content: vec![ContentBlock::Text(TextContent {
                    text: system_prompt.to_owned(),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                sections: None,
                timestamp: pir_ai_types::util::now_ms(),
            })
        });
    let had_leading_system = leading_system_message.is_some()
        || matches!(context.messages.first(), Some(Message::System(_)));
    let mut messages_value: Vec<serde_json::Value> =
        Vec::with_capacity(context.messages.len() + usize::from(leading_system_message.is_some()));
    for message in leading_system_message.iter().chain(context.messages.iter()) {
        let Ok(value) = serde_json::to_value(message) else {
            return;
        };
        messages_value.push(value);
    }
    let mut payload_map = serde_json::Map::with_capacity(2);
    payload_map.insert(
        "type".to_owned(),
        JsonValue::String("context_with_system".to_owned()),
    );
    payload_map.insert("messages".to_owned(), JsonValue::Array(messages_value));
    let mut payload = JsonValue::Object(payload_map);
    let Some(mut outcome) =
        dispatch_event_to_faces(deps, "context_with_system", &mut payload).await
    else {
        return;
    };
    for error in &outcome.errors {
        crate::ext_diag!("[ext] context_with_system handler failed: {}", error.error);
    }
    let replacement = outcome
        .result
        .get_mut("messages")
        .map(serde_json::Value::take)
        .or_else(|| {
            wants_native
                .then(|| payload.get("messages").cloned())
                .flatten()
        });
    let Some(replaced) = replacement else {
        return;
    };
    let Ok(mut replaced) = serde_json::from_value::<Vec<Message>>(replaced) else {
        return;
    };
    // Split the leading system message back out.
    let leading_system = if had_leading_system {
        match replaced.first() {
            Some(Message::System(user)) => {
                let text = user
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                replaced.remove(0);
                Some(text)
            }
            _ => {
                // Fatal for the request (no system prompt left), so it
                // stays an error-level diagnostic: routed (never a raw
                // stderr write into a TUI frame), never collapsed.
                crate::ext_diag_fatal!(
                    "[ext] context_with_system: handler removed the leading system message; the request has no prompt",
                );
                None
            }
        }
    } else {
        None
    };
    // Copy-on-write only now that a replacement is actually installed; the
    // reads above (payload construction) leave the transcript allocation
    // shared.
    let context = Arc::make_mut(context);
    if let Some(system_prompt) = leading_system {
        if !system_prompt.is_empty() {
            context.system_prompt = Some(system_prompt);
        }
    }
    context.messages = replaced;
}

/// Serialize any wire-shaped value for an extension payload (`Null` on the
/// impossible serialization failure). Borrowed, so a payload that carries a
/// message does not clone its content first.
fn value_payload<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Value {
    match serde_json::to_value(value) {
        Ok(value) => value,
        Err(_) => serde_json::Value::Null,
    }
}

/// Serialized `message_end` payload for one conversation message.
fn message_payload(message: &Message) -> serde_json::Value {
    value_payload(message)
}

/// Boxed async future alias.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The loop's shared transcript handle for a provider request.
///
/// The provider boundary takes `Arc<Context>` directly
/// ([`crate::ai::provider::Provider::stream_shared`]), so there is nothing to
/// materialize: this is the identity. Retained under its historical name for
/// out-of-module call sites (the session event-stream callback and tests),
/// which hand the returned handle straight to
/// [`ProviderRegistry::stream_unchecked`](crate::ai::provider::ProviderRegistry::stream_unchecked).
pub fn context_into_owned(context: Arc<Context>) -> Arc<Context> {
    context
}

/// Everything the loop hands to the provider for one conversational request.
///
/// The model and thinking level are the loop's current runtime values — set
/// from [`LoopDeps`] and replaceable by the `prepare_request` hook (upstream
/// `config.model` / `config.reasoning`). `None` keeps the host-baked model of
/// the stream callback (model-less embedders).
#[derive(Debug, Clone)]
pub struct ProviderRequest {
    /// Context streamed to the model (already prepare-request-replaced).
    ///
    /// SHARED, not owned (pir extension over upstream's live-object
    /// handoff): building a request is a refcount bump, so a
    /// transcript-sized context is never deep-cloned just to be handed to
    /// the provider. The provider boundary consumes the same handle
    /// ([`crate::ai::provider::Provider::stream_shared`]).
    pub context: Arc<Context>,
    /// Current runtime model, when the host supplied one.
    pub model: Option<Model>,
    /// Current runtime thinking level (recorded on the assistant message).
    pub thinking_level: ThinkingLevel,
}

/// Injectable model callback retained for lightweight callers and tests.
pub type StreamFn =
    Box<dyn Fn(ProviderRequest) -> BoxFuture<'static, AssistantMessage> + Send + Sync>;

/// A provider stream callback. Unlike [`StreamFn`], this preserves the stream
/// lifecycle and partial events for observers.
pub type EventStreamFn =
    Box<dyn Fn(ProviderRequest) -> BoxFuture<'static, AssistantMessageEventStream> + Send + Sync>;

/// Runtime state available immediately before a conversational provider
/// request (upstream `PrepareRequestContext`).
#[derive(Debug, Clone)]
pub struct PrepareRequestContext {
    /// Context about to be streamed (pending messages already appended).
    ///
    /// SHARED (pir extension over upstream's live-object handoff): the
    /// hook inspects the transcript the loop is about to send without
    /// paying a deep clone of it; a hook that wants to keep or mutate it
    /// can clone it itself, and the loop's own later mutations
    /// clone-on-write (`Arc::make_mut`), so a retained handle never
    /// observes them.
    pub context: Arc<Context>,
    /// Current runtime model; `None` for model-less embedders.
    pub model: Option<Model>,
    /// Current runtime thinking level.
    pub thinking_level: ThinkingLevel,
}

/// Replacement runtime state for the provider request being prepared
/// (upstream `AgentRequestUpdate`); unset fields keep the current values.
#[derive(Debug, Clone, Default)]
pub struct PrepareRequestUpdate {
    /// Replacement context for this and later requests (shared, like the
    /// context the hook was handed).
    pub context: Option<Arc<Context>>,
    /// Replacement model for this and later requests.
    pub model: Option<Model>,
    /// Replacement thinking level for this and later requests.
    pub thinking_level: Option<ThinkingLevel>,
}

/// `prepare_request` hook: invoked before every conversational provider
/// request, including the first (upstream `PrepareRequest`).
pub type PrepareRequestHook = Arc<
    dyn Fn(PrepareRequestContext) -> BoxFuture<'static, Option<PrepareRequestUpdate>> + Send + Sync,
>;

/// `transform_context` hook (upstream `AgentLoopConfig.transformContext`):
/// applied to the run's context immediately before EVERY provider request,
/// including the first, after `prepare_request`.
///
/// The returned context is what the provider receives for this request; it is
/// NOT written back to the run transcript (upstream's `transformContext`
/// returns a message list used only for the LLM call). Use it for
/// AgentMessage-level work such as pruning old messages or injecting external
/// context, without disturbing what the session persists and replays.
///
/// Contract (upstream): must not throw or reject; return the original context
/// (the same `Arc`, a refcount bump) or another safe fallback instead. The
/// hook may still return a NEW context when it wants to transform.
pub type TransformContextHook = Arc<
    dyn Fn(Arc<Context>, Option<AbortSignal>) -> BoxFuture<'static, Arc<Context>> + Send + Sync,
>;

/// Replacement runtime state for the next turn (upstream
/// `AgentLoopTurnUpdate`); unset fields keep the current values.
#[derive(Debug, Clone, Default)]
pub struct PrepareNextTurnUpdate {
    /// Replacement context for the next and later provider requests.
    pub context: Option<Arc<Context>>,
    /// Messages to append before the next provider request, with the normal
    /// message lifecycle (`message_start`/`message_end`) and persistence.
    pub messages: Vec<Message>,
    /// Replacement model for the next and later requests.
    pub model: Option<Model>,
    /// Replacement thinking level for the next and later requests.
    pub thinking_level: Option<ThinkingLevel>,
}

/// Snapshot handed to [`PrepareNextTurnHook`] (upstream
/// `PrepareNextTurnContext extends AgentTurnContext`): the turn that just
/// completed, with its tool results and the run state at `turn_end`.
pub type PrepareNextTurnContext = FinishTurnContext;

/// `prepare_next_turn` hook: called after a completed turn (after
/// `turn_end`, when the loop will continue) and immediately before the next
/// turn starts, BEFORE the compaction hook and the steering poll. Returning
/// `None` preserves the normal scheduling (upstream `prepareNextTurn`).
pub type PrepareNextTurnHook = Arc<
    dyn Fn(Arc<PrepareNextTurnContext>) -> BoxFuture<'static, Option<PrepareNextTurnUpdate>>
        + Send
        + Sync,
>;

/// Decision returned by [`FinishTurnHook`] (upstream `AgentTurnDecision`);
/// `None` preserves normal scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishTurnAction {
    /// Ensure exactly one more provider request.
    Continue,
    /// End the run after this turn.
    End,
}

/// Completed-turn snapshot handed to [`FinishTurnHook`] (upstream
/// `AgentTurnContext`).
#[derive(Debug, Clone)]
pub struct FinishTurnContext {
    /// Zero-based index of the turn this snapshot describes — the SAME value
    /// the loop emitted as `turn_start.turnIndex` (upstream keeps one
    /// `_turnIndex`, reset at agent start, read by both `turn_start` and the
    /// `turn_end` boundary). `turn_end.turnIndex` used to be a separate
    /// 1-based counter, so the two events disagreed on the first turn.
    pub turn_index: usize,
    /// The assistant message that completed the turn (shared, never cloned
    /// per consumer).
    pub message: Arc<AssistantMessage>,
    /// Tool result messages emitted for the completed turn (shared slice).
    pub tool_results: Arc<[ToolResultMessage]>,
    /// Current agent context after the assistant message and tool results
    /// (shared: the hook inspects the live turn snapshot without a deep
    /// clone).
    pub context: Arc<Context>,
    /// Messages this run appended so far (assistant + tool results).
    /// Shared with the loop's own list: handing it to the hook is a refcount
    /// bump, not a deep clone of every produced message on every turn.
    pub new_messages: Arc<Vec<Message>>,
}

/// `finish_turn` hook: called after a completed assistant turn and all of its
/// tool-result messages, but BEFORE `turn_end` is emitted. Runs on error and
/// aborted turns too (their decision is ignored — those remain hard exits).
pub type FinishTurnHook =
    Arc<dyn Fn(FinishTurnContext) -> BoxFuture<'static, Option<FinishTurnAction>> + Send + Sync>;

/// One message a steering/follow-up provider injects into a run.
///
/// Upstream providers return `AgentMessage[]`, which covers text and image
/// user messages plus custom messages (`role: "custom"`). pir's [`Message`]
/// has no custom variant (custom messages are transcript entries, not loop
/// messages), so a custom message travels as the user-shaped projection the
/// model sees plus its `role: "custom"` wire shape and the storage sink that
/// writes the custom entry instead of a regular message entry.
///
/// [`Self::text`] is the compatibility layer for the historical
/// `Vec<String>` providers: a queued text becomes a regular user text message
/// with the full `message_start`/`message_end` lifecycle and persistence.
#[derive(Clone)]
pub struct PromptMessage {
    /// The model-facing message (the custom-message projection for a custom
    /// entry).
    pub message: Message,
    /// Extension `message_start`/`message_end` wire shape; `None` serializes
    /// [`Self::message`]. A custom message carries its own
    /// `customType`/`content`/`display`/`details` object here.
    pub wire: Option<JsonValue>,
    /// Storage override for a message whose entry shape differs from a normal
    /// message entry (a custom-message entry). `None` persists through
    /// `LoopOptions::persist_message` like every loop-produced message.
    ///
    /// The override only runs when the host has a per-message persistence
    /// sink (a store-backed session); a store-less host keeps the message in
    /// the run's produced list so its in-memory transcript receives it.
    pub persist: Option<PreamblePersistFn>,
}

impl std::fmt::Debug for PromptMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PromptMessage")
            .field("message", &self.message)
            .field("wire", &self.wire)
            .field("persist", &self.persist.as_ref().map(|_| "<sink>"))
            .finish()
    }
}

impl From<String> for PromptMessage {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for PromptMessage {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

impl From<Message> for PromptMessage {
    fn from(message: Message) -> Self {
        Self::message(message)
    }
}

/// Optional steering/follow-up provider. Steering is checked after a tool
/// batch; follow-up is checked after an otherwise terminal turn — and after
/// every completed tool batch, because a background tool result is delivered
/// through this route and a model that keeps calling tools would otherwise
/// never receive it.
///
/// The returned messages may be plain text ([`PromptMessage::text`]), any
/// model-facing [`Message`] (text plus image blocks), or a custom message
/// (see [`PromptMessage::custom`]).
pub type FollowUpFn = Box<dyn Fn() -> BoxFuture<'static, Vec<PromptMessage>> + Send + Sync>;

/// Optional context compaction hook. The hook may return the SAME shared
/// context unchanged when no compaction is needed.
///
/// The type is `pir_ai_types::seam::CompactionFn` — the loop and the compaction
/// implementation now sit on opposite sides of a crate boundary, so the alias
/// moved to the shared value-type crate. Re-exported here so every historical
/// `crate::agent::agent_loop::CompactionFn` path resolves unchanged.
pub use pir_ai_types::seam::CompactionFn;

/// Event listener for [`AgentEvent`] values.
pub type EventHandler = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Which host-facing event payloads this run needs. The loop still performs
/// the full internal lifecycle; this only suppresses payloads a host has
/// declared it ignores, so the clone inside [`emit_lazy`] never runs.
///
/// `message_lifecycle` covers `StreamStart` / `StreamEnd` and the
/// `MessageStart` / `MessageEnd` pair for non-assistant messages. The TUI
/// renders live text/tool events and `TurnEnd`; it has no arm for these
/// message lifecycle events.
/// `turn_tool_results` controls the `TurnEnd.toolResults` vector, which the
/// TUI also ignores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentEventInterest {
    pub message_lifecycle: bool,
    pub turn_tool_results: bool,
}

impl Default for AgentEventInterest {
    fn default() -> Self {
        Self::ALL
    }
}

impl AgentEventInterest {
    pub const ALL: Self = Self {
        message_lifecycle: true,
        turn_tool_results: true,
    };
    /// The TUI subset: turn/stream/tool deltas only.
    pub const UI: Self = Self {
        message_lifecycle: false,
        turn_tool_results: false,
    };

    pub const fn bits(self) -> u8 {
        (self.message_lifecycle as u8) | ((self.turn_tool_results as u8) << 1)
    }

    pub const fn from_bits(bits: u8) -> Self {
        Self {
            message_lifecycle: bits & 1 != 0,
            turn_tool_results: bits & 2 != 0,
        }
    }
}

/// Async sink called with every message the run appends (upstream persists
/// each `message_end` DURING the run, agent-session.ts:1144-1163).
pub type PersistMessageFn = Arc<dyn Fn(Message) -> BoxFuture<'static, ()> + Send + Sync>;

/// Awaits the MCP servers a tool batch may reach before the batch executes
/// (upstream the `mcp` extension's `pi.on("tool_call")` handler,
/// `extensions/mcp/index.ts:1191-1209`): a tool that declares `reachesTools`
/// waits for the servers its reach matches, the aggregate resource tools wait
/// for every enabled server, and a direct MCP call waits for its owner
/// server, so those servers' tools are registered before the call runs.
/// The hook owns everything it needs (the session's plugin host); the loop
/// hands it the run's registry and the batch's calls.
pub type ToolCallWaitFn =
    Arc<dyn Fn(Arc<ToolRegistry>, Vec<AgentToolCall>) -> BoxFuture<'static, ()> + Send + Sync>;

/// Lazy, shareable view of the run registry's name → schema map handed to a
/// `message_end` repair hook ([`MessageEndRepairContext::active_tools`]).
///
/// Building the eager map means one name clone plus one FULL JSON-schema
/// clone per registered tool for EVERY assistant message, even when the
/// repair decides to change nothing — measurable on a tool-heavy run whose
/// assistant messages rarely need a repair.
///
/// The view instead keeps the registry handle only. [`Self::iter`]
/// (the seam the repair core reads) materializes the map once, on the first
/// read, and clones of the view share that one materialization: the loop
/// creates one view per run and clones it into every message's context, so
/// a hook that never reads the schemas pays no clone at all and one that does
/// pays a single materialization per run. A hook that needs the values by
/// value can `.cloned().collect()` the iterator, which is exactly the eager
/// cost the repair itself asked for.
#[derive(Clone)]
pub struct ActiveToolSchemas {
    tools: Arc<ToolRegistry>,
    materialized: Arc<std::sync::OnceLock<MaterializedToolSchemas>>,
    /// Repair-facing view, built once per run from the same materialization.
    /// The builtin `tool-repair` hook reads every assistant message; without
    /// this cache it cloned the full name set + every schema per message.
    #[cfg(feature = "tool-repair")]
    repair: Arc<std::sync::OnceLock<Arc<RepairToolSet>>>,
}

/// One materialized `(tool name, input schema)` snapshot, shared by every clone
/// of an [`ActiveToolSchemas`] view.
type MaterializedToolSchemas = Arc<Vec<(String, JsonValue)>>;

/// The `tool-repair`-specific view of [`ActiveToolSchemas`], built once per run
/// and shared across every `message_end` dispatch. The repair core needs owned
/// `LiveToolSchema` values and a name set today; keeping them here avoids
/// rebuilding both for every assistant message.
#[cfg(feature = "tool-repair")]
#[derive(Clone)]
pub struct RepairToolSet {
    pub schemas: Arc<Vec<crate::plugins::tool_repair::repair::LiveToolSchema>>,
    pub names: Arc<std::collections::BTreeSet<String>>,
}

impl std::fmt::Debug for ActiveToolSchemas {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActiveToolSchemas")
            .field(
                "materialized",
                &self.materialized.get().map(|schemas| schemas.len()),
            )
            .finish()
    }
}

/// `message_end` repair hook: invoked once per finalized assistant message,
/// between the extension `message_end` dispatch and the message's terminal /
/// context / persistence / tool-call extraction. `Some(message)` replaces the
/// finalized message (the repair core commits only a re-validated repair);
/// `None` keeps the stream's message untouched.
pub type MessageEndRepairFn = Arc<
    dyn Fn(MessageEndRepairContext) -> BoxFuture<'static, Option<AssistantMessage>> + Send + Sync,
>;

/// One agent-level retry lifecycle transition (upstream `auto_retry_start` /
/// `auto_retry_end`, agent-session.ts:220-222). The loop emits these through
/// [`LoopDeps::retry_events`] so the session can forward them to its
/// `SessionEvent` subscribers; the transport's own retry observers
/// (`StreamOptions::hooks.on_retry_start` / `on_retry_end`) are a separate
/// budget and stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRetryEvent {
    /// A re-issued turn was scheduled (before the backoff sleep).
    Start {
        /// 1-based retry ordinal.
        attempt: u32,
        /// The configured agent-level retry budget.
        max_attempts: u32,
        /// The backoff about to be slept.
        delay_ms: u64,
        /// The error that triggered the retry (upstream
        /// `message.errorMessage || "Unknown error"`).
        error_message: String,
    },
    /// The retry lifecycle closed: the retried attempt succeeded, exhausted
    /// the budget, failed non-retryably, or was cancelled.
    End {
        success: bool,
        attempt: u32,
        /// The final error (upstream `finalError`); `None` on success and when
        /// the provider reported no message.
        final_error: Option<String>,
    },
}

/// Observer for [`AgentRetryEvent`] values.
pub type AgentRetryEventSink = Arc<dyn Fn(AgentRetryEvent) + Send + Sync>;

/// Persistence sink for one [`PreambleMessage`] the loop appends. Unlike
/// [`PersistMessageFn`] the failure is returned: the loop has not issued the
/// first provider request yet, and a starting message that could not be stored
/// must fail the run before it burns a request (the pre-loop startup append
/// used to propagate this directly).
pub type PreamblePersistFn =
    Arc<dyn Fn(Message) -> BoxFuture<'static, crate::Result<()>> + Send + Sync>;

/// One starting message the loop announces at the top of a run (upstream
/// `runAgentLoop`'s `initialMessages`, agent-loop.ts:119-131).
///
/// The loop always drives the full message lifecycle for a preamble message —
/// host `message_start`/`message_end` plus the extension `message_start` /
/// `message_end` pair, with the extension replacement applied — in upstream
/// order (`agent_start` → `turn_start` → `message_start`/`message_end`).
///
/// Two ownership shapes exist:
/// - `append: true` (the session/print prompt path): the host has NOT added
///   the message anywhere. The loop pushes the FINAL message into the context
///   and persists it at its `message_end` (`persist` when set, otherwise
///   `LoopOptions::persist_message`), so a handler replacement is what the
///   first request and storage record.
/// - `append: false` (`LoopOptions::preamble_messages`): the host already
///   appended and persisted the message. The loop only announces it and, when
///   a handler replaces it, rewrites the matching transcript entry (storage is
///   the host's concern; print already wrote it).
pub struct PreambleMessage {
    /// The model-facing message.
    pub message: Message,
    /// Wire shape for the extension `message_start`/`message_end` payloads
    /// (`role: "custom"` for a run started by a custom message); `None`
    /// serializes [`Self::message`].
    pub wire: Option<JsonValue>,
    /// Whether the loop appends/persists the finalized message (see the type
    /// docs).
    pub append: bool,
    /// Persistence override for an appended message (a custom-message entry
    /// keeps its own storage shape); `None` uses `persist_message`. A returned
    /// error stops the run before the first provider request.
    pub persist: Option<PreamblePersistFn>,
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            events: None,
            event_interest: AgentEventInterest::default(),
            steering: None,
            compaction: None,
            transform_context: None,
            prepare_next_turn: None,
            // The documented contract: `true` is the conservative default for
            // external hooks (the derived default handed them the EMPTY
            // snapshot, contradicting the field docs and upstream, where
            // `AgentTurnContext` always carries the completed turn). Hosts
            // whose hook only reads live model/thinking cells opt into the
            // clone-free path explicitly — the session path sets `false`.
            prepare_next_turn_needs_completed: true,
            event_stream: None,
            persist_message: None,
            preamble_messages: Vec::new(),
            preamble: Vec::new(),
            initial_declared_tools: None,
        }
    }
}

/// A host-owned cancel handle for the loop's AGENT-LAYER retry backoff
/// (upstream's session-level `_retryAbortController`): the loop arms a FRESH
/// signal for each backoff wait, so a stale cancel can never end a later wait,
/// and `abort_retry()` aborts whichever layer is waiting when the host asks to
/// stop (PIR-BIN-100: the transport's latch alone stopped being the waiting
/// surface once status-class retries moved to this layer).
pub trait RetryWaitAbort: Send + Sync {
    /// Arm a fresh signal for ONE backoff wait.
    fn arm(&self) -> pir_ai_types::AbortSignal;
}

impl Default for LoopDeps {
    fn default() -> Self {
        Self {
            stream: Box::new(|_| Box::pin(async { AssistantMessage::default() })),
            tools: Arc::new(ToolRegistry::new()),
            scheduler: ToolScheduler::new(ToolSchedulerConfig::default()),
            hooks: None,
            extensions: None,
            plugin_events: None,
            tool_call_wait: None,
            message_end_repair: None,
            model: None,
            thinking_level: ThinkingLevel::Off,
            finish_turn: None,
            prepare_request: None,
            follow_up: None,
            background_follow_up: None,
            cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            max_turns: usize::MAX,
            tool_result_max_bytes: 0,
            soft_turn_budget: 0,
            max_total_tokens: 0,
            retry: Some(pir_ai_types::util::AgentRetryPolicy {
                max_retries: crate::config::defaults::settings_defaults::RETRY_MAX_RETRIES,
                base_delay_ms: crate::config::defaults::settings_defaults::RETRY_BASE_DELAY_MS,
                max_agent_delay_ms:
                    crate::config::defaults::settings_defaults::RETRY_MAX_AGENT_DELAY_MS,
            }),
            retry_events: None,
            retry_wait_abort: None,
            session_env: None,
            tool_updates: None,
            nested_callable: None,
            commit_tracker: None,
        }
    }
}

impl LoopDeps {
    /// Replace the injectable callback with a real [`ProviderRegistry`] request.
    pub fn with_provider(
        mut self,
        registry: Arc<ProviderRegistry>,
        model: Model,
        options: StreamOptions,
    ) -> Self {
        self.model = Some(model.clone());
        self.stream = registry_stream(registry, model, options);
        self
    }

    /// Use a configured provider directly, including keyless local providers.
    pub fn with_provider_unchecked(
        mut self,
        registry: Arc<ProviderRegistry>,
        model: Model,
        options: StreamOptions,
    ) -> Self {
        self.model = Some(model.clone());
        self.stream = registry_stream_unchecked(registry, model, options);
        self
    }
}

/// Result of a completed agent run.
#[derive(Debug, Clone)]
pub struct LoopResult {
    /// The final assistant message returned by the provider (including errors).
    pub terminal: AssistantMessage,
    /// Complete conversation context after assistant and tool turns.
    ///
    /// SHARED with the run's internal handle: returning it is a refcount
    /// bump, so the terminal result never deep-copies the transcript.
    pub context: Arc<Context>,
    /// Tool-result messages appended during the run, in source order.
    pub tool_results: Vec<ToolResultMessage>,
    /// Every message the run appended (assistant + tool results), in append
    /// order. Upstream persists each `message_end` during the run
    /// (agent-session.ts:1144-1163); hosts persist this list so multi-turn
    /// runs keep their intermediate assistant (toolCall) messages.
    pub new_messages: Vec<Message>,
    /// The finalized starting messages the loop appended for this run (the
    /// [`PreambleMessage`] entries with `append: true`), in order, after any
    /// `message_end` replacement. They are NOT part of [`Self::new_messages`]
    /// (upstream's `newMessages` includes the initial messages; pir keeps the
    /// long-standing produced-only contract for `agent_end.messages`), so an
    /// ephemeral host extends its in-memory transcript with this list before
    /// [`Self::new_messages`].
    pub preamble: Vec<Message>,
    /// Every starting message of THIS run — announce-only
    /// (`preamble_messages`) and appended (`preamble`) alike, after any
    /// `message_end` replacement. Upstream `newMessages` seeds with these
    /// (agent-loop.ts:119-122), so the `agent_end` payload and the SDK
    /// projection merge them before [`Self::new_messages`] (PIR-BIN-047).
    pub start_messages: Vec<Message>,
    /// Number of turns executed.
    pub turns: usize,
    /// Whether the run stopped because it was aborted.
    pub aborted: bool,
    /// Total token usage across EVERY assistant message of the run (the
    /// terminal message alone under-counts multi-turn runs; upstream
    /// aggregates per-assistant-message usage the same way).
    pub usage_total: u64,
    /// Whether a post-run retry would be scheduled for this result (upstream
    /// `agent_end.willRetry`, agent-session.ts:1144/1200-1214).
    ///
    /// pir re-issues retryable turns INSIDE this run, so a result that reaches
    /// `AgentEnd` has already exhausted every budget it was allowed: the value
    /// is `false` for a terminal error that the loop would not re-issue. It is
    /// computed from the same attempt counter and structural verdict the loop
    /// uses for [`AgentRetryEvent`] (never hardcoded), so a host that changes
    /// the loop's retry semantics cannot leave this field stale.
    pub will_retry: bool,
}

/// Run the agent loop until no more work remains or a stop condition fires.
///
/// Assistant and tool-result messages are appended to the request context
/// before the next turn. This is the key distinction between an orchestration
/// loop and a sequence of independent model calls.
/// Run the agent loop with default lifecycle options, returning the run
/// result as the SAME allocation carried by [`AgentEvent::AgentEnd`].
///
/// An observer that retains the event result and the caller therefore share
/// one `LoopResult` (a refcount bump), instead of the run paying a deep clone
/// of terminal/tool results/new messages at emit time.
pub async fn run_with_options_shared(
    deps: LoopDeps,
    context: Context,
    signal: Option<AbortSignal>,
    options: LoopOptions,
) -> Arc<LoopResult> {
    // Run-level span (upstream `TelemetryContext.startSpan("agent.run")`): one
    // span per run, carrying the requested model id; per-turn spans nest under
    // it. Async-correct: the span wraps the run body via `Instrument` rather
    // than a guard held across await points.
    let model = deps
        .model
        .as_ref()
        .map(|model| model.id.clone())
        .unwrap_or_else(|| "-".to_string());
    let span = tracing::info_span!("agent.run", model = %model);
    run_with_options_in_span(deps, context, signal, options)
        .instrument(span)
        .await
}

/// Run the agent loop with default lifecycle options, returning the result by
/// value.
///
/// The shared allocation is handed back move-style when no observer retained
/// it (`Arc::unwrap_or_clone`); only an observer that keeps the `AgentEnd`
/// result forces the one clone the old eager implementation always paid.
pub async fn run_with_options(
    deps: LoopDeps,
    context: Context,
    signal: Option<AbortSignal>,
    options: LoopOptions,
) -> LoopResult {
    Arc::unwrap_or_clone(run_with_options_shared(deps, context, signal, options).await)
}

/// Body of [`run_with_options_shared`], executed inside the `agent.run` span.
///
/// The returned future is HEAP-BOXED: this is the deepest single state
/// machine on the prompt path (the whole turn/tool/retry loop), and every
/// host awaits it inline from its own prompt state machine
/// (`agent_session::prompt_loop`, print mode). Inline, its poll frame stacks
/// on top of every caller frame and the debug build's round-trip stack
/// requirement climbs toward the 2 MiB Windows main-thread default (the
/// `plugin` example overflowed there before the tool batch got the same
/// treatment). One `Box::pin` per RUN — the loop body is allocated once,
/// not per turn — keeps the host-side poll chain thin. Same pattern and
/// rationale as
/// [`crate::agent::tool_scheduler::ToolScheduler::execute_batch_inner`].
fn run_with_options_in_span(
    deps: LoopDeps,
    context: Context,
    signal: Option<AbortSignal>,
    options: LoopOptions,
) -> crate::agent::tool_execution::BoxFuture<'static, Arc<LoopResult>> {
    Box::pin(run_with_options_in_span_inner(
        deps, context, signal, options,
    ))
}

/// The completed turn offered to [`PrepareNextTurnHook`] at the top of the
/// next iteration (upstream `lastCompletedTurn`), limited to the immutable
/// per-turn payload (`message`, `tool_results`).
///
/// The live `context` / `new_messages` handles are attached ONLY at the hook
/// call ([`prepare_next_turn_snapshot`]): storing them here would leave a
/// second reference into the run's `Arc<Context>` / `Arc<Vec<Message>>`
/// alive between turns, so the next turn's first [`Arc::make_mut`] would
/// deep-copy the whole transcript — every tool output included — once per
/// turn (O(turns²) bytes copied over a run).
#[doc(hidden)]
pub struct CompletedTurn {
    #[doc(hidden)]
    pub message: Arc<AssistantMessage>,
    #[doc(hidden)]
    pub tool_results: Arc<[ToolResultMessage]>,
    /// Zero-based index of the completed turn (the same value its
    /// `turn_start`/`turn_end` carried).
    #[doc(hidden)]
    pub turn_index: usize,
}

/// Record the turn that just completed for `prepare_next_turn`.
///
/// A no-op without the hook: nothing reads the snapshot, so the clones of the
/// turn's message and tool results — and the `CompletedTurn` itself — are
/// pure cost on the hook-free (production default) path.
#[doc(hidden)]
pub fn record_completed_turn(
    hook: Option<&PrepareNextTurnHook>,
    needs_completed: bool,
    completed: &mut Option<CompletedTurn>,
    turn_index: usize,
    message: &Arc<AssistantMessage>,
    tool_results: &Arc<[ToolResultMessage]>,
) {
    if hook.is_none() {
        return;
    }
    // `needs_completed == false` skips the per-turn assistant/tool-result
    // CLONES for hooks that only read live model/thinking cells; it must NOT
    // skip recording the completion marker: the call site gates the hook on
    // `last_completed_turn`, so an early return would disable the hook (and
    // with it the live mid-run model/thinking seam, PIR-SDK-012).
    *completed = Some(CompletedTurn {
        message: if needs_completed {
            Arc::clone(message)
        } else {
            Arc::new(AssistantMessage::default())
        },
        tool_results: if needs_completed {
            Arc::clone(tool_results)
        } else {
            Arc::from([])
        },
        turn_index,
    });
}

/// Build the snapshot [`PrepareNextTurnHook`] receives for a completed turn
/// (upstream `lastCompletedTurn = { message, toolResults, context,
/// newMessages }`). The context and produced-message handles are the loop's
/// LIVE handles, attached for the duration of the call only.
fn prepare_next_turn_snapshot(
    completed: &CompletedTurn,
    context: &Arc<Context>,
    new_messages: &Arc<Vec<Message>>,
) -> Arc<FinishTurnContext> {
    Arc::new(FinishTurnContext {
        turn_index: completed.turn_index,
        message: completed.message.clone(),
        tool_results: completed.tool_results.clone(),
        context: Arc::clone(context),
        new_messages: Arc::clone(new_messages),
    })
}

/// Invoke the `finish_turn` hook (when installed) with the completed-turn
/// snapshot.
async fn call_finish_turn(
    hook: Option<&FinishTurnHook>,
    turn_index: usize,
    message: &Arc<AssistantMessage>,
    tool_results: &Arc<[ToolResultMessage]>,
    context: &Arc<Context>,
    new_messages: &Arc<Vec<Message>>,
) -> Option<FinishTurnAction> {
    let hook = hook?;
    hook(FinishTurnContext {
        turn_index,
        message: Arc::clone(message),
        tool_results: Arc::clone(tool_results),
        // Shared, not cloned (see `FinishTurnContext::context`).
        context: Arc::clone(context),
        // Refcount bump: the hook sees the run's live produced list (the
        // former `to_vec` deep-cloned every message produced so far on EVERY
        // turn — O(turns x run)).
        new_messages: Arc::clone(new_messages),
    })
    .await
}

/// Resolve the `args` a `tool_execution_start` frame carries: the tool gate's
/// post-rewrite input when one was recorded, otherwise the assistant message's
/// call arguments (upstream `tool_execution_start.args`). Callers must invoke
/// this ONLY when at least one observer exists: the whole point of
/// [`emit_tool_progress`]'s subscriber check is that an observer-free run never
/// pays for this clone.
fn resolve_tool_start_args(message: &AssistantMessage, call_id: &str) -> JsonValue {
    // The assistant message's tool call is the single source of the start
    // frame's `args` (upstream's start frame carries the model's arguments; a
    // `tool_call` handler rewrite happens later, inside the scheduler's
    // preflight). The former `inputs` map was never populated by any path, so
    // it only added an empty lookup per start frame.
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolCall(call) if call.id == call_id => Some(JsonValue::Object(
                call.arguments
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            )),
            _ => None,
        })
        .unwrap_or(JsonValue::Null)
}

/// Emit one streamed tool lifecycle event: the host `AgentEvent` first, then
/// the extension `tool_execution_*` fan-out, exactly as the former
/// batch-completion loops did — just when the scheduler produces the event.
///
/// Returns whether a `Start` frame materialized the call's `args` (always
/// `false` for `End`). Production callers ignore the result; the
/// `#[doc(hidden)]` test seam below uses it to lock the no-subscriber fast
/// path: when neither a host event handler nor an extension handler is
/// installed, a `Start` returns BEFORE touching `inputs`/`message`.
async fn emit_tool_progress(
    events: &Option<EventHandler>,
    deps: &LoopDeps,
    turn: usize,
    message: &AssistantMessage,
    item: ToolProgressItem,
) -> bool {
    use crate::agent::tool_batch::ToolExecutionEvent;
    match &item.event {
        ToolExecutionEvent::Start {
            call_id,
            tool_name,
            parent_call_id,
            ..
        } => {
            let wants_host = events.is_some();
            let (wants_native, wants_js) = extension_event_faces(deps, "tool_execution_start");
            let wants_extension = wants_native || wants_js;
            // No observer at all: do not construct or clone the args. A tool
            // call's argument object can be arbitrarily large (file contents,
            // patches), so this is the hot-path cost this check removes.
            if !wants_host && !wants_extension {
                return false;
            }
            let mut args = resolve_tool_start_args(message, call_id);
            if wants_host {
                // A8: the `tool_execution_start` event payload must carry the
                // SAME args the host event carries. Re-reading `inputs` here
                // was wrong: `inputs` is only populated by a `tool_call`
                // extension gate, so a host with no extension gate (the phone
                // path) sent `args: null` even though the fallback above
                // resolved the real arguments from the assistant message.
                let host_args = if wants_extension {
                    // Both faces observe the value: pay exactly one clone.
                    args.clone()
                } else {
                    // Only the host event observes it: move, never clone.
                    std::mem::take(&mut args)
                };
                emit_lazy(events, || AgentEvent::ToolExecutionStart {
                    turn,
                    event: item.event.clone(),
                    args: host_args,
                });
            }
            if wants_extension {
                let call_id = call_id.clone();
                let tool_name = tool_name.clone();
                let parent_call_id = parent_call_id.clone();
                emit_extension_lazy(deps, "tool_execution_start", move || {
                    // Insert by move: a `json!` literal would re-serialize the
                    // already-owned `args` value, copying a call's complete
                    // argument object (file contents, patches) a second time.
                    let mut payload = serde_json::Map::with_capacity(5);
                    payload.insert(
                        "type".to_owned(),
                        JsonValue::String("tool_execution_start".to_owned()),
                    );
                    payload.insert("toolCallId".to_owned(), JsonValue::String(call_id));
                    payload.insert("toolName".to_owned(), JsonValue::String(tool_name));
                    payload.insert("args".to_owned(), args);
                    if let Some(parent) = parent_call_id {
                        payload.insert(
                            "parentToolCallId".to_owned(),
                            serde_json::Value::String(parent),
                        );
                    }
                    JsonValue::Object(payload)
                })
                .await;
            }
            true
        }
        ToolExecutionEvent::End {
            call_id,
            tool_name,
            is_error,
            duration_ms,
            parent_call_id,
            ..
        } => {
            let wants_host = events.is_some();
            let (wants_native, wants_js) = extension_event_faces(deps, "tool_execution_end");
            let wants_extension = wants_native || wants_js;
            // Same observer-free fast path as `Start`: the finalized result's
            // wire shape must not be cloned for a frame nobody reads.
            if !wants_host && !wants_extension {
                return false;
            }
            let mut result = item.result.unwrap_or(JsonValue::Null);
            if wants_host {
                let host_result = if wants_extension {
                    result.clone()
                } else {
                    std::mem::take(&mut result)
                };
                emit_lazy(events, || AgentEvent::ToolExecutionEnd {
                    turn,
                    event: item.event.clone(),
                    result: host_result,
                });
            }
            if wants_extension {
                let call_id = call_id.clone();
                let tool_name = tool_name.clone();
                let is_error = *is_error;
                let duration_ms = *duration_ms;
                let parent_call_id = parent_call_id.clone();
                emit_extension_lazy(deps, "tool_execution_end", move || {
                    // Insert by move (see the start arm): `result` is already
                    // an owned wire `Value`, so `json!` would copy the whole
                    // tool output again.
                    let mut payload = serde_json::Map::with_capacity(6);
                    payload.insert(
                        "type".to_owned(),
                        JsonValue::String("tool_execution_end".to_owned()),
                    );
                    payload.insert("toolCallId".to_owned(), JsonValue::String(call_id));
                    payload.insert("toolName".to_owned(), JsonValue::String(tool_name));
                    payload.insert("result".to_owned(), result);
                    payload.insert("isError".to_owned(), JsonValue::Bool(is_error));
                    if let Some(duration) = duration_ms {
                        payload.insert("durationMs".to_owned(), JsonValue::from(duration));
                    }
                    if let Some(parent) = parent_call_id {
                        payload.insert(
                            "parentToolCallId".to_owned(),
                            serde_json::Value::String(parent),
                        );
                    }
                    JsonValue::Object(payload)
                })
                .await;
            }
            false
        }
    }
}

/// Regression seam for the observer-free fast path in [`emit_tool_progress`]:
/// emit one caller-supplied frame and report whether a `Start` materialized
/// the call's args. Exposed only so the integration suite can assert that no
/// host event handler and no extension handler means zero args construction.
#[doc(hidden)]
pub async fn emit_tool_progress_for_test(
    events: &Option<EventHandler>,
    deps: &LoopDeps,
    turn: usize,
    message: &AssistantMessage,
    event: crate::agent::tool_batch::ToolExecutionEvent,
    result: Option<JsonValue>,
) -> bool {
    emit_tool_progress(
        events,
        deps,
        turn,
        message,
        ToolProgressItem { event, result },
    )
    .await
}

fn nested_event_sink(
    events: &Option<EventHandler>,
    extensions: &Option<crate::extensions::ExtensionHandle>,
    plugin_events: &Option<Arc<crate::plugins::PluginHost>>,
    turn: &Arc<AtomicUsize>,
) -> NestedEventSink {
    let events = events.clone();
    let extensions = extensions.clone();
    let plugin_events = plugin_events.clone();
    let turn = Arc::clone(turn);
    Arc::new(move |event: NestedToolEvent| {
        let events = events.clone();
        let extensions = extensions.clone();
        let plugin_events = plugin_events.clone();
        let turn = Arc::clone(&turn);
        Box::pin(async move {
            let event_name = match &event {
                NestedToolEvent::Start { .. } => "tool_execution_start",
                NestedToolEvent::End { .. } => "tool_execution_end",
            };
            // Build the host event only when a handler will receive it: the
            // event carries the call's args/result, and cloning those for an
            // observer-free run (bare embedders, print mode without a handler)
            // was pure per-nested-call cost.
            if events.is_some() {
                let current_turn = turn.load(Ordering::SeqCst);
                let agent_event = match &event {
                    NestedToolEvent::Start {
                        call_id,
                        tool_name,
                        args,
                        parent_call_id,
                    } => AgentEvent::ToolExecutionStart {
                        turn: current_turn,
                        event: crate::agent::tool_batch::ToolExecutionEvent::Start {
                            index: 0,
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            parent_call_id: Some(parent_call_id.clone()),
                        },
                        args: args.clone(),
                    },
                    NestedToolEvent::End {
                        call_id,
                        tool_name,
                        is_error,
                        duration_ms,
                        parent_call_id,
                        result,
                    } => AgentEvent::ToolExecutionEnd {
                        turn: current_turn,
                        event: crate::agent::tool_batch::ToolExecutionEvent::End {
                            index: 0,
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            is_error: *is_error,
                            duration_ms: *duration_ms,
                            parent_call_id: Some(parent_call_id.clone()),
                        },
                        result: result.clone(),
                    },
                };
                emit(&events, agent_event);
            }
            // Native and JS plugins observe nested starts/ends with the same
            // `parentToolCallId` payload, in the host's ordered list (P2-01).
            let wants_native = plugin_events
                .as_ref()
                .is_some_and(|host| host.has_native_handlers(event_name));
            let wants_js = extensions
                .as_ref()
                .is_some_and(|runtime| runtime.has_handlers(event_name));
            if wants_native || wants_js {
                let mut payload = nested_event_payload(&event);
                if let Some(host) = plugin_events.as_ref() {
                    if let Err(error) = host
                        .emit_with_runtime(extensions.as_ref(), event_name, &mut payload)
                        .await
                    {
                        crate::ext_diag!("[ext] {event_name} dispatch failed: {error}");
                    }
                } else if let Some(runtime) = extensions.as_ref() {
                    if let Err(error) = runtime.emit(event_name, &mut payload).await {
                        crate::ext_diag!("[ext] {event_name} dispatch failed: {error}");
                    }
                }
            }
        })
    })
}

/// Wire payload of one nested `tool_execution_*` event (upstream adds
/// `parentToolCallId`). Built only when a handler is registered for the event
/// (see [`nested_event_sink`]).
fn nested_event_payload(event: &NestedToolEvent) -> serde_json::Value {
    match event {
        NestedToolEvent::Start {
            call_id,
            tool_name,
            args,
            parent_call_id,
        } => serde_json::json!({
            "type": "tool_execution_start",
            "toolCallId": call_id,
            "toolName": tool_name,
            "args": args,
            "parentToolCallId": parent_call_id,
        }),
        NestedToolEvent::End {
            call_id,
            tool_name,
            is_error,
            duration_ms,
            parent_call_id,
            result,
        } => {
            let mut payload = serde_json::json!({
                "type": "tool_execution_end",
                "toolCallId": call_id,
                "toolName": tool_name,
                "result": result,
                "isError": is_error,
                "parentToolCallId": parent_call_id,
            });
            if let Some(duration) = duration_ms {
                payload["durationMs"] = serde_json::json!(duration);
            }
            payload
        }
    }
}

/// Consecutive identical single-tool executions before the loop intervenes.
///
/// Twenty turns of a genuinely unchanged call means no progress; a lower
/// threshold would cut legitimate polling (a model waiting for a build or a
/// file whose identical result is unchanged for a few polls), while the
/// measured runaway (487 identical calls) is caught at ~4% of its cost.
///
/// The FIRST trip injects a nudge into the next request instead of ending the
/// run (the call may be a legitimate poll whose result happens to be stable);
/// a SECOND trip of the same streak, after the model ignored the nudge, stops
/// the run with the terminal error below.
const REPEAT_STREAK_STOP: usize = 20;

/// Upper bound on nudges per run: the guard's own infinite-nudge loop (a model
/// that ignores every nudge while the underlying result keeps changing enough
/// to reset the streak) must still be bounded. Each nudge is only injected
/// after a full [`REPEAT_STREAK_STOP`] streak, so this is unreachable in a
/// normal run.
const REPEAT_NUDGE_LIMIT: usize = 3;

/// The steering text injected when the repeat guard trips for the first time.
/// The next request carries it as a user message, so the model can change
/// approach without the run being cut.
fn repeat_nudge_text(streak: usize) -> String {
    format!(
        "You have issued the same tool call with the same arguments and received the same result \
         {streak} times in a row. You are not making progress. Change your approach: do not repeat \
         this call unchanged — inspect the situation differently, try a different tool or \
         arguments, or finish the task and report what you have."
    )
}

/// Terminal error text for a run stopped at [`LoopDeps::max_turns`].
///
/// Hosts and harnesses match on the [`TURN_CAP_ERROR_PREFIX`] prefix: print
/// mode and the round-trip surfaces report the run as incomplete instead of a
/// silent success (upstream has no turn cap, so there is no upstream text to
/// mirror — a truncated run must not look like a finished one).
///
/// The text names the effective cap, the counting rule (one turn is one model
/// request; a message's tool calls execute as one batch) and the operator
/// knob (`PIR_MAX_TURNS`, or the SDK builder's `max_turns`), so a truncated
/// soak run is diagnosable from the terminal message alone.
pub const TURN_CAP_ERROR_PREFIX: &str = "Stopped after the maximum of";

/// The terminal error for a run that exhausted [`LoopDeps::max_turns`].
fn turn_cap_error(max_turns: usize, last: &AssistantMessage) -> AssistantMessage {
    AssistantMessage {
        api: last.api.clone(),
        provider: last.provider.clone(),
        model: last.model.clone(),
        stop_reason: StopReason::Error,
        error_message: Some(format!(
            "{TURN_CAP_ERROR_PREFIX} {max_turns} turns (turn limit reached; one turn is one \
             model request, not one tool call): the run is incomplete — the task was not \
             finished. Raise the limit with PIR_MAX_TURNS (print/RPC/server) or \
             AgentBuilder::max_turns (SDK) and re-run, or give the model a narrower task."
        )),
        timestamp: pir_ai_types::util::now_ms(),
        ..AssistantMessage::default()
    }
}

/// Terminal for the efficient profile's cumulative-token budget. It is
/// deliberately a `StopReason::Error` so no host can mistake a truncated run
/// for a successful finish.
fn token_budget_error(max_total_tokens: u64, last: &AssistantMessage) -> AssistantMessage {
    AssistantMessage {
        api: last.api.clone(),
        provider: last.provider.clone(),
        model: last.model.clone(),
        stop_reason: StopReason::Error,
        error_message: Some(format!(
            "{TURN_CAP_ERROR_PREFIX} cumulative token budget reached ({max_total_tokens} tokens): \
             the run is incomplete. Raise performance.maxTotalTokens or give the model a \
             narrower task."
        )),
        timestamp: pir_ai_types::util::now_ms(),
        ..AssistantMessage::default()
    }
}

/// Whether an error turn is worth re-issuing at the AGENT level (upstream
/// `AgentSession._isRetryableError`, agent-session.ts:3739-3743).
///
/// - Only a [`StopReason::Error`] qualifies; an abort is terminal.
/// - The retry decision is STRUCTURAL, never textual: the provider/transport
///   finalizer classifies the failure while it is still a typed `AiError` and
///   carries [`TurnRetryClass`](pir_ai_types::error::TurnRetryClass) on the
///   terminal message. Adapter prefixes ("OpenAI API error: …") and the
///   flattened text of `AiError::RetryExhausted` cannot hide the verdict.
///   Only [`TurnRetryClass::RetryableTurn`] may be re-issued; a
///   `TransportExhausted` verdict (the transport already spent its
///   `StreamOptions::max_retries` budget) and a `NonRetryable` verdict
///   terminate here, so the two budgets never multiply.
/// - A message produced outside those finalizers (a synthetic host/embedder
///   stream) carries no verdict and is never re-issued.
/// - For an explicitly retryable turn the transient-error text is still
///   required: the class says the transport rendered no verdict, while the
///   text says the failure itself is a transient (mid-stream drop, timeout,
///   premature stream end) rather than a permanent I/O/parse problem.
/// - Context overflow is compaction's job, not retry's (upstream excludes it
///   explicitly); the session's own overflow recovery still sees the terminal.
fn retryable_turn_error(
    message: &AssistantMessage,
    model: Option<&Model>,
    retry_class: Option<pir_ai_types::error::TurnRetryClass>,
) -> bool {
    use pir_ai_types::error::TurnRetryClass;

    if message.stop_reason != StopReason::Error {
        return false;
    }
    if retry_class != Some(TurnRetryClass::RetryableTurn) {
        return false;
    }
    if pir_ai_types::util::is_context_overflow(message, model.map(|model| model.context_window)) {
        return false;
    }
    pir_ai_types::util::is_retryable_assistant_error(message)
}

/// Digest of one single-call turn: tool name + canonical arguments + the
/// model-visible result (text + error flag). `structuredContent`/`details`
/// are excluded on purpose — they can vary without any model-visible change
/// (e.g. a shell result's `wall_time_seconds`).
fn batch_digest(message: &AssistantMessage, results: &[ToolResultMessage]) -> Option<u64> {
    let calls: Vec<_> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect();
    if calls.is_empty() || calls.len() != results.len() {
        return None;
    }
    use std::hash::{Hash, Hasher};
    /// Feeds serializer bytes straight into a hasher: no intermediate `String`
    /// for a potentially megabyte-sized tool-call argument object.
    struct HashWriter<'a, H: Hasher>(&'a mut H);
    impl<H: Hasher> std::io::Write for HashWriter<'_, H> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    calls.len().hash(&mut hasher);
    for call in calls {
        call.name.hash(&mut hasher);
        // `str::hash` writes the bytes then `0xff`; reproduce that exactly so
        // the digest is unchanged, without allocating the serialized string.
        let _ = serde_json::to_writer(HashWriter(&mut hasher), &call.arguments);
        hasher.write_u8(0xff);
    }
    for result in results {
        result.is_error.hash(&mut hasher);
        // The model-visible text is the concatenation of the text blocks.
        // Feeding the block bytes to the hasher in order and a single `0xff`
        // terminator afterwards is EXACTLY `str::hash` of that concatenation
        // (`Hash for str` writes the bytes, then `write_u8(0xff)`), so the
        // digest is unchanged — without building the concatenated `String`,
        // which copied every tool result once per batch just to hash it.
        for block in &result.content {
            if let ContentBlock::Text(part) = block {
                hasher.write(part.text.as_bytes());
            }
        }
        hasher.write_u8(0xff);
    }
    Some(hasher.finish())
}

/// Dispatch one non-assistant message's full lifecycle, in the order every
/// loop-produced message already uses (declaration / tool-result sites):
/// host `message_start` → extension `message_start` → extension `message_end`
/// (whose same-role replacement is applied) → host `message_end`. The caller
/// appends and persists the returned (finalized) message, so a replacement is
/// what the context, the produced list, and storage record.
///
/// `wire` overrides the extension payload shape for a message pir has no
/// `Message` variant for (a custom-message run: `role: "custom"`); a
/// replacement of such a message cannot deserialize and is rejected, which
/// matches the existing contract.
async fn emit_message_lifecycle(
    deps: &LoopDeps,
    options: &LoopOptions,
    turn: usize,
    mut message: Message,
    wire: Option<&JsonValue>,
) -> Message {
    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
        AgentEvent::MessageStart {
            turn,
            message: message.clone(),
        }
    });
    let start_wire = match wire {
        Some(wire) => wire.clone(),
        None => message_payload(&message),
    };
    emit_extension_lazy(
        deps,
        "message_start",
        || serde_json::json!({ "type": "message_start", "message": start_wire }),
    )
    .await;
    let expected_role = wire
        .and_then(|wire| wire.get("role"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| message.role().to_owned());
    let end_wire = match wire {
        Some(wire) => wire.clone(),
        None => message_payload(&message),
    };
    if let Some(replacement) = emit_message_end(
        deps,
        &expected_role,
        || serde_json::json!({ "type": "message_end", "message": end_wire }),
    )
    .await
    {
        message = replacement;
    }
    emit_lazy_if_message_lifecycle(&options.events, options.event_interest, || {
        AgentEvent::MessageEnd {
            turn,
            message: message.clone(),
        }
    });
    message
}

/// Announce one starting message (upstream `runAgentLoop`'s
/// `initialMessages`) and apply its lifecycle. `append` entries become part of
/// the loop's context and are persisted at their `message_end`; announce-only
/// entries (`LoopOptions::preamble_messages`, print) only rewrite the matching
/// transcript entry when a handler replaced it.
async fn apply_preamble_message(
    deps: &LoopDeps,
    options: &LoopOptions,
    entry: PreambleMessage,
    context: &mut Arc<Context>,
) -> crate::Result<Message> {
    let PreambleMessage {
        message,
        wire,
        append,
        persist,
    } = entry;
    let original = message;
    let finalized = emit_message_lifecycle(deps, options, 0, original.clone(), wire.as_ref()).await;
    if append {
        // The replacement is what enters the context and the producer's
        // storage (upstream mutates the live message object before the
        // session persists it at `message_end`).
        Arc::make_mut(context).messages.push(finalized.clone());
        match persist {
            Some(sink) => sink(finalized.clone()).await?,
            None => persist_message(options, || finalized.clone()).await,
        }
    } else if finalized != original {
        // The host already appended/persisted this message: rewrite the
        // transcript entry so later requests observe the replacement. L3: the
        // durable copy must follow too — otherwise a resumed session replays
        // the pre-replacement text against the model. `persist` is the host's
        // replacement sink (print passes one bound to the entry it wrote); a
        // host without one keeps its historical storage responsibility.
        let Some(index) = context
            .messages
            .iter()
            .rposition(|message| message == &original)
        else {
            crate::ext_diag!(
                "[ext] preamble message_end replacement has no matching transcript entry"
            );
            return Ok(finalized);
        };
        Arc::make_mut(context).messages[index] = finalized.clone();
        if let Some(sink) = persist {
            sink(finalized.clone()).await?;
        }
    }
    Ok(finalized)
}

/// Push queued steering/follow-up prompts into the context. Each injected
/// message goes through the same per-message persistence sink as
/// loop-produced messages ([`persist_message`]) and is recorded in
/// `new_messages` in sink order, so the post-run batch in the session layer
/// (`skip(already_persisted)`) counts it as already persisted — no duplicate
/// append and no gap. Skipping the sink would leave injected messages out of
/// the durable transcript entirely (crash recovery via `--continue` / server
/// reopen would lose them, and a settle-retry's storage projection would
/// rebuild its context without this run's steering).
///
/// A provider may return a full model-facing message (text plus image blocks)
/// or a custom message. A custom message carries its own wire shape and
/// storage sink ([`PromptMessage::custom`]): its custom entry is written by
/// that sink (with the `entry_appended` dispatch) instead of a regular message
/// entry, and it stays out of the produced list so the post-run batch cannot
/// duplicate it. A store-less host has no per-message sink, so the custom
/// message falls back to the produced list and enters the in-memory transcript
/// like every other injected message.
///
/// Background-origin follow-ups (A5) are the one exception: a completion
/// frame already has its durable copy in the `backgroundToolResult` custom
/// entry (which projects back as a user message on resume), so the live
/// injection enters the run's context only. Persisting it — or recording it
/// in `new_messages`, which the session's post-run batch persists — would
/// duplicate the frame in the resumed transcript. A host with no per-message
/// sink keeps the historical path: with no custom entry, its in-memory
/// transcript is the only copy.
async fn inject_prompts(
    deps: &LoopDeps,
    turn: usize,
    context: &mut Arc<Context>,
    provider: Option<&FollowUpFn>,
    new_messages: &mut Arc<Vec<Message>>,
    options: &LoopOptions,
) -> bool {
    let Some(provider) = provider else {
        return false;
    };
    let prompts = provider().await;
    if prompts.is_empty() {
        return false;
    }
    // Copy-on-write is triggered only now, with at least one message to
    // append: an empty poll (the common case, every turn, for every follow-up
    // source) must not deep-copy a transcript that a hook or observer still
    // shares.
    let context = Arc::make_mut(context);
    for prompt in prompts {
        let PromptMessage {
            message,
            wire,
            persist,
        } = prompt;
        let background_origin = options.persist_message.is_some()
            && message_text_of(&message)
                .is_some_and(crate::agent_session::background::is_background_result_frame);
        // Full message lifecycle (upstream announces queued messages through
        // the SAME `message_start`/`message_end` pair as every other message,
        // and a `message_end` replacement is what enters the transcript).
        // Background-origin frames are announced by their custom entry event
        // instead, so they skip the lifecycle below.
        if background_origin {
            // Live delivery only: the custom entry is the durable copy.
            context.messages.push(message);
            continue;
        }
        let message = emit_message_lifecycle(deps, options, turn, message, wire.as_ref()).await;
        context.messages.push(message.clone());
        // A custom message persists through its own entry sink. Only a
        // store-backed host has a per-message sink; a store-less host keeps
        // the produced-list path (its in-memory transcript is the only copy).
        if let Some(persist) = persist
            .as_ref()
            .filter(|_| options.persist_message.is_some())
        {
            match persist(message.clone()).await {
                Ok(()) => continue,
                Err(error) => {
                    // Fall through to the regular message entry so the
                    // content is not lost when the custom append failed.
                    crate::ext_diag!("[session] queued custom message persistence failed: {error}");
                }
            }
        }
        Arc::make_mut(new_messages).push(message.clone());
        persist_message(options, || message.clone()).await;
    }
    true
}

/// The text of a message that carries exactly one text block (the shape a
/// background completion frame has).
fn message_text_of(message: &Message) -> Option<&str> {
    let Message::User(user) = message else {
        return None;
    };
    let mut blocks = user.content.iter();
    let Some(ContentBlock::Text(text)) = blocks.next() else {
        return None;
    };
    blocks.next().is_none().then_some(text.text.as_str())
}

/// Append messages supplied by `prepare_next_turn` (upstream
/// `AgentLoopTurnUpdate.messages`): each goes through the full message
/// lifecycle (host and extension `message_start`/`message_end`, with the
/// handler replacement applied), enters the context and the run's produced
/// list, and is persisted exactly once at its `message_end`, the same
/// lifecycle the loop applies to its own produced messages and to injected
/// steering prompts.
async fn inject_messages(
    deps: &LoopDeps,
    turn: usize,
    context: &mut Arc<Context>,
    messages: Vec<Message>,
    new_messages: &mut Arc<Vec<Message>>,
    options: &LoopOptions,
) {
    if messages.is_empty() {
        return;
    }
    // See `inject_prompts`: an update that carries no messages (a
    // model/thinking-only replacement) must not deep-copy a shared
    // transcript.
    let context = Arc::make_mut(context);
    for message in messages {
        let message = emit_message_lifecycle(deps, options, turn, message, None).await;
        context.messages.push(message.clone());
        Arc::make_mut(new_messages).push(message.clone());
        persist_message(options, || message.clone()).await;
    }
}

fn emit(handler: &Option<EventHandler>, event: AgentEvent) {
    if let Some(handler) = handler {
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(event)))
        {
            tracing::error!(
                panic = %crate::agent::tool_execution::panic_payload_message(payload.as_ref()),
                "agent event handler panicked; continuing the run"
            );
        }
    }
}

/// [`emit`] with a lazily built event: the builder — which clones the small
/// payloads the event carries (`TurnEnd`/`StreamEnd` messages, one
/// tool-result message per call, the run result's produced messages) and
/// refcount-bumps the shared transcript (`AgentStart`/`TurnStart` contexts,
/// the `AgentEnd` result's context) — runs only when a handler is installed.
/// Without one the [`emit`] call dropped the event immediately, so the clone
/// was pure cost; the builder is a pure clone with no side effects, so
/// skipping it is not observable. Every remaining clone is paid only when a
/// handler exists, which is the contract the event's owned payload has.
fn emit_lazy(handler: &Option<EventHandler>, build: impl FnOnce() -> AgentEvent) {
    if let Some(handler) = handler {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handler(build());
        })) {
            tracing::error!(
                panic = %crate::agent::tool_execution::panic_payload_message(payload.as_ref()),
                "agent event handler panicked; continuing the run"
            );
        }
    }
}

/// [`emit_lazy`] for the message-lifecycle events a host may declare it does
/// not render. The build closure (and its owned message clones) never runs
/// when the host opted out.
fn emit_lazy_if_message_lifecycle(
    handler: &Option<EventHandler>,
    interest: AgentEventInterest,
    build: impl FnOnce() -> AgentEvent,
) {
    if interest.message_lifecycle {
        emit_lazy(handler, build);
    }
}

/// `TurnEnd.toolResults` payload: the shared slice when the host wants it,
/// otherwise an empty slice without cloning every result message.
fn turn_tool_results_event_shared(
    interest: AgentEventInterest,
    results: &Arc<[ToolResultMessage]>,
) -> Arc<[ToolResultMessage]> {
    if interest.turn_tool_results {
        Arc::clone(results)
    } else {
        Arc::from([])
    }
}

/// Bound on queued `message_update` events awaiting their QuickJS dispatch
/// (see [`MessageUpdateDispatcher`]). The stream loop keeps at most this many
/// events buffered ahead of the JS side; beyond it the loop waits for the
/// in-flight dispatch — bounded backpressure, never a dropped event.
///
/// Memory policy: the queue holds the per-delta WIRE STRINGS (O(delta) each,
/// built at [`MessageUpdateDispatcher::enqueue`] time), never the stream
/// events: an event's `partial` `Arc` is dropped before the enqueue returns, so
/// even a slow JS side can only hold `BOUND` delta-sized strings — and the
/// provider parser's accumulator stays unshared, which is what keeps its
/// copy-on-write mutation O(delta) instead of O(reply) per delta.
///
/// The same bound caps the native fan-out queue ([`NativeMessageUpdateDispatcher`]).
const MESSAGE_UPDATE_BACKLOG_BOUND: usize = 16;

/// Process-wide stream ids for [`MessageUpdateDispatcher`] (the internal
/// stream key of the `message_update` wire). One id per assistant-message
/// stream, monotonically increasing and never reused, so the JS-side per-stream
/// live message of a finished stream can never be re-anchored by a later
/// stream that happens to share its index space.
#[cfg(feature = "extensions")]
fn next_message_update_stream_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "extensions")]
pub use pir_js_runtime::tool_arg_baselines::ToolArgumentBaselines;

/// Ordered, non-blocking dispatcher for `message_update` extension events.
///
/// JS-visible semantics are unchanged: every stream event is dispatched
/// exactly once, in stream order (one FIFO queue, one in-flight dispatch), and
/// the backlog is drained before any other extension event can be dispatched
/// (`message_start` inside the stream; `message_end` and everything after it
/// only once [`consume_stream`] returned). What the loop owns is only the
/// *queue*: [`Self::enqueue`] serializes the stream event to its O(delta) wire
/// on this thread, DROPS the event (and with it the `partial` `Arc`) and never
/// awaits the QuickJS round trip, so the provider stream and the Rust-side
/// event consumers (TUI/RPC/session) run at provider speed while the JS side
/// catches up.
///
/// The wire is deliberately built HERE, on the stream's thread, and not on the
/// extension actor: a `message_update` event carries the streamed message
/// behind an `Arc`, and holding even one clone of it across the provider's next
/// delta turns the parser's copy-on-write mutation into a deep copy of the
/// whole accumulated reply (the ~630 MB of churn this lane removed). Building
/// the wire before the event is queued is what makes the parse in-place again.
#[cfg(feature = "extensions")]
struct MessageUpdateDispatcher {
    /// This stream's wire id (see [`next_message_update_stream_id`]).
    stream: u64,
    /// Per-`content_index` argument baselines for the `toolcall_delta` patch.
    tool_arguments: ToolArgumentBaselines,
    /// Queued per-delta wires awaiting their JS dispatch, oldest first.
    pending: std::collections::VecDeque<String>,
    in_flight: Option<BoxFuture<'static, ()>>,
}

/// Bounded, non-blocking dispatcher for `message_update` fan-out to the NATIVE
/// plugin list (the Rust half of the event, independent of the JS
/// [`MessageUpdateDispatcher`]).
///
/// The provider stream must never wait for a plugin: [`Self::enqueue`] builds
/// the reference payload, hands it to the queue, and only awaits when the
/// backlog reaches [`MESSAGE_UPDATE_BACKLOG_BOUND`] — the same bounded
/// backpressure the JS pipeline applies, so a slow Rust handler cannot grow
/// memory without bound and no delta is silently dropped. Deltas dispatch in
/// stream order; [`Self::drain`] runs before the loop's `message_end` and
/// `agent_end`, so a native consumer always observes the full sequence before
/// the terminal frames.
struct NativeMessageUpdateDispatcher {
    pending: std::collections::VecDeque<JsonValue>,
    in_flight: Option<BoxFuture<'static, ()>>,
    /// Build the full reference payload (including the cumulative
    /// `message.content`) instead of the compact O(delta) wire. Opted into by
    /// an [`crate::plugins::AgentPlugin::wants_message_update_content`]
    /// handler; `false` on the default hot path.
    full_content: bool,
}

/// Reference construction of the `message_update` payload (upstream shape:
/// `type`, the message, and the raw `assistantMessageEvent`) — the exact
/// values a JS handler observes for one stream delta.
///
/// The event tree already carries the full cumulative `partial` snapshot, and
/// `message` is that same message (`Message::Assistant` serializes as the
/// payload itself — one object carrying its own `role`), so `message` is taken
/// from the event tree instead of deep-cloning the message and serializing it
/// again. Both slots keep exactly the values the previous construction
/// (`serde_json::to_value(event)` + `message_payload(&Message::Assistant(..))`)
/// produced, and the payload object is assembled by moves so the two trees are
/// not copied a third time by `json!`.
///
/// NOTE (streaming hot path): the per-delta path does not call this — it would
/// pay O(reply) per delta for the two snapshot copies (the O(n^2)-per-reply
/// net). The stream wire classifies every event first
/// ([`crate::extensions::runtime::message_update_stream_json`]): terminal
/// events (no `partial`) cost one copy either way and still go through here, so
/// this reference and the reference route of the stream wire cannot drift
/// silently, while the per-delta route builds the live-message view without it.
/// For per-delta events the wire carries the scalars plus the delta, and the JS
/// read-only entry builds the equal live message; the equivalence is pinned by
/// `message_update_stream_wire_carries_the_delta_not_the_snapshot` and
/// `message_update_live_object_matches_the_reference_at_every_delta`.
pub fn message_update_payload(event: &AssistantMessageEvent) -> JsonValue {
    assistant_event_payload(event, true)
}

/// The compact `message_update` payload for the NATIVE (Rust) plugin fan-out.
///
/// Native handlers receive a `serde_json::Value` they own, and the reference
/// construction materializes the cumulative reply twice per delta (the event
/// tree plus the hoisted `message`) — O(reply) per delta, O(reply²) per reply,
/// the same shape the JS face used to pay. This construction keeps the
/// reference KEYS (`type`, `message`, `assistantMessageEvent`) and the
/// reference values for the O(1) scalar part of the message, but drops the
/// message's `content`: the per-delta event already carries the delta, and a
/// native consumer that wants the full text reads `message_end`, exactly like
/// the documented JS picture (`prelude.js.txt`: the live message is rebuilt
/// from deltas there too). Delivered payloads stay O(delta).
pub fn native_message_update_payload(event: &AssistantMessageEvent) -> JsonValue {
    assistant_event_payload(event, false)
}

/// Shared construction behind [`message_update_payload`] and
/// [`native_message_update_payload`]: `with_content` selects whether the
/// hoisted `message` carries the cumulative `content` (reference) or omits it
/// (compact).
fn assistant_event_payload(event: &AssistantMessageEvent, with_content: bool) -> JsonValue {
    if !with_content {
        // Compact route: never materialize the cumulative snapshot. The event
        // view forwards only the event's own fields (O(delta)) and the message
        // view carries the O(1) scalars. One combined serializer builds the
        // payload value directly; the previous form materialized the event and
        // message subtrees as separate `Value`s and then copied both into a
        // third map (three trees per delta instead of one).
        return serde_json::to_value(NativeMessageUpdateWire { event })
            .unwrap_or_else(|_| serde_json::json!({ "type": "message_update" }));
    }
    let assistant_event = match serde_json::to_value(event) {
        Ok(value) => value,
        Err(_) => JsonValue::Null,
    };
    let message_json = assistant_event
        .get("partial")
        .filter(|partial| partial.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "role": "assistant" }));
    let mut payload = serde_json::Map::new();
    payload.insert(
        "type".to_string(),
        JsonValue::String("message_update".to_string()),
    );
    payload.insert("message".to_string(), message_json);
    payload.insert("assistantMessageEvent".to_string(), assistant_event);
    JsonValue::Object(payload)
}

/// Single-pass compact `message_update` payload serializer: the exact
/// `{type, message, assistantMessageEvent}` object the compact route used to
/// assemble from two intermediate `serde_json::Value` trees. Serializing the
/// combined view straight into the target `Value` removes those intermediate
/// maps/arrays from every native per-delta dispatch (the message and event
/// subtrees are still built, but exactly once, in their final place).
struct NativeMessageUpdateWire<'a> {
    event: &'a AssistantMessageEvent,
}

impl serde::Serialize for NativeMessageUpdateWire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("type", "message_update")?;
        match assistant_event_partial(self.event) {
            Some(partial) => {
                map.serialize_entry("message", &NativePartialMessageWire::new(partial))?;
            }
            None => {
                map.serialize_entry("message", &RoleOnlyMessageWire { role: "assistant" })?;
            }
        }
        map.serialize_entry(
            "assistantMessageEvent",
            &crate::coding_agent::json::AssistantMessageEventWire::new(self.event),
        )?;
        map.end()
    }
}

/// The `{"role": "assistant"}` fallback slot of the compact wire.
#[derive(serde::Serialize)]
struct RoleOnlyMessageWire {
    role: &'static str,
}

/// The O(1) scalar view of a partial assistant message for the compact native
/// wire: every field EXCEPT the cumulative `content` (and the potentially
/// large `diagnostics`/`deferred` payloads), with the reference serde names.
/// Drift guard: `native_message_update_message_matches_reference_minus_content`
/// (tests/) compares it against the reference message on every stream shape.
#[derive(serde::Serialize)]
struct NativePartialMessageWire<'a> {
    role: &'a pir_ai_types::AssistantRole,
    api: &'a pir_ai_types::ApiId,
    provider: &'a pir_ai_types::ProviderId,
    model: &'a str,
    #[serde(rename = "responseModel", skip_serializing_if = "Option::is_none")]
    response_model: Option<&'a str>,
    #[serde(rename = "responseId", skip_serializing_if = "Option::is_none")]
    response_id: Option<&'a str>,
    usage: &'a pir_ai_types::Usage,
    #[serde(rename = "stopReason")]
    stop_reason: pir_ai_types::StopReason,
    #[serde(rename = "errorMessage", skip_serializing_if = "Option::is_none")]
    error_message: Option<&'a str>,
    #[serde(rename = "rawStopReason", skip_serializing_if = "Option::is_none")]
    raw_stop_reason: Option<&'a str>,
    #[serde(rename = "endTurn", skip_serializing_if = "Option::is_none")]
    end_turn: Option<bool>,
    #[serde(
        rename = "providerThinkingLevel",
        skip_serializing_if = "Option::is_none"
    )]
    provider_thinking_level: Option<&'a str>,
    #[serde(rename = "thinkingLevel", skip_serializing_if = "Option::is_none")]
    thinking_level: Option<&'a ThinkingLevel>,
    #[serde(rename = "durationMs", skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    timestamp: u64,
}

impl<'a> NativePartialMessageWire<'a> {
    pub(crate) fn new(partial: &'a AssistantMessage) -> Self {
        Self {
            role: &partial.role,
            api: &partial.api,
            provider: &partial.provider,
            model: partial.model.as_str(),
            response_model: partial.response_model.as_deref(),
            response_id: partial.response_id.as_deref(),
            usage: &partial.usage,
            stop_reason: partial.stop_reason,
            error_message: partial.error_message.as_deref(),
            raw_stop_reason: partial.raw_stop_reason.as_deref(),
            end_turn: partial.end_turn,
            provider_thinking_level: partial.provider_thinking_level.as_deref(),
            thinking_level: partial.thinking_level.as_ref(),
            duration_ms: partial.duration_ms,
            timestamp: partial.timestamp,
        }
    }
}

async fn consume_stream(
    deps: &LoopDeps,
    mut stream: AssistantMessageEventStream,
    turn: usize,
    handler: &Option<EventHandler>,
    event_interest: AgentEventInterest,
    run_started_at: Option<std::time::Instant>,
) -> AssistantMessage {
    let mut final_message = AssistantMessage::default();
    // The assistant `message_start` fires once per stream, with the first
    // partial (upstream emits it on the stream's `start` event,
    // agent-loop.ts:416-421); a stream with no start event emits it with the
    // final message instead (agent-loop.ts:451-456).
    let mut message_start_emitted = false;
    // `message_update` dispatches are queued, not awaited per delta: the loop
    // stays at provider speed and the JS side catches up in order (see
    // [`MessageUpdateDispatcher`]). The backlog is drained before the stream
    // returns, so `message_end` and later extension events still observe every
    // update first.
    #[cfg(feature = "extensions")]
    let mut updates = MessageUpdateDispatcher::new();
    // Native consumers ride an independent bounded pipeline: their face is
    // never the JS wire, and a builtin-only plan has no JS handler at all.
    // The payload stays compact unless a native handler explicitly opted into
    // the full cumulative content.
    let native_full_content = deps
        .plugin_events
        .as_ref()
        .is_some_and(|host| host.wants_message_update_content());
    let mut native_updates = NativeMessageUpdateDispatcher::new(native_full_content);
    while let Some(event) = stream.next().await {
        // First provider stream event of the process, measured from the run
        // start (network/transport latency included).
        if let Some(run_started_at) = run_started_at {
            crate::config::timings::log_phase_once(
                "provider.first_stream_event",
                "provider.first_stream_event",
                run_started_at.elapsed(),
            );
        }
        if !message_start_emitted {
            if let Some(partial) = assistant_event_partial(&event) {
                message_start_emitted = true;
                if event_interest.message_lifecycle {
                    emit(
                        handler,
                        AgentEvent::StreamStart {
                            turn,
                            message: partial.clone(),
                        },
                    );
                }
                emit_extension_lazy(deps, "message_start", || {
                    serde_json::json!({
                        "type": "message_start",
                        "message": value_payload(partial),
                    })
                })
                .await;
            }
        }
        if let AssistantMessageEvent::Done { message, .. }
        | AssistantMessageEvent::Error { error: message, .. } = &event
        {
            final_message = message.clone();
            // L4: the fallback `message_start` (a stream that never emitted a
            // start event) belongs BEFORE the terminal `message_update`, the
            // same order a normal stream has. Emitting it after the loop put
            // `message_update(Done)` ahead of `message_start` for providers
            // whose first event is terminal.
            if !message_start_emitted {
                message_start_emitted = true;
                let mut started = final_message.clone();
                let _ = pir_ai_types::error::take_turn_retry_class(&mut started);
                if event_interest.message_lifecycle {
                    emit(
                        handler,
                        AgentEvent::StreamStart {
                            turn,
                            message: started.clone(),
                        },
                    );
                }
                emit_extension_lazy(deps, "message_start", || {
                    serde_json::json!({
                        "type": "message_start",
                        "message": value_payload(&started),
                    })
                })
                .await;
            }
        }
        // The terminal event is ABOUT to be dispatched to every `message_update`
        // consumer: `--mode json`/RPC stdout, the session-event wire, and the
        // JS/native handler fan-out all serialize it as-is. When it carries
        // this provider finalizer's internal retry-class carrier, take the
        // verdict HERE — the loop needs it, but no consumer frame may contain
        // it. `final_message` above already kept the verdict (the loop takes it
        // from there, `agent_loop.rs` post-finalization). Non-terminal events
        // carry no carrier; Done messages never carry one.
        let mut event = event;
        if let AssistantMessageEvent::Error { error: message, .. } = &mut event {
            let _ = pir_ai_types::error::take_turn_retry_class(message);
        }
        // `message_update` (upstream: token-by-token assistant streaming).
        // The event is queued after the loop's own consumers got it, and
        // [`MessageUpdateDispatcher::enqueue`] serializes it to its O(delta)
        // wire and drops it before its first await (the `partial` `Arc` is
        // released right there), so a slow QuickJS dispatch can no longer delay
        // the TUI/RPC stream and the provider parser's next mutation stays
        // unique: the loop's per-delta work is proportional to the delta, never
        // to the accumulated reply.
        // Each face gets the event once: the JS runtime through its compact
        // wire, the native plugins through the reference payload. With
        // neither face interested it goes straight to the host handler (no
        // clone, no payload).
        let wants_js_updates = deps
            .extensions
            .as_ref()
            .is_some_and(|runtime| runtime.has_handlers("message_update"));
        let wants_native_updates = deps
            .plugin_events
            .as_ref()
            .is_some_and(|host| host.has_native_handlers("message_update"));
        if wants_js_updates || wants_native_updates {
            // Build both faces' wires while the event is still borrowed, then
            // hand the ORIGINAL event to the loop handler: with either face
            // active the old code cloned the whole event (delta `String` plus
            // the partial `Arc`) only to drive the dispatchers and dropped
            // that clone right after, which is one avoidable allocation per
            // streamed delta on the extension-enabled path.
            #[cfg(feature = "extensions")]
            let js_wire = wants_js_updates.then(|| updates.wire_for(&event));
            let native_payload = wants_native_updates.then(|| native_updates.payload_for(&event));
            emit(handler, AgentEvent::StreamEvent { turn, event });
            if let Some(payload) = native_payload {
                native_updates.enqueue_payload(deps, payload).await;
            }
            #[cfg(feature = "extensions")]
            if let Some(wire) = js_wire {
                updates.enqueue_wire(deps, wire).await;
            }
        } else {
            emit(handler, AgentEvent::StreamEvent { turn, event });
        }
    }
    #[cfg(feature = "extensions")]
    updates.drain(deps).await;
    native_updates.drain(deps).await;
    if !message_start_emitted {
        // The fallback `message_start` carries the terminal message: emit a
        // carrier-free view (the caller still takes the verdict from the
        // returned `final_message`).
        let mut started = final_message.clone();
        let _ = pir_ai_types::error::take_turn_retry_class(&mut started);
        if event_interest.message_lifecycle {
            emit(
                handler,
                AgentEvent::StreamStart {
                    turn,
                    message: started.clone(),
                },
            );
        }
        emit_extension_lazy(deps, "message_start", || {
            serde_json::json!({
                "type": "message_start",
                "message": value_payload(&started),
            })
        })
        .await;
    }
    final_message
}

/// The in-flight assistant message carried by a provider stream event
/// (upstream `event.partial`); `None` for terminal events whose message the
/// caller finalizes separately.
pub fn assistant_event_partial(event: &AssistantMessageEvent) -> Option<&AssistantMessage> {
    match event {
        AssistantMessageEvent::Start { partial }
        | AssistantMessageEvent::TextStart { partial, .. }
        | AssistantMessageEvent::TextDelta { partial, .. }
        | AssistantMessageEvent::TextEnd { partial, .. }
        | AssistantMessageEvent::ThinkingStart { partial, .. }
        | AssistantMessageEvent::ThinkingDelta { partial, .. }
        | AssistantMessageEvent::ThinkingEnd { partial, .. }
        | AssistantMessageEvent::ToolCallStart { partial, .. }
        | AssistantMessageEvent::ToolCallDelta { partial, .. }
        | AssistantMessageEvent::ToolCallEnd { partial, .. } => Some(&**partial),
        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => None,
    }
}

/// Reconstruct the set of tool names the transcript already declares to the
/// model (upstream `getCurrentTools(transcript)`): the accumulated
/// `toolsAdded` minus `toolsRemoved` across the transcript's system
/// declaration messages. `None` when the transcript carries no declarations.
pub fn declared_tool_names(messages: &[Message]) -> Option<std::collections::BTreeSet<String>> {
    let mut declared: Option<std::collections::BTreeSet<String>> = None;
    for message in messages {
        let Message::System(system) = message else {
            continue;
        };
        if let Some(added) = &system.tools_added {
            let set = declared.get_or_insert_with(Default::default);
            for tool in added {
                set.insert(tool.name.clone());
            }
        }
        if let Some(removed) = &system.tools_removed {
            let set = declared.get_or_insert_with(Default::default);
            for tool in removed {
                set.remove(&tool.name);
            }
        }
    }
    declared
}

/// Re-resolve the request's tool declarations from the session's live
/// active-set cell before every provider request.
///
/// The session host builds its loadout once per settle iteration and print
/// once per prompt run, so `context.tools` is seeded for the whole run.
/// `tool_search` (and MCP discovery activation) write the loaded names into
/// [`crate::agent::tool_execution::ToolSessionEnv::active_override`] while
/// the run is in flight; upstream `setActiveTools` rebuilds the prompt at
/// that moment, so the next model call already sees the matches. This is
/// that rebuild hook: when the cell changed since the previous request,
/// declarations that left the active set are dropped and newly active tools
/// are appended with the shared builder's schema shape (`background`
/// argument included). Existing declarations are kept verbatim, so
/// `prepareLoadout` description rewrites and hidden declarations from the
/// run's seed stay intact.
fn refresh_context_tools_from_active_cell(
    context: &mut Arc<Context>,
    deps: &LoopDeps,
    last_active_cell: &mut Option<Vec<String>>,
) {
    let Some(env) = deps.session_env.as_ref() else {
        return;
    };
    let Some(cell) = env.active_override.as_ref() else {
        return;
    };
    let current = cell
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if current == *last_active_cell {
        return;
    }
    *last_active_cell = current.clone();
    let Some(active) = current else {
        return;
    };
    let declared = crate::agent::tool_execution::declared_tools(&deps.tools, &active);
    let Some(definitions) = Arc::make_mut(context).tools.as_mut() else {
        return;
    };
    let declared_names: std::collections::BTreeSet<&str> =
        declared.iter().map(|tool| tool.name()).collect();
    definitions.retain(|tool| declared_names.contains(tool.name.as_str()));
    let existing: std::collections::BTreeSet<String> =
        definitions.iter().map(|tool| tool.name.clone()).collect();
    let added: Vec<Arc<dyn crate::agent::tool_execution::AgentTool>> = declared
        .into_iter()
        .filter(|tool| !existing.contains(tool.name()))
        .collect();
    if !added.is_empty() {
        definitions.extend(crate::agent::tool_execution::declared_tool_definitions(
            &added,
            &Default::default(),
            &Default::default(),
        ));
    }
}

/// declareToolChanges (upstream agent-loop.ts:333-375): compute the delta
/// between the last declared tool set and the request's executable
/// definitions; when it differs, return the system message that declares
/// `toolsAdded`/`toolsRemoved` (pushed by the caller before the request) and
/// update the tracked set. `None` when the sets match.
fn declare_tool_changes(
    context: &Context,
    last_declared: &mut std::collections::BTreeSet<String>,
) -> Option<Message> {
    let definitions = context.tools.as_ref()?;
    let added: Vec<Tool> = definitions
        .iter()
        .filter(|tool| !last_declared.contains(&tool.name))
        .cloned()
        .collect();
    // Diff against a borrowed view of the request's tool names: the owned set
    // (one `String` per name) is only built when the declaration changes, so
    // the common unchanged-turn path allocates no per-name copies.
    let current: std::collections::BTreeSet<&str> =
        definitions.iter().map(|tool| tool.name.as_str()).collect();
    let removed: Vec<pir_ai_types::ToolReference> = last_declared
        .iter()
        .filter(|name| !current.contains(name.as_str()))
        .map(|name| pir_ai_types::ToolReference { name: name.clone() })
        .collect();
    if added.is_empty() && removed.is_empty() {
        return None;
    }
    *last_declared = current.into_iter().map(str::to_owned).collect();
    Some(Message::System(UserMessage {
        role: UserRole::System,
        content: Vec::new(),
        tools_added: if added.is_empty() { None } else { Some(added) },
        tools_removed: if removed.is_empty() {
            None
        } else {
            Some(removed)
        },
        sections: None,
        timestamp: pir_ai_types::util::now_ms(),
    }))
}

/// Build a callback backed by the real provider registry.
///
/// A `prepare_request`-replaced model takes precedence over the baked model;
/// a replaced thinking level (different from the options' baked level)
/// replaces `options.reasoning`.
pub fn registry_stream(
    registry: Arc<ProviderRegistry>,
    model: Model,
    options: StreamOptions,
) -> StreamFn {
    let base_thinking = options.reasoning.unwrap_or(ThinkingLevel::Off);
    Box::new(move |request: ProviderRequest| {
        let registry = registry.clone();
        let model = request.model.unwrap_or_else(|| model.clone());
        let mut options = options.clone();
        if request.thinking_level != base_thinking {
            options.reasoning = Some(request.thinking_level);
        }
        Box::pin(async move {
            let mut stream = registry.stream(model, request.context, options);
            let mut final_message = AssistantMessage::default();
            while let Some(event) = stream.next().await {
                if let AssistantMessageEvent::Done { message, .. }
                | AssistantMessageEvent::Error { error: message, .. } = event
                {
                    final_message = message;
                }
            }
            final_message
        })
    })
}

/// Build a callback backed by the real provider registry without auth lookup.
/// This is used for explicitly configured local or pi-compatible providers.
pub fn registry_stream_unchecked(
    registry: Arc<ProviderRegistry>,
    model: Model,
    options: StreamOptions,
) -> StreamFn {
    let base_thinking = options.reasoning.unwrap_or(ThinkingLevel::Off);
    Box::new(move |request: ProviderRequest| {
        let registry = registry.clone();
        let model = request.model.unwrap_or_else(|| model.clone());
        let mut options = options.clone();
        if request.thinking_level != base_thinking {
            options.reasoning = Some(request.thinking_level);
        }
        Box::pin(async move {
            let mut stream = registry.stream_unchecked(model, request.context, options);
            let mut final_message = AssistantMessage::default();
            while let Some(event) = stream.next().await {
                if let AssistantMessageEvent::Done { message, .. }
                | AssistantMessageEvent::Error { error: message, .. } = event
                {
                    final_message = message;
                }
            }
            final_message
        })
    })
}

/// Convert a finalized tool call into an upstream-compatible tool-result
/// message referencing the assistant message that requested it.
///
/// `nested_calls` carries the bounded record of calls the tool made through
/// its nested-call capability, `duration_ms` the monotonic execution time,
/// and `structured_content` the tool's machine-readable output. `usage` is the
/// tool-result message usage: a `tool_result` handler's report (upstream
/// merge), the `afterToolCall` hook's usage, or their combination with nested
/// call usage when present.
fn to_tool_result_message(
    finalized: crate::agent::tool_batch::FinalizedToolCall,
    assistant: &AssistantMessage,
    nested_calls: Option<pir_ai_types::NestedToolCalls>,
    usage: Option<pir_ai_types::Usage>,
    max_text_bytes: usize,
) -> ToolResultMessage {
    // Consume the finalized call: the tool result's text, details, structured
    // content and images MOVE into the message. The previous `&` signature
    // deep-copied the whole content string (and details/images) per result on
    // top of the message being a fresh owner; every observable value is the
    // same, only the redundant copy is gone.
    let crate::agent::tool_batch::FinalizedToolCall {
        index: _,
        call_id,
        tool_name,
        result,
        usage: _,
        duration_ms,
    } = finalized;
    let ToolResult {
        content,
        images,
        details,
        structured_content,
        is_error,
        blocked: _,
        terminate: _,
    } = result;
    let mut content_blocks = vec![ContentBlock::Text(TextContent {
        text: truncate_tool_result_text(content, max_text_bytes),
        text_signature: None,
    })];
    // Image blocks (upstream tool results carry `{type: "image"}` blocks; the
    // adapter transform downgrades them for non-vision models).
    content_blocks.extend(images.into_iter().map(|image| {
        ContentBlock::Image(pir_ai_types::ImageContent {
            data: image.data,
            mime_type: image.mime_type,
        })
    }));
    ToolResultMessage {
        role: ToolResultRole::ToolResult,
        tool_call_id: call_id,
        tool_name,
        content: content_blocks,
        details,
        usage,
        added_tool_names: Vec::new(),
        structured_content,
        nested_calls: nested_calls.map(Box::new),
        is_error,
        duration_ms,
        timestamp: assistant.timestamp,
    }
}

/// Efficient-profile tool-result truncation. `0` is the historical unlimited
/// path. The marker is included in the final budget; head and tail each get
/// half of the remaining bytes and are cut on UTF-8 boundaries.
///
/// Takes the text by value: an untruncated result (the default profile, and
/// any result under the cap) MOVES its text into the message instead of
/// copying it — a large shell/read body is otherwise duplicated once per
/// result on the way into the transcript.
fn truncate_tool_result_text(text: String, max_bytes: usize) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text;
    }
    let marker = format!(
        "\n\n[... tool result truncated: {} bytes omitted ...]\n\n",
        text.len().saturating_sub(max_bytes)
    );
    if marker.len() >= max_bytes {
        return marker.chars().take(max_bytes / 4).collect();
    }
    let keep = max_bytes - marker.len();
    let mut head_end = keep / 2;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(keep - head_end);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
}
// Sub-module surfaces: the loop stages below the facade keep their historical
// paths; siblings reach the moved items via `super::`.

mod deps;
pub use deps::*;
mod dispatcher;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use dispatcher::*;
mod events;
pub use events::*;
mod loop_body;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use loop_body::*;
mod messages;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use messages::*;
mod nested;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use nested::*;
mod options;
pub use options::*;
mod repair;
pub use repair::*;
mod run_entry;
pub use run_entry::*;
mod schemas;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use schemas::*;
mod turn;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use turn::*;
mod visible;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use visible::*;
mod wire;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use wire::*;
