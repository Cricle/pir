//! Host side of the extension runtime: load, hook dispatch, registries.
//!
//! [`ExtensionRuntime`] owns the QuickJS runtime/context, injects the host
//! function table (`__pir_host.*`) and the JS prelude, and exposes the
//! load/dispatch APIs the pir session loop calls. Most of the legacy
//! `__pir_host.*` table still crosses the boundary as JSON strings; the newer
//! `__pir_native.*` tier passes live QuickJS values through C-ABI calls with
//! no string round-trip (see `native_bridge`).

#[cfg(feature = "js-engine")]
// One `pi.exec` call (child spawn, output budget, abort/cancel). The
// front-end's `executeTool`/`execAbort` host fns live in `pir-core` (they need
// the nested-tool scheduler) and drive this module through the public seam.
pub mod exec;
#[cfg(feature = "js-engine")]
mod host_functions;

/// Native (rquickjs C-ABI) value bridge — `__pir_native`, the JSON-free
/// counterpart to the `__pir_host` string envelope.
#[cfg(feature = "js-engine")]
pub mod native_bridge;

#[cfg(feature = "js-engine")]
pub mod host_op_stats;

use std::collections::HashMap;
#[cfg(feature = "js-engine")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

#[cfg(feature = "js-engine")]
use rquickjs::promise::MaybePromise;
#[cfg(feature = "js-engine")]
use rquickjs::{AsyncContext, AsyncRuntime, Error as JsError};
#[cfg(feature = "js-engine")]
use serde::Deserialize;
use serde_json::Value as JsonValue;

#[cfg(feature = "js-engine")]
use self::host_functions::register_host_functions;
#[cfg(feature = "js-engine")]
use super::api::HOST_PRELUDE;
// The configurable QuickJS resource limits (always compiled; the engine
// applies them, `RuntimeState` carries the resolved value).
use super::limits::ExtensionLimits;
// `LoadedExtension` / `ExtensionLoadError` are data types: they arrive through
// the `crate::types::*` glob re-export below.
#[cfg(feature = "js-engine")]
use super::loader::{discover_extensions, ExtensionModuleLoader, SourceCache};
// Submodule files resolve `super::transpile` / `super::loader` through these
// bindings (they were sibling paths when this code lived in mod.rs).
#[cfg(feature = "js-engine")]
use super::{loader, transpile};

// File-backed shim assets embedded below this module (the worker boot
// overlay), aggregated by `api::all_shims` for the byte-identity test.
// `DEFAULT_CALL_TIMEOUT` / `HOOK_CALL_TIMEOUT` live with the data types in
// `crate::types`; the glob re-export below brings them into scope.

/// The `api` label of a virtual (extension-registered) model.
///
/// `pir-core`'s `ai::virtual::VIRTUAL_MODEL_API` has the same value; the state
/// machinery keys on it to skip real-provider assumptions for such a model.
/// The string is part of the pushed session snapshot, so it must not change.
pub const VIRTUAL_MODEL_API: &str = "pi-virtual";

/// Bound for interactive `ctx.ui.*` dialog waits (the JS side resolves
/// `null` once it passes) and for the expiry sweep of dialog replies and
/// waiter registrations (P2-9).
pub const DIALOG_TIMEOUT: Duration = Duration::from_secs(600);

/// Grace period between a host command arriving during a *background* JS job
/// and the interrupt that makes the actor yield to it. Small enough that a
/// waiting prompt never notices (the measured pi-subagents advertisement scan
/// would otherwise hold the actor for minutes), large enough that a
/// continuation one microtask from finishing is not needlessly aborted.
pub const BACKGROUND_PREEMPT_GRACE: Duration = Duration::from_millis(100);

/// Monotonic milliseconds since the first call in this process (the
/// `AtomicU64` representation of a preemption instant; `Instant` itself is
/// not atomic).
pub fn monotonic_millis() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

thread_local! {
    /// The dispatch epoch of the future CURRENTLY BEING POLLED on this
    /// (actor) thread. Scoped to one `poll`, not to a future's lifetime: the
    /// actor interleaves spawned command tasks, so a suspended dispatch and a
    /// running one coexist on the same thread. A lifetime-scoped stack cannot
    /// model that (out-of-order completion pops another dispatch's entry); a
    /// poll-scoped cell always names the dispatch whose JS is executing.
    static DISPATCH_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The epoch of the dispatch whose JS is executing right now (`0` for
/// background continuations and host-thread calls).
pub fn current_dispatch_epoch() -> u64 {
    DISPATCH_EPOCH.with(std::cell::Cell::get)
}

/// Run one JS dispatch under `epoch`: every notification queued by its host
/// functions is tagged with it, so a caller that timed out can have its late
/// side effects dropped instead of applied to a later run. Epoch `0` is a
/// no-op wrapper (host-thread/background work is never abandoned this way).
///
/// The epoch is installed for the duration of each `poll` and the previous
/// value restored afterwards. Two dispatches interleaved on one thread
/// therefore never observe each other's epoch, regardless of completion order.
#[cfg(feature = "js-engine")]
pub fn with_dispatch_epoch<F: std::future::Future>(epoch: u64, future: F) -> WithDispatchEpoch<F> {
    WithDispatchEpoch {
        future: Box::pin(future),
        epoch,
    }
}

/// The poll-scoped future returned by [`with_dispatch_epoch`].
#[cfg(feature = "js-engine")]
pub struct WithDispatchEpoch<F: std::future::Future> {
    future: std::pin::Pin<Box<F>>,
    epoch: u64,
}

#[cfg(feature = "js-engine")]
impl<F: std::future::Future> std::future::Future for WithDispatchEpoch<F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        let previous = DISPATCH_EPOCH.with(|cell| cell.replace(this.epoch));
        let output = this.future.as_mut().poll(cx);
        DISPATCH_EPOCH.with(|cell| cell.set(previous));
        output
    }
}

/// Process-wide count of constructed QuickJS extension runtimes (the engine +
/// prelude boot in `ExtensionRuntime::new_with_state`). Always compiled so a
/// build without the `extensions` feature can still answer `0`.
///
/// Seam for the builtin-only startup regression (`tests/builtin_only_no_js.rs`):
/// a run whose extension plan has no on-disk JS path must NOT construct a
/// runtime, so the count is unchanged across
/// [`crate::agent_session::load_extension_runtime`].
static JS_RUNTIME_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Increment the [`JS_RUNTIME_BUILDS`] counter (called from the single
/// QuickJS construction path) and any [`watch_js_runtime_builds`] entry keyed
/// on this runtime's `cwd`.
#[cfg(feature = "js-engine")]
pub fn record_js_runtime_build(cwd: &Path) {
    JS_RUNTIME_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Production has no watchers: this is one uncontended mutex acquisition on
    // a path that already boots QuickJS + the prelude, so the cost is noise.
    let Some(watches) = try_js_runtime_build_watches() else {
        return;
    };
    let watched = watches
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(cwd)
        .cloned();
    if let Some(count) = watched {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How many QuickJS extension runtimes this process has constructed.
///
/// A builtin-only extension plan (only `builtin:<name>` paths) must leave
/// this unchanged: it runs on a plan-only [`crate::extensions::ExtensionHandle`]
/// with no engine. Regression seam for the ~10.6 MB builtin-only startup
/// cost; `0` in a build without the `extensions` feature.
///
/// NOTE for tests: this is PROCESS-WIDE, so an "unchanged" assertion is at the
/// mercy of every other suite in the same binary that builds a runtime. Use the
/// attributable [`watch_js_runtime_builds`] for those; this counter (and its
/// `count > before` direction) is only safe for "something was built".
#[doc(hidden)]
pub fn js_runtime_build_count() -> u64 {
    JS_RUNTIME_BUILDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// A build count for runtimes constructed with ONE `cwd`.
///
/// The attributable counterpart to [`js_runtime_build_count`], for assertions
/// that a runtime was NOT built. Tests pin a scratch `cwd` and this counts only
/// the runtimes built for it, so a concurrent suite building its own runtime
/// elsewhere in a merged harness cannot move the number. Deregisters on drop.
///
/// A caller that CANONICALIZES the cwd before building (the subagent child
/// resolves its `cwd` with `std::fs::canonicalize`) would otherwise miss the
/// watch: registration therefore also keys the canonical form of `cwd`. The
/// watch keys are what `record_js_runtime_build` compares against, so both the
/// raw and the resolved spelling of the same directory count.
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub struct JsRuntimeBuildWatch {
    keys: Vec<PathBuf>,
    count: Arc<AtomicU64>,
}

#[cfg(feature = "js-engine")]
impl JsRuntimeBuildWatch {
    /// How many runtimes with this watch's `cwd` have been constructed since
    /// the watch was created.
    #[doc(hidden)]
    pub fn count(&self) -> u64 {
        self.count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(feature = "js-engine")]
impl Drop for JsRuntimeBuildWatch {
    fn drop(&mut self) {
        if let Some(watches) = try_js_runtime_build_watches() {
            let mut watches = watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in &self.keys {
                watches.remove(key);
            }
        }
    }
}

/// Count QuickJS runtimes built for `cwd` — see [`JsRuntimeBuildWatch`].
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub fn watch_js_runtime_builds(cwd: &Path) -> JsRuntimeBuildWatch {
    let count = Arc::new(AtomicU64::new(0));
    // Register both spellings of the directory: the subagent child resolves its
    // cwd with `canonicalize` before building its runtime, so a raw-keyed watch
    // would never match it. A path that cannot be canonicalized (already
    // removed) simply has one key.
    let mut keys = vec![cwd.to_path_buf()];
    if let Ok(resolved) = std::fs::canonicalize(cwd) {
        if resolved != keys[0] {
            keys.push(resolved);
        }
    }
    {
        let mut watches = js_runtime_build_watches()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in &keys {
            watches.insert(key.clone(), Arc::clone(&count));
        }
    }
    JsRuntimeBuildWatch { keys, count }
}

/// The ONE watch registry. `record_js_runtime_build` reads it without creating
/// it ([`try_js_runtime_build_watches`]) so production never allocates a map;
/// [`watch_js_runtime_builds`] creates it on demand.
#[cfg(feature = "js-engine")]
fn js_runtime_build_watches_cell() -> &'static std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<AtomicU64>>>,
> {
    static WATCHES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<AtomicU64>>>,
    > = std::sync::OnceLock::new();
    &WATCHES
}

/// The watch registry, created on first use by [`watch_js_runtime_builds`].
#[cfg(feature = "js-engine")]
fn js_runtime_build_watches(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<AtomicU64>>> {
    js_runtime_build_watches_cell()
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// The watch registry WITHOUT creating it: `None` means no test has asked for a
/// watch, so the hot path returns immediately.
#[cfg(feature = "js-engine")]
fn try_js_runtime_build_watches(
) -> Option<&'static std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<AtomicU64>>>> {
    js_runtime_build_watches_cell().get()
}

#[cfg(feature = "js-engine")]
mod dispatch;
// Bounded, ordered backlog for fire-and-forget extension dispatches (the
// per-chunk `provider_stream_event` hook): one worker per backlog, bounded
// queue, sync non-blocking `push_with`.
mod backlog;
// Extension-originated stdio routing (`process.stdout/stderr.write` off the
// TUI frame; see the module docs).
// `runtime::runtime` holds the `ExtensionRuntime` impl split out of `mod.rs`.
// It is compiled as `engine` so the module is not a child of itself.
#[path = "runtime.rs"]
#[cfg(feature = "js-engine")]
mod engine;
#[cfg(feature = "js-engine")]
mod ext_stdio;
#[cfg(feature = "js-engine")]
mod hooks;
#[cfg(feature = "js-engine")]
mod ops;
// Allocator/runtime-construction seam (`PIR_QJS_ALLOC`); see the module docs.
#[cfg(feature = "js-engine")]
mod qjs_alloc;
// Tiered JIT attach for the `js-jit` feature. The module docs record the
// measured policy choice and the interpreter fallback contract. `pub(crate)` so
// [`ExtensionRuntime`] can name its handle field without re-exporting it.
#[cfg(feature = "js-engine")]
pub mod jit;
mod state;

// The engine and the crate's unit tests are the callers; keep the
// re-export present in every configuration.
pub use state::lock_state;
// Minimal current-thread `block_on`, used by the runtime's own async unit
// tests (the `js-jit` seam exercises a genuinely async attach).
#[cfg(feature = "js-engine")]
pub use engine::block_on;
#[cfg(any(feature = "js-engine", feature = "engine"))]
pub use state::recover_interrupted;
// Bounded fire-and-forget dispatch backlog (one worker task per instance, not
// per event); see the module docs and [`EventBacklog`].
pub use backlog::EventBacklog;
// The stack a `worker_threads` runtime requests of QuickJS. Public so the
// engine bound it must respect (rquickjs silently maps an oversized request
// to "no stack check"; see the constant's docs) is pinned by a test.
/// The worker boot overlays this module embeds (`worker_boot.js.txt`).
///
/// `api::all_shims` aggregates them with the shim registries; the accessor
/// keeps `host_functions` private while letting the registry include them.
#[cfg(feature = "js-engine")]
pub fn worker_shim_manifest() -> &'static [(&'static str, &'static crate::api::embedded::Shim)] {
    host_functions::worker_fns::SHIMS
}

#[cfg(feature = "js-engine")]
pub use host_functions::worker_fns::WORKER_JS_STACK_BYTES;
// The stdio routing rule (destination selection) is public so hosts/tests can
// state it directly; the write bridge stays crate-internal. See the module
// docs for the mode → destination → prefix table.
#[cfg(feature = "js-engine")]
pub use ext_stdio::{ext_stdio_route, ExtStdioRoute, MAX_ROUTED_WRITE_BYTES};
// The script runner (`main_cli/js_mode.rs`) seeds the same sandbox root for
// a standalone script entry that `load` seeds for extension entries. The
// bounded rejection log is public so its eviction invariant is testable
// without a live QuickJS runtime.
/// A child wait's condvar park probe (blocking-host wakeup regression).
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub use crate::pir_node::modules::child::{
    activity_park_probe_for_tests, append_base64_chunk_for_tests, sync_drain_wait_slice_for_tests,
};
/// Test seams for the idle drain backoff (integration tests live in
/// `tests/`; inline test modules are forbidden in `src/`).
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub use engine::{next_park_slice_for_tests, park_slice_bounds_for_tests};
#[cfg(feature = "js-engine")]
pub use engine::{package_entry_root, RejectionLog};
/// Test seams for the adaptive `workerRecvPoll` fallback and its idle-wait
/// probe (the worker registry/runtime stay private).
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub use host_functions::worker_fns::{
    live_worker_count_for_tests, live_worker_limit_for_tests, next_poll_slice_for_tests,
    orphaned_worker_count_for_tests, poll_slice_bounds_for_tests, test_recv_poll,
    test_register_worker, test_release_worker, test_set_live_worker_limit, test_worker_poll_wakes,
    test_worker_send, worker_count_for_tests, worker_limit_for_tests,
};
/// Live process-level host handle counts (generation-release regression).
#[doc(hidden)]
#[cfg(feature = "js-engine")]
pub use host_functions::{
    fs_watch_count_for_tests, host_resource_counts_for_generation, host_resource_counts_for_tests,
    HostResourceCounts,
};
// The `message_update` streaming wire (the delta-only per-delta wire built on
// the actor thread; see [`dispatch::message_update_stream_json`]) is public so
// the JS-contract and per-delta allocation tests can pin it against the
// reference construction
// ([`crate::agent::agent_loop::message_update_payload`]), together with the
// fallback snapshot serializer the JS accumulator uses for an unrecognised
// delta shape ([`dispatch::message_update_snapshot_json`]).
#[cfg(feature = "js-engine")]
pub(crate) use dispatch::message_update_snapshot_json_for_partial;
#[cfg(feature = "js-engine")]
pub use dispatch::{message_update_snapshot_json, message_update_stream_json};
#[cfg(feature = "js-engine")]
pub use dispatch::{tool_argument_diff, ToolArgumentDiff, ToolArgumentPatch};
// Definition/data types are engine-free and live in the always-compiled
// `crate::types`: re-exported here so the
// existing `runtime::<Type>` paths and the `use super::*` globs in this
// module's submodules keep resolving.
pub use crate::types::*;
/// Host-pushed `ctx.modelRegistry.complete` capability. Carries the resolved
/// session model identity the closure was built for plus the completion
/// closure itself ([`crate::types::CompleteFn`]); the JS-side op verifies
/// the requested model before running it (a mismatched model cannot be
/// completed through a closure built for another one — the honest failure is
/// a clear error, never a silently wrong request).
/// Called with a clone of each dialog request as it is pushed onto the
/// notification queue. Runs under the runtime state lock, so it must be
/// cheap and non-blocking (the host's bridge queues to a bounded channel).
pub type DialogObserver = Arc<dyn Fn(&Notification) + Send + Sync>;

#[derive(Clone)]
#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
pub struct HostCompletion {
    pub provider: String,
    pub model_id: String,
    pub complete: Arc<crate::types::CompleteFn>,
}

#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
pub struct RuntimeState {
    pub config: ExtensionConfig,
    /// Bootstrap-only UI fail-fast: async `ctx.ui.*` dialogs resolve with
    /// `null` instead of parking on the host sink. Set by the pre-trust
    /// bootstrap load before its `project_trust` dispatch and cleared before
    /// the runtime can be adopted as the live host.
    pub ui_fail_fast: bool,
    pub invalidated: bool,
    /// Abort flag for the currently running tool call; polled by the JS side
    /// and set by [`ExtensionRuntime::abort_current_call`] / `ctx.abort()`.
    pub tool_call_aborted: bool,
    /// Extension ids registered with the QuickJS side (via `registerExtId`),
    /// used by the `isActive` host function to reject unknown ids.
    pub registered_ext_ids: std::collections::BTreeSet<i64>,
    /// Session name as written by `pi.setSessionName`; read back by
    /// `pi.getSessionName` (initialized from `config.session_id`).
    pub session_name: Option<String>,
    /// Per-call JS dispatch timeout. Enforced twice: as a tokio deadline
    /// around the call AND as a QuickJS interrupt-handler deadline that
    /// actually aborts a runaway JS job, leaving the runtime usable.
    /// Mutable at runtime via
    /// [`crate::extensions::ExtensionHandle::set_call_timeout`]; initialized
    /// from the resolved [`ExtensionLimits`] (default [`DEFAULT_CALL_TIMEOUT`]).
    pub call_timeout: Duration,
    /// Deadline of reserved-prefix hook calls (`__pir_stream:` /
    /// `__pir_route:`): those keys route to a JS `streamSimple` / virtual-
    /// model `route` callback, where a real model backend may legitimately
    /// run for many minutes. Initialized from the resolved
    /// [`ExtensionLimits`] (default [`HOOK_CALL_TIMEOUT`]).
    pub hook_timeout: Duration,
    /// The resolved QuickJS resource limits this runtime was built with
    /// (explicit injection, or global settings + `PI_EXT_*` env + defaults).
    pub limits: ExtensionLimits,
    /// One-shot gate for the "JS heap is at N% of the configured limit"
    /// diagnostic: set when the warning fires, reset once memory usage drops
    /// back below the threshold — so a heap that hovers near the cap warns
    /// once per crossing, never once per call.
    pub memory_pressure_warned: bool,
    /// Last throttled heap sample (`memory_usage()` walks every allocation,
    /// so completed-call sampling is spaced out; see
    /// [`ExtensionRuntime::sample_memory_pressure`]).
    pub memory_pressure_last_sample: Option<std::time::Instant>,
    /// Current thinking level (updated by `pi.setThinkingLevel` and the
    /// session host snapshot).
    pub thinking_level: String,
    /// This runtime's generation key, published here so the HANDLE can report
    /// it: the generation lives on the actor-owned [`ExtensionRuntime`], while
    /// the shared state is reachable from every handle clone. Test seam for the
    /// generation-scoped release assertion
    /// (`host_functions::host_resource_counts_for_generation`).
    pub generation: u64,
    /// Host-pushed live session/model snapshot backing the `ctx` facade.
    ///
    /// `Arc`-shared with the plugin host that pushed it: the snapshot carries
    /// the serialized session entries (the whole transcript JSON), so a
    /// per-prompt deep copy just to hand the runtime the same value was the
    /// largest avoidable copy on the extension message bridge.
    pub session: Arc<SessionContextSnapshot>,
    /// Serialized scoped-model list (`ctx.scopedModels`).
    pub scoped_models: JsonValue,
    /// Serialized model registry snapshot (`ctx.modelRegistry`).
    pub model_registry: JsonValue,
    /// Host-pushed `BuildSystemPromptOptions` snapshot (upstream
    /// `before_agent_start.systemPromptOptions` / `ctx.getSystemPromptOptions`):
    /// the same normalized object the session's current system prompt was
    /// derived from. `Null` until the first prompt pushes one; the host fn
    /// falls back to the minimal `{cwd, customPrompt}` shape.
    pub system_prompt_options: JsonValue,
    /// Fingerprint of the session state the pushed options were derived from
    /// (live prompt text + declared tool set + MCP section). The session host
    /// recomputes the option object — which includes resource discovery — only
    /// when this changes, so a steady turn reuses the snapshot.
    pub system_prompt_options_key: String,
    /// Extension-registered provider definitions (`pi.registerProvider`),
    /// each `{id, config}` as provided. The session host converts these into
    /// real registry providers at the next prompt.
    pub provider_defs: Vec<JsonValue>,
    /// Extension-registered MCP servers (`pi.registerMcpServer`), each
    /// `{name, config}` as provided. The `mcp` builtin consumes them at the
    /// next registry rebuild (upstream `McpServerRegistry`).
    pub mcp_server_defs: Vec<JsonValue>,
    /// Extension-registered virtual-model definitions
    /// (`pi.registerVirtualModel`), each carrying `{...definition, source}`.
    /// The session host applies them to the provider registry's virtual-model
    /// overlay at the next prompt.
    pub virtual_model_defs: Vec<JsonValue>,
    /// `pi.registerMode` definitions (upstream has no equivalent): session
    /// modes an extension contributes. Same shape as `virtual_model_defs`.
    pub mode_defs: Vec<JsonValue>,

    pub flags: Vec<FlagDef>,
    pub flag_values: HashMap<String, FlagValue>,
    pub active_tools_override: Option<Vec<String>>,
    /// Host-pushed tool defs for the non-extension tools the JS facades must
    /// see: the session's core (builtin) tools, then every Rust-backend tool
    /// of the unified plugin registry (Rust builtins such as `subagent` /
    /// `tool_search` / `codemode`, plus MCP-discovered `mcp__*`
    /// rows) whose name no core def already covers — first name wins, CORE
    /// first, the same precedence [`crate::agent::tool_execution::merge_plugin_tools`]
    /// applies when the run registry is built. Defs, not bare names: the
    /// facades must expose the real description and parameter schema.
    /// JS-extension tools are NOT pushed here; they already arrive through
    /// [`Self::tool_defs`] (the QuickJS registry export).
    pub core_tools: Vec<ToolDef>,
    pub tool_defs: Vec<ToolDef>,
    /// Per-tool wire metadata the typed [`ToolDef`] does not model, keyed by
    /// tool name: the `reachesTools` marker (upstream
    /// `ToolDefinition.reachesTools`; the hook function itself stays in
    /// QuickJS, where `pi.getAllTools()` re-attaches it by name) and the raw
    /// `namespace` object carrying its `aliases` (upstream
    /// `ToolNamespace.aliases`). `getAllToolsJson` merges them back into the
    /// serialized definitions so `pi.getAllTools()` stays faithful.
    pub tool_extras: HashMap<String, JsonValue>,
    /// Memo for `getAllToolsJson`: the serialized tool-def array plus the
    /// fingerprint of the inputs it was built from ([`Self::core_tools`],
    /// [`Self::tool_defs`], [`Self::tool_extras`]). That host fn runs per
    /// tool-context creation and the array embeds every parameter schema, so
    /// the built string is cached; each call re-hashes the inputs (an
    /// allocation-free pass into a `DefaultHasher`, no JSON string built) and
    /// a mismatch — ANY change to the inputs, including a schema-only edit
    /// under an unchanged tool name — rebuilds the entry. A version counter
    /// bumped by the writers was rejected: the QuickJS registry export lives
    /// in a different module and writes `tool_defs`/`tool_extras` directly, so
    /// the memo validates against the data itself and can never serve a stale
    /// array.
    pub all_tools_json: Option<(u64, String)>,
    /// Native-tier companion to `all_tools_json`: the same memoized array as a
    /// JSON tree, so `__pir_native.getAllTools` never materializes a string.
    pub all_tools_value: Option<(u64, JsonValue)>,
    pub command_defs: Vec<CommandDef>,
    pub shortcut_defs: Vec<ShortcutDef>,
    /// Registered handler count per event name, refreshed with the registry
    /// and — counts-only — at the tail of every other JS entry point the actor
    /// runs ([`ExtensionRuntime::refresh_handler_counts`]); backs the
    /// fast-path `has_handlers` check.
    pub handler_counts: HashMap<String, usize>,
    /// Monotone generation counter of JS handler-table mutations: `pi.on(...)`
    /// registration and its unsubscribe splice (plus the `refreshModels` row
    /// `pi.registerProvider` installs directly) each bump it through the
    /// `handlersDirty` host function. A plain `u64` inside this
    /// mutex-guarded state — read and written under the existing lock, one
    /// word per access, no new synchronization.
    pub handlers_gen: u64,
    /// The [`Self::handlers_gen`] value read BEFORE the export whose counts
    /// were installed as the current [`Self::handler_counts`]; written
    /// together with (and after) those counts.
    ///
    /// A generation, not a bool: the window between the JS export and the Rust
    /// install still allows a registration to land, so the snapshot needs a
    /// timestamp-like stamp rather than a "something changed" flag. With the
    /// pair `(counts, gen@export)` a synchronous reader on any thread can
    /// decide staleness — `handlers_gen != handlers_snapshot_gen` means a
    /// mutation landed after that export and the counts may miss it, so
    /// `has_handlers` conservatively answers `true`: only the dirty window
    /// pays (one emission round-trip that may find no handler — harmless),
    /// while equal generations mean the fast path costs exactly what it did
    /// before (the counts lookup plus two word loads).
    pub handlers_snapshot_gen: u64,
    /// Monotone generation counter of JS registry mutations: every
    /// `register*`/`unregister` path that can change the JSON produced by
    /// `__pir_exportRegistryJson` (tools, commands, shortcuts, renderer
    /// buckets, `setWidget` factories, load discard) bumps it through the
    /// `registryDirty` host function. [`ExtensionRuntime::refresh_registry`]
    /// early-outs while
    /// `registry_gen == registry_snapshot_gen`: the expensive export (every
    /// tool schema, command, shortcut and renderer serialized and re-parsed)
    /// would republish exactly what the last export installed.
    pub registry_gen: u64,
    /// The [`Self::registry_gen`] value read BEFORE the export whose registry
    /// snapshot is currently installed; written together with (and after)
    /// that snapshot. Unequal generations mean a JS registration landed after
    /// the snapshot was taken, so the next `refresh_registry` must re-export
    /// (conservative: a bump can only cause an extra refresh, never a missed
    /// registration).
    pub registry_snapshot_gen: u64,
    /// Monotone generation counter of every write to a definition class the
    /// plugin host's registry gate fingerprints (`JsDefFingerprints`: JS tool
    /// names, command name+description, flag, shortcut, provider, MCP-server
    /// and virtual-model definitions).
    ///
    /// Deliberately DISTINCT from [`Self::registry_gen`]: the classes written
    /// straight through host fns (flags, providers, MCP servers, virtual
    /// models) never appear in the `__pir_exportRegistryJson` output, so
    /// moving `registry_gen` for them would force that expensive re-export for
    /// nothing. Conversely the JS-registry classes (tools, commands,
    /// shortcuts) move both counters: `registry_gen` to re-export, and this
    /// one so the host's gate knows the exported definitions may have moved
    /// (the commit of the export moves it too, closing the window between the
    /// JS write and the export that actually publishes it).
    ///
    /// The only consumer is the host-side `JsDefGenerationProbe`
    /// (`crate::plugins::host::JsDefGenerationProbe`): a moved value makes the
    /// host re-read and compare the fingerprints on its next emit, while an
    /// unchanged value proves no definition write happened since the host's
    /// committed snapshot, so the host skips that deep read. Like the other
    /// generations here it is a plain `u64` inside the mutex-guarded state:
    /// read and written under the existing lock, one word per access, no new
    /// synchronization.
    pub defs_gen: u64,
    /// Paths of the last `load` call (re-used by `/reload`).
    pub load_paths: Vec<PathBuf>,
    /// Whether a `/reload` is currently running (double-load guard).
    pub reloading: bool,
    /// Queued side effects tagged with the dispatch epoch that produced them
    /// (`0` = no dispatch in flight, e.g. a background continuation): an
    /// epoch whose dispatch the caller abandoned is filtered out instead of
    /// reaching a later run.
    pub notifications: Vec<(u64, Notification)>,
    /// Observer told about every `DialogRequest` the moment it is queued
    /// (before any UI drain consumes it). The host installs one so a dialog
    /// opened by a NATIVE `UiService` call — or by JS `ctx.ui.*` — also
    /// reaches the native plugin fan-out as an `extension_ui_request` event,
    /// even on a `has_ui` host whose TUI drain owns the queue itself. The
    /// observer observes only: the notification stays queued for the UI.
    pub dialog_observer: Option<DialogObserver>,
    /// Merged effective settings snapshot (upstream `getSettings()`); pushed
    /// by the session host. `Null` when no host pushed one.
    pub settings: JsonValue,
    /// Builtin (Rust plugin) commands pushed by the session host so
    /// `getCommands()` reports them alongside extension commands.
    pub builtin_commands: Vec<CommandDef>,
    /// Provider ids with a usable credential (session-host-pushed); backs the
    /// `pi.setModel` "no credential" `false` result.
    pub authenticated_providers: Vec<String>,
    /// Whether [`Self::authenticated_providers`] reflects a real credential
    /// load. `false` before the first push means the host cannot check
    /// (permissive); `true` makes even an EMPTY list authoritative — a
    /// successful load that found no credentials must answer "no auth", not
    /// fall back to the permissive default.
    pub authenticated_providers_known: bool,
    /// Opaque per-call host objects, keyed by tool call id (upstream
    /// `ctx.executeTool` round-trip).
    ///
    /// The value's concrete type belongs to the front end: the agent binds a
    /// `NestedToolExecutor`, a bare runtime binds nothing. The runtime only
    /// stores and hands the `Arc` back; the `executeTool` host fn (which the
    /// front end registers through `HostFnExtension`) downcasts to its own
    /// type. Each entry is an `Arc` so a lookup is an O(1) refcount bump and
    /// the host fn can hold it across an `.await` without the state lock.
    pub nested_executors: HashMap<String, Arc<dyn std::any::Any + Send + Sync>>,
    /// Pending dialog replies (`dialog id` -> (value, inserted_at, ttl)),
    /// written by the TUI via `ExtensionHandle::respond_dialog` and awaited
    /// by the dialog host functions. `ttl` is the waiter's effective wait
    /// (request-level `timeout` when it had one, else the global dialog TTL)
    /// and drives the expiry sweep (P2-9): entries whose waiter died are
    /// removed once older than that wait instead of accumulating.
    pub dialog_responses: HashMap<String, (JsonValue, std::time::Instant, Duration)>,
    /// Per-dialog wait notifications (P1-3): `dialog id` ->
    /// (notify, created_at, waiter ttl). One Notify per dialog id, so a
    /// reply wakes exactly its own waiter — a shared `notify_one` could wake
    /// the wrong waiter, whose re-check would consume the permit and stall
    /// the answered dialog's JS await for up to the dialog timeout. The
    /// per-waiter ttl (request-level `timeout` overrides the global dialog
    /// TTL) keeps the expiry sweep from evicting a LIVE waiter just because
    /// the global TTL is shorter (upstream `opts.timeout` semantics,
    /// types.ts:117-118).
    pub dialog_notifies: HashMap<
        String,
        (
            std::sync::Arc<tokio::sync::Notify>,
            std::time::Instant,
            Duration,
        ),
    >,
    /// TTL for dialog replies / waiters (test-injectable via
    /// `ExtensionHandle::set_dialog_ttl`; default [`DIALOG_TIMEOUT`]).
    pub dialog_ttl: Duration,
    /// Shared `ctx.ui.getToolsExpanded` / `setToolsExpanded` cell (upstream
    /// types.ts:296-299). The TUI holds a clone for tool-call rendering and
    /// its Ctrl+O toggle, so one `Arc<AtomicBool>` is the single source of
    /// truth for both faces: an extension toggle restyles the live transcript
    /// on the next frame, and a TUI toggle is visible to the next
    /// `getToolsExpanded()` call. Exactly one cell per runtime (never a
    /// second JS-local copy).
    pub tools_expanded: Arc<std::sync::atomic::AtomicBool>,
    /// Number of live `ctx.ui.onTerminalInput` handlers in the JS prelude
    /// (`state.terminalInputHandlers`). Kept as an `AtomicUsize` shared with
    /// the public [`ExtensionHandle`](crate::extensions::ExtensionHandle) so
    /// the TUI's per-input fast path is one atomic load and never takes the
    /// runtime state lock. The prelude publishes every register/unregister
    /// through the `terminalInputHandlers` host function.
    pub terminal_input_handlers: Arc<std::sync::atomic::AtomicUsize>,
    /// Renderer registrations exported from the JS registry
    /// (`registerMessageRenderer` / `registerEntryRenderer` /
    /// `registerMarkdownTransformer` / `registerToolRenderer`).
    pub renderer_defs: JsonValue,
    /// Monotonic dialog correlation id counter.
    pub next_dialog_id: u64,
    /// Host-pushed completion capability backing `ctx.modelRegistry.complete`
    /// for providers the host executes (`__pir_host.modelCompleteJson`). The
    /// session host pushes `AgentSession::complete_fn_for(current model)` on
    /// every prompt ([`crate::agent_session::AgentSession::push_session_context`]);
    /// `None` (headless/script hosts, or a host that never pushed) makes the
    /// op fail closed with a clear error.
    pub host_completion: Option<HostCompletion>,
    /// Live editor text snapshot pushed by the TUI host (backing the sync
    /// `ctx.ui.getEditorText()`); host-pushed state, survives reloads.
    pub editor_text: String,
    /// Host-pushed theme registry backing `ui.getThemes()` / `ui.getTheme` /
    /// `ui.setTheme`: `{themes: [{name, path}], current: name,
    /// snapshots: {name: snapshot}}`. Host-pushed state, survives reloads.
    pub theme_registry: JsonValue,
    /// Host-pushed resolved keybinding text (`{id: "ctrl+o", ...}`) backing
    /// the `keyText`/`keyHint` functions injected into extension render
    /// contexts (upstream #11630). The TUI pushes its settings-resolved map;
    /// headless hosts never push, so unbound ids render as empty — upstream
    /// RPC/print never install app keybindings either. Host-pushed state,
    /// survives reloads.
    pub keybinding_hints: JsonValue,
    /// Whether any `ui.addAutocompleteProvider` suggester is registered
    /// (fast-path check before paying the async completion round-trip).
    pub has_autocomplete_suggesters: bool,
    /// Bound streamSimple options-hook bridges (upstream `onPayload` /
    /// `onResponse` / `onProviderStreamEvent`), keyed by the per-request
    /// `hookSession` id the JS-stream provider puts into the callback's
    /// `options` object. Bound before a stream starts, unbound when it ends;
    /// `__pir_host.streamHookEvent` fires the matching observer.
    pub stream_hook_bridges: HashMap<String, StreamHookBridge>,
    /// Budget for the `before_agent_start` lifecycle dispatch
    /// (`extensionLimits.beforeAgentStartTimeoutMs` /
    /// `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS`, default
    /// [`super::limits::DEFAULT_BEFORE_AGENT_START_TIMEOUT`]). The handle
    /// applies it to that event's caller-side wait; a timed-out dispatch is
    /// abandoned (reply discarded, queued side effects dropped) so the run
    /// proceeds.
    pub before_agent_start_timeout: Duration,
    /// Commands the handle queued and the actor has not completed yet. The
    /// QuickJS interrupt handler consults it (together with
    /// [`Self::commands_in_flight`]) to decide whether a *background* JS job
    /// (a promise continuation left behind by a finished command) must yield
    /// to a queued host command.
    pub pending_commands: Arc<AtomicUsize>,
    /// Command tasks currently executing on the actor. While one is in
    /// flight the background-preemption rule is off: the executing dispatch
    /// owns its own armed deadline.
    pub commands_in_flight: Arc<AtomicUsize>,
    /// Monotonic-millisecond instant after which a background JS job is
    /// interrupted because a host command is waiting; `0` = no preemption
    /// requested. Written by the handle before it sends a command (a small
    /// grace lets an almost-finished continuation run to completion), read by
    /// the QuickJS interrupt handler.
    pub preempt_background_at_ms: Arc<AtomicU64>,
    /// Set by the actor's drive loop when it interrupted a background job;
    /// the next command task recovers the runtime (clears the pending
    /// interrupt exception) before running its JS.
    pub background_interrupted: Arc<AtomicBool>,
    /// Dispatch epochs whose caller stopped waiting (host-side timeout). Any
    /// side effect (notification) pushed by that dispatch after the timeout
    /// is dropped instead of being applied to a later run; the actor clears
    /// the entry when the abandoned dispatch finally completes.
    pub abandoned_dispatch_epochs: Arc<StdMutex<std::collections::BTreeSet<u64>>>,
    /// Monotone dispatch-epoch source shared with the handle (each `Emit`
    /// command gets one epoch).
    pub next_dispatch_epoch: Arc<AtomicU64>,
    /// Sanitized display identity (`node_modules/<pkg>/<entry>` or the last
    /// two path components) per loaded extension id, used by the
    /// `PI_TIMING=1` per-handler lines so those never print a full path.
    pub ext_identities: HashMap<u64, String>,
    /// Dispatch epochs of the handlers currently executing (JS pushes on
    /// entry, pops on settle). A handler continuation that resumes AFTER its
    /// dispatch returned still has its entry on this stack, so a late
    /// `pi.sendMessage` is tagged with the abandoned epoch and dropped
    /// instead of reaching a later run. The stack is per-runtime and JS is
    /// single-threaded, so a plain `Vec` under the state lock is enough.
    pub js_dispatch_epochs: Vec<u64>,
}
// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

#[cfg(feature = "js-engine")]
pub struct ExtensionRuntime {
    ctx: AsyncContext,
    /// Handle to the QuickJS async runtime (used for pending-job recovery
    /// after an interrupt).
    js_runtime: AsyncRuntime,
    cache: SourceCache,
    allowed_roots: Arc<StdMutex<Vec<PathBuf>>>,
    /// This runtime's generation key: the same value stamped onto fs
    /// descriptors and every process-level host handle (children, workers,
    /// fetches, HTTP servers, net sockets), so teardown releases exactly this
    /// generation's resources (see `host_functions::release_host_generation`).
    generation: u64,
    state: Arc<StdMutex<RuntimeState>>,
    /// Extensions that loaded successfully (last `load` call). Interior-mutable
    /// so `load` can take `&self` and the actor can share the runtime as one
    /// `Arc` across spawned command tasks.
    loaded: StdMutex<Vec<LoadedExtension>>,
    next_ext_id: std::sync::atomic::AtomicU64,
    /// Armed interrupt deadlines keyed by call token (P1-4: overlapping
    /// timed calls each own their entry; the interrupt handler aborts JS
    /// once ANY armed deadline has passed, and a disarm removes only its
    /// own token — so an early-finishing call can never cancel another
    /// call's runaway-loop protection, and re-arming never overwrites an
    /// earlier deadline that is still armed).
    deadlines: Arc<StdMutex<HashMap<u64, std::time::Instant>>>,
    next_deadline_token: std::sync::atomic::AtomicU64,
    /// Optional co-operative abort flag consulted by the QuickJS interrupt
    /// handler (installed by a worker thread for `terminate` / `/reload`).
    /// Kept separate from [`Self::deadlines`] because the owner of the flag
    /// is another OS thread: the parent sets the flag synchronously and the
    /// worker's own handler observes it without any cross-runtime deadline
    /// bookkeeping.
    interrupt_flag: Arc<StdMutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// Promise rejections the engine reported still unhandled (the host
    /// promise-rejection tracker records reason texts; a later handler-attach
    /// event removes the entry). Read by the `pir js` script runner (Node's
    /// crash-on-unhandled-rejection contract); the extension host keeps
    /// collecting without ever acting on it — so the record is a BOUNDED
    /// [`engine::RejectionLog`] (oldest reasons evicted past
    /// [`engine::RejectionLog::MAX`]), never an unbounded `Vec` a rejection
    /// storm would grow for the process lifetime.
    unhandled_rejections: Arc<StdMutex<engine::RejectionLog>>,
    /// The attached tiered-JIT backend, when `js-jit` compiled it in and the
    /// engine accepted it. `None` on every other build and on targets the engine
    /// marks experimental: the interpreter is the fallback, never an error.
    /// Dropping it detaches the backend, which is what `/reload` wants for the
    /// discarded generation.
    #[cfg(feature = "js-jit")]
    jit_handle: Option<jit::JitHandle>,
}
