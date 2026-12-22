//! RPC mode: headless operation of the agent over JSON lines on stdin/stdout
//! (upstream `packages/coding-agent` RPC mode, adapted to pir's session
//! facade).
//!
//! Protocol:
//! - Commands are JSON objects sent to stdin, one per line (LF-delimited,
//!   optional trailing `\r` is stripped).
//! - Responses are JSON objects with `type: "response"` carrying the command
//!   name, an optional correlation `id`, `success`, and `data`/`error`.
//!   Prompt and steer/follow-up responses carry `data.disposition`
//!   (upstream `PromptDisposition`/`QueuedInputDisposition`); a rejected
//!   prompt (empty text, no session) carries `data.disposition: "dropped"`
//!   in its error response for protocol symmetry.
//! - Agent events are streamed BARE at top level, one JSON object per line,
//!   exactly like upstream rpc-mode.ts (`output(toJsonEvent(event))`); the
//!   objects are the upstream session-event shapes (see
//!   [`crate::coding_agent::json::to_json_event`], the same serializer the
//!   JSON print mode uses — `message_update` lines carry the hoisted `usage`
//!   and the partial-stripped `assistantMessageEvent`, no cumulative
//!   `message` snapshot).
//!
//! Supported commands: `hello`, `list`, `create`, `attach`, `prompt` (async;
//! events stream back; a prompt arriving while the agent streams requires an
//! explicit `streamingBehavior` (`"steer"`/`"followUp"`) and is otherwise
//! rejected, upstream agent-session.ts:2014-2022), `steer`, `follow_up`,
//! `abort`, `get-state` (legacy alias, no payload), `get_state`, `compact`
//! (the full upstream `CompactionResult`, `usage`/`details` included),
//! `get_messages` (the complete `session.messages` view by default,
//! `view: "llm"` for the old context projection), `get_commands` (full
//! `sourceInfo`), and the upstream session-control surface, plus the pir-only
//! background tool-call members (upstream pi has no background-call concept,
//! `TOOL-BACKGROUND-SCOPE.md` §2.5): `background_calls` (in-flight snapshot
//! array), `abort_background` (`{inFlight}`, `callId` in the request) and
//! `abort_all_background` (cancelled count). Every input line is dispatched
//! on its own task (upstream `void handleInputLine(line)`, rpc-mode.ts:796):
//! a long-running command (bash, compaction, an in-flight prompt) never
//! blocks the read loop, so `abort`/`abort_bash`/`steer` stay reachable
//! while it runs; responses are correlated by their request id. Logs stay on
//! stderr; stdout carries only protocol lines.
//!
//! Extension UI: the attached session's extension runtime runs with
//! `has_ui: true`, so `ctx.ui.select/confirm/input/editor` produce
//! `Notification::DialogRequest`s. A poller drains presentation-class
//! notifications and forwards them as `extension_ui_request` protocol lines
//! (upstream rpc-mode.ts `createExtensionUIContext` + rpc-types.ts wire
//! shapes); the client answers with `extension_ui_response {id, ...}` frames
//! which resolve the pending dialog through
//! `ExtensionHandle::respond_dialog`. An unanswered dialog resolves `null`
//! after the runtime's dialog TTL (the pir headless fail-safe), so a client
//! without response support degrades instead of wedging the run.
//!
//! The stdout channel is bounded (backpressure: the run's event handler
//! blocks when the client cannot keep up, mirroring upstream's awaited
//! writes) and a dead writer ends the session instead of silently dropping
//! every further response.

// RPC diagnostics must never panic when the client closes stderr (or the
// merged stdout+stderr pipe): `eprintln!` would, and the panic hook would
// persist a bogus crash. Route every diagnostic through the fallible writer.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        let _ = crate::coding_agent::output::write_stderr_line(&format!($($arg)*));
    }};
}

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use serde_json::{json, Map, Value};

use crate::agent_session::phone_child::{self, InlinePromptAction, InlinePromptImage};
use crate::agent_session::{AgentSession, CustomRunMessage};
use crate::config::Config;
use crate::extensions::Notification;
use crate::session_manager::SessionManager;
use pir_ai_types::{ContentBlock, ImageContent, Message};

/// Capacity of the bounded stdout channel. A healthy client never fills it;
/// a stalled one applies backpressure to the run instead of buffering
/// without limit.
const OUT_CHANNEL_CAPACITY: usize = 256;

/// Per-line input bound for the JSON-line protocol, mirroring the CBOR
/// framing limit style (`protocol::framing::DEFAULT_MAX_FRAME_LENGTH`,
/// also 16 MiB): a run of bytes without a newline can no longer grow the
/// reader's buffer without bound. An over-limit line is reported as a
/// `parse` error response and the session ends — an unterminated line
/// cannot be skipped safely.
const DEFAULT_MAX_LINE_LENGTH: usize = 16 * 1024 * 1024;

/// Largest number of input lines dispatched concurrently. Each line gets its
/// own task (a long `bash`/`compact`/prompt must not block `abort`), but a
/// client that pipelines thousands of lines without reading responses must
/// not create thousands of tasks: past this many in-flight commands the extra
/// line is answered with a structured error instead.
const MAX_CONCURRENT_COMMAND_DISPATCHES: usize = 16;

/// Whether one more command may be dispatched with `running` already in
/// flight. Used by the serve loop and pinned by
/// `rpc_command_dispatch_is_bounded`.
#[doc(hidden)]
pub fn command_dispatch_admits(running: usize) -> bool {
    running < MAX_CONCURRENT_COMMAND_DISPATCHES
}

/// The in-flight slot of one dispatched command: decrements the count on
/// drop, so a task that panics or is cancelled still frees its slot.
struct DispatchSlot(Arc<AtomicUsize>);

impl Drop for DispatchSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How often the extension-UI bridge polls the attached session's extension
/// runtime for new presentation-class notifications (dialogs, title,
/// editor, widgets). Upstream emits synchronously from the JS call; pir's
/// notification queue is pull-based, so the poll adds at most one interval
/// of latency.
const UI_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Idle ceiling for the extension-UI poll: an empty poll backs off by
/// doubling from [`UI_POLL_INTERVAL`] up to this, and any drained notification
/// snaps it back to the base. 500 ms keeps a dialog's latency invisible while
/// an idle session wakes twice a second instead of twenty times.
const UI_POLL_MAX_INTERVAL: Duration = Duration::from_millis(500);

/// Idle cadence for the extension shutdown watcher (see `serve`): with no
/// command arriving and no run settling, nothing else re-checks the latch, so
/// an idle `ctx.shutdown()` (upstream issue #11599 / fix #11746) needs a tick.
/// The check is one mutex plus a short vector scan, and it only runs while the
/// host is idle.
const SHUTDOWN_IDLE_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Upper bound on how long the shutdown-signal arm waits for an in-flight run
/// to settle before tearing down anyway. The `agent_settled` observer fires
/// its notification in the same event dispatch where the run's claims clear,
/// so the wait is normally sub-tick; the cap only guards a wedged run.
const SHUTDOWN_IDLE_WAIT_MS: u32 = 5_000;
/// Budget for `abort`/storage-replacement settle waits. A tool that ignores the
/// abort signal must not hang a lifecycle command forever; the SDK's
/// `shutdown`/`dispose` use the same 2 s ceiling.
const RPC_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Budget for the response-ordering barrier on a lifecycle command
/// (`compact`/`new_session`/`switch_session`/`fork`/`clone`).
///
/// The barrier is pushed through the BLOCKING session-event line channel: a
/// client that stops draining stdout fills `OUT_CHANNEL_CAPACITY`, the
/// forwarder parks on its blocking send, and both the queueing task and the
/// barrier wait would otherwise never return — leaving the command unanswered
/// and the read loop unable to dispatch the next input (including `abort`).
/// Ordering a response is a best-effort courtesy, so it gets a short budget
/// and the command proceeds on expiry.
const SESSION_EVENT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the exit path waits for a healthy writer flush (PIR-BIN-150). A
/// writer blocked on `write_all` (a client that never drains stdout) is killed
/// with the process anyway, so only a short grace is useful; the old 5 s wait
/// ran full on every post-prompt exit.
const WRITER_DRAIN_FLUSH: Duration = Duration::from_millis(200);

/// The next extension-UI poll interval: `found` (the last poll drained at
/// least one notification) resets to the 50 ms base; an empty poll doubles the
/// current interval up to the 500 ms ceiling. Pure so the backoff policy can
/// be pinned without timing the poller.
#[doc(hidden)]
pub fn ui_poll_interval(current: Duration, found: bool) -> Duration {
    if found {
        UI_POLL_INTERVAL
    } else {
        current.saturating_mul(2).min(UI_POLL_MAX_INTERVAL)
    }
}

/// Sequence for fire-and-forget UI request ids (upstream uses fresh UUIDs;
/// the `ui-` prefix keeps them disjoint from the numeric dialog ids, so a
/// stray client reply to a fire-and-forget request can never be
/// misattributed to a pending dialog).
static UI_REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn fire_and_forget_ui_id() -> String {
    format!("ui-{}", UI_REQUEST_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// RAII guard for the RPC prompt streaming claim (`RpcServerState
/// .prompt_claim`): resets the claim when dropped — including when the
/// spawned prompt task panics or is cancelled mid-await, where a post-await
/// `store(false)` never runs and every later prompt would be rejected with
/// "agent is streaming" forever. The field is public so tests can exercise
/// the drop/unwind semantics against a standalone flag.
pub struct PromptClaimGuard(pub Arc<AtomicBool>);

impl Drop for PromptClaimGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// RAII guard for one session-storage replacement's exclusive claim
/// (`RpcServerState::storage_claim`): held from the abort of the in-flight run
/// through the actual storage swap, so a concurrent prompt cannot start
/// against the outgoing transcript and a second `new_session` /
/// `switch_session` / fork cannot interleave with the replacement. Resets on
/// drop, including every error path.
struct StorageClaimGuard(Arc<AtomicBool>);

impl Drop for StorageClaimGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// How one RPC `prompt` run starts. An `images` array (upstream
/// `RpcCommand.prompt.images`) starts an image-carrying normal turn; the
/// phone-child inline-image rewrite can also replace a plain text prompt with
/// an image-carrying turn or with a displayed custom message
/// (`register-phone-child-extension.ts`).
enum PromptRun {
    Text,
    WithImages(Vec<ContentBlock>),
    PhoneCustom(CustomRunMessage),
}

/// The `images` array of an RPC prompt (`[{data, mimeType}]`); malformed
/// entries are dropped (the reference `ImageContent` guard).
fn prompt_images(value: &Value) -> Vec<InlinePromptImage> {
    value
        .get("images")
        .and_then(Value::as_array)
        .map(|images| {
            images
                .iter()
                .filter_map(|image| {
                    let data = image.get("data").and_then(Value::as_str)?;
                    let mime_type = image.get("mimeType").and_then(Value::as_str)?;
                    Some(InlinePromptImage::new(data, mime_type))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn inline_image_blocks(images: &[InlinePromptImage]) -> Vec<ContentBlock> {
    images
        .iter()
        .map(|image| {
            ContentBlock::Image(ImageContent {
                data: image.data.clone(),
                mime_type: image.mime_type.clone(),
            })
        })
        .collect()
}

/// Builds an [`AgentSession`] for a session file (or `None` for a fresh
/// session). The RPC host injects a factory so embedders/tests can supply
/// their own provider/model wiring.
pub type SessionFactory =
    Arc<dyn Fn(Option<SessionManager>) -> crate::Result<Arc<AgentSession>> + Send + Sync>;

// ---------------------------------------------------------------------------
// Extension UI bridge (upstream `RpcExtensionUIRequest` / `RpcExtensionUIResponse`)
// ---------------------------------------------------------------------------

/// Serialize one presentation-class extension notification as an upstream
/// `RpcExtensionUIRequest` wire object (rpc-types.ts:253-297). `None` marks
/// a notification RPC mode does not forward (working message, theme,
/// autocomplete — upstream no-ops these) or an unsupported dialog kind (the
/// caller cancels it fail-safe).
///
/// Divergence note: upstream declares `select` options as `string[]`, but
/// pir's `ctx.ui.select` accepts non-string options and the JS prelude
/// normalizes them to `{value, label}` entries — the wire carries that
/// normalized array so the client can echo the option `value` back.
fn extension_ui_request_value(notification: &Notification) -> Option<Value> {
    match notification {
        Notification::DialogRequest {
            id,
            kind,
            title,
            options,
        } => {
            let title = title
                .clone()
                .or_else(|| {
                    options
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            match kind.as_str() {
                "select" => Some(json!({
                    "type": "extension_ui_request",
                    "id": id.to_string(),
                    "method": "select",
                    "title": title,
                    "options": options.get("options").cloned().unwrap_or_else(|| json!([])),
                })),
                "confirm" => Some(json!({
                    "type": "extension_ui_request",
                    "id": id.to_string(),
                    "method": "confirm",
                    "title": title,
                    "message": options
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                })),
                "input" => {
                    let mut request = json!({
                        "type": "extension_ui_request",
                        "id": id.to_string(),
                        "method": "input",
                        "title": title,
                    });
                    if let Some(placeholder) = options.get("placeholder").and_then(Value::as_str) {
                        request["placeholder"] = json!(placeholder);
                    }
                    // Protocol parity: upstream echoes the extension's
                    // `opts.timeout` in the request (rpc-mode.ts select/input/
                    // confirm); pir enforces its runtime dialog TTL instead.
                    if let Some(timeout) = options.get("timeout") {
                        request["timeout"] = timeout.clone();
                    }
                    Some(request)
                }
                "editor" => {
                    let mut request = json!({
                        "type": "extension_ui_request",
                        "id": id.to_string(),
                        "method": "editor",
                        "title": title,
                    });
                    if let Some(prefill) = options.get("prefill").and_then(Value::as_str) {
                        request["prefill"] = json!(prefill);
                    }
                    Some(request)
                }
                _ => None,
            }
        }
        Notification::Notify { message, level } => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "notify",
            "message": message,
            "notifyType": level,
        })),
        Notification::Status { key, text } => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "setStatus",
            "statusKey": key,
            "statusText": text,
        })),
        Notification::Widget { id, content } => {
            // Upstream forwards only array content (widget lines) or a
            // removal (`undefined`); component factories are unsupported in
            // RPC mode.
            let lines = match content {
                Value::Array(lines) => json!(lines),
                Value::Null => Value::Null,
                _ => return None,
            };
            Some(json!({
                "type": "extension_ui_request",
                "id": fire_and_forget_ui_id(),
                "method": "setWidget",
                "widgetKey": id,
                "widgetLines": lines,
            }))
        }
        Notification::SetTitle(title) => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "setTitle",
            "title": title,
        })),
        // `pasteToEditor` falls back to `setEditorText` upstream
        // (rpc-mode.ts pasteToEditor).
        Notification::EditorSetText(text) | Notification::EditorPaste(text) => Some(json!({
            "type": "extension_ui_request",
            "id": fire_and_forget_ui_id(),
            "method": "set_editor_text",
            "text": text,
        })),
        // Working message, theme, autocomplete and other TUI-only concerns
        // are no-ops upstream (rpc-mode.ts) and stay unforwarded here.
        _ => None,
    }
}

/// The dialog reply carried by an `extension_ui_response` frame (upstream
/// `{value|confirmed|cancelled}`): a `value` passes through, `confirmed`
/// becomes a boolean, everything else (including `cancelled: true` and a
/// bare ack) resolves `null`. The JS prelude maps `null` to `undefined`
/// (cancelled/absent) for select/input/editor and to a non-boolean (also
/// `undefined`) for confirm — the pir fail-safe answer.
fn extension_ui_response_value(response: &Value) -> Value {
    match response.get("value") {
        Some(value) if !value.is_null() => value.clone(),
        _ => match response.get("confirmed") {
            Some(Value::Bool(confirmed)) => Value::Bool(*confirmed),
            _ => Value::Null,
        },
    }
}

/// One extension-UI poll tick: take the presentation-class notifications
/// queued by the attached session's extension runtime and emit them as
/// `extension_ui_request` protocol lines. `Ok(true)` means at least one
/// notification was drained (the poller resets its backoff), `Ok(false)` an
/// empty queue; `Err(())` means the output writer died (the poller must
/// stop).
async fn drain_extension_ui_notifications(session: &AgentSession, out: &Out) -> Result<bool, ()> {
    let Some(runtime) = session.extensions_handle() else {
        return Ok(false);
    };
    if runtime.pending_notification_count() == 0 {
        return Ok(false);
    }
    let mut drained = false;
    for notification in runtime.take_notifications(Notification::is_presentation) {
        drained = true;
        match extension_ui_request_value(&notification) {
            Some(request) => {
                if out.send(request).await.is_err() {
                    return Err(());
                }
            }
            None => {
                // An unsupported dialog kind must not leave the JS
                // `ctx.ui` await wedged until the TTL: cancel it
                // immediately (the reply is `null`, the prelude's
                // cancelled/undefined answer). Everything else that is not
                // forwardable is dropped like upstream's RPC no-ops.
                if let Notification::DialogRequest { id, kind, .. } = notification {
                    eprintln!("pir rpc: cancelling unsupported dialog kind: {kind}");
                    runtime.respond_dialog(&id.to_string(), Value::Null);
                }
            }
        }
    }
    Ok(drained)
}

// ---------------------------------------------------------------------------
// Output plumbing
// ---------------------------------------------------------------------------

/// One queued protocol line: either a `Value` the writer serializes with the
/// stack-safe iterative writer (a response can carry a session tree nested one
/// level per entry), or already-rendered JSON text.
///
/// The event bridges render their line straight from the borrowed event
/// (`PIR-BIN-099`): the wire bytes are identical to
/// `write_value_iteratively(&to_json_event(event))` — the borrowed view is
/// byte-identical to `serde_json::to_string(&to_json_event(event))` and the
/// iterative writer to `serde_json::to_string` — and the intermediate `Value`
/// (one full copy of the tool-result payload per event) never exists.
enum OutWire {
    Value(Value),
    Text(String),
    /// A sequencing marker, never written: the writer task answers it with
    /// `done` once every line queued before it has been written. Session
    /// events reach the writer through `line_tx` and a forwarder thread, so
    /// "the session is idle" and "its `agent_settled` is on the wire" are
    /// different moments; `abort` waits out the second one by queueing this
    /// marker on the SAME bridge the event travels (posting it to the writer
    /// directly races the forwarder, which still holds the line).
    Barrier(tokio::sync::oneshot::Sender<()>),
}

/// Handle to the stdout writer. All protocol lines are serialized through one
/// writer task behind a bounded channel (backpressure: senders await, so a
/// stalled client slows the run instead of growing memory without limit).
#[derive(Clone)]
struct Out {
    tx: tokio::sync::mpsc::Sender<OutWire>,
}

impl Out {
    /// Queue one protocol line, awaiting channel capacity (backpressure).
    /// Returns `Err` when the writer task is gone (the output side died or
    /// was closed): the caller must stop serving instead of silently
    /// dropping responses into a dead channel.
    async fn send(&self, value: Value) -> Result<(), String> {
        self.send_wire(OutWire::Value(value)).await
    }

    /// [`Out::send`] for an already-rendered JSON line (`OutWire::Text`).
    async fn send_wire(&self, wire: OutWire) -> Result<(), String> {
        self.tx
            .send(wire)
            .await
            .map_err(|_| "rpc output writer is closed".to_owned())
    }

    async fn response(
        &self,
        id: Option<&str>,
        command: &str,
        result: CommandOutcome,
    ) -> Result<(), String> {
        self.send(response_value(id, command, result)).await
    }

    /// [`Out::response`] without waiting for queue capacity: used by the
    /// serve loop's admission rejection, where blocking the read loop on a
    /// full output queue would be worse than dropping the rejection (the
    /// writer-alive watch arm still ends the session if the writer is gone).
    fn try_response(
        &self,
        id: Option<&str>,
        command: &str,
        result: CommandOutcome,
    ) -> Result<(), String> {
        self.tx
            .try_send(OutWire::Value(response_value(id, command, result)))
            .map_err(|error| match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    "rpc output queue is full".to_owned()
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    "rpc output writer is closed".to_owned()
                }
            })
    }
}

/// The protocol line for one agent-loop event: rendered straight from the
/// borrowed event (`PIR-BIN-099`).
///
/// Falls back to the `Value` path when the borrowed view cannot render — a
/// serialization of in-memory events cannot realistically fail, and the
/// fallback keeps the previous behavior byte for byte if it ever does.
fn agent_event_wire(event: &crate::agent::agent_loop::AgentEvent) -> OutWire {
    match crate::coding_agent::json::to_json_event_line(event) {
        Ok(line) => OutWire::Text(line),
        Err(_) => OutWire::Value(crate::coding_agent::json::to_json_event(event)),
    }
}

/// The protocol line for one session event (`PIR-BIN-099`); see
/// [`agent_event_wire`] for the fallback.
fn session_event_wire(event: &crate::agent_session::SessionEvent) -> OutWire {
    match crate::agent_session::to_session_event_line(event) {
        Ok(line) => OutWire::Text(line),
        Err(_) => OutWire::Value(crate::coding_agent::json::to_session_event_json(event)),
    }
}

/// The wire object of one response line (`type: "response"` + correlation id
/// + success/data or error).
fn response_value(id: Option<&str>, command: &str, result: CommandOutcome) -> Value {
    response_value_with(id, Some(json!(command)), result)
}

/// [`response_value`] with the `command` field already shaped for the wire.
///
/// The unknown-command path needs this: upstream echoes the client's raw
/// `type` value (`rpc-mode.ts:722-724`), so a non-string `type` must reach the
/// response as that value rather than as the empty string the dispatch used
/// for matching.
fn response_value_with(id: Option<&str>, command: Option<Value>, result: CommandOutcome) -> Value {
    let mut object = Map::new();
    object.insert("type".into(), json!("response"));
    // Omitted when the client sent no `type` at all: upstream's response is
    // typed by its `command` field, so it has none to send
    // (`rpc-mode.ts:722-724` answers a bare `{"id":"b"}` with no `command`).
    if let Some(command) = command {
        object.insert("command".into(), command);
    }
    if let Some(id) = id {
        object.insert("id".into(), json!(id));
    }
    match result {
        CommandOutcome::Ok(data) => {
            object.insert("success".into(), json!(true));
            if let Some(data) = data {
                object.insert("data".into(), data);
            }
        }
        CommandOutcome::Err(error) => {
            object.insert("success".into(), json!(false));
            object.insert("error".into(), json!(error));
        }
    }
    Value::Object(object)
}

/// Result of dispatching one command.
type CommandOutcome = Result<Option<Value>, String>;

/// The `command` field for an unknown-command response, shaped the way
/// upstream's response is (`rpc-mode.ts:722-724`):
///
/// * a present `type` is passed through with its own JSON type and text — a
///   string stays `"bogus"`, a number stays `123`, `null` stays `null`;
/// * a MISSING `type` yields `None`, i.e. no `command` field at all, which is
///   what upstream sends for a bare `{"id":"b"}` (its template literal still
///   renders `undefined`, but only in the error message).
///
/// The dispatch's match arm already knows the string form (`""` for anything
/// else), so `fallback` is only the `command` value for the `Err` message.
fn unknown_command_wire(raw_type: Option<&Value>, fallback: &str) -> Option<Value> {
    match raw_type {
        Some(value) => Some(value.clone()),
        None if fallback.is_empty() => None,
        None => Some(Value::String(fallback.to_owned())),
    }
}

/// The model-facing message for a command this RPC surface does not know.
/// Upstream builds it from the same raw value (`Unknown command: ${type}`), so
/// a non-string or missing `type` names what was actually sent
/// (`Unknown command: 123`, `Unknown command: undefined`).
fn unknown_command_message(echoed: Option<&Value>) -> String {
    match echoed {
        Some(Value::String(text)) => format!("Unknown command: {text}"),
        Some(other) => format!("Unknown command: {other}"),
        None => "Unknown command: undefined".to_owned(),
    }
}

/// Serialize a session tree WITHOUT recursing over its nesting depth.
///
/// `SessionManager::tree` returns a chain nested one `TreeNode` per entry, so
/// the derived `serde` serialization (and the chain's recursive `Drop`) grows
/// with the SESSION LENGTH: a long linear session overflows the calling
/// thread's stack (measured: a ~1400-entry fixture crashed a 2 MiB test
/// thread; a Windows main thread has less headroom still). This walks the tree
/// with an explicit worklist and reassembles the SAME JSON (`children` is the
/// only field touched; every node's other fields are still serialized by
/// serde). Consuming the tree by value also dismantles the chain as it goes,
/// so no nested chain is ever dropped recursively.
fn tree_to_value(tree: Vec<crate::session_manager::TreeNode>) -> Value {
    enum Work {
        // Boxed: `TreeNode` dwarfs the `Finish` payload (clippy's
        // `large_enum_variant`), and the worklist holds one per pending node.
        Node(Box<crate::session_manager::TreeNode>),
        Finish { node: Value, children: usize },
    }
    let mut work: Vec<Work> = tree
        .into_iter()
        .rev()
        .map(|node| Work::Node(Box::new(node)))
        .collect();
    let mut done: Vec<Value> = Vec::new();
    while let Some(item) = work.pop() {
        match item {
            Work::Node(node) => {
                let mut node = *node;
                let children = std::mem::take(&mut node.children);
                let value = serde_json::to_value(&node).unwrap_or(Value::Null);
                if children.is_empty() {
                    done.push(value);
                } else {
                    work.push(Work::Finish {
                        node: value,
                        children: children.len(),
                    });
                    // Reversed so the first child is processed (and pushed
                    // into `done`) first.
                    work.extend(
                        children
                            .into_iter()
                            .rev()
                            .map(|child| Work::Node(Box::new(child))),
                    );
                }
            }
            Work::Finish { mut node, children } => {
                let split = done.len().saturating_sub(children);
                let kids = done.split_off(split);
                if let Some(object) = node.as_object_mut() {
                    object.insert("children".to_owned(), Value::Array(kids));
                }
                done.push(node);
            }
        }
    }
    Value::Array(done)
}

/// Widen a tail-first session (only a byte/entry capped window resident,
/// `SessionManager::open_paged`) to its full resident transcript before an RPC
/// read that reports the WHOLE session: `get_entries`, `get_tree`,
/// `get_messages`, `get_fork_messages`, `get_session_stats`, `get_state` and
/// `compact`. Without this a paged session would answer a client with only its
/// newest window — a silently truncated history. A no-op (and free) for a
/// session that already holds everything, including every session `attach`
/// opened fully because it fit the page caps.
async fn ensure_full_session(session: &AgentSession) -> Result<(), String> {
    let Some(handle) = session.session_manager() else {
        return Ok(());
    };
    let mut manager = handle.lock().await;
    crate::coding_agent::session_resolve::ensure_full_transcript(&mut manager)
        .map(|_| ())
        .map_err(|error| format!("cannot read the full session: {error}"))
}

/// Whether an extension asked `session` to exit (`ctx.shutdown`): the
/// session-level latch (recorded when the session consumer drained
/// `Notification::ShutdownRequest`) OR a request still sitting in the
/// extension runtime's queue (not yet drained by the consumer — e.g. one
/// raised by an `agent_settled` handler right before the boundary check).
/// One-shot: a `true` consumes the request, so the host exits exactly once.
fn take_session_shutdown_request(session: &AgentSession) -> bool {
    if session.take_shutdown_request() {
        return true;
    }
    let Some(runtime) = session.extensions_handle() else {
        return false;
    };
    !runtime
        .take_notifications(|notification| matches!(notification, Notification::ShutdownRequest))
        .is_empty()
}

/// Drops a deep `Value` iteratively even when an early `?` in the writer path
/// returns (the normal drop glue would recurse once per session-tree level).
struct IterativeValue(Option<Value>);

impl Drop for IterativeValue {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            crate::session_manager::json_depth::drop_value_iteratively(value);
        }
    }
}

async fn writer_task<W>(
    mut rx: tokio::sync::mpsc::Receiver<OutWire>,
    mut output: W,
    writer_alive: tokio::sync::watch::Sender<bool>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> crate::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let result = async {
        loop {
            let wire = tokio::select! {
                // Teardown bound: a sender leaked by a task/session handler
                // must not keep this thread (and its output handle) alive
                // forever. The serve loop signals this only AFTER the drain
                // window, so healthy queued lines are still flushed first.
                _ = stop.changed() => break,
                wire = rx.recv() => match wire {
                    Some(wire) => wire,
                    None => break,
                },
            };
            // Iterative text (byte-identical) instead of `serde_json::to_vec`:
            // a response can carry a session tree nested one level per entry
            // (`get_tree`), and serde_json's serializer recurses one frame per
            // level. The guard tears the value down iteratively on every path,
            // including a broken-pipe `?` return. An event bridge's
            // pre-rendered `Text` (PIR-BIN-099) is written as-is: the borrowed
            // wire view was already pinned byte-identical to the text this
            // writer would have produced from the `Value`.
            let text = match wire {
                OutWire::Text(text) => text,
                // A barrier writes nothing; it only reports that every line
                // queued ahead of it has already been written. This arm is a
                // `continue` rather than a value so the marker never reaches
                // the client as a line.
                OutWire::Barrier(done) => {
                    let _ = done.send(());
                    continue;
                }
                OutWire::Value(value) => {
                    let value = IterativeValue(Some(value));
                    let Some(payload) = value.0.as_ref() else {
                        continue;
                    };
                    crate::session_manager::json_depth::write_value_iteratively(payload)
                }
            };
            let mut line = text.into_bytes();
            line.push(b'\n');
            // A closed client pipe is an expected shutdown, not a writer
            // failure: remember it so the serve loop can exit quietly (and
            // skip the "writer closed" diagnostic) instead of surfacing an
            // error through the `Result` main path.
            if let Err(error) = output.write_all(&line).await {
                if crate::coding_agent::output::is_broken_pipe(&error) {
                    crate::coding_agent::output::mark_stdout_broken();
                }
                return Err(error.into());
            }
            if let Err(error) = output.flush().await {
                if crate::coding_agent::output::is_broken_pipe(&error) {
                    crate::coding_agent::output::mark_stdout_broken();
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
    .await;
    // Signal the serve loop that the writer is gone (output write failure):
    // a run still streaming must not continue into a closed pipe unnoticed.
    let _ = writer_alive.send(false);
    result
}

/// Start the stdout writer on its own OS thread with a dedicated
/// current-thread runtime and return the channel that reports its result.
///
/// The writer's `write_all` waits on the client: a client that stops reading
/// parks the future until the OS pipe drains. On the serving runtime that
/// would occupy one worker — on a 1-core device the ONLY worker — and the
/// stdin loop (and with it `abort`, teardown, and even serving the next
/// command) could never be polled again. The dedicated thread keeps the
/// write's backpressure on the writer alone. `tokio::spawn` is what this
/// replaces; `spawn_blocking` would be wrong too, because it would occupy a
/// blocking-pool slot for as long as a stalled client holds the pipe.
fn spawn_writer_thread<W>(
    rx: tokio::sync::mpsc::Receiver<OutWire>,
    output: W,
    writer_alive: tokio::sync::watch::Sender<bool>,
    stop: tokio::sync::watch::Receiver<bool>,
) -> tokio::sync::oneshot::Receiver<crate::Result<()>>
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("pir-rpc-writer".to_owned())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(writer_task(rx, output, writer_alive, stop)),
                Err(error) => Err(anyhow::anyhow!("rpc writer runtime failed: {error}")),
            };
            let _ = done_tx.send(result);
        });
    if let Err(error) = spawned {
        // The closure (and with it the receiver) was dropped, so the channel
        // closes and the serve loop takes the dead-writer path; report the
        // spawn failure like a writer error.
        eprintln!("pir rpc: output writer thread failed: {error}");
    }
    done_rx
}

/// Run one prompt run on its own thread with a dedicated current-thread
/// runtime (never `spawn_blocking`: a run blocked on a stalled client would
/// hold a blocking-pool slot for its whole duration).
///
/// The run's event handler applies backpressure by blocking on the bounded
/// stdout bridge. If the run lived on a worker of the serving runtime, that
/// block would park the worker — on a 1-core device the only one — and the
/// stdin loop could no longer dispatch `abort` or notice teardown. A dedicated
/// thread confines the backpressure to the run.
///
/// `on_failure` runs when the future can never be polled (thread spawn or
/// runtime build failure). The prompt path uses it to write the request's
/// error frame; the alternative is a client waiting forever for a terminal
/// event that was never going to arrive.
/// One-shot failure action shared by the two exclusive spawn-failure paths.
type OneShotFailure = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

fn spawn_prompt_run(
    future: impl std::future::Future<Output = ()> + Send + 'static,
    on_failure: impl FnOnce() + Send + 'static,
) {
    // One-shot: a failed `spawn` and a failed runtime build are mutually
    // exclusive, and the slot lets both paths own the action.
    let on_failure: OneShotFailure = Arc::new(Mutex::new(Some(Box::new(on_failure))));
    let take_failure = {
        let on_failure = std::sync::Arc::clone(&on_failure);
        move || {
            if let Some(action) = on_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                action();
            }
        }
    };
    let task_failure = take_failure.clone();
    let spawned = std::thread::Builder::new()
        .name("pir-rpc-run".to_owned())
        // The prompt future nests the agent loop, tool scheduler and streaming
        // adapters; the 2 MiB default is not enough in debug builds (observed
        // as a stack overflow on the second prompt). Match the test harness's
        // RUST_MIN_STACK budget instead of leaving the production host with a
        // smaller stack than `cargo test`.
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(crate::env_daemon::tokio_max_blocking_threads())
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(error) => {
                    eprintln!("pir rpc: prompt runtime failed: {error}");
                    task_failure();
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("pir rpc: prompt run thread failed: {error}");
        take_failure();
    }
}

// ---------------------------------------------------------------------------
// Server state
// ---------------------------------------------------------------------------

/// The directory context a session was built with. `get_commands` enumerates
/// prompt templates and skills from THIS context (upstream
/// `session.resourceLoader.getSkills()` / `session.promptTemplates`), not from
/// whatever the process environment says at command time — a mid-process
/// agent-dir change must not make an attached session advertise another
/// directory's commands.
#[derive(Clone)]
struct SessionResourceEnv {
    cwd: PathBuf,
    agent_dir: PathBuf,
}

/// Live RPC server state: session directory plus the currently attached
/// session.
struct RpcServerState {
    session_dir: PathBuf,
    factory: SessionFactory,
    session: Arc<RwLock<Option<Arc<AgentSession>>>>,
    /// Wakes the serve loop when an extension's `ctx.shutdown()` ended the
    /// host (upstream `shutdownHandler` + `checkShutdownRequested`): the loop
    /// then exits through the normal teardown. `notify_one` stores a permit,
    /// so a request raised between read-loop iterations is never lost.
    shutdown_signal: Arc<tokio::sync::Notify>,
    /// The directory context of the attached session (see
    /// [`SessionResourceEnv`]), bound when the session is built or its storage
    /// is swapped. `None` = no session yet.
    resource_env: Arc<std::sync::RwLock<Option<SessionResourceEnv>>>,
    /// Streaming claim for the attached session, taken synchronously by the
    /// `prompt` handler before it responds: two rapid prompts can never both
    /// be acknowledged (`AgentSession::prompt` would only reject the second
    /// from inside its spawned task — too late for the response).
    prompt_claim: Arc<AtomicBool>,
    /// Exclusive claim for one session-storage replacement (`new_session`,
    /// `switch_session`, fork/clone). Held from the abort/settle of the
    /// in-flight run through the swap so no prompt can start against the
    /// outgoing transcript and two replacements cannot interleave.
    storage_claim: Arc<AtomicBool>,
    /// Strong handle to the session-event forwarder's sender. The subscriber
    /// closure holds only a `Weak`, so a session whose event list outlives
    /// the RPC host (a detached background delivery keeps it alive) cannot
    /// keep the forwarder thread — and its `Out` clone — alive. Dropping this
    /// at teardown closes the line channel and releases the writer.
    session_event_tx: std::sync::Mutex<Option<Arc<std::sync::mpsc::SyncSender<OutWire>>>>,
}

impl RpcServerState {
    fn new(session_dir: PathBuf, factory: SessionFactory) -> Self {
        Self {
            session_dir,
            factory,
            session: Arc::new(RwLock::new(None)),
            shutdown_signal: Arc::new(tokio::sync::Notify::new()),
            resource_env: Arc::new(std::sync::RwLock::new(None)),
            prompt_claim: Arc::new(AtomicBool::new(false)),
            storage_claim: Arc::new(AtomicBool::new(false)),
            session_event_tx: std::sync::Mutex::new(None),
        }
    }

    /// Wait until every session event queued so far has reached stdout.
    ///
    /// `agent_settled` travels `subscriber → line_tx → forwarder → out.tx`,
    /// so a barrier written to `out.tx` can be answered while the forwarder
    /// still holds the settled line behind it — which is how the abort
    /// response used to overtake its own `agent_settled` under load. Queueing
    /// the barrier on `line_tx` instead puts it behind every session event
    /// already emitted, and the forwarder's FIFO order carries that
    /// sequencing into the writer.
    ///
    /// `line_tx` is a blocking std channel: sending from a worker would park
    /// it when the client stalls, so the send goes to the blocking pool.
    ///
    /// Both halves are BOUNDED (see [`SESSION_EVENT_FLUSH_TIMEOUT`]): a client
    /// that stopped reading stdout must degrade the courtesy ordering, never
    /// hang the command that awaits it.
    async fn flush_session_events(&self) {
        let Some(line_tx) = self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            // No attached session (or teardown already dropped the bridge):
            // there are no session events to order against.
            return;
        };
        let (done, wait) = tokio::sync::oneshot::channel();
        let queued = tokio::time::timeout(
            SESSION_EVENT_FLUSH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = line_tx.send(OutWire::Barrier(done));
            }),
        )
        .await;
        match queued {
            // The barrier is queued behind every already-emitted event; wait
            // for the forwarder to write it, still bounded.
            Ok(Ok(())) => {
                if tokio::time::timeout(SESSION_EVENT_FLUSH_TIMEOUT, wait)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "session-event barrier not drained in {:?}; the response proceeds unordered",
                        SESSION_EVENT_FLUSH_TIMEOUT
                    );
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "session-event barrier task failed; the response proceeds unordered");
            }
            Err(_) => {
                // The blocking task is stuck on a full line channel: it will
                // complete once the client drains, and the response must not
                // wait for that.
                tracing::warn!(
                    "session-event barrier could not be queued within {:?}; the response proceeds unordered",
                    SESSION_EVENT_FLUSH_TIMEOUT
                );
            }
        }
    }

    /// Drop the attached session's event-forwarder sender, closing its line
    /// channel (see the field docs).
    fn clear_session_event_sender(&self) {
        self.session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Emit one upstream `extension_error` frame per handler failure
    /// (PIR-BIN-138; upstream `rpc-mode.ts:370-372`:
    /// `{type:"extension_error", extensionPath, event, error}`).
    ///
    /// `extensionPath` is upstream's display path for the extension that
    /// threw. pir identifies an extension by the sanitized identity the
    /// runtime records at load (`extension_identity`: the part that names the
    /// extension, never the user's home directory), so that identity is what
    /// the frame carries; an id with no identity (a dispatch-level failure
    /// recorded with id 0) falls back to the raw id.
    ///
    /// The frames ride the session-event bridge (`line_tx`) so they stay
    /// ordered behind the events already emitted on the same request; without
    /// a bridge (no attached session) they are dropped, exactly like a
    /// session event.
    async fn emit_extension_errors(&self, errors: &[crate::extensions::EventError]) {
        if errors.is_empty() {
            return;
        }
        let Some(line_tx) = self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let identities: Vec<Option<String>> = errors
            .iter()
            .map(|error| {
                self.session
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(|session| session.extensions_handle())
                    .and_then(|extensions| extensions.extension_identity(error.ext_id))
            })
            .collect();
        let frames: Vec<Value> = errors
            .iter()
            .zip(identities)
            .map(|(error, identity)| {
                json!({
                    "type": "extension_error",
                    "extensionPath": identity
                        .unwrap_or_else(|| format!("extension#{}", error.ext_id)),
                    "event": error.event,
                    "error": error.error,
                })
            })
            .collect();
        let queued = tokio::task::spawn_blocking(move || {
            for frame in frames {
                if line_tx.send(OutWire::Value(frame)).is_err() {
                    break;
                }
            }
        })
        .await;
        let _ = queued;
    }

    /// Bind `get_commands`' discovery context to a session's cwd and the agent
    /// dir in effect when that session was built.
    fn bind_resource_env(&self, cwd: impl Into<PathBuf>) {
        let env = SessionResourceEnv {
            cwd: cwd.into(),
            agent_dir: crate::coding_agent::context::agent_dir(),
        };
        *self
            .resource_env
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(env);
    }

    /// Move an existing binding to a new cwd, KEEPING the agent dir it was
    /// bound with: a storage swap (`new_session`/`switch_session`/fork) is a
    /// session-identity change, not an agent-dir change, so it must not
    /// re-resolve the environment. Without a binding there is nothing to
    /// keep, so the live values are used.
    fn rebind_resource_cwd(&self, cwd: impl Into<PathBuf>) {
        let cwd = cwd.into();
        let mut slot = self
            .resource_env
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_mut() {
            Some(env) => env.cwd = cwd,
            None => {
                *slot = Some(SessionResourceEnv {
                    cwd,
                    agent_dir: crate::coding_agent::context::agent_dir(),
                })
            }
        }
    }

    /// Dispatch one command. Returns `Err` when the response could not be
    /// delivered (the output writer died); the serve loop then ends instead of
    /// reading further commands into a closed channel.
    async fn dispatch(&self, value: Value, out: &Out) -> Result<(), String> {
        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
        // The wire value of `type` is kept alongside the string form the
        // dispatch matches on. Upstream echoes `command.type` as-is in the
        // unknown-command response (`rpc-mode.ts:722-724`: a JSON `123` answers
        // `command: 123`, a missing field answers `command: undefined`), so a
        // client that sent the wrong shape can see what it actually sent.
        // Collapsing to `""` erased that and produced `Unknown command: ` with
        // nothing after the colon.
        let raw_command = value.get("type").cloned();
        let command = raw_command
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        // Extension UI replies (upstream rpc-mode.ts `handleInputLine`):
        // correlate the id back to the pending dialog and resolve its
        // `ctx.ui` promise. Unknown ids / no attached runtime are silently
        // dropped (upstream ignores them too). Not a command: no response
        // frame.
        if command == "extension_ui_response" {
            let request_id = id.unwrap_or_default();
            let reply = extension_ui_response_value(&value);
            if let Ok(session) = self.attached() {
                if let Some(runtime) = session.extensions_handle() {
                    runtime.respond_dialog(&request_id, reply);
                } else {
                    eprintln!(
                        "pir rpc: extension_ui_response for {request_id} dropped: no extension runtime"
                    );
                }
            } else {
                eprintln!(
                    "pir rpc: extension_ui_response for {request_id} dropped: no attached session"
                );
            }
            return Ok(());
        }

        // `prompt` responds before the (async) run starts so its response line
        // precedes the event stream.
        if command == "prompt" {
            match self.handle_prompt(&value, out).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    // Upstream has no "dropped" disposition: a rejected prompt
                    // is a plain error response (rpc-mode.ts preflight).
                    return out.response(id.as_deref(), "prompt", Err(error)).await;
                }
            }
        }

        let outcome = match command.as_str() {
            "hello" => Ok(Some(json!({
                "version": crate::protocol::PROTOCOL_VERSION,
                "protocol": "pir-rpc-jsonl",
            }))),
            "list" => self.handle_list(),
            "create" => self.handle_create(&value, out).await,
            "attach" => self.handle_attach(&value, out).await,
            "steer" => self.handle_steer(&value),
            "follow_up" => self.handle_follow_up(&value),
            // Upstream `abort` answers with bare success (no data payload) AND
            // only once the session is idle (upstream rpc-mode.ts:2498-2508
            // awaits `waitForIdle()`: "Abort the current operation and wait
            // for the session to become idle before responding"). The response
            // is the barrier the contract promises, so a client that reacts to
            // it may prompt again immediately: without the wait the run is
            // still claimed for the ~14-230 ms settle window, where a plain
            // prompt is rejected with "Agent is already processing"
            // (PIR-BIN-073) and an accepted `steer`/`followUp` is parked in
            // the inbox until the NEXT prompt and then inserted AFTER that
            // prompt's message (out of order, and never delivered if no later
            // prompt starts a run). `docs/remote.md` states the user-facing
            // half: `abort` cancels the run on the same command surface the
            // TUI and server transports share.
            //
            // `AgentSession::abort` itself stays synchronous: the TUI's Esc
            // path (`crates/pir-tui/src/terminal.rs` `WorkerCommand::Abort`) and the
            // phone/SDK hosts keep the immediate signal flip their own
            // responsiveness depends on; only this RPC surface adopts the
            // await-idle contract.
            "abort" => {
                let session = self.attached()?;
                session.abort();
                // Bounded: a tool that ignores the abort signal must not hang
                // the command (the client's own `abort` request) forever. The
                // response still reports success — the request was accepted —
                // and the session keeps settling on its own.
                let _ = session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await;
                // Being idle is not the same as having published it: the run
                // releases its claim when it settles, and the `agent_settled`
                // announcing that settlement leaves the session's subscriber
                // synchronously but reaches stdout through the forwarder
                // thread. A response queued on `out.tx` therefore overtakes
                // it; the barrier goes on the SAME bridge instead, so it only
                // answers once the settled line has been written.
                self.flush_session_events().await;
                Ok(None)
            }
            // Legacy kebab-case alias: bare success, no state snapshot.
            "get-state" => {
                self.attached()?;
                Ok(None)
            }
            "compact" => {
                let outcome = self.handle_compact(&value).await;
                // `compaction_start`/`compaction_end` (and a settle emitted by
                // an aborted run) travel the session bridge; the response
                // must not overtake them.
                self.flush_session_events().await;
                outcome
            }
            // -----------------------------------------------------------------
            // Session-control surface (upstream rpc-mode.ts command list)
            // -----------------------------------------------------------------
            "clear_queue" => self.handle_clear_queue().await,
            "set_model" => self.handle_set_model(&value).await,
            "cycle_model" => self.handle_cycle_model().await,
            "get_available_models" => self.handle_available_models(),
            "set_thinking_level" => self.handle_set_thinking_level(&value).await,
            "cycle_thinking_level" => self.handle_cycle_thinking_level().await,
            "get_available_thinking_levels" => self.handle_available_thinking_levels(),
            "set_steering_mode" => self.handle_set_steering_mode(&value),
            "set_follow_up_mode" => self.handle_set_follow_up_mode(&value),
            "set_auto_compaction" => self.handle_set_auto_compaction(&value),
            "set_auto_retry" => self.handle_set_auto_retry(&value),
            "abort_retry" => self.handle_abort_retry(),
            "bash" => self.handle_bash(&value).await,
            "abort_bash" => self.handle_abort_bash(),
            "get_session_stats" => self.handle_session_stats().await,
            "get_state" => self.handle_get_state().await,
            "export_html" => self.handle_export_html(&value).await,
            "new_session" => {
                let outcome = self.handle_new_session(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "switch_session" => {
                let outcome = self.handle_switch_session(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "fork" => {
                let outcome = self.handle_fork(&value).await;
                self.flush_session_events().await;
                outcome
            }
            "clone" => {
                let outcome = self.handle_clone().await;
                self.flush_session_events().await;
                outcome
            }
            "get_fork_messages" => self.handle_get_fork_messages().await,
            "get_entries" => self.handle_get_entries(&value).await,
            "get_tree" => self.handle_get_tree().await,
            "get_last_assistant_text" => self.handle_last_assistant_text().await,
            "set_session_name" => self.handle_set_session_name(&value).await,
            "get_messages" => self.handle_get_messages(&value).await,
            "get_commands" => self.handle_get_commands(),
            // -----------------------------------------------------------------
            // Background tool-call surface (pir extension; NOT part of
            // upstream's rpc-mode.ts command list —
            // `TOOL-BACKGROUND-SCOPE.md` §2.5)
            // -----------------------------------------------------------------
            "background_calls" => self.handle_background_calls(),
            "abort_background" => self.handle_abort_background(&value),
            "abort_all_background" => self.handle_abort_all_background(),
            other => {
                // Unknown command: answer with the client's raw `type` value in
                // `command`, exactly as upstream does (`rpc-mode.ts:722-724`).
                // Going through the `&str` path would send `""` for a
                // non-string or missing `type`, which hides what was sent.
                let echoed = unknown_command_wire(raw_command.as_ref(), other);
                let response = out
                    .send(response_value_with(
                        id.as_deref(),
                        echoed.clone(),
                        CommandOutcome::Err(unknown_command_message(echoed.as_ref())),
                    ))
                    .await;
                if !self.run_in_flight() && self.take_extension_shutdown_request() {
                    self.shutdown_signal.notify_one();
                }
                return response;
            }
        };
        let response = out.response(id.as_deref(), &command, outcome).await;
        // `ctx.shutdown()` raised while idle ends the host after the command
        // has answered (upstream `checkShutdownRequested` after
        // `handleCommand`, rpc-mode.ts:746/789). While a run is still
        // streaming the request must NOT be consumed here: a command can
        // arrive mid-run (one task per input line), and taking the queued
        // request would let the serve loop tear the session down before the
        // run settles. The `agent_settled` observer above owns that case —
        // it is the only consumer while a run is in flight.
        if !self.run_in_flight() && self.take_extension_shutdown_request() {
            self.shutdown_signal.notify_one();
        }
        response
    }

    /// Whether a prompt run is in flight (or acknowledged and about to start).
    /// The command path uses it to leave a `ctx.shutdown()` request to the
    /// `agent_settled` observer while the run is streaming: consuming it here
    /// would end the host before the run settles. The synchronous
    /// `prompt_claim` covers the window between the `prompt` response and the
    /// spawned run task publishing `is_streaming`.
    fn run_in_flight(&self) -> bool {
        self.prompt_claim.load(Ordering::SeqCst)
            || self.storage_claim.load(Ordering::SeqCst)
            || self.attached().is_ok_and(|session| session.is_streaming())
    }

    /// Take the exclusive session-storage replacement claim for one command.
    /// Fails when another replacement is already in progress; the returned
    /// guard releases the claim on every exit path.
    fn begin_storage_replacement(&self) -> Result<StorageClaimGuard, String> {
        self.storage_claim
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| StorageClaimGuard(Arc::clone(&self.storage_claim)))
            .map_err(|_| {
                "another session switch is already in progress; retry after it settles".to_owned()
            })
    }

    /// Settle any in-flight run/compaction before a storage replacement: abort
    /// it and wait for the session claim to release, so the outgoing
    /// transcript has its terminal (possibly aborted) assistant message
    /// persisted before the manager is swapped out
    /// (upstream `teardownCurrent`: "Settle any active response first so the
    /// aborted turn … is persisted to the outgoing session before it is
    /// replaced").
    ///
    /// A prompt that was acknowledged but whose spawned run has not claimed
    /// the session yet cannot be reached by `abort()`; reject the replacement
    /// instead of swapping under it (the prompt would otherwise be appended
    /// to the replacement transcript).
    async fn settle_before_storage_replacement(
        &self,
        session: &Arc<AgentSession>,
    ) -> Result<(), String> {
        // A freshly acknowledged prompt can still be between the response and
        // its spawned run's session claim. Give that hand-off a moment; if the
        // run becomes visible, abort it like any other in-flight run.
        let mut waited_ms = 0u32;
        while self.prompt_claim.load(Ordering::SeqCst)
            && !session.is_streaming()
            && !session.is_compacting()
        {
            if waited_ms >= 100 {
                return Err("agent is starting a prompt; retry after agent_settled".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
            waited_ms += 2;
        }
        if session.is_streaming() || session.is_compacting() {
            session.abort();
            // A tool that ignores the abort signal must not hang the storage
            // swap forever: refuse the replacement instead of hanging.
            if !session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await {
                return Err(format!(
                    "timed out waiting for the run to settle ({}s); the session was not replaced",
                    RPC_SETTLE_TIMEOUT.as_secs()
                ));
            }
        }
        Ok(())
    }

    /// Whether an extension asked `session` to exit: the session-level latch
    /// (recorded when the session consumer drained
    /// `Notification::ShutdownRequest`) or a still-queued request. One-shot: a
    /// `true` consumes the request.
    fn take_extension_shutdown_request(&self) -> bool {
        let Ok(session) = self.attached() else {
            return false;
        };
        take_session_shutdown_request(&session)
    }

    fn attached(&self) -> Result<Arc<AgentSession>, String> {
        self.session
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "no attached session; send attach or create first".to_owned())
    }

    /// Steer a message into the attached session (upstream `steer`).
    ///
    /// The answer is `disposition: "queued"` — unconditionally. Upstream's
    /// `_queueUserInput` returns `"queued"` on every path that reaches the
    /// steer/follow-up queue (`agent-session.ts:2411`) and `"handled"` only
    /// when an extension input handler consumed the message. pir used to answer
    /// from `is_busy()`, so an idle session reported `"handled"` for a message
    /// that had in fact been parked in the queue.
    ///
    /// `images` ride the queued user message (upstream
    /// `session.steer(command.message, command.images, …)`,
    /// `rpc-mode.ts:437-445`); a base64 image used to be dropped here, so the
    /// model received the text alone.
    fn handle_steer(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let text = message_text(value);
        let images = inline_image_blocks(&prompt_images(value));
        if images.is_empty() {
            session.steer(&text);
        } else {
            session.steer_message(crate::agent_session::user_message(&text, images));
        }
        Ok(Some(json!({ "disposition": "queued" })))
    }

    /// Follow-up variant of [`Self::handle_steer`] (upstream `follow_up`).
    fn handle_follow_up(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let text = message_text(value);
        let images = inline_image_blocks(&prompt_images(value));
        if images.is_empty() {
            session.follow_up(&text);
        } else {
            session.follow_up_message(crate::agent_session::user_message(&text, images));
        }
        Ok(Some(json!({ "disposition": "queued" })))
    }

    fn handle_list(&self) -> CommandOutcome {
        // Best-effort discovery like upstream `SessionManager.list`: only
        // files that parse as a pi session header are listed.
        let sessions =
            crate::session_manager::SessionManager::list_sessions(&self.session_dir, None)
                .into_iter()
                .map(|summary| {
                    json!({
                        "id": summary.id,
                        "path": summary.path.to_string_lossy(),
                        "cwd": summary.cwd,
                    })
                })
                .collect::<Vec<_>>();
        Ok(Some(json!({ "sessions": sessions })))
    }

    fn resolve_session_file(&self, name: &str) -> crate::Result<SessionManager> {
        // Tail-first like the TUI/print hosts (`open_session_tail_first`): a
        // huge session attaches with only a bounded tail window resident, and
        // every whole-session RPC read below widens on demand. A session that
        // fits the page caps — or a legacy file the paged open refuses — opens
        // fully, so behavior is unchanged for it.
        let as_path = Path::new(name);
        let path = if as_path.exists() {
            as_path.to_path_buf()
        } else {
            let with_extension = self.session_dir.join(format!("{name}.jsonl"));
            if with_extension.exists() {
                with_extension
            } else {
                // Accept the same exact-id / unique-prefix references as the
                // CLI `--session <ID_OR_PATH>` instead of requiring a path.
                crate::coding_agent::session_resolve::resolve_session_path(
                    name,
                    Path::new(&current_cwd_string()),
                    &self.session_dir,
                )?
            }
        };
        let mut manager = crate::coding_agent::session_resolve::open_session_tail_first(&path)?;
        manager.ensure_exclusive_writer()?;
        // Upstream `assertSessionCwdExists` (session-cwd.ts:54-59): a stored
        // cwd that no longer exists is a hard error for the headless RPC host.
        if let Some(issue) = manager.missing_session_cwd() {
            return Err(anyhow::anyhow!(issue.error_message(&current_cwd_string())));
        }
        Ok(manager)
    }

    /// Construct the [`AgentSession`] via the factory, record it as the
    /// attached session, and return the attach/create payload.
    ///
    /// Subscribes the session-level event bridge (upstream rpc-mode.ts:351-
    /// 357 `session.subscribe((event) => output(toJsonEvent(event)))`): the
    /// events the agent-loop stream cannot carry (`queue_update`,
    /// `compaction_start`, `compaction_end`, `bash_execution_update`) are
    /// serialized by [`crate::coding_agent::json::to_session_event_json`] and
    /// streamed BARE on stdout like every other protocol line — including
    /// outside prompt runs (manual `compact`, idle steering, RPC `bash`).
    fn build_and_attach(
        &self,
        session: Option<SessionManager>,
        out: &Out,
    ) -> Result<Option<(Value, Arc<AgentSession>)>, String> {
        // Replacing the session while a prompt run is in flight would let the
        // old run and the new session interleave frames on the same output.
        if self.run_in_flight() {
            return Err(
                "agent is streaming; wait for agent_settled before attach/create".to_owned(),
            );
        }
        // The session's own cwd (the one its storage was opened with) is the
        // directory its prompt templates and skills come from; capture it
        // before the manager is moved into the factory.
        let session_cwd = session.as_ref().map(|manager| manager.cwd().to_owned());
        let agent_session = (self.factory)(session).map_err(|error| error.to_string())?;
        // Release the prompt claim on the session's idle edge, BEFORE the
        // `agent_settled` line is forwarded below. `agent_end` is emitted
        // while the run is still settling; a client that reacts to it may
        // send the next prompt immediately, and the claim must be free by the
        // time the terminal session event reaches that client. The run-task
        // guard remains the fallback for a run that fails before settling.
        {
            let prompt_claim = Arc::clone(&self.prompt_claim);
            agent_session.on_session_event(Arc::new(move |event| {
                if matches!(
                    event,
                    crate::agent_session::SessionEvent::AgentSettled { .. }
                ) {
                    prompt_claim.store(false, Ordering::SeqCst);
                }
            }));
        }
        // Session-event → stdout bridge: a bounded std channel (blocking send
        // = backpressure, mirroring the prompt event bridge) feeds a
        // forwarder thread that awaits the bounded stdout channel. The
        // bridge ends when the session is dropped or the writer dies.
        let (line_tx, line_rx) = std::sync::mpsc::sync_channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let forwarder_out = out.clone();
        std::thread::spawn(move || {
            for line in line_rx {
                if forwarder_out.tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        // Keep the strong sender on the server state, NOT in the subscriber
        // closure: a detached background delivery can hold the session's
        // event list past teardown, and a strong sender there would keep this
        // forwarder (and its `Out` clone) alive forever.
        let line_tx = Arc::new(line_tx);
        *self
            .session_event_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&line_tx));
        let weak_line_tx = Arc::downgrade(&line_tx);
        agent_session.on_session_event(Arc::new(move |event| {
            let Some(line_tx) = weak_line_tx.upgrade() else {
                return;
            };
            let line = session_event_wire(&event);
            if line_tx.send(line).is_err() {
                // The forwarder is gone (writer died): drop further events.
            }
        }));
        // Host-level shutdown (`ctx.shutdown`, upstream `shutdownHandler` +
        // `checkShutdownRequested` at `agent_settled`, rpc-mode.ts:345-358):
        // the session consumer recorded the request during the settling run,
        // so wake the serve loop once the run is over. The request never
        // aborts the run; the loop exits through the normal teardown.
        {
            // `Weak`: this handler lives in the session's own subscriber
            // list, so a strong handle would be a reference cycle and keep
            // the session (and its event-forwarder thread, which holds an
            // `Out` clone) alive past teardown. The prompt task that emits
            // `agent_settled` holds the strong reference, so the upgrade
            // succeeds at the only moment the check matters.
            let shutdown_session = Arc::downgrade(&agent_session);
            let shutdown_signal = Arc::clone(&self.shutdown_signal);
            agent_session.on_session_event(Arc::new(move |event| {
                if matches!(
                    event,
                    crate::agent_session::SessionEvent::AgentSettled { .. }
                ) {
                    if let Some(session) = shutdown_session.upgrade() {
                        if take_session_shutdown_request(&session) {
                            shutdown_signal.notify_one();
                        }
                    }
                }
            }));
        }
        let state = agent_session.state();
        let data = json!({
            "id": state.session_id,
            "path": state.session_path,
            "model": state.model,
        });
        *self
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&agent_session));
        // Prompts run on a per-run thread/runtime (`spawn_prompt_run`), so a
        // `background: true` tool would be cancelled with it at settle. Bind
        // the RPC host's long-lived runtime — the one already serving the
        // inbox consumers — exactly like the SDK streaming path does.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            agent_session.set_background_runtime(handle);
        }
        // Bind the command-discovery context to the session just built: the
        // cwd its storage carries, and the agent dir resolved NOW (the same
        // moment the factory resolved the session's configuration), so a
        // later agent-dir change cannot redirect `get_commands`.
        self.bind_resource_env(session_cwd.unwrap_or_else(current_cwd_string));
        Ok(Some((data, agent_session)))
    }

    /// Dispatch `session_start` at ATTACH, before the attach/create response
    /// (and so before any command the client sends next) reaches the wire.
    ///
    /// Upstream's RPC host awaits `session.bindExtensions` before its read
    /// loop (`rpc-mode.ts:338/397`), and `bindExtensions` emits the session's
    /// startup event (`agent-session.ts:3498`). pir deferred that event to the
    /// first prompt (`ensure_session_start` from the prompt path), so an
    /// extension that armed a timer, registered a tool, or called
    /// `ctx.shutdown()` from `session_start` did nothing until the client
    /// prompted — a sync shutdown there could never end an idle host
    /// (upstream #11599/#11746).
    ///
    /// Called AFTER `build_and_attach` installed the event bridge and
    /// published the session: an entry a handler appends, a status it queues,
    /// and the `ctx` facade it reads must all see the live session. The
    /// dispatch is once-guarded (`ensure_session_start`), so the prompt paths
    /// never re-emit.
    async fn dispatch_attach_session_start(session: &AgentSession) {
        session.ensure_session_start().await;
    }

    async fn handle_create(&self, value: &Value, out: &Out) -> CommandOutcome {
        let cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(current_cwd_string);
        let session = SessionManager::create(&cwd, &self.session_dir)
            .map_err(|error| format!("cannot create session: {error}"))?;
        let outcome = self.build_and_attach(Some(session), out).map_err(|error| {
            if std::env::var_os("PIR_DEBUG_RPC").is_some() {
                eprintln!("[rpc-debug] create attach failed: {error}");
            }
            error
        })?;
        // NOTE: `session_start` is deliberately NOT awaited here. A handler
        // may `await ctx.ui.select()` (a dialog), and the client cannot reply
        // until it has seen this create response — awaiting the handler before
        // responding would deadlock. The CLI's startup session dispatches the
        // event before the read loop (see the startup `build_and_attach`), and
        // for an explicit `create`/`attach` command the once-guarded prompt
        // path dispatches it on the first prompt (the documented PIR behavior,
        // pinned by the rpc_extension_ui dialog tests).
        Ok(outcome.map(|(data, _)| data))
    }

    async fn handle_attach(&self, value: &Value, out: &Out) -> CommandOutcome {
        let session = match value.get("session").and_then(Value::as_str) {
            Some(name) => self
                .resolve_session_file(name)
                .map_err(|error| error.to_string())?,
            None => SessionManager::continue_recent(&self.session_dir, &current_cwd_string())
                .map_err(|error| format!("cannot open recent session: {error}"))?,
        };
        let outcome = self.build_and_attach(Some(session), out)?;
        // See `handle_create`: a `session_start` handler that awaits a dialog
        // would deadlock if we awaited it before answering this command. The
        // startup-session path covers the upstream bind-at-startup case.
        Ok(outcome.map(|(data, _)| data))
    }

    async fn handle_prompt(&self, value: &Value, out: &Out) -> Result<(), String> {
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!("[rpc-debug] prompt command");
        }
        let session = self.attached()?;
        // A storage replacement (`new_session`/`switch_session`/fork) aborts
        // and settles the run before swapping; a prompt landing in that
        // transaction must not start against the outgoing transcript.
        if self.storage_claim.load(Ordering::SeqCst) {
            return Err("a session switch is in progress; retry after it settles".to_owned());
        }
        let behavior = value
            .get("streamingBehavior")
            .filter(|behavior| !behavior.is_null());
        // `agent_end` is delivered from inside the agent loop, before the run
        // finishes persisting its remaining messages and releases the session
        // claim. A plain prompt sent immediately after that frame (the client
        // cannot see the settle window) must be admitted: wait for the run's
        // idle edge instead of rejecting with the streaming error. An explicit
        // `streamingBehavior` keeps its queue semantics.
        if behavior.is_none() && session.is_settling() {
            // A prompt submitted right after `agent_end` waits for the settle
            // window. Bounded for the same reason as `abort`: a wedged run
            // must not leave the request unanswered (the streaming gate
            // below still reports `busy` when the settle never completes).
            let _ = session.wait_until_idle_timeout(RPC_SETTLE_TIMEOUT).await;
            if self.storage_claim.load(Ordering::SeqCst) {
                return Err("a session switch is in progress; retry after it settles".to_owned());
            }
        }
        let mut text = message_text(value);
        if text.is_empty() {
            return Err("prompt requires a non-empty 'text' field".to_owned());
        }
        // `images` is part of the upstream prompt contract (`RpcCommand.prompt`,
        // rpc-types.ts:22): they ride the turn's user message. A phone child
        // additionally uses them for the inline image-token rewrite below.
        let images = prompt_images(value);
        let mut run = PromptRun::Text;
        if session.is_phone_child() {
            if !images.is_empty() {
                match phone_child::plan_inline_prompt(&text, &images, session.is_streaming()) {
                    // No token, no image, or no token/image pair.
                    InlinePromptAction::Unchanged => {}
                    InlinePromptAction::Transform {
                        text: flattened,
                        images,
                    } => {
                        // Busy or a slash command: flatten the token text and
                        // run the normal turn. The ordered images ride it when
                        // this is an idle slash command; while busy the native
                        // steering/follow-up queues are text-only (images on a
                        // queued message are a pre-existing protocol limit).
                        text = flattened;
                        if !session.is_streaming() {
                            run = PromptRun::WithImages(inline_image_blocks(&images));
                        }
                    }
                    // Idle: the reference `pi.sendMessage(..., {triggerTurn:
                    // true})` — persist the displayed custom message and let
                    // it start the run.
                    InlinePromptAction::Custom(message) => run = PromptRun::PhoneCustom(message),
                }
            }
        } else if !images.is_empty() {
            // Plain RPC prompt: the images join the user message exactly like
            // the interactive/print image path.
            run = PromptRun::WithImages(inline_image_blocks(&images));
        }
        // The extension `input` event runs for every user prompt, before the
        // streaming queue decision and before model/auth validation (upstream
        // `prompt()`); its source is `"rpc"`. A `handled` outcome CONSUMES the
        // prompt: acknowledge `disposition: "handled"` and start no turn (and
        // queue nothing). The transform then rides into the run through
        // `prompt_with_prepared_input`, so the event is never emitted twice.
        // A phone-child custom message is not a user prompt (`sendMessage`
        // with `triggerTurn`), so it bypasses the event like upstream.
        let (text, run) = match run {
            PromptRun::PhoneCustom(message) => (text, PromptRun::PhoneCustom(message)),
            run => {
                let input_images = match &run {
                    PromptRun::WithImages(images) => images.clone(),
                    _ => Vec::new(),
                };
                let streaming_behavior = if session.is_streaming() {
                    behavior.and_then(Value::as_str)
                } else {
                    None
                };
                match session
                    .prepare_prompt_input(&text, input_images, "rpc", streaming_behavior)
                    .await
                {
                    Some((text, images)) => {
                        let run = if images.is_empty() {
                            PromptRun::Text
                        } else {
                            PromptRun::WithImages(images)
                        };
                        (text, run)
                    }
                    None => {
                        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                        out.response(
                            id.as_deref(),
                            "prompt",
                            Ok(Some(json!({ "disposition": "handled" }))),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
        };
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!(
                "[rpc-debug] prepared streaming={} claim={}",
                session.is_streaming(),
                self.prompt_claim.load(Ordering::SeqCst)
            );
        }
        if session.is_streaming() {
            // Upstream agent-session.ts:2012-2022: a prompt arriving while
            // the agent streams REQUIRES an explicit `streamingBehavior` —
            // without one the prompt is rejected ("Agent is already
            // processing. …"), never silently steered. `"followUp"` routes
            // into the follow-up queue, every other truthy value steers
            // (upstream's `if (=== "followUp") … else steer`); both answer
            // disposition "queued", and both keep the images the prompt
            // carried (upstream queues `processedInput.images`).
            let Some(behavior) = behavior else {
                return Err(
                    "Agent is already processing. Specify streamingBehavior ('steer' or \
                     'followUp') to queue the message."
                        .to_owned(),
                );
            };
            let disposition = if behavior.as_str() == Some("followUp") {
                match run {
                    PromptRun::WithImages(images) => {
                        session.follow_up_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.follow_up(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            } else {
                match run {
                    PromptRun::WithImages(images) => {
                        session.steer_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.steer(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            };
            let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            return out
                .response(
                    id.as_deref(),
                    "prompt",
                    Ok(Some(json!({ "disposition": disposition }))),
                )
                .await;
        }
        // A MANUAL compaction is NOT a streaming run (`is_streaming()` is
        // false) but it owns the transcript. This branch must run BEFORE the
        // prompt claim/ack: without it the frame was answered
        // `disposition: "started"` and the spawned run then failed
        // asynchronously with "Cannot submit a prompt while compaction is in
        // progress" — an acknowledged prompt that silently never ran.
        //
        // With an explicit `streamingBehavior` the message is ordinary queued
        // input: steering/follow-up survives the compaction and is delivered
        // exactly once by the next run. Without one, reject synchronously.
        //
        // Same contract as the streaming branch above: answer `queued`, and
        // keep the images the prompt carried.
        if session.is_compacting() {
            let Some(behavior) = behavior else {
                return Err("Cannot submit a prompt while compaction is in progress. \
                            Wait for compaction to finish and retry."
                    .to_owned());
            };
            let disposition = if behavior.as_str() == Some("followUp") {
                match run {
                    PromptRun::WithImages(images) => {
                        session.follow_up_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.follow_up(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            } else {
                match run {
                    PromptRun::WithImages(images) => {
                        session.steer_message(crate::agent_session::user_message(&text, images))
                    }
                    _ => {
                        session.steer(&text);
                        crate::agent_session::Disposition::Queued
                    }
                }
            };
            let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            return out
                .response(
                    id.as_deref(),
                    "prompt",
                    Ok(Some(json!({ "disposition": disposition }))),
                )
                .await;
        }
        // Reserve the streaming claim synchronously, before responding
        // (upstream checks `isStreaming` in its prompt preflight): two rapid
        // prompts can never both be acknowledged — the second gets an error
        // response instead of failing silently inside the spawned task.
        if self.prompt_claim.swap(true, Ordering::SeqCst) {
            return Err("agent is streaming; queue the message with steer instead".to_owned());
        }
        // Admit the run into the SESSION before acknowledging it. The session
        // CAS is the atomic point that excludes a manual compaction: a
        // compaction that wins the session between the preflight above and
        // this claim makes `try_claim_run` fail here, so the client gets the
        // honest busy error synchronously instead of an acknowledged
        // `started` prompt whose spawned run is rejected. The admission guard
        // releases the session claim if this handler exits without starting
        // the run (ack writer failure), and the spawned run adopts it.
        let disposition = session.input_disposition();
        let admission = match session.try_claim_run() {
            Ok(admission) => admission,
            Err(error) => {
                self.prompt_claim.store(false, Ordering::SeqCst);
                return Err(error.to_string());
            }
        };
        // The RAII claim guard is built HERE, before anything that can fail or
        // never be polled: moving it into the spawned run alone left the claim
        // taken forever when the response could not be queued (writer gone) or
        // the run's thread/runtime failed to start (the future is dropped
        // without ever being polled, so a guard built inside it never exists).
        let claim_guard = PromptClaimGuard(Arc::clone(&self.prompt_claim));
        // Acknowledge acceptance first so the response line precedes all
        // events emitted by the run; the disposition reports what happened to
        // the input (upstream `PromptDisposition`). Captured before the
        // admission above (which already marks the session RUNNING), so an
        // accepted prompt keeps reporting `started`.
        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
        out.response(
            id.as_deref(),
            "prompt",
            Ok(Some(json!({ "disposition": disposition }))),
        )
        .await?;

        // Event bridge: the agent loop calls the handler synchronously, so a
        // bounded std channel (blocking send = backpressure on the loop,
        // mirroring upstream's awaited writes) feeds a forwarder thread that
        // awaits the bounded stdout channel. A dead writer ends the bridge;
        // the run then reports a terminal error line instead of streaming
        // into a closed pipe.
        let (line_tx, line_rx) = std::sync::mpsc::sync_channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let degraded = Arc::new(AtomicBool::new(false));
        let forwarder_out = out.clone();
        let forwarder_degraded = Arc::clone(&degraded);
        std::thread::spawn(move || {
            for line in line_rx {
                if forwarder_out.tx.blocking_send(line).is_err() {
                    forwarder_degraded.store(true, Ordering::SeqCst);
                    break;
                }
            }
        });
        let events: crate::agent_session::EventHandler = {
            let degraded = Arc::clone(&degraded);
            Arc::new(move |event| {
                // Upstream streams each session event BARE at top level, one
                // per line (rpc-mode.ts `output(toJsonEvent(event))`) through
                // the shared event serializer: `message_update` lines carry
                // the hoisted `usage` and the partial-stripped
                // `assistantMessageEvent` and NO cumulative `message`
                // snapshot (modes/json-event.ts), exactly like the JSON print
                // mode. The line is rendered straight from the borrowed event
                // and pinned byte-identical to the `Value` construction
                // (`PIR-BIN-099`).
                let line = agent_event_wire(&event);
                // Blocking send on the bounded bridge = backpressure. A
                // disconnected forwarder (dead writer) is recorded instead of
                // blocking the loop forever.
                if line_tx.send(line).is_err() {
                    degraded.store(true, Ordering::SeqCst);
                }
            })
        };
        let task_out = out.clone();
        let task_id = id.clone();
        if std::env::var_os("PIR_DEBUG_RPC").is_some() {
            eprintln!("[rpc-debug] spawning prompt run");
        }
        // The prompt future runs on a per-run runtime (`spawn_prompt_run`).
        // Pin the inbox consumers to THIS long-lived serving runtime first:
        // a consumer lazily spawned inside the per-run runtime dies with it,
        // so steering/follow-up queued during a later turn would sit in the
        // channel forever (A27 P1: warm steer/followUp accepted but never
        // delivered, pendingMessageCount stuck at 1).
        if let Ok(queue_runtime) = tokio::runtime::Handle::try_current() {
            session.ensure_queue_consumers_on(&queue_runtime);
        }
        // A dedicated thread/runtime, not `tokio::spawn`: the run's event
        // bridge blocks when the client's stdout stalls, and that must never
        // park the serving runtime's only worker (see `spawn_prompt_run`).
        //
        // Spawn failure answers the already-acknowledged prompt with an error
        // frame: the client was told `started`, so it is waiting for the
        // run's terminal event, and a silently dropped future would leave it
        // waiting forever.
        let failure_out = out.clone();
        let failure_id = id.clone();
        spawn_prompt_run(
            async move {
                // RAII claim guard: released exactly where the run settles —
                // and also on a panic or task cancellation, which the former
                // post-await `store(false)` missed, permanently wedging every
                // later prompt behind "agent is streaming". Constructed
                // outside this future (see above), so a future that is never
                // polled still releases the claim.
                let _claim_guard = claim_guard;
                if std::env::var_os("PIR_DEBUG_RPC").is_some() {
                    eprintln!("[rpc-debug] prompt future started");
                }
                let result = {
                    match run {
                        // The `input` event was already dispatched by
                        // `prepare_prompt_input` above (source "rpc"); the run
                        // consumes that transform instead of emitting again.
                        PromptRun::Text => {
                            session
                                .prompt_with_prepared_input_admitted(
                                    &text,
                                    Vec::new(),
                                    events,
                                    admission,
                                )
                                .await
                        }
                        // Idle slash command with inline image tokens: the
                        // flattened text plus the ordered images.
                        PromptRun::WithImages(images) => {
                            session
                                .prompt_with_prepared_input_admitted(
                                    &text, images, events, admission,
                                )
                                .await
                        }
                        // Idle inline image prompt: the displayed custom
                        // message starts the turn (`pi.sendMessage(...,
                        // {triggerTurn: true})`); the interleaved content is
                        // persisted as-is.
                        PromptRun::PhoneCustom(message) => {
                            session
                                .run_custom_turn_admitted(message, events, admission)
                                .await
                        }
                    }
                };
                if degraded.load(Ordering::SeqCst) {
                    eprintln!("pir rpc: prompt event stream ended: output writer closed");
                    // Best-effort terminal error line for the interrupted run.
                    let _ = task_out
                        .response(
                            task_id.as_deref(),
                            "prompt",
                            Err("rpc output writer closed mid-run; the event stream ended"
                                .to_owned()),
                        )
                        .await;
                }
                if let Err(error) = result {
                    eprintln!("pir rpc: prompt failed: {error}");
                    // The claim was taken but the run never started (an
                    // external stream raced in): report the failure as a
                    // response frame instead of swallowing it.
                    let _ = task_out
                        .response(task_id.as_deref(), "prompt", Err(error.to_string()))
                        .await;
                }
            },
            move || {
                // The acceptance frame is on the wire, so the client is
                // waiting for this prompt's terminal event. Answer it with an
                // error frame instead of leaving the request open. This runs
                // either inside the serving runtime (thread-spawn failure) or
                // on the new thread (runtime-build failure), so it uses the
                // non-blocking write: `blocking_send` would panic in the
                // first case and there is nothing to wait for at teardown.
                let _ = failure_out.try_response(
                    failure_id.as_deref(),
                    "prompt",
                    Err("the rpc agent task could not start".to_owned()),
                );
            },
        );
        Ok(())
    }

    async fn handle_compact(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // A manual compaction summarizes the WHOLE transcript; a paged
        // session widens first instead of compacting its tail window.
        ensure_full_session(&session).await?;
        let instructions = value
            .get("customInstructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let (result, estimated_tokens_after) = session
            .compact_with_estimated_tokens(instructions.as_deref())
            .await
            .map_err(|error| error.to_string())?;
        // The full upstream `CompactionResult` (rpc-types.ts:185,
        // compaction.ts:105-114): `usage` is the summarizer response's usage
        // and `details` the persisted `CompactionDetails` file lists, exactly
        // as the `compaction_end` session event carries them. `firstKeptIndex`
        // stays as the pir-only addition (a client that resolves entry ids
        // through `get_entries` can also use the upstream `firstKeptEntryId`).
        //
        // Limitation: when a `session_before_compact` handler REPLACES the
        // compaction, its arbitrary `details` payload is reduced to the
        // `readFiles`/`modifiedFiles` lists at parse time
        // (`parse_extension_compaction`); pir's `CompactionResult` has no slot
        // for other extension data, so that part is not echoed back.
        let mut data =
            crate::agent_session::compaction_result_wire(&result, estimated_tokens_after);
        if let Some(object) = data.as_object_mut() {
            object.insert("firstKeptIndex".to_owned(), json!(result.first_kept_index));
        }
        Ok(Some(data))
    }

    // -------------------------------------------------------------------
    // Session-control commands (upstream rpc-mode.ts)
    // -------------------------------------------------------------------

    fn serialize_model(model: &pir_ai_types::Model) -> Value {
        serde_json::to_value(model).unwrap_or_else(|_| json!(model.id))
    }

    async fn handle_clear_queue(&self) -> CommandOutcome {
        let session = self.attached()?;
        let cleared = session.clear_queue().await;
        Ok(Some(
            serde_json::to_value(cleared).map_err(|error| error.to_string())?,
        ))
    }

    async fn handle_get_state(&self) -> CommandOutcome {
        let session = self.attached()?;
        // `messageCount` is a whole-session number; a paged session widens
        // (once — later calls are no-ops) so the client's count is complete.
        ensure_full_session(&session).await?;
        let snapshot = session.state();
        let state = json!({
            "model": Self::serialize_model(&session.model()),
            "thinkingLevel": session.thinking_level(),
            "isStreaming": snapshot.streaming,
            // Upstream reports `session.isCompacting` (rpc-mode.ts:453); pir's
            // facade flags every compaction run (manual/threshold/overflow).
            "isCompacting": session.is_compacting(),
            "steeringMode": session.steering_mode(),
            "followUpMode": session.follow_up_mode(),
            "sessionFile": snapshot.session_path,
            "sessionId": snapshot.session_id,
            "sessionName": session.session_name().await,
            "autoCompactionEnabled": session.auto_compaction_enabled(),
            "messageCount": session.message_count().await,
            "pendingMessageCount": session.pending_message_count(),
            // PIR-BIN-075: a store-less (--no-session / SDK without a store)
            // session bounds its in-memory transcript and drops the OLDEST
            // messages at that cap. `historyTrimmed` tells a client the
            // transcript is not the whole conversation and
            // `historyDroppedMessages` how much is missing. Both are `false`/
            // `0` on a persisted session (the cap never applies there), so
            // the pre-fix wire shape is unchanged for those.
            "historyTrimmed": snapshot.history_trimmed,
            "historyDroppedMessages": snapshot.history_dropped_messages,
        });
        Ok(Some(state))
    }

    async fn handle_set_model(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let provider = value.get("provider").and_then(Value::as_str).unwrap_or("");
        let model_id = value.get("modelId").and_then(Value::as_str).unwrap_or("");
        let model = session
            .find_model(provider, model_id)
            .ok_or_else(|| format!("Model not found: {provider}/{model_id}"))?;
        session
            .set_model(model.clone())
            .await
            .map_err(|error| error.to_string())?;
        Ok(Some(Self::serialize_model(&model)))
    }

    async fn handle_cycle_model(&self) -> CommandOutcome {
        let session = self.attached()?;
        match session
            .cycle_model()
            .await
            .map_err(|error| error.to_string())?
        {
            Some(cycle) => Ok(Some(
                serde_json::to_value(cycle).map_err(|error| error.to_string())?,
            )),
            None => Ok(Some(Value::Null)),
        }
    }

    fn handle_available_models(&self) -> CommandOutcome {
        let session = self.attached()?;
        let models: Vec<Value> = session
            .available_models()
            .iter()
            .map(Self::serialize_model)
            .collect();
        Ok(Some(json!({ "models": models })))
    }

    async fn handle_set_thinking_level(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let level_text = value.get("level").and_then(Value::as_str).unwrap_or("");
        let level = crate::ai::providers::resolution::parse_thinking_level(level_text)
            .ok_or_else(|| format!("Invalid thinking level: {level_text}"))?;
        let applied = session.set_thinking_level(level).await;
        // Upstream answers with bare success (rpc-mode.ts:497-500); the
        // applied level is visible via get_state.
        let _ = applied;
        Ok(None)
    }

    async fn handle_cycle_thinking_level(&self) -> CommandOutcome {
        let session = self.attached()?;
        match session.cycle_thinking_level().await {
            Some(level) => Ok(Some(json!({ "level": level }))),
            None => Ok(Some(Value::Null)),
        }
    }

    fn handle_available_thinking_levels(&self) -> CommandOutcome {
        let session = self.attached()?;
        Ok(Some(
            json!({ "levels": session.available_thinking_levels() }),
        ))
    }

    fn handle_set_steering_mode(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        session.set_steering_mode(parse_queue_mode(value)?);
        Ok(None)
    }

    fn handle_set_follow_up_mode(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        session.set_follow_up_mode(parse_queue_mode(value)?);
        Ok(None)
    }

    fn handle_set_auto_compaction(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or("set_auto_compaction requires a boolean 'enabled' field")?;
        session.set_auto_compaction_enabled(enabled);
        Ok(None)
    }

    fn handle_set_auto_retry(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or("set_auto_retry requires a boolean 'enabled' field")?;
        session.set_auto_retry_enabled(enabled);
        Ok(None)
    }

    fn handle_abort_retry(&self) -> CommandOutcome {
        self.attached()?.abort_retry();
        Ok(None)
    }

    async fn handle_bash(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let command = value
            .get("command")
            .and_then(Value::as_str)
            .ok_or("bash requires a 'command' field")?;
        let exclude_from_context = value
            .get("excludeFromContext")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Extension hook first (upstream `emitUserBash`): handlers on BOTH
        // plugin faces are consulted exactly once — the JS runtime at its
        // host-list slot and every native Rust plugin — and a handler that
        // executed the command short-circuits the local execution; its result
        // becomes the response and is recorded explicitly (upstream
        // rpc-mode.ts:569-573 `recordBashResult`). With neither face
        // configured the wrapper reports `Local` and the command runs below.
        let generation = session.session_storage_generation();
        let outcome = session
            .dispatch_user_bash_event(command, exclude_from_context)
            .await;
        match outcome {
            crate::agent_session::UserBashOutcome::Handled {
                output,
                exit_code,
                cancelled,
                truncated,
                full_output_path,
                full_output_error,
            } => {
                // The handler's own `BashResult`, echoed unchanged (upstream
                // `success(id, "bash", eventResult.result)`, rpc-mode.ts:577-586)
                // and recorded verbatim, so its exit code and spill path reach
                // both the client and the model's transcript (PIR-BIN-137).
                let result = crate::agent_session::BashResult {
                    output,
                    exit_code: exit_code.map(|code| code as i32),
                    cancelled,
                    truncated,
                    full_output_path,
                    full_output_error,
                };
                session
                    .record_extension_bash_result_at_generation(
                        command,
                        &result,
                        exclude_from_context,
                        generation,
                    )
                    .await;
                // The handler's whole `BashResult`, and nothing else: upstream
                // answers `success(id, "bash", eventResult.result)` verbatim
                // (rpc-mode.ts:577-586), so an extra `isError` key would be a
                // field upstream never sends (PIR-BIN-137 re-check).
                return Ok(Some(
                    serde_json::to_value(&result).map_err(|error| error.to_string())?,
                ));
            }
            crate::agent_session::UserBashOutcome::Operations { operations } => {
                // Upstream rpc-mode.ts:579-583 passes
                // `operations: eventResult?.operations` into `executeBash`,
                // whose local default is replaced by the extension's
                // `BashOperations.exec` (a JS closure over its own
                // transport). The session's executor runs those operations
                // through the extension runtime — streaming the same
                // `bash_execution_update` session events as a local command —
                // and RECORDS the result itself, so the response is its
                // `BashResult` and the result is not recorded twice here.
                let result = session
                    .execute_user_bash_operations(
                        &operations,
                        command,
                        exclude_from_context,
                        None,
                        generation,
                    )
                    .await;
                return Ok(Some(
                    serde_json::to_value(&result).map_err(|error| error.to_string())?,
                ));
            }
            crate::agent_session::UserBashOutcome::Aborted { errors } => {
                // Upstream reports every handler failure through the
                // extension runtime's `onError` as its own frame
                // (`rpc-mode.ts:370-372`), and the `bash` request is refused
                // with the handler's message -- a generic sentence left the
                // client with no idea what the extension said (PIR-BIN-138).
                self.emit_extension_errors(&errors).await;
                let message = errors
                    .last()
                    .map(|error| error.error.clone())
                    .unwrap_or_else(|| "bash command aborted by an extension handler".to_owned());
                return Err(message);
            }
            crate::agent_session::UserBashOutcome::Local => {}
        }
        // Upstream rpc-mode.ts:577-586 passes the RPC request id as
        // `executeBash`'s `options.id`, so every streamed chunk emits
        // `{type: "bash_execution_update", id, delta}` on the event stream
        // (agent-session.ts:3862); pir forwards those through the
        // session-event bridge (see `build_and_attach`).
        let id = value.get("id").and_then(Value::as_str);
        let result = session
            .execute_bash_with_id_at_generation(command, exclude_from_context, id, None, generation)
            .await;
        Ok(Some(
            serde_json::to_value(result).map_err(|error| error.to_string())?,
        ))
    }

    fn handle_abort_bash(&self) -> CommandOutcome {
        self.attached()?.abort_bash();
        Ok(None)
    }

    /// In-flight background tool calls of the attached session
    /// (`TOOL-BACKGROUND-SCOPE.md` §2.5).
    ///
    /// Payload: one JSON array of `{callId, toolName, parentToolCallId?}`
    /// snapshots — an empty array when nothing is in flight. The key names
    /// are the ones the `background_tool_end` event uses, so a client can
    /// correlate a snapshot with the completion it later receives;
    /// `parentToolCallId` is omitted for model-issued calls (the
    /// `Option::is_none` omission style of the sibling event payloads).
    /// `BackgroundCallStatus` carries no `rename_all` of its own (and is
    /// owned by another module), so the wire keys are mapped explicitly here
    /// instead of serializing it wholesale.
    fn handle_background_calls(&self) -> CommandOutcome {
        let calls: Vec<Value> = self
            .attached()?
            .background_calls()
            .into_iter()
            .map(|call| {
                let mut entry = json!({ "callId": call.call_id, "toolName": call.tool_name });
                if let Some(parent) = call.parent_call_id {
                    entry["parentToolCallId"] = json!(parent);
                }
                entry
            })
            .collect();
        Ok(Some(Value::Array(calls)))
    }

    /// Abort one in-flight background tool call by its provider tool-call id
    /// (the `abort_bash` mirror, per call id).
    ///
    /// Payload: `{"inFlight": bool}` — `true` when the call was still in
    /// flight and its own abort signal has now been fired, `false` for an
    /// unknown or already settled id (a successful no-op). Unlike
    /// `abort_bash`'s bare success, the boolean tells the client whether the
    /// abort actually cancelled anything.
    fn handle_abort_background(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let call_id = value
            .get("callId")
            .and_then(Value::as_str)
            .ok_or("abort_background requires a 'callId' field")?;
        Ok(Some(
            json!({ "inFlight": session.abort_background(call_id) }),
        ))
    }

    /// Abort every in-flight background tool call of the attached session
    /// (the session-switch / teardown path of `TOOL-BACKGROUND-SCOPE.md`
    /// §2.5).
    ///
    /// Payload: the number of calls that were cancelled (`0` when none was in
    /// flight).
    fn handle_abort_all_background(&self) -> CommandOutcome {
        Ok(Some(json!(self.attached()?.abort_all_background())))
    }

    async fn handle_session_stats(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Token/cost/message totals cover the whole session (including
        // history compaction removed); widening first keeps a paged session
        // from reporting only its tail window.
        ensure_full_session(&session).await?;
        let stats = session.session_stats().await;
        Ok(Some(
            serde_json::to_value(stats).map_err(|error| error.to_string())?,
        ))
    }

    #[cfg(feature = "export-html")]
    async fn handle_export_html(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let Some(path) = session.state().session_path else {
            return Err("cannot export an in-memory session (--no-session)".to_owned());
        };
        let output = value
            .get("outputPath")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from);
        let written = crate::coding_agent::export_html::export_session_to_html(
            std::path::Path::new(&path),
            output.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        Ok(Some(json!({ "path": written.display().to_string() })))
    }

    /// `export_html` without the `export-html` feature (an `rpc`-only library
    /// build): the command stays on the wire and answers the documented
    /// missing-feature error. The error is returned BEFORE `attached()`, so
    /// the text is pinnable without a session/provider and an unattached
    /// client gets the same answer as an attached one.
    #[cfg(not(feature = "export-html"))]
    async fn handle_export_html(&self, _value: &Value) -> CommandOutcome {
        Err(
            "`export_html` is unavailable: this build was built without the `export-html` feature"
                .to_owned(),
        )
    }

    async fn handle_new_session(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let cwd = session
            .with_session_manager(|sm| sm.cwd().to_owned())
            .await
            .unwrap_or_else(current_cwd_string);
        let mut new_session = SessionManager::create(&cwd, &self.session_dir)
            .map_err(|error| format!("new session failed: {error}"))?;
        // Optional `parentSession` (upstream `newSession({ parentSession })`):
        // re-issue the fresh header with the parent link recorded. The API is
        // always available on the attached session, so the field is honored.
        if let Some(parent) = value
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            new_session
                .new_session(Some(crate::session_manager::NewSessionOptions {
                    id: None,
                    parent_session: Some(parent),
                }))
                .map_err(|error| format!("new session failed: {error}"))?;
        }
        // Upstream `teardownCurrent`: abort and settle an in-flight run before
        // the outgoing transcript is replaced, so its aborted turn (assistant
        // message included) is persisted there and the old agent can never
        // emit into the replacement session.
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage(new_session).await {
            // Only a `session_before_switch` handler can refuse here (storage
            // was checked above): upstream answers `{cancelled: true}`.
            return Ok(Some(json!({ "cancelled": true })));
        }
        // The session now lives in a fresh file for `cwd`: commands are
        // discovered from that cwd from here on.
        self.rebind_resource_cwd(cwd);
        Ok(Some(json!({ "cancelled": false })))
    }

    async fn handle_switch_session(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let name = value
            .get("sessionPath")
            .and_then(Value::as_str)
            .ok_or("switch_session requires a 'sessionPath' field")?;
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let manager = self
            .resolve_session_file(name)
            .map_err(|error| error.to_string())?;
        let switched_cwd = manager.cwd().to_owned();
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage(manager).await {
            return Ok(Some(json!({ "cancelled": true })));
        }
        // The swapped-in session carries its own cwd; `get_commands` follows
        // it.
        self.rebind_resource_cwd(switched_cwd);
        // Upstream `switchSession` answers with `{cancelled}` only.
        Ok(Some(json!({ "cancelled": false })))
    }

    async fn handle_fork(&self, value: &Value) -> CommandOutcome {
        // Upstream rpc-mode.ts:577-586: `runtimeHost.fork(command.entryId)`
        // → `fork(entryId, undefined)` → position defaults to "before"
        // (agent-session-runtime.ts:263-289): the entry must be a user
        // message, the fork branches at its PARENT (a fresh session with a
        // `parentSession` link when there is none), and the response carries
        // `text: result.selectedText` / `cancelled`. pir additionally accepts
        // `position` ("at" branches at the entry itself) for the
        // `runtimeHost.fork(entryId, {position})` surface. Upstream's
        // `session_before_fork` dispatch (a cancel aborts the fork) runs
        // inside `AgentSession::fork_entry`.
        let session = self.attached()?;
        match value.get("entryId").and_then(Value::as_str) {
            Some(entry_id) => {
                let _swap = self.begin_storage_replacement()?;
                self.settle_before_storage_replacement(&session).await?;
                let position = crate::agent_session::ForkPosition::parse(
                    value.get("position").and_then(Value::as_str),
                );
                match session.fork_entry(entry_id, position).await {
                    Ok(crate::agent_session::ForkEntryOutcome::Branched { selected_text }) => {
                        let mut data = json!({ "cancelled": false });
                        if let Some(text) = selected_text {
                            data["text"] = json!(text);
                        }
                        Ok(Some(data))
                    }
                    Ok(crate::agent_session::ForkEntryOutcome::Cancelled) => {
                        Ok(Some(json!({ "cancelled": true })))
                    }
                    Err(error) => Err(error),
                }
            }
            None => {
                let cancelled = self.fork_current("fork").await?;
                Ok(Some(json!({ "text": "", "cancelled": cancelled })))
            }
        }
    }

    async fn handle_clone(&self) -> CommandOutcome {
        let cancelled = self.fork_current("clone").await?;
        // Upstream `clone` answers with `{cancelled}` only.
        Ok(Some(json!({ "cancelled": cancelled })))
    }

    /// Shared `fork`/`clone` body (upstream forks from a selected entry; pir
    /// duplicates the session at the current position). Returns whether a
    /// `session_before_switch` handler cancelled the storage replacement.
    async fn fork_current(&self, label: &str) -> Result<bool, String> {
        let session = self.attached()?;
        let Some(path) = session.state().session_path else {
            return Err(format!(
                "cannot {label} an in-memory session (--no-session)"
            ));
        };
        if session.session_manager().is_none() {
            return Err("no attached session storage; the run stays ephemeral".to_owned());
        }
        let _swap = self.begin_storage_replacement()?;
        let cwd = session
            .with_session_manager(|sm| sm.cwd().to_owned())
            .await
            .unwrap_or_else(current_cwd_string);
        let forked = SessionManager::fork_from_source(
            std::path::Path::new(&path),
            &cwd,
            &self.session_dir,
            None,
        )
        .map_err(|error| format!("{label} failed: {error}"))?;
        self.settle_before_storage_replacement(&session).await?;
        if !session.replace_session_storage_forked(forked).await {
            return Ok(true);
        }
        // The forked storage keeps this cwd; command discovery follows it.
        self.rebind_resource_cwd(cwd);
        Ok(false)
    }

    async fn handle_get_entries(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // Whole-session read: a paged session widens first, so `since` can
        // name an entry in the skipped prefix and the client never receives a
        // truncated entry list.
        ensure_full_session(&session).await?;
        let Some(handle) = session.session_manager() else {
            return Err("no attached session storage".to_owned());
        };
        let manager = handle.lock().await;
        // Serialize straight off the resident (Arc-shared) list: `entries()`
        // deep-clones every entry (tool outputs included) just to hand the
        // clone to `to_value`, which this command — polled by clients with
        // `since` — paid per call. The header filter and the JSON bytes are
        // the same (r2b per-worker row R6).
        let mut entries: Vec<Value> = manager
            .resident_entries()
            .iter()
            .filter(|entry| !entry.is_header())
            .filter_map(|entry| serde_json::to_value(&**entry).ok())
            .collect();
        if let Some(since) = value.get("since").and_then(Value::as_str) {
            let index = entries
                .iter()
                .position(|entry| entry.get("id").and_then(Value::as_str) == Some(since))
                .ok_or_else(|| format!("Entry not found: {since}"))?;
            entries.drain(..=index);
        }
        let leaf = manager.leaf_id().map(str::to_owned);
        Ok(Some(json!({ "entries": entries, "leafId": leaf })))
    }

    async fn handle_get_tree(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Whole-session read (see `ensure_full_session`): the tree the client
        // walks must cover the prefix, and a later tree navigation/entry read
        // resolves ids through the resident index.
        ensure_full_session(&session).await?;
        let Some(handle) = session.session_manager() else {
            return Err("no attached session storage".to_owned());
        };
        let manager = handle.lock().await;
        // Iterative serialization: the tree nests one node per entry, and the
        // recursive `serde` path would overflow on a long session (see
        // `tree_to_value`). The response object is built with explicit inserts
        // because `json!` routes a `Value` expression through
        // `serde_json::to_value`, i.e. a recursive deep clone of the tree; the
        // writer task serializes and tears the value down iteratively.
        let tree = tree_to_value(manager.tree());
        let leaf = manager.leaf_id().map(str::to_owned);
        let mut data = serde_json::Map::new();
        data.insert(String::from("tree"), tree);
        data.insert(
            String::from("leafId"),
            leaf.map_or(Value::Null, Value::String),
        );
        Ok(Some(Value::Object(data)))
    }

    async fn handle_last_assistant_text(&self) -> CommandOutcome {
        let session = self.attached()?;
        // Reads the transcript: widen a paged session first (a tail window
        // whose newest entry is not an assistant message would answer `null`
        // for a session that HAS one in the prefix).
        ensure_full_session(&session).await?;
        let text = session.last_assistant_text().await;
        Ok(Some(json!({ "text": text })))
    }

    async fn handle_set_session_name(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if name.is_empty() {
            return Err("Session name cannot be empty".to_owned());
        }
        session
            .set_session_name(&name)
            .await
            .map_err(|error| error.to_string())?;
        Ok(None)
    }

    /// Upstream `get_messages` (`{ messages: session.messages }`).
    ///
    /// The default view is the COMPLETE message list
    /// ([`AgentSession::full_messages_json`], upstream `session.messages`):
    /// custom/`bashExecution` records, extension `custom_message` entries and
    /// compaction/branch summary records in their own roles. A client that
    /// wants the LLM-flattened projection (custom records rendered as user
    /// text, summaries framed, `!!` records omitted) passes `"view": "llm"`;
    /// that is exactly what `get_messages` answered before this change, so it
    /// stays reachable without a new command.
    async fn handle_get_messages(&self, value: &Value) -> CommandOutcome {
        let session = self.attached()?;
        // The read covers the resident entries: widen a paged session so the
        // client receives the whole conversation.
        ensure_full_session(&session).await?;
        match value.get("view").and_then(Value::as_str).unwrap_or("full") {
            "full" => Ok(Some(
                json!({ "messages": session.full_messages_json().await }),
            )),
            "llm" => Ok(Some(json!({ "messages": session.transcript_json().await }))),
            other => Err(format!(
                "invalid 'view' value: {other} (expected \"full\" or \"llm\")"
            )),
        }
    }

    /// Upstream `getUserMessagesForForking`: the user text messages on the
    /// current branch, each as `{ entryId, text }`.
    ///
    /// Walks the RAW entry list, like upstream
    /// (`agent-session.ts:4378-4397`: `sessionManager.getEntries()` →
    /// `entry.type === "message"` → `entry.message.role === "user"`). The
    /// projected context is the wrong source here: after a compaction it
    /// starts at the cut point, so every user turn the summary replaced
    /// silently stopped being a fork point (PIR-BIN-139).
    async fn handle_get_fork_messages(&self) -> CommandOutcome {
        let session = self.attached()?;
        // The branch covers the whole session, not just its tail window.
        ensure_full_session(&session).await?;
        let messages = session
            .with_session_manager(|sm| {
                sm.resident_entries()
                    .iter()
                    .filter_map(|entry| {
                        let crate::session_manager::FileEntry::Message(message) = &**entry else {
                            return None;
                        };
                        let Message::User(user) = Message::from(message.message.clone()) else {
                            return None;
                        };
                        let text = user
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        // Upstream keeps only entries with non-empty text
                        // (`if (text)`).
                        (!text.is_empty()).then(|| json!({ "entryId": message.id, "text": text }))
                    })
                    .collect::<Vec<Value>>()
            })
            .await
            .unwrap_or_default();
        Ok(Some(json!({ "messages": messages })))
    }

    /// Upstream `get_commands`: extension commands from the attached session's
    /// runtime, then prompt templates and skills discovered for the cwd
    /// (invocable via prompt).
    ///
    /// Every entry carries the full upstream `RpcSlashCommand.sourceInfo`
    /// (`rpc-types.ts:81-90`): `path` plus the `source`/`scope`/`origin`/
    /// `baseDir` provenance pir can establish from the resource's location,
    /// inferred exactly like upstream `resource-loader.ts`
    /// `getDefaultSourceInfoForPath`. Fields a resource genuinely lacks (an
    /// extension whose JS registry exported only a path) are filled from that
    /// path; nothing is invented for a resource with no path at all.
    fn handle_get_commands(&self) -> CommandOutcome {
        let mut commands: Vec<Value> = Vec::new();
        // The discovery context is the one bound when this session was
        // built/attached — its cwd and the agent dir of that moment — not the
        // live process environment, so an agent-dir change cannot make an
        // attached session report another directory's commands. It is also
        // what sourceInfo provenance is resolved against.
        let resource_env = self
            .resource_env
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (cwd, agent_dir) = match resource_env {
            Some(env) => (env.cwd, env.agent_dir),
            // No attached session: the live values are all there is.
            None => (
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                crate::coding_agent::context::agent_dir(),
            ),
        };
        if let Ok(session) = self.attached() {
            if let Some(runtime) = session.extensions_handle() {
                for command in runtime.command_defs() {
                    let mut entry = json!({
                        "name": command.name,
                        "description": command.description,
                        "source": "extension",
                    });
                    if !command.source_info.path.is_empty() {
                        let info = command
                            .source_info
                            .clone()
                            .filled_from_path(&cwd, &agent_dir);
                        entry["sourceInfo"] = source_info_value(&info);
                    }
                    commands.push(entry);
                }
            }
            // Native (Rust backend) builtin commands live in the session's
            // `PluginHost` registry, not in the JS extension runtime above.
            // The TUI slash menu and the phone catalog enumerate this same
            // snapshot, so an RPC client must see the commands it can really
            // dispatch (`/todos`, `/memory`, `/mcp`, `/phone-start`, ...).
            // Dedupe against JS command names: the runtime registration wins
            // and keeps its sourceInfo.
            let mut seen: std::collections::HashSet<String> = commands
                .iter()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            for (name, description) in session.native_plugin_command_specs() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                commands.push(json!({
                    "name": name,
                    "description": description,
                    "source": "extension",
                }));
            }
        }
        // Skill/prompt-template commands come from the SESSION's installed
        // resource set — the exact list `/skill:` / `/template` expansion
        // consults. A fresh ambient discovery here used to advertise commands
        // the session could never execute, and ignored
        // `--no-skills`/`--no-prompt-templates` (a ghost command).
        if let Ok(session) = self.attached() {
            let (skills, prompt_templates) = session.prompt_resources();
            for template in &prompt_templates {
                let info = crate::extensions::SourceInfo::for_resource_path(
                    &template.file_path,
                    &cwd,
                    &agent_dir,
                );
                commands.push(json!({
                    "name": template.name,
                    "description": template.description,
                    "source": "prompt",
                    "sourceInfo": source_info_value(&info),
                }));
            }
            for skill in &skills {
                // Upstream skill source info uses the skill's own directory as
                // `baseDir` (`createSkillSourceInfo(..., baseDir: skillDir)`)
                // while the scope still comes from the containing root.
                let mut info =
                    crate::extensions::SourceInfo::for_resource_path(&skill.path, &cwd, &agent_dir);
                if let Some(parent) = skill.path.parent() {
                    info.base_dir = Some(parent.to_string_lossy().into_owned());
                }
                commands.push(json!({
                    "name": format!("skill:{}", skill.name),
                    "description": skill.description,
                    "source": "skill",
                    "sourceInfo": source_info_value(&info),
                }));
            }
        }
        Ok(Some(json!({ "commands": commands })))
    }
}

/// Prompt/steer message text: `text` first, `message` as an alias.
fn message_text(value: &Value) -> String {
    value
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn current_cwd_string() -> String {
    std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned())
}

/// Materialize the CLI's startup session plan for the RPC host.
///
/// `Ok(None)` is the ephemeral (`--no-session`) run: the host still attaches
/// an in-memory session (upstream `SessionManager.inMemory`), it just has no
/// storage. Every other plan opens/creates/fork its storage and passes the
/// same headless cwd guard as `attach` (`assertSessionCwdExists`,
/// session-cwd.ts:54-59) before the host starts serving.
fn open_startup_session(
    plan: &crate::coding_agent::session_resolve::SessionPlan,
    session_dir: &Path,
) -> crate::Result<Option<SessionManager>> {
    if matches!(
        plan,
        crate::coding_agent::session_resolve::SessionPlan::Ephemeral { .. }
    ) {
        return Ok(None);
    }
    let cwd = current_cwd_string();
    let manager =
        crate::coding_agent::session_resolve::open_session_manager(plan, &cwd, session_dir)?;
    if let Some(manager) = &manager {
        if let Some(issue) = manager.missing_session_cwd() {
            return Err(anyhow::anyhow!(issue.error_message(&cwd)));
        }
    }
    Ok(manager)
}

// ---------------------------------------------------------------------------
// get_commands sourceInfo (upstream `SourceInfo` / `getDefaultSourceInfoForPath`)
// ---------------------------------------------------------------------------

/// `SourceInfo` wire object: `path` always, the provenance fields only when
/// known (see `SourceInfo`'s serde attributes).
fn source_info_value(info: &crate::extensions::SourceInfo) -> Value {
    serde_json::to_value(info).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// M6 seam: read one line from `bytes` with the production reader and report
/// the outcome in a test-friendly form.
///
/// `Ok(Some(line))` for a decoded line, `Ok(None)` for a clean EOF, and the
/// error variant name otherwise. Exercising the REAL reader (not a copy) is
/// what pins the strict-UTF-8 contract.
#[doc(hidden)]
pub async fn read_json_line_for_test(bytes: &[u8]) -> Result<Option<String>, &'static str> {
    let mut reader = tokio::io::BufReader::new(bytes);
    match read_json_line(&mut reader, 1 << 20).await {
        Ok(line) => Ok(line),
        Err(LineReadError::Io(_)) => Err("io"),
        Err(LineReadError::InvalidUtf8) => Err("invalid-utf8"),
        Err(LineReadError::TooLong) => Err("too-long"),
    }
}

/// Why reading one JSON line stopped.
enum LineReadError {
    /// Underlying I/O failure.
    Io(std::io::Error),
    /// The line's bytes are not valid UTF-8.
    ///
    /// M6: the decoder used to run `String::from_utf8_lossy`, silently
    /// substituting U+FFFD for every bad byte. A mangled frame then either
    /// parsed into something the peer never sent or produced a confusing JSON
    /// error pointing at a valid-looking character, so the operator could not
    /// tell corruption from a protocol mistake. This variant keeps the
    /// previous `lines()` contract (invalid UTF-8 fails the read) and names the
    /// real cause.
    InvalidUtf8,
    /// More than the configured limit of bytes arrived without a newline.
    TooLong,
}

/// Read one LF-delimited line, bounded: at most `limit` bytes may arrive
/// before the newline, so a peer streaming newline-free bytes cannot grow
/// the buffer without bound. Returns `Ok(None)` at a clean EOF; a final
/// unterminated line is returned like the previous `lines()` did. Buffered
/// reads (`fill_buf`) keep this O(total bytes), not byte-at-a-time.
async fn read_json_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<String>, LineReadError> {
    let decode = |bytes: Vec<u8>| {
        // M6: strict decoding. A lossy decode hid the corruption behind
        // replacement characters, which either changed the JSON meaning or
        // produced a parse error that pointed at a valid character.
        match String::from_utf8(bytes) {
            Ok(line) => Ok(Some(line)),
            Err(_) => Err(LineReadError::InvalidUtf8),
        }
    };
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if available.is_empty() {
            // EOF: a partial final line is still delivered, an empty buffer
            // means the stream ended cleanly.
            return if bytes.is_empty() {
                Ok(None)
            } else {
                decode(bytes)
            };
        }
        match available.iter().position(|&byte| byte == b'\n') {
            Some(newline) => {
                if bytes.len() + newline > limit {
                    return Err(LineReadError::TooLong);
                }
                bytes.extend_from_slice(&available[..newline]);
                reader.consume(newline + 1);
                return decode(bytes);
            }
            None => {
                if bytes.len() + available.len() > limit {
                    return Err(LineReadError::TooLong);
                }
                bytes.extend_from_slice(available);
                let buffered = available.len();
                reader.consume(buffered);
            }
        }
    }
}

/// JSON-line RPC server over any async reader/writer pair (testable).
pub struct RpcServer {
    session_dir: PathBuf,
    factory: SessionFactory,
    /// The session the host attaches at startup (upstream `main.ts:950-952`
    /// hands `runRpcMode` the session the CLI already created/opened). `None`
    /// keeps the library-embedder behavior: no session until `attach`/`create`.
    startup_session: Option<crate::coding_agent::session_resolve::SessionPlan>,
    /// Force the PROCESS to exit once `serve` finishes, instead of letting
    /// the caller's tokio runtime shut down.
    ///
    /// Upstream's RPC host ends every path with `process.exit()`; pir's
    /// `serve` returns instead, which is right for embedders but not for the
    /// CLI: tokio's stdin reader is a blocking task parked inside
    /// `ReadFile`/`read(2)`, so dropping the runtime waits for a read that
    /// only completes when the client closes the pipe. A host-initiated exit —
    /// an idle `ctx.shutdown()` (#11599), a dead output writer, a startup
    /// attach error — would then hang until the client happened to close
    /// stdin. Set by the CLI entry points; `false` for library embedders.
    exit_process_when_done: bool,
}

impl RpcServer {
    /// Build a server rooted at `session_dir`, using `factory` to construct
    /// attached [`AgentSession`]s. No startup session is attached.
    pub fn new(session_dir: PathBuf, factory: SessionFactory) -> Self {
        Self {
            session_dir,
            factory,
            startup_session: None,
            exit_process_when_done: false,
        }
    }

    /// Make `serve` end the process instead of only returning (see
    /// [`Self::exit_process_when_done`]). The CLI's RPC entry points set this;
    /// a library embedder must not, or it would take the host process down.
    pub fn exit_process_when_done(mut self) -> Self {
        self.exit_process_when_done = true;
        self
    }

    /// Attach `plan`'s session BEFORE the first protocol line is read
    /// (upstream `main.ts:950-952` -> `modes/rpc/rpc-mode.ts:54-57`): the
    /// session the CLI selected with `--session`/`--resume`/`--fork`/
    /// `--session-id`, or the fresh session the CLI planned, is the attached
    /// session from the start. Clients no longer need a preliminary
    /// `attach`/`create`; an explicit `attach`/`create` still replaces it
    /// exactly as before.
    pub fn with_startup_session(
        mut self,
        plan: crate::coding_agent::session_resolve::SessionPlan,
    ) -> Self {
        self.startup_session = Some(plan);
        self
    }

    /// Serve the JSON-line protocol until `input` closes or the output writer
    /// dies.
    pub async fn serve<R, W>(&self, input: R, output: W) -> crate::Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let result = self.serve_inner(input, output).await;
        if self.exit_process_when_done {
            // CLI process boundary (see [`Self::exit_process_when_done`]):
            // every teardown in `serve_inner` is done, so leave NOW instead of
            // returning into a runtime whose stdin reader is still parked in a
            // blocking read. The client kept the pipe open — exactly the case
            // an extension-requested exit must handle (`ctx.shutdown()`,
            // upstream #11599) — and `process.exit` is what upstream's RPC
            // `shutdown()` does. A closed consumer pipe (`pir rpc | head`)
            // stays the conventional quiet exit 0, as at the other CLI
            // boundaries.
            match &result {
                Ok(()) => std::process::exit(0),
                Err(error) if crate::coding_agent::output::is_broken_pipe_error(error) => {
                    std::process::exit(0);
                }
                Err(error) => {
                    // Same shape the binary's `Result` return produces.
                    eprintln!("Error: {error:?}");
                    std::process::exit(1);
                }
            }
        }
        result
    }

    async fn serve_inner<R, W>(&self, input: R, output: W) -> crate::Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, rx) = tokio::sync::mpsc::channel::<OutWire>(OUT_CHANNEL_CAPACITY);
        let (writer_alive_tx, mut writer_alive_rx) = tokio::sync::watch::channel(true);
        let (writer_stop_tx, writer_stop_rx) = tokio::sync::watch::channel(false);
        // Off the serving runtime's workers: a stalled client parks the
        // writer's write, not the stdin loop (see `spawn_writer_thread`).
        let mut writer = spawn_writer_thread(rx, output, writer_alive_tx, writer_stop_rx);
        let out = Out { tx: tx.clone() };
        drop(tx);

        // `Arc` so every input line can be dispatched on its own task (see
        // the loop below) while the UI poller keeps reading the session slot.
        let state = Arc::new(RpcServerState::new(
            self.session_dir.clone(),
            self.factory.clone(),
        ));
        // In-flight dispatched commands (see `MAX_CONCURRENT_COMMAND_DISPATCHES`).
        let running_commands = Arc::new(AtomicUsize::new(0));

        // Extension UI bridge: forward presentation-class extension
        // notifications (dialogs, title, editor, widgets, notify, status) as
        // `extension_ui_request` protocol lines. Replies arrive as
        // `extension_ui_response` frames dispatched in
        // `RpcServerState::dispatch`; an unanswered dialog resolves `null`
        // after the runtime's dialog TTL, so an unresponsive client degrades
        // instead of wedging the run.
        let ui_poller = {
            let session_slot = Arc::clone(&state.session);
            let out = out.clone();
            tokio::spawn(async move {
                // Adaptive cadence: 50 ms while dialogs/status updates flow,
                // doubling up to 500 ms while the queue stays empty (an idle
                // session must not take the global state lock 20x/s). A
                // drained notification snaps it back to the base.
                let mut interval = UI_POLL_INTERVAL;
                loop {
                    tokio::time::sleep(interval).await;
                    let session = session_slot
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(session) = session else {
                        // No attached session: keep checking, but slowly.
                        interval = ui_poll_interval(interval, false);
                        continue;
                    };
                    match drain_extension_ui_notifications(&session, &out).await {
                        Ok(found) => interval = ui_poll_interval(interval, found),
                        Err(()) => return,
                    }
                }
            })
        };

        // Idle `ctx.shutdown()` watcher (upstream #11599, fixed in #11746): an
        // extension can request a shutdown from a timer or promise
        // continuation while the session is idle — no command arrives and no
        // run settles, so neither the post-command check nor the
        // `agent_settled` observer would ever see it. Upstream's shutdown
        // handler schedules `setImmediate(checkShutdownRequested)` for exactly
        // that case (`rpc-mode.ts:364-368`); pir's notification queue is
        // pull-only, so this watcher is that tick.
        //
        // It only PEEKS, never consumes: the exit boundary owns the request,
        // and one raised while a run is streaming must stay latched for that
        // run's own settled observer. It also wakes only an IDLE host; a busy
        // one leaves the latch to the run boundary.
        let shutdown_watcher = {
            let session_slot = Arc::clone(&state.session);
            let shutdown_signal = Arc::clone(&state.shutdown_signal);
            let prompt_claim = Arc::clone(&state.prompt_claim);
            let storage_claim = Arc::clone(&state.storage_claim);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(SHUTDOWN_IDLE_CHECK_INTERVAL).await;
                    let session = session_slot
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(session) = session else {
                        continue;
                    };
                    if prompt_claim.load(Ordering::SeqCst)
                        || storage_claim.load(Ordering::SeqCst)
                        || session.is_streaming()
                        || session.is_compacting()
                    {
                        continue;
                    }
                    let pending = session.shutdown_requested()
                        || session.extensions_handle().is_some_and(|runtime| {
                            runtime.has_notification(|notification| {
                                matches!(notification, Notification::ShutdownRequest)
                            })
                        });
                    if pending {
                        // One notification is enough: the serve loop either
                        // exits on it or finds a run that started meanwhile and
                        // leaves the request latched (the settled observer
                        // re-raises the signal).
                        shutdown_signal.notify_one();
                        return;
                    }
                }
            })
        };

        // Startup attach (upstream `runRpcMode(runtime)`): materialize the
        // CLI's session plan and build the attached session before the read
        // loop, so the very first command already sees it. A failure (stored
        // cwd gone, unreadable session, no model) ends the host like the
        // upstream runtime creation does.
        if let Some(plan) = &self.startup_session {
            let session = match open_startup_session(plan, &self.session_dir) {
                Ok(session) => session,
                Err(error) => {
                    ui_poller.abort();
                    shutdown_watcher.abort();
                    // The writer is a dedicated thread now: dropping the
                    // result receiver plus the `Out` senders closes its
                    // channel, so it drains and exits (no `JoinHandle`).
                    drop(writer);
                    return Err(error);
                }
            };
            match state.build_and_attach(session, &out) {
                Ok(Some((_, attached))) => {
                    // Upstream binds extensions (and so dispatches
                    // `session_start`) BEFORE the read loop
                    // (`rpc-mode.ts:338/397`): a handler's timer, tool or
                    // `ctx.shutdown()` is live from startup, not from the first
                    // prompt. See `dispatch_attach_session_start`.
                    RpcServerState::dispatch_attach_session_start(&attached).await;
                }
                Ok(None) => {}
                Err(error) => {
                    // A model-less build (for example the `cli`-only feature row,
                    // or a fresh install before `auth login`) can still serve the
                    // protocol: the client may `set_model`/`create` later. The RPC
                    // host must not exit on closed stdin just because no startup
                    // model exists. Every command that needs a session reports the
                    // same typed error through the normal dispatch path.
                    if error.contains("no model available") {
                        eprintln!("pir rpc: startup session deferred: {error}");
                    } else {
                        ui_poller.abort();
                        shutdown_watcher.abort();
                        // See above: dropping the result receiver and the senders
                        // ends the dedicated writer thread.
                        drop(writer);
                        return Err(anyhow::anyhow!(
                            "cannot attach the startup session: {error}"
                        ));
                    }
                }
            }
        }

        let mut input = BufReader::new(input);
        loop {
            let line = tokio::select! {
                // The writer died (output write failed): responses can no
                // longer reach the client. Stop serving instead of silently
                // dropping every future response and streaming events into a
                // closed pipe. (`changed` also resolves on sender drop —
                // treated the same, the writer is gone either way.)
                _ = writer_alive_rx.changed() => {
                    // A `BrokenPipe` writer death still ends serve with an
                    // error (see the writer drain below); only its duplicate
                    // stderr diagnostic is suppressed (`pir rpc | head`).
                    // Any other write failure keeps the diagnostic.
                    if !crate::coding_agent::output::stdout_is_broken() {
                        eprintln!("pir rpc: output writer closed; ending session");
                    }
                    break;
                }
                // `ctx.shutdown()`: the run in flight settled (or the idle
                // command answered), so leave through the normal teardown
                // below instead of waiting for another input line (upstream
                // `checkShutdownRequested`, rpc-mode.ts:746/789).
                _ = state.shutdown_signal.notified() => {
                    // The shutdown request is a LATCHING intent: whoever
                    // notified (the watcher peeking an idle request, the
                    // post-command check, or the `agent_settled` observer)
                    // may have consumed it already, so this arm must NOT
                    // simply defer when a run is still in flight — deferring
                    // here would drop the request forever (the run's observer
                    // fires `agent_settled` just BEFORE `prompt_claim` clears,
                    // so the first notification can land while
                    // `run_in_flight()` is still true).
                    //
                    // Instead, wait out the in-flight run and then leave
                    // through the normal teardown. The run task clears its
                    // claims itself, so this wait does not depend on the serve
                    // loop making progress. Bounded so a wedged run cannot
                    // hold the exit forever; the teardown below is bounded
                    // too (upstream's `checkShutdownRequested` waits for
                    // `session.isIdle` before exiting, rpc-mode.ts:750-759).
                    let mut waited = 0u32;
                    while state.run_in_flight() && waited < SHUTDOWN_IDLE_WAIT_MS {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        waited += 10;
                    }
                    if state.run_in_flight() {
                        eprintln!(
                            "pir rpc: shutdown requested but a run is still active; exiting anyway"
                        );
                    }
                    eprintln!("pir rpc: shutdown requested by an extension");
                    break;
                }
                read = read_json_line(&mut input, DEFAULT_MAX_LINE_LENGTH) => match read {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(LineReadError::Io(error)) => {
                        eprintln!("pir rpc: stdin read failed: {error}");
                        break;
                    }
                    Err(LineReadError::InvalidUtf8) => {
                        // M6: the bytes are not UTF-8, so there is no line to
                        // parse. Report it as a parse failure (upstream's
                        // "parse" command shape) and keep serving — the same
                        // treatment a malformed JSON line gets below, which is
                        // also why the connection is not torn down (the
                        // remaining bytes may still be readable frames).
                        eprintln!("pir rpc: stdin line is not valid UTF-8; ignoring it");
                        if out
                            .response(
                                None,
                                "parse",
                                Err("Failed to parse command: line is not valid UTF-8".to_owned()),
                            )
                            .await
                            .is_err()
                        {
                            eprintln!("pir rpc: output writer closed; ending session");
                            break;
                        }
                        continue;
                    }
                    Err(LineReadError::TooLong) => {
                        // An unterminated over-limit line cannot be skipped
                        // safely, so the connection is torn down: report it
                        // like a parse failure (upstream reports parse
                        // failures as responses with command "parse") and end
                        // the session, same as the dead-writer path.
                        eprintln!(
                            "pir rpc: stdin line exceeds the \
                             {DEFAULT_MAX_LINE_LENGTH}-byte limit; ending session"
                        );
                        if out
                            .response(
                                None,
                                "parse",
                                Err(format!(
                                    "Failed to parse command: line exceeds the \
                                     {DEFAULT_MAX_LINE_LENGTH}-byte limit"
                                )),
                            )
                            .await
                            .is_err()
                        {
                            eprintln!("pir rpc: output writer closed; ending session");
                        }
                        break;
                    }
                }
            };
            let line = line.strip_suffix('\r').unwrap_or(line.as_str());
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    // Concurrent dispatch, one task per input line (upstream
                    // `void handleInputLine(line)`, rpc-mode.ts:796-798): a
                    // long-running command — `bash`, `compact`, or an
                    // in-flight prompt — never blocks the read loop, so
                    // `abort`/`abort_bash`/`steer` are processed while it
                    // runs. Every response is correlated by its request id,
                    // and all protocol lines stay serialized through the one
                    // bounded `Out` channel. A dead writer still ends the
                    // session: it is detected by the `writer_alive` watch arm
                    // above (the writer task signals as soon as a write
                    // fails), so dropping the inline error here loses
                    // nothing.
                    //
                    // The task count is capped: a client that pipelines lines
                    // without draining responses would otherwise grow one task
                    // per line without bound. Past the cap the line is
                    // answered with a structured error (and the session keeps
                    // serving), never silently dropped.
                    // `create`/`attach` establish the session every later
                    // command needs. They are short and must be ordered ahead
                    // of a pipelined `prompt`; dispatching them concurrently
                    // let the prompt task run first and fail with "no
                    // attached session" (the client saw a correct response
                    // ordering only by luck). Long-running commands stay on
                    // the concurrent path below so abort/steer still work.
                    let command_type = value.get("type").and_then(Value::as_str);
                    if matches!(command_type, Some("create") | Some("attach")) {
                        if let Err(error) = state.dispatch(value, &out).await {
                            eprintln!("pir rpc: {error}");
                        }
                        continue;
                    }
                    let in_flight = running_commands.fetch_add(1, Ordering::SeqCst);
                    if !command_dispatch_admits(in_flight) {
                        running_commands.fetch_sub(1, Ordering::SeqCst);
                        let id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                        let command = value
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        eprintln!(
                            "pir rpc: rejecting {command}: {in_flight} commands already in flight \
                             (limit {MAX_CONCURRENT_COMMAND_DISPATCHES})"
                        );
                        if let Err(error) = out.try_response(
                            id.as_deref(),
                            command,
                            Err(format!(
                                "too many commands in flight (limit \
                                 {MAX_CONCURRENT_COMMAND_DISPATCHES}); retry after a \
                                 running command settles"
                            )),
                        ) {
                            // The queue is full or the writer is gone. Do not
                            // block the read loop here: a closed writer is
                            // caught by the writer-alive arm on the next
                            // iteration, and a full queue is already applying
                            // the backpressure this rejection exists for.
                            eprintln!("pir rpc: dropping admission rejection: {error}");
                        }
                        continue;
                    }
                    let slot = DispatchSlot(Arc::clone(&running_commands));
                    let state = Arc::clone(&state);
                    let out = out.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        if let Err(error) = state.dispatch(value, &out).await {
                            eprintln!("pir rpc: {error}");
                        }
                    });
                }
                // Upstream reports parse failures as responses with
                // command "parse".
                Err(error) => {
                    if out
                        .response(
                            None,
                            "parse",
                            Err(format!("Failed to parse command: {error}")),
                        )
                        .await
                        .is_err()
                    {
                        eprintln!("pir rpc: output writer closed; ending session");
                        break;
                    }
                }
            }
        }
        // The writer task drains the channel until every sender is gone;
        // `out` holds a clone (and so does the UI poller), so all of them
        // must be gone before awaiting it. Awaiting the aborted poller's
        // join handle guarantees its `Out` clone is dropped first, and
        // awaiting the writer also lets in-flight dispatch tasks flush their
        // responses: their `Out` clones keep the channel open until they
        // finish (stdin EOF does not cut a running command short).
        //
        // A piped batch may end stdin immediately after `create`/`prompt`
        // lines. Those long-running commands are dispatched on their own
        // tasks, so taking the session down here would make a queued prompt
        // run after the teardown and report "no attached session" (A33-F18).
        // Let every already-accepted dispatch task finish before the session
        // is detached. Bounded so a wedged command cannot hold EOF forever.
        let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        while running_commands.load(Ordering::SeqCst) > 0
            && tokio::time::Instant::now() < drain_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Detach and tear down the session FIRST: the session-event bridge's
        // forwarder thread (see `build_and_attach`) holds an `Out` clone that
        // is only released when the attached session — and its event
        // handlers — drop. Awaiting the writer before that would deadlock on
        // the forwarder. The teardown also runs the plugins' `on_shutdown`
        // hooks exactly once (upstream exit-time session teardown).
        let attached = state
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Close the session-event line channel before dropping the state: the
        // session object may stay alive through a detached background task,
        // but its subscriber now holds only a Weak sender.
        state.clear_session_event_sender();
        drop(state);
        if let Some(session) = attached {
            // BOUNDED teardown, mirroring the TUI worker ("a stuck plugin
            // cannot hang the exit", terminal.rs): a plugin `on_shutdown`
            // (MCP stdio teardown, an extension actor parked on a
            // dialog) that never returns must not wedge the process after the
            // client closed stdin. Measured: the two process-level rpc_commands
            // tests that run a prompt timed out here (wait_or_kill: "pir rpc
            // did not exit after stdin closed") while the no-prompt tests
            // exited fine — i.e. a run initializes something the teardown can
            // wait on forever.
            if tokio::time::timeout(std::time::Duration::from_secs(2), session.shutdown())
                .await
                .is_err()
            {
                eprintln!("pir rpc: session shutdown did not finish; exiting anyway");
            }
        }
        ui_poller.abort();
        shutdown_watcher.abort();
        // Writer drain (PIR-BIN-150): the old code waited up to 5 s for the
        // writer channel's senders to drop naturally. A prompt run's `Out`
        // clone (its `task_out`, held on a dedicated run thread) routinely
        // outlives the teardown, so that grace window ran FULL on every
        // post-prompt exit — measured 5.00 s of pure idle wait, while
        // `session.shutdown()` itself took 256 µs. A client closing stdin
        // after one prompt waited 6 s for EOF (pi: 0 s).
        //
        // Instead, queue a Barrier on the SAME channel the writer drains:
        // when it is answered, every response/event queued before teardown
        // has been written. Then stop the writer explicitly. This keeps the
        // flush guarantee (no normal line is lost) without waiting for a
        // sender that is only still alive because its thread is winding down.
        // The barrier answer is bounded so a stalled client cannot wedge the
        // exit; on timeout we stop the writer as the old 5 s path did.
        let (barrier_done, barrier_wait) = tokio::sync::oneshot::channel();
        let barrier_queued = matches!(
            tokio::time::timeout(
                WRITER_DRAIN_FLUSH,
                out.send_wire(OutWire::Barrier(barrier_done)),
            )
            .await,
            Ok(Ok(()))
        );
        if barrier_queued {
            let _ = tokio::time::timeout(WRITER_DRAIN_FLUSH, barrier_wait).await;
        }
        drop(out);
        let _ = ui_poller.await;
        let _ = shutdown_watcher.await;
        let _ = writer_stop_tx.send(true);
        match tokio::time::timeout(WRITER_DRAIN_FLUSH, &mut writer).await {
            // A dead output writer is an ERROR for the host, broken pipe
            // included: upstream's `runRpcMode` rejects when its stdout
            // stream fails, and answering `Ok` would hide a run (or a
            // response) that can no longer reach the client. Only the
            // diagnostic is quiet (the select arm checks `stdout_is_broken`);
            // the failure still propagates.
            Ok(Ok(writer_result)) => writer_result,
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "rpc writer thread exited without reporting its result"
            )),
            Err(_elapsed) => {
                eprintln!("pir rpc: writer did not stop within the drain window; ending session");
                Ok(())
            }
        }
    }
}

/// Build the RPC host's resolved selection: core registry facts + the final
/// extension plan's builtin facts + the loaded runtime's on-disk tools.
/// `Ok(None)` when the request is empty (also skips the enumeration).
///
/// Resolution happens AFTER the extension runtime loaded, exactly like print
/// and the TUI resolve after their registries exist (D10): an on-disk
/// `--tools my_js_tool` must match, and the builtin facts come from the plan
/// the runtime carries into the session's plugin host. The shared resolver
/// emits the compiled-out-tool diagnostics to stderr here, before the
/// JSON-lines protocol starts, so stdout stays a clean protocol channel.
fn resolve_rpc_tool_selection(
    request: &crate::coding_agent::tool_selection::ToolSelectionRequest,
    extension_plan: &[std::path::PathBuf],
    runtime: Option<&crate::extensions::ExtensionHandle>,
) -> crate::Result<Option<crate::coding_agent::ToolSelection>> {
    if !request.requested() {
        return Ok(None);
    }
    let mut core = crate::agent::tool_execution::ToolRegistry::new();
    crate::coding_agent::tools::register_core_tools(&mut core);
    let available = crate::coding_agent::tool_selection::host_available_tools(
        &core,
        crate::coding_agent::tool_selection::extension_plan_available_tools(extension_plan),
        runtime,
    );
    request.resolve(&available).map_err(anyhow::Error::msg)
}

/// CLI overrides the RPC host applies to every session its factory builds.
#[derive(Debug, Clone, Default)]
pub struct RpcOverrides {
    /// `--provider/--model/--thinking/--api-key/--models`.
    pub model: crate::coding_agent::overrides::CliModelOverrides,
    /// `--system-prompt` (already resolved to text).
    pub system_prompt: Option<String>,
    /// `--append-system-prompt` entries (already resolved to text).
    pub append_system_prompt: Vec<String>,
    /// `--name`: applied to each attached session storage.
    pub session_name: Option<String>,
    /// The session-storage directory the CLI resolved
    /// (`--session-dir` / `PI_CODING_AGENT_SESSION_DIR` / settings
    /// `sessionDir` / `PIR_SESSION_DIR`, first non-empty wins). The CLI's
    /// resolution is authoritative: re-reading `Config::from_env()` inside
    /// this host only sees `PIR_SESSION_DIR` and silently ignored the other
    /// three (PIR-BIN-026/038). `None` keeps the embedder behavior (re-read
    /// the environment).
    pub session_dir: Option<String>,
    /// The session plan the CLI resolved (`-c/-r/--session/--session-id/
    /// --fork/--no-session`). The host attaches its session at startup
    /// (upstream `main.ts:950-952`); `None` keeps the library-embedder
    /// behavior of attaching only on `attach`/`create`.
    pub startup_session: Option<crate::coding_agent::session_resolve::SessionPlan>,
    /// `--skill` CLI paths, discovered into every session this host builds.
    pub skill_paths: Vec<std::path::PathBuf>,
    /// `--prompt-template` CLI paths, same contract as [`Self::skill_paths`].
    pub prompt_template_paths: Vec<std::path::PathBuf>,
    /// `--no-skills`: drop settings/default/package skill roots (CLI paths
    /// still load). The session's installed set is also exactly what
    /// `get_commands` advertises, so a disabled resource is never a ghost
    /// command.
    pub no_skills: bool,
    /// `--no-prompt-templates`: the prompt-template twin of
    /// [`Self::no_skills`].
    pub no_prompt_templates: bool,
}

/// Default session factory: drives real providers from pi configuration.
///
/// The extension runtime (when configured) is shared by every session the
/// RPC host attaches; `session_start` is dispatched per session by the
/// [`AgentSession`] facade. `tool_selection` is the host-resolved global
/// selection (`--tools` / `--exclude-tools` / `--no-tools` /
/// `--no-builtin-tools` / settings `defaultTools`); it is cloned per factory
/// invocation because one factory serves every attached session.
fn default_session_factory(
    session: Option<SessionManager>,
    extensions: Option<crate::extensions::ExtensionHandle>,
    tool_selection: Option<crate::coding_agent::ToolSelection>,
    overrides: &RpcOverrides,
    max_turns: usize,
) -> crate::Result<Arc<AgentSession>> {
    // The full model environment so a CLI `--model/--provider` can select any
    // available model (built-in catalog included), like print and the TUI.
    let environment = crate::ai::providers::load_pi_environment(None)?;
    // A resumed/attached branch continues on its recorded model/thinking
    // unless the CLI chose one (PIR-BIN-032; upstream createAgentSession on
    // attach).
    let recorded_selection = session
        .as_ref()
        .map(crate::session_manager::recorded_settings::recorded_session_settings);
    let mut model_overrides = overrides.model.clone();
    if model_overrides.provider.is_none() && model_overrides.model.is_none() {
        if let Some((provider, model)) = recorded_selection
            .as_ref()
            .and_then(|recorded| recorded.model.clone())
        {
            model_overrides.provider = Some(provider);
            model_overrides.model = Some(model);
        }
    }
    if model_overrides.thinking.is_none() {
        model_overrides.thinking = recorded_selection
            .as_ref()
            .and_then(|recorded| recorded.thinking);
    }
    let selection = crate::coding_agent::overrides::resolve_model(
        &model_overrides,
        &environment.models,
        &environment.api_keys,
        &environment.settings,
    )?;
    for diagnostic in &selection.diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    let mut tools = crate::agent::tool_execution::ToolRegistry::new();
    crate::coding_agent::tools::register_core_tools(&mut tools);
    let provider_registry = Arc::new(environment.registry.clone());
    // Remote catalog overlays (upstream model-runtime `withRemoteCatalog`):
    // background ETag revalidation, delayed first hop, PI_OFFLINE-gated.
    // No-runtime spawns degrade to a 0-count inside the install helper.
    crate::ai::providers::install_remote_catalog_overlays(&provider_registry);
    let mut session = session;
    if let (Some(session), Some(name)) = (session.as_mut(), overrides.session_name.as_deref()) {
        session.set_session_name(Some(name))?;
    }
    // A session's prompt context follows the session's own cwd, not the host
    // process's (upstream `options.cwd ?? sessionManager.getCwd()`, sdk.ts:192);
    // no attached manager keeps the process-cwd fallback (`AgentSession`'s
    // `config.cwd` fallback in build.rs).
    let session_cwd = session
        .as_ref()
        .map(|manager| std::path::PathBuf::from(manager.cwd()));
    // PIR-BIN-028: resolve the settings `compaction` block (upstream
    // `SettingsManager.getCompactionSettings`, per-model override included)
    // instead of the built-in defaults — the hard-coded
    // `CompactionConfig::default()` here made every non-print host ignore
    // `settings.compaction`, so a keep-recent window that covered the whole
    // transcript rejected a manual `/compact` with "nothing to compact
    // (session too small)" where upstream compacts.
    let compaction_config = crate::agent_session::settings_compaction_config(
        &environment.settings,
        &crate::agent_session::threshold_model_for(&provider_registry, &selection.model),
    );
    let agent_session = AgentSession::new_arc(crate::agent_session::AgentSessionConfig {
        provider_registry,
        model: selection.model,
        api_key: selection.api_key,
        thinking: selection.thinking,
        tools,
        session,
        compaction: compaction_config,
        // The non-interactive turn cap (`Config::max_turns`, default 1000,
        // `PIR_MAX_TURNS` override): one turn is one model request, not one
        // tool call. The old hard-coded 100 cut off a 100-tool prompt that
        // emits one call per assistant message before its final answer.
        max_turns,
        performance: environment
            .settings
            .performance
            .clone()
            .unwrap_or_default()
            .with_env_profile(),
        system_prompt: None,
        cwd: session_cwd.clone(),
        event_stream: None,
        extensions,
        tool_selection,
        phone_child: None,
    });
    // PIR-BIN-175: keep the host settings so a live model switch re-resolves
    // the per-model compaction override.
    agent_session.set_compaction_settings(environment.settings.clone());
    if !selection.scoped_models.is_empty() {
        agent_session.set_scoped_models(selection.scoped_models);
    }
    // SYSTEM.md / APPEND_SYSTEM.md discovery with print's exact precedence
    // (print.rs:3315-3337): `--system-prompt` wins, then the
    // `PIR_SYSTEM_PROMPT_FILE` env file, then a discovered SYSTEM.md as the
    // preamble override; discovered APPEND_SYSTEM.md entries precede the
    // `--append-system-prompt` entries. Project-level files are trust-gated
    // like every other project-scoped discovery.
    let discovery_cwd = session_cwd.unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    });
    let agent_dir = crate::coding_agent::context::agent_dir();
    let system_prompt_file = std::env::var_os("PIR_SYSTEM_PROMPT_FILE")
        .map(std::path::PathBuf::from)
        .map(std::fs::read_to_string)
        .transpose()?;
    let discovered = crate::config::settings::discover_system_md(
        &discovery_cwd,
        &agent_dir,
        crate::config::trust::resolve_cwd_trust(&discovery_cwd, &agent_dir),
    );
    let preamble_override = overrides
        .system_prompt
        .clone()
        .or(system_prompt_file)
        .or(discovered.0);
    // A CLI append source replaces the discovered APPEND_SYSTEM.md (upstream
    // resource-loader.ts:695-706); discovery only runs when none was supplied
    // (PIR-BIN-065).
    let append: Vec<String> = if overrides.append_system_prompt.is_empty() {
        discovered.1.into_iter().collect()
    } else {
        overrides.append_system_prompt.clone()
    };
    agent_session.apply_prompt_overrides(preamble_override, append);
    // Install the SAME discovered resource set the session exposes to
    // `/skill:` / `/template` expansion. Before this, RPC sessions held an
    // empty set while `get_commands` re-discovered the defaults: a client was
    // offered `/skill:*` and template commands that could never expand, and
    // `--no-skills`/`--no-prompt-templates` did not affect the advertised
    // list. One discovery, one source for both the command list and dispatch.
    let resources = crate::coding_agent::resources::DiscoveredResources::discover(
        &crate::coding_agent::resources::ResourceDiscoveryOptions {
            cwd: &discovery_cwd,
            agent_dir: &agent_dir,
            project_trusted: crate::config::trust::resolve_cwd_trust(&discovery_cwd, &agent_dir),
            cli_skill_paths: &overrides.skill_paths,
            cli_prompt_paths: &overrides.prompt_template_paths,
            no_skills: overrides.no_skills,
            no_prompt_templates: overrides.no_prompt_templates,
        },
    );
    for diagnostic in &resources.diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    agent_session.set_prompt_resources_shared(resources.skills, resources.prompt_templates);
    Ok(agent_session)
}

/// [`run_rpc_with_options`] plus the pre-Q60 no-selection / no-override defaults.
///
/// Library embedders keep calling this; the CLI passes a request and overrides
/// through [`run_rpc_with_options`] directly.
pub async fn run_rpc(extension_paths: &[std::path::PathBuf]) -> crate::Result<()> {
    run_rpc_with_options(
        extension_paths,
        crate::coding_agent::tool_selection::ToolSelectionRequest::default(),
        RpcOverrides::default(),
    )
    .await
}

/// Run the RPC loop with a tool selection and the CLI's model/credential/prompt
/// overrides applied to every session this host builds.
///
/// See [`default_session_factory`] for how the selection is resolved against
/// the final extension plan and the runtime's on-disk tools.
pub async fn run_rpc_with_options(
    extension_paths: &[std::path::PathBuf],
    tool_selection_request: crate::coding_agent::tool_selection::ToolSelectionRequest,
    overrides: RpcOverrides,
) -> crate::Result<()> {
    let config = Config::from_env();
    // The session factory owns the live registry, but extensions load before
    // any session exists. Resolve the catalog once here (the same
    // `load_pi_config` the factory calls) so factories that resolve a model
    // synchronously during load see it. A configuration error is NOT fatal
    // here: the factory reports it per session exactly as before, and the
    // loader simply keeps the empty-catalog behavior.
    let model_catalog = crate::ai::providers::load_pi_config()
        .ok()
        .flatten()
        .map(|configured| crate::agent_session::ModelCatalog::from_registry(&configured.registry));
    let extensions = crate::agent_session::load_extension_runtime_with_catalog(
        extension_paths,
        crate::extensions::ExtensionConfig {
            mode: "rpc".to_string(),
            // Extension UI requests are bridged to the RPC client as
            // `extension_ui_request` protocol lines (upstream rpc-mode.ts).
            // A client that never answers does not wedge the run: the
            // pending dialog resolves `null` after the runtime's dialog TTL.
            has_ui: true,
            ..Default::default()
        },
        model_catalog.as_ref(),
    )
    .await;
    let tool_selection = resolve_rpc_tool_selection(
        &tool_selection_request,
        extension_paths,
        extensions.as_ref(),
    )?;
    let overrides = Arc::new(overrides);
    let startup_session = overrides.startup_session.clone();
    // Resolved once at host startup: every session this factory builds gets
    // the same non-interactive turn cap.
    let max_turns = config.max_turns;
    // The CLI's resolved session directory wins; the env re-read is only the
    // embedder fallback (PIR-BIN-026/038).
    let session_dir = overrides
        .session_dir
        .clone()
        .unwrap_or_else(|| config.session_dir.clone());
    let factory: SessionFactory = Arc::new(move |session| {
        default_session_factory(
            session,
            extensions.clone(),
            tool_selection.clone(),
            overrides.as_ref(),
            max_turns,
        )
    });
    let mut server = RpcServer::new(PathBuf::from(session_dir), factory).exit_process_when_done();
    if let Some(plan) = startup_session {
        server = server.with_startup_session(plan);
    }
    match server.serve(tokio::io::stdin(), tokio::io::stdout()).await {
        // `RpcServer::serve` reports a dead output writer as the error it is;
        // at the PROCESS boundary a closed stdout pipe (`pir rpc | head`) is
        // the conventional consumer-went-away exit 0, exactly like the print
        // hosts (`output::exit_stdout_error`). The API result stays an error
        // for embedders that need to observe it.
        Err(error) if crate::coding_agent::output::is_broken_pipe_error(&error) => Ok(()),
        result => result,
    }
}

/// Parse a queue-drain mode from the wire (`"all"` / `"one-at-a-time"`,
/// upstream kebab-case spelling). A missing or invalid `mode` is a command
/// error.
fn parse_queue_mode<M: serde::de::DeserializeOwned>(value: &Value) -> Result<M, String> {
    let mode = value
        .get("mode")
        .ok_or("the command requires a 'mode' field")?;
    serde_json::from_value(mode.clone()).map_err(|error| format!("invalid 'mode' value: {error}"))
}
