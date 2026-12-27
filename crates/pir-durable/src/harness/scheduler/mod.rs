//! The durable task scheduler.
//!
//! Port of upstream `packages/durable/src/harness/scheduler.ts` (2507 lines)
//! against the Rust session kernel in [`crate::session`]. The
//! normative text is upstream `docs/spec.md` §5 (5.1–5.6); the pir digest is
//! `docs/durable-spec.md` §5.
//!
//! | module | contents |
//! |---|---|
//! | [`crate::harness::task`] | `TaskDefinition`, phases, erasure |
//! | [`mod@self`] | scheduler state, invocation, indexes, catalogue, lifecycle |
//! | [`reserve`] | `#reserve`: path from a durable record to a live invocation |
//! | [`run`] | `#run`/`#step`/`#decide`: phases and their one-commit decisions |
//! | [`reconcile`] | ownership tree, cascades, finalization, waits, wakeups |
//! | [`runtime`] | [`TaskRuntime`]: the gated surface handlers use |
//!
//! # Invariants (spec §5.4, §5.5)
//!
//! 1. **One invocation per task.** `Indexes::invocations` has at most one entry
//!    per task id, created inside the reservation commit and removed by the
//!    step that decides the invocation's end.
//! 2. **Every task transition is decided by one commit on the session line.**
//!    Reservation, abort marks, runtime commits, handover, fault settlement and
//!    finalization each stage their write inside exactly one
//!    [`Session::commit_scoped`] callback. Handlers and joins run off the line.
//! 3. **A runtime commit after the invocation ended, or after the task left
//!    `running`, rejects and lands nothing.** See [`runtime::TaskRuntime`].
//! 4. **Abort is bottom-up.** An abort invocation starts only after the task's
//!    ordinary owned work drained; a background subtree is a boundary.
//! 5. **A terminal outcome with live owned work is held as `completing`**, and
//!    the final commit happens after that work drains, judged on the commit's
//!    candidates.
//! 6. **New owned work needs a live owner.** The session's assembly rejects a
//!    creation under a `completing`, terminal, or abort-marked owner; the
//!    runtime never bypasses it.
//! 7. **Sleeping is durable.** `sleep_until` resolves when stored; the task
//!    resumes at its checkpoint when the clock reaches `until`; an abort mark
//!    ends a sleep early. There is no sleep inside a phase.
//! 8. **Open counts, close does not.** Open rewrites surviving `running`
//!    records to `pending` with `restarts + 1`; [`TaskScheduler::join`] writes
//!    the tasks it stopped back as `pending` without a count.
//! 9. **`settled` is bounded by live ancestry.** A terminal task keeps a
//!    `settled` entry exactly while at least one live task's owner chain passes
//!    through it. [`Indexes::settled`] is the only place a walk can learn the
//!    ownership fields of a terminal node; [`relist`] drops the entry as soon
//!    as the node stops being listed in [`Indexes::below`], which happens when
//!    its last live descendant ends or unlists. A lookup that misses therefore
//!    means no live work depends on the node; every walk treats the miss as
//!    "unreachable/terminal" and never panics.
//!
//! # Where the scheduler's state lives
//!
//! Upstream keeps the scheduler's indexes in a single-threaded object and
//! mutates them from Session-line callbacks. The Rust port keeps the same
//! indexes in [`Indexes`], behind one `Mutex`. *Every* mutation happens inside
//! a line job — a commit callback, [`SessionHandle::read_on_line`], the commit
//! listener, or a `maintain` job — and the line serializes those jobs, so a
//! sequence of short lock sections inside one job is atomic with respect to
//! every other job. No lock is held across an `await`.
//!
//! [`SessionHandle::read_on_line`]: crate::session::SessionHandle::read_on_line
//!
//! # Telemetry
//!
//! The scheduler emits through [`HarnessTelemetry`]: a `pi.durable.phase`
//! span brackets each handler invocation and its decision commit, reporting
//! [`HarnessTelemetry::phase_duration`] at settlement; live-task transitions
//! feed `pi.durable.tasks.active`; a runtime commit that changes the running
//! checkpoint's phase raises `pi.durable.checkpoint`; and every scheduler
//! report goes through [`HarnessTelemetry::record_report`]. The handle comes
//! from [`SessionOptions::telemetry`], so a scheduler opened by a
//! [`Harness`](crate::harness::Harness) shares its host sink. With
//! [`HarnessTelemetry::none`] every emission is one branch on an absent sink:
//! no allocation, no virtual call.
//!
//! Stored trace carriers are persisted on [`TaskRecord`] (`trace` and
//! `links`). A phase span extracts `record.trace` as its remote parent and
//! turns the invocation's first-run creation links (sourced from
//! `record.links`; not repeated after a restart) into span links; when neither
//! is available (or no sink is installed) it starts as a root. A handler that
//! creates a child task threads its own carrier into the child's creation
//! record, so the child's phase spans descend from the same chain.
//!
//! # Deliberate simplifications of this lane
//!
//! * **Bounded chain pruning.** Upstream keeps owner edges and ended task
//!   nodes only while work is listed below them and prunes them with a sweep.
//!   The port keeps every *live* node and prunes `settled` incrementally in
//!   [`relist`]: a terminal node is dropped as soon as it has no live
//!   descendant, so the map is bounded by the live owner chains rather than by
//!   the number of tasks the process ever saw. Traversal results are
//!   identical.
//! * **No submission withdrawal.** `abort_conversation` marks tasks and waits
//!   for idle. Withdrawing queued inputs (§6) is the submissions lane's commit.
//! * **The settle hook is host-supplied.** [`TaskSchedulerOptions::settle_outcome`]
//!   runs in the commit that makes a scheduler-written `faulted`/`aborted`/
//!   `orphaned` task terminal, so the owner of run-control state (the
//!   generation lane) can end its run and settle inputs in the same write.
//!   Absent, the scheduler is state-only.
//! * **A scheduler commit that throws stops scheduling.** Upstream fails the
//!   Session; the facade exposes no `fail` entry point, so a non-storage throw
//!   is reported and scheduling stops. A storage failure still fails the
//!   Session through the guard, which is the case that matters.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::Value;
use tokio::sync::{oneshot, Notify};

use crate::context::Context;
use crate::errors::{HostCallback, ReadOnlySession, ReportInfo, ReportTask, StorageError};
use crate::harness::harness::report_telemetry;
use crate::harness::settings::{RestartLimit, Settings, DEFAULT_RESTART_LIMIT};
use crate::harness::task::{ErasedTask, Task};
use crate::harness::telemetry::{HarnessTelemetry, SpanHandle, TraceCarrier};
use crate::ids::{ConversationId, TaskId};
use crate::session::facade::Session;
use crate::session::line::{SessionOptions, SessionState};
use crate::session::publication::{CommitListener, CommitPublication};
use crate::session::transaction::TransactionScope;
use crate::session::Transaction;
use crate::timers::{TimerHandle, Timers};
use crate::types::{
    ConversationRecord, JoinPolicy, Storage, StorageWrite, TaskOutcome, TaskOutcomeError,
    TaskQuery, TaskRecord, TaskState, TaskStatus,
};
use pir_ai_types::AbortSignal;

/// The future a scheduler line job returns: its own value, before the line
/// boxes it for the reply channel.
pub(super) type SchedulerFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, StorageError>> + Send + 'a>>;

pub mod reconcile;
pub mod reserve;
pub mod run;
pub mod runtime;

pub use runtime::{DocumentWatch, TaskRuntime, TaskRuntimeError};

/// Page size of every task scan (upstream `SCAN_PAGE_SIZE`).
pub const SCAN_PAGE_SIZE: usize = 256;

/// The statuses of a task that can still run code (upstream `LIVE_STATUSES`).
pub const LIVE_STATUSES: [TaskStatus; 5] = [
    TaskStatus::Pending,
    TaskStatus::Running,
    TaskStatus::Waiting,
    TaskStatus::Sleeping,
    TaskStatus::Completing,
];

/// The `abortReason` of an abandonment after a restart (spec §5.4).
pub const REASON_RESTART: &str = "restart";

// ─── Catalogue ──────────────────────────────────────────────────────────────

mod catalogue;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use catalogue::*;
mod core_types;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use core_types::*;
mod state;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use state::*;
mod indexes;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use indexes::*;
mod inner_state;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use inner_state::*;
mod inner_observe;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use inner_observe::*;
mod inner_drive;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use inner_drive::*;
mod handle;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use handle::*;
mod open;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use open::*;
mod records;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use records::*;
mod walk;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use walk::*;
mod scope;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use scope::*;
mod scan;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use scan::*;
