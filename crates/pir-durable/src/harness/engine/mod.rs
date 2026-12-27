//! The `Harness` facade: one durable session, its scheduler, and the
//! conversation conveniences hosts use.
//!
//! Port of upstream `packages/durable/src/harness/harness.ts`. Everything here
//! is composition: the session kernel
//! ([`Session`](crate::session::facade::Session)), the scheduler
//! ([`TaskScheduler`](super::scheduler::TaskScheduler)), the built-in
//! conversation documents ([`documents`](super::documents)), the task graph
//! ([`task_graph`](super::task_graph)), the usage ledger
//! ([`usage`](super::usage)) and the provider identity
//! ([`provider`](super::provider)) already own their logic. This module wires
//! them into one handle and adds nothing of its own beyond the wiring.
//!
//! # One mutation line
//!
//! upstream's `HarnessImpl extends SessionImpl`: one Session, one line, and the
//! scheduler mutates through it. pir's [`TaskScheduler`] **opens and owns** its
//! [`Session`], so the harness takes `scheduler.session().clone()` rather than
//! opening a second one over the same storage — two lines over one storage
//! would be two writers and lose commits. That single fact also explains why
//! the conversation-created hook is installed through [`SessionOptions`]: the
//! harness configures the session the scheduler opens instead of decorating it
//! afterwards.
//!
//! # Deliberate deviations (all forced by the existing seams)
//!
//! 1. **A task-owned conversation inherits its owner's `pi.agent`.** The
//!    conversation-created hook copies the owner task's conversation agent
//!    through [`Transaction::committed_document`], which is the committed read
//!    surface the hook lacked before; a staged owner agent from the same commit
//!    wins (read-your-writes). The five built-in documents are staged
//!    atomically with the conversation, exactly upstream: the hook is installed
//!    through [`SessionOptions::conversation_created`], so even a conversation
//!    created by a task-owned path gets them — and the inherited agent — in its
//!    creating commit.
//! 2. **`Harness::closed` stays a predicate.** `Session` now has a `closed`
//!    future ([`Session::closed`]), but [`Harness::closed`] keeps its
//!    boolean signature for compatibility. Hosts that need the upstream
//!    awaitable form use the session's future.
//! 3. **`submission` returns the record; `submission_handle` returns the
//!    handle.** [`Harness::submission`] keeps its record-returning signature
//!    for compatibility. [`Harness::submission_handle`] and
//!    [`Harness::submit_handle`] return the upstream [`Submission`] face, with
//!    `status`, `wait` and `abort`, backed by the harness's own waiter
//!    registry.
//! 4. **`root` always uses the reserved id.** [`Session::create_root_conversation`]
//!    stages [`ROOT_CONVERSATION_ID`] (or returns the committed root) in the
//!    same commit, so a fresh storage and an imported session agree on which
//!    conversation is the root.
//! 5. **`submit`/`compact` are implemented** through commit-time creators:
//!    admission (`admitSubmission`) and `startRun` for the former, the task
//!    plus its `pi.live` status for the latter, each in one commit. A host
//!    that wants to *run* the created tasks still installs the executable
//!    definitions (`generation_task`/`compaction_task`).
//! 6. **`CommitPersistence` lives in the session kernel.** Deferred commits
//!    (`Session::commit_with_options` / `Session::doc_with_options`) are held
//!    per document with merged pending operations, published to listeners in
//!    memory, and stored on the next read, immediate commit, close or deadline.
//!    The harness itself keeps upstream's `immediate` default everywhere: a
//!    scheduler or task commit is never deferred, so the crash-recovery
//!    invariants are unchanged. See the `session` module docs for the exact
//!    deviation (host listeners observe a held commit at adoption, not at
//!    store).
//!
//! # Telemetry
//!
//! Upstream's `safeReport` counts reports through the telemetry schema. pir has
//! no built-in backend (see [`telemetry`](super::telemetry)); [`Harness::report`]
//! hands the report to the host and then records it through
//! [`HarnessTelemetry::record_report`] (the `pi.durable.report` event plus the
//! `pi.durable.reports` counter), and [`Harness::submit`] brackets its
//! admission commit with the `pi.durable.submit` span. Terminal
//! `pi.durable.submission` events are emitted once, by the session's commit
//! publication. With [`HarnessTelemetry::none`] every emission is one branch on
//! an absent sink: no allocation, no virtual call.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use tokio::sync::{oneshot, Notify};

use crate::context::Context;
use crate::delta::Op;
use crate::documents::{
    address_id, AnyDocDefinition, DocCheckpointWhen, DocDefinition, ResolvedAddress,
};
use crate::errors::{
    ReadOnlySession, ReportInfo, StorageError, TaskFaultReason, TaskOutdatedReason,
};
use crate::harness::agent::{configure, resolve_agent, Agent, AgentChange, AgentState};
use crate::harness::compaction::{create_compaction_in_state, CompactionInput, CompactionReason};
use crate::harness::context::{derive_context_owned, ContextView};
use crate::harness::documents::PROVIDER_KIND;
use crate::harness::documents::{agent_definition, conversation_definitions, AGENT_KIND};
use crate::harness::generation::{
    read_conversation_document_state, stage_conversation_document_state,
};
use crate::harness::inbox::{InboxState, INBOX_DEFINITION, INBOX_KIND};
use crate::harness::live::LIVE_KIND;
use crate::harness::provider::ensure_provider_session_id;
use crate::harness::registry::{builtin_tasks, RegistryReader, RegistrySnapshot};
use crate::harness::scheduler::{
    AbortResult, Inspection, SchedulingState, TaskInspection, TaskScheduler, TaskSchedulerOptions,
    Wake,
};
use crate::harness::settings::{resolve_settings, HarnessSettings, Settings};
use crate::harness::submissions::{
    admit_submission_in, Admission, AdmissionStatus, Admitted, QueueModes, SubmissionDraft,
    SubmitSpan,
};
use crate::harness::task::Task;
use crate::harness::task_graph::{TaskGraphBlocking, TaskGraphView};
use crate::harness::telemetry::{HarnessTelemetry, SpanHandle, SpanLink, SpanStatus};
use crate::harness::usage::{add_usage_state, UsageState, USAGE_KIND};
use crate::harness::util::Report;
use crate::harness::view::{
    AttachedView, ConversationView, ConversationViews, Detach, ViewObserver,
};
use crate::ids::{ConversationId, EntryId, SubmissionId, TaskId, ROOT_CONVERSATION_ID};
use crate::session::assemble::DocBehaviours;
use crate::session::attach::{
    attach_state, detach, next_owned_close_id, register_owned_close_listener, Attached,
};
use crate::session::facade::{
    ConversationCreatedFuture, ConversationCreatedHook, ConversationOwnership, Session,
};
use crate::session::line::{CommitFuture, JobValue, SessionOptions, SessionState};
use crate::session::observation::{CommittedWatch, WatchEnd, MAX_PENDING_WATCH_FRAMES};
use crate::session::publication::{CommitChange, CommitPublication, TableCommitChange};
use crate::session::transaction::{
    StagedDocument, SubmissionChange, Transaction, TransactionScope,
};
use crate::timers::Timers;
use crate::types::{
    ConversationQuery, ConversationRecord, Cursor, DocumentAddress, DocumentFork, DocumentScope,
    EntryQuery, EntryRecord, JsonObject, Page, ScanOrder, Storage, SubmissionQuery,
    SubmissionRecord, SubmissionStatus, SubmissionType,
};
use crate::DocumentSemantics;

/// Page size of the harness's own scans (upstream `SCAN_PAGE_SIZE`).
pub const SCAN_PAGE_SIZE: usize = 256;

// ─── Errors ─────────────────────────────────────────────────────────────────

/// What a [`Harness`] operation can fail with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HarnessError {
    /// A storage or session failure.
    #[error(transparent)]
    Storage(StorageError),
    /// The Harness was opened read-only: a commit with writes, or a call that
    /// would run tasks, was refused. Nothing was written, and the Harness
    /// stays usable for reads.
    #[error(transparent)]
    ReadOnly(#[from] ReadOnlySession),
    /// A method whose upstream implementation needs a module this port does
    /// not have yet.
    ///
    /// The variant names the method and the upstream seam it needs, so a caller
    /// can tell "not built here" from "failed".
    #[error("Harness::{method} is not ported: it needs {needs}")]
    NotPorted {
        /// The method that was called.
        method: &'static str,
        /// The upstream seam the port lacks.
        needs: &'static str,
    },
    /// The harness was closed.
    #[error("Harness is closed")]
    Closed,
    /// The request was invalid.
    #[error("{0}")]
    Invalid(String),
}

impl From<StorageError> for HarnessError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::ReadOnly(error) => Self::ReadOnly(error),
            error => Self::Storage(error),
        }
    }
}

impl From<crate::errors::DocumentError> for HarnessError {
    fn from(error: crate::errors::DocumentError) -> Self {
        Self::Storage(error.into())
    }
}

// ─── Options ────────────────────────────────────────────────────────────────

/// A report handler: the message and what it is about.
///
/// Upstream passes the original `unknown`; Rust has no such value, so the
/// message is the already-rendered error text. A handler's own panic is
/// contained, never fatal.
pub type ReportHandler = Arc<dyn Fn(&str, &ReportInfo) + Send + Sync>;

/// Everything [`Harness::open`] is configured with.
///
/// Upstream's `HarnessOptions` also carries `models` and `env`. Model access
/// and environments belong to the generation lane's own seams
/// ([`generation::GenerationModels`](super::generation::GenerationModels),
/// `ExecutionEnv`), so neither is duplicated here.
#[derive(Clone, Default)]
pub struct HarnessOptions {
    /// The live registry. Missing built-in task definitions fail `open`, as
    /// upstream does.
    pub registry: Option<Arc<dyn RegistryReader>>,
    /// The executable task definitions the scheduler may run.
    ///
    /// The registry holds *metadata* definitions
    /// ([`durable::tasks::Task`](crate::tasks::Task)); the scheduler
    /// needs the executable erasure ([`Task`]). A host that built
    /// [`generation_task`](super::generation::generation_task) or
    /// [`compaction_task`](super::compaction::compaction_task) passes them here.
    /// An empty list is valid: the harness then runs no task code.
    pub tasks: Vec<Task>,
    /// Run settings, read at each use.
    pub settings: Option<Arc<dyn Fn() -> HarnessSettings + Send + Sync>>,
    /// The harness clock in epoch milliseconds. Every process opening the same
    /// storage must use the same clock (sleeps store deadlines on it).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Host timers. Defaults to the native timer.
    pub timers: Option<Timers>,
    /// Called after open and whenever [`Harness::wake`] changes.
    pub on_wake: Option<Arc<dyn Fn(Wake) + Send + Sync>>,
    /// Receives failures that do not fail the calling operation.
    pub on_report: Option<ReportHandler>,
    /// How long an unobserved loaded document stays in memory.
    pub document_retention_ms: Option<i64>,
    /// The telemetry handle hosts may emit through.
    ///
    /// [`Harness::submit`] emits the `pi.durable.submit` span; terminal
    /// `pi.durable.submission` events come from the session's commit
    /// publication. [`Harness::report`] records
    /// `pi.durable.report`/`pi.durable.reports`. Absent means
    /// [`HarnessTelemetry::none`]: every emission is skipped without allocating.
    /// [`HarnessTelemetry::from_telemetry`] installs
    /// [`NativeTelemetrySink`](crate::harness::telemetry::NativeTelemetrySink),
    /// which forwards spans, links, events and metrics to the crate's portable
    /// telemetry core.
    pub telemetry: Option<HarnessTelemetry>,
    /// Settles run-control state when the scheduler itself ends a task
    /// (`faulted`/`aborted`/`orphaned`), in the same commit as the terminal
    /// record. A harness that installs
    /// [`generation_task`](crate::harness::generation::generation_task) passes
    /// the generation lane's hook so a faulted run cannot leave the
    /// conversation busy. Absent leaves the scheduler state-only.
    pub settle_outcome: Option<crate::harness::scheduler::SettleOutcomeFn>,
    /// Open for reading only, as a viewer of a session another process drives,
    /// for example a synced copy on a device that only shows it
    /// (upstream `HarnessOptions.readOnly`).
    ///
    /// Open loads live tasks as committed — a `running` task stays running —
    /// and reconciles nothing. Every commit with writes rejects with
    /// [`ReadOnlySession`](crate::errors::ReadOnlySession) before it
    /// reaches storage, so the Session stays healthy; a commit that writes
    /// nothing succeeds. [`Harness::resume`] and every call that would run
    /// tasks reject with the same error. [`Harness::wake`] is always inactive
    /// and `on_wake` is never called. Reopen without this flag to write.
    pub read_only: bool,
}

impl std::fmt::Debug for HarnessOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessOptions")
            .field("has_registry", &self.registry.is_some())
            .field("tasks", &self.tasks.len())
            .field("on_wake", &self.on_wake.is_some())
            .field("on_report", &self.on_report.is_some())
            .field("settle_outcome", &self.settle_outcome.is_some())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

/// The scheduling state and unsettled submissions of one session.
#[derive(Clone, Debug)]
pub struct HarnessInspection {
    /// Whether scheduling runs.
    pub scheduling: SchedulingState,
    /// Every live task with its derived state, in id order.
    pub tasks: Vec<TaskInspection>,
    /// Queued and placed submissions, in id order.
    pub submissions: Vec<SubmissionRecord>,
}

// ─── Harness ────────────────────────────────────────────────────────────────

/// One durable session, its scheduler, and the conversation conveniences.
///
/// Cheap to clone: every field is shared behind one `Arc`.
#[derive(Clone)]
pub struct Harness {
    inner: Arc<Inner>,
}

struct Inner {
    session: Session,
    scheduler: TaskScheduler,
    task_graph: TaskGraphView,
    /// The conversation view mounts behind `Conversation::watch`.
    views: Arc<ConversationViews>,
    registry: Arc<dyn RegistryReader>,
    settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    on_report: Option<ReportHandler>,
    telemetry: HarnessTelemetry,
    closed: AtomicBool,
    /// The root conversation, from the reserved id or the one the storage
    /// already had.
    root: tokio::sync::Mutex<Option<ConversationId>>,
    /// Closed when this `Inner` drops; watch delivery tasks select on it so a
    /// parked task cannot outlive the Harness.
    watch_liveness: tokio::sync::watch::Sender<()>,
    /// Parked `Submission::wait` calls, settled from the session's internal
    /// listener.
    submission_waiters: Arc<SubmissionWaiters>,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("scheduling", &self.inner.scheduler.scheduling_state())
            .field("closed", &self.closed())
            .finish_non_exhaustive()
    }
}

impl Harness {
    /// Open a harness over `storage` (upstream `Harness.open`).
    ///
    /// Fails when the registry lacks one of the built-in task definitions, and
    /// closes the freshly opened session when the scheduler's open fails — the
    /// caller's context is dropped for that close, exactly upstream.
    pub async fn open(
        storage: Arc<dyn Storage>,
        options: HarnessOptions,
        context: Context,
    ) -> Result<Self, HarnessError> {
        if context.is_aborted() {
            return Err(HarnessError::Invalid(
                "The open context was aborted".to_owned(),
            ));
        }
        let registry = options
            .registry
            .clone()
            .unwrap_or_else(|| Arc::new(crate::harness::registry::create_registry()));
        let snapshot = registry.snapshot();
        let builtin = builtin_tasks();
        let missing: Vec<&str> = builtin
            .iter()
            .filter(|task| snapshot.task(&task.definition.kind).is_none())
            .map(|task| task.definition.kind.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(HarnessError::Invalid(format!(
                "Registry lacks built-in tasks {}; create it with create_registry()",
                missing.join(", ")
            )));
        }

        let now: Arc<dyn Fn() -> i64 + Send + Sync> =
            options.now.clone().unwrap_or_else(|| Arc::new(system_now));
        let harness_settings = options.settings.clone();
        let settings: Arc<dyn Fn() -> Settings + Send + Sync> =
            Arc::new(move || match &harness_settings {
                Some(provider) => resolve_settings(&provider()),
                None => Settings::default(),
            });
        let resolved_at_open = settings();
        // `settings.document_retention_ms` is an `f64` so upstream's
        // `Infinity` ("keep documents") is expressible; it must survive the
        // conversion to the cache's millisecond `i64` (the old
        // `is_finite().then_some(..)` turned Infinity into `None`, i.e. the
        // ten-minute default).
        let document_retention_ms = options.document_retention_ms.or_else(|| {
            crate::session::documents::document_retention_millis(
                resolved_at_open.document_retention_ms,
            )
        });

        let conversation_created: Arc<ConversationCreatedHook> =
            Arc::new(stage_builtin_conversation_documents);
        let session_options = SessionOptions {
            now: Some(now.clone()),
            document_retention_ms,
            persist_within_ms: None,
            read_only: options.read_only,
            behaviours: Some(Arc::new(BuiltinBehaviours)),
            // The line records committed-entry and settled-submission events
            // through the same handle the harness emits through.
            telemetry: options.telemetry.clone(),
            // The built-in documents are staged by the same commit that
            // creates or forks the conversation (upstream
            // `conversationCreated`), so no crash window exists between the
            // conversation record and its documents.
            conversation_created: Some(conversation_created),
        };

        let report_scheduler: crate::harness::scheduler::ReportFn = {
            let on_report = options.on_report.clone();
            Arc::new(move |message: &str, info: ReportInfo| {
                if let Some(handler) = &on_report {
                    // A throwing handler is dropped, never fatal (upstream
                    // `contained`).
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handler(message, &info);
                    }));
                }
            })
        };

        let scheduler_options = TaskSchedulerOptions {
            now: Some(now.clone()),
            settings: Some(settings.clone()),
            timers: options.timers.clone(),
            on_wake: options.on_wake.clone(),
            report: Some(report_scheduler),
            settle_outcome: options.settle_outcome.clone(),
            read_only: options.read_only,
            session: Some(session_options),
        };
        let scheduler = TaskScheduler::open_with(scheduler_options, storage.clone(), Vec::new())
            .await
            .map_err(HarnessError::Storage)?;
        // Executable definitions arrive after open: the scheduler's own open
        // only needs the storage, settings and catalogue, and a host may install
        // more through `scheduler().catalogue()` later. Like upstream, open runs
        // recovery (`openTasks`) but does **not** dispatch: `resume()` does.
        if !options.tasks.is_empty() {
            scheduler.catalogue().install(options.tasks.clone());
        }

        let session = scheduler.session().clone();
        // R1-L3-014: the scheduler's internal listener mirrors conversation and
        // task records only. Classifying it as table-only keeps a harness with
        // no host subscriber and no mounted view on the no-adopt fast path; it
        // still receives the table half of every publication.
        if let Err(error) = session
            .handle()
            .maintain(|inner| {
                inner.internal_listeners.mark_last_table_only();
            })
            .await
        {
            let _ = scheduler.close().await;
            return Err(HarnessError::Storage(error));
        }
        let task_graph = match TaskGraphView::open_with_report(
            session.clone(),
            Arc::new(scheduler.clone()) as Arc<dyn TaskGraphBlocking>,
            Arc::new(|_: &str| {}) as Report,
        )
        .await
        {
            Ok(view) => view,
            Err(error) => {
                let _ = scheduler.close().await;
                return Err(HarnessError::Storage(error));
            }
        };
        // The task-graph listener consumes task/conversation table records
        // only, exactly like the scheduler's.
        if let Err(error) = session
            .handle()
            .maintain(|inner| {
                inner.internal_listeners.mark_last_table_only();
            })
            .await
        {
            let _ = scheduler.close().await;
            return Err(HarnessError::Storage(error));
        }
        // The conversation view mount backs `Conversation::watch`. Its
        // listener failures follow the same report policy as the harness.
        let views_report: Report = {
            let on_report = options.on_report.clone();
            let telemetry = options
                .telemetry
                .clone()
                .unwrap_or_else(HarnessTelemetry::none);
            Arc::new(move |message: &str| {
                if let Some(handler) = &on_report {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handler(message, &ReportInfo::ListenerError);
                    }));
                }
                telemetry.record_report(None, "listener_error", None, None, None);
            })
        };
        let views = Arc::new(
            match ConversationViews::open_with_report(session.clone(), views_report).await {
                Ok(views) => views,
                Err(error) => {
                    let _ = scheduler.close().await;
                    return Err(HarnessError::Storage(error));
                }
            },
        );
        // The view listener only consumes document changes while a mount is
        // live (`Conversation::watch`). Recording that as a probe keeps an
        // idle harness on the no-adopt fast path while a mounted watch still
        // sees the complete published state on the next commit.
        {
            let probe_views = views.clone();
            let probe: Arc<dyn Fn() -> bool + Send + Sync> =
                Arc::new(move || probe_views.mount_count() > 0);
            if let Err(error) = session
                .handle()
                .maintain(move |inner| {
                    inner.internal_listeners.mark_last_gated(probe);
                })
                .await
            {
                let _ = scheduler.close().await;
                return Err(HarnessError::Storage(error));
            }
        }

        let submission_waiters = Arc::new(SubmissionWaiters::default());
        let (watch_liveness, _) = tokio::sync::watch::channel(());
        let harness = Self {
            inner: Arc::new(Inner {
                session,
                scheduler,
                task_graph,
                views,
                registry,
                settings,
                now,
                on_report: options.on_report,
                telemetry: options.telemetry.unwrap_or_else(HarnessTelemetry::none),
                closed: AtomicBool::new(false),
                root: tokio::sync::Mutex::new(None),
                watch_liveness,
                submission_waiters: submission_waiters.clone(),
            }),
        };

        // Settle submission waiters from the session's internal listener: it
        // runs on the mutation line, before host listeners, and only sends on
        // a oneshot (no host code runs there). It reads submission table
        // records only, so it must not force document publication either.
        {
            let waiters = submission_waiters.clone();
            let listener: crate::session::publication::InternalListener =
                Arc::new(move |publication, _context| {
                    for change in &publication.changes {
                        let CommitChange::Table(TableCommitChange::Submission(record)) = change
                        else {
                            continue;
                        };
                        if matches!(
                            record.status,
                            SubmissionStatus::Done | SubmissionStatus::Unanswered
                        ) {
                            waiters.resolve(record.clone());
                        }
                    }
                });
            if let Err(error) = harness
                .inner
                .session
                .handle()
                .maintain(move |inner| {
                    inner.internal_listeners.add_table_only(listener);
                })
                .await
            {
                let _ = harness.close().await;
                return Err(HarnessError::Storage(error));
            }
        }
        // A close rejects every parked wait with a dropped sender.
        {
            let waiters = submission_waiters.clone();
            if let Err(error) = harness
                .inner
                .session
                .handle()
                .maintain(move |inner| {
                    inner
                        .close_listeners
                        .push(Arc::new(move || waiters.close()));
                })
                .await
            {
                let _ = harness.close().await;
                return Err(HarnessError::Storage(error));
            }
        }
        Ok(harness)
    }

    /// The session the harness and its scheduler share.
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.inner.session
    }

    /// The scheduler.
    #[must_use]
    pub fn scheduler(&self) -> &TaskScheduler {
        &self.inner.scheduler
    }

    /// The live registry this harness was opened with.
    #[must_use]
    pub fn registry(&self) -> &Arc<dyn RegistryReader> {
        &self.inner.registry
    }

    /// Resolved settings, read at each call.
    #[must_use]
    pub fn settings(&self) -> Settings {
        (self.inner.settings)()
    }

    /// The harness clock in epoch milliseconds.
    #[must_use]
    pub fn now(&self) -> i64 {
        (self.inner.now)()
    }

    /// The telemetry handle configured at open.
    ///
    /// Returns [`HarnessTelemetry::none`] when
    /// [`HarnessOptions::telemetry`] was absent. This module emits through the
    /// handle in [`Harness::submit`] and [`Harness::report`].
    #[must_use]
    pub fn telemetry(&self) -> HarnessTelemetry {
        self.inner.telemetry.clone()
    }

    // ─── Reporting ──────────────────────────────────────────────────────────

    /// Report a failure that does not fail the calling operation.
    ///
    /// The host handler runs first, as upstream does. Afterwards the report is
    /// recorded through [`HarnessTelemetry::record_report`] — the
    /// `pi.durable.report` event and the `pi.durable.reports` counter — which
    /// is a no-op when no sink is installed.
    pub fn report(&self, message: impl AsRef<str>, info: ReportInfo) {
        if let Some(handler) = &self.inner.on_report {
            let message = message.as_ref();
            // A throwing handler is dropped, never fatal (upstream `contained`).
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handler(message, &info);
            }));
        }
        // Upstream's `safeReport` counts the report after handing it to the
        // host. The helper takes only static strings and an id, so the no-sink
        // path allocates nothing.
        let (report_type, reason, extension, task_id) = report_telemetry(&info);
        self.inner
            .telemetry
            .record_report(None, report_type, reason, extension, task_id);
    }

    /// The installed report handler, if any.
    #[must_use]
    pub fn on_report(&self) -> Option<&ReportHandler> {
        self.inner.on_report.as_ref()
    }

    // ─── Internals ──────────────────────────────────────────────────────────

    fn assert_usable(&self) -> Result<(), HarnessError> {
        if self.closed() {
            return Err(HarnessError::Closed);
        }
        Ok(())
    }

    /// Admit a `pi.reset` write (upstream `Conversation.reset`).
    async fn reset(
        &self,
        conversation: ConversationId,
        handoff: Option<String>,
        context: Context,
    ) -> Result<SubmissionRecord, HarnessError> {
        let mut entry = JsonObject::new();
        entry.insert(
            "kind".to_owned(),
            Value::String(crate::entries::RESET_ENTRY.kind.to_owned()),
        );
        entry.insert("head".to_owned(), Value::String("self".to_owned()));
        if let Some(handoff) = handoff {
            entry.insert(
                "model".to_owned(),
                serde_json::json!([{
                    "role": "user",
                    "content": handoff,
                    "timestamp": self.now(),
                }]),
            );
        }
        self.submit(conversation, SubmissionDraft::write(entry), context)
            .await
    }

    /// One conversation's committed context (upstream `readContext`).
    ///
    /// Scans the visible entries once, ascending, and derives the view from
    /// them; `at` both bounds the scan and selects the newest head marker at or
    /// before it. An `at` that is not visible from this conversation is an
    /// error, as upstream's bounds capture rejects it.
    async fn read_context(
        &self,
        conversation: ConversationId,
        at: Option<EntryId>,
        context: &Context,
    ) -> Result<ContextView, HarnessError> {
        self.assert_usable()?;
        let query = EntryQuery {
            conversation_id: conversation,
            min_entry_id: None,
            max_entry_id: at,
            order: Some(ScanOrder::Ascending),
        };
        let mut entries = Vec::new();
        let mut cursor: Option<Cursor> = None;
        loop {
            let page = self
                .inner
                .session
                .scan_entries(query.clone(), SCAN_PAGE_SIZE, cursor, context)
                .await?;
            entries.extend(page.items);
            match page.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        if let Some(at) = at {
            if !entries.iter().any(|entry| entry.id == at) {
                return Err(HarnessError::Invalid(format!(
                    "Entry {at} is not visible from conversation {conversation}"
                )));
            }
        }
        // The scan owns the records; move the active ones into the view
        // instead of cloning a second full transcript.
        Ok(derive_context_owned(entries, at))
    }

    /// Load one committed incarnation and materialize it at the definition's
    /// version, for the observer faces.
    async fn load_document(
        &self,
        resolved: &ResolvedAddress,
        definition: &AnyDocDefinition,
        context: &Context,
    ) -> Result<Option<crate::session::documents::LoadedDocument>, HarnessError> {
        // A read observes committed state: a deferred commit is stored first.
        self.inner.session.flush_deferred(context).await?;
        let address = resolved.address.clone();
        let address_id = resolved.id.clone();
        let definition = definition.clone();
        let context = context.clone();
        let loaded = self
            .inner
            .session
            .handle()
            .read_on_line(move |state| {
                Box::pin(async move {
                    let storage = state.storage.storage();
                    let record = state
                        .storage
                        .read(
                            &context,
                            storage.find_document(address, crate::types::DocumentPoint::Current),
                        )
                        .await?;
                    let Some(record) = record else {
                        let value: JobValue =
                            Box::new(None::<crate::session::documents::LoadedDocument>);
                        return Ok(value);
                    };
                    let Some(stored) = state
                        .storage
                        .read(
                            &context,
                            storage.document(record.id, crate::types::DocumentPoint::Current),
                        )
                        .await?
                    else {
                        return Err(StorageError::invalid(format!(
                            "Document {} cannot be read",
                            record.id
                        )));
                    };
                    let value =
                        definition.materialize_value(&record, stored.version, stored.value)?;
                    let loaded = crate::session::documents::LoadedDocument {
                        address_id,
                        record,
                        stored_version: stored.version,
                        value_version: definition.common.version,
                        deltas_since_base: stored.deltas_since_base,
                        value,
                    };
                    let value: JobValue = Box::new(Some(loaded));
                    Ok(value)
                })
            })
            .await?;
        Ok(loaded)
    }

    async fn scan_submissions(
        &self,
        query: SubmissionQuery,
        context: &Context,
    ) -> Result<Vec<SubmissionRecord>, HarnessError> {
        let mut items = Vec::new();
        let mut cursor: Option<Cursor> = None;
        loop {
            let page: Page<SubmissionRecord> = self
                .inner
                .session
                .scan_submissions(query.clone(), SCAN_PAGE_SIZE, cursor, context)
                .await?;
            items.extend(page.items);
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(items),
            }
        }
    }

    async fn scan_conversations(
        &self,
        query: ConversationQuery,
        context: &Context,
    ) -> Result<Vec<ConversationRecord>, HarnessError> {
        let mut items = Vec::new();
        let mut cursor: Option<Cursor> = None;
        loop {
            let page: Page<ConversationRecord> = self
                .inner
                .session
                .scan_conversations(query.clone(), SCAN_PAGE_SIZE, cursor, context)
                .await?;
            items.extend(page.items);
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(items),
            }
        }
    }
}
mod conversation;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use conversation::*;
mod doc_watch;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use doc_watch::*;
mod submission;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use submission::*;
mod conv_watch;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use conv_watch::*;
mod harness_ops;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use harness_ops::*;
mod wiring;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use wiring::*;
