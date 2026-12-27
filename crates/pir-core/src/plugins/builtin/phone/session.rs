//! pi-phone native port: parent-session mirror plus the parallel RPC session pool.
//!
//! This file is deliberately self-contained: the HTTP/WS server lane holds a
//! [`SessionBridge`], feeds it host events, and forwards phone JSON lines into
//! it. Nothing here binds a port, spawns a thread besides the Tokio tasks the
//! caller already runs, or knows about `server.rs`/`assets.rs`.
//!
//! # Bridge interface (what the server lane uses)
//!
//! ```no_run
//! use std::sync::Arc;
//! use pir_core::plugins::builtin::phone::session::{
//!     BridgeConfig, HostCommands, SessionBridge,
//! };
//! # struct Host;
//! # impl HostCommands for Host {
//! #     fn dispatch(
//! #         &self,
//! #         _command: pir_core::plugins::builtin::phone::session::ForwardedCommand,
//! #     ) -> pir_core::plugins::builtin::phone::session::HostFuture {
//! #         Box::pin(async {
//! #             Ok(pir_core::plugins::builtin::phone::session::HostReply::default())
//! #         })
//! #     }
//! # }
//! # async fn example() {
//! let host: Arc<dyn HostCommands> = Arc::new(Host);
//! let (bridge, host_events) = SessionBridge::start(BridgeConfig::default(), host);
//!
//! let Ok(mut client) = bridge.subscribe() else { panic!("no client slot") };
//! // Server task: forward each JSON line to the WebSocket verbatim.
//! if let Some(line) = client.recv().await {
//!     let _ = line;
//! }
//! // Server task: hand every inbound WebSocket text frame to the bridge.
//! bridge.handle_client_line(client.id(), r#"{ "kind": "rpc", "command": { "type": "abort" } }"#).await;
//! // Host task: every mapped host event goes through this bounded channel.
//! host_events.send(serde_json::json!({ "type": "agent_start" })).await.unwrap();
//! # }
//! ```
//!
//! * [`SessionBridge::start`] creates the inbound channel and spawns the
//!   fan-out task. It must run inside a Tokio runtime. Use
//!   [`SessionBridge::new`] + `tokio::spawn(bridge.clone().run())` when the
//!   caller wants to own the task.
//! * [`SessionBridge::subscribe`] returns a bounded per-client queue. A client
//!   that cannot keep up is removed and marked
//!   [`CloseReason::SlowConsumer`] instead of growing memory without bound.
//! * [`SessionBridge::handle_client_line`] parses the phone envelope and awaits
//!   [`HostCommands::dispatch`]. The reply goes only to the originating client;
//!   envelopes returned in [`HostReply::broadcast`] go to every client.
//! * The host feeds [`serde_json::Value`] events into the sender returned by
//!   `start`. Already-shaped `{ "channel": ... }` envelopes pass through;
//!   typed events are mapped by the table below.
//!
//! # Host event -> phone wire mapping
//!
//! Derived from `pi-phone/src/session-pool/parent-session-worker.ts`,
//! `session-worker.ts` and the client's `public/app/handlers.js`. The host is
//! authoritative for session state; the bridge is transport plus shape
//! normalization only.
//!
//! | Host event (`type`) | Phone envelope |
//! |---|---|
//! | `snapshot` | `{"channel":"snapshot","sessionWorkerId":...,"state":...,"messages":[last 60],"commands":[...],"liveAssistantMessage":...,"liveTools":[...],"historyTruncated":true,"totalMessageCount":N}` (`commands` is per-client deduped: unchanged since the last snapshot for that client is omitted, which the client treats as "keep mine"; an explicit empty array clears it) |
//! | `earlier-messages` | `{"channel":"snapshot","event":"earlier-messages","messages":[<=200],...}` (`startIndex` adjusted if clamped) |
//! | `status` | `{"channel":"server","event":"status","data":{...}}` |
//! | `catalog` / `sessions` | `{"channel":"sessions","event":"catalog","data":{...}}` |
//! | `agent_start`, `agent_end` | `{"channel":"rpc","payload":{"type":"agent_start"|"agent_end"}}` |
//! | `message_start` / `message_end` | rpc payload, message passed through |
//! | `message_update` | rpc payload slimmed to `message:{role,timestamp}` + `assistantMessageEvent` (same as the parent worker; deltas carry the content) |
//! | `tool_execution_start` | rpc payload passed through |
//! | `tool_execution_update` / `tool_execution_end` | rpc payload with every text part in `result.content` / `partialResult.content` capped at 32 KiB characters (JS `trimToolContent`) |
//! | `extension_ui_request`, `queue_update`, `compaction_start`, `compaction_end`, `auto_retry_start`, `auto_retry_end`, `response` | rpc payload passed through |
//! | `stderr` | `{"channel":"server","event":"stderr","data":{"text":...}}` |
//! | `reloading` | `{"channel":"server","event":"reloading","data":{"message":...}}` |
//! | `agent-exit` / `agent_exit` | `{"channel":"server","event":"agent-exit","data":{"code","signal","message"}}` |
//! | `session-spawned` / `session_spawned` | `{"channel":"server","event":"session-spawned","data":{"message":...}}` |
//! | `client-error`, `snapshot-error`, `startup-error`, `parse-error` | `{"channel":"server","event":<same>,"data":{"message"|"line","error"}}` |
//! | an object that already has `channel` | passed through as-is (`snapshot` still windowed, `earlier-messages` still clamped) |
//! | anything else | ignored (counted in [`BridgeStats::ignored_events`]) |
//!
//! The pool's [`SessionEvent`] values are already `channel`-shaped; forward
//! `event.event` into the bridge's host sender (see [`SessionEvent::into_value`]).
//!
//! # Phone command -> host seam
//!
//! `parse_client_message` accepts the client's `{kind:"rpc"|"local-command"|
//! "refresh"|...}` envelopes and returns a [`PhoneCommand`]. The command enum
//! covers everything in scope; unmodelled pi RPC commands are preserved as
//! [`PhoneCommand::Raw`] so the host can decide (the JS child forwards
//! arbitrary RPC, the JS parent mirrors a fixed set).
//!
//! | Phone input | `PhoneCommand` | Host must supply |
//! |---|---|---|
//! | `{"kind":"rpc","command":{"type":"prompt",...}}` | `Prompt` | `sendUserMessage(content, {deliverAs})`; mirror the optimistic user bubble |
//! | `abort` | `Abort` | `ctx.abort()` |
//! | `set_model` | `SetModel` | model registry lookup + `setModel`; report missing keys/models |
//! | `set_thinking_level` | `SetThinkingLevel` | `setThinkingLevel` |
//! | `compact` | `Compact` | manual compaction, emit `compaction_start`/`compaction_end` |
//! | `{"kind":"local-command","command":"reload"}` or rpc `reload` | `Reload` | command-context reload |
//! | `get_session_stats` | `GetSessionStats` | compute the `computeStats` payload |
//! | `phone_get_tree` | `PhoneGetTree` | session tree (`currentLeafId`, `currentPathIds`, flattened nodes) |
//! | `fork` | `Fork` | `commandCtx.fork(entryId)` |
//! | `phone_list_sessions` | `PhoneListSessions` | fast first-line session scan under the project session dir |
//! | `new_session`, `switch_session`, `set_session_name`, `get_state`, `get_messages`, `get_commands`, `get_available_models`, `phone_cancel_pending_message`, `phone_open_branch_path`, `path_suggestions`, `slash-command`, `extension_ui_response` | `Raw` | verbatim pi RPC / server-local handling |
//! | `{"kind":"refresh"}`, `load-earlier-messages`, `session-select`, `session-spawn`, `session-parent-new` | lifecycle variants | pool selection/spawn, snapshot refresh |
//!
//! # Parent mirror semantics
//!
//! The first phone client mirrors the live CLI session. The host owns that
//! session and must supply, through `HostCommands` and the event feed:
//!
//! * a `snapshot` after every state change, with `state` containing at least
//!   `model{id,name,provider,contextWindow}`, `thinkingLevel`, `isStreaming`,
//!   `isCompacting`, `sessionFile`, `sessionId`, `sessionName`, `messageCount`,
//!   `pendingMessageCount`, `contextUsage`, `usageTotals`, and the session
//!   messages in pi's wire shape;
//! * `agent_start` / `agent_end` / `message_*` / `tool_execution_*` /
//!   `extension_ui_request` / `queue_update` / `compaction_*` events as they
//!   happen (live content travels over the rpc channel, the snapshot is the
//!   resync point);
//! * prompt submission with the same `deliverAs` (`steer`/`followUp`)
//!   semantics and pending-queue mirroring the JS parent worker documents;
//! * status and catalog frames (`status`, `catalog`) whenever the pool or
//!   ownership state changes. The bridge does not guess them.
//!
//! The parent session id used by the JS pool is `parent-session`; parallel
//! sessions are `active-session-N`. The bridge passes `sessionWorkerId`
//! through, so the server lane can filter frames per client if it wants
//! (the first slice broadcasts to every subscriber).
//!
//! # Parallel session pool
//!
//! [`SessionPool::new`] returns the pool plus a bounded [`SessionEvent`]
//! receiver. [`SessionPool::spawn`] runs the current executable with
//! `--mode rpc` (never a shell), `PI_PHONE_CHILD=1`, and stdio pipes; a
//! `--session <file>` pair is appended when known. Each child speaks one JSON
//! object per line on stdout, matching `session-worker.ts`:
//!
//! * requests carry `id: "srv-N"` and are correlated through a
//!   `oneshot` map with a timeout (default 30 s);
//! * client-forwarded commands use `id: "cli-N"` when the client did not
//!   supply one;
//! * responses cache `get_state` / `get_messages` / `get_commands`;
//! * live events update the cached transcript/live tools before being
//!   forwarded as `{"channel":"rpc","sessionWorkerId":"<id>","payload":...}`;
//! * stderr becomes a `server/stderr` event; parse failures become
//!   `server/parse-error` with the line truncated to 200 characters;
//! * an unexpected exit emits `server/agent-exit` and restarts with
//!   exponential backoff while `auto_restart` is on, up to
//!   [`PoolConfig::max_restarts`] consecutive attempts (default 3). After that
//!   the session emits a final `agent-exit` and stays down. Disposing,
//!   stopping or a stop during the backoff cancels the restart.
//! * a supervisor that will not restart removes its own catalog row and
//!   releases the pool slot, so dead sessions never consume
//!   `max_sessions`; every error path (spawn, write, exit, stop, drop)
//!   releases exactly one slot.
//!
//! Limits kept from the JS reference: 60-message snapshot window, 200-message
//! earlier page, 32 KiB tool text cap, 1500 ms restart delay, 2000 ms kill
//! grace. The JS pool has **no child-count cap**; to keep the bridge bounded
//! this port adds `max_sessions` (default 16) and reports
//! [`PoolError::TooManySessions`] honestly. Line, cache, and queue sizes are
//! bounded here too (the JS accumulates `stdoutBuffer` without a limit). The
//! bridge additionally bounds queued *bytes* per client (4 MiB) and across the
//! bridge (16 MiB), coalescing streaming updates under pressure so terminal
//! events still arrive.
//!
//! # Not covered by this slice
//!
//! * WebSocket upgrade/auth/framing, HTTP routes, static assets, Tailscale and
//!   session ownership live in other lanes.
//! * Image extraction to `/api/image` and assistant-metadata slimming are the
//!   server runtime's `compactMessages`; this file only ports the 32 KiB tool
//!   trim (and snapshot windowing).
//! * `phone_cancel_pending_message` re-queueing through `clear_queue` is left
//!   to the host adapter.
//! * Process-tree cleanup uses `taskkill /T /F` on Windows (no shell, run via
//!   `spawn_blocking` so it never blocks a Tokio worker) and
//!   `kill(-pgid, SIGKILL)` on Unix (the child is a process-group leader), so
//!   tool descendants are swept too. `stop`/`shutdown` await and reap the
//!   supervisor; if a child somehow survives the kill grace, the supervisor
//!   is aborted, `kill_on_drop` fires, and an `agent-exit` reports the
//!   escalation. `Drop` kills the tree synchronously and signals the
//!   supervisor.
//! * The real `pir --mode rpc` child is not exercised by the tests; a mock
//!   child (the test binary re-entered in child mode) covers framing,
//!   request/response correlation, exit handling, limits and kill-on-stop.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Notify};

/// Trailing messages carried by a live snapshot (JS `SNAPSHOT_MESSAGE_WINDOW`).
pub const SNAPSHOT_MESSAGE_WINDOW: usize = 60;
/// Largest page `load-earlier-messages` may return (JS clamps at 200).
pub const EARLIER_MESSAGE_PAGE_MAX: usize = 200;
/// Per-text-part cap for live tool envelopes (JS `TOOL_ENVELOPE_CHAR_CAP`).
pub const TOOL_TEXT_CAP_CHARS: usize = 32 * 1024;
/// Delay before an unexpectedly exited child is restarted (JS: 1500 ms).
pub const CHILD_RESTART_DELAY_MS: u64 = 1_500;
/// How long a stop waits for the child to die (JS: SIGKILL after 2000 ms).
pub const CHILD_KILL_GRACE_MS: u64 = 2_000;
/// Default request timeout (JS `request` default: 30000 ms).
pub const REQUEST_TIMEOUT_MS: u64 = 30_000;
/// Per-client queued-byte budget (lines are otherwise bounded only by count,
/// and one snapshot line can be multi-megabyte).
pub const DEFAULT_CLIENT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// Per-bridge queued-byte budget across every subscriber.
pub const DEFAULT_TOTAL_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Host commands one bridge may run detached at once (see
/// [`BridgeConfig::max_inflight_commands`]).
pub const DEFAULT_MAX_INFLIGHT_COMMANDS: usize = 32;
/// Auto-restart budget after unexpected child exits.
pub const DEFAULT_MAX_RESTARTS: u32 = 3;
/// Directory entries returned by one `phone_browse_dirs` call.
pub const BROWSE_DIRS_LIMIT: usize = 500;

/// Largest file a phone `phone_read_file` serves, in bytes.
pub const READ_FILE_MAX_BYTES: usize = 512 * 1024;
/// Default/maximum line window of one phone read, in lines.
pub const READ_FILE_DEFAULT_LINES: usize = 400;
pub const READ_FILE_MAX_LINES: usize = 2000;
/// Largest number of directory entries one `phone_list_dir` returns.
pub const LIST_DIR_LIMIT: usize = 500;

/// Read one file under `cwd` for the phone viewer, bounded in lines and bytes.
///
/// The path is confined to `cwd` the way every file tool is: a relative path
/// joins the workspace; an absolute path must live inside it; `..` climbing
/// out is refused. Returns `{path, content, truncated, totalLines}` or an
/// `error` string. Binary files are reported rather than rendered as garbage.
pub fn phone_read_file_json(
    cwd: &Path,
    requested: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Value {
    let error_value = |message: String| json!({ "error": message });
    let requested = requested.trim();
    if requested.is_empty() {
        return error_value("phone_read_file requires a 'path' field".to_owned());
    }
    let candidate = Path::new(requested);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let resolved = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
    if !resolved.starts_with(&root) {
        return error_value(format!(
            "path is outside the session workspace: {requested}"
        ));
    }
    let metadata = match std::fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(error) => return error_value(format!("cannot read {}: {error}", resolved.display())),
    };
    if metadata.is_dir() {
        return error_value(format!(
            "{} is a directory; use phone_list_dir",
            resolved.display()
        ));
    }
    let bytes = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(error) => return error_value(format!("cannot read {}: {error}", resolved.display())),
    };
    if bytes.contains(&0) {
        return error_value(format!(
            "{} looks like a binary file ({} bytes)",
            resolved.display(),
            bytes.len()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let offset = offset.unwrap_or(1).max(1);
    let limit = limit
        .unwrap_or(READ_FILE_DEFAULT_LINES)
        .clamp(1, READ_FILE_MAX_LINES);
    let start = (offset - 1).min(total_lines);
    let end = (start + limit).min(total_lines);
    let mut content = all_lines[start..end].join(
        "
",
    );
    let mut truncated = end < total_lines;
    if content.len() > READ_FILE_MAX_BYTES {
        content = content.chars().take(READ_FILE_MAX_BYTES).collect();
        truncated = true;
    }
    json!({
        "path": display_browse_path(&resolved),
        "content": content,
        "truncated": truncated,
        "totalLines": total_lines,
        "startLine": start + 1,
        "endLine": end,
    })
}

/// List entries of one directory under `cwd` for the phone viewer: files and
/// sub-directories, sorted (directories first), bounded by [`LIST_DIR_LIMIT`].
pub fn phone_list_dir_json(cwd: &Path, requested: &str) -> Value {
    let error_value = |message: String| json!({ "error": message });
    let requested = requested.trim();
    let candidate = if requested.is_empty() {
        cwd.to_path_buf()
    } else if Path::new(requested).is_absolute() {
        Path::new(requested).to_path_buf()
    } else {
        cwd.join(requested)
    };
    let root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let resolved = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
    if !resolved.starts_with(&root) {
        return error_value(format!(
            "path is outside the session workspace: {requested}"
        ));
    }
    let mut entries: Vec<Value> = Vec::new();
    match std::fs::read_dir(&resolved) {
        Ok(read_dir) => {
            for entry in read_dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "." || name == ".." {
                    continue;
                }
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                let size = entry.metadata().map(|meta| meta.len()).ok();
                entries.push(json!({
                    "name": name,
                    "isDirectory": is_dir,
                    "size": size,
                }));
                if entries.len() >= LIST_DIR_LIMIT {
                    break;
                }
            }
        }
        Err(error) => return error_value(format!("cannot list {}: {error}", resolved.display())),
    }
    entries.sort_by(|left, right| {
        let left_dir = left["isDirectory"].as_bool().unwrap_or(false);
        let right_dir = right["isDirectory"].as_bool().unwrap_or(false);
        right_dir.cmp(&left_dir).then_with(|| {
            left["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&right["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    json!({
        "path": display_browse_path(&resolved),
        "entries": entries,
        "truncated": entries.len() >= LIST_DIR_LIMIT,
    })
}

/// Canonicalize `path` and confine it to one of `roots` (already canonical).
///
/// Resolution happens before the comparison, so absolute paths, `..`
/// components, and symlinks/junctions cannot escape a root. A path that does
/// not exist is refused (it cannot be proven to be inside).
pub fn resolve_within_roots(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    roots
        .iter()
        .any(|root| resolved.starts_with(root))
        .then_some(resolved)
}

/// [`browse_dirs_json`] confined to `roots`.
///
/// The folder picker navigates by following `parent` and child rows, so both
/// are filtered here: a parent outside every root is dropped (the picker
/// stops at the workspace boundary) and child rows are re-checked after
/// canonicalization so a symlinked directory cannot lead outside.
pub fn browse_dirs_confined_json(roots: &[PathBuf], path: &Path) -> Value {
    let Some(resolved) = resolve_within_roots(path, roots) else {
        return json!({
            "path": display_browse_path(path),
            "parent": Value::Null,
            "dirs": [],
            "error": "path is outside the allowed workspaces",
        });
    };
    let mut value = browse_dirs_json(&resolved);
    let parent_allowed = value
        .get("parent")
        .and_then(Value::as_str)
        .is_some_and(|parent| resolve_within_roots(Path::new(parent), roots).is_some());
    if !parent_allowed {
        value["parent"] = Value::Null;
    }
    if let Some(dirs) = value.get_mut("dirs").and_then(Value::as_array_mut) {
        dirs.retain(|dir| {
            dir.get("path")
                .and_then(Value::as_str)
                .is_some_and(|path| resolve_within_roots(Path::new(path), roots).is_some())
        });
    }
    value
}

/// List the sub-directories of `path` for the phone folder picker.
///
/// The response is intentionally forgiving: an unreadable directory still
/// returns its path/parent with `error` set, so the picker can show a message
/// instead of failing the whole command.
pub fn browse_dirs_json(path: &Path) -> Value {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let display = display_browse_path(&resolved);
    let parent = resolved.parent().map(display_browse_path);
    let mut dirs: Vec<Value> = Vec::new();
    let mut error: Option<String> = None;
    match std::fs::read_dir(&resolved) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                if !is_dir {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let child = resolved.join(&name);
                dirs.push(json!({
                    "name": name,
                    "path": display_browse_path(&child),
                }));
                if dirs.len() >= BROWSE_DIRS_LIMIT {
                    break;
                }
            }
        }
        Err(io_error) => error = Some(io_error.to_string()),
    }
    dirs.sort_by(|left, right| {
        let left_name = left["name"].as_str().unwrap_or("").to_lowercase();
        let right_name = right["name"].as_str().unwrap_or("").to_lowercase();
        left_name.cmp(&right_name)
    });
    json!({
        "path": display,
        "parent": parent,
        "dirs": dirs,
        "error": error,
    })
}

fn display_browse_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

mod host_commands;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use host_commands::*;
mod bridge;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use bridge::*;
mod event_mapping;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use event_mapping::*;
mod pool;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use pool::*;
