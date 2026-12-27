//! The `codemode` builtin plugin — a JS tool-composition sandbox (upstream
//! `packages/coding-agent/src/extensions/codemode` + `packages/codemode`).
//!
//! The `codemode` tool takes raw JavaScript and runs it in a **dedicated,
//! minimal QuickJS runtime** created per execution. The only capability the
//! script has is calling injected tools: there is no module loader, no file
//! system, no network, no timers, and no extension `pi` API — the sandbox
//! registers exactly one host function (the tool-call bridge) plus a console
//! shim. Tool calls from the script go through the agent loop's nested-call
//! executor ([`crate::agent::nested_tool_calls::NestedToolExecutor`], the same
//! path JS extensions use for `ctx.executeTool`), so they surface as nested
//! calls (`<parentToolCallId>/<n>` ids) and leave the bounded `nestedCalls`
//! record on the codemode tool result.
//!
//! ## Upstream contract and pir deviations
//!
//! Mirrored: the `{code}` parameter schema (plus an optional `tools` array
//! restricting the callable set), the `// @options:` first-line preamble
//! (`max_output_tokens` token budget + `timeout_ms` deadline; unknown or
//! invalid options fail the tool with the upstream `CodemodeSourceError`
//! text), raw JS run as an async function body
//! (top-level `await`/`return` work), the `tools.<name>({...args})` bindings,
//! `text()`/`console.*` output items, `exit()`, the "Script completed" /
//! "Script failed" result headers (with the upstream wall-time line), error
//! results keeping partial output (`Script error:\n{Name}: {message}`), and
//! a per-execution timeout that actually aborts a runaway JS loop (the
//! QuickJS interrupt-handler mechanics from `src/extensions/runtime`).
//!
//! Documented deviations from upstream:
//! - **Failure call summary**: upstream's failed-script text ends with
//!   "Tool calls made before the failure (they are not undone): ..." (or
//!   "No tool calls were made."). pir's nested-call record lives in the
//!   agent-loop session (attached to the tool result as `nestedCalls`) and
//!   is not visible to the tool itself, so the summary line is omitted;
//!   readers of the model-visible text see the call record in the tool
//!   result's structured `nestedCalls` field instead.
//! - **Exposure model**: upstream registers codemode `exposure: "model-only"`
//!   with `defaultActive: false` (`extensions/codemode/index.js:27`,
//!   `tool.js:253`): a direct model tool once explicitly activated, never
//!   callable from other tools, and absent from the default active set.
//!   Activation is `--tools codemode`, the `defaultTools` setting,
//!   `setActiveTools`, or the MCP discovery activation. pir mirrors that:
//!   [`CodemodeTool::exposure`] is [`ToolExposure::ModelOnly`] and
//!   [`CodemodeTool::default_active`] is `false`. The loadout declares every
//!   active non-hidden tool, so an activated codemode is declared; a call to
//!   an inactive codemode is refused ("Tool codemode not found"), the
//!   outcome upstream's declared-tools execution model produces.
//! - **`mode` setting**: upstream `codemode.mode: "only"` leaves out the
//!   declarations of active direct tools via the `prepareLoadout` hook
//!   (`hiddenDeclarations`); pir wires the same semantics through
//!   [`CodemodeTool::prepare_loadout`] (the tool-exposure loadout model). The
//!   mode-`"on"` description rewrite (upstream rewrites declared descriptions
//!   to show how scripts call them) remains a documented deviation — pir
//!   keeps the static description.
//! - **Settings lifecycle**: the builtin factory has no session cwd, so
//!   [`CodemodePlugin::new`] resolves the merged settings from the PROCESS
//!   working directory ONCE at plugin construction; [`AgentPlugin::on_reload`]
//!   re-reads them on `/reload`. [`CodemodeTool`] carries the resolved
//!   [`CodemodeConfig`], so a script execution performs no settings IO.
//!   Embedders that already resolved settings use
//!   [`CodemodePlugin::with_config`], whose explicit config `/reload` keeps.
//!   The extension sandbox route has no plugin instance and uses the
//!   process-wide [`cached_codemode_config`], initialized on first use and
//!   refreshed by the codemode plugin's reload.
//! - **Tool catalog**: upstream's description lists nested tool declarations
//!   under `codemode.inlineBudget` and scripts get `ALL_TOOLS` /
//!   `searchTools()`. pir's `ToolContext` does not expose the registry to
//!   tools, so the description stays static and the `tools` proxy resolves
//!   whatever tool names the registry carries at execution time (unknown
//!   names return an error result). The `inlineBudget` setting is applied to
//!   **script output** instead: model-visible output beyond
//!   `budget * 4` chars (upstream's 4 chars/token estimate) is truncated
//!   with a notice.
//! - **`models` namespace**: upstream scripts pass a resolved catalog model
//!   (`models.getModelOfType(type, provider, id)` → `models.generateImages(
//!   model, context)`), which reaches upstream's session model registry.
//!   pir's `ToolContext` has no model-registry seam, so pir's scripts pass
//!   the provider/id as request options instead — `models.generateImages(
//!   promptOrBlocks, { provider, model, apiKey? })` and `models.classify(
//!   { state, questions, images? }, { provider, model, apiKey? })`. The
//!   namespace resolves through two hidden codemode-exposure bridge tools
//!   ([`models_bridge`]) against the **embedded catalog** (image/classifier
//!   entries), auth comes from the explicit `apiKey` option or the provider's
//!   environment key, and results return as the full upstream JSON objects
//!   (`AssistantImages` / `ClassifierResult` — image blocks carry base64
//!   `data` + `mimeType`; pir has no `image()` output helper, so scripts
//!   serialize blocks themselves). `models.getModelsOfType` and friends are
//!   not ported (no registry seam).
//! - **`store()`/`load()`**: no persistent store seam reaches a tool
//!   execution; these globals are absent (calling them is a script error).
//! - **Worker process**: upstream runs the sandbox in a worker with a QuickJS
//!   wasm build; pir mirrors the isolation model with a worker **process**
//!   (`<current_exe> __codemode-worker`, the versioned JSON-lines protocol in
//!   [`worker`], tool calls bridged back to the parent). When the worker
//!   process is unavailable (spawn/handshake failure, or
//!   `PIR_CODEMODE_WORKER=off`) the run falls back to the in-process thread
//!   sandbox below: an in-process minimal runtime per call where a malformed
//!   script cannot crash the parent (JS errors are captured), and the runtime
//!   is torn down after every call.
//! - **Global live-worker admission**: at most
//!   [`worker::MAX_CONCURRENT_LIVE_WORKERS`] (upstream
//!   `MAX_CONCURRENT_CODEMODE_WORKERS = 2`) live worker-process executions run
//!   at once in the whole process. [`worker::run_in_worker_process`] takes a
//!   process-global [`tokio::sync::Semaphore`] slot right before spawning the
//!   child and holds the owned permit until the worker is reaped and its
//!   tool tasks settle, so success, error, abort, panic and future
//!   cancellation all release it. Upstream throws at the cap; pir queues the
//!   third worker (deliberate deviation) and the caller's abort signal
//!   cancels the wait. The in-process thread sandbox and its fallback
//!   decision are untouched: a run that cannot use the worker process keeps
//!   its pre-admission semantics (no slot, no queueing).
//! - **Extension sandbox route** (DRIFT §2.3 item 2 / D28, the
//!   `@earendil-works/pi-codemode` shim's engine-backed faces): the extension
//!   runtime's `CodemodeSandbox`/`CodemodeSandboxBase` route their
//!   `execute()`/`start()` into the *same* sandbox described above through
//!   [`start_extension_run`] and the session protocol in
//!   [`next_extension_event`] / [`deliver_extension_result`] /
//!   [`abort_extension_run`]. The host owns the VM, the deadline, the output
//!   and the call records; the JS side answers the script's calls (its own
//!   declared tools) and receives the upstream `CodemodeResult` object. Tool
//!   names the sandbox did not declare resolve against the host session's
//!   in-flight tool set (`NestedToolExecutor`) when one is bound — the
//!   builtin `codemode` tool's "the `tools` proxy resolves whatever the
//!   registry carries at execution time" model, reachable from an extension.
//!   The route is thread-sandbox only by construction: its tool calls must
//!   come back to the extension actor, so the worker-process hop (whose
//!   parent-side calls run in the *host* process) would add a hop without
//!   isolation. See [`ExtensionRunRequest`] for the per-face residuals.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use crate::agent::nested_tool_calls::NestedToolExecutor;
use crate::agent::tool_batch::ToolResult;
use crate::agent::tool_execution::{
    AgentTool, BoxFuture, ToolContext, ToolExposure, ToolLoadout, ToolLoadoutChanges,
    ToolNamespace, ToolReach,
};
use pir_ai_types::AbortSignal;
// Post-timeout / post-interrupt recovery: the shared
// `extensions::runtime::recover_interrupted` helper (clear the pending
// uncatchable interrupt exception and drain the pending-job queue), the same
// machinery `ExtensionRuntime::recover_after_interrupt` uses.
use crate::extensions::runtime::recover_interrupted as recover;

use super::plugin::{AgentPlugin, RegistrationContext};
use super::source::PluginInfo;

/// The worker-process isolation module: the versioned JSON-lines wire
/// protocol, the `pir __codemode-worker` child entry, and the parent-side
/// runner with thread-mode fallback (upstream
/// `packages/codemode/src/runtime/{host,worker,protocol}.ts`).
pub mod worker;

/// The `models` namespace bridge: the hidden codemode-exposure tools behind
/// the sandbox's `models.generateImages()` / `models.classify()` (upstream
/// `execute.ts createModelGlobals`). Declared via `#[path]` like `worker`.
#[path = "codemode_models.rs"]
pub mod models_bridge;

/// Per-execution sandbox budget (upstream worker timeout; the extension
/// runtime's [`crate::extensions::DEFAULT_CALL_TIMEOUT`] value).
pub const SANDBOX_TIMEOUT: Duration = Duration::from_secs(30);

/// JS stack budget of one sandbox runtime.
///
/// 16 MiB is rquickjs's clamped maximum: a larger request silently turns the
/// stack check off (see [`crate::extensions::limits::MAX_STACK_BYTES`]), and
/// the 1 MiB engine default RangeErrors far too early for real recursive
/// scripts.
pub const SANDBOX_JS_STACK_BYTES: usize = 16 * 1024 * 1024;

/// OS thread stack for one sandbox thread.
///
/// QuickJS's JS stack budget and the host's native frames (QuickJS C frames,
/// the Rust dispatch machinery, the prelude/eval code) share the thread's OS
/// stack, so reserve twice the JS stack plus the native headroom — the same
/// derivation as [`crate::extensions::limits::ExtensionLimits::actor_stack_bytes`]
/// (2x + [`crate::extensions::limits::ACTOR_STACK_HEADROOM_BYTES`]). The
/// previous flat 64 MiB reservation is gone: at the default 16 MiB JS stack the
/// sandbox thread now reserves 40 MiB, and the OS stack is never smaller than
/// the JS budget, so the QuickJS recursion guard always trips first.
pub fn sandbox_thread_stack_bytes() -> usize {
    SANDBOX_JS_STACK_BYTES
        .saturating_mul(2)
        .saturating_add(crate::extensions::limits::ACTOR_STACK_HEADROOM_BYTES)
        .max(SANDBOX_JS_STACK_BYTES)
}

/// Number of sandbox threads alive right now.
///
/// Test seam (E-2/E11): a cancelled run must abort its JS job and release the
/// thread instead of leaving it to run out its deadline, so repeated
/// cancellations cannot stack OS stacks + QuickJS heaps.
#[doc(hidden)]
pub fn sandbox_threads_alive() -> usize {
    SANDBOX_THREADS_ALIVE.load(std::sync::atomic::Ordering::SeqCst)
}

static SANDBOX_THREADS_ALIVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Number of extension-sandbox runs currently held in the host↔JS registry.
///
/// Test seam (H4): a run the JS side abandoned (its promise chain died) is
/// detached — `detach_extension_run` must REMOVE the registry entry, because a
/// detached run can never poll its terminal `done` event. The pre-fix detach
/// cloned the session out and left the entry behind, so every abandoned run
/// leaked one registry slot (and its sandbox session) for the process
/// lifetime.
/// M29 seam: classify one host→JS event line the way [`SandboxSession::push_event`]
/// does, so a test can prove an awaited request is never in the droppable set.
#[doc(hidden)]
pub fn event_is_awaited_request(line: &str) -> bool {
    is_awaited_request(line)
}

/// M29 seam: prove the queue-bound DECISION for one event line without
/// building a sandbox run.
///
/// Returns `true` when a full queue would admit (not drop) the line. The whole
/// fix is that an awaited `call`/`session` request is admitted while a plain
/// notification is not; exercising the decision directly keeps this probe free
/// of the real session's registry entry (an earlier version constructed one
/// and leaked a slot into other tests' baselines).
#[doc(hidden)]
pub fn event_survives_a_full_queue(line: &str) -> bool {
    is_lifecycle_event(line) || is_awaited_request(line)
}

#[doc(hidden)]
pub fn extension_run_registry_len() -> usize {
    extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

/// Whether `run_id` is still held in the host↔JS registry (H4 seam).
#[doc(hidden)]
pub fn extension_run_active(run_id: u64) -> bool {
    extension_runs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&run_id)
}

/// RAII marker for [`sandbox_threads_alive`]; lives inside the sandbox
/// thread's closure.
struct SandboxThreadAlive;

impl SandboxThreadAlive {
    fn enter() -> Self {
        SANDBOX_THREADS_ALIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for SandboxThreadAlive {
    fn drop(&mut self) {
        SANDBOX_THREADS_ALIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The registered tool name (upstream `CODEMODE_TOOL_NAME`). The MCP side
/// looks the tool up by this name to decide whether to auto-activate it.
/// Owned by the engine-free crate, re-exported here.
pub use pir_builtin_codemode::CODEMODE_TOOL_NAME;

/// Script globals that list or look up tools and namespaces, which the script
/// may then call by any name (upstream `DISCOVERY_GLOBALS`, execute.ts:360).
const DISCOVERY_GLOBALS: [&str; 4] = [
    "searchTools",
    "describeNamespace",
    "describeTool",
    "ALL_TOOLS",
];

/// The tools a script may call (upstream `ToolDefinition.reachesTools` →
/// `getScriptReach`, execute.ts:362-369): every tool when the script uses a
/// discovery global, else the words of its source, so
/// `tools.mcp__docs__search` and `tools["mcp__docs__" + name]` both name the
/// `mcp__docs` namespace. Non-string input (a missing `code`) reaches nothing,
/// as upstream's `[]`.
pub fn script_reach(code: &JsonValue) -> ToolReach {
    let Some(code) = code.as_str() else {
        return ToolReach::Names(Vec::new());
    };
    if DISCOVERY_GLOBALS
        .iter()
        .any(|global| contains_word(code, global))
    {
        return ToolReach::All;
    }
    source_words(code)
}

/// Whether `text` contains `word` with word boundaries on both sides (the
/// upstream `\b` test: `\w` is `[A-Za-z0-9_]`, so `tools.searchTools` and
/// `searchTools(` match while `mySearchTools` does not).
fn contains_word(text: &str, word: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    let needle: Vec<char> = word.chars().collect();
    if characters.len() < needle.len() {
        return false;
    }
    for start in 0..=characters.len() - needle.len() {
        if characters[start..start + needle.len()] != needle[..] {
            continue;
        }
        let before_ok = start == 0 || !is_word_char(characters[start - 1]);
        let after_ok = start + needle.len() == characters.len()
            || !is_word_char(characters[start + needle.len()]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// JavaScript `\w` (`[A-Za-z0-9_]`).
fn is_word_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// The `\w+` words of a script source (upstream `code.match(/\w+/g) ?? []`).
fn source_words(code: &str) -> ToolReach {
    let mut words = Vec::new();
    let mut current = String::new();
    for character in code.chars() {
        if is_word_char(character) {
            current.push(character);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    ToolReach::Names(words)
}

/// Per-execution sandbox budget: `PIR_CODEMODE_TIMEOUT_MS` override
/// (embedder/test seam), else [`SANDBOX_TIMEOUT`].
fn sandbox_timeout() -> Duration {
    std::env::var("PIR_CODEMODE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(SANDBOX_TIMEOUT)
}

/// Default QuickJS heap cap for one script execution (bounded memory), in
/// MiB. Configurable per `codemode.sandboxMemoryMb` (settings) or the
/// `PIR_CODEMODE_MEMORY_MB` embedder/test override; `0` = no cap.
pub const DEFAULT_SANDBOX_MEMORY_MB: u64 = 128;

/// The default heap cap in bytes (the value both sandbox engines used to
/// hardcode).
pub fn default_sandbox_memory_bytes() -> usize {
    (DEFAULT_SANDBOX_MEMORY_MB as usize) * 1024 * 1024
}

/// The `PIR_CODEMODE_MEMORY_MB` override (embedder/test seam, `0` = no cap):
/// `Some` when the variable is set to a valid non-negative integer, `None`
/// when absent or invalid (an invalid value is ignored with a diagnostic).
///
/// Public because every config loader must apply the identical override: the
/// SDK builder's explicit-agent-dir path used to carry a hand-copied twin of
/// this function and this loader.
pub fn sandbox_memory_env_override() -> Option<Option<usize>> {
    let raw = std::env::var("PIR_CODEMODE_MEMORY_MB").ok()?;
    match raw.trim().parse::<u64>() {
        Ok(0) => Some(None),
        Ok(mb) => Some(Some(
            usize::try_from(mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX),
        )),
        Err(_) => {
            crate::ext_diag!(
                "pir-codemode: PIR_CODEMODE_MEMORY_MB=\"{raw}\" ignored: expected MiB as a non-negative integer"
            );
            None
        }
    }
}

/// Map the `codemode.sandboxMemoryMb` setting (MiB) to an engine cap:
/// unset = the 128 MiB default, `0` = no cap.
fn sandbox_memory_bytes_from_setting(mb: Option<u32>) -> Option<usize> {
    match mb {
        None => Some(default_sandbox_memory_bytes()),
        Some(0) => None,
        Some(mb) => {
            Some(usize::try_from(u64::from(mb).saturating_mul(1024 * 1024)).unwrap_or(usize::MAX))
        }
    }
}

mod events;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use events::*;
mod output;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use output::*;
mod source;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use source::*;
mod settings;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use settings::*;
mod extension_route;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use extension_route::*;
mod tool;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tool::*;
mod plugin_stage;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use plugin_stage::*;
