use super::*;

/// Registered task name (spec §8.3).
pub const GENERATION_TASK_NAME: &str = "pi.generation";
/// Definition version.
pub const GENERATION_VERSION: i64 = 1;
/// The tool task kind the `tools` phase creates (upstream `ToolTask`).
pub const TOOL_TASK_NAME: &str = "pi.tool";
/// The compaction task kind preparation creates (upstream `CompactionTask`).
pub const COMPACTION_TASK_NAME: &str = compaction::COMPACTION_TASK_NAME;
/// Default deferred poll interval (upstream `DEFAULT_POLL_AFTER_MS`).
pub const DEFAULT_POLL_AFTER_MS: i64 = 5_000;
/// Settlement reason of an input the run's reset cut before an answer.
pub const REASON_RESET: &str = "reset";

/// Future returned by the harness seams (the same shape as `task::BoxFuture`).
pub type HarnessFuture<'a, T> =
    Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

/// Future returned by a hook that cannot fail.
pub type HookFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One conversation document the generation task reads or writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentKind {
    /// `pi.live`: run control and generation/tool presentation.
    Live,
    /// `pi.inbox`: queued submissions waiting for a boundary.
    Inbox,
    /// `pi.agent`: model, thinking level, tools, sections, instructions.
    Agent,
    /// `pi.usage`: the conversation's spend ledger.
    Usage,
    /// `pi.provider`: the provider session id.
    Provider,
}

impl DocumentKind {
    /// The persisted kind string.
    #[must_use]
    pub fn kind(self) -> &'static str {
        match self {
            Self::Live => "pi.live",
            Self::Inbox => "pi.inbox",
            Self::Agent => "pi.agent",
            Self::Usage => "pi.usage",
            Self::Provider => "pi.provider",
        }
    }
}

// ─── Checkpoint ─────────────────────────────────────────────────────────────

/// The durable state of one generation attempt.
///
/// Wire shape is upstream's: internally tagged on `phase`, camelCase fields
/// (`thinkingLevel`, `streamOptions`, `pollAt`, ...).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub enum GenerationCheckpoint {
    /// Render the prompt and tool loadout, then build the request.
    #[serde(rename_all = "camelCase")]
    Prepare {
        /// Attempt number, starting at one.
        attempt: i64,
        /// The blocking compaction this generation waits for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compacted: Option<TaskId>,
        /// Overflow text of the compaction that started `compacted`; checked
        /// once when `prepare` resumes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overflow: Option<String>,
        /// Set when the blocking threshold started `compacted`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        threshold: Option<bool>,
    },
    /// Send the request with the pinned model, thinking level and options.
    #[serde(rename_all = "camelCase")]
    Request {
        /// Attempt number.
        attempt: i64,
        /// The compaction this attempt waited for, carried into classification.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compacted: Option<TaskId>,
        /// Provider/model of the request.
        model: ModelRef,
        /// Thinking level of the request.
        thinking_level: ThinkingLevel,
        /// Settings request options, pinned at preparation.
        stream_options: ConversationStreamOptions,
        /// Newest entry included in the request.
        cutoff: EntryId,
    },
    /// Durable backoff before the next attempt.
    Retry {
        /// Attempt number.
        attempt: i64,
        /// The compaction this attempt waited for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compacted: Option<TaskId>,
        /// Harness-clock milliseconds at which the next attempt is eligible.
        until: i64,
    },
    /// The provider deferred the response; wake and fetch it at `pollAt`.
    #[serde(rename_all = "camelCase")]
    Poll {
        /// Attempt number.
        attempt: i64,
        /// The compaction this attempt waited for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compacted: Option<TaskId>,
        /// Provider/model of the request.
        model: ModelRef,
        /// Newest entry included in the request.
        cutoff: EntryId,
        /// Provider-side deferred handle.
        handle: DeferredHandle,
        /// Harness-clock milliseconds of the next poll.
        poll_at: i64,
    },
    /// Waiting on the round's tool tasks, which the generation owns.
    Tools {
        /// The tool-calling answer.
        assistant: EntryId,
        /// Tool tasks created so far, in call order.
        #[serde(default)]
        tools: Vec<TaskId>,
        /// Calls of a sequential round not started yet, in call order.
        #[serde(default)]
        pending: Vec<String>,
    },
}

impl GenerationCheckpoint {
    /// The phase name of this checkpoint.
    #[must_use]
    pub fn phase(&self) -> &'static str {
        match self {
            Self::Prepare { .. } => "prepare",
            Self::Request { .. } => "request",
            Self::Retry { .. } => "retry",
            Self::Poll { .. } => "poll",
            Self::Tools { .. } => "tools",
        }
    }

    /// The compaction this checkpoint waits for, if any.
    #[must_use]
    pub fn compaction_child(&self) -> Option<TaskId> {
        match self {
            Self::Prepare { compacted, .. }
            | Self::Request { compacted, .. }
            | Self::Retry { compacted, .. }
            | Self::Poll { compacted, .. } => *compacted,
            Self::Tools { .. } => None,
        }
    }
}

/// A new generation starts at `prepare`, attempt one.
#[must_use]
pub fn initial_checkpoint() -> Value {
    json!({ "phase": "prepare", "attempt": 1 })
}

/// Parse a running task's checkpoint.
///
/// An unreadable checkpoint is a broken record (a version mismatch without a
/// migration); upstream throws, and so does the port — the scheduler catches
/// the panic and settles the task `faulted`.
pub(crate) fn checkpoint_of(task: &RunningTask) -> GenerationCheckpoint {
    serde_json::from_value(task.checkpoint.clone()).unwrap_or_else(|error| {
        panic!(
            "task {} has an unreadable pi.generation checkpoint: {error}",
            task.id
        )
    })
}

pub(crate) fn checkpoint_value(checkpoint: &GenerationCheckpoint) -> Value {
    serde_json::to_value(checkpoint).expect("a generation checkpoint is JSON-serializable")
}

/// Serialize a checkpoint into the `Value` a next state carries.
pub(crate) fn next_running(checkpoint: GenerationCheckpoint) -> NextTaskState {
    NextTaskState::Running {
        checkpoint: checkpoint_value(&checkpoint),
    }
}
