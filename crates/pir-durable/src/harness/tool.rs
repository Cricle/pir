//! The built-in `pi.tool` task (spec §8, upstream `harness/tool.ts`).
//!
//! One tool call — model-issued or nested — is one durable task. The definition
//! has two phases and one abort handler:
//!
//! ```text
//! call     resolve, validate, beforeTool, commit intent, execute, afterTool, settle
//! execute  recovery only: rerun when the stored and the current policy both say safe,
//!          otherwise settle an `interrupted` error result from the durable partial
//! abort    settle `aborted` / `interrupted` / `abandoned`, saying whether the call may have run
//! ```
//!
//! # What a call produces
//!
//! * A **model-issued** call appends one `pi.tool-result` entry and ends with
//!   `{ kind: "model", entryId, control? }`; the model reads the entry.
//! * A **nested** call — one a running tool made through
//!   [`ToolExecutionApi::execute_tool`] — writes its result into its caller's
//!   [`nested_call_definition`] family member and ends with `{ kind: "nested" }`.
//!   The caller reads that member, so the receipt stays small and the result
//!   retires with the caller.
//!
//! # The join points
//!
//! Upstream's task reads the conversation's agent, its entries, its settings and
//! its environment through the `Harness`, and runs a tool through the
//! registration's `execute()`. This port's [`TaskRuntime`] exposes none of those
//! (they belong to the harness-facade lane), so the task takes a [`ToolHost`]
//! carrying exactly the callbacks it needs:
//!
//! | host member | upstream source |
//! |---|---|
//! | [`ToolHost::agent`] | `runtime.agent()` — the tools a request offers, and those nested calls resolve among |
//! | [`ToolHost::entry`] | `runtime.entry(AssistantEntry, …)` |
//! | [`ToolHost::execute`] | `ToolRegistration.execute` (the wave-3D `AgentTool` adapter) |
//! | [`ToolHost::validate_arguments`] | `validateToolArguments` (the preflight schema walk) |
//! | [`ToolHost::output_limits`] | `ToolRegistration.outputLimits` |
//! | [`ToolHost::structured_output_schema`] | `ToolRegistration.structuredOutputSchema` |
//! | [`ToolHost::mint_id`] | `Tx` id minting, inside the commit |
//! | [`ToolHost::settings`] | `runtime.settings` |
//! | [`ToolHost::hooks`] | the `pi.tool` hook registrations the agent resolved |
//! | [`ToolHost::after_hook_extensions`] | the extension behind each `afterTool` handler |
//! | [`ToolHost::telemetry`] | `context.telemetry` (tool-side events) |
//! | [`ToolHost::tool_phase_end`] | `context.telemetry.setAttributes` (phase-end `tool.name` / `tool.call_id`) |
//!
//! The tool task itself never downcasts an implementation: [`ToolHost::execute`]
//! receives the registration and a [`ToolExecutionApi`], which is the seam wave
//! 3D binds to `crate::agent::tool_execution::AgentTool`.
//!
//! # Durable documents
//!
//! * the caller's `pi.tool.nested-call` family (task-scoped, one member per
//!   nested-call key);
//! * `pi.live` — the call's slot (`tools[]` or `nestedTools[]`), written on the
//!   `progress.output_interval_ms` throttle;
//! * `pi.usage` — the call's own spend, added in its settling commit.
//!
//! # Reading before writing
//!
//! Upstream reads documents on the line inside the commit (`tx.doc`). This
//! port's [`Transaction`] cannot read storage, and [`TaskRuntime::commit`] hands
//! a callback no [`SessionState`](crate::session::line::SessionState),
//! so every document this module writes is read through
//! [`TaskRuntime::document`] immediately before the commit that stages it. Two
//! tool tasks settling in the same round can therefore each stage a `pi.live`
//! value read before the other landed; the port keeps a per-conversation writer
//! lock around that read-then-commit pair so the two never interleave. The
//! other writers are a tool's own progress commits, which are stopped before
//! settlement.
//!
//! # Deliberate simplifications
//!
//! * **No environment.** `ExecutionEnv`/`Models` are not ported; `env` and
//!   `models` are absent from [`ToolExecutionApi`]. Wave 3D supplies whatever a
//!   tool needs through [`ToolHost::execute`].
//! * **Nested creation is two commits.** A [`Transaction`] cannot mint an id,
//!   so the child task is created first ([`TaskRuntime::create_task`]) and the
//!   caller's index member plus the nested slot are written in the following
//!   commit. Upstream does all three in one commit; a crash between the two
//!   leaves a live child the caller does not index, which its settling scan
//!   still aborts.
//! * **`wait_for_task` polls.** [`TaskRuntime`] exposes no scheduler wait
//!   entry point: the event-driven wait lives on the scheduler's private handle
//!   (`SchedulerInner::wait_for_task`, `pub(super)` to the scheduler module),
//!   not on the runtime a tool receives. The nested child is therefore
//!   observed through [`TaskRuntime::get_task`] every
//!   [`TERMINAL_POLL_INTERVAL`]; the wait races that sleep against
//!   [`TaskRuntime::cancelled`], so an aborted invocation wakes it immediately
//!   instead of waiting out the interval.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::chord::overlap;
use crate::context::Context;
use crate::documents::{
    AnyDocFamilyDefinition, CommonDocDefinition, DocDefinition, DocFamilyDefinition, DocOwner,
    DocumentSemantics, ResolvedAddress,
};
use crate::entries::{ToolResultData, ToolResultEntry};
use crate::errors::ReportFrom;
use crate::harness::agent::{tool_extension, Agent};
use crate::harness::json::assign_json;
use crate::harness::live::{
    find_tool_slot, live_from_object, NestedToolSummary, SlotLocation, SlotProgress, LIVE_KIND,
    LIVE_VERSION,
};
use crate::harness::registry::{ReplayPolicy, ToolRegistration};
use crate::harness::scheduler::runtime::{TaskRuntime, TaskRuntimeError};
use crate::harness::scheduler::{json_equal, panic_message, NextTaskState, TaskCatalogue};
use crate::harness::settings::Settings;
use crate::harness::task::{
    define_task, phase_handler, BoxFuture, ErasedTask, Migrated, RunningTask, Task,
    TaskDefinitionError,
};
use crate::harness::telemetry::{HarnessTelemetry, SpanHandle};
use crate::harness::usage::{usage_add, UsageScope, UsageState, USAGE_KIND, USAGE_VERSION};
use crate::ids::{ConversationId, EntryId, TaskId};
use crate::session::{CommitOptions, LoadedDocument, StagedDocument, Transaction};
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES};
use crate::types::{
    DocumentAddress, DocumentFork, EntryRecord, JsonObject, StorageWrite, StoredDocument,
    TaskOutcome, TaskOutcomeError, TaskRecord, TaskState,
};
use pir_ai_types::{
    ContentBlock, Message, TextContent, ToolCall, ToolResultMessage, ToolResultRole, Usage,
};

// ─── Constants ──────────────────────────────────────────────────────────────

/// Registered definition name (spec §8).
pub const TOOL_TASK_NAME: &str = "pi.tool";
/// Definition version; version 1 had only model-issued calls.
pub const TOOL_TASK_VERSION: i64 = 2;

/// Memo recording that a tool task made at least one nested call, in any
/// attempt, committed before the first admission of each attempt.
pub const MADE_NESTED_CALLS: &str = "pi.tool.madeNestedCalls";

/// Persisted kind of the nested-call document family.
pub const NESTED_CALL_KIND: &str = "pi.tool.nested-call";
/// Persisted version of the family member shape.
pub const NESTED_CALL_VERSION: i64 = 1;

/// Progress commits pause proportionally to what they wrote: 100 KiB/s.
pub const PROGRESS_BYTES_PER_SECOND: u64 = 100 * 1024;

/// A nested result's summary keeps at most this many characters of error text.
pub const MAX_SUMMARY_ERROR_CHARS: usize = 500;

// ─── Task input, checkpoint and result ──────────────────────────────────────

/// A model-issued call, read from its assistant entry, or a nested call a
/// running tool made through `execute_tool()`, whose call the input carries
/// because no entry holds it.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolTaskInput {
    /// A call the model made; `assistant` is the entry that holds it.
    Model {
        /// The assistant entry carrying the call.
        assistant: EntryId,
        /// The call's id within that entry.
        call_id: String,
    },
    /// A call a running tool made.
    Nested {
        /// The calling tool task.
        parent: TaskId,
        /// The call id of the calling tool call.
        parent_call_id: String,
        /// The call's key within its caller; its id is `<parentCallId>/<key>`.
        key: String,
        /// The call itself.
        call: ToolCall,
        /// `false`: commit no running output, details or diagnostics to the
        /// slot; the result still gets them.
        progress: bool,
    },
}

impl ToolTaskInput {
    /// Whether this is a nested call.
    #[must_use]
    pub fn is_nested(&self) -> bool {
        matches!(self, Self::Nested { .. })
    }

    /// Whether the call publishes running progress.
    #[must_use]
    pub fn streams_progress(&self) -> bool {
        match self {
            Self::Model { .. } => true,
            Self::Nested { progress, .. } => *progress,
        }
    }

    /// Parse a stored input value.
    ///
    /// `progress` defaults to `true` (upstream's `progress?: false`), and a
    /// version-1 input without `kind` is a model-issued call.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "Tool task input must be an object".to_owned())?;
        if object.get("kind").and_then(Value::as_str) == Some("nested") {
            let parent = object
                .get("parent")
                .and_then(Value::as_i64)
                .ok_or_else(|| "Nested tool input has no parent".to_owned())?;
            let parent_call_id = string_field(object, "parentCallId")?;
            let key = string_field(object, "key")?;
            let call_value = object
                .get("call")
                .ok_or_else(|| "Nested tool input has no call".to_owned())?;
            // Deserialize straight from the borrowed call value: cloning it
            // would duplicate the call's entire arguments object.
            let call: ToolCall = <ToolCall as serde::Deserialize>::deserialize(call_value)
                .map_err(|error| format!("Nested tool input call is invalid: {error}"))?;
            let progress = object
                .get("progress")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            return Ok(Self::Nested {
                parent: TaskId::from_raw(parent),
                parent_call_id,
                key,
                call,
                progress,
            });
        }
        Ok(Self::Model {
            assistant: EntryId::from_raw(
                object
                    .get("assistant")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "Tool task input has no assistant entry".to_owned())?,
            ),
            call_id: string_field(object, "callId")?,
        })
    }

    /// Render the input for the durable record, with upstream's camelCase keys.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Model { assistant, call_id } => json!({
                "kind": "model",
                "assistant": assistant.as_i64(),
                "callId": call_id,
            }),
            Self::Nested {
                parent,
                parent_call_id,
                key,
                call,
                progress,
            } => {
                let mut value = json!({
                    "kind": "nested",
                    "parent": parent.as_i64(),
                    "parentCallId": parent_call_id,
                    "key": key,
                    "call": call,
                });
                if !progress {
                    if let Some(object) = value.as_object_mut() {
                        object.insert("progress".to_owned(), Value::Bool(false));
                    }
                }
                value
            }
        }
    }
}

/// A call's arguments as the durable JSON object a slot and checkpoint hold.
#[must_use]
pub fn arguments_object(arguments: &std::collections::BTreeMap<String, Value>) -> JsonObject {
    arguments
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// A durable JSON object as a call's arguments.
#[must_use]
pub fn object_arguments(object: &JsonObject) -> std::collections::BTreeMap<String, Value> {
    object
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("Tool task input has no {key}"))
}

/// The durable checkpoint of a tool task.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolTaskCheckpoint {
    /// The call is being resolved; nothing is recorded yet.
    Call,
    /// Durable intent: the final arguments and the replay policy recorded
    /// before execution.
    Execute {
        /// The validated, hook-adjusted arguments the call runs with.
        arguments: JsonObject,
        /// The resolved tool's replay policy.
        replay: ReplayPolicy,
    },
}

impl ToolTaskCheckpoint {
    /// The checkpoint's durable JSON form.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Call => json!({ "phase": "call" }),
            Self::Execute { arguments, replay } => json!({
                "phase": "execute",
                "arguments": arguments,
                "replay": replay_name(*replay),
            }),
        }
    }

    /// Parse a stored checkpoint. Anything unrecognized is [`Self::Call`], so
    /// the call phase re-resolves rather than faults.
    #[must_use]
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::Call;
        };
        if object.get("phase").and_then(Value::as_str) != Some("execute") {
            return Self::Call;
        }
        let arguments = object
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let replay = match object.get("replay").and_then(Value::as_str) {
            Some("safe") => ReplayPolicy::Safe,
            _ => ReplayPolicy::Unsafe,
        };
        Self::Execute { arguments, replay }
    }

    /// The phase name this checkpoint runs.
    #[must_use]
    pub fn phase(&self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Execute { .. } => "execute",
        }
    }
}

fn replay_name(replay: ReplayPolicy) -> &'static str {
    match replay {
        ReplayPolicy::Safe => "safe",
        ReplayPolicy::Unsafe => "unsafe",
    }
}

/// A model-issued call's result is its transcript entry; a nested call's result
/// lives in its caller's nested-call family member, so the receipt stays small.
///
/// A version-1 task that was already holding its outcome as `completing` when
/// the Harness upgraded finishes with a version-1 result, `{ entryId, control? }`
/// without `kind`; [`ToolTaskResult::from_value`] reads that as
/// [`Self::Model`].
#[derive(Clone, Debug, PartialEq)]
pub enum ToolTaskResult {
    /// A model-issued call, settled as a `pi.tool-result` entry.
    Model {
        /// The appended result entry.
        entry_id: EntryId,
        /// Post-tools controls the result requested.
        control: Option<ToolControl>,
    },
    /// A nested call; its result is in the caller's family member.
    Nested,
}

impl ToolTaskResult {
    /// Parse a stored result, accepting the version-1 shape without `kind`.
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        match object.get("kind").and_then(Value::as_str) {
            Some("nested") => Some(Self::Nested),
            Some("model") | None => Some(Self::Model {
                entry_id: EntryId::from_raw(object.get("entryId").and_then(Value::as_i64)?),
                control: object
                    .get("control")
                    .cloned()
                    .and_then(|control| serde_json::from_value(control).ok()),
            }),
            Some(_) => None,
        }
    }

    /// Render the result for the durable record.
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Model { entry_id, control } => {
                let mut value = json!({ "kind": "model", "entryId": entry_id.as_i64() });
                if let Some(control) = control {
                    if let Ok(control) = serde_json::to_value(control) {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("control".to_owned(), control);
                        }
                    }
                }
                value
            }
            Self::Nested => json!({ "kind": "nested" }),
        }
    }

    /// The result entry of a model-issued call, if this is one.
    #[must_use]
    pub fn entry_id(&self) -> Option<EntryId> {
        match self {
            Self::Model { entry_id, .. } => Some(*entry_id),
            Self::Nested => None,
        }
    }

    /// The post-tools controls of a model-issued call, if any.
    #[must_use]
    pub fn control(&self) -> Option<&ToolControl> {
        match self {
            Self::Model { control, .. } => control.as_ref(),
            Self::Nested => None,
        }
    }
}

/// Post-tools controls a tool result may request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolControl {
    /// Tools the round's results ask to add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_tools: Option<Vec<String>>,
    /// End the run without another model request when every result of the
    /// round sets it to `true`; `false` is a no-op.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
    /// Hand the run to this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
}

impl ToolControl {
    /// A control that adds tools.
    #[must_use]
    pub fn with_add_tools(tools: Vec<String>) -> Self {
        Self {
            add_tools: Some(tools),
            ..Self::default()
        }
    }

    /// A control that terminates the run.
    #[must_use]
    pub fn terminate() -> Self {
        Self {
            terminate: Some(true),
            ..Self::default()
        }
    }
}

/// A remark about a call for the model and the UI, such as truncation or a
/// spill path; never part of the tool's data.
///
/// This is the same value `pi.live` carries; re-exported so every harness
/// surface names one type.
pub use crate::harness::live::ToolDiagnostic;

// ─── Nested-call document family ────────────────────────────────────────────

/// One nested call of a running tool: its task, and once it ended, its result.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedCallState {
    /// The call's tool task; absent only inside the commit that creates the
    /// call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    /// Exactly what `execute_tool()` returns; absent while running, and for a
    /// call the scheduler faulted or orphaned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// The nested calls of a tool call: a task-scoped family of the calling task,
/// keyed by the nested call's key.
///
/// A rerun therefore finds the calls it already made, and the caller reads each
/// result. One document per call, so no commit rewrites the others. Retires
/// with the caller.
#[must_use]
pub fn nested_call_definition() -> AnyDocFamilyDefinition {
    use crate::documents::{DocCheckpointWhen, DocCheckpointWhenExt as _};
    CommonDocDefinition::task(NESTED_CALL_KIND, NESTED_CALL_VERSION)
        .expect("the pi.tool.nested-call definition version is valid")
        .behaviour_family(JsonObject::new, None, DocCheckpointWhen::never())
}

/// The identity form of [`nested_call_definition`], as staging needs it.
#[must_use]
pub fn nested_call_identity() -> DocFamilyDefinition {
    DocFamilyDefinition::task(NESTED_CALL_KIND, NESTED_CALL_VERSION)
        .expect("the pi.tool.nested-call definition version is valid")
}

/// The address of nested call `key` of caller `parent`.
pub fn nested_call_address(parent: TaskId, key: &str) -> Result<ResolvedAddress, String> {
    ResolvedAddress::new(
        NESTED_CALL_KIND,
        DocumentSemantics::Task,
        Some(DocOwner::Task(parent)),
        Some(key.to_owned()),
    )
    .map_err(|error| error.to_string())
}

// ─── Tool results ───────────────────────────────────────────────────────────

/// What a tool returns, on three channels: `output` for the model,
/// `structured_output` for programs, and `details` for UIs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionResult {
    /// For the model. Empty: the retained `output()` text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<ContentBlock>,
    /// For programs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    /// Whether the call failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// For UIs; absent: the last `details()` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Added after those recorded through `api.diagnostic()`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ToolDiagnostic>,
    /// Spend of the execution itself, such as a model call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Post-tools controls; only a model-issued call applies them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ToolControl>,
}

impl ToolExecutionResult {
    /// A successful result from model-facing text.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            output: vec![ContentBlock::Text(TextContent {
                text: text.into(),
                text_signature: None,
            })],
            ..Self::default()
        }
    }

    /// A successful result with a structured value for programs.
    #[must_use]
    pub fn structured(value: Value) -> Self {
        Self {
            structured_output: Some(value),
            ..Self::default()
        }
    }

    /// Whether this result is an error.
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.is_error.unwrap_or(false)
    }

    /// The text items of the output, joined with newlines.
    #[must_use]
    pub fn output_text(&self) -> String {
        self.output
            .iter()
            .filter_map(|item| match item {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Result of a nested call, as `execute_tool()` returns it.
///
/// Programs read `structured_output`; the output for the model is not kept, and
/// `control` does not apply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolExecutionResult {
    /// The nested call's tool task.
    pub task_id: TaskId,
    /// The tool's value for programs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    /// Whether the call failed.
    pub is_error: bool,
    /// UI details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// What went wrong, or remarks about the call.
    pub diagnostics: Vec<ToolDiagnostic>,
    /// The call's spend, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Execution time of the attempt that produced the result; absent when it
    /// never executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl NestedToolExecutionResult {
    /// A failed nested result with one diagnostic.
    #[must_use]
    pub fn error(task_id: TaskId, diagnostic: ToolDiagnostic) -> Self {
        Self {
            task_id,
            structured_output: None,
            is_error: true,
            details: None,
            diagnostics: vec![diagnostic],
            usage: None,
            duration_ms: None,
        }
    }
}

/// An error result the Harness writes itself: no content and one `error`
/// diagnostic with `code`.
#[must_use]
pub fn harness_error(code: &str, message: impl Into<String>) -> ToolExecutionResult {
    ToolExecutionResult {
        output: Vec::new(),
        structured_output: None,
        is_error: Some(true),
        details: None,
        diagnostics: vec![tool_diagnostic(code, message)],
        usage: None,
        control: None,
    }
}

/// One `error`-severity diagnostic.
#[must_use]
pub fn tool_diagnostic(code: &str, message: impl Into<String>) -> ToolDiagnostic {
    ToolDiagnostic {
        severity: "error".to_owned(),
        message: message.into(),
        code: Some(code.to_owned()),
    }
}

/// The Harness's truncation diagnostic; `retain` is unknown when rebuilt from a
/// slot after recovery.
#[must_use]
pub fn truncated_diagnostic(
    dropped_bytes: u64,
    dropped_lines: u64,
    retain: Option<Retain>,
) -> ToolDiagnostic {
    let kept = match retain {
        None => String::new(),
        Some(Retain::Head) => " to its beginning".to_owned(),
        Some(Retain::Tail) => " to its end".to_owned(),
    };
    ToolDiagnostic {
        severity: "warn".to_owned(),
        message: format!(
            "Output truncated{kept}: {dropped_lines} lines, {dropped_bytes} bytes dropped"
        ),
        code: Some("truncated".to_owned()),
    }
}

/// Build an error result from a slot's durable partial output, details, and
/// diagnostics.
#[must_use]
pub fn from_slot(slot: Option<&SlotProgress>, code: &str, message: &str) -> ToolExecutionResult {
    let mut diagnostics = slot
        .and_then(|slot| slot.diagnostics.clone())
        .unwrap_or_default();
    let dropped_bytes = slot.and_then(|slot| slot.dropped_bytes).unwrap_or(0);
    if dropped_bytes > 0 {
        diagnostics.push(truncated_diagnostic(
            dropped_bytes,
            slot.and_then(|slot| slot.dropped_lines).unwrap_or(0),
            None,
        ));
    }
    diagnostics.push(tool_diagnostic(code, message));
    let output = match slot.and_then(|slot| slot.output.as_deref()) {
        None | Some("") => Vec::new(),
        Some(text) => vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
    };
    ToolExecutionResult {
        output,
        structured_output: None,
        is_error: Some(true),
        details: slot.and_then(|slot| slot.details.clone()),
        diagnostics,
        usage: None,
        control: None,
    }
}

mod output_limits;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use output_limits::*;
mod documents;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use documents::*;
mod host;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use host::*;
mod task;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use task::*;
