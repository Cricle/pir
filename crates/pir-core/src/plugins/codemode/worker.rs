//! Worker-**process** isolation for the `codemode` sandbox — pir's mirror of
//! upstream `packages/codemode/src/runtime/{host,worker,protocol}.ts`.
//!
//! Upstream runs the QuickJS-WASM sandbox in a dedicated worker **process**
//! (`host.ts` spawns it, `worker.ts` runs the VM) and talks to it over a
//! typed message channel: worker→host `call`/`output`/`done`/`crash`, and
//! host→worker `result`. pir's in-process thread sandbox (the fallback below)
//! predates this; this module adds the process mode:
//!
//! - The parent spawns `<current_exe> __codemode-worker` (a hidden subcommand
//!   intercepted in `main.rs` before clap parsing, so it never appears in
//!   `--help`) and drives a **versioned JSON-lines protocol** over stdio.
//! - The child only runs JS. Tool calls cross back to the parent as `call`
//!   frames; the parent executes them through the same nested-call executor
//!   as the thread sandbox and replies with `result` frames (upstream's
//!   worker↔host protocol shape). `output` frames stream text/console items
//!   live; `done`/`crash` end the script.
//! - The parent keeps ALL the budget semantics: the output buffer and its
//!   caps live parent-side (identical [`super::OutputBuffer`] accounting),
//!   the deadline is enforced both by the child's QuickJS interrupt handler
//!   and by a parent-side kill (`Timeout`), and abort is delivered as an
//!   `abort` frame that the child's interrupt handler honors — with a
//!   grace-period kill if the worker does not stop.
//! - ONE frame-size definition for the whole protocol: a frame line's
//!   serialized byte count (escaping and the trailing newline included),
//!   capped by [`super::frame_line_cap`]. The output budget
//!   ([`super::MAX_OUTPUT_CHARS`]) is measured in the same escaped bytes, so
//!   a payload the sandbox accounting admits always fits one frame; every
//!   writer checks the definition BEFORE writing (an over-cap tool result /
//!   call frame becomes an explicit host-side error reply, an over-cap init
//!   frame falls back to the thread sandbox, an over-cap final frame is
//!   replaced by a small explicit limit error) and every reader refuses an
//!   over-cap line instead of buffering unboundedly.
//! - **Global live-worker admission**: at most
//!   [`max_concurrent_live_workers`] worker **processes** execute at once in
//!   the whole process (upstream `MAX_CONCURRENT_CODEMODE_WORKERS`, default 2,
//!   overridable per call with `PI_CODEMODE_MAX_WORKERS`). A
//!   run waits for a slot ([`acquire_live_worker_slot`]) right before the
//!   child is spawned and holds the owned permit until the child is reaped
//!   and its in-flight tool tasks settle, so normal exit, error, abort, panic
//!   and future cancellation all release it. Upstream throws at the cap;
//!   queueing is pir's deliberate port (a script is not failed because two
//!   other workers are live). The in-process thread sandbox — the documented
//!   fallback when the worker process is unavailable — is deliberately NOT
//!   admission-gated: its fallback decision and engine semantics are
//!   unchanged.
//!
//! ## Fallback semantics
//!
//! [`run_in_worker_process`] returns `None` (= fall back to the in-process
//! thread sandbox) only while NO script side effects can have happened:
//! spawn failure, init-frame write failure (including an over-cap init
//! frame), or a failed/bounded handshake (no `ready` frame, wrong protocol
//! version, or the exe does not implement the hidden subcommand — e.g. a
//! foreign `current_exe`). The support verdict is memoized per process, so
//! `cargo test` binaries (whose `current_exe` is the test harness) probe
//! once and then run thread mode. After the handshake, protocol failures
//! FAIL the script instead of falling back — re-running the script would
//! duplicate tool-call side effects.

use std::collections::HashMap;
use std::io::{BufRead, Read as StdRead, Write as IoWrite};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::agent::nested_tool_calls::NestedToolExecutor;
use pir_ai_types::AbortSignal;
// Post-timeout / post-interrupt recovery: the same helper the thread sandbox
// uses (see the parent module's imports).
use crate::extensions::runtime::recover_interrupted as recover;

use super::{OutputBuffer, OutputItem, SandboxLimits, ScriptOutcome, SANDBOX_PRELUDE};

mod protocol;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use protocol::*;
mod child;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use child::*;
mod parent;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use parent::*;
mod admission;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use admission::*;
