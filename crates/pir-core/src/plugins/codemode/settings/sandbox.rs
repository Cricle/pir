use super::*;

/// Result of one script execution.
#[derive(Debug)]
pub(in crate::plugins::codemode) struct ScriptOutcome {
    /// "Script completed" / "Script failed" classification.
    pub(in crate::plugins::codemode) ok: bool,
    /// Model-visible output: the rendered items (plus partial output on
    /// failure), already inline-budget truncated. Error text is carried
    /// separately in [`ScriptOutcome::error_head`].
    pub(in crate::plugins::codemode) output: String,
    /// The upstream error head for a failed script: `{Name}: {message}` for
    /// script errors, `Script timed out: ...` for the deadline, and
    /// `Script sandbox failed: ...` for worker failures (upstream
    /// `formatError`; pir carries no stack frames across the bridge).
    pub(in crate::plugins::codemode) error_head: Option<String>,
}

/// Per-execution sandbox limits (upstream worker options: `timeoutMs`, the
/// output-token budget, and the output caps).
#[derive(Debug, Clone, Copy)]
pub(in crate::plugins::codemode) struct SandboxLimits {
    /// Model-visible output budget in estimated tokens (truncation); the
    /// `@options` `max_output_tokens` overrides the configured inline budget.
    pub(in crate::plugins::codemode) inline_budget: u32,
    /// Hard deadline for the whole script, including tool calls (`None` = no
    /// deadline — upstream's `Infinity` default in a `start()` run); the
    /// `@options` `timeout_ms` overrides the default timeout.
    pub(in crate::plugins::codemode) timeout: Option<Duration>,
    /// Output caps across text + console (see [`output_caps`]).
    pub(in crate::plugins::codemode) max_output_chars: usize,
    pub(in crate::plugins::codemode) max_output_items: usize,
    /// QuickJS heap cap of the sandbox run in bytes (`None` = no cap;
    /// `codemode.sandboxMemoryMb` / `PIR_CODEMODE_MEMORY_MB`).
    pub(in crate::plugins::codemode) memory_bytes: Option<usize>,
}

impl SandboxLimits {
    /// Resolve the limits for one execution: the configured inline budget
    /// (possibly overridden by `@options.max_output_tokens`), the `@options`
    /// timeout (else the default), and the configured heap cap.
    pub(in crate::plugins::codemode) fn resolve(
        inline_budget: u32,
        timeout_override: Option<Duration>,
        memory_bytes: Option<usize>,
    ) -> Self {
        let (max_output_chars, max_output_items) = output_caps();
        Self {
            inline_budget,
            timeout: Some(timeout_override.unwrap_or_else(sandbox_timeout)),
            max_output_chars,
            max_output_items,
            memory_bytes,
        }
    }

    /// Resolve the limits of one extension-sandbox run (upstream
    /// `CodemodeSandboxBase`): the caller's `timeoutMs`, where `None` means
    /// "no deadline" for a deterministic run and the sandbox default
    /// ([`CODEMODE_DEFAULT_TIMEOUT_MS`]) for an `execute()` run.
    pub(in crate::plugins::codemode) fn for_extension_run(
        inline_budget: u32,
        timeout: Option<Duration>,
        memory_bytes: Option<usize>,
    ) -> Self {
        let (max_output_chars, max_output_items) = output_caps();
        Self {
            inline_budget,
            timeout,
            max_output_chars,
            max_output_items,
            memory_bytes,
        }
    }
}

/// Default per-execution deadline of the extension sandbox route (upstream
/// `CodemodeSandboxBase` `DEFAULT_TIMEOUT_MS`).
pub const CODEMODE_DEFAULT_TIMEOUT_MS: u64 = 300_000;

/// The call kind of one script call (upstream's worker protocol `target`):
/// `tools.<name>()` is a tool call (recorded in `result.calls`), a declared
/// global is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptTarget {
    Tool,
    Global,
}

impl ScriptTarget {
    pub(in crate::plugins::codemode) fn as_str(self) -> &'static str {
        match self {
            ScriptTarget::Tool => "tool",
            ScriptTarget::Global => "global",
        }
    }

    pub(in crate::plugins::codemode) fn from_str(value: &str) -> Self {
        if value == "global" {
            ScriptTarget::Global
        } else {
            ScriptTarget::Tool
        }
    }
}

/// One call reply in the sandbox bridge's shape (upstream `settle(id, ok,
/// payload, propertiesJson)` plus the deterministic clock of the result).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCallReply {
    pub ok: bool,
    /// The tool's text output, or its structured output serialized to JSON
    /// when [`ToolCallReply::json`]; `None` = the tool resolved `undefined`
    /// (upstream's `payload: undefined`).
    pub value: Option<String>,
    /// Whether `value` is structured output (upstream resolves outputSchema
    /// tools to structuredContent).
    pub json: bool,
    pub error: Option<String>,
    /// Own properties of a rejection's Error (upstream `settle`), applied JS
    /// side except `name`/`message`/`stack`.
    pub properties: Option<JsonValue>,
    /// The VM clock value of the result (deterministic runs only).
    pub clock: Option<f64>,
    /// How long the call took, for the call record (host-measured for the
    /// session tier, JS-reported for the extension tier).
    pub duration_ms: u64,
}

impl ToolCallReply {
    /// A successful call carrying a value (`json` marks structured output).
    pub fn ok(value: String, json: bool) -> Self {
        Self {
            ok: true,
            value: Some(value),
            json,
            ..Self::default()
        }
    }

    /// A successful call that resolved `undefined`.
    pub fn ok_undefined() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    /// A failed call.
    pub fn failed(error: String) -> Self {
        Self {
            ok: false,
            error: Some(error),
            ..Self::default()
        }
    }

    /// The bridge-reply JSON the prelude parses.
    ///
    /// Consumes the reply: every call site owns it, so the value / error /
    /// properties payloads are MOVED into the JSON instead of deep-cloned.
    /// `value` can be a script's entire return string, so the old `&self`
    /// form duplicated the largest object on the codemode tool-call path.
    pub fn to_bridge_json(self) -> String {
        let mut reply = serde_json::Map::new();
        reply.insert("ok".to_owned(), JsonValue::Bool(self.ok));
        if let Some(value) = self.value {
            reply.insert("value".to_owned(), JsonValue::String(value));
        }
        if self.json {
            reply.insert("json".to_owned(), JsonValue::Bool(true));
        }
        if let Some(error) = self.error {
            reply.insert("error".to_owned(), JsonValue::String(error));
        }
        if let Some(properties) = self.properties {
            reply.insert("properties".to_owned(), properties);
        }
        if let Some(clock) = self.clock {
            reply.insert("clock".to_owned(), serde_json::json!(clock));
        }
        JsonValue::Object(reply).to_string()
    }
}

/// Answers one script call. The builtin `codemode` tool routes to the host
/// session's nested-call executor ([`ScriptRouting::Session`]); the extension
/// sandbox route answers through its JS side ([`ScriptRouting::Custom`]).
pub trait ScriptToolResponder: Send + Sync + 'static {
    fn call(
        &self,
        target: ScriptTarget,
        name: String,
        args_json: String,
    ) -> BoxFuture<'static, ToolCallReply>;
}

/// The tool-call path of one sandbox run.
#[derive(Clone)]
pub(in crate::plugins::codemode) enum ScriptRouting {
    /// Host session tools, through the nested-call executor. Held behind an
    /// `Arc` because the routing is cloned once per script tool call (the
    /// bridge responder's per-call clone), so a plain executor value would
    /// re-allocate its caller-id `String` on every call the script makes.
    Session(Arc<NestedToolExecutor>),
    /// A caller-supplied responder.
    Custom(Arc<dyn ScriptToolResponder>),
}

/// One script call record (upstream `CodemodeCall`): tools only, in issue
/// order, with the status the call reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptCallRecord {
    pub name: String,
    /// `"ok"` | `"error"` | `"cancelled"`.
    pub status: String,
    pub duration_ms: u64,
}

impl ScriptCallRecord {
    pub(in crate::plugins::codemode) fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "name": self.name,
            "status": self.status,
            "durationMs": self.duration_ms,
        })
    }
}

/// The classified end of one script run, for the upstream
/// `CodemodeResult.error` face (the builtin path keeps its own text head).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptErrorInfo {
    /// `"script"` | `"timeout"` | `"aborted"` | `"sandbox"`.
    pub kind: &'static str,
    /// The script error's `name` (script errors only).
    pub name: Option<String>,
    pub message: String,
}

/// The structured end of one script run: the fields both the builtin text
/// outcome and the upstream `CodemodeResult` object are assembled from.
#[derive(Debug, Default, Clone)]
pub(in crate::plugins::codemode) struct RunOutcome {
    pub(in crate::plugins::codemode) ok: bool,
    /// The builtin path's return-value text (the prelude's `__pir_fmt` form).
    pub(in crate::plugins::codemode) value: Option<String>,
    /// The strict JSON text of the return value; `None` = the script
    /// produced `undefined` (`exit()`, a bare `return`, or a value JSON
    /// cannot represent).
    pub(in crate::plugins::codemode) value_json: Option<String>,
    /// The builtin-path error head (upstream `formatError`).
    pub(in crate::plugins::codemode) error_head: Option<String>,
    /// The structured error (extension sandbox route).
    pub(in crate::plugins::codemode) error: Option<ScriptErrorInfo>,
    /// Script `store()` writes (upstream `CodemodeStoreWrites`).
    pub(in crate::plugins::codemode) store_writes: Option<JsonValue>,
}

/// Run `code` in a fresh minimal QuickJS runtime with only the tool-call
/// bridge available. The runtime is torn down when this returns.
///
/// The QuickJS future is not `Send` (QuickJS values must stay on one
/// thread), so — like upstream's worker process — the sandbox runs on a
/// **dedicated worker thread** with a current-thread tokio runtime. Nested
/// tool calls are spawned back onto the agent-loop runtime through the
/// captured [`tokio::runtime::Handle`], so the shared scheduler, hooks, and
/// queue stay on the loop's executor.
///
/// The mechanics mirror `src/extensions/runtime`: a QuickJS interrupt-handler
/// deadline that actually stops a runaway loop, a tokio deadline as the outer
/// bound, and post-interrupt recovery (clear the pending exception, drain
/// pending jobs) so the runtime is droppable.
pub(in crate::plugins::codemode) async fn run_sandbox(
    code: &str,
    allowed_tools: Option<&[String]>,
    routing: ScriptRouting,
    signal: Option<AbortSignal>,
    limits: SandboxLimits,
) -> ScriptOutcome {
    run_sandbox_report(code, allowed_tools, routing, signal, limits, None, None)
        .await
        .0
}

/// Lifecycle handle of one in-process sandbox thread.
///
/// The thread's join handle plus the cancellation signal its QuickJS interrupt
/// handler reads. When the owning future completes, [`Self::join`] waits for
/// the thread in place (it has already sent its report, so this is immediate).
/// When the owning future is DROPPED instead — a task abort or a cancelled
/// tool call — `Drop` aborts the signal and hands the join to a reaper thread:
/// the JS job unwinds at its next instruction and the OS stack + QuickJS heap
/// are reclaimed well before the run's deadline, without ever blocking an
/// async executor thread on a stuck host call.
pub(in crate::plugins::codemode) struct SandboxThread {
    pub(in crate::plugins::codemode) cancel: AbortSignal,
    pub(in crate::plugins::codemode) handle: Option<std::thread::JoinHandle<()>>,
    /// Whether `Drop` should abort the signal. Cleared by [`Self::join`]: a
    /// completed run must not abort a caller-owned signal.
    pub(in crate::plugins::codemode) cancel_on_drop: bool,
}

impl SandboxThread {
    pub(in crate::plugins::codemode) fn new(
        cancel: AbortSignal,
        handle: Option<std::thread::JoinHandle<()>>,
    ) -> Self {
        Self {
            cancel,
            handle,
            cancel_on_drop: true,
        }
    }

    /// The run's outcome has been observed: wait for the thread in place.
    pub(in crate::plugins::codemode) fn join(mut self) {
        self.cancel_on_drop = false;
        if let Some(handle) = self.handle.take() {
            // The thread sends its report before returning; it cannot block
            // here on anything the caller is still waiting for.
            let _ = handle.join();
        }
    }
}

impl Drop for SandboxThread {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            // Same signal the sandbox's interrupt handler polls: the script
            // stops uncatchably at its next instruction.
            self.cancel.abort();
        }
        let Some(handle) = self.handle.take() else {
            return;
        };
        // Join off the async executor thread: the interrupt lands promptly,
        // but the drop itself must not stall a tokio worker on a host call
        // that is still unwinding.
        let _ = std::thread::Builder::new()
            .name("pir-codemode-reaper".to_owned())
            .spawn(move || {
                let _ = handle.join();
            });
    }
}
