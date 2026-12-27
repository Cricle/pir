//! Persistent pooled shell process for the **bash** tool.
//!
//! Upstream (packages/coding-agent/src/core/tools/bash.ts) spawns a FRESH
//! shell for every tool call (`spawn(..., { cwd })`): on Windows that costs
//! ~300 ms of git-bash/cygwin process creation per bash call. This module
//! keeps ONE long-lived bash member (MSYS bash or the embedded brush) alive
//! and runs every command inside it, reducing the per-call cost to a pipe
//! round-trip.
//!
//! **The PowerShell member is gone from the product.** It delivered the
//! command script on the member's stdin together with a per-invocation
//! completion nonce; pwsh 7 parses `-Command -` lazily, so a command could
//! reach the not-yet-consumed tail of that channel through
//! `[Console]::OpenStandardInput()` — which bypasses `Console.In` (and thus
//! the `[Console]::SetIn([TextReader]::Null)` guard), and Windows PowerShell
//! 5.1 exposed `Console.In` itself without the guard — lift the nonce and
//! print a byte-identical sentinel: forged rc, early completion, the real
//! command still running (CL3-1, CL11). The nonce is unguessable only while
//! it stays off every channel the command can read, and the member's stdin is
//! exactly such a channel. The PowerShell tool now always takes its per-call
//! one-shot spawn (`pwsh -Command <script>`, stdin null, completion = process
//! exit), which carries no secret at all. The PowerShell protocol arms
//! (handshake, script composition, member slot) were DELETED with it so no
//! future caller can re-enable that path by flipping a flag. The trade is one
//! process spawn (400-1500 ms of .NET startup) per PowerShell call.
//!
//! Pooled-bash semantics mapping (each property verified against bash.ts):
//!
//! - **Fresh-shell equivalence**: upstream never persists state across calls
//!   (every spawn starts in `ctx?.cwd || cwd`; the session manager has no cwd
//!   setter, so `cd` side effects do NOT survive a call). The pool reproduces
//!   this per command: bash runs the command in a subshell that first `cd`s
//!   to the call's working directory. The subshell boundary structurally
//!   blocks every cross-call leak (exports, functions, `set -e`, umask).
//! - **PI_\* session env**: upstream injects/clears PI_PROVIDER, PI_MODEL,
//!   PI_REASONING_LEVEL (and session id/file) at every spawn. The pool
//!   replays exactly that clear+set at the top of every command script, so
//!   the values visible to a command always match the per-call spawn — even
//!   when the session model changes mid-session (no stale member env).
//! - **Exit code**: the subshell's `$?` flows through the sentinel (bash
//!   itself reports signal deaths as 128+signal, matching the per-call
//!   mapping).
//! - **Timeout/abort**: the whole member process tree is killed (the
//!   per-call `ProcessTreeKill` Job Object / process-group precedent); the
//!   run returns the timeout/abort result and the next call respawns a fresh
//!   member, so a poisoned command never survives into the pool.
//! - **Fallback**: member spawn failure or sentinel-protocol loss (member
//!   died / stdin broken) falls back to the per-call spawn path with a typed
//!   warn — the pre-pool behavior is the floor, never worse.
//! - **Per-invocation output attribution**: every command writes its output
//!   into a fresh per-invocation file ([`OutputChannel`]) inside a private
//!   per-process directory; the member's stdout carries only the sentinel. A
//!   background writer left behind by call N therefore keeps writing into
//!   call N's file — which is unlinked when the call ends — and can never
//!   appear in call N+1's capture. This reproduces the per-call path's
//!   ownership boundary (each call owns its pipes and closes them when it
//!   finishes) inside the shared member. The private directory also stops a
//!   same-user process from *enumerating* live channel files, which closed
//!   the cross-call output-spoofing hole CL16 proved. The directory is never
//!   adopted on trust: a path that already exists (a pre-created directory, a
//!   junction, a leftover after the last drop) is validated — real directory,
//!   current-user owner, expected protected DACL / mode — and rejected with a
//!   fallback when it does not match, and the same check runs before every
//!   drain so a directory subverted mid-call ends the call rather than
//!   feeding spoofed bytes into the capture. See the [`OutputChannel`] and
//!   [`channel_directory`] docs.
//! - **Streaming**: the output channel is drained into the per-command
//!   [`ShellCapture`] rolling buffer on the same cadence as the per-call
//!   path's pipe readers, and the sentinel itself never reaches the capture,
//!   so the throttled `update_snapshot` stream is shape-identical.
//!
//! One member per shell kind, mutex-serialized: within a session the bash
//! tool is `ToolExecutionMode::Sequential` (no parallel bash upstream either
//! in pir), and cross-session concurrent calls queue on the member instead
//! of getting a second process — the "simple and correct" choice.
//!
//! ## Residual risk of the channel directory (documented, not fixed here)
//!
//! The private directory closes *enumeration*, not same-user authority. The
//! owner of the directory is this process's user — a background writer left by
//! a pooled command runs with the same token — so an **adaptive** same-uid
//! process that knows (or guesses) the path can rewrite its own DACL
//! (`icacls <dir> /remove:d Everyone`, verified on this host) or `chmod` it,
//! then append to the live channel file. Validation makes that a *detected*
//! attack — the call fails closed as a terminal loss once the directory stops
//! matching — but it can only detect it, not prevent the first write, and a
//! path-based check has an unavoidable TOCTOU window between validation and
//! the file open. Preventing output spoofing by an adaptive same-user process
//! therefore needs OS-level separation (a different user/integrity boundary)
//! or a handle-based channel outside the same-user namespace (e.g. an
//! inherited pipe/anonymous handle the command can hold but cannot open by
//! name). **The product chooses the non-adaptive threat model:** an attacker
//! from an earlier call can no longer find a channel, and any tampering it
//! attempts on the directory is rejected when it happens; an attacker that
//! deliberately lifts its own access control and races this process is out of
//! scope and can still spoof output.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use super::bash::{
    shell_heartbeat_payload, ShellCapture, SHELL_HEARTBEAT_INTERVAL, UPDATE_THROTTLE_MS,
};
use crate::agent::tool_execution::{ToolSessionEnv, ToolUpdateFn};
use crate::process_probe::process_is_alive;
use pir_ai_types::AbortSignal;

// This module is the crate-visible home of the shell-spawn seam: the tool's
// per-call arm and the out-of-loop bash (`agent_session/bash.rs`) reuse the
// same spawn target and tree-kill handle from here instead of duplicating the
// Git-for-Windows shim detection (which `bash.rs` owns). The re-export stays
// `pub(crate)`: the underlying items live in the private `bash` module.
pub(crate) use super::bash::{
    apply_tree_kill_spawn_attributes, shell_spawn_target, ProcessTreeKill,
};

/// Bound on acquiring a pooled member for one command, including a spawn
/// another call triggered. The member is mutex-serialized, so a
/// long-running command must not make the next call wait invisibly; on expiry
/// the caller falls back to a fresh per-call shell.
const MEMBER_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Sentinel framing byte (ASCII record separator, byte-verified through the
/// bash/brush console output on Windows and Unix).
const SENTINEL_RS: u8 = 0x1e;

/// Per-invocation sentinel nonce length (uuid v4 simple form = 32 hex chars).
///
/// The nonce is regenerated for EVERY command, never derived from the member:
/// a command that learns one invocation's nonce (shell variables, `ps`, a
/// leaked script) cannot forge completion of any other invocation, and cannot
/// replay the sentinel from a previous run.
///
/// This is deliberately stronger than the per-process token the security
/// review proposed (PLAN §6b item 5): a per-process secret still has to reach
/// the member through the same script or its environment — both observable to
/// the command — and stays valid for every later call once leaked. Rotating
/// per invocation gives the parser an unguessable token on every call while a
/// leaked value dies with the call that delivered it.
const TOKEN_LEN: usize = 32;

/// Upper bound of the sentinel on the wire: RS + up to 10 rc digits + ':' +
/// nonce + RS.
const SENTINEL_MAX_LEN: usize = 1 + 10 + 1 + TOKEN_LEN + 1 + 2;

/// How long held-back tail bytes may sit before the stale flush releases
/// everything that cannot start a sentinel (sub-46-byte outputs otherwise
/// never stream mid-run).
const STALE_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Fixed spawn arguments for a pooled member: the bash member reads command
/// scripts on stdin bare.
pub fn member_args(protocol: ShellProtocol) -> &'static [&'static str] {
    match protocol {
        ShellProtocol::Bash => &[],
    }
}

/// Spawn arguments for the member actually started with `program`. The
/// embedded shell (`pir __brush`) is a plain program whose only argument is
/// the hidden subcommand; it reads the pool's command scripts from stdin
/// exactly like bash. Every other program keeps [`member_args`]' shape.
fn member_args_for(embedded: bool) -> &'static [&'static str] {
    if embedded {
        &["__brush"]
    } else {
        member_args(ShellProtocol::Bash)
    }
}

/// Which shell kind a pooled member runs.
///
/// Single-variant on purpose: the pooled PowerShell member was removed from
/// the product (stdin-borne sentinel nonce; see the module docs), so there is
/// no way to spell it here. Its protocol arms were deleted rather than
/// feature-gated — a future caller cannot re-enable the vulnerable path
/// without writing a new protocol from scratch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellProtocol {
    Bash,
}

mod script;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use script::*;
mod channel;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use channel::*;
mod output;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use output::*;
mod sentinel;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use sentinel::*;
mod pool;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use pool::*;
