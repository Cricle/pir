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
// get_commands sourceInfo (upstream `SourceInfo` / `getDefaultSourceInfoForPath`)
// ---------------------------------------------------------------------------

/// `SourceInfo` wire object: `path` always, the provenance fields only when
/// known (see `SourceInfo`'s serde attributes).
fn source_info_value(info: &crate::extensions::SourceInfo) -> Value {
    serde_json::to_value(info).unwrap_or(Value::Null)
}

mod extension_ui;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use extension_ui::*;
mod output;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use output::*;
mod state;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use state::*;
mod public;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use public::*;
