//! Headless agent session facade: provider registry + tools + session
//! storage + compaction + the agent loop, combined into one embeddable
//! API (the equivalent of upstream `AgentSession`).
//!
//! The facade never depends on the TUI and never reads `~/.pi` configuration
//! itself: the caller (an embedder, the RPC host, or a test) supplies the
//! [`ProviderRegistry`], [`Model`], tool registry, and optional
//! [`SessionManager`].  Each [`AgentSession::prompt`] run assembles the
//! context from session storage (or an in-memory transcript for ephemeral
//! sessions), drives [`crate::agent::agent_loop::run_with_options`] with the
//! steering/follow-up inboxes and the compaction hook, and appends the
//! produced assistant and tool-result messages back to session storage.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, Notify};

use crate::agent::agent_loop::{
    self, AgentEvent, AgentEventInterest, CompactionFn, EventStreamFn, FinishTurnAction,
    FinishTurnContext, FinishTurnHook, FollowUpFn, LoopDeps, LoopOptions, PrepareNextTurnUpdate,
    PrepareRequestHook, ProviderRequest,
};
use crate::agent::tool_execution::ToolRegistry;
use crate::agent::tool_scheduler::{ToolScheduler, ToolSchedulerConfig};
use crate::ai::provider::ProviderRegistry;
use crate::ai::providers::{DynamicProviderConfig, RegisterDynamicProviderShared};
use crate::compaction::{self, CompactionConfig, CompactionResult, CompleteFn};
use crate::config::settings::{
    FollowUpMode, PerformanceProfile, PerformanceSettings, SettingsManager, SteeringMode,
};
use crate::extensions::{ExtensionConfig, ExtensionHandle, Notification, SessionContextSnapshot};
use crate::plugins::PluginHost;
use crate::session_manager::projection::custom_message_text;
use crate::session_manager::{FileEntry, SessionManager};
use pir_ai_types::event_stream::AssistantMessageEventStream;
use pir_ai_types::{
    AbortSignal, AssistantMessage, ContentBlock, Context, Message, Model, StopReason,
    StreamOptions, TextContent, ThinkingLevel, UserMessage, UserRole,
};

/// Event listener for [`AgentEvent`] values (re-exported from the loop).
pub type EventHandler = agent_loop::EventHandler;
// Crate-visible: print mode (coding_agent/print.rs) builds the same registry /
// delivery / follow-up channel this module installs on an `AgentSession` and
// owns its own instance for the one-shot host (`PrintBackground`).
pub mod background;
pub(crate) mod bash;
mod build;
mod cache_warm;
// The compaction glue (`compact.rs`, 2k lines of `impl AgentSession`). It is
// not a package boundary — it names the whole `AgentSession` struct — so it
// stays in the engine while the algorithms it drives live in `pir-session`.
// Both are always compiled: `compaction` shares the `session` switch, because
// the glue is too entangled with the prompt loop to stub independently (see
// docs/crate-extraction.md for the measured 44-site coupling).
mod compact;
// Compaction JSON wire shapes: pure serializers split out of the `impl
// AgentSession` module so that module owns only session behaviour.
mod compact_wire;
// The two settings adapters every host resolves (`threshold_model_for`,
// `settings_compaction_config`) name engine-only types, so they live here
// rather than in `pir-session`.
mod compaction_settings;
pub use compaction_settings::{settings_compaction_config, threshold_model_for};
mod diagnostics;
mod events;
// The raw-entry fork-point walk shared by the RPC handler and the phone
// passthrough (`get_fork_messages`), so the two hosts cannot drift apart on
// what counts as a fork point (see the module docs). Gated like its two
// consumers: neither host exists in a slim build.
#[cfg(any(feature = "rpc", feature = "phone"))]
mod fork_points;
#[cfg(any(feature = "rpc", feature = "phone"))]
pub(crate) use fork_points::fork_messages;
#[cfg(feature = "extensions")]
pub mod ext_session_ops;
mod inbox;
mod mcp_reach;
mod models;
/// Native extension host interface: typed/cancellable session replacement and
/// floating custom overlays (`NativeSessionHost`).
pub mod native_host;
pub use models::cycle_index;
pub use models::scoped_cycle_target;
mod notifications;
// The print host builds its own session-event subscriber list
// (`coding_agent::print::background`) and addresses the handle through this
// re-export; every other module names the type via `notifications::`.
#[cfg(feature = "print")]
pub(crate) use notifications::SessionEventHandlers;
mod prompt_tools;
pub(crate) use prompt_tools::{declared_tool_infos, rust_hidden_declarations};
// The only consumer is print mode's plugin session-event bridge
// (`coding_agent::print`, itself `feature = "print"`).
#[cfg(feature = "print")]
pub(crate) use notifications::dispatch_session_event_to_plugins;
pub mod phone_child;
mod prompt_input;
mod prompt_loop;
mod providers;
mod queue;
mod runtime_loader;
mod session_commands;
/// Incremental tree/projection snapshot caches. `#[doc(hidden)] pub`: the
/// unit suite in `tests/suites/agent_session_units.rs` asserts the cached
/// render/splice byte-identity against the stock serializers, and the items
/// it needs carry their own `#[doc(hidden)]` seams.
#[doc(hidden)]
pub mod session_ctx;
mod session_store;
mod settle;
#[doc(hidden)]
pub use settle::PersistLedger;
mod stats;
// The SDK's paged-prefix fold reuses the per-message/per-usage accounting so
// there is one stats implementation (see `sdk::agent`'s `fold_entry_stats`).
// Gated on `sdk`: without the facade nothing else reaches these.
#[cfg(feature = "sdk")]
pub(crate) use stats::{add_stored_message_to_stats, add_usage_to_stats};
// `settings.images.blockImages` request filtering (upstream
// `convertToLlmWithBlockImages`): shared by the session and print hosts.
// `#[doc(hidden)] pub`: the unit suite pins the pure transform.
#[doc(hidden)]
pub mod block_images;
mod stream;
mod tool_repair;
mod tools;
mod transcript;

// Crate-visible print-host seams: the sole consumer is `coding_agent/print.rs`
// (print mode drives the agent loop without an `AgentSession`). Gated on the
// `print` feature so a minimal SDK embed does not import them as dead code, and
// — for the compaction pair — on `compaction` as well: the print host's
// compaction loop is itself behind that feature.
pub(crate) use compact::persist_failed_summarization_usage;
#[cfg(feature = "print")]
pub(crate) use compact::{dispatch_before_compact, BeforeCompactDecision, BeforeCompactDispatch};
#[cfg(feature = "print")]
pub(crate) use notifications::drain_extension_notifications;
#[cfg(feature = "print")]
pub(crate) use prompt_input::transform_prompt_input;
#[cfg(feature = "print")]
pub(crate) use prompt_loop::{
    dispatch_before_agent_start_with_rules, project_optional_session_messages_off_thread,
    BeforeAgentStartDispatch,
};
#[cfg(feature = "print")]
pub(crate) use session_ctx::dispatch_resources_discover_event;
#[cfg(feature = "print")]
pub(crate) use settle::{
    dispatch_agent_before_settle_boundary, dispatch_turn_end_boundary, emit_session_compact_failed,
    emit_session_compact_success, BoundarySession,
};
#[cfg(feature = "print")]
pub(crate) use stream::provider_stream_event_hook;
#[cfg(feature = "print")]
pub(crate) use tool_repair::host_tool_repair_hook;
#[cfg(feature = "print")]
pub(crate) use tools::extension_tool_update_channel;

/// Result of the shared `input` dispatcher exposed to the print host.
///
/// The dispatcher itself lives in `prompt_input` (module-private so the
/// `AgentSession` contract stays the only public surface); this facade-level
/// wrapper lets `coding_agent/print.rs` reuse the exact same payload and image
/// parsing without touching the module's visibility.
#[cfg(feature = "print")]
pub enum PrintPromptInputAction {
    Continue {
        text: String,
        images: Vec<ContentBlock>,
    },
    Handled,
}

#[cfg(feature = "print")]
pub async fn dispatch_print_prompt_input(
    plugins: &PluginHost,
    text: &str,
    images: Vec<ContentBlock>,
    source: &str,
    streaming_behavior: Option<&str>,
) -> PrintPromptInputAction {
    match prompt_input::dispatch_prompt_input(plugins, text, images, source, streaming_behavior)
        .await
    {
        prompt_input::PromptInputAction::Continue(transform) => PrintPromptInputAction::Continue {
            text: transform.text,
            images: transform.images,
        },
        prompt_input::PromptInputAction::Handled => PrintPromptInputAction::Handled,
    }
}

/// Whether the print host's background-completion follow-up queue holds a
/// frame (the `pending_messages` half of `context.canContinue` for
/// `turn_end` / `agent_before_settle`; print's only queued-message source).
#[cfg(feature = "print")]
pub(crate) async fn background_follow_up_pending(
    channel: &background::BackgroundFollowUpChannel,
) -> bool {
    !channel.inbox().peek().await.is_empty()
}

pub use background::BackgroundCallStatus;
#[doc(hidden)]
pub use background::FollowUpQueueProbe;
pub use bash::BashResult;
// Test seams for the out-of-loop shell: the entry point plus the bounded-drain
// windows are private to `agent_session`, and the callers are the crate's
// integration tests (`crates/pir-core/tests/agent_session_shell_drain.rs`).
#[doc(hidden)]
pub use bash::{
    back_to_utf8_boundary_for_tests, run_shell_command_for_tests,
    set_shell_exit_drain_windows_for_tests,
};
#[doc(hidden)]
pub use build::plugin_services::wait_for_claim_change_for_tests;
pub use events::{
    agent_event_to_json, entry_appended_wire_builds, registry_event_stream,
    reset_entry_appended_wire_builds, session_event_to_json, to_session_event_line, SessionEvent,
    SessionEventHandler, SessionEventInterest, SummarizationRetrySource,
};
pub use models::{
    clamp_starting_thinking_level_for_model, resolve_starting_thinking_level,
    resolve_starting_thinking_level_for_model, supported_thinking_levels, ModelCycle,
};
pub use native_host::{
    native_session_host, NativeCapability, NativeHostError, NativeHostFuture, NativeOverlayFactory,
    NativeSessionAction, NativeSessionHost, SessionReplacement,
};
pub use notifications::drain_extension_notifications_pub;
#[doc(hidden)]
pub use prompt_loop::ephemeral_trim_notice;
#[doc(hidden)]
pub use prompt_loop::trim_ephemeral_history;
#[doc(hidden)]
pub use prompt_loop::EphemeralTrim;
pub use prompt_loop::PromptPreflight;
pub use prompt_loop::RunAdmission;
#[cfg(feature = "sdk")]
pub(crate) use prompt_loop::SessionBusyError;
pub use prompt_loop::{EPHEMERAL_HISTORY_MAX_MESSAGES, EPHEMERAL_HISTORY_MAX_TOKENS};
pub use providers::serialize_scoped_models;
pub use queue::ClearedQueue;
#[cfg(feature = "subagent")]
pub(crate) use runtime_loader::partition_cached_extension_failures;
pub use runtime_loader::{
    adopt_pre_trust_extension_runtime, apply_cli_extension_flags, discard_extension_runtime,
    dispatch_project_trust, dispatch_project_trust_in, dispatch_user_bash,
    dispatch_user_bash_with_host, extension_config_matches_for_handoff, load_extension_runtime,
    load_extension_runtime_bootstrap, load_extension_runtime_strict,
    load_extension_runtime_strict_with_catalog, load_extension_runtime_with_catalog,
    stash_validated_extension_runtime, CliExtensionFlagDiagnostic, ModelCatalog,
};
pub use session_commands::{
    apply_session_command_to_storage, commit_navigation_to_storage, generate_navigation_summary,
    prepare_session_command_to_storage, print_session_switch_is_queued,
    record_session_command_action, take_session_command_actions, take_session_command_actions_for,
    NavigateSummaryBinding, NavigateSummaryOutcome, PreparedNavigateTree, SessionCommandAction,
    SessionCommandActionEntry, SessionCommandStep, SessionOrigin, SessionReloadOutcome,
    SlashCommandResult,
};
#[doc(hidden)]
pub use session_ctx::{fragment_cache_stats_for_test, reset_fragment_cache_stats_for_test};
pub use session_store::{ForkEntryOutcome, ForkPosition};
pub use stats::{compute_cache_waste, usage_cost_breakdown, CacheWasteTotals, UsageCostEntry};
// Test seam for the cache-waste overflow guard (caller:
// `crates/pir-core/tests/agent_session_cache_waste.rs`).
#[doc(hidden)]
pub use stats::prompt_tokens_saturating_for_tests;

// Internal cross-submodule helpers: re-exported (privately) so every child
// module of this facade reaches them through `use super::*`.
use bash::PendingBashRecord;
pub(crate) use compact::{compaction_details, compaction_result_wire};
// Test seams for the manual-compaction claim→install cancel window (caller:
// `crates/pir-core/tests/agent_session_compact_cancel.rs`).
#[doc(hidden)]
pub use compact::{install_compaction_signal_for_tests, record_compaction_cancel_for_tests};
use events::{emit_session_event_to, CompactionRunGuard};
use inbox::Inbox;
use models::parse_thinking_level;
use notifications::{
    content_text, emit_plugin_event, emit_plugin_event_in_place, report_plugin_diagnostic,
};
use prompt_input::{transform_prompt_input_host, PromptInputTransform};
use providers::restore_session_virtual_models;
// Hosts that resolve a resumed session's recorded model BEFORE the constructor
// runs (the SDK builder, `Agent::attach_session`, the server's lazy rebuild)
// restore the branch's virtual registrations through this seam, then use the
// returned declared keys to tell an unresolvable virtual id from a stale
// physical one. Only those two hosts need it, so the bare core omits it.
#[cfg(any(feature = "sdk", feature = "server"))]
pub(crate) use providers::restore_virtual_models_from;
pub use queue::QueuedImageDelivery;
use queue::{follow_up_fn, steering_fn};
use runtime_loader::load_settings_for;
// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configuration for [`AgentSession::new`].
pub struct AgentSessionConfig {
    /// Provider registry used for streaming and (compaction) completion calls.
    pub provider_registry: Arc<ProviderRegistry>,
    /// The model to drive. The facade never consults `~/.pi` configuration.
    pub model: Model,
    /// Explicit API key override; `None` lets keyless providers work as-is.
    ///
    /// The key is scoped to THIS model's provider (`model.provider`): the
    /// session never sends it to a provider selected later by
    /// [`AgentSession::set_model`], which resolves that provider's own
    /// credential instead (upstream `--api-key` / models.json `apiKey`
    /// semantics).
    pub api_key: Option<String>,
    /// Requested thinking level (emitted as reasoning effort where supported).
    pub thinking: ThinkingLevel,
    /// Tools available to the model.
    pub tools: ToolRegistry,
    /// Session storage; `None` keeps the transcript in memory only.
    pub session: Option<SessionManager>,
    /// Automatic compaction settings; `None` disables compaction.
    pub compaction: Option<CompactionConfig>,
    /// Maximum number of loop turns per prompt.
    pub max_turns: usize,
    /// Opt-in performance profile and limits. `Default` is balanced and keeps
    /// every historical behavior; CLI/TUI hosts pass the resolved settings.
    pub performance: PerformanceSettings,
    /// Optional system prompt prepended to every request.
    pub system_prompt: Option<String>,
    /// Working directory supplied to tool executions (default: process cwd).
    pub cwd: Option<PathBuf>,
    /// Optional stream override (embedder/test hook); when set it replaces the
    /// registry-based stream and supplies full stream lifecycle events.
    pub event_stream: Option<SharedEventStreamFn>,
    /// Optional JS extension runtime. When present, its tools are merged into
    /// the registry (including tools registered by `session_start`) and the
    /// `session_start`, `input`, `tool_call`, and `tool_result` extension
    /// events are dispatched around prompt runs.
    pub extensions: Option<crate::extensions::ExtensionHandle>,
    /// Resolved tool selection (`--tools` / `--exclude-tools` /
    /// `settings.defaultTools`, upstream settings-manager semantics; only `*`
    /// is a wildcard — `?` is literal and matching is case-sensitive, see
    /// `tool_pattern_matches`). When set it is the ACTIVE override (the F12
    /// rule): the registry is NOT filtered, so every registered tool stays
    /// registered and callable (codemode/deferred scripts, transcript-restored
    /// names), while `defaultActive: false` tools (e.g. `powershell`) activate
    /// exactly when the selection names them. MCP tools the allowlist keeps are
    /// already part of the resolved selection.
    pub tool_selection: Option<crate::coding_agent::ToolSelection>,
    /// Explicit override for the "parallel phone child" flag
    /// (`PI_PHONE_CHILD=1`, see [`AgentSession::is_phone_child`]).
    ///
    /// `None` (every host path) reads the process environment once at build,
    /// exactly as before: the phone pool spawns each child with the variable
    /// set. An embedder or a test that constructs a child session in-process
    /// states the flag here instead of mutating the process environment, which
    /// would decide the flag for every other session built concurrently.
    pub phone_child: Option<bool>,
}

/// Sharable stream override: same shape as the loop's [`EventStreamFn`] but
/// wrapped in an `Arc` so a session can hand it to every prompt run. Receives
/// the loop's [`ProviderRequest`] (context plus the runtime model/thinking
/// level, both possibly replaced by a `prepare_request` hook).
pub type SharedEventStreamFn = Arc<
    dyn Fn(ProviderRequest) -> agent_loop::BoxFuture<'static, AssistantMessageEventStream>
        + Send
        + Sync,
>;

/// Projection snapshot handed to the compaction hook: the prompt-start
/// per-entry METADATA (source entry + contributed message count) and the leaf
/// path metadata. It carries no messages: the hook slices the live context it
/// is handed ([`compaction::projection_cut_refs`]), so the snapshot
/// costs a handful of bytes per entry instead of a copy of the conversation.
///
/// The path side is [`compaction::PathEntryShared`] (PIR-BIN-096): the hook
/// reads id equality plus the two entry-kind flags only, so the snapshot holds
/// the session's shared entry handles — a refcount bump per path entry — and
/// never clones an id `String`.
pub type ProjectionSnapshot = (
    Arc<Vec<compaction::ProjectionEntryMeta>>,
    Arc<Vec<compaction::PathEntryShared>>,
);

/// Write-on-replace snapshot of the ephemeral transcript (upstream keeps one
/// message array too): read paths clone the `Arc` (zero copy) and writers
/// copy-on-write via [`Arc::make_mut`] or replace the slot wholesale, so a
/// read never deep-copies the message vector.
type HistorySnapshot = Arc<Vec<Message>>;

/// Cached merged-registry entry: the plugin host's registry-definition
/// generation it was built from, the `setActiveTools` override in effect, the
/// cumulative materialization count (test/observability seam), and the built
/// registry.
///
/// The generation moves on every host registry rebuild, so a same-name
/// definition change (an MCP description/schema update, a JS re-registration)
/// invalidates the entry without cloning any tool definitions on the
/// cache-hit path.
type MergedRegistryCache = (u64, Option<Vec<String>>, u64, Arc<ToolRegistry>);

/// Snapshot-lite of the live session state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionSnapshot {
    /// Model id currently in use.
    pub model: String,
    /// Provider id currently in use.
    pub provider: String,
    /// Requested thinking level.
    pub thinking: ThinkingLevel,
    /// Turns executed since the session was created.
    pub turns: usize,
    /// Total tokens reported by assistant usage records so far.
    pub tokens: u64,
    /// Whether a prompt run is currently in flight.
    pub streaming: bool,
    /// Session file id, when persisted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Session file path, when persisted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_path: Option<String>,
    /// Whether the ephemeral-history cap has dropped messages from this
    /// store-less session (PIR-BIN-075). Always `false` for a persisted
    /// session. Serialized as `historyTrimmed` only when `true`, so a session
    /// that never trimmed keeps the exact pre-fix wire shape.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub history_trimmed: bool,
    /// The cumulative number of OLDEST messages the ephemeral-history cap
    /// dropped (the count behind [`Self::history_trimmed`]). Serialized as
    /// `historyDroppedMessages` only when non-zero.
    #[serde(skip_serializing_if = "is_zero")]
    pub history_dropped_messages: usize,
}

/// `serde` skip predicate: omit a zero counter from the wire snapshot.
fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// How an input (prompt/steer/follow-up) was or would be disposed of by an
/// [`AgentSession`] (upstream `PromptDisposition` / `QueuedInputDisposition`,
/// agent-session.ts:310-311; serialized as the RPC `data.disposition` wire
/// string). Upstream has no `dropped` value: a rejected input (e.g. an
/// extension-command queue attempt) raises a plain error instead, so the
/// former `Dropped` variant is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Disposition {
    /// The input started (or would start) a prompt run — wire value
    /// `"started"` (upstream `prompt()` preflight, agent-session.ts:2109).
    Started,
    /// The input was consumed and will be delivered immediately (upstream
    /// `QueuedInputDisposition "handled"`): steer/follow-up while the agent
    /// is idle.
    Handled,
    /// The input was queued for delivery during the current or next run —
    /// wire value `"queued"` (upstream `_queueUserInput`).
    Queued,
}

/// Queue drain policy applied to the steering/follow-up queues (upstream
/// `QueueMode`); see [`AgentSession::steering_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueMode {
    /// Deliver every queued message on the next poll (upstream `"all"`).
    All,
    /// Deliver exactly one queued message per turn (upstream
    /// `"one-at-a-time"`, the default).
    OneAtATime,
}

/// The session's run/compaction claim: at most ONE owner at a time, taken by
/// a compare-exchange from [`SESSION_IDLE`] — the mutual exclusion itself, so
/// the busy state is exact (a run can never start mid-compaction, and a
/// manual compaction can never start mid-run). Runs release the claim through
/// their RAII guard ([`prompt_loop::SessionStreamingGuard`]) and manual
/// compactions through theirs (`compact::ManualCompactionClaim`); every
/// release wakes [`AgentSession::idle_notify`] waiters.
///
/// `IDLE`/`RUNNING` are crate-visible because the print host owns a private
/// claim flag of the same shape: `background::BackgroundDelivery` gates the
/// live follow-up injection on exactly `SESSION_RUNNING`, and print flips its
/// own flag around each prompt run (there is no compaction state to model).
pub const SESSION_IDLE: u8 = 0;
/// A prompt run owns the session (upstream `_isAgentRunActive`);
/// [`AgentSession::is_streaming`] reports exactly this state.
pub const SESSION_RUNNING: u8 = 1;
/// Test mirror of [`SESSION_IDLE`] for the event-driven claim-wait regression.
#[doc(hidden)]
pub const SESSION_IDLE_STATE_FOR_TESTS: u8 = SESSION_IDLE;
/// Test mirror of [`SESSION_RUNNING`] for the event-driven claim-wait regression.
#[doc(hidden)]
pub const SESSION_RUNNING_STATE_FOR_TESTS: u8 = SESSION_RUNNING;
/// A manual compaction owns the session (upstream's armed
/// `_compactionAbortController`, which makes `isCompacting` true and refuses
/// new prompts).
const SESSION_COMPACTING: u8 = 2;

/// Token/cost/message totals over the whole session (upstream `SessionStats`,
/// the `get_session_stats` RPC payload). Aggregated over every session entry,
/// including history that compaction removed, so the totals reflect what was
/// actually billed.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    /// Session file path, when persisted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    /// Session id.
    pub session_id: String,
    /// User messages in the transcript.
    pub user_messages: usize,
    /// Assistant messages in the transcript.
    pub assistant_messages: usize,
    /// Tool calls issued by assistant messages.
    pub tool_calls: usize,
    /// Tool-result messages in the transcript.
    pub tool_results: usize,
    /// Every message entry in the transcript.
    pub total_messages: usize,
    /// Aggregated token usage.
    pub tokens: SessionTokens,
    /// Aggregated cost (USD) across the same usage records.
    pub cost: f64,
    /// Context-window usage, when the model reports a window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
    /// Messages the ephemeral-history cap dropped from this (store-less)
    /// session; see [`Self::context_usage`]'s sibling field docs on
    /// [`SessionSnapshot::history_dropped_messages`]. Serialized as
    /// `historyDroppedMessages`, omitted when 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub history_dropped_messages: usize,
}

/// Token totals of [`SessionStats`] (upstream `SessionStats.tokens`).
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
}

/// Context-window usage estimate (upstream `ContextUsage`); `tokens`/`percent`
/// are `None` when the estimate is unknown.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
}

// ---------------------------------------------------------------------------
// AgentSession
// ---------------------------------------------------------------------------

/// Outcome of a successful tree navigation (upstream `navigateTree` result,
/// agent-session.ts:3966-3970).
#[derive(Debug, Clone, Default)]
pub struct TreeNavigation {
    /// Editor text when the target was a user message / custom message
    /// (upstream `editorText`): hosts prefill the input with it.
    pub editor_text: Option<String>,
    /// Id of the appended `branch_summary` entry, when one was stored
    /// (upstream `summaryEntry.id`).
    pub summary_entry_id: Option<String>,
    /// The branch summarization was cancelled mid-flight (upstream
    /// `{cancelled: true, aborted: true}`, agent-session.ts:4061-4063): the
    /// leaf and the transcript are UNCHANGED. Hosts show the upstream
    /// "Branch summarization cancelled" status and re-open the tree selector.
    pub aborted: bool,
    /// A `session_before_tree` handler cancelled the navigation before any
    /// summarization or leaf move (upstream `{cancelled: true}`,
    /// agent-session.ts:4055-4058): the leaf and the transcript are
    /// UNCHANGED, and no branch summary was requested from the model.
    pub cancelled: bool,
}

/// Transport-retry lifecycle notifications for hosts (upstream
/// `auto_retry_start` / `auto_retry_end` / `summarization_retry_*` session
/// events, agent-session.ts:220-230): the TUI renders the
/// `RetryStatusIndicator` countdown from `Scheduled` and clears it on
/// `Settled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryEvent {
    /// A retry was scheduled (upstream `auto_retry_start` /
    /// `summarization_retry_scheduled`): show the countdown for `delay_ms`.
    Scheduled(pir_ai_types::RetryNotice),
    /// The wait finished and the request proceeds (upstream
    /// `auto_retry_end { success: true }` / `summarization_retry_attempt_start`).
    Settled,
    /// The wait was cancelled by the user (upstream `abortRetry()` →
    /// `auto_retry_end { success: false, finalError: "Retry cancelled" }`).
    Cancelled(pir_ai_types::RetryNotice),
}

/// Host sink for [`RetryEvent`]s (the TUI's countdown): installed by the
/// worker host, invoked from the transport's retry wait.
pub type RetryNoticeSink = Arc<dyn Fn(RetryEvent) + Send + Sync>;

/// One-shot cancellation latch for a running operation (upstream per-operation
/// `AbortController` fields: `_branchSummaryAbortController`,
/// `_retryAbortController`).
///
/// A host must be able to cancel an operation while the worker's command loop
/// is blocked inside it (single consumer), so the latch is shared out of band:
/// a clone of the handle fires the ACTIVE operation's signal. Each operation
/// arms a FRESH signal when it starts (upstream
/// `this._branchSummaryAbortController = new AbortController()`), so a stale
/// cancel from a settled operation can never cancel a later one.
#[derive(Clone, Default)]
pub struct CancelLatch {
    inner: Arc<std::sync::Mutex<Option<pir_ai_types::AbortSignal>>>,
}

/// The `/tree` branch-summarization latch (upstream
/// `_branchSummaryAbortController`).
pub type BranchSummaryAbort = CancelLatch;

impl CancelLatch {
    /// Arm a fresh signal for one summarization and return it (the signal
    /// clones share the token, so [`Self::cancel`] aborts it).
    pub fn arm(&self) -> pir_ai_types::AbortSignal {
        let signal = pir_ai_types::AbortSignal::new();
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(signal.clone());
        signal
    }

    /// Abort the armed signal (upstream `abortBranchSummary()`); a no-op
    /// when nothing is armed.
    pub fn cancel(&self) {
        if let Some(signal) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            signal.abort();
        }
    }

    /// Whether a signal is armed (test seam).
    pub fn is_armed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Whether the armed signal was aborted (test seam); `false` when
    /// nothing is armed.
    pub fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(pir_ai_types::AbortSignal::is_aborted)
    }
}

/// The agent loop's backoff arms each wait through this handle, so the session's
/// `abort_retry()` reaches it exactly like the transport latch (PIR-BIN-100).
impl crate::agent::agent_loop::RetryWaitAbort for CancelLatch {
    fn arm(&self) -> pir_ai_types::AbortSignal {
        CancelLatch::arm(self)
    }
}

/// The editor text of a stored message (upstream `extractUserMessageText` /
/// `contentText(targetEntry.content)`).
fn stored_message_text(message: &crate::session_manager::StoredMessage) -> String {
    match message {
        crate::session_manager::StoredMessage::User(user) => {
            crate::ai::api::joined_text_blocks(&user.content, "")
        }
        crate::session_manager::StoredMessage::Assistant(assistant) => {
            crate::ai::api::joined_text_blocks(&assistant.content, "")
        }
        crate::session_manager::StoredMessage::Custom(inner) => custom_message_text(&inner.content),
        _ => String::new(),
    }
}

/// Embeddable headless agent: provider + tools + storage + compaction + loop.
pub struct AgentSession {
    registry: Arc<ProviderRegistry>,
    /// Current model. Interior-mutable so `pi.setModel` (a notification
    /// applied at the end of a run) can switch it for subsequent runs.
    /// `Arc`-shared with the loop's per-turn `prepare_next_turn` hook so a
    /// mid-run switch reaches the run's next model request.
    model: Arc<RwLock<Model>>,
    /// API keys contributed by extension-registered providers
    /// (`pi.registerProvider`), applied to stream options when the current
    /// model belongs to that provider.
    extension_api_keys: Mutex<HashMap<String, String>>,
    /// The explicit API key captured at construction
    /// ([`AgentSessionConfig::api_key`]) together with the provider it was
    /// resolved for.
    ///
    /// It is PROVIDER-SCOPED on purpose: a `/model` switch to another provider
    /// must resolve that provider's own credential instead of sending this one
    /// (see `AgentSession::request_api_key_for`). `Debug` is hand-written for
    /// this reason.
    api_key: Option<stream::ProviderApiKey>,
    /// Current thinking level. Interior-mutable so `pi.setThinkingLevel` (a
    /// notification applied at the end of a run) can change it for subsequent
    /// runs. `Arc`-shared with the loop's per-turn `prepare_next_turn` hook.
    thinking: Arc<RwLock<ThinkingLevel>>,
    tools: Arc<ToolRegistry>,
    /// The host-resolved tool selection (upstream `--tools` / settings
    /// `defaultTools`). When set it is also the ACTIVE override, so
    /// `defaultActive: false` tools (e.g. `powershell`) activate exactly when
    /// the selection names them.
    tool_selection: Option<crate::coding_agent::ToolSelection>,
    /// The active-tool override cell extensions write through (upstream
    /// `setActiveTools`): the `tool_search` builtin's matches land here and
    /// take effect on the next tool-loadout rebuild. Consulted FIRST in the
    /// loadout precedence chain, before the plugin-host override and the
    /// host-resolved `tool_selection`.
    active_tools_override: Arc<RwLock<Option<Vec<String>>>>,
    /// The active names the last loadout declared, in declaration order
    /// (upstream `agent.state.tools`). It is the "current order" a
    /// `setActiveTools` call keeps for the tools it leaves active, so
    /// reordering the same set is a prompt no-op (#11495).
    active_tool_order: Arc<RwLock<Option<Vec<String>>>>,
    /// Host-registered live partial-result sink (the TUI's tool-block
    /// streaming): receives the call-id-carrying payloads the scheduler
    /// wraps, independent of any extension runtime.
    host_tool_updates: Arc<Mutex<Option<crate::agent::tool_execution::ToolUpdateFn>>>,
    scheduler: ToolScheduler,
    /// In-flight background tool calls (`background: true`): ownership,
    /// limit, and the abort handles of the detached futures
    /// (`TOOL-BACKGROUND-SCOPE.md` §2.3). The scheduler's detach sink is
    /// installed over this registry at construction, so every execution path
    /// of the session — model batches and nested calls alike — shares it.
    background: Arc<background::BackgroundRegistry>,
    /// Session-scoped read-before-edit ledger: `read` records every successful
    /// text read here, and `edit`/`write` consult it before mutating an
    /// existing file. Created once at build (the mode is resolved from
    /// `PIR_READ_BEFORE_EDIT` exactly once) and shared across all turns.
    read_ledger: Arc<crate::agent::read_ledger::ReadLedger>,
    session: Option<Arc<tokio::sync::Mutex<SessionManager>>>,
    /// Cached session identity; interior-mutable so the new-session/fork/
    /// clone seams ([`AgentSession::replace_session_storage`]) can refresh it.
    session_id: RwLock<Option<String>>,
    session_path: RwLock<Option<PathBuf>>,
    /// Monotone storage generation, bumped by every storage swap
    /// ([`AgentSession::replace_session_storage`]). Long-running work that was
    /// started against one transcript (user `!` bash) captures it and refuses
    /// to persist its result once the slot names a different session.
    session_storage_generation: Arc<AtomicU64>,
    /// Session title for sessions without storage (upstream keeps the name in
    /// the session manager; ephemeral sessions hold it here).
    session_name: RwLock<Option<String>>,
    /// In-memory transcript used when no session storage is configured, as a
    /// write-on-replace shared snapshot ([`HistorySnapshot`]).
    history: Arc<RwLock<HistorySnapshot>>,
    /// How many of the OLDEST messages the ephemeral-history cap has dropped
    /// from this store-less session so far (PIR-BIN-075). Always 0 for a
    /// persisted session: its history is the storage projection and is never
    /// bounded by this window. Exposed through
    /// [`AgentSession::history_trimmed_messages`] / `get_state`.
    history_trimmed: AtomicUsize,
    /// Automatic compaction settings; `None` disables compaction entirely.
    /// Interior-mutable (and shared with the run's compaction hook) so
    /// `set_auto_compaction` can flip it at any time (upstream
    /// `setAutoCompactionEnabled`).
    compaction: Arc<RwLock<Option<CompactionConfig>>>,
    /// Host settings snapshot used to re-resolve the per-model compaction
    /// override when the selected model changes (PIR-BIN-175). `None` means the
    /// host never supplied one, so the construction-time config stays frozen.
    compaction_settings_source: std::sync::RwLock<Option<crate::config::settings::Settings>>,
    max_turns: usize,
    performance: PerformanceSettings,
    cwd: PathBuf,
    /// The structured system prompt. `RwLock` so the `/reload` hot-refresh
    /// seam ([`AgentSession::set_prompt_resources_shared`]) can rebuild the
    /// context-derived prompt's skills section in the running session.
    system_prompt: std::sync::RwLock<Option<String>>,
    /// The discovery inputs and `(declared, hidden)` snapshot the
    /// context-derived system prompt was last built from. A runtime
    /// active-set change (`setActiveTools`, `tool_search`, MCP discovery)
    /// rebuilds the prompt from these cached inputs without repeating
    /// context-file/skill discovery (D6; upstream re-runs
    /// `_rebuildSystemPrompt` on every active-set change). `None` when the
    /// prompt is caller-supplied or the builder found nothing to inject.
    prompt_context: std::sync::RwLock<Option<build::PromptContextCache>>,
    /// `PI_PACKAGE_DIR` resolved ONCE at build (upstream `getPackageDir`):
    /// the session build, `/reload` and active-set prompt rebuilds all use
    /// this value, so a mid-process change cannot split the prompt across two
    /// installations (D1's pin applied to the prompt's `docs` section).
    package_dir: Option<PathBuf>,
    event_stream: Option<SharedEventStreamFn>,
    /// Host event payload subset for the loop; defaults to
    /// [`AgentEventInterest::ALL`]. The TUI sets [`AgentEventInterest::UI`].
    event_interest: AtomicU8,
    extensions: Option<ExtensionHandle>,
    /// The unified plugin host wrapping the JS runtime plus every enabled
    /// Rust builtin plugin: ONE ordered dispatch list, ONE shared registry
    /// (`src/plugins/`). All session-level event dispatch walks it.
    plugins: Option<Arc<PluginHost>>,
    /// Whether `session_start` has already been dispatched to the extension
    /// runtime (fired once, before the first prompt).
    session_start_sent: AtomicBool,
    /// Whether events may be dispatched into the attached JS runtime. `false`
    /// only for the subagent child's shared-runtime fallback (the handle
    /// belongs to the parent); definitions and tool execution stay available,
    /// but no child event reaches the parent's handlers. `Arc` so the
    /// background delivery bundle observes the same latch.
    js_event_dispatch: Arc<AtomicBool>,
    /// Whether the "MCP tools are unreachable" warning has been printed
    /// (upstream `warnedUnreachable`, one per session; see
    /// [`AgentSession::ensure_discovery_active`]). Without the `mcp` feature
    /// no MCP server can be configured, so the flag is absent.
    #[cfg(feature = "mcp")]
    mcp_unreachable_warned: AtomicBool,
    /// Cached `base tools + plugin tools` registry, keyed by the sorted
    /// tool-name snapshot it was built from plus the `setActiveTools`
    /// override in effect. Rebuilt only when either changes (`session_start`
    /// / command registrations / setActiveTools), so prompt runs reuse one
    /// registry.
    merged_extension_tools: Mutex<Option<MergedRegistryCache>>,
    /// Queued steering messages: ONE command channel served by ONE consumer
    /// task ([`Inbox`]; the run polls per [`Self::steering_mode`], read at
    /// each poll, so `clear_queue` can drop messages mid-run).
    steering_inbox: Inbox,
    /// Queued follow-up messages (see [`Self::steering_inbox`]).
    follow_up_inbox: Inbox,
    /// Queued background tool-result frames. Kept apart from the user
    /// follow-up queue: the loop delivers these at tool-batch boundaries so a
    /// long tool chain still receives completions, while ordinary user
    /// follow-ups wait for the end of the inner loop (upstream semantics).
    background_follow_up_inbox: Inbox,
    /// Steering queue drain mode (upstream `steeringMode`, default
    /// `one-at-a-time`).
    steering_mode: Arc<RwLock<SteeringMode>>,
    /// Follow-up queue drain mode (upstream `followUpMode`, default
    /// `one-at-a-time`).
    follow_up_mode: Arc<RwLock<FollowUpMode>>,
    /// Active bash-execution abort signals (upstream `_bashAbortControllers`,
    /// a `Set<AbortController>`): every `execute_bash` registers its own
    /// signal and removes it once its command settles, so concurrent
    /// commands (RPC `bash` and extension-triggered bash) can all be
    /// cancelled. Entries are paired with a generation id so removal never
    /// drops a concurrent sibling's signal.
    bash_abort: Mutex<Vec<(u64, AbortSignal)>>,
    /// Generation counter backing [`Self::bash_abort`] entry identities.
    bash_abort_seq: AtomicU64,
    /// Bash-execution records deferred while a run is streaming (upstream
    /// `_pendingBashMessages`); flushed on settle.
    pending_bash: Mutex<Vec<PendingBashRecord>>,
    /// Whether the transport retries failed requests (upstream
    /// `autoRetryEnabled` / the `retry.enabled` setting, default true).
    /// `set_auto_retry_enabled` flips it; `abort_retry` cancels only the
    /// pending wait and leaves this untouched (upstream `abortRetry`).
    auto_retry: AtomicBool,
    /// The `/tree` branch-summarization cancellation latch (upstream
    /// `_branchSummaryAbortController`): `navigate_tree` arms it per
    /// navigation, hosts cancel through a shared clone while the worker
    /// command loop is blocked inside the summary.
    branch_summary_abort: BranchSummaryAbort,
    /// The transport-retry cancellation latch (upstream
    /// `_retryAbortController`): the retry wait arms it per attempt and
    /// `abort_retry()` fires it, so Esc during the countdown cancels the wait
    /// (upstream `abortRetry`).
    retry_cancel: CancelLatch,
    /// The AGENT-LAYER retry wait's cancellation latch (PIR-BIN-100): the loop
    /// arms it through [`RetryWaitAbort`] for every backoff and `abort_retry()`
    /// fires it too, so one key stops whichever layer is waiting. Separate from
    /// `retry_cancel` because the two layers arm concurrently — sharing one
    /// latch would let a later arm hide an earlier wait from the cancel.
    retry_wait_cancel: CancelLatch,
    /// Host-installed retry-notice sink (the TUI countdown); `None` keeps the
    /// transport's own sleep and no countdown is rendered.
    host_retry_notice: Mutex<Option<RetryNoticeSink>>,
    signal: Mutex<AbortSignal>,
    turns: AtomicUsize,
    tokens: AtomicU64,
    /// The session's run/compaction claim ([`SESSION_IDLE`] /
    /// [`SESSION_RUNNING`] / [`SESSION_COMPACTING`]): one CAS-claimed owner
    /// at a time, so the flag transitions ARE the mutual exclusion (see the
    /// constants above). `Arc` so the run's guard and the loop's compaction
    /// hook can release/flip it.
    session_state: Arc<AtomicU8>,
    /// Prompts currently between their admission and their run claim
    /// (upstream `_promptPreflightCount`, agent-session.ts:2226-2238).
    ///
    /// The `input` hook and the auth/model check await in that window, so a
    /// tree navigation there would move the leaf out from under a prompt that
    /// is about to start its run. [`AgentSession::navigate_tree`] therefore
    /// refuses while this is non-zero, not only while `is_streaming()` is
    /// true (agent-session.ts:4195).
    prompt_preflight_count: Arc<AtomicUsize>,
    /// Whether the in-flight run has been asked to abort (upstream
    /// `_agentRunAbortRequested`): covers the window between `abort()` and
    /// the run's future observing its signal, and lets a manual `compact()`
    /// tell a genuinely streaming run (reject with the honest error) from one
    /// already on its way out (wait for it, upstream `compact()` opens with
    /// `await this.abort()`).
    run_abort_requested: Arc<AtomicBool>,
    /// Set once the in-flight run's agent loop reached its terminal result
    /// (no further model request will be issued; only post-run settlement
    /// work remains): a manual `compact()` arriving in that window waits for
    /// the run's claim to release instead of failing, matching upstream's
    /// idle boundary (`_emitAgentSettled` clears `_isAgentRunActive` before
    /// the settle event).
    run_settling: Arc<AtomicBool>,
    /// Set when the current settle iteration's host event stream delivered
    /// `AgentEvent::AgentEnd` (the last event the loop reports before it
    /// returns), cleared when the next settle iteration starts a new loop.
    /// [`AgentSession::is_settling`] treats it as a settle boundary: a prompt
    /// sent after a client observed `agent_end` must be admitted once the
    /// run's claim releases, even if the post-loop bookkeeping (persistence,
    /// extension drain) has not reached [`Self::run_settling`] yet.
    run_end_seen: Arc<AtomicBool>,
    /// Woken whenever the session claim returns to idle. A waiter registers
    /// with `Notify` BEFORE re-checking the claim, so a release between the
    /// check and the await is never missed (no busy-wait, no sleep).
    idle_notify: Arc<Notify>,
    /// Custom messages sent with `triggerTurn: true` while idle (upstream
    /// `sendCustomMessage` case 3): each one STARTS a run whose starting
    /// message it is. The facade has no idle loop of its own, so the run is
    /// started by the host draining this queue
    /// ([`AgentSession::take_pending_custom_run`] →
    /// [`AgentSession::run_custom_turn`]).
    pending_custom_runs: Arc<Mutex<VecDeque<CustomRunMessage>>>,
    /// Custom messages sent with `deliverAs: "nextTurn"` (upstream
    /// `_pendingNextTurnMessages`): they ride the next run's starting message
    /// and are consumed by it.
    pending_next_turn_messages: Arc<Mutex<Vec<CustomRunMessage>>>,
    /// Custom messages appended with `triggerTurn: false` on a store-less
    /// (ephemeral) session: upstream `_appendCustomMessage` always has a
    /// session manager to append to, so pir holds them in memory instead of
    /// dropping them and the next run drains them into its first
    /// request/history (see `consume_send_message`).
    pending_setup_messages: Arc<Mutex<Vec<CustomRunMessage>>>,
    /// Queued-but-not-yet-delivered steering/follow-up messages (backs
    /// `ctx.hasPendingMessages()`).
    pending_messages: Arc<AtomicUsize>,
    /// Host-installed `prepare_request` hook (upstream `config.prepareRequest`),
    /// applied to every prompt run until replaced.
    prepare_request: RwLock<Option<PrepareRequestHook>>,
    /// Host-installed `finish_turn` hook (upstream `config.finishTurn`),
    /// applied to every prompt run until replaced.
    finish_turn: RwLock<Option<FinishTurnHook>>,
    /// Host-installed per-tool lifecycle hooks (upstream
    /// `AgentLoopConfig.beforeToolCall` / `afterToolCall`), applied to every
    /// prompt run until replaced. `Arc` so the run hands the one handle to the
    /// scheduler and the nested-call executor without cloning hook closures.
    tool_hooks: RwLock<Option<Arc<crate::agent::tool_execution::ToolHooks>>>,
    /// Whether inline Rust plugins were attached at construction
    /// ([`AgentSession::new_with_plugins`]); gates the plugin-host tool
    /// update dispatch.
    has_inline_plugins: bool,
    /// Per-run stream option overrides (retry tuning for embedders), applied
    /// on top of the base options of every request.
    stream_overrides: RwLock<StreamRetryOverride>,
    /// Cache warming (upstream `cacheWarming`): `None` keeps it off (the
    /// default for direct SDK sessions); hosts install the resolved settings
    /// via [`AgentSession::set_cache_warming`].
    cache_warming: RwLock<Option<crate::cache_warmer::CacheWarmingSettings>>,
    /// The live cache-warm request's [`AbortSignal`]; aborted by the next
    /// prompt (the cached prefix is about to change). `None` while no warm
    /// is in flight — a fresh warm replaces the stale entry.
    warm_abort: Mutex<Option<AbortSignal>>,
    /// Discovered skills backing `/skill:<name>` expansion (upstream
    /// `resourceLoader.getSkills()`); empty unless the host installs them via
    /// [`AgentSession::set_prompt_resources`]. `RwLock` so `/reload` can
    /// hot-refresh them into the RUNNING session
    /// ([`AgentSession::set_prompt_resources_shared`], upstream
    /// `session.reload` re-discovery).
    skills: std::sync::RwLock<Vec<crate::skills::SkillInfo>>,
    /// Discovered prompt templates backing `/template` expansion (upstream
    /// `promptTemplates`); empty unless the host installs them via
    /// [`AgentSession::set_prompt_resources`]. `RwLock` for the same
    /// `/reload` hot-refresh seam.
    prompt_templates: std::sync::RwLock<Vec<crate::coding_agent::prompt_templates::PromptTemplate>>,
    /// The resources the LAST `resources_discover` dispatch contributed
    /// (name + source path). A reload drops its own previous contribution
    /// before merging the fresh one, so a changed, renamed, or removed
    /// contributed skill/template takes effect instead of being shadowed by
    /// the first-wins merge (see
    /// [`AgentSession::reload_extension_resources`]).
    extension_resource_contribution: std::sync::RwLock<session_ctx::ExtensionResourceContribution>,
    /// True when the system prompt was left to the context builder
    /// (`system_prompt: None`), so installing resources may rebuild its
    /// `skills` section.
    context_derived_prompt: bool,
    /// Session-only model scope for cycling (upstream `_scopedModels`, from
    /// the `--models` flag or `/scoped-models` toggles). Empty = no scope;
    /// [`AgentSession::cycle_model`] then cycles every available model.
    scoped_models: RwLock<Vec<crate::ai::providers::ScopedModel>>,
    /// Session-level event listeners (upstream `session.subscribe`):
    /// `queue_update` / `compaction_start` / `compaction_end` /
    /// `bash_execution_update` flow here — the events the agent-loop
    /// [`AgentEvent`] enum cannot carry (the loop event stream is unchanged).
    ///
    /// The list carries the aggregate `entry_appended` interest too, so the
    /// append hot path reads one atomic instead of a process-wide map (see
    /// `notifications::SessionEventHandlers`).
    session_events: Arc<notifications::SessionEventHandlers>,
    /// Whether a compaction run is in flight (upstream `isCompacting`):
    /// set around EVERY compaction run (manual / threshold / overflow).
    /// `Arc` so the loop's compaction hook (a `'static` closure) can flip it.
    compacting: Arc<AtomicBool>,
    /// The in-flight AUTOMATIC (threshold) compaction's own cancel slot:
    /// `(generation, signal)`, armed when the trigger fires and cleared when
    /// that compaction exits. [`AgentSession::abort_compaction`] fires it
    /// WITHOUT touching the run signal, so cancelling an automatic compaction
    /// neither aborts the turn nor leaks into the next one (every trigger
    /// arms a fresh signal).
    auto_compaction_cancel: Arc<Mutex<Option<(u64, AbortSignal)>>>,
    /// Monotonic owner id of the live MANUAL compaction claim (`0` = none).
    /// [`compact::ManualCompactionClaim::release`] only releases a claim when
    /// this still names its own owner, so a stale explicit release or `Drop`
    /// from an earlier compaction can never clear a newer claim (and the
    /// `compacting` flag follows the same owner). Shared by `Arc` with the
    /// claim guard.
    manual_compaction_owner: Arc<AtomicU64>,
    /// Weak self handle filled by the `Arc` constructors. Lets a `&self`
    /// operation (a storage swap, a reload) re-register the live session in
    /// the process-wide native host registry without changing every caller to
    /// hold the `Arc`.
    self_weak: RwLock<Option<std::sync::Weak<AgentSession>>>,
    /// Mirror of the queued steering/follow-up texts (upstream
    /// `_steeringMessages` / `_followUpMessages`), backing the
    /// `queue_update` event snapshots and kept in sync with the
    /// [`Inbox`] consumer's actual queue (every enqueue/drain site updates
    /// both sides).
    queue_mirror: Arc<Mutex<QueueMirror>>,
    /// The most recently finished run's diagnostics summary (per-turn
    /// provider wait / stream / tool / token breakdown assembled from the
    /// loop's event stream, `crate::diagnostics`). Collected on every run —
    /// counter-only work — so hosts can render it (e.g. a `/diagnostics`
    /// command) without an env gate; read with
    /// [`AgentSession::last_run_diagnostics`].
    last_run_diagnostics: std::sync::RwLock<Option<crate::diagnostics::RunDiagnostics>>,
    /// Fingerprint of the last `ctx.sessionManager` snapshot pushed into the
    /// extension/plugin host (see `agent_session/session_ctx.rs`). The push
    /// runs before and after every prompt; when the session entries, leaf,
    /// model, and the scalar snapshot cells are unchanged, the runtime already
    /// holds the identical snapshot and the expensive session-derived payload
    /// is not rebuilt.
    session_context_cache: Mutex<Option<session_ctx::SessionContextCache>>,
    /// RSS-B: the last completed prompt projection, parked for the next prompt
    /// to extend in place. `None` means "no reusable snapshot" (first prompt,
    /// failed/aborted run, or an edit/compaction invalidated it); the next
    /// build then pays the full projection once and starts a new snapshot.
    /// The messages are moved in/out — never cloned on the steady path.
    prompt_projection_cache:
        Mutex<Option<crate::session_manager::projection::CachedSessionProjection>>,
    /// RSS-B test/profiling probe: prompt-start projections served from
    /// [`Self::prompt_projection_cache`] (full builds stay counted by the
    /// session manager's `projection_build_count`).
    projection_reuse_count: AtomicU64,
    /// Whether this process was spawned as a parallel phone session
    /// (`PI_PHONE_CHILD=1`). Read ONCE at construction so the per-prompt
    /// guard is a bool test; parent sessions are byte-for-byte unchanged.
    /// Only the RPC host reads it (the inline phone prompt planner), so a
    /// minimal SDK embed does not carry the dead field.
    #[cfg(feature = "rpc")]
    phone_child: bool,
    /// Bounded queue of native plugin actions (`MessageService`) awaiting the
    /// next drain. A native service call queues the SAME JSON payload the JS
    /// host function produces; [`AgentSession::flush_native_actions`] applies
    /// it through the same `consume_*` handlers the JS notification drain
    /// uses, so both faces persist identical shapes. Capacity is
    /// [`NATIVE_ACTION_QUEUE_CAP`].
    native_actions: Arc<Mutex<VecDeque<(NativeActionKind, JsonValue)>>>,
    /// Serializes `flush_native_actions`: a service call may flush from a
    /// detached runtime task, and two flushes draining different batches must
    /// not apply them out of enqueue order.
    native_action_flush: tokio::sync::Mutex<()>,
    /// The agent config directory this session identifies with (upstream
    /// `getAgentDir`), resolved exactly ONCE at build: the explicit
    /// [`AgentSession::new_with_agent_dir`] override when the host supplied
    /// one, else [`crate::ai::providers::agent_dir`] read from the process
    /// environment at that moment.
    ///
    /// Every session-scoped read of `auth.json`, the merged settings, and the
    /// sessions root goes through [`Self::agent_dir`], so a mid-process
    /// `PIR_AGENT_DIR` change cannot split one live session across two
    /// directories (D1). A session built afterwards still follows the new
    /// environment, exactly like a fresh process.
    agent_dir: PathBuf,
}

impl AgentSession {
    /// The agent directory this session is bound to, resolved at build time
    /// (see the field documentation). This is the session's identity for
    /// every session-scoped agent-dir read.
    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    /// `<agent-dir>/sessions` for THIS session's agent directory — the root
    /// session-discovery listings are scoped to (see
    /// [`crate::session_manager::sessions_dir_in`]).
    pub fn sessions_dir(&self) -> PathBuf {
        crate::session_manager::sessions_dir_in(&self.agent_dir)
    }

    /// The merged settings snapshot for this session: the global scope of the
    /// session's agent directory overlaid by `<cwd>/.pi/settings.json` when
    /// the project is trusted (the same load the build performs, see
    /// `runtime_loader::load_settings_for_in`).
    ///
    /// Read on every call (settings edits stay visible to a live session),
    /// but always from the SESSION'S directory, never from the live
    /// environment.
    pub fn session_settings(&self) -> SettingsManager {
        runtime_loader::load_settings_for_in(&self.agent_dir, &self.cwd)
    }

    /// The session's effective performance settings (the `performance` object
    /// resolved at build time). Child-agent tools read their per-child
    /// turn/token budgets from this snapshot.
    pub fn performance_settings(&self) -> PerformanceSettings {
        self.performance.clone()
    }

    /// Credential storage scoped to this session's agent directory
    /// (`<agent-dir>/auth.json`). Hosts that authenticate or refresh inside a
    /// live session must use this instead of
    /// [`crate::ai::auth::FileAuthStorage::default_storage`], which
    /// re-resolves the process environment on every call.
    pub fn auth_storage(&self) -> crate::ai::auth::FileAuthStorage {
        crate::ai::auth::FileAuthStorage::in_agent_dir(&self.agent_dir)
    }
}

/// Which session action a queued native-service payload performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeActionKind {
    /// `pi.sendMessage(message, options)`.
    SendMessage,
    /// `pi.sendUserMessage(content, options)`.
    SendUserMessage,
    /// `pi.appendEntry(customType, data)`.
    AppendEntry,
}

/// Upper bound on queued native plugin actions. A pathological producer drops
/// the OLDEST action instead of growing memory without limit — the same
/// policy the runtime's notification queue applies to overflowing updates.
/// Actions are small (one message payload), so the bound costs nothing on the
/// normal path.
pub const NATIVE_ACTION_QUEUE_CAP: usize = 64;

/// Hard cap on `agent_before_settle` continuation iterations per run, shared by
/// the live session loop and the print host. A plugin that requests
/// continuations (e.g. the foreman review gate) should keep its own nudge
/// budget below this so the run settles with a well-defined state before the
/// host truncation.
pub const AGENT_BEFORE_SETTLE_CONTINUATION_CAP: usize = 8;

/// Mirrored pending texts of the steering/follow-up queues (upstream keeps
/// the message arrays directly; pir's [`Inbox`] owns them in its consumer
/// task, so every mutation site mirrors the change here).
#[derive(Debug, Default)]
pub struct QueueMirror {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

impl QueueMirror {
    /// Remove the first occurrence of each delivered text (the drain order
    /// matches the queue order).
    pub fn remove_delivered(queue: &mut Vec<String>, delivered: &[String]) {
        for text in delivered {
            if let Some(index) = queue.iter().position(|queued| queued == text) {
                queue.remove(index);
            }
        }
    }
}

/// Retry-tuning overrides applied to every stream request (embedder seam;
/// `None` fields keep the transport defaults).
///
/// The cell also owns the per-session provider-request identity and the
/// resolved transport preference (see the fields), and its [`Drop`] is the
/// session-teardown hook for provider-side session resources: the process-wide
/// Codex WebSocket pool is keyed by the request session id, so a disposed
/// session must close the sockets pooled under that id (upstream registers
/// `closeOpenAICodexWebSocketSessions` as the session resource cleanup).
/// A dedicated guard field cannot be added to [`AgentSession`] without spelling
/// it in every constructor, and `Drop for AgentSession` lives in another
/// module, so the session's existing per-request override cell carries both.
#[derive(Debug, Default)]
struct StreamRetryOverride {
    max_retries: Option<u32>,
    max_retry_delay_ms: Option<u64>,
    /// The provider-facing session identity carried as
    /// [`StreamOptions::session_id`] (upstream `sessionManager.getSessionId()`):
    /// the persisted session id, or one minted for a store-less
    /// (`--no-session`) session. Resolved on the first request and refreshed
    /// when a storage swap changes the persisted id; the outgoing id's pooled
    /// sockets are closed at that point.
    request_session_id: Option<String>,
    /// The transport preference resolved from the merged settings on the first
    /// request (upstream reads `settingsManager.getTransport()` /
    /// `getWebSocketConnectTimeoutMs()` once per session too).
    #[cfg(feature = "provider-openai")]
    transport: Option<TransportPreference>,
}

/// Provider transport preference resolved from settings (`transport` +
/// `websocketConnectTimeoutMs`).
#[cfg(feature = "provider-openai")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TransportPreference {
    /// The effective `transport` setting (default `auto`).
    transport: crate::config::settings::TransportSetting,
    /// `websocketConnectTimeoutMs` as written: `None` keeps the adapter
    /// default, `Some(0)` disables the connect-handshake timeout.
    websocket_connect_timeout_ms: Option<u64>,
}

#[cfg(feature = "provider-openai")]
impl Default for TransportPreference {
    fn default() -> Self {
        Self {
            transport: crate::config::settings::TransportSetting::Auto,
            websocket_connect_timeout_ms: None,
        }
    }
}

impl Drop for StreamRetryOverride {
    fn drop(&mut self) {
        // Session teardown (upstream `cleanupSessionResources(this.sessionId)`
        // in `dispose()`): `Drop` cannot await, so the close is spawned on the
        // runtime that is still driving the process; with no runtime left the
        // sockets close with the process.
        #[cfg(feature = "provider-openai")]
        crate::ai::api::openai_responses::codex::codex_ws::spawn_close_codex_websocket_sessions(
            self.request_session_id.take(),
        );
    }
}
// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------
/// Serialized JSON for one conversation message (upstream camelCase shape
/// via pir's serde representation).
fn message_json(message: &Message) -> serde_json::Value {
    serde_json::to_value(message).unwrap_or(serde_json::Value::Null)
}

/// Extract the joined text content of a `before_agent_start` custom message
/// result (`{message: {content: [{type: "text", text}]}}`) or of a bare
/// message entry from the upstream `messages` array
/// (`{customType, content: [...], display, details}`).
fn extract_custom_message_text(result: &serde_json::Value) -> Option<String> {
    let message = result.get("message").unwrap_or(result);
    let content = message.get("content")?.as_array()?;
    let text = content
        .iter()
        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join("");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}
pub(crate) fn user_message(text: &str, images: Vec<ContentBlock>) -> Message {
    let mut content = vec![ContentBlock::Text(TextContent {
        text: text.to_owned(),
        text_signature: None,
    })];
    content.extend(images);
    Message::User(UserMessage {
        role: UserRole::User,
        content,
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: pir_ai_types::util::now_ms(),
    })
}

/// One custom message as `pi.sendMessage()` sends it (upstream
/// `CustomMessage`): the unit `before_agent_start`'s `"custom"` variant carries
/// and the starting message of an idle `triggerTurn` run.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomRunMessage {
    /// The extension-defined type (`customType`), for renderers and filters.
    pub custom_type: String,
    /// The raw content value: a string, a content-block array, or `null`
    /// (normalized to empty, upstream normalizes at ingestion).
    pub content: JsonValue,
    /// Whether hosts render the message in the transcript.
    pub display: bool,
    /// Optional extension-defined details the renderer receives.
    pub details: Option<JsonValue>,
}

impl CustomRunMessage {
    /// Build one from a JS `sendMessage` message object.
    pub(super) fn from_json(message: &JsonValue) -> Option<Self> {
        let custom_type = message.get("customType").and_then(JsonValue::as_str)?;
        Some(Self {
            custom_type: custom_type.to_owned(),
            content: message
                .get("content")
                .cloned()
                .unwrap_or(JsonValue::Array(Vec::new())),
            display: message
                .get("display")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            details: message.get("details").cloned().filter(|d| !d.is_null()),
        })
    }

    /// The joined text of the message content (upstream `contentText`).
    pub fn text(&self) -> String {
        content_text(&self.content)
    }

    /// The wire shape the `message_start`/`message_end` events and the
    /// `before_agent_start` `"custom"` variant carry (upstream
    /// `CustomMessage`: `role`, `customType`, `content`, `display`, `details`).
    pub fn to_json(&self) -> JsonValue {
        let mut value = serde_json::json!({
            "role": "custom",
            "customType": self.custom_type,
            "content": self.content,
            "display": self.display,
            "timestamp": pir_ai_types::util::now_ms(),
        });
        if let Some(details) = &self.details {
            value["details"] = details.clone();
        }
        value
    }
}

/// The model-visible form of a custom message: a user message whose content
/// blocks keep the custom message's ORDER (upstream `convertToLlm` renders a
/// `CustomMessage` as a user message and keeps its image blocks, which is what
/// makes the phone's `phone-inline-user-message` interleaving meaningful).
/// Settled fallback: content that is not a typed block array projects as its
/// joined text, exactly like before.
fn custom_run_user_message(message: &CustomRunMessage) -> Message {
    let mut content = crate::session_manager::projection::content_blocks(&message.content);
    if content.is_empty() {
        // Legacy/untyped content still projects as its joined text (an empty
        // payload keeps the historical empty text block).
        content.push(ContentBlock::Text(TextContent {
            text: message.text(),
            text_signature: None,
        }));
    }
    Message::User(UserMessage {
        role: UserRole::User,
        content,
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: pir_ai_types::util::now_ms(),
    })
}

/// Materialize a history snapshot as an owned vector: zero-copy when the
/// snapshot is otherwise unreferenced, one clone otherwise (reads that only
/// iterate, measure, or serialize keep the shared snapshot instead).
fn history_owned(snapshot: HistorySnapshot) -> Vec<Message> {
    Arc::try_unwrap(snapshot).unwrap_or_else(|snapshot| (*snapshot).clone())
}
/// Outcome of the `user_bash` extension event for a `!`-prefixed command
/// (upstream `UserBashEventResult`); re-exported from
/// [`crate::extensions::UserBashOutcome`].
pub use crate::extensions::UserBashOutcome;
