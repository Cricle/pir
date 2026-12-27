//! The built-in `pi.generation` task (spec §8.3).
//!
//! Port of upstream `packages/durable/src/harness/generation.ts` (774 lines):
//! prepare the positional prompt, request or poll the model, retry, classify
//! the response, run the round's tools, and place the final boundary.
//!
//! # The task
//!
//! [`generation_task`] builds the executable definition from five phases plus
//! the abort handler:
//!
//! | phase | upstream | what it does |
//! |---|---|---|
//! | `prepare` | `prepare` | resolve agent/model, plan `pi.system` entries, threshold compaction, request checkpoint |
//! | `request` | `request` | partial conversion, `before_request` hooks, drive the provider stream, classify |
//! | `retry` | `retry` | durable backoff via [`TaskRuntime::sleep_until`] |
//! | `poll` | `poll` | provider deferred result via [`DeferredPoll`] |
//! | `tools` | `tools` | create/wait for `pi.tool` tasks, finish the round, hand over |
//! | abort | `abort` | cancel a deferred poll, settle unstarted calls `aborted`, end the run |
//!
//! [`GenerationCheckpoint`] is the durable state; its wire shape is upstream's
//! (internally tagged on `phase`, camelCase fields).
//!
//! # Seams
//!
//! Upstream's `TaskRuntime` carries the harness itself: the resolved agent,
//! settings, the model registry, transcript reads, entry appends and typed
//! document drafts. pir's
//! [`TaskRuntime`](crate::harness::scheduler::runtime::TaskRuntime)
//! deliberately stops at the task-state machine (see its module docs: "the
//! agent, model, environment and entry/context helpers belong to the harness
//! lanes that own those types"). This module therefore takes one bundle,
//! [`GenerationHarness`], of narrow traits:
//!
//! * [`AgentSource`] — `runtime.agent(context)`.
//! * [`GenerationModels`] — `runtime.models.getModel` / `streamSimple`, plus
//!   [`DeferredPoll`] for `fetchDeferred` / `cancelDeferred` (the provider
//!   registry has no such methods yet; [`GenerationModels::deferred`] returns
//!   `None` when the host has none).
//! * [`GenerationStore`] — commit-time writes (documents, entries, tasks) and
//!   the committed reads behind `runtime.context` / `runtime.entry` /
//!   `tx.latestHeadMarker`.
//! * [`CompactionTasks`] — `createCompaction` (upstream `compaction.ts`). The
//!   pure helpers (`threshold_compaction`, `select_cut`, `overflow_compaction`,
//!   `compaction_policy`) come from the landed
//!   [`crate::harness::compaction`] module.
//! * [`ToolTasks`] — the tool lane's `appendToolResult` / `addTools` / tool
//!   controls (upstream `tool.ts`, not yet landed).
//! * [`GenerationHooks`] — `beforeRequest`, `afterResponse`, `onYield`,
//!   `afterTools`.
//!
//! # Deliberate deviations
//!
//! * **Commit grouping.** Upstream writes an entry, its usage, the `pi.live`
//!   draft and the next task state in *one* transaction. pir's runtime commit
//!   gives a phase `&mut Transaction` only (no `SessionState`), so entry
//!   appends and document drafts go through [`GenerationStore`], whose
//!   implementation stages into the *caller's* commit. The contract on every
//!   `*_in` method is exactly that: stage into `tx`, never open a commit.
//! * **No committed read *through the store* inside a commit.** The store's
//!   committed reads go through the session line; calling one from inside a
//!   commit callback would wait on the line that is running the callback.
//!   Phases therefore hoist those reads (context, entries) out of the commit
//!   and pass the values in. The **head marker** is the exception: the line
//!   attaches the backend to every commit, so `tx.latest_head` reads the
//!   revision the commit is staged against *without* going through the line —
//!   read-your-writes first, then the newest committed marker. That is why
//!   every boundary places its head from inside the commit (upstream
//!   `tx.latestHeadMarker`); a head committed between the phase's pre-read and
//!   this commit is never missed. The one other value that must be read
//!   "inside" upstream — the request's `cutoff` — is taken as the phase's read
//!   plus the ids of the entries the same commit appends; only display-only
//!   entries can land in between, and they contribute no model messages.
//! * **Partial throttle.** Upstream arms a `setTimer` flush. The port races the
//!   provider stream against a `tokio` sleep in one loop and awaits each flush
//!   inline, so no flush is ever detached: "stop the throttle and await
//!   in-flight commits" holds trivially before the classification commit.
//! * **Deferred responses.** [`DeferredPoll`] is an open seam; when the model
//!   seam offers no poller the `poll` phase settles the run `model_error` with
//!   a documented message instead of fetching.
//! * **`pi.provider`.** The id is minted as a UUIDv4 and staged in the
//!   generation's own commit. The provider lane's
//!   `ensure_provider_session_id` takes a `Session`, which a phase handler does
//!   not have; when the store seam gains a `Session` handle this should call
//!   that helper instead, so the id keeps the upstream UUIDv7 shape.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::documents::{address_id, AnyDocDefinition, DocDefinition};
use crate::errors::StorageError;
use crate::harness::agent::{Agent, ModelRef};
use crate::harness::compaction::{self, CompactionReason, CompactionTrigger};
use crate::harness::context::ContextView;
use crate::harness::inbox::REASON_ABORTED;
use crate::harness::inbox::{self, Boundary, InboxItem, InboxState, InputEntry, SelectedKind};
use crate::harness::live::{
    live_from_object, live_to_object, DeferredStatus, GenerationState, LiveState, RetryStatus,
    RunState, SlotProgress, SlotStatus, ToolSlot, LIVE_DEFINITION,
};
use crate::harness::partial_changes::{PartialChanges, PartialCommit};
use crate::harness::prompt::{plan_system_entries, render_sections, replay_sections};
use crate::harness::registry::{PromptInput, ToolRegistration};
use crate::harness::scheduler::runtime::{TaskRuntime, TaskRuntimeError};
use crate::harness::scheduler::{CatalogueHandle, NextTaskState, TaskCatalogue};
use crate::harness::settings::{
    AfterFailedRun, ConversationStreamOptions, Settings, ToolExecutionMode,
};
use crate::harness::submissions::{REASON_FAULTED, REASON_RUN_FAILED};
use crate::harness::task::{define_task, phase_handler, RunningTask, Task};
use crate::harness::usage::{usage_add, UsageScope, UsageState};
use crate::ids::{ConversationId, EntryId, SubmissionId, TaskId};
use crate::session::documents::LoadedDocument;
use crate::session::line::SessionState;
use crate::session::transaction::{
    EntryDraft, HeadTarget, StagedDocument, SubmissionChange, Transaction,
};
use crate::session::CommitOptions;
use crate::types::{
    ContextEdit, DocumentAddress, DocumentPoint, DocumentScope, EntryRecord, JoinPolicy,
    JsonObject, StoredDocument, TaskOutcome, TaskOutcomeError, TaskRecord,
};
use crate::Context as DurableContext;
use pir_ai_types::event_stream::AssistantMessageEventStream;
use pir_ai_types::util::{is_context_overflow, is_retryable_assistant_error, retry_delay_ms};
use pir_ai_types::{
    get_current_tools, AssistantMessage, AssistantMessageEvent, ContentBlock,
    Context as ApiContext, DeferredHandle, Message, Model, StopReason, StreamOptions, TextContent,
    ThinkingLevel, Tool, ToolCall, UserMessage, UserRole,
};

mod checkpoint;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use checkpoint::*;
mod contract;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use contract::*;
mod prepare;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use prepare::*;
mod request;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use request::*;
mod phases;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use phases::*;
mod settle;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use settle::*;
