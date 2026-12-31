//! [`PluginHost`]: the unified plugin dispatch + registry owner.
//!
//! Hosts (the [`crate::agent_session::AgentSession`] facade) talk to ONE
//! object: ordered plugin list = enabled Rust builtins (in `builtin:<name>`
//! path-plan position) → the QuickJS JS-extensions adapter → inline Rust
//! factories. Event dispatch, registry resolution (tools/commands/flags/
//! shortcuts/providers/renderers), and merge semantics are identical for
//! both runtimes because both implement [`AgentPlugin`].
//!
//! # Lock ordering
//!
//! The host owns thirteen lock fields plus three shared lock domains it holds
//! through handles ([`SharedModeRegistry`](super::mode_registry::SharedModeRegistry),
//! `TerminalInputRegistry`, and the native dialog cell). One rule covers
//! every acquisition site (verified with grep over this module and
//! `host/dispatch.rs`): **a leaf lock is never held while another lock is
//! taken** — each guard is taken, read/written and dropped before the next
//! one. The only guards held ACROSS other acquisitions are the three
//! orchestration mutexes, and they are never nested with each other:
//!
//! 1. `rebuild_lock` (tokio) — serializes registry rebuilds. While held,
//!    `rebuild_registry_with` takes, in this order:
//!    `registration_failures` write, `js_defs` write, `registry` write,
//!    `native_dispatch` write (each released before the next), then
//!    `current_mode_registry()` (`registry` read, then `mode_registry`
//!    publish). Never acquire `bind_lock` or `init_hooks_lock` under it.
//! 2. `bind_lock` (std) — serializes `bind_context`'s epoch bump → store →
//!    notify. While held: `current_mode_registry()` (`registry` read, then
//!    `mode_registry` publish), `context` write, `native_dispatch` read, then
//!    the `on_context` callbacks. NOT reentrant: binding from inside
//!    `on_context` deadlocks by design.
//! 3. `init_hooks_lock` (tokio) — serializes the one-shot `on_init` pass.
//!    While held it reads `native_dispatch` and awaits each plugin's
//!    `on_init`; a hook must not re-enter `run_init_hooks`.
//!
//! Leaves (no other lock — host, shared domain or JS handle — may be acquired
//! while one of these guards is held):
//!
//! | lock | type | protects |
//! |---|---|---|
//! | `native_dispatch` | `RwLock<Arc<NativeDispatch>>` | immutable event/terminal-input/MCP dispatch snapshot; swapped whole under `rebuild_lock` |
//! | `registry` | `RwLock<Arc<PluginRegistry>>` | resolved tools/commands/flags/shortcuts/providers/modes; swapped whole under `rebuild_lock` |
//! | `js_defs` | `RwLock<JsDefSnapshot>` | committed JS definition fingerprints + generation |
//! | `registration_failures` | `RwLock<Vec<RegistrationFailure>>` | failed-`register()` ledger |
//! | `context` | `RwLock<Option<PluginContext>>` | the bound service context |
//! | `session_context` | `RwLock<Option<Arc<SessionContextSnapshot>>>` | last pushed session snapshot |
//! | `session_entries` | `RwLock<Option<Arc<JsonValue>>>` | the `entries` field of that snapshot |
//! | `mode_registry` | `SharedModeRegistry` (`RwLock` inside) | merged modes published to bound contexts |
//! | `terminal_input` | `Arc<TerminalInputRegistry>` (`Mutex` inside) | native `onTerminalInput` subscriptions |
//! | `native_notifications` | `Mutex<VecDeque<Notification>>` | native presentation queue (no JS runtime) |
//! | `ui_prompt` | `Mutex<UiPromptScopeState>` | outermost UI-prompt depth/identity |
//! | `session_event_flush` | `Mutex<Option<SessionEventFlush>>` | barrier into the session event queue (cloned, guard dropped, then awaited) |
//!
//! Every other multi-lock sequence is sequential, not nested:
//! `refresh_registry_if_changed` drops the `js_defs` guard before awaiting
//! `rebuild_lock`; `flush_session_event_backlog` clones
//! `session_event_flush` and drops the guard before awaiting the flush;
//! `store_and_notify_native` writes `session_context`, then `session_entries`,
//! then reads `native_dispatch`, and runs the `on_session_context` callbacks
//! with NO host lock held. The JS runtime handle (`js`) is an EXTERNAL lock
//! domain: the host calls into it only without a host leaf guard
//! (`push_native_notification`/`take_notifications` take the JS queue first,
//! then `native_notifications`, never the reverse). Plugin callbacks run
//! without host leaf locks; the two orchestration mutexes above are the only
//! guards held across them, which is why neither may be re-entered.
//!
//! There is no runtime lock-order tracker (rv-core-b): this section IS the
//! contract. Add a new lock to this table before adding it to [`PluginHost`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::Value as JsonValue;
use tokio::sync::oneshot;

use crate::agent::agent_loop::BoxFuture;
use crate::extensions::{EmitOutcome, ExtensionHandle, SessionContextSnapshot, ToolResult};

use super::builtin::builtin_catalog;
// Used by the native emit paths in EVERY feature shape, not only `mcp`.
use super::merge::MergedEmit;

/// The `mcp` builtin's shared manager handle (`mcp` feature) or an
/// uninhabited placeholder in a build without it.
#[cfg(feature = "mcp")]
pub type McpManagerHandle = Arc<crate::mcp::manager::McpManager>;
#[cfg(not(feature = "mcp"))]
pub type McpManagerHandle = std::convert::Infallible;
use super::coverage::invalid_native_event_names;
use super::plugin::context::{PluginContext, PluginIdentity};
use super::plugin::{
    AgentPlugin, CommandBackend, EventInterest, PluginEvent, PluginEventOutcome,
    RegistrationContext, ShortcutBackend, ToolBackend,
};
use super::registry::{PluginDiagnostic, PluginRegistry, RegisteredPlugin};
// The keymap-normalized shortcut surface: re-exported here so a UI can reach
// it as `plugins::host::{ShortcutSnapshot, ShortcutBackendKind, ...}`.
pub use super::registry::{
    ShortcutBackendKind, ShortcutBinding, ShortcutSnapshot, PLUGIN_SHORTCUT_ID_PREFIX,
};
use super::services::{Subscription, TerminalInputAction, TerminalInputHandler};
use super::source::{builtin_name, PluginInfo};

// ---------------------------------------------------------------------------
// The QuickJS adapter: the whole JS extension runtime as ONE plugin
// ---------------------------------------------------------------------------

/// The embedded QuickJS runtime riding the [`AgentPlugin`] contract. The
/// existing `ExtensionHandle` actor is unchanged — it becomes the JS
/// adapter's engine; its `emit` performs the JS-internal handler dispatch
/// (load order, registration order, per-event merge), whose merged outcome
/// then joins the shared merge layer as one plugin result.
pub struct JsExtensionsPlugin {
    handle: ExtensionHandle,
    info: PluginInfo,
}

impl JsExtensionsPlugin {
    pub fn new(handle: ExtensionHandle) -> Self {
        Self {
            handle,
            info: PluginInfo::inline("js-extensions"),
        }
    }
}

impl AgentPlugin for JsExtensionsPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    /// Import the JS runtime's current registry snapshot into the shared
    /// registry (JS tools/commands/flags/shortcuts/providers/MCP servers/
    /// virtual models). Called at build time and on every registry rebuild
    /// (JS handlers may register during `session_start`/commands).
    ///
    /// Every definition class imported here is fingerprinted by the host's
    /// `JsDefFingerprints` snapshot — the snapshot
    /// `PluginHost::refresh_registry_if_changed` gates rebuilds on. The two
    /// must stay in sync: a class imported below but absent from the
    /// fingerprint would let the host skip a rebuild for a change only this
    /// pass can publish. The same applies to the gate's O(1) half: once a
    /// [`crate::plugins::host::JsDefGenerationProbe`] is installed, every
    /// write to one of these classes must move its generation, or the
    /// unchanged-generation skip would hide a real change.
    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        for def in self.handle.tool_defs() {
            let execution_mode = match def.execution_mode.as_str() {
                "sequential" => crate::agent::tool_batch::ToolExecutionMode::Sequential,
                _ => crate::agent::tool_batch::ToolExecutionMode::Parallel,
            };
            ctx.register_tool_def(def, execution_mode);
        }
        for command in self.handle.command_defs() {
            // Keep the wire `extId` (duplicate-name dispatch) and the
            // `argumentCompletions` marker instead of rebuilding a reduced
            // def from name + description.
            ctx.register_command_def(command, None);
        }
        for flag in self.handle.flags() {
            ctx.register_flag(
                &flag.name,
                &flag.flag_type,
                &flag.description,
                flag.default.clone(),
            );
        }
        for shortcut in self.handle.shortcuts() {
            // Keep the wire `sourceInfo` (the extension's own path): it names
            // the keymap id of a JS binding, and every JS extension registers
            // through this one adapter plugin.
            ctx.register_shortcut_def(shortcut, None);
        }
        for provider in self.handle.provider_defs() {
            let Some(id) = provider.get("id").and_then(JsonValue::as_str) else {
                continue;
            };
            let config = provider.get("config").cloned().unwrap_or(JsonValue::Null);
            ctx.register_provider(id, config);
        }
        // `pi.registerMcpServer` definitions ride the same rebuild path; the
        // `mcp` builtin's registry consumes them (the shared registry snapshot
        // records them for the dirty check below).
        for def in self.handle.mcp_server_defs() {
            ctx.register_mcp_server(def);
        }
        for definition in self.handle.virtual_model_defs() {
            ctx.register_virtual_model(definition);
        }
        // `pi.registerMode` definitions. A definition that does not parse
        // into a mode registers nothing: it is an extension author's error,
        // reported in the session log, not a session failure.
        for definition in self.handle.mode_defs() {
            match super::mode_registry::mode_definition_from_json(&definition) {
                Ok(mode) => ctx.register_mode(mode),
                Err(error) => {
                    let label = definition
                        .get("label")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("?");
                    crate::ext_diag!("js registerMode({label}) ignored: {error}");
                }
            }
        }
        Ok(())
    }

    fn events(&self) -> EventInterest {
        // `All` here means "the runtime is always CONSULTED for dispatch"
        // (the adapter cannot know the per-event answer at declaration time),
        // NOT "every event has a handler". `PluginHost::has_handlers` relies
        // on that distinction: it excludes the adapter from the Rust-interest
        // scan and asks the runtime for the precise per-event answer instead.
        EventInterest::All
    }

    /// Identity for the host's adapter check ([`is_js_adapter`]): the one
    /// plugin whose `EventInterest::All` is a "consult the runtime" marker
    /// rather than a wildcard handler claim. Downcast consumers (the `mcp`
    /// / `subagent` seams) match on their own concrete type, so exposing the
    /// adapter here cannot collide with them.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn on_event<'a>(
        &'a self,
        event: PluginEvent<'a>,
    ) -> super::plugin::PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            Self::dispatch_with(&self.handle, event.name.as_ref(), event.payload).await
        })
    }
}

impl JsExtensionsPlugin {
    /// Dispatch one event into a JS runtime and convert its wire outcome into
    /// the shared typed outcome.
    ///
    /// [`AgentPlugin::on_event`] calls this with the host's own handle.
    /// [`PluginHost::emit_with_runtime`] calls it with the caller's handle so
    /// the JS face runs at its ordered slot without a second adapter dispatch
    /// (P2-01).
    pub async fn dispatch_with(
        handle: &ExtensionHandle,
        event_name: &str,
        payload: &mut JsonValue,
    ) -> PluginEventOutcome {
        // The event name is borrowed from the caller (a `&str`), not cloned
        // into an owned `String`: this runs once per event and the name is
        // only ever compared/forwarded. `payload` is reborrowed by the call
        // below, so it stays usable for the `before_provider_request`
        // write-back.
        //
        // `before_agent_start` runs under its dedicated, shorter budget
        // (`extensionLimits.beforeAgentStartTimeoutMs`): the first prompt
        // must not wait for a lifecycle hook stuck behind extension
        // background work. Every other event keeps the per-call budget.
        let emitted = if event_name == "before_agent_start" {
            handle.emit_before_agent_start(payload).await
        } else {
            handle.emit(event_name, payload).await
        };
        match emitted {
            Ok(outcome) => {
                // `handle.emit` already wrote the (possibly mutated) payload
                // back through `payload`.
                //
                // `before_provider_request` is the one event whose JS merge
                // REPLACES the payload by return value instead of mutating it
                // in place (`currentProviderPayload = result`,
                // `prelude.js.txt`): the runtime surfaces the final
                // replacement as `outcome.result`, so without this write-back
                // a later plugin would observe the pre-replacement body and
                // its own result would silently discard the JS rewrite
                // (`PluginHost::emit`'s "later handlers observe earlier
                // rewrites" contract). The host still reads the replacement
                // from `outcome.result`.
                //
                // Build the typed outcome FIRST (it only borrows
                // `outcome.result`), then MOVE the replacement into the
                // payload mirror. The old order cloned the whole provider
                // body into the mirror and `from_wire` cloned it again;
                // `before_provider_request` carries the complete request
                // (system prompt + every message), so one of those deep
                // copies was pure per-request overhead.
                //
                // `PluginEventOutcome::from_wire` reduces
                // `session_before_switch`/`_fork` to `{cancel}`, which would
                // drop the fork-only `skipConversationRestore` before the
                // session host (session_store.rs) can honor it. Carry it
                // explicitly when it is the JS handlers' decision; a cancel
                // still rides the typed SessionBefore variant so later
                // plugins are short-circuited. (`session_before_compact` has
                // its own typed variant that keeps the replacement
                // `compaction` object.)
                let typed = if event_name == "session_before_fork"
                    && outcome.result.get("cancel").and_then(JsonValue::as_bool) != Some(true)
                    && outcome
                        .result
                        .get("skipConversationRestore")
                        .and_then(JsonValue::as_bool)
                        == Some(true)
                {
                    PluginEventOutcome::Generic(serde_json::json!({
                        "cancel": false,
                        "skipConversationRestore": true,
                    }))
                } else {
                    PluginEventOutcome::from_wire(event_name, &outcome.result)
                };
                if event_name == "before_provider_request" && !outcome.result.is_null() {
                    if let Some(body) = payload.get_mut("payload") {
                        // `outcome.result` is not read after this point:
                        // `typed` above already owns its copy, and the
                        // remaining move (`outcome.errors`) is a different
                        // field, so the partial move is sound.
                        *body = outcome.result;
                    }
                }
                PluginEventOutcome::Js {
                    result: Box::new(typed),
                    errors: outcome.errors,
                }
            }
            Err(error) => PluginEventOutcome::Error {
                // Structured marker from the extension runtime (QuickJS
                // interrupt / caller-side mailbox deadline), never inferred
                // from the text: ordinary handler errors keep `false` even
                // when their message mentions a timeout (A-06).
                timed_out: error
                    .downcast_ref::<crate::extensions::EventDispatchTimeout>()
                    .is_some(),
                error: error.to_string(),
            },
        }
    }
}

/// Unified plugin host: ordered plugin list + shared registry + event
/// dispatch.
pub struct PluginHost {
    plugins: Vec<Arc<dyn AgentPlugin>>,
    /// The native dispatch snapshot (event index, terminal-input flag, MCP
    /// builtin position), rebuilt from the registry survivors on build and on
    /// every registry rebuild and swapped atomically as one `Arc`. The plugin
    /// list itself is not compacted: the snapshot's positions index it.
    native_dispatch: RwLock<Arc<NativeDispatch>>,
    /// The JS runtime (also present in `plugins` through the adapter).
    js: Option<ExtensionHandle>,
    /// Whether this host owns the JS runtime lifecycle. `false` only for a
    /// host built around another session's handle (the subagent child's
    /// shared-handle fallback): its shutdown runs the native hooks but must
    /// not terminate the parent's actor.
    js_owned: AtomicBool,
    /// Whether events may be dispatched INTO the JS runtime. `false` only for
    /// a host built around another session's handle in the subagent
    /// shared-runtime fallback: the JS adapter still contributes definitions
    /// (tools/commands/providers), but the child's events must not reach the
    /// parent's JS handlers. See [`Self::disable_js_event_dispatch`].
    js_event_dispatch: AtomicBool,
    /// The native dialog request/reply cell shared with the TUI responder.
    native_dialogs: Arc<NativeDialogCell>,
    /// Presentation notifications queued by native plugins when the session
    /// has no JS runtime. With a JS runtime the same [`Notification`] values
    /// ride its bounded queue instead, so the TUI/headless drains see one
    /// ordered stream.
    native_notifications: Mutex<VecDeque<crate::extensions::Notification>>,
    /// Outermost-UI-prompt nesting state shared by every native dialog on
    /// this host (upstream `withUIPrompt`'s `uiPromptDepth` +
    /// `activeUIPrompt`, runner.ts:589-621): concurrent dialogs emit ONE
    /// `ui_prompt_start` / `ui_prompt_end` pair, for the outermost prompt's
    /// kind/title. The JS face keeps its own prelude counter (its events are
    /// delivered to JS handlers only).
    ui_prompt: Mutex<UiPromptScopeState>,
    /// Native `ctx.ui.onTerminalInput` subscriptions (raw terminal input).
    terminal_input: Arc<TerminalInputRegistry>,
    /// Per-call deadline for native (Rust) event/tool/command handlers, in
    /// milliseconds; `0` disables the deadline. See
    /// [`PluginHost::set_native_call_timeout`].
    native_call_timeout_ms: AtomicU64,
    registry: RwLock<Arc<PluginRegistry>>,
    /// Monotonic count of successful registry rebuilds: incremented every
    /// time [`PluginHost::rebuild_registry_with`] publishes a new snapshot.
    ///
    /// This is the definition fingerprint the session's merged-registry cache
    /// keys on. A rebuild can keep every tool name while a description,
    /// parameter schema, output schema or exposure changes (the MCP dirty
    /// path and JS re-registrations both do), so a name-keyed cache would
    /// keep handing out stale [`crate::agent::tool_execution::AgentTool`]
    /// objects. `Release`/`Acquire` pairs with the snapshot read so a cache
    /// that observes a new generation also observes that rebuild's registry.
    registry_generation: AtomicU64,
    /// Serializes registry rebuilds. Two concurrent rebuilds would otherwise
    /// be able to interleave their registry and native-dispatch writes and
    /// leave a dispatch snapshot from the earlier pass paired with the later
    /// registry. One rebuild at a time keeps each `(registry, dispatch)` pair
    /// a single committed snapshot.
    rebuild_lock: tokio::sync::Mutex<()>,
    cwd: PathBuf,
    /// Last JS-runtime definition snapshot (skip no-op rebuilds). The JS
    /// adapter is the only plugin whose registered definitions move at runtime
    /// — every builtin re-registers the same definitions on each pass — so the
    /// change check compares against THIS, never a full registry snapshot (a
    /// full snapshot can never equal the JS-only defs: the builtins always
    /// contribute their own). One fingerprint per definition class
    /// [`JsExtensionsPlugin::register`] imports; see [`JsDefFingerprints`].
    js_defs: RwLock<JsDefSnapshot>,
    /// Optional O(1) definition-generation probe: when installed, the gate
    /// skips the deep fingerprint read while the generation is unchanged.
    /// Installed at build time when the runtime can answer cheaply (the
    /// contract lives on [`JsDefGenerationProbe`]); `None` keeps the exact
    /// deep read as the only gate, byte for byte the pre-probe behavior.
    js_def_gen: Option<JsDefGenerationProbe>,
    /// How many deep fingerprint reads ([`js_def_fingerprints`]) this host ran
    /// — the per-event work [`JsDefGenerationProbe`] removes. Test probe
    /// ([`PluginHost::js_def_fingerprint_reads`]); per-host (never a global) so
    /// parallel tests in one binary cannot observe each other's reads.
    js_def_reads: AtomicU64,
    /// The `mcp` builtin's shared manager, when the plugin is loaded. The
    /// refresh path polls its dirty flags (discovered tools, JS server
    /// registrations) to rebuild the registry. Without the `mcp` feature the
    /// handle type is a never-constructed placeholder, so the field stays
    /// `None` and every read is a no-op.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    mcp_manager: Option<McpManagerHandle>,
    /// One-shot guard for [`PluginHost::shutdown`]: the first call runs every
    /// plugin's `on_shutdown`; later calls (session teardown racing a child
    /// run's own teardown) are no-ops.
    shut_down: AtomicBool,
    /// The service context bound by [`PluginHost::bind_context`], when any.
    /// ONE context per host, replaced wholesale on rebind; plugins receive
    /// identity-scoped clones through `on_context`.
    context: RwLock<Option<PluginContext>>,
    /// The modes the loaded plugins defined, merged from the plugin list.
    ///
    /// One shared handle for the life of the host. `bind_context` attaches it
    /// to every context it hands out, so a plugin reads it through
    /// [`PluginContext::modes`](crate::plugins::PluginContext::modes); the
    /// handle lets a later merge (a JS `pi.registerMode` after the bind) reach
    /// contexts that are already bound without a rebind. See
    /// [`SharedModeRegistry`](super::mode_registry::SharedModeRegistry).
    mode_registry: super::mode_registry::SharedModeRegistry,
    /// The last [`SessionContextSnapshot`] pushed through
    /// [`PluginHost::update_session_context`], retained so native plugins and
    /// the live session service read the exact payload instead of rebuilding
    /// or re-serializing it. Replaced wholesale on every push; an `Arc`
    /// cloned before a push keeps observing the old snapshot.
    session_context: RwLock<Option<Arc<SessionContextSnapshot>>>,
    /// The `entries` field of [`PluginHost::session_context`] as its own
    /// `Arc` (one clone per push), backing
    /// `SessionService::entries` without a deep JSON clone per read.
    session_entries: RwLock<Option<Arc<JsonValue>>>,
    /// Serializes [`PluginHost::bind_context`]'s epoch bump + store + notify
    /// sequence. Without it two concurrent binds can interleave (A bumps 1,
    /// B bumps 2 and stores, A stores last) leaving an epoch-1 context under a
    /// live epoch of 2, and can deliver `on_context` out of epoch order.
    ///
    /// Not reentrant: binding from inside `on_context` deadlocks by design
    /// (hosts bind from their own lifecycle paths, never from a plugin
    /// callback).
    bind_lock: Mutex<()>,
    /// The live generation cell shared by every context this host binds.
    ///
    /// `bind_context` increments it before stamping the new context, so all
    /// previously bound contexts (and clones plugins cached) observe a newer
    /// live epoch and report themselves stale. This is the `/reload`
    /// invalidation rule in executable form.
    context_epoch: Arc<AtomicU64>,
    /// Paths whose registration FAILED, in first-failure order and deduped.
    /// A plugin whose registration errored is not in the registry at all
    /// (upstream load-error isolation), so this is what lets a host answer
    /// "did the plugin I asked for actually attach?" instead of treating the
    /// silent absence as success.
    ///
    /// Lifecycle (invariant): **a failure never disappears without its plugin
    /// also leaving the configuration.** [`Self::build`] removes every failed
    /// plugin from the DISPATCH list, and a rebuild re-runs that list only, so
    /// a build-time failure has no later pass that could re-observe it —
    /// replacing the ledger on a rebuild would therefore silently launder it
    /// into "clean" (the `std::mem::take`-class defect).
    /// [`Self::rebuild_registry_with`] instead SEEDS the pass with the entries
    /// of paths it does not re-run ([`Self::standing_registration_failures`])
    /// and lets the pass re-derive the ledger, so an entry stands unless a pass
    /// that actually re-ran its path observes success. Configuration is
    /// immutable after build, so "the plugin is no longer configured" is only
    /// ever observed as a NEW [`Self::build`], whose ledger starts clean.
    registration_failures: RwLock<Vec<RegistrationFailure>>,
    /// One-shot guard for [`PluginHost::run_init_hooks`]: `on_init` runs once
    /// per host, before the first dispatched event.
    init_hooks_run: AtomicBool,
    /// Serializes [`PluginHost::run_init_hooks`] (M9). The atomic is the
    /// fast-path answer, but two concurrent FIRST callers both read it false
    /// and each ran every `on_init`; the mutex makes the second caller wait
    /// and then observe the completed pass.
    init_hooks_lock: tokio::sync::Mutex<()>,
    /// Optional barrier into the session's ordered `SessionEvent` queue.
    ///
    /// `compaction_start`/`compaction_end` reach the plugin faces through
    /// that queue, while the neighbouring `session_before_compact`/
    /// `session_compact`/`session_compact_failed` events are dispatched
    /// directly from the compaction task. [`Self::emit`] drains the queue
    /// before those three so both faces observe the upstream order
    /// regardless of which face (JS or native) is the only one present.
    session_event_flush: Mutex<Option<SessionEventFlush>>,
}

/// Why one plugin's `register()` pass did not produce a registry entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationFailure {
    /// The plugin's display path (`builtin:<name>`, a file path, `<inline:...>`).
    pub path: String,
    /// The registration error message.
    pub message: String,
}

/// Outcome of [`PluginHost::call_tool_with_context`]: the JS-wire result plus
/// the native tool's images as structured values (the wire result also
/// carries them as `{type:"image"}` content items).
#[derive(Debug, Clone)]
pub struct ToolCallOutcome {
    /// Upstream `AgentToolResult` wire shape.
    pub result: crate::extensions::ToolResult,
    /// Image blocks the tool produced, mirrored out of `result.content` (a JS
    /// tool's images exist only there; a native tool carries them as the
    /// structured `ToolResult.images`).
    pub images: Vec<pir_ai_types::ImageContent>,
}

/// The committed JS-definition snapshot: the fingerprints the host last
/// compared/published plus the runtime generation they were read at.
#[derive(Default)]
struct JsDefSnapshot {
    fingerprints: JsDefFingerprints,
    /// The [`JsDefGenerationProbe`] value read BEFORE `fingerprints` (the same
    /// read-the-generation-first protocol `ExtensionRuntime::refresh_registry`
    /// uses for its own snapshot): a definition write landing between the two
    /// reads leaves the live generation newer than this, so the next check
    /// re-reads instead of trusting the snapshot. `None` = no probe installed
    /// (or a fresh probe install), which forces the next check to re-read.
    generation: Option<u64>,
}

/// O(1) probe answering "have the JS runtime's definition registrations moved
/// since generation G?".
///
/// The host gates its registry rebuild on it: an unchanged generation PROVES
/// no definition write happened since the committed snapshot was read, while a
/// moved generation only means "re-read the defs and compare" (the exact
/// [`JsDefFingerprints`] comparison stays the rebuild decision, so a spurious
/// bump costs one read, never a rebuild).
///
/// Contract for whatever runtime-side generation is installed here: it must
/// move on EVERY write to a definition class [`JsExtensionsPlugin::register`]
/// imports. The embedded runtime answers it with `RuntimeState::defs_gen`,
/// exposed as [`ExtensionHandle::defs_gen`] and bumped by every one of those
/// write sites — the JS registry's `registryDirty` signal (tools, commands,
/// shortcuts; `registry_gen` alone is not enough there, because the host must
/// learn about the write without forcing the runtime's expensive
/// `__pir_exportRegistryJson`) and the host fns writing flags, providers, MCP
/// servers and virtual models directly, which never touch the export at all.
/// [`PluginHost::build`] installs that runtime probe automatically whenever it
/// was given a JS handle; a host built without one keeps `None` and the exact
/// deep read. See the module note in [`PluginHost::refresh_registry_if_changed`].
pub type JsDefGenerationProbe = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The gate's O(1) half ([`PluginHost::js_def_gate`]).
enum DefGate {
    /// The committed snapshot is provably current: skip the deep read.
    Clean,
    /// Read the defs; the carried generation was observed before this decision
    /// (so a write racing the read stays on the "moved" side of the next
    /// check). `None` = no probe: the deep read's result carries no generation.
    Read(Option<u64>),
}

/// Fingerprints of the JS runtime's registry snapshot — one fingerprint per
/// definition class [`JsExtensionsPlugin::register`] imports. The host
/// rebuilds the shared registry when any of these moves
/// ([`PluginHost::refresh_registry_if_changed`]), so a JS handler that
/// registers a provider, a virtual model, a command, a flag, a shortcut or an
/// MCP server WITHOUT touching its tool names still reaches the registry.
///
/// Every fingerprint is an array of small JSON strings, computed from the
/// runtime's exported defs and compared element-wise; no hashing and no
/// serialization of the whole registry. Classes whose consumers key their
/// entries by a name/id (flags, shortcuts, providers, MCP servers, virtual
/// models) are sorted before comparison, because the runtime's registrations
/// upsert (retain-then-push) and can therefore reorder an unchanged set — a
/// pure reorder carries no registry change and must not force a rebuild.
#[derive(Default, PartialEq, Eq)]
struct JsDefFingerprints {
    /// Sorted JS tool NAMES. Sound as a change signal because the JS registry
    /// keeps the FIRST registration per name (`state.toolMeta[name] ===
    /// undefined` in the prelude's `registerTool`): a same-name
    /// re-registration cannot alter the exported definition's fields.
    tools: Vec<String>,
    /// One `{name, description}` JSON per exported command, in export ORDER —
    /// order is load-bearing here: duplicate names resolve to `name:2`,
    /// `name:3`, ... by occurrence (`PluginRegistry::resolved_commands`), so a
    /// same-name re-registration is a real registry change and must not be
    /// collapsed by sorting. Exactly the fields the registration pass
    /// consumes.
    commands: Vec<String>,
    /// One `{name, type, description, default}` JSON per registered flag,
    /// sorted by name.
    flags: Vec<String>,
    /// One `{key, description}` JSON per registered shortcut, sorted by key.
    shortcuts: Vec<String>,
    /// One `{id, config}` JSON per `pi.registerProvider` definition, sorted by
    /// id (the runtime upserts by id, so at most one entry per id).
    providers: Vec<String>,
    /// One `{name, config, extensionPath}` JSON per `pi.registerMcpServer`
    /// definition, sorted by name. The config is part of the fingerprint: the
    /// `mcp` builtin re-registers a same-name server whose config differs
    /// (`apply_js_server_defs` compares `existing.config == config`) and
    /// publishes the new config in the `mcp_servers_change` payload, so
    /// name-only would silently drop a config change.
    mcp_servers: Vec<String>,
    /// One full virtual-model definition JSON per `pi.registerVirtualModel`,
    /// sorted by definition text (the runtime upserts by (provider, id)).
    virtual_models: Vec<String>,
    /// One full mode definition JSON per `pi.registerMode`, sorted by
    /// definition text (the runtime upserts by label).
    modes: Vec<String>,
}

impl PluginHost {
    /// Build the host around an optional JS runtime and a list of inline
    /// Rust plugins (appended last, upstream `<inline:...>` factories).
    ///
    /// The plugin order follows the JS runtime's recorded path plan: CLI
    /// `-e` paths first (including `builtin:<name>` entries resolved here),
    /// then discovered default paths, with the JS adapter inserted at the
    /// position of its first file path — mirroring upstream's
    /// `extensionFactories = [...builtInExtensions, ...]` wiring combined
    /// with path-ordered loading.
    pub fn build(js: Option<ExtensionHandle>, inline: Vec<Arc<dyn AgentPlugin>>) -> Self {
        Self::build_with_agent_dir(js, inline, None)
    }

    /// [`PluginHost::build`] with an explicit agent directory.
    ///
    /// Session-scoped builtins (currently `memory`) resolve per-agent state
    /// (settings, store fallback) from this directory instead of the process
    /// global. `None` preserves the pre-D2 behavior for direct callers/tests.
    pub fn build_with_agent_dir(
        js: Option<ExtensionHandle>,
        inline: Vec<Arc<dyn AgentPlugin>>,
        agent_dir: Option<&std::path::Path>,
    ) -> Self {
        let build_started = crate::config::timings::start_phase();
        let mut diagnostics: Vec<PluginDiagnostic> = Vec::new();
        let cwd = js
            .as_ref()
            .map(|handle| handle.config().cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        // `agent_dir` is consumed below by every session-scoped builtin's
        // `rewire` hook; it is deliberately NOT defaulted here, so a builtin can
        // tell "no explicit agent dir" (keep the process default) from an
        // explicit one.
        // A plan-only handle (builtin-only extension plan) carries no QuickJS
        // runtime and no JS registrations. Do not insert the JS adapter or let
        // `js_handle()` expose it as a live runtime: native builtins still get
        // the handle for its `has_ui` config, but the host has no JS face.
        let js_live = js.as_ref().is_some_and(ExtensionHandle::has_js_runtime);

        let catalog = builtin_catalog();
        let mut plugins: Vec<Arc<dyn AgentPlugin>> = Vec::new();
        let mut js_inserted = false;
        if let Some(handle) = &js {
            // Native-first `tool-repair` precedence: a `builtin:tool-repair`
            // entry is ALWAYS instantiated, and coexistence with the JS
            // `pi-tool-repair` package resolves to the native face alone (the
            // loop applies the generic JS `message_end` return value since the
            // parity lane, so the rule is no longer "the JS repair would be
            // dropped" — it is "the same repair pipeline must not run
            // twice"). Coexistence is decided where the path plan becomes
            // the runtime load list, in the loader
            // ([`super::loader::tool_repair_precedence`]): with the builtin
            // on the effective plan the JS `pi-tool-repair` entry is dropped
            // from BOTH the plan and the load list, so the JS face (its
            // `message_end` repair and Phase 0 alike) never runs; with the
            // builtin disabled the JS entry stays — the fallback face, so the
            // user never loses both.
            //
            // The old rule here did the opposite (JS package on the plan ⇒
            // skip the builtin) to avoid a native-vs-JS Phase 0 double-run.
            // That rationale is void twice over. (a) A double-run would be
            // harmless for Phase 0: the native Phase 0 is idempotent — the
            // one mutating rule strips EVERY `^`/`$` char from a schema
            // `pattern` (a second strip removes nothing) or deletes a pattern
            // that mixes `|` with anchors (a second pass re-walks it as an
            // absent key); the schema walk never adds a `pattern` key, so a
            // second `repair::sanitize_request_payload` reports
            // `changed == false` and leaves the body byte-identical. (b)
            // Suppressing the builtin is the costly direction: while the JS
            // `message_end` return was dropped it took the whole repair
            // pipeline down with it. Swapping to the native port costs the
            // user nothing — it is a faithful port of the same package, and
            // the deviations its module head
            // (`src/plugins/tool_repair.rs`) documents are net gains (real
            // core-tool schemas) or representation limits, not lost
            // behavior.
            for path in handle.path_plan() {
                let text = path.to_string_lossy();
                if let Some(name) = builtin_name(&text) {
                    match catalog.resolve(name) {
                        Some(plugin) => {
                            let plugin = catalog
                                .get(name)
                                .and_then(|def| def.rewire)
                                .map(|rewire| {
                                    rewire(
                                        plugin.clone(),
                                        &super::builtin::BuiltinSessionPaths::new(
                                            agent_dir,
                                            &cwd,
                                            js.clone(),
                                        ),
                                    )
                                })
                                .unwrap_or(plugin);
                            plugins.push(plugin);
                        }
                        None => {
                            // The message reads `name`, which borrows `text`: build it
                            // before the owned path takes the string.
                            let message = super::builtin::missing_builtin_message(name);
                            let path = text.into_owned();
                            diagnostics.push(PluginDiagnostic {
                                kind: super::registry::DiagnosticKind::Error,
                                path: path.clone(),
                                message,
                            });
                        }
                    }
                } else if js_live && !js_inserted {
                    plugins.push(Arc::new(JsExtensionsPlugin::new(handle.clone())));
                    js_inserted = true;
                }
            }
            if js_live && !js_inserted {
                // JS runtime loaded without a recorded plan (direct handle
                // start): the adapter takes the first dispatch slot.
                plugins.push(Arc::new(JsExtensionsPlugin::new(handle.clone())));
            }
        }
        plugins.extend(inline);

        // Attach the JS runtime handle to the builtins that consume it BEFORE
        // registration, so their `register()` sees the session's extension
        // surface: `mcp` reads `pi.registerMcpServer` definitions from it, and
        // `subagent` hands it to child sessions so children own the extension
        // tool surface (upstream's child is a full `pi`).
        //
        // This is the generic [`AgentPlugin::on_runtime_attached`] hook, not a
        // host-side downcast: every plugin in the list receives it, so a new
        // handle-consuming builtin needs no host change.

        // Unified runtime-attach hook (the plugin-side mirror of upstream's
        // factory receiving the extension API): every plugin — not just the
        // two named seams above — learns whether this session has a JS runtime
        // and, when it does, receives the handle BEFORE the registration pass,
        // so `register()` can build handlers that already know the host's UI
        // posture (`ctx.hasUI`; the `todo` builtin's `/todos` gate).
        for plugin in &plugins {
            let attached = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                plugin.on_runtime_attached(js.clone());
            }));
            if let Err(payload) = attached {
                diagnostics.push(PluginDiagnostic {
                    kind: super::registry::DiagnosticKind::Warning,
                    path: plugin.info().path.clone(),
                    message: format!(
                        "plugin `{}` panicked during runtime attach: {}",
                        plugin.info().name,
                        panic_text(payload)
                    ),
                });
            }
        }
        // Typo guard for native event declarations: a `List("mesage_end")`
        // otherwise registers silently and never fires. This is a warning (the
        // plugin still loads) so a forward-compatible plugin naming a newer
        // event does not brick the host. The shared validator is the same one
        // the coverage tests exercise, so "known to `pi.on`" and "declarable
        // natively" cannot drift.
        for plugin in &plugins {
            let interest = plugin.events();
            for name in invalid_native_event_names(&interest) {
                diagnostics.push(PluginDiagnostic {
                    kind: super::registry::DiagnosticKind::Warning,
                    path: plugin.info().path.clone(),
                    message: format!(
                        "native plugin `{}` declares unknown event `{name}`",
                        plugin.info().name
                    ),
                });
            }
        }

        let indexed: Vec<(usize, Arc<dyn AgentPlugin>)> = plugins
            .iter()
            .enumerate()
            .map(|(source, plugin)| (source, Arc::clone(plugin)))
            .collect();
        let (registry, registration_failures) = build_registry(&indexed, &mut diagnostics);
        // The dispatch list keeps only the registry survivors: plugins that
        // failed to load or were omitted as replaceable (upstream
        // omitReplacedExtensions) never run. Survivors are identified by their
        // SOURCE index, not by `info.path`: two candidates can share one path
        // (an inline plugin and its on-disk twin), and a path-keyed retain kept
        // the failed twin because the successful one shared its path.
        let survivors: std::collections::HashSet<usize> =
            registry.survivor_sources().into_iter().collect();
        plugins = plugins
            .into_iter()
            .enumerate()
            .filter(|(source, _)| survivors.contains(source))
            .map(|(_, plugin)| plugin)
            .collect();

        // Only a SURVIVING mcp builtin owns the host's manager: a replaced
        // one is omitted entirely and must not stay wired in. The capability
        // accessor keeps the host free of the concrete type.
        #[cfg(feature = "mcp")]
        let mcp_manager = plugins
            .iter()
            .find_map(|plugin| plugin.mcp_capability())
            .map(super::capabilities::McpCapability::mcp_manager_handle);
        #[cfg(not(feature = "mcp"))]
        let mcp_manager: Option<McpManagerHandle> = None;
        // The definition snapshot the build's registration pass just consumed.
        // It is committed WITHOUT a generation (the probe below is installed
        // only after it), so the first gate check re-reads the defs and latches
        // a generation from there.
        let (js_defs, js_def_reads) = match js.as_ref() {
            Some(js) => (
                JsDefSnapshot {
                    fingerprints: js_def_fingerprints(js),
                    generation: None,
                },
                1,
            ),
            None => (JsDefSnapshot::default(), 0),
        };

        // The runtime-side O(1) definition generation, read across the actor's
        // shared state ([`ExtensionHandle::defs_gen`]) — the closure is built
        // here, BEFORE `js` moves into the struct below.
        //
        // Invariant with the probe installed: a definition write through ANY
        // runtime path — the JS-registry classes (tools/commands/shortcuts,
        // whose `registryDirty` bump covers both the JS registration and the
        // export commit that publishes it) or the host fns writing flags,
        // providers, MCP servers and virtual models directly — moves this
        // generation, so the next emit re-reads the fingerprints and a real
        // change is published. `None` (no runtime to ask) leaves the gate
        // byte for byte the exact deep-read fallback it was before the probe.
        let js_def_gen: Option<JsDefGenerationProbe> = match js.clone() {
            Some(handle) => {
                let probe: JsDefGenerationProbe = Arc::new(move || handle.defs_gen());
                Some(probe)
            }
            None => None,
        };

        // Snapshot every native dispatch table from the retained list (all
        // survivors, so positions are compact) as ONE value: dispatch reads it
        // through a single Arc clone, never a half-updated combination.
        let native_dispatch = NativeDispatch::build(&plugins);

        let host = Self {
            plugins,
            native_dispatch: RwLock::new(Arc::new(native_dispatch)),
            js,
            js_owned: AtomicBool::new(true),
            js_event_dispatch: AtomicBool::new(true),
            native_dialogs: Arc::new(NativeDialogCell::default()),
            native_notifications: Mutex::new(VecDeque::new()),
            ui_prompt: Mutex::new(UiPromptScopeState::default()),
            terminal_input: Arc::new(TerminalInputRegistry::default()),
            native_call_timeout_ms: AtomicU64::new(
                u64::try_from(DEFAULT_NATIVE_CALL_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            ),
            registry: RwLock::new(Arc::new(registry)),
            registry_generation: AtomicU64::new(0),
            rebuild_lock: tokio::sync::Mutex::new(()),
            cwd,
            js_defs: RwLock::new(js_defs),
            js_def_gen,
            js_def_reads: AtomicU64::new(js_def_reads),
            mcp_manager,
            shut_down: AtomicBool::new(false),
            context: RwLock::new(None),
            mode_registry: super::mode_registry::SharedModeRegistry::new(
                super::mode_registry::ModeRegistry::new(),
            ),
            session_context: RwLock::new(None),
            session_entries: RwLock::new(None),
            bind_lock: Mutex::new(()),
            context_epoch: Arc::new(AtomicU64::new(0)),
            registration_failures: RwLock::new(registration_failures),
            init_hooks_run: AtomicBool::new(false),
            init_hooks_lock: tokio::sync::Mutex::new(()),
            session_event_flush: Mutex::new(None),
        };
        // Builtin instantiation + the one registration pass over every plugin.
        // `--only-builtin` still pays this (native factories), but never the
        // QuickJS start/load phases.
        crate::config::timings::log_phase_once_opt(
            "plugins.host.build",
            "plugins.host.build",
            crate::config::timings::finish_phase(build_started),
        );
        host
    }

    /// The ordered plugin list.
    pub fn plugins(&self) -> &[Arc<dyn AgentPlugin>] {
        &self.plugins
    }

    /// The subagent builtin's run board as plain JSON rows, or empty when the
    /// build has no `subagent` feature.
    ///
    /// The unconditional signature is deliberate: a front end (the TUI's
    /// full-view switch) compiles against this host with a feature set that
    /// excludes the builtin, so naming `RunSnapshot` there would not build.
    /// Each row carries `id`, `agent`, `task`, `mode`, `step`, `state`
    /// (`"running" | "done" | "failed" | "aborted"`), `elapsed_ms`, `turns`,
    /// `tokens`, `model`, `last`, `output`, `error` and `messages` (the
    /// bounded child transcript).
    pub fn subagent_run_rows(&self) -> Vec<JsonValue> {
        #[cfg(feature = "subagent")]
        {
            let live = self.native_dispatch_snapshot();
            self.plugins
                .iter()
                .enumerate()
                .filter(|(index, _)| live.is_live(*index))
                .filter_map(|(_, plugin)| plugin.subagent_capability())
                // One capability per host in practice; the loop keeps a
                // replacement builtin additive instead of last-wins.
                .flat_map(|capability| capability.subagent_run_rows())
                .collect()
        }
        #[cfg(not(feature = "subagent"))]
        {
            Vec::new()
        }
    }

    /// The native dialog request/reply cell.
    ///
    /// The TUI dialog responder routes a native id through
    /// [`NativeDialogCell::respond`] instead of
    /// [`ExtensionHandle::respond_dialog`], so a native
    /// `UiService::select/confirm/input/editor` future resolves from the exact
    /// same overlay submit/Esc/timeout path a JS dialog uses. The cell is
    /// shared with the live `UiService` binding for this host.
    pub fn native_dialogs(&self) -> Arc<NativeDialogCell> {
        Arc::clone(&self.native_dialogs)
    }

    /// Register a native raw-terminal-input handler (upstream
    /// `ctx.ui.onTerminalInput`, the native face).
    ///
    /// Handlers run in registration order before the built-in TUI input
    /// handling (and before the JS face's handlers, which ride the adapter at
    /// their ordered plugin-list position). Cancelling the returned
    /// [`Subscription`] removes the handler; sessions with no subscription
    /// skip the whole dispatch ([`Self::has_terminal_input_handlers`]).
    pub fn on_terminal_input(&self, handler: Arc<dyn TerminalInputHandler>) -> Subscription {
        self.terminal_input.register(handler)
    }

    /// The native dispatch snapshot: one `Arc` clone under a short read lock.
    /// Callers index [`Self::plugins`] with its positions.
    fn native_dispatch_snapshot(&self) -> Arc<NativeDispatch> {
        Arc::clone(
            &self
                .native_dispatch
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Whether any face registered a raw-terminal-input handler.
    ///
    /// O(1) and lock-free: two atomic loads plus the build-time native
    /// interest flag. The TUI checks this per physical input before paying a
    /// dispatch-thread round trip, so sessions without handlers keep the exact
    /// pre-hook input path.
    pub fn has_terminal_input_handlers(&self) -> bool {
        self.terminal_input.has_handlers()
            || self.native_dispatch_snapshot().terminal_input
            || self
                .js
                .as_ref()
                .is_some_and(ExtensionHandle::has_terminal_input_handlers)
    }

    /// Dispatch one raw terminal input chunk to both faces.
    ///
    /// Upstream `handleTerminalInput` semantics, with the pir face order
    /// documented on [`Self::dispatch_terminal_input`]:
    ///
    /// 1. Native `UiService::on_terminal_input` handlers, in registration
    ///    order.
    /// 2. Native `AgentPlugin::on_event("terminal_input")` handlers, in the
    ///    host's ordered plugin list.
    /// 3. The JS adapter (its `ctx.ui.onTerminalInput` handlers, in
    ///    registration order), skipped entirely when the runtime reports no
    ///    terminal-input handler.
    ///
    /// A handler's `{consume: true}` stops the walk; a `{data}` replacement is
    /// written back into the payload, so later handlers and the built-in path
    /// observe the replaced input. A replaced-to-empty chunk is consumed
    /// (upstream: `if (current.length === 0) return;`). Handler errors are
    /// isolated and fall through: they never consume the input.
    pub async fn dispatch_terminal_input(&self, data: &str) -> TerminalInputAction {
        self.dispatch_terminal_input_with_timeout(data, DEFAULT_TERMINAL_INPUT_HANDLER_TIMEOUT)
            .await
    }

    /// [`Self::dispatch_terminal_input`] with an explicit per-handler budget.
    ///
    /// The JS adapter goes through `ExtensionHandle::emit_with_timeout`, so a
    /// handler that misses the budget is marked ABANDONED by the runtime (its
    /// late side effects are dropped, not applied to a later run). Each native
    /// plugin future is bounded the same way; a missed deadline falls through.
    /// The JS face's budget for one `terminal_input` delivery: the extension
    /// call timeout (clamped to 2-5 s), never the native short budget. A
    /// native plugin's synchronous callback keeps `native_budget`.
    fn js_terminal_input_timeout(&self, native_budget: Duration) -> Duration {
        let configured = self
            .js
            .as_ref()
            .map(|js| js.call_timeout())
            .unwrap_or(native_budget);
        configured
            .clamp(TERMINAL_INPUT_JS_HANDLER_MIN, TERMINAL_INPUT_JS_HANDLER_MAX)
            .max(native_budget)
    }

    pub async fn dispatch_terminal_input_with_timeout(
        &self,
        data: &str,
        handler_timeout: Duration,
    ) -> TerminalInputAction {
        // A terminal chunk can be the first dispatched event of a host (TUI
        // startup before any prompt). Run the one-shot init hooks first so
        // `on_init` always precedes the first event on this entry too.
        if !self.init_hooks_ran() && self.context().is_some() {
            let _ = self.run_init_hooks().await;
        }
        // Cow, not `to_owned()`: this runs for every terminal input chunk
        // (keystrokes and pastes) and the overwhelmingly common case is that
        // no handler rewrites the data. Borrowing the caller's chunk keeps
        // the walk copy-free; only an actual `Replace` promotes it to an
        // owned buffer.
        let mut current: std::borrow::Cow<'_, str> = std::borrow::Cow::Borrowed(data);
        // Only the native faces keep the short synchronous budget; the JS
        // face runs on the actor mailbox where a legitimate async handler
        // can take far longer than a typing frame.
        let js_timeout = self.js_terminal_input_timeout(handler_timeout);
        for handler in self.terminal_input.snapshot() {
            // `ctx.ui.onTerminalInput` callbacks are extension code too: a
            // panic must fail open (the next handler and the built-in path
            // still see the chunk), never unwind the TUI input thread.
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.handle(&current)));
            match outcome {
                Ok(TerminalInputAction::Pass) => {}
                Ok(TerminalInputAction::Consume) => return TerminalInputAction::Consume,
                Ok(TerminalInputAction::Replace(next)) => {
                    current = std::borrow::Cow::Owned(next);
                }
                Err(panic) => {
                    crate::ext_diag!(
                        "[ext] terminal_input UI handler panicked: {}",
                        panic_text(panic)
                    );
                }
            }
        }

        let mut payload = serde_json::json!({ "data": current });
        // Face order is native → JS, independent of the adapter's position in
        // the ordered plugin list (the path plan may put it first). A native
        // consume therefore short-circuits before the JS face runs, matching
        // upstream's single listener list rule for later listeners.
        for index in self
            .native_dispatch_snapshot()
            .events
            .dispatch_indices("terminal_input", false)
        {
            let plugin = &self.plugins[index];
            // Same isolation boundary as every other native event fan-out: a
            // panic or a handler that never returns must not unwind/pin the
            // TUI input thread. Errors (including the per-handler deadline)
            // fail open so the built-in handling still receives the chunk.
            let outcome = dispatch_native_event(
                plugin,
                "terminal_input",
                &mut payload,
                Some(handler_timeout),
            )
            .await;
            match outcome {
                PluginEventOutcome::Error { error, .. } => {
                    crate::ext_diag!("[ext] terminal_input dispatch failed: {error}");
                }
                PluginEventOutcome::TerminalInput { consume, data } => {
                    if let Some(next) = data {
                        set_payload_data(&mut payload, next);
                    }
                    if consume {
                        return TerminalInputAction::Consume;
                    }
                }
                _ => {}
            }
        }

        // Exactly one JS delivery for the face. A runtime with no
        // terminal-input handler must not pay a mailbox round trip.
        if let Some(js) = &self.js {
            if js.has_terminal_input_handlers() {
                match js
                    .emit_with_timeout("terminal_input", &mut payload, js_timeout)
                    .await
                {
                    Ok(outcome) => {
                        for error in outcome.errors {
                            crate::ext_diag!(
                                "[ext] terminal_input handler failed: {}",
                                error.error
                            );
                        }
                        if let PluginEventOutcome::TerminalInput { consume, data } =
                            PluginEventOutcome::from_wire("terminal_input", &outcome.result)
                        {
                            if let Some(next) = data {
                                set_payload_data(&mut payload, next);
                            }
                            if consume {
                                return TerminalInputAction::Consume;
                            }
                        }
                    }
                    Err(error) => {
                        // Fail open: the built-in handling receives the input.
                        crate::ext_diag!("[ext] terminal_input JS dispatch failed: {error}");
                    }
                }
            }
        }

        let final_data = payload
            .get("data")
            .and_then(JsonValue::as_str)
            .unwrap_or(data);
        if final_data.is_empty() && !data.is_empty() {
            TerminalInputAction::Consume
        } else if final_data != data {
            TerminalInputAction::Replace(final_data.to_owned())
        } else {
            TerminalInputAction::Pass
        }
    }

    /// Bind (or rebind) the typed host-service context for this host.
    ///
    /// This is the single service handoff and the single invalidation point:
    ///
    /// 1. The host's live generation cell is incremented.
    /// 2. The incoming context is re-stamped with that generation and the
    ///    host-owned cell, then stored.
    /// 3. Every plugin receives an identity-scoped clone through
    ///    [`AgentPlugin::on_context`] exactly once for this binding. A
    ///    panicking `on_context` is caught and logged (extension code must
    ///    never unwind the binding caller); the remaining plugins still
    ///    receive their context.
    ///
    /// A context bound by an earlier call — or a clone a plugin cached from
    /// it — still points at the same generation cell, so it now answers
    /// [`PluginContext::is_active`] `false` /
    /// [`PluginContext::check_active`] `Err(Stale)`. Hosts must call this
    /// again after `/reload`, `newSession`, `fork`, `switchSession`, or any
    /// session replacement; there is no other epoch bookkeeping.
    ///
    /// Binding is additive: calling this is the only way `on_context` fires,
    /// so a host (and every existing plugin test) that never binds keeps the
    /// pre-service behavior byte for byte.
    ///
    /// Concurrency: the whole bump → store → notify sequence is serialized by
    /// the host's bind mutex, so concurrent binds cannot leave the stored
    /// context behind the live epoch or deliver `on_context` out of order. A
    /// concurrent reader of [`Self::context`] observes either the previous
    /// complete context or the new complete context. Binding is not reentrant:
    /// calling `bind_context` from inside `on_context` deadlocks.
    pub fn bind_context(&self, ctx: PluginContext) {
        let _binding = self
            .bind_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `AcqRel` pairs with the `Acquire` load in `PluginContext::is_active`:
        // a plugin that observes the new epoch also observes every write the
        // rebinding host made before it.
        let epoch = self
            .context_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        // Attach the mode registry before the context is stored, so a plugin's
        // `on_context` can already resolve every mode this host loaded. The
        // merge is rebuilt from the current plugin list on each bind: a
        // `/reload` can add or drop a mode plugin, and a stale registry would
        // keep advertising a mode nobody defines.
        //
        // The context gets the host's SHARED handle, not the merged snapshot:
        // a mode registered after this bind (a JS `pi.registerMode`) is
        // published into the handle and reaches contexts already bound, which
        // a snapshot taken here could not.
        // Called for its publish, into the handle the context gets below.
        let _ = self.current_mode_registry();
        let bound = ctx
            .with_epoch(Arc::clone(&self.context_epoch), epoch)
            .with_mode_service(Arc::new(self.mode_registry.clone())
                as Arc<dyn crate::plugins::services::ModeService>);
        // Store before notifying: an `on_context` implementation may consult
        // `host.context()` (e.g. to hand the context to a worker) and must
        // observe the new binding.
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bound.clone());
        // A rebuild can omit a replaceable plugin while leaving it in the
        // uncompacted list; it must not receive lifecycle calls anymore.
        let live = self.native_dispatch_snapshot();
        for (order, plugin) in self.plugins.iter().enumerate() {
            if !live.is_live(order) {
                continue;
            }
            let plugin_ctx = bound.with_identity(PluginIdentity::from_plugin(plugin.info(), order));
            // A panicking `on_context` is isolated like every other plugin
            // callback: the remaining plugins (and the caller) keep running.
            let _ = run_isolated_sync(plugin, "on_context", || plugin.on_context(&plugin_ctx));
        }
    }

    /// The modes the loaded plugins define, merged from the live registry, and
    /// published to every bound context.
    ///
    /// The merge itself is rebuilt on each call rather than cached — it is a
    /// handful of map inserts — but the result goes into the host's one shared
    /// handle, which is what bound contexts read. Call it after a rebuild that
    /// can add a mode without a rebind (a JS `pi.registerMode`): a caller that
    /// only wants to read should take the handle and `load()` it, not merge
    /// again. Duplicate labels resolve first-wins (dispatch order), matching
    /// tools and commands.
    pub fn current_mode_registry(&self) -> Arc<super::mode_registry::ModeRegistry> {
        let mut merged = super::mode_registry::ModeRegistry::new();
        let registry = self.registry();
        for plugin in registry.plugins() {
            for definition in &plugin.registrations.modes {
                // A duplicate (or an ill-formed label) is a plugin author's
                // bug, not a session failure: the first definition wins and
                // the rest are dropped, exactly like a duplicate tool name.
                let _ = merged.install(definition.clone(), plugin.info.path.as_str());
            }
        }
        let merged = Arc::new(merged);
        // Publish into the one shared handle, so contexts that are already
        // bound (and the mode host's snapshot, once it refreshes) see this
        // merge. The caller still gets its own snapshot to read.
        self.mode_registry.publish(Arc::clone(&merged));
        merged
    }

    /// The context currently bound through [`Self::bind_context`], if any.
    pub fn context(&self) -> Option<PluginContext> {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The host's current generation (the value the next `bind_context`
    /// consumes + 1). Diagnostic/perf seam.
    #[doc(hidden)]
    pub fn context_epoch(&self) -> u64 {
        self.context_epoch.load(Ordering::Acquire)
    }

    /// Native status-line entries across the ordered plugin list, as
    /// `(key, text)` pairs (the Rust counterpart of `ctx.ui.setStatus`).
    ///
    /// Deterministic order: plugin registration order, then key within each
    /// plugin. A key claimed by an earlier plugin wins over a later native
    /// plugin (first registration is authoritative; a duplicate is dropped so
    /// one key never renders twice).
    ///
    /// The bound [`PluginContext`]'s
    /// [`StatusService`](crate::plugins::plugin::services::StatusService)
    /// cells are merged in after the polled entries: a key set through the
    /// context replaces the polled text in place (the explicit live cell is
    /// the later write), and a new key is appended. The cell map itself
    /// implements the latest-set-wins rule for repeated writes of one key.
    ///
    /// This is the NATIVE half only. The JS runtime's statuses stay on their
    /// own notification channel (the TUI drains `Notification::Status` into
    /// its `extension_statuses` cell); merge the two with [`merge_statuses`]
    /// at the snapshot/footer assembly site. Hosts poll this when they build
    /// such a snapshot — not once per rendered frame.
    ///
    /// A panicking `statuses` implementation is isolated: the poll continues
    /// with the remaining plugins' entries instead of unwinding the caller.
    pub fn statuses(&self) -> Vec<(String, String)> {
        let mut statuses: Vec<(String, String)> = Vec::new();
        let live = self.native_dispatch_snapshot();
        for (index, plugin) in self.plugins.iter().enumerate() {
            if !live.is_live(index) {
                continue;
            }
            let Some(mut entries) = run_isolated_sync(plugin, "statuses", || plugin.statuses())
            else {
                continue;
            };
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for entry in entries {
                if statuses.iter().any(|(key, _)| *key == entry.0) {
                    continue;
                }
                statuses.push(entry);
            }
        }
        // Live status cells written through the bound context. Read once: the
        // context clone is an `Arc` bump and the service snapshot is one
        // allocation, same as the JS status drain.
        if let Some(context) = self.context() {
            if let Some(status) = context.status() {
                for (key, text) in status
                    .statuses()
                    .iter()
                    .map(|(key, text)| (key.to_string(), text.to_string()))
                {
                    match statuses.iter_mut().find(|(existing, _)| *existing == key) {
                        Some(entry) => entry.1 = text,
                        None => statuses.push((key, text)),
                    }
                }
            }
        }
        statuses
    }

    /// The current shared registry snapshot.
    pub fn registry(&self) -> Arc<PluginRegistry> {
        self.registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Rust-backed shortcuts for the legacy key router: `(normalized key,
    /// description)`, last registration wins.
    ///
    /// Superseded by [`Self::shortcut_snapshot`], which normalizes native AND
    /// JS registrations into keymap contributions with stable ids and the
    /// backend side map. Kept for source compatibility.
    pub fn rust_shortcuts(&self) -> Vec<(String, Option<String>)> {
        self.registry().rust_shortcuts()
    }

    /// The generation-tagged shortcut snapshot a UI key router consumes:
    /// every native and JS shortcut normalized into
    /// [`pir_keymap::Contribution`]s (stable
    /// `plugin:<owner>:<canonical-key>` ids), the id → backend side map, and
    /// the parse/reserved/duplicate diagnostics.
    ///
    /// `generation` is [`Self::registry_generation`]: a UI drops a snapshot
    /// that is not newer than the one it applied. This is the ONLY shortcut
    /// surface a UI needs — the raw JS definitions never leave the host.
    pub fn shortcut_snapshot(&self) -> ShortcutSnapshot {
        // Read the generation BEFORE the registry: `rebuild_registry` stores
        // the registry and then bumps the generation with Release, so a reader
        // that observes the generation with Acquire is guaranteed to observe
        // the matching registry. Reading in the opposite order can stamp old
        // contributions with a newer generation, which the UI (rightly) never
        // replaces.
        let generation = self.registry_generation();
        self.registry().shortcut_snapshot(generation)
    }

    /// Whether `id` is a normalized plugin shortcut id
    /// (`plugin:<owner>:<canonical-key>`).
    pub fn is_shortcut_id(id: &str) -> bool {
        id.starts_with(PLUGIN_SHORTCUT_ID_PREFIX)
    }

    /// The registry-definition generation: `0` after [`PluginHost::build`],
    /// incremented once for every successful rebuild
    /// ([`PluginHost::rebuild_registry`] / the change-gated
    /// [`PluginHost::refresh_registry_if_changed`]).
    ///
    /// A rebuild republishes definitions even when every tool keeps its name
    /// (a changed MCP description/schema or a JS re-registration), so
    /// consumers that cache a materialized tool registry must key on this
    /// counter rather than the name set. Reading it is one atomic load.
    pub fn registry_generation(&self) -> u64 {
        self.registry_generation.load(Ordering::Acquire)
    }

    /// Registry + load diagnostics of the last build.
    ///
    /// Consistent with [`Self::registration_failures`] by construction: a
    /// plugin that failed at build is off the dispatch list, so a later
    /// rebuild cannot re-observe it — the rebuild seeds these diagnostics
    /// with the standing failures ([`Self::standing_registration_failures`]),
    /// and a dispatch-list path that fails again is reported by its own pass.
    /// Each failure therefore appears exactly once, before and after a
    /// rebuild.
    pub fn diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.registry().diagnostics().to_vec()
    }

    /// Plugins whose most recent `register()` pass FAILED, as
    /// `(path, message)` in first-failure order.
    ///
    /// A failed registration is isolated (upstream per-extension factory
    /// error isolation): the plugin contributes nothing and never runs on the
    /// dispatch list. That isolation must not read as success — a host that
    /// specifically asked for the plugin (a `builtin:<name>` path, an explicit
    /// `-e` extension, an inline factory) reports this list instead of
    /// silently continuing without it.
    ///
    /// A build-time failure STANDS: `build` drops the plugin from the
    /// dispatch list, so a registry rebuild (and `/reload`) has no pass that
    /// could re-observe it, and the entry survives for as long as the plugin
    /// stays in the host's configuration. Only a pass that actually RE-RAN a
    /// path can clear its entry (a dispatch-list plugin whose later
    /// registration succeeds); a plugin that genuinely left the configuration
    /// starts clean in the new host [`Self::build`] returns.
    pub fn registration_failures(&self) -> Vec<RegistrationFailure> {
        self.registration_failures
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The ledger entries the next registration pass must carry over: the
    /// failures of plugins the pass does NOT re-run.
    ///
    /// A rebuild re-runs `register()` for the dispatch list only, and
    /// [`Self::build`] removed every plugin that failed from that list, so
    /// such a failure has no later pass that could re-observe it — dropping
    /// its entry would turn a real failure into a clean ledger. An entry for a
    /// path the pass DOES re-run is deliberately not carried: that pass's own
    /// result is authoritative (a transient failure may be gone, a new one is
    /// recorded).
    ///
    /// Configuration is immutable after build (the dispatch list is fixed),
    /// so a path that leaves the configuration is only ever observed as a new
    /// [`Self::build`]; there is no in-host removal for the ledger to follow.
    fn standing_registration_failures(&self) -> Vec<RegistrationFailure> {
        self.registration_failures()
            .into_iter()
            .filter(|failure| {
                !self
                    .plugins
                    .iter()
                    .any(|plugin| plugin.info().path == failure.path)
            })
            .collect()
    }

    /// Whether every plugin on the ordered list completed its registration
    /// pass. `false` means at least one requested plugin is absent from the
    /// registry; see [`Self::registration_failures`] for which and why.
    pub fn all_plugins_registered(&self) -> bool {
        self.registration_failures().is_empty()
    }

    /// Run every plugin's [`AgentPlugin::on_init`] hook exactly once, in the
    /// ordered plugin list, before the first dispatched event.
    ///
    /// This is the host call site the trait documents. Order matches every
    /// other lifecycle pass: the dispatch order [`Self::emit`] uses. Each
    /// plugin's context is already bound by the time a host calls this
    /// (`bind_context` runs at construction/rebind, and `on_context` fires
    /// before this hook), so an `on_init` implementation may use the typed
    /// services.
    ///
    /// Failure containment: a plugin that returns `Err` (or panics — the hook
    /// is awaited on this task, so a panic would otherwise unwind the host)
    /// is isolated into a load diagnostic and the remaining plugins still
    /// initialize. The returned vector is `(path, message)` in plugin order;
    /// empty means every plugin initialized.
    ///
    /// Idempotent: a second call (a rebind, a `/reload`, a host that calls it
    /// from more than one lifecycle seam) is a no-op. `/reload` re-runs
    /// [`AgentPlugin::on_reload`], not this.
    pub async fn run_init_hooks(&self) -> Vec<(String, String)> {
        if self.init_hooks_run.load(Ordering::SeqCst) {
            return Vec::new();
        }
        // M9: the atomic alone was a check-then-act race. Two callers arriving
        // on the first dispatch (the run's `emit` and a host that awaits the
        // pass itself) both saw `false` and each executed every plugin's
        // `on_init`, so a plugin with side effects (a listener registration, a
        // file write) did it twice. Serialize; the loser re-reads the flag
        // below and returns empty.
        let _pass = self.init_hooks_lock.lock().await;
        if self.init_hooks_run.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let mut failures: Vec<(String, String)> = Vec::new();
        let live = self.native_dispatch_snapshot();
        for (index, plugin) in self.plugins.iter().enumerate() {
            if !live.is_live(index) {
                continue;
            }
            match self.run_lifecycle_hook(plugin.on_init()).await {
                Ok(()) => {}
                Err(error) => {
                    let path = plugin.info().path.clone();
                    crate::ext_diag!("[plugins] plugin `{path}` init failed: {error}");
                    failures.push((path, error));
                }
            }
        }
        // Set only after the pass completes: a host torn down mid-pass (or a
        // hook that timed out) can be retried instead of silently reporting
        // "initialized" with the remaining plugins skipped.
        self.init_hooks_run.store(true, Ordering::SeqCst);
        failures
    }

    /// Await one lifecycle hook under the native per-call deadline, behind the
    /// panic boundary. A hook that never resolves must not pin the agent loop
    /// or session teardown the way an unbounded `on_init`/`on_shutdown` would;
    /// a timeout becomes a diagnostic and the remaining plugins still run.
    async fn run_lifecycle_hook<F>(&self, future: F) -> Result<(), String>
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send,
    {
        let Some(timeout) = self.native_call_timeout() else {
            return run_isolated_hook(future).await;
        };
        match tokio::time::timeout(timeout, run_isolated_hook(future)).await {
            Ok(result) => result,
            Err(_) => Err(format!("timed out after {} ms", timeout.as_millis())),
        }
    }

    /// Whether [`Self::run_init_hooks`] has already run for this host.
    pub fn init_hooks_ran(&self) -> bool {
        self.init_hooks_run.load(Ordering::SeqCst)
    }

    /// The live JS runtime handle, when this host actually has a QuickJS
    /// runtime. A plan-only handle (builtin-only plan) is deliberately not
    /// reported: it has no JS registrations and no JS event face.
    pub fn js_handle(&self) -> Option<&ExtensionHandle> {
        self.js.as_ref().filter(|handle| handle.has_js_runtime())
    }

    /// Whether this session's extension handle reports a presentation sink
    /// (`ExtensionConfig::has_ui`).
    ///
    /// Unlike [`Self::js_handle`], this also answers for a plan-only handle
    /// (builtin-only plan): such a handle has no QuickJS face, but it still
    /// carries the host's UI posture. The presentation queue belongs to the
    /// UI host in both cases, so consumers deciding whether to mirror
    /// `ctx.ui.*` notifications for a headless fan-out must read this, not
    /// "is there a JS runtime".
    pub fn has_ui(&self) -> bool {
        self.js
            .as_ref()
            .is_some_and(|handle| handle.config().has_ui)
    }

    /// Mark this host as a borrower of another session's JS runtime: its
    /// [`Self::shutdown`] must not terminate the shared actor. Used by the
    /// subagent child when it reuses its parent's handle because a dedicated
    /// child runtime could not be started. Only the `subagent` builtin calls
    /// it; the flag itself stays compiled because [`Self::shutdown`] reads it
    /// in every build.
    #[cfg_attr(not(feature = "subagent"), allow(dead_code))]
    pub fn mark_js_shared(&self) {
        self.js_owned
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop dispatching events into the JS runtime while keeping its
    /// definition contributions (tools/commands/providers) and its tool
    /// execution backend.
    ///
    /// Used by the subagent child's shared-runtime fallback: without a
    /// dedicated child runtime, the child host wraps the PARENT's handle; its
    /// events would otherwise be delivered to the parent's `pi.on` handlers.
    /// Native plugins on the child host keep receiving events; the loop's
    /// direct JS face is suppressed separately by
    /// `AgentSession::disable_js_event_dispatch`.
    pub fn disable_js_event_dispatch(&self) {
        self.js_event_dispatch
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether events may be dispatched into the JS runtime (see
    /// [`Self::disable_js_event_dispatch`]).
    pub fn js_event_dispatch_enabled(&self) -> bool {
        self.js_event_dispatch
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether any plugin (Rust or JS) registered a handler for `event`.
    ///
    /// True iff the JS runtime's registry snapshot holds at least one active
    /// handler for `event`, or some Rust plugin declares an interest that
    /// matches it. The QuickJS adapter is deliberately excluded from the
    /// Rust-interest scan: its [`EventInterest::All`] means "always consult
    /// the runtime for dispatch", so counting it as a wildcard would make
    /// this predicate vacuously true for every event as soon as any JS
    /// extension loads — turning every caller's "no consumer, skip the
    /// emission" fast path into a no-op. The runtime's own snapshot
    /// (`ExtensionHandle::has_handlers`) is the precise per-event answer and
    /// is checked first; the two checks mirror the dispatch's two consumers
    /// exactly.
    ///
    /// Invariant (out-of-band registrations): the JS snapshot is refreshed at
    /// each load and after every `emit`/`dispatch_command`/`invoke_shortcut`
    /// completion, and — counts-only — at the tail of the other JS entry
    /// points the actor runs (`call_tool`, `invoke_renderer`,
    /// `argument_completions`, `extension_suggestions`), so a handler
    /// registered from those contexts is visible before the next check. A
    /// `pi.on(...)` that runs OUTSIDE all of them (a `setTimeout`/promise
    /// continuation resumed with no command in flight, a JS tool `execute`
    /// body, a renderer/suggester callback) is covered by the generation pair
    /// instead: every handler-table mutation — a `pi.on` registration, its
    /// unsubscribe, the `refreshModels` row `pi.registerProvider` installs
    /// directly — bumps `handlers_gen` through the `handlersDirty` host fn, so
    /// a registration landing after a snapshot leaves
    /// `handlers_gen != handlers_snapshot_gen` and this predicate answers
    /// `true` until the next refresh re-publishes the counts. Inside that
    /// dirty window the gate is conservative: at most one emission whose
    /// event turns out to have no handler (harmless), never a skipped live
    /// handler.
    pub fn has_handlers(&self, event: &str) -> bool {
        if self.js_event_dispatch_enabled()
            && self.js.as_ref().is_some_and(|js| js.has_handlers(event))
        {
            return true;
        }
        self.has_native_handlers(event)
    }

    /// Whether any plugin would actually run a handler that can change
    /// `event`'s payload for a request under `model` (the model id).
    ///
    /// [`Self::has_handlers`] answers "did anyone declare interest". For an
    /// event whose payload contract forces a full parsed body — today the
    /// builtin `tool-repair`'s `before_provider_request` sanitizer, whose
    /// `Value` hook makes every OpenAI request build a whole
    /// `serde_json::Value` tree — interest alone is not a reason to pay that
    /// cost. This predicate narrows the answer to handlers that could
    /// actually mutate the body:
    ///
    /// - a live JS handler for `event` always counts (the runtime cannot be
    ///   introspected for model gating; conservative is the only correct
    ///   answer);
    /// - every native plugin whose declared interest matches is asked
    ///   [`AgentPlugin::handler_active_for_event`]. The default is `true`, so
    ///   third-party/inline native plugins keep the payload path; only a
    ///   plugin that proves its handler inert for `model` returns `false`.
    ///
    /// `model == None` (unknown) returns [`Self::has_handlers`] unchanged: an
    /// unknown model cannot prove anything inert, so callers without a model
    /// keep the historical gate.
    pub fn has_active_handlers_for(&self, event: &str, model: Option<&str>) -> bool {
        let Some(model) = model else {
            return self.has_handlers(event);
        };
        if self.js_event_dispatch_enabled()
            && self.js.as_ref().is_some_and(|js| js.has_handlers(event))
        {
            return true;
        }
        self.native_dispatch_snapshot()
            .events
            .has_active_native_handlers(&self.plugins, event, Some(model))
    }

    /// Whether any NATIVE (non-JS) plugin declared an interest matching
    /// `event` — the Rust-only half of [`Self::has_handlers`].
    ///
    /// Emitters that dispatch the JS face through its own direct handle (the
    /// agent loop's `extensions` field) use this to decide whether the same
    /// event must ALSO be fanned out to the Rust plugins exactly once
    /// (see [`Self::emit_native`]). The QuickJS adapter is excluded for the
    /// same reason as in [`Self::has_handlers`]: its `EventInterest::All` is a
    /// "consult the runtime" marker, not a handler claim, and its events are
    /// already delivered through the direct handle.
    pub fn has_native_handlers(&self, event: &str) -> bool {
        // The interest table was snapshotted at build (see
        // [`NativeEventIndex`]), so this never re-runs the per-plugin
        // `events()` walk (which allocated a `Vec<String>` per `List`
        // plugin). The per-candidate `handles_event_now` probe keeps a
        // stateful plugin's idle declaration from forcing payload work.
        self.native_dispatch_snapshot()
            .events
            .has_native_handlers(&self.plugins, event)
    }

    /// Tool declarations native plugins currently require the host to omit
    /// from the model-facing loadout
    /// ([`AgentPlugin::hidden_tool_declarations`]), deduplicated in name
    /// order.
    pub fn hidden_tool_declarations(&self) -> Vec<String> {
        let live = self.native_dispatch_snapshot();
        self.plugins
            .iter()
            .enumerate()
            .filter(|(index, _)| live.is_live(*index))
            .flat_map(|(_, plugin)| plugin.hidden_tool_declarations())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Tool names that must stay active while a stateful plugin holds
    /// ([`AgentPlugin::required_active_tools`]), in name order.
    ///
    /// The active set and the declared set are different axes. A `Direct` tool
    /// outside the active set is not callable at all, so a profile that narrows
    /// the active set (`--perf-profile efficient` → `read/bash/edit/write`) can
    /// otherwise remove a tool a mode's own contract depends on. This hook is
    /// how the mode says "not this one", and it is consulted only on a
    /// default-tools session so an explicit `--tools` stays authoritative.
    pub fn required_active_tools(&self) -> Vec<String> {
        let live = self.native_dispatch_snapshot();
        self.plugins
            .iter()
            .enumerate()
            .filter(|(index, _)| live.is_live(*index))
            .filter_map(|(_, plugin)| plugin.required_active_tools())
            .flatten()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Whether any native plugin that receives `message_update` opted into
    /// the cumulative `message.content` payload
    /// ([`AgentPlugin::wants_message_update_content`]).
    ///
    /// `false` (the default) keeps the O(delta) compact native wire. `true`
    /// tells the agent loop to build the full reference payload per delta;
    /// the caller must be a plugin that actually reads the accumulated reply.
    pub fn wants_message_update_content(&self) -> bool {
        self.native_dispatch_snapshot()
            .events
            .message_update_full_content
    }

    /// Dispatch one event to the NATIVE (non-JS) plugin fan-out only: every
    /// matching Rust builtin/inline plugin in list order, payload mutations
    /// visible to later plugins, handler errors isolated into a diagnostic.
    ///
    /// This is [`Self::emit`] minus the QuickJS adapter. It exists for
    /// emitters that already send the event through the runtime's direct
    /// handle (`ExtensionHandle::emit` / `emit_stream_update`, the agent
    /// loop's `LoopDeps::extensions`) and would otherwise double-dispatch the
    /// JS face: the Rust half still has to observe every live event, including
    /// in a builtin-only plan where no JS handler exists at all.
    ///
    /// Interest is the declared [`AgentPlugin::events`] contract: a plugin is
    /// handed exactly the events it declares ([`EventInterest::List`] lists
    /// them, [`EventInterest::All`] admits every one), and the default
    /// [`EventInterest::None`] admits none — the same answer
    /// [`Self::has_native_handlers`] gives, which every caller pre-gates on.
    /// Callers normally gate the whole fan-out on
    /// [`Self::has_native_handlers`].
    ///
    /// No registry refresh runs here: only the JS definition snapshot can move
    /// between dispatch and the registry, and this entry never touches the JS
    /// runtime.
    pub async fn emit_native(&self, event: &str, payload: &mut JsonValue) -> EmitOutcome {
        // A native-only fan-out may be the first thing a host dispatches
        // (`project_trust` runs during session assembly). Run the init hook
        // first, but only when the service context is already bound: `on_init`
        // is documented after `on_context`, and the SDK/CLI bind right after
        // construction. A pre-bind startup event leaves initialization to the
        // first `emit` (the first ordered dispatch).
        if !self.init_hooks_ran() && self.context().is_some() {
            let _ = self.run_init_hooks().await;
        }
        let mut acc = MergedEmit::new();
        for index in self
            .native_dispatch_snapshot()
            .events
            .dispatch_indices(event, false)
        {
            let plugin = &self.plugins[index];
            // A mutation-only handler (`None`) must only be pulled back into
            // the merged result when an EARLIER handler already produced one;
            // otherwise the merge would turn "no opinion" into "handled". For
            // `before_provider_request` that pull-back needs a body snapshot to
            // tell a real in-place rewrite from an untouched payload, so it is
            // taken only after a prior result exists — the common first-handler
            // path pays no full-body clone.
            let had_result = !acc.result.is_null();
            let before =
                (had_result && event == "before_provider_request").then(|| payload.clone());
            let outcome =
                dispatch_native_event(plugin, event, payload, self.native_call_timeout()).await;
            if let PluginEventOutcome::Error { error, .. } = &outcome {
                crate::ext_diag!("[ext] {event} native dispatch failed: {error}");
            }
            let carried = outcome.carries_payload_result();
            acc.merge(event, &plugin.info().path, outcome);
            // Typed results chain between native handlers exactly like they do
            // between JS handlers: the next handler sees the previous return
            // value in the shared payload.
            if carried {
                apply_merged_result_to_payload(event, payload, &acc.result);
            } else if had_result
                && (event != "before_provider_request"
                    || before.as_ref().is_none_or(|before| before != payload))
            {
                sync_payload_into_result(event, payload, &mut acc.result);
            }
            // `emit_native` is `emit` minus the JS adapter: a cancel/handled/
            // blocking outcome must short-circuit the remaining native plugins
            // exactly like it does on the ordered `emit` walk.
            if acc.stop {
                break;
            }
        }
        // `input` keeps the same in-place contract as `emit`: a native
        // handler may mutate `text`/`images` on the event and return only
        // `{action: "transform"}`; fill the omitted fields from the payload so
        // a native-only host does not drop an image or text rewrite.
        if event == "input"
            && acc.result.get("action").and_then(JsonValue::as_str) == Some("transform")
        {
            if let Some(result) = acc.result.as_object_mut() {
                if !result.contains_key("text") {
                    if let Some(text) = payload.get("text") {
                        result.insert("text".to_owned(), text.clone());
                    }
                }
                if !result.contains_key("images") {
                    if let Some(images) = payload.get("images") {
                        result.insert("images".to_owned(), images.clone());
                    }
                }
            }
        }
        EmitOutcome {
            result: acc.result,
            payload: if event == "tool_call" && payload.is_object() {
                payload.clone()
            } else {
                JsonValue::Null
            },
            errors: acc.errors,
        }
    }

    /// Install (or clear) the barrier into this host's session-level event
    /// queue. Called by the session-event bridge installer; a host whose
    /// session has no bridge leaves it `None` (flush is a no-op).
    pub fn set_session_event_flush(&self, flush: Option<SessionEventFlush>) {
        *self
            .session_event_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = flush;
    }

    /// Wait until every session-level event queued before this call has been
    /// dispatched to the plugin faces. No-op without a bridge.
    pub async fn flush_session_event_backlog(&self) {
        let flush = self
            .session_event_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(flush) = flush {
            flush().await;
        }
    }

    /// Whether `event` is one of the compaction-hook events that bypass the
    /// ordered `SessionEvent` queue and therefore must flush it first.
    fn flushes_session_event_backlog(event: &str) -> bool {
        matches!(
            event,
            "session_before_compact" | "session_compact" | "session_compact_failed"
        )
    }

    /// Dispatch one event through the ordered plugin list with the shared
    /// merge semantics. The payload may be mutated in place by handlers
    /// (`tool_call` input rewrites flow to later plugins and back to the
    /// host).
    pub async fn emit(&self, event: &str, payload: &mut JsonValue) -> anyhow::Result<EmitOutcome> {
        // `compaction_start`/`compaction_end` ride the session's ordered
        // SessionEvent backlog, while the compaction-hook events dispatched
        // here reach the same faces directly. Drain the backlog at the
        // boundary so a JS-only or native-only face observes
        // start → session_before_compact → session_compact → compaction_end
        // (and compaction_end → session_compact_failed) deterministically.
        // The barrier item is dispatched without calling `emit`, so this
        // cannot recurse.
        if Self::flushes_session_event_backlog(event) {
            self.flush_session_event_backlog().await;
        }
        // Lifecycle: `on_init` runs exactly once, before the first ordered
        // dispatch (the trait contract). The atomic load keeps the per-token
        // hot path free of a compare-and-swap after the first run.
        if !self.init_hooks_ran() && self.context().is_some() {
            let _ = self.run_init_hooks().await;
        }
        // `PI_TIMING=1`: one line per interesting lifecycle event, measured
        // once per process. The match runs before the env check so the hot
        // per-token events pay one string compare and nothing else.
        let event_started = matches!(
            event,
            "session_start" | "before_agent_start" | "input" | "resources_discover"
        )
        .then(crate::config::timings::start_phase)
        .flatten();
        let mut acc = MergedEmit::new();
        let include_js = self.js_event_dispatch_enabled();
        for index in self
            .native_dispatch_snapshot()
            .events
            .dispatch_indices(event, include_js)
        {
            let plugin = &self.plugins[index];
            // A runtime with no handler for this event must not pay a mailbox
            // round trip (same gate `dispatch_with_runtime` uses). The
            // `has_handlers` staleness window is conservative: it can admit one
            // harmless extra dispatch, never skip a live handler.
            if is_js_adapter(plugin) && !self.js.as_ref().is_some_and(|js| js.has_handlers(event)) {
                continue;
            }
            // See `emit_native`: the body snapshot exists only to tell a real
            // in-place `before_provider_request` rewrite from an untouched
            // payload after a previous result, so it is taken only then.
            let had_result = !acc.result.is_null();
            let before =
                (had_result && event == "before_provider_request").then(|| payload.clone());
            let outcome =
                dispatch_native_event(plugin, event, payload, self.native_call_timeout()).await;
            let carried = outcome.carries_payload_result();
            acc.merge(event, &plugin.info().path, outcome);
            // Cross-handler chaining: the next handler observes the previous
            // handler's typed replacement, exactly like the JS prelude does
            // inside one adapter dispatch (P2-01). A mutation-only handler
            // instead pulls its in-place edits back into the merged result —
            // only when there is a prior result to update.
            if carried {
                apply_merged_result_to_payload(event, payload, &acc.result);
            } else if had_result
                && (event != "before_provider_request"
                    || before.as_ref().is_none_or(|before| before != payload))
            {
                sync_payload_into_result(event, payload, &mut acc.result);
            }
            if acc.stop {
                break;
            }
        }
        // Kept on EVERY dispatch (not just registration-shaped events): a JS
        // handler may register a provider/MCP server/tool at any point, and the
        // next dispatch of any kind must observe it (`hook_coverage`'s
        // mcp_servers_change case drives a removal through `turn_start`). The
        // gate's cheap half is O(1) when the definitions did not move; only a
        // real definition change pays the deep read/rebuild.
        self.refresh_registry_if_changed().await;
        // `input`: an in-place `payload` rewrite is part of the handler
        // contract (upstream handlers mutate the event they receive). The
        // typed `Input` outcome carries the fields the handler returned; fill
        // in any field it omitted from the final payload so an image list (or
        // text) mutated in place is not silently dropped by consumers that
        // read only the merged result.
        if event == "input"
            && acc.result.get("action").and_then(JsonValue::as_str) == Some("transform")
        {
            if let Some(result) = acc.result.as_object_mut() {
                if !result.contains_key("text") {
                    if let Some(text) = payload.get("text") {
                        result.insert("text".to_owned(), text.clone());
                    }
                }
                if !result.contains_key("images") {
                    if let Some(images) = payload.get("images") {
                        result.insert("images".to_owned(), images.clone());
                    }
                }
            }
        }
        if let Some(event_started) = event_started {
            let label = format!("ext.event.{event}");
            crate::config::timings::log_phase_once(&label, &label, event_started.elapsed());
        }
        Ok(EmitOutcome {
            result: acc.result,
            // The payload mirror rides `tool_call` only — the documented
            // contract of `EmitOutcome::payload` ("only populated for
            // `tool_call`", the event whose `input` rewrite the outcome
            // carries). Every other event's payload reaches its caller through
            // the `&mut` above, so cloning the (possibly large) event tree into
            // this field was pure per-event cost: the provider-stream hook
            // emits once per parsed provider event and discards the outcome.
            payload: if event == "tool_call" && payload.is_object() {
                payload.clone()
            } else {
                JsonValue::Null
            },
            errors: acc.errors,
        })
    }

    /// The loop-facing unified dispatch (P2-01).
    ///
    /// [`Self::emit`] is the session-facing entry: it dispatches the host's
    /// own JS adapter at its ordered slot. The agent loop holds the JS handle
    /// separately (`LoopDeps::extensions`) and historically fanned out
    /// native-first, then JS — a different order and no cross-face result
    /// chaining. This entry walks the SAME ordered plugin list as
    /// [`Self::emit`], but dispatches the JS adapter through `runtime` (the
    /// caller's handle) when one is supplied. The JS adapter is never invoked
    /// twice: at its slot the caller's handle replaces the adapter's own.
    ///
    /// `runtime == None` preserves the host-only route (the adapter, if any,
    /// dispatches through the host's own handle). A caller-supplied handle the
    /// host does not own is dispatched before the native list, matching the
    /// historical JS-only-then-native merge.
    ///
    /// Result chaining is identical to [`Self::emit`]: after every step the
    /// merged typed result is mirrored into `payload`
    /// ([`apply_merged_result_to_payload`]), so a later handler — JS or
    /// native — observes the previous handler's replacement.
    pub async fn emit_with_runtime(
        &self,
        runtime: Option<&ExtensionHandle>,
        event: &str,
        payload: &mut JsonValue,
    ) -> anyhow::Result<EmitOutcome> {
        self.dispatch_with_runtime(runtime, event, payload, true)
            .await
    }

    /// Unfiltered hosted walk used by the tool-call/tool-result seam.
    ///
    /// `agent::tool_execution::dispatch_hosted_event` historically delivers
    /// result-contract events to EVERY native plugin, even one whose
    /// `events()` did not declare the event (the `todo` builtin's defensive
    /// `tool_result` arm relies on this). Keep that contract in the one
    /// host-owned ordered walk instead of a second merge-order twin.
    pub async fn emit_hosted_event(
        &self,
        runtime: Option<&ExtensionHandle>,
        event: &str,
        payload: &mut JsonValue,
    ) -> anyhow::Result<EmitOutcome> {
        self.dispatch_with_runtime(runtime, event, payload, false)
            .await
    }

    /// Shared implementation of [`Self::emit_with_runtime`] and
    /// [`Self::emit_hosted_event`]. `respect_native_interest` selects the
    /// declaration fence: `emit`/`emit_with_runtime` honor it; the hosted
    /// tool seam keeps its historical unfiltered walk.
    async fn dispatch_with_runtime(
        &self,
        runtime: Option<&ExtensionHandle>,
        event: &str,
        payload: &mut JsonValue,
        respect_native_interest: bool,
    ) -> anyhow::Result<EmitOutcome> {
        if Self::flushes_session_event_backlog(event) {
            self.flush_session_event_backlog().await;
        }
        if !self.init_hooks_ran() && self.context().is_some() {
            let _ = self.run_init_hooks().await;
        }
        let event_started = matches!(
            event,
            "session_start" | "before_agent_start" | "input" | "resources_discover"
        )
        .then(crate::config::timings::start_phase)
        .flatten();
        let mut acc = MergedEmit::new();
        let include_js = self.js_event_dispatch_enabled();
        let native_dispatch = self.native_dispatch_snapshot();
        let js_in_list = !native_dispatch.events.js_adapters.is_empty();
        // A caller-supplied handle the host does not own (a plan-only host, or
        // the print/SDK bridge) runs before the native list, preserving the
        // historical JS→native merge for that shape.
        if include_js && !js_in_list {
            if let Some(runtime) = runtime.filter(|runtime| runtime.has_handlers(event)) {
                let outcome = JsExtensionsPlugin::dispatch_with(runtime, event, payload).await;
                let carried = outcome.carries_payload_result();
                acc.merge(event, "<js-extensions>", outcome);
                if carried {
                    apply_merged_result_to_payload(event, payload, &acc.result);
                } else if !acc.result.is_null() {
                    sync_payload_into_result(event, payload, &mut acc.result);
                }
            }
        }
        // Both modes visit the same per-plugin body in ascending order: the
        // interest index (declaration-ordered) or every registered plugin.
        // The index list is tiny (at most one entry per plugin), so
        // materializing it keeps the body single-sourced.
        let indices: Vec<usize> = if respect_native_interest {
            native_dispatch
                .events
                .dispatch_indices(event, include_js)
                .collect()
        } else {
            // The historical unfiltered walk still honors registry liveness: a
            // plugin omitted by a rebuild must not keep receiving hosted
            // events through this seam either.
            (0..self.plugins.len())
                .filter(|index| native_dispatch.is_live(*index))
                .collect()
        };
        for index in indices {
            if acc.stop {
                break;
            }
            let plugin = &self.plugins[index];
            let outcome = if is_js_adapter(plugin) {
                match runtime {
                    Some(runtime) if include_js => {
                        if !runtime.has_handlers(event) {
                            continue;
                        }
                        JsExtensionsPlugin::dispatch_with(runtime, event, payload).await
                    }
                    Some(_) => continue,
                    None => {
                        // `include_js` also covers the shared-runtime
                        // fallback's `disable_js_event_dispatch`: a host that
                        // may not deliver into the JS runtime must skip its
                        // adapter even when the caller supplied no handle for
                        // the ordered slot.
                        if !include_js {
                            continue;
                        }
                        dispatch_native_event(plugin, event, payload, self.native_call_timeout())
                            .await
                    }
                }
            } else {
                dispatch_native_event(plugin, event, payload, self.native_call_timeout()).await
            };
            if let PluginEventOutcome::Error { error, .. } = &outcome {
                crate::ext_diag!("[ext] {event} dispatch failed: {error}");
            }
            let carried = outcome.carries_payload_result();
            acc.merge(event, &plugin.info().path, outcome);
            // Cross-handler chaining (P2-01): same rule as `emit` — only an
            // EARLIER result is updated by a mutation-only handler, so a first
            // `None` never turns into "handled" and no body snapshot is needed.
            if carried {
                apply_merged_result_to_payload(event, payload, &acc.result);
            } else if !acc.result.is_null() {
                sync_payload_into_result(event, payload, &mut acc.result);
            }
        }
        self.refresh_registry_if_changed().await;
        if event == "input"
            && acc.result.get("action").and_then(JsonValue::as_str) == Some("transform")
        {
            if let Some(result) = acc.result.as_object_mut() {
                if !result.contains_key("text") {
                    if let Some(text) = payload.get("text") {
                        result.insert("text".to_owned(), text.clone());
                    }
                }
                if !result.contains_key("images") {
                    if let Some(images) = payload.get("images") {
                        result.insert("images".to_owned(), images.clone());
                    }
                }
            }
        }
        if let Some(event_started) = event_started {
            let label = format!("ext.event.{event}");
            crate::config::timings::log_phase_once(&label, &label, event_started.elapsed());
        }
        Ok(EmitOutcome {
            result: acc.result,
            payload: if event == "tool_call" && payload.is_object() {
                payload.clone()
            } else {
                JsonValue::Null
            },
            errors: acc.errors,
        })
    }

    /// Whether the dispatch list contains any non-JS plugin.
    ///
    /// [`Self::emit`] dispatches the non-JS plugins in list order; a plugin
    /// observes exactly the events it declares ([`EventInterest::List`] lists
    /// them, [`EventInterest::All`] admits every one, the default
    /// [`EventInterest::None`] admits none). Emitters of informational
    /// events use this to decide whether the payload must be materialized as
    /// a `Value` for Rust consumers at all (see
    /// [`Self::emit_read_only_json`]).
    ///
    /// This is a COARSE check: it answers "does any native plugin exist", not
    /// "does any native plugin want THIS event". A host that attaches an
    /// always-present native plugin therefore answers `true` for every event.
    /// Event-specific emitters with an expensive payload (notably
    /// `session_tree`, the whole session forest) should gate on
    /// [`Self::has_native_handlers`] / [`Self::has_handlers`] for that event
    /// instead — a plugin that wants the event declares it in
    /// [`AgentPlugin::events`](crate::plugins::AgentPlugin::events).
    pub fn has_non_js_plugins(&self) -> bool {
        self.native_dispatch_snapshot().native_plugin_count > 0
    }

    /// Dispatch an informational event whose handler return value no consumer
    /// reads, through the JS runtime's reply-free entry
    /// (`__pir_dispatchEventReadOnly`).
    ///
    /// `payload_json` is the payload as PRE-RENDERED JSON text. That is the
    /// point of this entry: [`Self::emit`]'s JS adapter receives a `Value`,
    /// and the runtime's reply carries the (possibly mutated) payload back, so
    /// a deep payload — `session_tree` carries the whole session forest —
    /// would be re-parsed, cloned and dropped one `serde_json` stack frame per
    /// nesting level. Here the text goes to JS as text and nothing comes back.
    ///
    /// `payload` is the same event payload for the non-JS plugins, which are
    /// dispatched exactly like [`Self::emit`] does (list order, an explicit
    /// [`EventInterest::List`] filters, in-place mutations visible to later
    /// plugins). It is `None` only when the caller knows the dispatch list is
    /// JS-only ([`Self::has_non_js_plugins`]); a missing payload for a non-JS
    /// plugin is reported and that plugin is skipped rather than handed a
    /// fabricated value.
    ///
    /// The JS runtime is asked for the precise per-event handler answer
    /// ([`ExtensionHandle::has_handlers`]) before paying a mailbox round trip:
    /// the adapter's [`EventInterest::All`] is a "consult the runtime" marker,
    /// not a wildcard handler claim. JS handler mutations are not written back
    /// to later Rust plugins — the read-only entry builds no reply by
    /// contract — which is exactly the semantics for the informational events
    /// this entry serves.
    pub async fn emit_read_only_json(
        &self,
        event: &str,
        mut payload_json: String,
        mut payload: Option<&mut JsonValue>,
    ) {
        // `session_tree` can be the first dispatched event (tree navigation
        // before any prompt). Keep the one-shot init contract for this entry
        // too, so `on_init` precedes every dispatch entry point.
        if !self.init_hooks_ran() && self.context().is_some() {
            let _ = self.run_init_hooks().await;
        }
        // The JS adapter is handed the pre-rendered text by value. Count the
        // adapters that will actually receive it so the LAST one takes the
        // text by move: with the usual single adapter there is no clone at
        // all. `has_handlers` is consulted once here instead of once per JS
        // plugin in the loop.
        let native_dispatch = self.native_dispatch_snapshot();
        let js_dispatches = if self.js_event_dispatch_enabled()
            && self.js.as_ref().is_some_and(|js| js.has_handlers(event))
        {
            native_dispatch.events.js_adapters.len()
        } else {
            0
        };
        let mut js_seen = 0usize;
        let mut rust_visited = false;
        for index in native_dispatch.events.dispatch_indices(event, true) {
            let plugin = &self.plugins[index];
            if native_dispatch
                .events
                .js_adapters
                .binary_search(&index)
                .is_ok()
            {
                if js_dispatches == 0 {
                    continue;
                }
                let Some(js) = &self.js else { continue };
                js_seen += 1;
                // A non-JS plugin that ran before the adapter may have
                // mutated the payload: later plugins in `emit` see that
                // view, so the JS side must too. The re-render is iterative.
                if rust_visited {
                    if let Some(value) = payload.as_deref() {
                        payload_json =
                            crate::session_manager::json_depth::write_value_iteratively(value);
                    }
                }
                let text = if js_seen == js_dispatches {
                    std::mem::take(&mut payload_json)
                } else {
                    payload_json.clone()
                };
                if let Err(error) = js.emit_read_only(event, text).await {
                    crate::ext_diag!("[ext] {event} dispatch failed: {error}");
                }
                continue;
            }
            let Some(value) = payload.as_deref_mut() else {
                crate::ext_diag!(
                    "[ext] {event} read-only dispatch has no payload for a non-JS plugin"
                );
                continue;
            };
            rust_visited = true;
            if let PluginEventOutcome::Error { error, .. } =
                dispatch_native_event(plugin, event, value, self.native_call_timeout()).await
            {
                crate::ext_diag!("[ext] {event} dispatch failed: {error}");
            }
        }
        self.refresh_registry_if_changed().await;
    }

    /// Re-run registration for every plugin on the dispatch list and rebuild
    /// the shared registry (after JS loads / runtime registrations). The
    /// dispatch list itself is fixed at build time (builtin omission is
    /// plan-driven and the JS adapter has a stable identity); rebuilds only
    /// refresh registrations. Plugins dropped from that list by a failed
    /// `register()` are not re-run — their [`Self::registration_failures`]
    /// entries stand, and the rebuild carries them into the new registry's
    /// diagnostics.
    pub async fn rebuild_registry(&self) {
        self.rebuild_registry_with(None).await;
    }

    /// [`Self::rebuild_registry`] with an already-read JS definition snapshot
    /// (the one [`Self::refresh_registry_if_changed`] compared); `None` reads
    /// a fresh one, which is the always-fresh path `/reload` takes.
    async fn rebuild_registry_with(&self, read: Option<JsDefSnapshot>) {
        // One rebuild at a time: the registry and its native-dispatch
        // snapshot are committed by different fields, so concurrent passes
        // could otherwise pair a dispatch from pass A with the registry from
        // pass B.
        let _rebuild = self.rebuild_lock.lock().await;
        // Seed the pass with the STANDING failures (see
        // [`Self::standing_registration_failures`]): a rebuild re-runs
        // `register()` for the DISPATCH list only, and `build` removed every
        // plugin that failed from that list, so those failures have no later
        // pass that could re-observe them. Deriving the ledger from this
        // vector alone (an empty seed) would write "clean" over a real
        // failure — the same class of defect as the earlier `mem::take`. The
        // seed also keeps [`Self::diagnostics`] consistent with the ledger:
        // ONE diagnostic per standing failure, exactly the text
        // [`registrations_failed`] reads back.
        let mut diagnostics: Vec<PluginDiagnostic> = self
            .standing_registration_failures()
            .into_iter()
            .map(|failure| PluginDiagnostic {
                kind: super::registry::DiagnosticKind::Error,
                path: failure.path,
                message: format!("{}{}", REGISTRATION_FAILURE_PREFIX, failure.message),
            })
            .collect();
        // Read the JS defs BEFORE the registration pass they feed: a
        // definition registered mid-pass then lands on the "changed" side of
        // the next check (an idempotent extra rebuild) instead of being baked
        // into the snapshot and silently skipped. The runtime reads also stay
        // outside the lock writes below.
        let snapshot = match (read, &self.js) {
            (Some(snapshot), _) => Some(snapshot),
            (None, Some(js)) => {
                // The generation is read BEFORE the defs (see
                // [`JsDefSnapshot::generation`]); a write landing between the
                // two leaves the next check on the "moved" side.
                let generation = self.js_def_generation();
                Some(JsDefSnapshot {
                    fingerprints: self.read_js_def_fingerprints(js),
                    generation,
                })
            }
            (None, None) => None,
        };
        let indexed: Vec<(usize, Arc<dyn AgentPlugin>)> = self
            .plugins
            .iter()
            .enumerate()
            .map(|(source, plugin)| (source, Arc::clone(plugin)))
            .collect();
        let (registry, registration_failures) = build_registry(&indexed, &mut diagnostics);
        // The pass re-derived the ledger from the seeds above plus its own
        // results: a standing failure is still there, a dispatch-list path
        // that registers cleanly this time is gone, and a new error is
        // recorded. A rebuild can therefore never invent a clean ledger.
        *self
            .registration_failures
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = registration_failures;
        if let Some(snapshot) = snapshot {
            *self
                .js_defs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        }
        let survivors = registry.survivor_sources();
        *self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(registry);
        // Re-derive every native dispatch table from THIS pass's survivor set
        // and swap it as one `Arc`. A plugin omitted or failed by the rebuild
        // (a replaceable builtin) stops receiving native events, terminal
        // input and MCP refreshes immediately; the plugin list itself is not
        // compacted, so positions stay valid for later passes.
        let dispatch = NativeDispatch::build_survivors(&self.plugins, &survivors);
        *self
            .native_dispatch
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(dispatch);
        // Publish the snapshot before moving the generation (Release): a
        // reader that observes this generation with `Acquire` is guaranteed
        // to see the registry the rebuild just stored.
        self.registry_generation.fetch_add(1, Ordering::Release);
        // A rebuild is the only way a mode registered since the last bind
        // reaches the registry (a JS `pi.registerMode` is imported by the pass
        // above). Re-merge so the shared handle every bound context reads
        // carries it; without this the mode would exist in the registry and be
        // invisible to `/mode` until the next bind.
        let _ = self.current_mode_registry();
    }

    /// Consume the change signals and rebuild the registry when any moved,
    /// flushing the `mcp_servers_change` entries that rebuild queues.
    ///
    /// The signals that gate the rebuild:
    ///
    /// - the JS runtime's definition snapshot ([`JsDefFingerprints`], one
    ///   fingerprint per class [`JsExtensionsPlugin::register`] imports: JS
    ///   tool names, command name+description in export order, flag
    ///   name/type/description/default, shortcut key+description, provider
    ///   id+config, MCP-server name/config/extensionPath, full virtual-model
    ///   definitions) — so a handler that registers any of those without
    ///   changing its tool names is still published;
    /// - the `mcp` builtin manager's `tools_dirty` flag (MCP discovery
    ///   published a server's tool list).
    ///
    /// An unchanged snapshot is the idle case: no rebuild and no registration
    /// pass. The comparison is JS-only on both sides: the builtins re-register
    /// the same definitions every pass, so a full registry snapshot could
    /// never equal the JS defs and every check would rebuild (the
    /// always-rebuild this snapshot exists to skip). The rebuild re-commits
    /// the snapshot the pass consumed ([`Self::rebuild_registry_with`]), so
    /// the next check compares against what this pass actually consumed.
    ///
    /// # The gate and its O(1) fast path (invariant)
    ///
    /// The gate's guarantee is: **the registry is rebuilt exactly when a
    /// definition (or its order) changed, and a registration made during a
    /// dispatch is visible by the time `emit` returns.** Two halves keep it:
    ///
    /// - **Exact half** (always on): the defs are deep-read and compared
    ///   element-wise ([`JsDefFingerprints`]); only a real difference rebuilds.
    ///   A registration made during dispatch is already visible here: the
    ///   JS-registry classes were re-exported at the tail of the dispatch (the
    ///   runtime's own `registry_gen` early-out makes that export cheap and
    ///   skips it only when nothing was registered), and the classes written
    ///   straight through host fns (flags, providers, MCP servers, virtual
    ///   models) are read from runtime state directly.
    /// - **Cheap half** ([`DefGate`]): with a [`JsDefGenerationProbe`]
    ///   installed, an unchanged generation PROVES no definition write
    ///   happened since the committed snapshot was read, so the read is
    ///   skipped. A moved generation only re-enables the exact half — a
    ///   spurious bump (a renderer/widget registration the fingerprints do not
    ///   model) costs one read, never a rebuild. Without a probe the cheap
    ///   half cannot answer (`DefGate::Read(None)`) and the exact half runs on
    ///   every call, i.e. the pre-probe behavior.
    ///
    /// Soundness of the skip rests on the probe's contract
    /// ([`JsDefGenerationProbe`]): it must move on every write to a
    /// fingerprinted class. Only the runtime can know that (the writes happen
    /// behind its host fns), which is why the probe is installed by the
    /// runtime's owner and not derived here.
    ///
    /// Called at the end of every [`Self::emit`] and by the session's MCP
    /// wait hook ([`crate::agent_session::AgentSession::tool_call_wait_hook`])
    /// — the hook exists because the rebuild publishes pending MCP discovery
    /// (`tools_dirty`) and the narrowed `mcp` plugin interest leaves the
    /// emit-tail calls to events that some plugin actually handles.
    pub async fn refresh_registry_if_changed(&self) {
        let mut changed = false;
        // The snapshot this check read, re-committed when no rebuild consumes
        // it (`None` = the cheap half proved the committed one current).
        let mut read: Option<JsDefSnapshot> = None;
        if let Some(js) = &self.js {
            // The gate's cheap half first; every lock guard it takes ends
            // before the rebuild's await below.
            if let DefGate::Read(generation) = self.js_def_gate() {
                // Deep read outside the lock; compare under it.
                let fingerprints = self.read_js_def_fingerprints(js);
                let unchanged = {
                    let cached = self
                        .js_defs
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cached.fingerprints == fingerprints
                };
                changed |= !unchanged;
                read = Some(JsDefSnapshot {
                    fingerprints,
                    generation,
                });
            }
        }
        #[cfg(feature = "mcp")]
        if let Some(manager) = &self.mcp_manager {
            // Discovered tools changed (session-start connect, or a
            // `tools/list_changed` refresh during a call): rebuild so the
            // freshly listed `mcp__*` tools join the registry.
            changed |= manager.take_tools_dirty();
        }
        if changed {
            self.rebuild_registry_with(read).await;
        } else if let Some(snapshot) = read {
            // No rebuild, but the defs were read: re-commit with the
            // generation observed before that read, so the cheap half latches
            // (a spurious probe bump must not cost a read per call) and the
            // snapshot stays the one a future comparison is against.
            *self
                .js_defs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        }
        // The rebuild (or an earlier host-build registration pass) re-ran
        // `McpPlugin::register`, whose config sync and JS-def pass queue
        // `mcp_servers_change` entries. Flush at the enqueue point, ALWAYS:
        // the first `session_start` dispatch flushes the entries queued at
        // host build with no rebuild in between, and this call is where the
        // JS face (direct handle) and the native plugins (`emit_native`) get
        // their single copy each. An empty queue returns immediately, so the
        // no-change path only pays the follow-up/snapshot locks.
        #[cfg(feature = "mcp")]
        if let Some(mcp) = self.mcp_plugin() {
            mcp.flush_mcp_server_changes(self).await;
        }
    }

    /// The gate's O(1) half (see the invariant on
    /// [`Self::refresh_registry_if_changed`]): `Clean` only when an installed
    /// probe reports exactly the generation the committed snapshot was read at.
    fn js_def_gate(&self) -> DefGate {
        let Some(probe) = self.js_def_gen.as_ref() else {
            return DefGate::Read(None);
        };
        // Read the generation BEFORE the caller's defs read: a write landing
        // between the two keeps the next check on the "moved" side.
        let generation = probe();
        let cached = self
            .js_defs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cached.generation == Some(generation) {
            DefGate::Clean
        } else {
            DefGate::Read(Some(generation))
        }
    }

    /// The installed probe's current generation, when there is one.
    fn js_def_generation(&self) -> Option<u64> {
        self.js_def_gen.as_ref().map(|probe| probe())
    }

    /// Deep-read the JS definition snapshot — one clone of every definition
    /// class [`JsExtensionsPlugin::register`] imports. Counted by
    /// [`Self::js_def_fingerprint_reads`].
    fn read_js_def_fingerprints(&self, js: &ExtensionHandle) -> JsDefFingerprints {
        self.js_def_reads.fetch_add(1, Ordering::Relaxed);
        js_def_fingerprints(js)
    }

    /// How many deep JS-definition reads this host has performed (test probe
    /// for the gate: a clean emit with an installed [`JsDefGenerationProbe`]
    /// performs none).
    #[doc(hidden)]
    pub fn js_def_fingerprint_reads(&self) -> u64 {
        self.js_def_reads.load(Ordering::Relaxed)
    }

    /// Install (or clear) the O(1) definition-generation probe — the seam the
    /// runtime's owner (or a test) uses; see [`JsDefGenerationProbe`] for the
    /// contract the probe must satisfy.
    ///
    /// Installing one INVALIDATES the committed generation (never adopts the
    /// probe's current value): the snapshot was read before the install, so a
    /// write landing in between would otherwise be skipped. The next check
    /// therefore deep-reads once and latches from there.
    #[doc(hidden)]
    pub fn set_js_def_generation_probe(&mut self, probe: Option<JsDefGenerationProbe>) {
        self.js_def_gen = probe;
        self.js_defs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation = None;
    }

    /// The `mcp` builtin's shared manager, when the plugin is loaded (host
    /// seam for status surfaces and tests).
    #[cfg(feature = "mcp")]
    pub fn mcp_manager(&self) -> Option<&McpManagerHandle> {
        self.mcp_manager.as_ref()
    }

    /// The `phone` builtin's capability, when a surviving plugin offers one.
    ///
    /// A rebuild that omits the phone builtin stops returning it here; an
    /// adapter already installed on a live session slot keeps that slot until
    /// a reload/rebind replaces it (the slot is a Weak session handle, not a
    /// registry entry).
    #[cfg(feature = "phone")]
    pub fn phone_capability(&self) -> Option<&dyn super::capabilities::PhoneCapability> {
        let index = self.native_dispatch_snapshot().phone_plugin_index?;
        self.plugins.get(index)?.phone_capability()
    }

    /// The `mcp` builtin's capability, when it is loaded — the rebuild-time
    /// `mcp_servers_change` flush ([`Self::reload`] and
    /// [`Self::refresh_registry_if_changed`]) reaches the builtin through this
    /// instead of a concrete downcast.
    ///
    /// A rebuild that OMITS the builtin (a replaceable-plugin conflict) clears
    /// the dispatch position, so the omitted instance stops receiving the
    /// flush. The shared [`Self::mcp_manager`] handle stays attached: a
    /// replacement builtin shares it, and detaching it here would tear down
    /// connections the replacement still owns.
    #[cfg(feature = "mcp")]
    fn mcp_plugin(&self) -> Option<&dyn super::capabilities::McpCapability> {
        let index = self.native_dispatch_snapshot().mcp_plugin_index?;
        self.plugins.get(index)?.mcp_capability()
    }

    /// First-wins tool definitions across the unified registry.
    pub fn tool_defs(&self) -> Vec<crate::extensions::ToolDef> {
        self.registry()
            .resolved_tools()
            .into_iter()
            .map(|(def, _)| def.clone())
            .collect()
    }

    /// Execute a registered tool by name through its backend (Rust tool
    /// object or QuickJS) and return only the JS-wire result.
    ///
    /// A native Rust tool runs under a minimal [`ToolContext`]
    /// ([`ToolContext::new`] at the host cwd): callers that already hold the
    /// executing call's context must use [`Self::call_tool_with_context`] so
    /// the tool sees the real abort signal, session environment, nested-call
    /// capability, update channel and background flag.
    ///
    /// [`ToolContext`]: crate::agent::tool_execution::ToolContext
    /// [`ToolContext::new`]: crate::agent::tool_execution::ToolContext::new
    pub async fn call_tool(
        &self,
        name: &str,
        tool_call_id: &str,
        params: &JsonValue,
    ) -> anyhow::Result<ToolResult> {
        let ctx = crate::agent::tool_execution::ToolContext::new(self.cwd.clone());
        Ok(self
            .call_tool_with_context(name, tool_call_id, params, &ctx)
            .await?
            .result)
    }

    /// Execute a registered tool by name with the CALLER'S full
    /// [`ToolContext`](crate::agent::tool_execution::ToolContext).
    ///
    /// This is the native-call seam: a Rust plugin tool runs exactly like a
    /// core tool (same abort signal, session environment, nested executor,
    /// live update channel and background flag) instead of through a
    /// synthetic context carrying only the cwd. The resolution order is the
    /// unified registry's (ordered plugin list, first registration per name
    /// wins), so a native call is dispatched by the same order the model's
    /// calls use.
    ///
    /// Image fidelity: a native tool's result images are returned both in
    /// [`ToolCallOutcome::images`] and as `{type: "image"}` content items, so
    /// neither the structured return nor the JS-wire result silently drops
    /// them.
    pub async fn call_tool_with_context(
        &self,
        name: &str,
        tool_call_id: &str,
        params: &JsonValue,
        ctx: &crate::agent::tool_execution::ToolContext,
    ) -> anyhow::Result<ToolCallOutcome> {
        // Only the backend is needed here. The old path materialized the
        // whole resolved tool list (a `Vec` + a name set per call) and cloned
        // the matching `ToolDef` (schema JSON included) on every plugin tool
        // call; `tool_backend` answers the same first-wins question with no
        // allocation, and the backend clone is the cheap `Arc`/enum bump
        // `ToolBackend` already derives.
        let registry = self.registry();
        let Some(backend) = registry.tool_backend(name).cloned() else {
            anyhow::bail!("tool `{name}` is not registered by any plugin");
        };
        match backend {
            ToolBackend::Rust(tool) => {
                let run = tool.run(params, ctx);
                let result = match self.native_call_timeout() {
                    Some(limit) => tokio::time::timeout(limit, run).await.map_err(|_| {
                        anyhow::anyhow!("tool `{name}` timed out after {} ms", limit.as_millis())
                    })?,
                    None => run.await,
                };
                if result.is_error {
                    Err(anyhow::anyhow!("tool `{name}` failed: {}", result.content))
                } else {
                    // `tool.run` hands the result to this function with sole
                    // ownership, so move the payload fields into the wire
                    // result: the text, details JSON and structured JSON are
                    // the large objects on this path and were deep-cloned for
                    // no reason (the caller drops the native result here).
                    let crate::agent::tool_batch::ToolResult {
                        content: text,
                        images,
                        details,
                        structured_content,
                        terminate,
                        ..
                    } = result;
                    let mut content = Vec::with_capacity(1 + images.len());
                    content.push(crate::extensions::ContentItem::text(text));
                    // Images are the one dual-representation field: the same
                    // block must appear both in `images` and as a wire
                    // `{type:"image"}` item, and `ImageContent` owns its
                    // base64 `String`, so this copy is required (not a
                    // redundant clone).
                    for image in &images {
                        content.push(crate::extensions::ContentItem::image(
                            image.data.clone(),
                            image.mime_type.clone(),
                        ));
                    }
                    Ok(ToolCallOutcome {
                        result: ToolResult {
                            content,
                            details: details.unwrap_or(JsonValue::Null),
                            structured_content: structured_content.unwrap_or(JsonValue::Null),
                            terminate,
                        },
                        images,
                    })
                }
            }
            ToolBackend::Js { .. } => {
                let Some(js) = &self.js else {
                    anyhow::bail!("tool `{name}` has no JS runtime");
                };
                let result = js.call_tool(name, tool_call_id, params).await?;
                // A JS tool's image blocks already travel in `content`
                // (`{type:"image", data, mimeType}`); surface them in the
                // structured return as well.
                let images = result
                    .content
                    .iter()
                    .filter(|item| item.kind == "image")
                    .filter_map(|item| {
                        Some(pir_ai_types::ImageContent {
                            data: item.data.clone()?,
                            mime_type: item
                                .mime_type
                                .clone()
                                .unwrap_or_else(|| "image/png".to_owned()),
                        })
                    })
                    .collect();
                Ok(ToolCallOutcome { result, images })
            }
        }
    }

    /// Execute a slash command by resolved invocation name. Rust command
    /// handlers run natively; JS commands dispatch through the runtime.
    pub async fn dispatch_command(
        &self,
        name: &str,
        args: &str,
    ) -> anyhow::Result<crate::extensions::CommandOutcome> {
        // Resolve the one matching command from the build-time table; the old
        // path materialized and cloned EVERY command just to find it.
        let resolved = self.registry().find_command(name);
        let Some(command) = resolved else {
            let Some(js) = &self.js else {
                anyhow::bail!("command `{name}` is not registered by any plugin");
            };
            return js.dispatch_command(name, args).await;
        };
        match command.backend {
            Some(CommandBackend::Rust(handler)) => {
                let outcome = match self.native_call_timeout() {
                    Some(limit) => {
                        tokio::time::timeout(limit, handler(args))
                            .await
                            .map_err(|_| {
                                anyhow::anyhow!(
                                    "command `{name}` timed out after {} ms",
                                    limit.as_millis()
                                )
                            })?
                    }
                    None => handler(args).await,
                };
                // A native command may change plugin state that only a
                // rebuild publishes (the `mcp` builtin's enable/disable/
                // exposure/remove mark the manager dirty). JS commands keep
                // their established dispatch path: the runtime's own emit
                // tail refreshes the registry.
                self.refresh_registry_if_changed().await;
                Ok(outcome)
            }
            Some(CommandBackend::Js) | None => {
                let Some(js) = &self.js else {
                    anyhow::bail!("command `{name}` has no JS runtime");
                };
                // Dispatch the exact registration, not the first extension
                // that happens to export the declared name: `dup:2` must
                // reach the second `dup` handler. The `extId` from the wire
                // registration plus the resolved invocation name make both
                // the target and the name visible to the JS handler's ctx.
                let outcome = js
                    .dispatch_command_for_ext(
                        &command.def.name,
                        args,
                        command.def.ext_id,
                        &command.invocation_name,
                    )
                    .await;
                // The runtime refreshes its own def snapshot after a command;
                // the HOST registry (and its generation) must do the same so a
                // command that registers a tool/provider is visible to the
                // very next run instead of waiting for an unrelated emit.
                if outcome.is_ok() {
                    self.refresh_registry_if_changed().await;
                }
                outcome
            }
        }
    }

    /// Invoke a keyboard shortcut by its normalized keymap id
    /// (`plugin:<owner>:<canonical-key>`, see [`ShortcutSnapshot`]).
    ///
    /// This is the dispatch contract the TUI uses: the id names exactly one
    /// registration, so a keypress never depends on re-deriving a chord
    /// string (case, modifier order and alias differences are gone). Both
    /// backends share this one path — a Rust handler runs under the native
    /// call timeout, a JS handler is forwarded to the runtime with the combo
    /// it registered — and both surface their errors as
    /// [`CommandOutcome`](crate::extensions::CommandOutcome) here.
    pub async fn invoke_shortcut_id(
        &self,
        id: &str,
    ) -> anyhow::Result<crate::extensions::CommandOutcome> {
        let registry = self.registry();
        let Some((def, backend)) = registry.shortcut_by_id(id) else {
            anyhow::bail!("shortcut `{id}` is not registered by any plugin");
        };
        // The registration's OWN key text (not the canonical id suffix): the
        // JS side keys its registry by the combo it was registered with.
        let key = def.key.clone();
        let backend = backend.cloned();
        drop(registry);
        match backend {
            Some(ShortcutBackend::Rust(handler)) => {
                let outcome = match self.native_call_timeout() {
                    Some(limit) => tokio::time::timeout(limit, handler()).await.map_err(|_| {
                        anyhow::anyhow!("shortcut `{id}` timed out after {} ms", limit.as_millis())
                    })?,
                    None => handler().await,
                };
                Ok(outcome)
            }
            Some(ShortcutBackend::Js) | None => {
                let Some(js) = &self.js else {
                    anyhow::bail!("shortcut `{id}` has no JS runtime");
                };
                let outcome = js.invoke_shortcut(&key).await;
                // Same host-registry refresh as `dispatch_command`'s JS arm: a
                // shortcut may register tools/providers too.
                if outcome.is_ok() {
                    self.refresh_registry_if_changed().await;
                }
                outcome
            }
        }
    }

    /// Invoke a keyboard shortcut (unified resolution happens in the
    /// registry; the TUI calls this with a resolved binding's key).
    ///
    /// An argument that is a normalized keymap id (starts with `plugin:`)
    /// routes to [`Self::invoke_shortcut_id`]; anything else keeps the legacy
    /// chord-string lookup (last registration wins).
    pub async fn invoke_shortcut(
        &self,
        key: &str,
    ) -> anyhow::Result<crate::extensions::CommandOutcome> {
        if Self::is_shortcut_id(key) {
            return self.invoke_shortcut_id(key).await;
        }
        // Borrow the matching registration (last wins, the same answer
        // `resolve_shortcuts` gives with no reserved-key overrides) instead of
        // cloning and sorting the whole shortcut set per keypress.
        let registry = self.registry();
        let resolved = registry
            .shortcut(key)
            .and_then(|(_, backend)| backend.cloned());
        match resolved {
            Some(ShortcutBackend::Rust(handler)) => {
                let outcome = match self.native_call_timeout() {
                    Some(limit) => tokio::time::timeout(limit, handler()).await.map_err(|_| {
                        anyhow::anyhow!("shortcut `{key}` timed out after {} ms", limit.as_millis())
                    })?,
                    None => handler().await,
                };
                Ok(outcome)
            }
            Some(ShortcutBackend::Js) | None => {
                let Some(js) = &self.js else {
                    anyhow::bail!("shortcut `{key}` has no JS runtime");
                };
                let outcome = js.invoke_shortcut(key).await;
                // Same host-registry refresh as `dispatch_command`'s JS arm: a
                // shortcut may register tools/providers too.
                if outcome.is_ok() {
                    self.refresh_registry_if_changed().await;
                }
                outcome
            }
        }
    }

    /// Emit `session_shutdown {reason}` to the NATIVE plugins only.
    ///
    /// Upstream tears the extension runtime down with `session_shutdown` on
    /// quit and reload; the JS face receives its own event from the actor
    /// lifecycle ([`ExtensionHandle::shutdown`] for quit,
    /// [`ExtensionHandle::reload`] for reload), so this helper must never
    /// reach the JS adapter — [`Self::emit_native`] skips it, keeping the
    /// event exactly-once on both faces.
    async fn emit_native_session_shutdown(&self, reason: &str, target_session_file: Option<&str>) {
        if !self.has_native_handlers("session_shutdown") {
            return;
        }
        let mut payload = session_shutdown_payload(reason, target_session_file);
        self.emit_native("session_shutdown", &mut payload).await;
    }

    /// Emit `session_start {reason}` to the NATIVE plugins only.
    ///
    /// The counterpart of [`Self::emit_native_session_shutdown`]: the JS face
    /// receives its own reload `session_start` from the actor lifecycle
    /// ([`ExtensionHandle::reload`]), so this helper must never reach the JS
    /// adapter — [`Self::emit_native`] skips it, keeping the event
    /// exactly-once on both faces.
    async fn emit_native_session_start(&self, reason: &str) {
        if !self.has_native_handlers("session_start") {
            return;
        }
        let mut payload = serde_json::json!({
            "type": "session_start",
            "reason": reason,
        });
        self.emit_native("session_start", &mut payload).await;
    }

    /// Enter one native UI prompt, returning `true` when it is the OUTERMOST
    /// active prompt. Only then does the caller emit `ui_prompt_start`
    /// (upstream `withUIPrompt`: `const outerPrompt = this.uiPromptDepth++
    /// === 0`, runner.ts:589-593).
    pub fn begin_ui_prompt(&self, kind: &str, title: &str) -> bool {
        let mut state = self
            .ui_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.depth = state.depth.saturating_add(1);
        if state.depth == 1 {
            state.active = Some((kind.to_owned(), title.to_owned()));
            // M27: the start flag belongs to the SCOPE, not to the dialog
            // handle that emitted it: the outer dialog can be cancelled before
            // the nested one closes the depth, and the end must still fire.
            state.start_emitted = false;
            true
        } else {
            false
        }
    }

    /// Record that the outermost prompt's `ui_prompt_start` reached the
    /// native face. Until this is called the scope has no start for an end to
    /// balance (a drop during the start emit must not fabricate one).
    pub fn note_ui_prompt_start_emitted(&self) {
        let mut state = self
            .ui_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.depth > 0 {
            state.start_emitted = true;
        }
    }

    /// Leave one native UI prompt; `Some((kind, title))` when this closes the
    /// OUTERMOST prompt whose start was emitted, whose identity the single
    /// `ui_prompt_end` carries (upstream's `finish()` reads
    /// `activeUIPrompt`, not the closing inner dialog's fields). An unbalanced
    /// call — or a scope whose start never reached the native face — is a
    /// no-op (`None`).
    ///
    /// M27: the decision is made from the SHARED scope state. A nested dialog
    /// that finishes last returns the active (outer) identity even though IT
    /// never emitted the start; gating that on the dialog's own flag dropped
    /// the end event whenever the outer dialog was cancelled first.
    pub fn end_ui_prompt(&self) -> Option<(String, String)> {
        let mut state = self
            .ui_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.depth == 0 {
            return None;
        }
        state.depth -= 1;
        if state.depth == 0 {
            let active = state.active.take();
            let start_emitted = std::mem::replace(&mut state.start_emitted, false);
            if start_emitted {
                active
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Emit `session_shutdown {reason, targetSessionFile?}` to BOTH faces for
    /// a session replacement (upstream `teardownCurrent`, agent-session-
    /// runtime.ts:167-177): the outgoing runtime is torn down while the
    /// destination session file is already known.
    ///
    /// Unlike the quit/reload teardown ([`Self::shutdown`] /
    /// [`Self::reload`]), a session switch has no JS actor lifecycle of its
    /// own, so this goes through the unified [`Self::emit`] — each face
    /// observes the event exactly once.
    pub async fn emit_session_shutdown(&self, reason: &str, target_session_file: Option<&str>) {
        if !self.has_handlers("session_shutdown") {
            return;
        }
        let mut payload = session_shutdown_payload(reason, target_session_file);
        if let Err(error) = self.emit("session_shutdown", &mut payload).await {
            crate::ext_diag!("[ext] session_shutdown dispatch failed: {error}");
        }
    }

    /// Re-run every plugin's `on_reload` hook plus the JS `/reload`
    /// (lifecycle parity with the JS runtime).
    ///
    /// Native plugins observe the upstream teardown event first
    /// (`session_shutdown {reason: "reload"}`), then their `on_reload` hook —
    /// the same order `shutdown` applies for `quit`. The JS face gets its own
    /// reload lifecycle from the actor (`ExtensionHandle::reload`). After the
    /// JS reload (when one runs), the host emits the matching native
    /// `session_start {reason: "reload"}`, so a direct SDK
    /// [`Self::reload`] caller observes the complete
    /// `shutdown -> on_reload -> session_start` cycle exactly once. The same
    /// emission is owned here for [`Self::reload_native_plugins`], which
    /// keeps wasm/`AgentSession` hosts from having to duplicate it.
    ///
    /// A plugin whose `on_reload` fails is logged and does NOT abort the pass:
    /// every plugin still gets its hook, the JS reload still runs and the
    /// registry is still rebuilt — the same policy [`Self::shutdown`] applies
    /// to a failing `on_shutdown`. A failed JS reload still returns its error
    /// (the actor kept the previous runtime usable), before the rebuild: the
    /// rebuild would re-publish a registry built from a runtime that did not
    /// move.
    pub async fn reload(&self) -> anyhow::Result<()> {
        self.run_native_reload_hooks().await;
        if let Some(js) = &self.js {
            js.reload().await?;
        }
        self.emit_native_session_start("reload").await;
        self.publish_reload().await;
        Ok(())
    }

    /// The NATIVE half of [`Self::reload`], for hosts that drive the JS half
    /// themselves.
    ///
    /// The interactive host's extension dispatcher owns
    /// [`ExtensionHandle::reload`] (its status/error reporting and the UI's
    /// stale-status clearing are UI concerns), so its `/reload` reaches the
    /// plugin state through here — one hook pass, one
    /// `session_start {reason: "reload"}`, one rebuild, and the JS runtime is
    /// left to the dispatcher instead of being reloaded twice per command.
    /// Product caller:
    /// [`AgentSession::reload_plugins`](crate::agent_session::AgentSession::reload_plugins).
    /// [`Self::reload`] remains the composite entry point for hosts that have
    /// no dispatcher (the SDK, RPC, tests).
    pub async fn reload_native_plugins(&self) {
        self.run_native_reload_hooks().await;
        self.emit_native_session_start("reload").await;
        self.publish_reload().await;
    }

    /// `session_shutdown {reason: "reload"}` to the native plugins, then every
    /// plugin's `on_reload`. Failures are diagnostics, never an early return:
    /// one broken plugin must not keep the others (or the registry rebuild)
    /// from reloading.
    async fn run_native_reload_hooks(&self) {
        self.emit_native_session_shutdown("reload", None).await;
        for plugin in &self.plugins {
            if let Err(error) = self.run_lifecycle_hook(plugin.on_reload()).await {
                crate::ext_diag!(
                    "[plugins] plugin `{}` reload failed: {error}",
                    plugin.info().path
                );
            }
        }
    }

    /// Publish a completed reload: rebuild the registry (re-running every
    /// `register()`, so a reloaded config — codemode's settings, the `mcp`
    /// manager's torn-down connections, `todo`'s cleared replay cache — takes
    /// effect) and flush the `mcp_servers_change` entries that rebuild queued.
    async fn publish_reload(&self) {
        self.rebuild_registry().await;
        // The rebuild re-ran `McpPlugin::register`; flush the
        // `mcp_servers_change` entries it queued at the enqueue point (the
        // same JS + native fan-out the refresh tail uses).
        #[cfg(feature = "mcp")]
        if let Some(mcp) = self.mcp_plugin() {
            mcp.flush_mcp_server_changes(self).await;
        }
    }

    /// Run every plugin's `on_shutdown` hook exactly once (idempotent — the
    /// one-shot guard makes teardown racing double-fire a no-op). This is the
    /// host teardown path that makes plugin resource release reachable
    /// outside the SDK: the `mcp` builtin's graceful stdio close and process
    /// tree sweep run from here at session teardown.
    ///
    /// `session_shutdown {reason: "quit"}` reaches both faces before any
    /// `on_shutdown` hook: native plugins through the direct emit, the JS
    /// runtime through [`ExtensionHandle::shutdown`], which also stops the
    /// extension actor thread. A host borrowing another session's runtime
    /// ([`Self::mark_js_shared`]) skips the JS half.
    pub async fn shutdown(&self) {
        if self
            .shut_down
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        self.emit_native_session_shutdown("quit", None).await;
        if self.js_owned.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(js) = &self.js {
                if let Err(error) = js.shutdown().await {
                    crate::ext_diag!("[plugins] JS runtime shutdown failed: {error}");
                }
            }
        }
        for plugin in &self.plugins {
            if let Err(error) = self.run_lifecycle_hook(plugin.on_shutdown()).await {
                crate::ext_diag!(
                    "[plugins] plugin `{}` shutdown failed: {error}",
                    plugin.info().path
                );
            }
        }
    }

    // -- plumbing pass-throughs (session/TUI hosts) --------------------------

    /// The persisted `setActiveTools` override, if any.
    pub fn active_tools_override(&self) -> Option<Vec<String>> {
        self.js.as_ref().and_then(|js| js.active_tools_override())
    }

    /// Clear the extension abort state at the start of a fresh run.
    pub async fn clear_abort(&self) {
        if let Some(js) = &self.js {
            js.clear_abort().await;
        }
    }

    /// Abort the in-flight extension tool call.
    pub fn abort_current_call(&self) {
        if let Some(js) = &self.js {
            js.abort_current_call();
        }
    }

    /// Push one presentation notification from a native plugin. With a JS
    /// runtime attached the notification joins its bounded queue (the same
    /// stream `ctx.ui.notify` uses); without one it waits in the native
    /// queue until the host drains it.
    #[doc(hidden)]
    pub fn push_native_notification(&self, notification: crate::extensions::Notification) {
        if let Some(js) = &self.js {
            js.push_notification(notification);
            return;
        }
        const CAP: usize = 1024;
        let mut queue = self
            .native_notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.len() >= CAP {
            queue.pop_front();
        }
        queue.push_back(notification);
    }

    /// Drain notifications matching `predicate`, keeping the rest queued.
    pub fn take_notifications(
        &self,
        predicate: impl Fn(&crate::extensions::Notification) -> bool,
    ) -> Vec<crate::extensions::Notification> {
        let mut taken = match &self.js {
            Some(js) => js.take_notifications(|notification| predicate(notification)),
            None => Vec::new(),
        };
        let mut queue = self
            .native_notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut kept = VecDeque::with_capacity(queue.len());
        while let Some(notification) = queue.pop_front() {
            if predicate(&notification) {
                taken.push(notification);
            } else {
                kept.push_back(notification);
            }
        }
        *queue = kept;
        taken
    }

    /// How many presentation notifications are currently queued.
    pub fn pending_notification_count(&self) -> usize {
        let js = self
            .js
            .as_ref()
            .map(ExtensionHandle::pending_notification_count)
            .unwrap_or(0);
        let native = self
            .native_notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        js + native
    }

    /// Push the live session/model snapshot backing the `ctx` facade.
    ///
    /// Two consumers share one push: the ordered Rust plugin list
    /// ([`AgentPlugin::on_session_context`] — the `tool-repair` builtin's
    /// model-id reach for its `before_provider_request` gate) and the JS
    /// runtime handle the host owns. The Rust fan-out runs FIRST and
    /// independently of the JS handle, so a builtin/inline-only session (no
    /// extension runtime) still reaches its plugins.
    ///
    /// The snapshot is wrapped in one `Arc` per push and retained for
    /// [`Self::session_context_snapshot`] /
    /// [`Self::session_entries_snapshot`]; the native fan-out borrows it, and
    /// the JS runtime receives one clone only when a runtime exists (a
    /// Rust-only host never clones the payload).
    ///
    /// A panicking [`AgentPlugin::on_session_context`] is caught and logged:
    /// later plugins and the JS face still receive the snapshot.
    pub fn update_session_context(&self, snapshot: crate::extensions::SessionContextSnapshot) {
        let snapshot = Arc::new(snapshot);
        self.store_and_notify_native(Arc::clone(&snapshot));
        if let Some(js) = &self.js {
            // Share the SAME snapshot `Arc` with the JS runtime: it keeps the
            // value for the next prompt, and the native readers above already
            // hold a reference, so there is nothing to deep-copy (the old
            // `snapshot.as_ref().clone()` duplicated the whole session-entry
            // JSON on every push).
            js.update_session_context_shared(snapshot);
        }
    }

    /// [`Self::update_session_context`] for a session with no JS event face:
    /// store the snapshot and fan it out to the Rust plugin list, but never
    /// forward it to the JS handle. A host can own a handle it must not feed
    /// (the subagent child's shared-runtime fallback wraps the PARENT's
    /// actor), so the caller that skipped `event_extensions()` because of
    /// that fallback would otherwise leak the child's session state into the
    /// parent's `ctx`.
    pub fn update_session_context_native_only(
        &self,
        snapshot: crate::extensions::SessionContextSnapshot,
    ) {
        self.store_and_notify_native(Arc::new(snapshot));
    }

    fn store_and_notify_native(&self, snapshot: Arc<crate::extensions::SessionContextSnapshot>) {
        // Store before notifying: an `on_session_context` implementation may
        // read the service's snapshot and must observe this push.
        *self
            .session_context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&snapshot));
        *self
            .session_entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Arc::clone(&snapshot.entries));
        let live = self.native_dispatch_snapshot();
        for (index, plugin) in self.plugins.iter().enumerate() {
            if !live.is_live(index) {
                continue;
            }
            // Isolated like the event fan-out: a panicking context observer
            // must not keep the snapshot from later plugins (or the JS face).
            let _ = run_isolated_sync(plugin, "on_session_context", || {
                plugin.on_session_context(&snapshot)
            });
        }
    }

    /// The last session-context snapshot pushed through
    /// [`Self::update_session_context`], when any.
    ///
    /// Repeated reads return the same `Arc` — one allocation per push — so a
    /// reader (the live [`SessionService`](crate::plugins::plugin::services::SessionService)
    /// binding) can hand the typed snapshot out without re-serializing.
    pub fn session_context_snapshot(&self) -> Option<Arc<SessionContextSnapshot>> {
        self.session_context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The `entries` payload of the last pushed session-context snapshot, as
    /// its own `Arc`.
    ///
    /// This is the value `ctx.sessionManager.getEntries()` reflects; retaining
    /// it separately means `SessionService::entries()` returns the pushed
    /// `Arc` instead of deep-cloning it out of the snapshot.
    pub fn session_entries_snapshot(&self) -> Option<Arc<JsonValue>> {
        self.session_entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn update_model_registry(&self, models: JsonValue, providers: JsonValue) {
        if let Some(js) = &self.js {
            js.update_model_registry(models, providers);
        }
    }

    pub fn update_scoped_models(&self, scoped: JsonValue) {
        if let Some(js) = &self.js {
            js.update_scoped_models(scoped);
        }
    }

    pub fn set_thinking_level_value(&self, level: &str) {
        if let Some(js) = &self.js {
            js.set_thinking_level_value(level);
        }
    }

    pub fn set_system_prompt_value(&self, prompt: &str) {
        if let Some(js) = &self.js {
            js.set_system_prompt_value(prompt);
        }
    }

    pub fn set_call_timeout(&self, timeout: std::time::Duration) {
        if let Some(js) = &self.js {
            js.set_call_timeout(timeout);
        }
    }

    /// Override the per-call deadline applied to native (Rust) plugin
    /// `on_event`, tool and command handlers.
    ///
    /// The default is [`DEFAULT_NATIVE_CALL_TIMEOUT`]. Pass
    /// [`Duration::ZERO`](std::time::Duration::ZERO) to disable the deadline
    /// (embedders that guarantee their own cancellation); a timed-out handler
    /// is abandoned and its call reports a typed error, exactly like a handler
    /// error. Values above the extension 24 h ceiling are clamped, the same
    /// guard `extensionLimits` applies (an oversized `Instant + Duration`
    /// panics on Windows/macOS).
    pub fn set_native_call_timeout(&self, timeout: std::time::Duration) {
        let timeout = timeout.min(crate::extensions::limits::MAX_TIMEOUT);
        let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.native_call_timeout_ms.store(millis, Ordering::Relaxed);
    }

    /// The current native per-call deadline; `None` when disabled.
    pub fn native_call_timeout(&self) -> Option<std::time::Duration> {
        match self.native_call_timeout_ms.load(Ordering::Relaxed) {
            0 => None,
            millis => Some(std::time::Duration::from_millis(millis)),
        }
    }
}

/// Credential-environment disk loads performed by the live plugin services'
/// `has_auth` oracle since the last reset.
///
/// `#[doc(hidden)]` test/profiling probe: the live adapter (in
/// `agent_session::build::plugin_services`) increments this once per cold read
/// or background refresh, and a test pins "one read for N hot-path calls".
static LIVE_AUTH_DISK_READS: AtomicU64 = AtomicU64::new(0);

/// Record one credential-environment disk load (live services only).
pub fn record_live_auth_disk_read() {
    LIVE_AUTH_DISK_READS.fetch_add(1, Ordering::Relaxed);
}

/// Credential-environment disk loads performed by the live
/// [`ProviderService`](crate::plugins::services::ProviderService) binding
/// (`#[doc(hidden)]` test/profiling probe).
#[doc(hidden)]
pub fn live_auth_disk_reads() -> u64 {
    LIVE_AUTH_DISK_READS.load(Ordering::Relaxed)
}

/// Reset [`live_auth_disk_reads`] (`#[doc(hidden)]` test probe).
#[doc(hidden)]
pub fn reset_live_auth_disk_reads() {
    LIVE_AUTH_DISK_READS.store(0, Ordering::Relaxed);
}

mod dialogs;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use dialogs::*;
mod dispatch;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use dispatch::*;
mod registry;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use registry::*;
mod terminal_input;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use terminal_input::*;
