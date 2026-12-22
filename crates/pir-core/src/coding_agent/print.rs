//! Print mode: non-interactive single execution (upstream `modes/print-mode.ts`).
//!
//! Two output modes share this path:
//! - `text` (default): the final assistant text goes to stdout, followed (when
//!   any background tool call completed) by one `backgroundToolResult` frame
//!   per completion — see [`text_with_background_reports`];
//! - `json` (`--mode json`): the session header (when persisted) plus one
//!   JSON line per agent event and per background completion (see
//!   [`super::json`]).
//!
//! Session storage follows the resolved [`SessionPlan`] (JSONL only):
//! `--continue` / `--session` / `--session-id` / `--fork` resume or fork an
//! existing transcript; `--no-session` keeps everything in memory.
//!
//! Background tool calls (`background: true`) are fully supported: the print
//! host installs the same scheduler detach sink / registry / `backgroundToolResult`
//! delivery the interactive session uses ([`PrintBackground`]), and settles
//! the calls still in flight at exit with a bounded wait + abort + explicit
//! diagnostics ([`DEFAULT_BACKGROUND_EXIT_WAIT`]). The exit rule has no
//! silent arm: aborted calls are reported (stderr + a json abort frame), and
//! a completion still mid-delivery when the abort grace expires is reported
//! through [`BackgroundExit::undelivered`].

// A print run may outlive its reader (`pir print … | head`), and Rust's
// `eprintln!` panics when stderr is closed too (`2>&1 | head`). Every
// diagnostic in this module goes through the fallible writer instead: a
// closed stderr drops the line, it never turns into a recorded crash.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        let _ = crate::coding_agent::output::write_stderr_line(&format!($($arg)*));
    }};
}

// Text-mode background report shaping is a self-contained slice: it only
// formats `SessionEvent`s. Re-exported so every `print::<helper>` path keeps
// resolving unchanged.
mod background_reports;
pub use background_reports::{
    background_abort_diagnostic, background_abort_event, background_frame_of,
    text_with_background_reports,
};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::agent::agent_loop::{
    self, CompactionFn, EventStreamFn, FinishTurnAction, FinishTurnContext, FinishTurnHook,
    LoopDeps, LoopOptions, PersistMessageFn, PreambleMessage, ProviderRequest, ToolCallWaitFn,
};
use crate::agent::tool_execution::ToolRegistry;
use crate::agent::tool_scheduler::ToolScheduler;
use crate::agent_session::background::{
    background_sink, BackgroundDelivery, BackgroundFollowUpChannel, BackgroundPersistFn,
    BackgroundRegistry, BACKGROUND_TOOL_RESULT_TYPE, DEFAULT_BACKGROUND_CALL_LIMIT,
};
use crate::agent_session::{
    BackgroundCallStatus, SessionEvent, AGENT_BEFORE_SETTLE_CONTINUATION_CAP, SESSION_IDLE,
    SESSION_RUNNING,
};
use crate::ai::provider::ProviderRegistry;
use crate::coding_agent::overrides::no_model_message;
use crate::coding_agent::session_resolve::{open_session_manager, SessionPlan};
use pir_ai_types::{
    ContentBlock, Context, Message, MessageSource as _, TextContent, UserMessage, UserRole,
};
// The shared `@file` implementation lives in `context.rs` so the session
// prompt input can use the exact same path/MIME/attachment rules without
// depending on the `print` feature. Re-exported here because every print host
// call site and test imports these through `coding_agent::print`.
pub use crate::coding_agent::context::{
    expand_prompt_file_args, expand_prompt_file_args_with_options, partition_file_args,
    ImageAttachmentOptions,
};

/// Image resize profile the `pir print` subcommand applies while
/// `images.autoResize` is enabled (upstream default: 2000x2000, 4.5 MB encoded
/// payload, JPEG quality 80).
pub const PRINT_IMAGE_ATTACHMENT_OPTIONS: ImageAttachmentOptions = ImageAttachmentOptions {
    max_width: 2000,
    max_height: 2000,
    max_bytes: 4_500_000,
    jpeg_quality: 80,
};

/// Expand `@file` references for the `pir print` subcommand prompt.
///
/// `auto_resize` is the effective `images.autoResize` setting (default true):
/// enabled resizes supported inline images through
/// [`expand_prompt_file_args_with_options`]; disabled keeps the upstream
/// print-mode pass-through [`expand_prompt_file_args`] byte-for-byte.
pub fn expand_print_prompt_file_args(
    prompt: &str,
    cwd: &std::path::Path,
    auto_resize: bool,
) -> crate::Result<(String, Vec<pir_ai_types::ImageContent>)> {
    if auto_resize {
        expand_prompt_file_args_with_options(prompt, cwd, Some(PRINT_IMAGE_ATTACHMENT_OPTIONS))
    } else {
        expand_prompt_file_args(prompt, cwd)
    }
}

use crate::compaction::{self, CompactionConfig, ProjectedEntry};
use crate::extensions::{ExtensionConfig, SessionContextSnapshot};
use crate::plugins::services::PluginServices;
use crate::plugins::PluginHost;
use crate::system_prompt::render_sections;

use super::print_services::PrintSessionService;

/// The print host's shared session storage: per-message persistence and the
/// compaction hook both append during the run, so a mid-run crash (or a
/// termination signal) loses nothing already streamed. Public for tests/.
pub type SharedSession = Arc<tokio::sync::Mutex<Option<crate::session_manager::SessionManager>>>;

/// The projection snapshot handed to the compaction hook: the prompt-start
/// per-entry METADATA (source entry + contributed message count) and the leaf
/// path metadata (agent_session's `ProjectionSnapshot`). It carries no
/// messages: the hook slices the live context it is handed.
type ProjectionSnapshot = (
    Arc<Vec<compaction::ProjectionEntryMeta>>,
    Arc<Vec<compaction::PathEntryMeta>>,
);

/// Per-request transport hooks for a bare extension runtime — the same seam
/// AgentSession's `stream_options` builds (agent_session/stream.rs:37-91): the
/// extension `before_provider_request` payload hook and the
/// `after_provider_response` observer, installed ONLY when a handler exists so
/// extension-free runs never touch the transport. print-mode previously built
/// bare `StreamOptions`, so print runs silently lost both extension events;
/// upstream fires them from the session streamFn for EVERY provider request —
/// conversational, compaction-summary, and navigate-summary calls alike
/// (sdk.ts:420-434).
///
/// This is the JS-handle-only seam: it dispatches straight off the
/// [`crate::extensions::ExtensionHandle`] and never consults a plugin host, so
/// Rust builtins get no say. The print run path routes through
/// [`print_transport_hooks`] instead (the host owns the same JS handle, so
/// this function stays the no-host fallback and the direct-JS test seam).
/// Public for tests/.
pub fn extension_transport_hooks(
    runtime: Option<&crate::extensions::ExtensionHandle>,
) -> pir_ai_types::ProviderStreamHooks {
    let mut hooks = pir_ai_types::ProviderStreamHooks::default();
    let Some(runtime) = runtime else {
        return hooks;
    };
    if runtime.has_handlers("before_provider_request") {
        let runtime = Arc::new(runtime.clone());
        hooks.before_provider_request = Some(Arc::new(move |payload: serde_json::Value| {
            let runtime = Arc::clone(&runtime);
            Box::pin(async move {
                let mut event = serde_json::json!({
                    "type": "before_provider_request",
                    "payload": payload,
                });
                match runtime.emit("before_provider_request", &mut event).await {
                    Ok(outcome) => {
                        if outcome.result.is_null() {
                            payload
                        } else {
                            outcome.result
                        }
                    }
                    Err(error) => {
                        eprintln!("[ext] before_provider_request dispatch failed: {error}");
                        payload
                    }
                }
            })
        }));
    }
    if runtime.has_handlers("after_provider_response") {
        let runtime = Arc::new(runtime.clone());
        hooks.after_provider_response = Some(Arc::new(
            move |status: u16, headers: std::collections::BTreeMap<String, String>| {
                let runtime = Arc::clone(&runtime);
                Box::pin(async move {
                    let mut event = serde_json::json!({
                        "type": "after_provider_response",
                        "status": status,
                        "headers": headers,
                    });
                    if let Err(error) = runtime.emit("after_provider_response", &mut event).await {
                        eprintln!("[ext] after_provider_response dispatch failed: {error}");
                    }
                })
            },
        ));
    }
    hooks
}

/// Whether a paged prompt may materialize its full model context from the
/// session file without widening the manager.
///
/// Two consumers need the manager's full ENTRY list during a run, not just
/// the model context: a live JS runtime (`ctx.sessionManager`) and an
/// `agent_before_settle` continuation (it re-projects the session). A
/// builtin-only plan has no JS runtime, and no builtin registers that
/// continuation. When in doubt this returns `false` and the caller keeps the
/// eager widen.
fn print_allows_paged_prompt_context(plugins: Option<&Arc<PluginHost>>) -> bool {
    let Some(plugins) = plugins else {
        return true;
    };
    if plugins.js_handle().is_some() {
        return false;
    }
    !plugins.has_handlers("agent_before_settle")
}

/// Whether the print widen fallback may stream its transcript from the session
/// file instead of materializing `widen_to_full` + a full projection.
///
/// Conservative on purpose — every uncertain case keeps the projection path:
///
/// * the adapter must be the OpenAI-compatible `/chat/completions` codec and
///   its streamed body path must be available (no `on_payload`, no
///   `before_provider_request`, no Anthropic-style cache markers, no Copilot
///   dynamic headers);
/// * compaction must be disabled: its threshold hook estimates tokens from
///   `Context::messages`, which no longer holds the historical prefix;
/// * no JS runtime / `agent_before_settle` handler may observe or replace the
///   context (`print_allows_paged_prompt_context`), and no JS `context` /
///   `context_with_system` handler may rewrite it.
fn print_can_stream_widen(
    model: &pir_ai_types::Model,
    plugins: Option<&Arc<PluginHost>>,
    extensions: Option<&crate::extensions::ExtensionHandle>,
    compaction_config: Option<&CompactionConfig>,
    stream_options: &pir_ai_types::StreamOptions,
) -> bool {
    model.api == "openai-completions"
        && compaction_config.is_none_or(|config| !config.enabled)
        && print_allows_paged_prompt_context(plugins)
        && extensions.is_none_or(|runtime| {
            !runtime.has_handlers("context") && !runtime.has_handlers("context_with_system")
        })
        && crate::ai::api::openai::openai_streamed_body_supported(model, stream_options)
}

/// Tool names already declared ON THE WIRE by a streamed transcript prefix
/// (the `declareToolChanges` seed; see `LoopOptions::initial_declared_tools`).
fn streamed_declared_tool_names(messages: &[Message]) -> std::collections::BTreeSet<String> {
    let mut declared = std::collections::BTreeSet::new();
    for message in messages {
        let (Message::System(system) | Message::Developer(system)) = message else {
            continue;
        };
        for tool in system.tools_added.iter().flatten() {
            declared.insert(tool.name.clone());
        }
        for tool in system.tools_removed.iter().flatten() {
            declared.remove(&tool.name);
        }
    }
    declared
}

/// Per-request transport hooks for the print host, routed through the unified
/// plugin host — the print twin of the session's streamFn seam
/// (agent_session/stream.rs:112-164): the `before_provider_request` payload
/// hook and the `after_provider_response` observer, installed ONLY when the
/// host has a handler (`PluginHost::has_handlers` — the JS runtime's precise
/// per-event answer plus the Rust plugins' declared interest), so
/// extension-free runs never touch the transport.
///
/// The host's ONE ordered dispatch (`PluginHost::emit`) runs the Rust builtins
/// and the JS adapter over the runtime handle the host owns, sharing the
/// merged-result contract the session reads: a null result keeps the original
/// payload, anything else replaces it. The JS side is dispatched exactly once,
/// by the adapter inside `PluginHost::emit` — this path never calls
/// `ExtensionHandle::emit` itself, so a JS handler and a Rust handler
/// (`tool-repair`'s Phase 0 sanitizer) can never double-run. With no host the
/// JS-handle-only fallback ([`extension_transport_hooks`]) keeps the previous
/// behavior for host-less callers.
///
/// No model is known here, so the payload hook keeps the historical coarse
/// interest gate; [`print_transport_hooks_with_model`] is the production entry
/// and can prove the only interested handler inert.
pub fn print_transport_hooks(
    plugins: Option<&Arc<PluginHost>>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
) -> pir_ai_types::ProviderStreamHooks {
    print_transport_hooks_with_model(plugins, runtime, None)
}

/// The unified plugin host for the print host, built the way
/// `AgentSession::new_with_plugins` builds its own: the same JS runtime
/// handle plus the enabled Rust builtins (`mcp`, `codemode`, `context-mode`,
/// ...), one ordered dispatch list. `None` without an extension runtime.
///
/// The print registry merges the host's tools through
/// [`crate::agent::tool_execution::merge_plugin_tools`] (the same call
/// `AgentSession::merged_tool_registry` makes), so a builtin's model-facing
/// tools are declared to the provider exactly as they are in the interactive
/// host. That merge used to be MISSING here: print drives `agent_loop`
/// directly, so the builtins registered into this host and never reached a
/// request body (`tools=9` in the captured first request of a full build,
/// `scripts/perf/body_probe.py`). The host also gives the run the MCP reach
/// wait hook below and owns the builtin plugin lifecycle for the run. The JS
/// extension tools the print registry carries hand their `reachesTools`
/// declaration to the Rust side (D23 (f): the registry-export snapshot plus
/// the plugin's live per-call probe), so the hook has real input for them.
/// Public for tests/.
///
/// The settings-driven builtin gates are applied here through the SAME helper
/// the session host uses (`AgentSession::host_settings` +
/// `AgentSession::restrict_plan_for_builtins`): `disabledBuiltinExtensions`
/// removes its `builtin:<name>` entries from the
/// recorded plan before the host instantiates them. Print used to build its
/// host directly and skipped that gate, so any settings-only disable worked in
/// the TUI/SDK/RPC hosts but not in `pir print`.
pub fn print_plugin_host(
    extensions: Option<&crate::extensions::ExtensionHandle>,
) -> Option<Arc<PluginHost>> {
    print_plugin_host_in(extensions, None)
}

/// [`print_plugin_host`] against an EXPLICIT agent directory for the
/// settings-driven builtin gates (`None` resolves the process environment
/// once, the historical behavior). A host that owns its agent directory — a
/// test scratch dir, an embedder's scope — passes it here so the
/// `disabledBuiltinExtensions` gate reads THAT directory's `settings.json`
/// instead of the process-wide one.
pub fn print_plugin_host_in(
    extensions: Option<&crate::extensions::ExtensionHandle>,
    agent_dir: Option<&std::path::Path>,
) -> Option<Arc<PluginHost>> {
    let runtime = extensions?;
    let cwd = runtime.config().cwd;
    let settings = crate::agent_session::AgentSession::host_settings_in(Some(&cwd), agent_dir);
    crate::agent_session::AgentSession::restrict_plan_for_builtins(runtime, &settings);
    Some(Arc::new(PluginHost::build_with_agent_dir(
        Some(runtime.clone()),
        Vec::new(),
        agent_dir,
    )))
}

/// `$VAR` / `${VAR}` interpolation for a provider `apiKey` (the print twin of
/// `agent_session::providers::interpolate_api_key`, which is private to that
/// module). Unset variables expand to empty, matching the session.
fn print_interpolate_api_key(value: &str) -> String {
    if !value.contains('$') {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if index + 1 < chars.len() && chars[index + 1] == '{' {
            if let Some(close) = chars[index + 2..].iter().position(|c| *c == '}') {
                let name: String = chars[index + 2..index + 2 + close].iter().collect();
                if !name.is_empty() {
                    if let Ok(value) = std::env::var(&name) {
                        out.push_str(&value);
                    }
                    index += close + 3;
                    continue;
                }
            }
        }
        let mut name = String::new();
        let mut cursor = index + 1;
        while cursor < chars.len() && (chars[cursor].is_alphanumeric() || chars[cursor] == '_') {
            name.push(chars[cursor]);
            cursor += 1;
        }
        if !name.is_empty() {
            if let Ok(value) = std::env::var(&name) {
                out.push_str(&value);
            }
            index = cursor;
            continue;
        }
        out.push('$');
        index += 1;
    }
    out
}

/// Parse one `pi.registerProvider` config's `models` array into [`Model`]s.
///
/// The print twin of `agent_session::providers::parse_provider_models`
/// (private to the session module): fills the upstream defaults the wire
/// shape may omit, then lets `Model`'s serde decode the merged object.
fn print_provider_models(
    provider_id: &str,
    config: &JsonValue,
) -> Result<Vec<pir_ai_types::Model>, String> {
    let Some(models) = config.get("models").and_then(JsonValue::as_array) else {
        return Ok(Vec::new());
    };
    let provider_base_url = config
        .get("baseUrl")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let provider_api = config.get("api").and_then(JsonValue::as_str);
    let provider_headers = config.get("headers").cloned();
    let mut parsed = Vec::with_capacity(models.len());
    for model in models {
        let Some(id) = model.get("id").and_then(JsonValue::as_str) else {
            return Err("model entry is missing `id`".to_owned());
        };
        let mut value = model.clone();
        let object = value
            .as_object_mut()
            .ok_or_else(|| format!("model `{id}` must be an object"))?;
        object
            .entry("name")
            .or_insert_with(|| JsonValue::String(id.to_owned()));
        object.entry("api").or_insert_with(|| {
            JsonValue::String(provider_api.unwrap_or("openai-completions").to_owned())
        });
        object.insert(
            "provider".to_owned(),
            JsonValue::String(provider_id.to_owned()),
        );
        if object
            .get("baseUrl")
            .and_then(JsonValue::as_str)
            .is_none_or(str::is_empty)
        {
            if provider_base_url.is_empty() {
                return Err(format!("model `{id}` has no baseUrl"));
            }
            object.insert(
                "baseUrl".to_owned(),
                JsonValue::String(provider_base_url.to_owned()),
            );
        }
        object.entry("reasoning").or_insert(JsonValue::Bool(false));
        object
            .entry("input")
            .or_insert_with(|| JsonValue::Array(vec![JsonValue::String("text".to_owned())]));
        object
            .entry("contextWindow")
            .or_insert(JsonValue::from(128_000u64));
        object
            .entry("maxTokens")
            .or_insert(JsonValue::from(4_096u64));
        object.entry("cost").or_insert_with(|| {
            serde_json::json!({
                "input": 0.0,
                "output": 0.0,
                "cacheRead": 0.0,
                "cacheWrite": 0.0,
            })
        });
        if let Some(headers) = provider_headers.as_ref().and_then(JsonValue::as_object) {
            let model_headers = object
                .entry("headers")
                .or_insert_with(|| JsonValue::Object(Default::default()));
            if let Some(model_headers) = model_headers.as_object_mut() {
                for (key, value) in headers {
                    model_headers
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        let parsed_model: pir_ai_types::Model = serde_json::from_value(value)
            .map_err(|error| format!("model `{id}` is invalid: {error}"))?;
        parsed.push(parsed_model);
    }
    Ok(parsed)
}

/// Apply the unified plugin registry's `pi.registerProvider` /
/// `pi.registerVirtualModel` definitions to the print host's provider
/// registry.
///
/// `AgentSession` does this on every prompt (`sync_plugin_providers` +
/// `sync_plugin_virtual_models`). Print drives `agent_loop` directly and has
/// no `AgentSession`, so before this hook its provider registry was exactly
/// `PiEnvironment.registry`: an extension provider visible in TUI/RPC/SDK
/// was silently absent from `pir print` / `--mode json`.
///
/// The supported surface is the declarative definition subset print can
/// honor without a session: `models`, `baseUrl`, `api`, `apiKey`, provider
/// headers, `streamSimple` (routed through the JS callback provider) and
/// virtual-model overlays. `refreshModels`/`oauth` callbacks stay
/// session-only; their static model list is still registered so the provider
/// is selectable in print.
pub fn sync_print_plugin_providers(plugins: &PluginHost, registry: &ProviderRegistry) {
    use crate::ai::providers::{RegisterDynamicProviderShared, RegisterJsStreamProviderShared};

    for def in plugins.registry().provider_defs() {
        let Some(id) = def.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        let config = def.get("config").cloned().unwrap_or(JsonValue::Null);
        let wants_js_stream = config.get("streamSimple").and_then(JsonValue::as_bool) == Some(true);
        let base_url = config
            .get("baseUrl")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let api = config
            .get("api")
            .and_then(JsonValue::as_str)
            .unwrap_or("openai-completions")
            .to_owned();
        let mut models = match print_provider_models(id, &config) {
            Ok(models) => models,
            Err(error) => {
                crate::ext_diag!("[ext] print provider `{id}` skipped: {error}");
                continue;
            }
        };
        if models.is_empty() {
            // A model-less `baseUrl` definition overrides the URL of the
            // provider's existing models (upstream `provider-composer`
            // baseUrl-only path).
            if base_url.is_empty() {
                crate::ext_diag!("[ext] print provider `{id}` skipped: no models and no baseUrl");
                continue;
            }
            let existing = registry.get_provider_models(id);
            if existing.is_empty() {
                crate::ext_diag!(
                    "[ext] print provider `{id}` skipped: baseUrl-only override but no known models"
                );
                continue;
            }
            models = existing
                .into_iter()
                .map(|mut model| {
                    model.base_url = base_url.clone();
                    model
                })
                .collect();
        }
        let dynamic = crate::ai::providers::DynamicProviderConfig {
            base_url,
            api_key: config
                .get("apiKey")
                .and_then(JsonValue::as_str)
                .map(print_interpolate_api_key)
                .filter(|key| !key.is_empty()),
            api,
            models,
            compat: None,
            refresh: None,
        };
        if wants_js_stream {
            if let Some(js) = plugins.js_handle() {
                if let Err(error) = registry.register_js_stream_provider_shared(
                    id.to_owned(),
                    dynamic.models.clone(),
                    js.clone(),
                ) {
                    crate::ext_diag!(
                        "[ext] print provider `{id}` streamSimple registration failed: {error}"
                    );
                }
                continue;
            }
        }
        if let Err(error) = registry.register_dynamic_provider_shared(id.to_owned(), dynamic) {
            crate::ext_diag!("[ext] print provider `{id}` registration failed: {error}");
        }
    }

    for def in plugins.registry().virtual_model_defs() {
        let source = def
            .get("source")
            .and_then(JsonValue::as_str)
            .unwrap_or("plugin");

        let registration =
            match crate::ai::virtual_::VirtualModelRegistration::from_wire(&def, source) {
                Ok(registration) => registration,
                Err(error) => {
                    crate::ext_diag!("[ext] print virtual model definition skipped: {error}");
                    continue;
                }
            };
        if let Err(error) = registry.register_virtual_model(registration.clone()) {
            crate::ext_diag!(
                "[ext] print virtual model `{}` registration failed: {error}",
                registration.key()
            );
        }
    }
}

/// Dispatch the print host's `session_start` event through the unified plugin
/// host.
///
/// The host's ordered dispatch reaches the JS face (at its adapter's list
/// position, through the same runtime handle print used before) and every
/// native Rust plugin exactly once, with the upstream wire payload
/// `{type: "session_start", reason}`. Public so the print host's lifecycle
/// event can be pinned by tests.
pub async fn dispatch_print_session_start(host: &PluginHost, reason: &str) {
    let mut payload = serde_json::json!({ "type": "session_start", "reason": reason });
    if let Err(error) = host.emit("session_start", &mut payload).await {
        eprintln!("[ext] session_start dispatch failed: {error}");
    }
}

/// Dispatch the print host's `agent_settled` event to both faces exactly
/// once.
///
/// The unified host's ordered dispatch is used when the print host built one
/// (it reaches the JS adapter and the native plugins); a host-less caller
/// falls back to the bare runtime handle, which is what the print path used
/// before the host existed. `aborted` is the run's abort flag
/// (agent-session.ts:1849 `_emitAgentSettled`).
pub async fn dispatch_print_agent_settled(
    plugins: Option<&Arc<PluginHost>>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
    aborted: bool,
) {
    let mut payload = serde_json::json!({
        "type": "agent_settled",
        "aborted": aborted,
    });
    match plugins {
        Some(host) => {
            if host.has_handlers("agent_settled") {
                if let Err(error) = host.emit("agent_settled", &mut payload).await {
                    eprintln!("[ext] agent_settled dispatch failed: {error}");
                }
            }
        }
        None => {
            if let Some(runtime) = runtime {
                if runtime.has_handlers("agent_settled") {
                    if let Err(error) = runtime.emit("agent_settled", &mut payload).await {
                        eprintln!("[ext] agent_settled dispatch failed: {error}");
                    }
                }
            }
        }
    }
}

/// One prompt after the extension `input` transform.
#[derive(Debug, Clone)]
pub struct PrintPromptInput {
    pub text: String,
    pub images: Vec<ContentBlock>,
    /// A handler returned `{action: "handled"}`: the prompt is consumed and no
    /// model turn starts (upstream `agent-session.ts:2053-2056`). Print keeps
    /// the same semantics per positional prompt.
    pub handled: bool,
}

/// Apply the `input` event to one print prompt through the unified plugin
/// host (text + images, with `handled`), the print twin of
/// `agent_session::prompt_input::dispatch_prompt_input`.
///
/// `source` is the upstream default for a programmatic prompt (`"rpc"` was
/// the historical print value; `AgentSession` uses `"interactive"` for
/// direct prompts — the payload shape is otherwise identical).
/// `host` `None` keeps the JS-handle-only route; a missing handler leaves the
/// prompt byte-identical.
pub async fn transform_print_input_parts(
    host: Option<&PluginHost>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
    text: &str,
    images: Vec<ContentBlock>,
) -> PrintPromptInput {
    let Some(host) = host else {
        let text = match runtime {
            Some(runtime) => crate::agent_session::transform_prompt_input(runtime, text).await,
            None => text.to_owned(),
        };
        return PrintPromptInput {
            text,
            images,
            handled: false,
        };
    };
    if !host.has_handlers("input") {
        return PrintPromptInput {
            text: text.to_owned(),
            images,
            handled: false,
        };
    }
    // The SAME dispatcher AgentSession's prompt path uses: identical payload
    // (source `"rpc"` is print's historical source) and image parsing
    // (`mimeType` defaults to `image/png`, malformed entries dropped). Print
    // used to carry a near-copy that missed that default.
    match crate::agent_session::dispatch_print_prompt_input(host, text, images, "rpc", None).await {
        crate::agent_session::PrintPromptInputAction::Continue { text, images } => {
            PrintPromptInput {
                text,
                images,
                handled: false,
            }
        }
        crate::agent_session::PrintPromptInputAction::Handled => PrintPromptInput {
            text: text.to_owned(),
            images: Vec::new(),
            handled: true,
        },
    }
}

/// Apply the `input` event to the print host's prompt text (legacy
/// string-only shape used by callers/tests that have no images).
pub async fn transform_print_input(
    host: Option<&PluginHost>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
    text: &str,
) -> String {
    transform_print_input_parts(host, runtime, text, Vec::new())
        .await
        .text
}

/// The print-visible result of [`dispatch_print_before_agent_start`].
#[derive(Debug, Default)]
pub struct PrintBeforeAgentStartOutcome {
    pub system_prompt: Option<String>,
    /// The structured sections behind [`Self::system_prompt`] when a handler
    /// mutated `systemPromptOptions` (PIR-BIN-119). The host records these as
    /// the run's system declaration, so a resume replays what the model saw.
    pub system_prompt_sections: Option<crate::system_prompt::SystemPromptSections>,
    /// The active tool names a handler chose for this prompt (PIR-BIN-120):
    /// an explicit `selectedTools` edit, or `pi.setActiveTools()` during the
    /// dispatch. The print host writes it into the invocation's active-set
    /// cell before re-deriving the request, so the wire and the prompt follow
    /// the same list (upstream `_applyToolLoadout(options.selectedTools)`).
    pub selected_tools: Option<Vec<String>>,
    pub injected_messages: Vec<String>,
}

/// Dispatch `before_agent_start` for one print prompt through the shared
/// AgentSession adapter (`agent_session::prompt_loop::
/// dispatch_before_agent_start`), so both hosts build the same payload and
/// apply the same `systemPrompt` / `systemPromptOptions` / `messages` result.
///
/// `systemPromptOptions` is the print host's structured option object (see
/// [`PrintPromptCache::system_prompt_options`]); `plugins` `None` returns the
/// unchanged prompt.
pub async fn dispatch_print_before_agent_start(
    plugins: Option<&PluginHost>,
    prompt: &str,
    images: &[ContentBlock],
    system_prompt: String,
    system_prompt_options: JsonValue,
) -> PrintBeforeAgentStartOutcome {
    dispatch_print_before_agent_start_with_rules(
        plugins,
        prompt,
        images,
        system_prompt,
        system_prompt_options,
        true,
    )
    .await
}

/// [`dispatch_print_before_agent_start`] with the advisory prompt-rule switch
/// (production passes `false` on the `efficient` profile).
pub async fn dispatch_print_before_agent_start_with_rules(
    plugins: Option<&PluginHost>,
    prompt: &str,
    images: &[ContentBlock],
    system_prompt: String,
    system_prompt_options: JsonValue,
    self_check: bool,
) -> PrintBeforeAgentStartOutcome {
    let Some(plugins) = plugins else {
        return PrintBeforeAgentStartOutcome::default();
    };
    if !plugins.has_handlers("before_agent_start") {
        return PrintBeforeAgentStartOutcome::default();
    }
    let package_dir = crate::config::env::package_dir();
    let outcome = crate::agent_session::dispatch_before_agent_start_with_rules(
        plugins,
        crate::agent_session::BeforeAgentStartDispatch {
            prompt: Some(prompt),
            message: None,
            system_prompt,
            system_prompt_options,
            images,
        },
        package_dir.as_deref(),
        self_check,
    )
    .await;
    PrintBeforeAgentStartOutcome {
        system_prompt: outcome.system_prompt,
        system_prompt_sections: outcome.system_prompt_sections,
        selected_tools: outcome.selected_tools,
        injected_messages: outcome.injected_messages,
    }
}

/// When a print notification drain runs (upstream `AgentSession` applies the
/// same `pi.sendMessage` differently while a run is starting vs. when idle).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintNotificationPhase {
    /// The prompt run is being prepared: `sendMessage` steers into THIS run
    /// (AgentSession's busy semantics; `deliverAs: "nextTurn"` still persists
    /// for the next run).
    RunStart,
    /// The run settled (or the host is idle between prompts): `sendMessage`
    /// persists a custom message entry and never starts a run. Print has no
    /// extension-triggered run pump, so `sendUserMessage` is not applied.
    Settled,
}

/// One `pi.sendMessage` payload decoded for the print host.
struct PrintSendMessage {
    custom_type: String,
    content: JsonValue,
    display: bool,
    details: Option<JsonValue>,
}

/// Joined text of a custom message content value (the projection's fallback
/// for untyped content).
fn custom_message_text(content: &JsonValue) -> String {
    match content {
        JsonValue::String(text) => text.clone(),
        JsonValue::Array(items) => items
            .iter()
            .filter_map(|item| {
                (item.get("type").and_then(JsonValue::as_str) == Some("text"))
                    .then(|| item.get("text").and_then(JsonValue::as_str))
                    .flatten()
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

async fn persist_print_custom_message(session: &SharedSession, message: &PrintSendMessage) {
    let mut guard = session.lock().await;
    let Some(manager) = guard.as_mut() else {
        crate::ext_diag!("[ext] sendMessage ignored: the session is not persisted");
        return;
    };
    if let Err(error) = manager.append_custom_message_entry(
        &message.custom_type,
        message.content.clone(),
        message.display,
        message.details.clone(),
    ) {
        crate::ext_diag!("[ext] failed to append custom message entry: {error}");
    }
}

/// Print-host presentation drain: `notify` / `status` keep their historical
/// diagnostic routing; every other presentation class is ignored (print has
/// no TUI surface). The actionable class is applied separately, never printed
/// here.
fn print_presentation_notification(notification: &crate::extensions::Notification) {
    match notification {
        crate::extensions::Notification::Notify { message, level } => match level.as_str() {
            "error" => crate::ext_diag_fatal!("[ext] {level}: {message}"),
            "warning" | "warn" => crate::ext_diag!("[ext] {level}: {message}"),
            _ => crate::ext_diag_info!("[ext] {level}: {message}"),
        },
        crate::extensions::Notification::Status { key, text } => match text {
            Some(text) => crate::ext_diag_info!("[ext] status {key}: {text}"),
            None => crate::ext_diag_info!("[ext] status {key} cleared"),
        },
        _ => {}
    }
}

/// Drain and apply the print host's extension notifications.
///
/// The actionable subset print can honor without an `AgentSession`:
/// - `sendMessage` steers into the run being prepared (`RunStart`) or persists
///   a custom message entry (`Settled`; `deliverAs: "nextTurn"`);
/// - `sendUserMessage` steers its text/image blocks into the preparing run
///   (print never starts an extra run, so the idle form is dropped with a
///   diagnostic);
/// - `appendEntry`, `setSessionName`, `setLabel` persist through the shared
///   session slot;
/// - `abort` aborts the current run signal.
///
/// `setModel` / `setThinkingLevel` / compaction / shutdown requests are
/// logged and ignored: print resolves its model and compaction config once per
/// invocation and has no host loop to apply them (documented in
/// `docs/hooks.md`). Presentation notifications keep the historical
/// `notify`/`status` diagnostic routing. Returns the user messages that must
/// join the preparing run's starting context (they are delivered through the
/// loop preamble, so `message_start`/`message_end` and replacement apply).
pub async fn drain_print_extension_notifications(
    plugins: Option<&Arc<PluginHost>>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
    session: &SharedSession,
    phase: PrintNotificationPhase,
    run_signal: Option<&pir_ai_types::AbortSignal>,
    session_events: Option<&PrintSessionEventSink>,
) -> Vec<Message> {
    let Some(plugins) = plugins else {
        if let Some(runtime) = runtime {
            // No unified host: the historical JS-only drain (Notify/Status
            // diagnostics; actionable notifications were never applied here).
            crate::agent_session::drain_extension_notifications(runtime);
        }
        return Vec::new();
    };
    for notification in plugins.take_notifications(|notification| notification.is_presentation()) {
        print_presentation_notification(&notification);
    }
    let mut injected = Vec::new();
    for notification in plugins.take_notifications(|notification| notification.is_actionable()) {
        match notification {
            crate::extensions::Notification::SendMessage { payload } => {
                let Some(message) = PrintSendMessage::from_payload(&payload) else {
                    crate::ext_diag!("[ext] sendMessage ignored: message requires a customType");
                    continue;
                };
                let deliver_as = payload
                    .get("options")
                    .and_then(|options| options.get("deliverAs"))
                    .and_then(JsonValue::as_str);
                if phase == PrintNotificationPhase::RunStart && deliver_as != Some("nextTurn") {
                    // Busy semantics: the preparing run takes the message.
                    // `triggerTurn: true` cannot start a nested print run, so
                    // steering it is the non-lossy fallback.
                    injected.push(message.user_message());
                } else {
                    persist_print_custom_message(session, &message).await;
                }
            }
            crate::extensions::Notification::SendUserMessage { payload } => {
                if phase == PrintNotificationPhase::RunStart {
                    let content = payload.get("content").cloned().unwrap_or(JsonValue::Null);
                    let blocks = crate::session_manager::projection::content_blocks(&content);
                    if blocks.is_empty() {
                        crate::ext_diag!(
                            "[ext] sendUserMessage ignored: print has no run to steer"
                        );
                    } else {
                        injected.push(Message::User(UserMessage {
                            role: UserRole::User,
                            content: blocks,
                            tools_added: None,
                            tools_removed: None,
                            sections: None,
                            timestamp: pir_ai_types::util::now_ms(),
                        }));
                    }
                } else {
                    crate::ext_diag!(
                        "[ext] sendUserMessage ignored: print does not start extension runs"
                    );
                }
            }
            crate::extensions::Notification::AppendEntry { payload } => {
                let Some(custom_type) = payload.get("customType").and_then(JsonValue::as_str)
                else {
                    crate::ext_diag!("[ext] appendEntry ignored: customType is required");
                    continue;
                };
                let data = payload.get("data").cloned().filter(|data| !data.is_null());
                let mut guard = session.lock().await;
                match guard.as_mut() {
                    Some(manager) => match manager.append_custom_entry(custom_type, data) {
                        Ok(entry_id) => {
                            // Upstream `ctx.appendEntry` emits `entry_appended`
                            // for the stored entry (agent-session.ts:3625-3633);
                            // an append from a `session_start` handler must
                            // reach the JSON sink like any other.
                            emit_print_entry_appended(session_events, manager.entry(&entry_id));
                        }
                        Err(error) => {
                            crate::ext_diag!("[ext] failed to append custom entry: {error}")
                        }
                    },
                    None => {
                        crate::ext_diag!("[ext] appendEntry ignored: the session is not persisted")
                    }
                }
            }
            crate::extensions::Notification::AppendUsage { payload } => {
                // `pi.appendUsage`: the session totals/breakdown count the
                // entry, LLM context never sees it. Print has no footer to
                // refresh; the entry is persisted like any other.
                let usage = payload
                    .get("usage")
                    .and_then(crate::agent::tool_execution::parse_usage_json);
                let fields = (
                    payload.get("kind").and_then(JsonValue::as_str),
                    payload.get("provider").and_then(JsonValue::as_str),
                    payload.get("model").and_then(JsonValue::as_str),
                    usage,
                );
                let (Some(kind), Some(provider), Some(model), Some(usage)) = fields else {
                    crate::ext_diag!(
                        "[ext] appendUsage ignored: kind, provider, model and usage are required"
                    );
                    continue;
                };
                let note = payload.get("note").and_then(JsonValue::as_str);
                let mut guard = session.lock().await;
                match guard.as_mut() {
                    Some(manager) => {
                        match manager.append_usage(kind, provider, model, usage, note) {
                            Ok(entry_id) => {
                                // Upstream `pi.appendUsage` emits
                                // `entry_appended` for the stored usage entry.
                                emit_print_entry_appended(session_events, manager.entry(&entry_id));
                            }
                            Err(error) => {
                                crate::ext_diag!("[ext] failed to append usage entry: {error}")
                            }
                        }
                    }
                    None => {
                        crate::ext_diag!("[ext] appendUsage ignored: the session is not persisted")
                    }
                }
            }
            crate::extensions::Notification::SetSessionName(name) => {
                let mut guard = session.lock().await;
                match guard.as_mut() {
                    Some(manager) => match manager.set_session_name(name.as_deref()) {
                        Ok(final_name) => {
                            crate::ext_diag_info!("[ext] session name: {}", final_name.as_str())
                        }
                        Err(error) => {
                            crate::ext_diag!("[ext] failed to persist session name: {error}")
                        }
                    },
                    None => {
                        crate::ext_diag!(
                            "[ext] setSessionName ignored: the session is not persisted"
                        )
                    }
                }
            }
            crate::extensions::Notification::SetLabel { entry_id, label } => {
                let mut guard = session.lock().await;
                match guard.as_mut() {
                    Some(manager) => {
                        if let Err(error) = manager.set_label(&entry_id, label.as_deref()) {
                            crate::ext_diag!("[ext] failed to persist label: {error}");
                        }
                    }
                    None => {
                        crate::ext_diag!("[ext] setLabel ignored: the session is not persisted")
                    }
                }
            }
            crate::extensions::Notification::Abort => {
                if let Some(signal) = run_signal {
                    signal.abort();
                } else {
                    crate::ext_diag!("[ext] abort requested, but print has no live run signal");
                }
            }
            crate::extensions::Notification::SetModel { .. }
            | crate::extensions::Notification::SetThinkingLevel(_)
            | crate::extensions::Notification::CompactRequest { .. }
            | crate::extensions::Notification::ShutdownRequest => {
                crate::ext_diag!(
                    "[ext] notification ignored in print: the host resolves model/compaction once per invocation"
                );
            }
            other => {
                crate::ext_diag!("[ext] notification ignored in print: {other:?}");
            }
        }
    }
    injected
}

/// One `entry_appended` frame for a drain-persisted entry (upstream
/// `ctx.appendEntry`/`pi.appendUsage` emit it for the stored entry,
/// `agent-session.ts:3625-3638`).
///
/// Shared by the actionable drain when it persists an entry outside the
/// per-message sink, so a `session_start` handler's `pi.appendEntry` reaches
/// `--mode json` exactly like an entry appended during a run.
fn emit_print_entry_appended(
    session_events: Option<&PrintSessionEventSink>,
    entry: Option<&crate::session_manager::FileEntry>,
) {
    let (Some(sink), Some(entry)) = (session_events, entry) else {
        return;
    };
    sink(&SessionEvent::EntryAppended {
        entry: serde_json::to_value(entry).unwrap_or(JsonValue::Null),
    });
}

/// Dispatch the `resources_discover` event for the print host: the shared
/// AgentSession payload/emit adapter, returning the contributed paths the
/// caller loads/merges. `None` when no handler exists or nothing was
/// contributed. Public so the print resource merge is testable without the
/// full CLI.
pub async fn dispatch_print_resources_discover(
    plugins: Option<&PluginHost>,
    cwd: &std::path::Path,
    reason: &str,
) -> Option<crate::extensions::resources::ExtensionResourcePaths> {
    let plugins = plugins?;
    crate::agent_session::dispatch_resources_discover_event(plugins, cwd, reason).await
}

/// Dispatch `agent_before_settle` for the print host over its shared session
/// slot (the shared AgentSession boundary adapter). Public so the print
/// settle contract — payload fields, draft commits and the `continue` gate —
/// is testable without a full `run_print`.
pub async fn dispatch_print_agent_before_settle(
    plugins: Option<&PluginHost>,
    session: SharedSession,
    context: &Context,
    terminal: &pir_ai_types::AssistantMessage,
    pending_messages: bool,
    run_session_id: Option<&str>,
) -> bool {
    let Some(plugins) = plugins else {
        return false;
    };
    if !plugins.has_handlers("agent_before_settle") {
        return false;
    }
    let boundary = crate::agent_session::BoundarySession::Shared(&session);
    crate::agent_session::dispatch_agent_before_settle_boundary(
        plugins,
        Some(boundary),
        context,
        terminal,
        pending_messages,
        run_session_id,
    )
    .await
}

/// Build the print run's `finish_turn` hook: the shared `turn_end` boundary
/// over the print host's `SharedSession` slot. `None` when no handler exists
/// (no loop change at all), matching AgentSession's gate.
///
/// `background` answers `context.canContinue`'s `pendingMessages` from the
/// detached-completion follow-up channel — print's only queued-message source
/// (AgentSession reads its steering/follow-up inboxes there).
pub fn print_turn_end_hook(
    plugins: Option<Arc<PluginHost>>,
    session: SharedSession,
    background: Option<Arc<PrintBackground>>,
    run_session_id: Option<String>,
) -> Option<FinishTurnHook> {
    let plugins = plugins?;
    if !plugins.has_handlers("turn_end") {
        return None;
    }
    Some(Arc::new(move |context: FinishTurnContext| {
        let plugins = Arc::clone(&plugins);
        let session = Arc::clone(&session);
        let background = background.clone();
        let run_session_id = run_session_id.clone();
        Box::pin(async move {
            let pending_messages = match &background {
                Some(background) => background.has_pending_follow_up().await,
                None => false,
            };
            let boundary = crate::agent_session::BoundarySession::Shared(&session);
            let continue_requested = crate::agent_session::dispatch_turn_end_boundary(
                &plugins,
                Some(boundary),
                context.turn_index,
                &context,
                pending_messages,
                run_session_id.as_deref(),
            )
            .await;
            continue_requested.then_some(FinishTurnAction::Continue)
        })
    }))
}

/// The `mcp` builtin's capability in a plugin host's ordered dispatch list, if
/// loaded (the same lookup `agent_session::mcp_reach` makes for the session).
#[cfg(feature = "mcp")]
fn mcp_plugin_of(plugins: &PluginHost) -> Option<&dyn crate::plugins::capabilities::McpCapability> {
    plugins
        .plugins()
        .iter()
        .find_map(|plugin| plugin.mcp_capability())
}

/// The MCP reach wait hook for the print host's loop deps — the same hook
/// (and the same source) the interactive session wires through
/// [`LoopDeps::tool_call_wait`] (`AgentSession::tool_call_wait_hook`,
/// `agent_session/mcp_reach.rs`): the `mcp` builtin answers each call's
/// `McpPlugin::wait_for_tool_call`, so a call that may reach MCP servers
/// waits for them before the batch executes (upstream the `mcp` extension's
/// `tool_call` handler). The hook then anchors MCP discovery publication
/// exactly like the session's (agent_session/mcp_reach.rs:162-163).
/// `None` when there is no plugin host or its ordered dispatch list carries
/// no `mcp` builtin. Public for tests/.
#[cfg(feature = "mcp")]
pub fn print_tool_call_wait(plugins: Option<&Arc<PluginHost>>) -> Option<ToolCallWaitFn> {
    let plugins = Arc::clone(plugins?);
    mcp_plugin_of(&plugins)?;
    Some(Arc::new(
        move |registry: Arc<ToolRegistry>, calls: Vec<crate::agent::tool_batch::AgentToolCall>| {
            let plugins = Arc::clone(&plugins);
            Box::pin(async move {
                let Some(mcp) = mcp_plugin_of(&plugins) else {
                    return;
                };
                for call in &calls {
                    mcp.wait_for_tool_call(&registry, &call.tool_name, &call.arguments)
                        .await;
                }
                // Discovery-publication anchor (the session hook's item 2):
                // the wait may have connected servers, and an earlier MCP call
                // in this run may have refreshed the discovered tool snapshot
                // (`tools/list_changed` -> `tools_dirty`). Print emits through
                // the extension runtime directly (`runtime.emit`), never
                // through `PluginHost::emit`, so the host's tail-of-emit
                // refresh never runs for this host and the batch seam is its
                // only flag consumer. The cache refresh runs first, mirroring
                // `McpPlugin::on_event` ahead of the host's rebuild (the
                // resource tools' exposure feeds that rebuild's registration
                // pass), then the host consumes the flags and rebuilds.
                mcp.refresh_resource_servers().await;
                plugins.refresh_registry_if_changed().await;
            })
        },
    ))
}

/// Without the `mcp` feature there is no `mcp` builtin to reach, so the
/// print host has no MCP wait hook.
#[cfg(not(feature = "mcp"))]
pub fn print_tool_call_wait(plugins: Option<&Arc<PluginHost>>) -> Option<ToolCallWaitFn> {
    let _ = plugins;
    None
}

/// The print host's loop dependencies for one prompt turn (public for
/// tests/): the run registry, scheduler, extension runtime, tool-update
/// channel, the MCP reach wait hook ([`print_tool_call_wait`]), the resolved
/// starting thinking level, and the `tool-repair` builtin's `message_end`
/// repair hook. Extracted so the hook wiring is directly testable — the loop
/// calls the wait hook at its tool seam (agent_loop.rs, post-gate /
/// pre-`execute_batch`) and the repair hook between the extension
/// `message_end` dispatch and the terminal assignment.
///
/// `thinking_level` is the run's resolved starting level (see `run_print`'s
/// resolution) and must equal the `reasoning` baked into every
/// `StreamOptions` the print host sends: `LoopDeps::thinking_level` seeds the
/// loop's `ProviderRequest.thinking_level`, and `registry_stream*` replaces
/// the baked `options.reasoning` with it whenever the two differ. The
/// `LoopDeps` default is `off`, so a print run that left the field unset
/// asked every provider for NO reasoning at all even though its stream
/// options carried a level.
///
/// The returned deps carry NO detach sink and NO follow-up channel: the print
/// host installs both per prompt run through [`PrintBackground::install`]
/// (`run_print`) — or leaves them uninstalled (extension-free unit deps,
/// tests that pin the sink-less loop shape). A `background: true` call in a
/// sink-less print run is stripped by preflight and executes inline in its
/// batch, exactly like every other call.
///
/// `retry` keeps the documented [`LoopDeps`] default (the upstream settings
/// default: enabled, 3 retries) so a bare embedder of this builder is never
/// silently un-retried. `run_print` replaces it with
/// [`print_retry_policy`] over the run's own settings snapshot.
///
/// `max_turns` starts at [`crate::config::defaults::DEFAULT_AGENT_MAX_TURNS`]
/// (the non-interactive default) so a bare embedder is bounded but not cut off
/// at the old 100-turn ceiling; `run_print` replaces it with the process
/// config's value (`PIR_MAX_TURNS` aware).
pub fn print_loop_deps(
    tools: Arc<ToolRegistry>,
    scheduler: ToolScheduler,
    cwd: PathBuf,
    extensions: Option<crate::extensions::ExtensionHandle>,
    tool_updates: Option<crate::agent::tool_execution::ToolUpdateFn>,
    tool_call_wait: Option<ToolCallWaitFn>,
    thinking_level: pir_ai_types::ThinkingLevel,
) -> LoopDeps {
    LoopDeps {
        tools,
        scheduler,
        cwd,
        extensions,
        tool_updates,
        tool_call_wait,
        thinking_level,
        // Same runaway guard as the interactive session and RPC hosts: a
        // model that loops (measured: one logq leg issued the SAME bash call
        // 489 times, 511 turns / 17.4M tokens) must be bounded. The
        // non-interactive default leaves room for the measured soak shape
        // (one tool call per assistant message: a 100-call prompt spends 100
        // turns); `run_print` applies `PIR_MAX_TURNS` on top.
        max_turns: crate::config::defaults::DEFAULT_AGENT_MAX_TURNS,
        ..LoopDeps::default()
    }
}

/// Registry-backed event stream scoped to the print host's provider session
/// (P2-S8-4 print residual).
///
/// Request mapping is identical to
/// [`crate::agent_session::registry_event_stream`]: a `prepare_request`
/// replacement model wins over the baked one, and a replaced thinking level
/// replaces the request's reasoning effort. The only difference is provider
/// (and OAuth credential) resolution: it goes through
/// [`ProviderRegistry::stream_resolving_auth_for`] with `session_key` so an
/// entry owned by another live session sharing this registry cannot capture
/// print's prompt request. Print drives the agent loop without an
/// `AgentSession`; [`ProviderRegistry::standalone_provider_session`] supplies
/// the run-scoped key (the same mechanism branch/compaction summaries use).
fn print_registry_event_stream(
    registry: Arc<ProviderRegistry>,
    session_key: crate::ai::provider::ProviderSessionKey,
    model: pir_ai_types::Model,
    options: pir_ai_types::StreamOptions,
) -> EventStreamFn {
    let base_thinking = options
        .reasoning
        .unwrap_or(pir_ai_types::ThinkingLevel::Off);
    Box::new(move |request: ProviderRequest| {
        let model = request.model.unwrap_or_else(|| model.clone());
        let mut options = options.clone();
        if request.thinking_level != base_thinking {
            options.reasoning = Some(request.thinking_level);
        }
        // The provider trait takes the context by value; the shared request
        // context is materialized once here (zero-copy when this is the last
        // handle), never deep-cloned at request construction.
        let context = crate::agent::agent_loop::context_into_owned(request.context);
        let stream =
            registry.stream_resolving_auth_for(Some(&session_key), model, context, options);
        Box::pin(async move { stream })
    })
}

/// The print host's agent-level turn retry policy from its settings snapshot.
///
/// The interactive session resolves `settings.retry` per prompt through
/// `SettingsManager::agent_retry_policy()` (`agent_session/prompt_loop.rs`);
/// print drives `agent_loop` itself and therefore has to install the policy on
/// `LoopDeps::retry` explicitly. [`crate::config::settings::SettingsManager::retry_policy_from`]
/// is the shared conversion: the upstream defaults fill every absent field, so
/// this resolves the SAME policy the session host would for the same settings.
///
/// `retry.enabled: false` (or `maxRetries: 0`) yields `None`, which the loop
/// treats as a single attempt; a custom `maxRetries`/backoff is honored. The
/// provider block is ignored here on purpose (transport retries are a separate
/// budget, `StreamOptions::max_retries`). An absent `retry` block is the
/// documented enabled default, not a disabled one.
///
/// Public for tests/ and for embedders that build print-shaped deps themselves.
pub fn print_retry_policy(
    settings: &crate::config::settings::Settings,
) -> Option<pir_ai_types::util::AgentRetryPolicy> {
    let retry = settings.retry.clone().unwrap_or_default();
    crate::config::settings::SettingsManager::retry_policy_from(&retry)
}

/// Install the settings-derived agent-level retry policy on a print run's
/// deps (`run_print` calls this for every prompt run). The single assignment
/// seam, so the wiring is directly testable without duplicating it.
pub fn print_apply_retry(deps: &mut LoopDeps, settings: &crate::config::settings::Settings) {
    deps.retry = print_retry_policy(settings);
}

/// The provider-level transport knobs (`settings.retry.provider.*`) for one
/// print run (upstream `sdk.ts:341-352` resolves them per request for every
/// stream the session issues — prompt, compaction, branch summary).
///
/// The run snapshot is resolved ONCE per prompt run, next to
/// [`print_apply_retry`]: a settings edit mid-run must not split one turn's
/// requests across two retry budgets. An absent `provider.maxRetries`
/// resolves to the upstream `?? 0` default (one provider attempt per turn;
/// the agent-level ladder owns transient statuses), while the cap/timeout
/// knobs stay `None` (the transport defaults).
pub fn print_provider_retry_overrides(
    settings: &crate::config::settings::Settings,
) -> crate::config::settings::ProviderRetryOverrides {
    crate::config::settings::ProviderRetryOverrides::from_settings(settings.retry.as_ref())
}

/// Apply [`print_provider_retry_overrides`] to a request's `StreamOptions`
/// without overriding an explicit value the caller already set (upstream
/// `options.maxRetries ?? providerRetrySettings.maxRetries`).
pub fn print_apply_provider_retry(
    options: &mut pir_ai_types::StreamOptions,
    overrides: crate::config::settings::ProviderRetryOverrides,
) {
    overrides.apply_to(options);
}

/// Install the non-interactive turn cap on a print run's deps (`run_print`
/// calls this for every prompt run): [`crate::config::Config::max_turns`],
/// default 1000, `PIR_MAX_TURNS` aware. The single assignment seam, testable
/// like [`print_apply_retry`].
pub fn print_apply_max_turns(deps: &mut LoopDeps, config: &crate::config::Config) {
    deps.max_turns = config.max_turns;
}

/// Apply the opt-in `performance` settings to a print run. A missing object
/// or `profile: "balanced"` leaves every field at its default, which is the
/// historical behavior.
pub fn print_apply_performance(deps: &mut LoopDeps, settings: &crate::config::settings::Settings) {
    let mut performance = settings.performance.clone().unwrap_or_default();
    if let Ok(value) = std::env::var("PIR_PERF_PROFILE") {
        performance.profile = match value.trim().to_ascii_lowercase().as_str() {
            "efficient" => Some(crate::config::settings::PerformanceProfile::Efficient),
            "balanced" => Some(crate::config::settings::PerformanceProfile::Balanced),
            _ => performance.profile,
        };
    }
    if performance.profile() == crate::config::settings::PerformanceProfile::Efficient {
        let hard = performance.effective_hard_turn_budget();
        if hard > 0 {
            deps.max_turns = deps.max_turns.min(hard);
        }
    }
    deps.tool_result_max_bytes = performance.effective_tool_result_max_bytes();
    deps.soft_turn_budget = performance.effective_soft_turn_budget();
    deps.max_total_tokens = performance.effective_max_total_tokens();
}

/// Map one agent-level retry transition onto the session-event shape the
/// interactive host publishes (the exact mapping `agent_session/prompt_loop.rs`
/// installs on `LoopDeps::retry_events`).
///
/// Upstream streams `auto_retry_start` / `auto_retry_end` as ordinary session
/// events in print JSON mode (print-mode.ts `session.subscribe` →
/// `toJsonEvent`). The loop is the only writer of
/// [`agent_loop::AgentRetryEvent`]; the transport's separate retry observers
/// (`StreamOptions::hooks`) never pass through this mapping, so the two retry
/// layers cannot double-report the same retry.
pub fn agent_retry_event_to_session_event(event: &agent_loop::AgentRetryEvent) -> SessionEvent {
    match event {
        agent_loop::AgentRetryEvent::Start {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => SessionEvent::AutoRetryStart {
            attempt: *attempt,
            max_attempts: *max_attempts,
            delay_ms: *delay_ms,
            error_message: error_message.clone(),
        },
        agent_loop::AgentRetryEvent::End {
            success,
            attempt,
            final_error,
        } => SessionEvent::AutoRetryEnd {
            success: *success,
            attempt: *attempt,
            final_error: final_error.clone(),
        },
    }
}

/// Install the agent-level retry lifecycle sink on a print run's deps
/// (`run_print` calls this for every prompt run, right after
/// [`print_apply_retry`]).
///
/// `sink` is the host's out-of-loop session-event channel: JSON mode passes
/// [`json_session_event_sink`], so a re-issued turn appears in `--mode json`
/// as the upstream `auto_retry_start` / `auto_retry_end` lines. TEXT mode
/// passes `None`, leaving the field uninstalled — text print mode streams no
/// session events and its output stays byte-identical. The transport retry
/// observers installed on `transport_hooks` are a different budget and stay
/// untouched (a `RetryableTurn` failure is the only input here; such a
/// failure never reached a transport verdict).
pub fn install_print_retry_events(deps: &mut LoopDeps, sink: Option<PrintSessionEventSink>) {
    deps.retry_events = sink.map(|sink| {
        let sink: agent_loop::AgentRetryEventSink =
            Arc::new(move |event: agent_loop::AgentRetryEvent| {
                sink(&agent_retry_event_to_session_event(&event));
            });
        sink
    });
}

// ---------------------------------------------------------------------------
// Background tool calls in the print host (`TOOL-BACKGROUND-SCOPE.md`)
// ---------------------------------------------------------------------------
//
// Upstream `pi` has no background tool-call concept at all (no
// `background` argument, no `BackgroundTool`/`waitForBackground` symbol in
// the whole package tree), so print mode has no upstream delivery to mirror;
// the closest upstream behavior is print-mode.ts's signal path, which kills
// its tracked detached shell children on SIGTERM/SIGHUP instead of waiting
// for them. The print host therefore reuses pir's OWN established semantics
// (`agent_session/background.rs`): the same registry/delivery/limit, the same
// `backgroundToolResult` transcript frame, the same `background_tool_end`
// event, the same placeholder + follow-up injection for a live run.
//
// The one print-only decision is the EXIT SEMANTICS (upstream leaves it
// undefined; HANDOFF.md §9 item 1 recorded it as a user decision):
// - after the last prompt, the host waits up to
//   [`DEFAULT_BACKGROUND_EXIT_WAIT`] for the calls that outlived it;
// - what is still running when the wait expires is ABORTED (never left
//   dangling), reported on stderr (both modes) and as the same-shaped
//   `background_tool_end` event (json mode), and makes text mode exit 1 —
//   a bounded wait can never hang the process, and losing the result is
//   never silent.

/// Bounded wait the print host grants the background tool calls still in
/// flight when the last prompt finished, before aborting them at exit.
///
/// Conservative reading of the undefined-upstream exit semantics: long enough
/// for the short/medium calls a `background: true` batch typically starts,
/// finite so a hung call can never hold a one-shot process forever (the
/// harness contract: a print run always terminates). A completion that lands
/// inside the wait is delivered in full (event + transcript + text/json
/// surfaces); a call the wait aborts is reported, never silently dropped.
pub const DEFAULT_BACKGROUND_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Extra grace after [`DEFAULT_BACKGROUND_EXIT_WAIT`] expired: the aborted
/// calls' cooperative cancellation (the shell tools' process-tree kill, the
/// extension runtime's abort flag) gets one more bounded window to run before
/// the process returns, so an abort is an actual abort and not just a dropped
/// task. Nothing is delivered in this window (the aborted deliveries are
/// already suppressed by the registry).
const BACKGROUND_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// The print host's background-call surface: ONE registry + ONE delivery
/// bundle for the whole invocation (shared across every prompt of this print
/// process), the run-state claim that gates the live follow-up injection, the
/// session-event list the delivery reports into, and the log of every
/// completion the host observed.
///
/// Built once per `run_print` and installed on each prompt run's deps
/// ([`Self::install`]) — the print twin of the session's construction-time
/// sink installation (`agent_session/build.rs`), over the print host's own
/// `SessionManager` handle and event surfaces.
pub struct PrintBackground {
    /// The in-flight-call registry (limit, per-call abort handles, delivery
    /// count). The same type the session installs.
    registry: Arc<BackgroundRegistry>,
    /// The completion task's owned handles (persist / events / follow-up /
    /// run state / extension merge). Cloned into the sink.
    delivery: BackgroundDelivery,
    /// The delivery-side follow-up channel; its poll is installed on
    /// `LoopDeps::follow_up` by [`Self::install`].
    follow_up: BackgroundFollowUpChannel,
    /// The host's run claim ([`SESSION_RUNNING`] while a prompt run is in
    /// flight): only then does a completion inject into the live loop.
    state: Arc<AtomicU8>,
    /// The host's session-event subscribers (the delivery reports here).
    events: Arc<crate::agent_session::SessionEventHandlers>,
    /// Every completion the host observed, in settle order — the record the
    /// text surface renders and tests assert on.
    reports: Arc<std::sync::Mutex<Vec<SessionEvent>>>,
}

impl crate::agent::tool_execution::BackgroundControl for PrintBackground {
    fn calls(&self) -> Vec<crate::agent::tool_execution::BackgroundCallInfo> {
        self.registry.control_info()
    }

    fn abort(&self, call_id: &str) -> bool {
        self.registry.abort(call_id)
    }

    fn abort_all(&self) -> usize {
        self.registry.abort_all()
    }
}

/// The print host's persistence leg of the background delivery: append the
/// framed `backgroundToolResult` custom entry to the shared session manager
/// (the same append the interactive session's `BackgroundDelivery` performs
/// over its manager handle, `agent_session/build.rs`). A `--no-session` run
/// (`None` inside the lock) keeps no transcript — the delivery's event is
/// then the only record.
fn print_background_persist(session: SharedSession) -> BackgroundPersistFn {
    Arc::new(
        move |framed: String,
              details: JsonValue|
              -> crate::agent::tool_execution::BoxFuture<'static, ()> {
            let session = Arc::clone(&session);
            Box::pin(async move {
                let mut guard = session.lock().await;
                if let Some(session) = guard.as_mut() {
                    if let Err(error) = session.append_custom_message_entry(
                        BACKGROUND_TOOL_RESULT_TYPE,
                        JsonValue::String(framed),
                        false,
                        Some(details),
                    ) {
                        eprintln!("pir: failed to persist a background tool result: {error}");
                    }
                }
            })
        },
    )
}

/// What the print host's exit-time background settle did.
#[derive(Debug, Clone, Default)]
pub struct BackgroundExit {
    /// At least one call was still running when the bounded wait expired and
    /// had to be aborted (its result was lost; the caller reported it).
    pub timed_out: bool,
    /// The calls aborted at exit, in registry order (empty when the host
    /// drained inside the wait).
    pub aborted: Vec<BackgroundCallStatus>,
    /// Completion tasks that were still DELIVERING (persisting / injecting)
    /// when both the budget and the abort grace expired: the call itself
    /// settled (there is nothing left to abort and nothing was lost from the
    /// event stream), but a surface (the transcript entry, the follow-up
    /// injection) may be incomplete at exit. `0` for every normal exit.
    pub undelivered: usize,
}

impl BackgroundExit {
    /// The text-mode exit-code contribution of this disposition: `1` when the
    /// host had to give up on a call (a requested result is missing from the
    /// output — the conservative signal) or a completion was still mid-delivery
    /// at exit, else `0`. Json mode keeps its in-band convention (exit 0, the
    /// abort frames / stderr diagnostics carry the failure).
    pub fn exit_code(&self) -> i32 {
        if self.timed_out || self.undelivered > 0 {
            1
        } else {
            0
        }
    }
}

/// Provider tool definitions for a bare print declared set (no
/// `prepareLoadout` context): the shared session builder
/// ([`crate::agent::tool_execution::declared_tool_definitions`]), so every
/// declared schema carries the scheduler-owned `background` argument (the
/// provider-visible half of the feature) and the strict JSON-schema sampling
/// preference. `run_print` builds its request through
/// [`PrintToolLoadout::definitions`] — this builder plus the hook results —
/// because the bare [`crate::coding_agent::tools::tool_definitions`] declared
/// no `background` argument at all.
pub fn print_tool_definitions(registry: &ToolRegistry) -> Vec<pir_ai_types::Tool> {
    let declared: Vec<Arc<dyn crate::agent::tool_execution::AgentTool>> =
        registry.iter().cloned().collect();
    crate::agent::tool_execution::declared_tool_definitions(
        &declared,
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeSet::new(),
    )
}

/// Re-activate the deferred/codemode tools a resumed transcript recorded in
/// its accumulated `toolsAdded` declarations (upstream
/// `_restoreToolsFromTranscript`).
///
/// Only names still registered with a non-direct exposure are restorable:
/// a deferred/codemode tool is callable only through `tool_search`/codemode,
/// so it can never have been declared on the wire without that activation;
/// `toolsRemoved` is already folded into `recorded`. Names already active are
/// kept once. Public for tests.
/// The transcript's accumulated tool declarations (`toolsAdded` minus
/// `toolsRemoved`), the input of [`restore_recorded_active_tools`]. Public
/// for tests; `None` when the transcript declares nothing (a fresh run).
pub fn recorded_active_tools(
    messages: &[pir_ai_types::Message],
) -> Option<std::collections::BTreeSet<String>> {
    crate::agent::agent_loop::declared_tool_names(messages)
}

pub fn restore_recorded_active_tools(
    registry: &ToolRegistry,
    recorded: impl IntoIterator<Item = String>,
    names: &mut Vec<String>,
) {
    for name in recorded {
        let restorable = registry.get(&name).is_some_and(|tool| {
            matches!(
                tool.exposure(),
                crate::agent::tool_execution::ToolExposure::Codemode
                    | crate::agent::tool_execution::ToolExposure::Deferred
            )
        });
        if restorable && !names.iter().any(|existing| existing == &name) {
            names.push(name);
        }
    }
}

/// Build the run's leading system declaration row for `print`.
///
/// Upstream's `_prepareRun` returns `[updateMessage, ...prompts]` when
/// `_preparePromptAndToolLoadout` diffs a section patch against the
/// transcript's replayed sections (`agent-session.ts:1858-1870, 2036-2083`),
/// and `runAgentLoop` keeps that message ahead of the prompts. Print carries
/// the prompt outside the transcript (`Context::system_prompt`) and drives the
/// loop directly, so the host appends this row itself before the starting user
/// message:
///
/// - a NEW transcript gets the full render (`sections` + `toolsAdded`), the
///   `model_change → thinking_level_change → system → user …` open;
/// - a RESUMED transcript gets only the diff against its replayed sections
///   (a `--append-system-prompt`/`--system-prompt`/MCP change included) and
///   the tool delta against its recorded declarations, exactly like the
///   AgentSession path (PIR-BIN-114);
/// - recording the run's tool set makes the loop's `declareToolChanges` a
///   no-op for the run, so no second declaration row appears after the user
///   message.
///
/// Returns `None` when nothing changed (and for a paged session, whose skipped
/// prefix is never re-parsed here). On success the appended entry's id and its
/// in-memory twin are returned: the host emits the entry's `entry_appended`
/// frame and announces it through the message lifecycle.
pub fn print_append_initial_system_declaration(
    session: &mut crate::session_manager::SessionManager,
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> crate::Result<Option<(String, pir_ai_types::Message)>> {
    if session.is_paged() {
        return Ok(None);
    }
    let transcript = session.build_session_messages();
    let DeclarationParts {
        tools_added,
        tools_removed,
        sections: sections_json,
    } = print_system_declaration_delta(&transcript, tools, sections);
    if tools_added.is_none() && tools_removed.is_none() && sections_json.is_none() {
        return Ok(None);
    }
    let timestamp = pir_ai_types::util::now_ms();
    let entry_id = session.append_system_declaration(
        "",
        sections_json.clone(),
        tools_added.clone(),
        tools_removed.clone(),
        timestamp,
    )?;
    Ok(Some((
        entry_id,
        print_system_declaration_message(
            tools_added.as_ref(),
            tools_removed.as_ref(),
            sections_json.as_ref(),
            timestamp,
        ),
    )))
}

/// The three declaration halves for one print run.
struct DeclarationParts {
    tools_added: Option<serde_json::Value>,
    tools_removed: Option<serde_json::Value>,
    sections: Option<serde_json::Value>,
}

/// The section patch this run adds on top of the transcript's replayed
/// sections, plus the tool delta against the transcript's recorded
/// declarations. Mirrors `AgentSession::initial_system_declaration_facts`
/// (PIR-BIN-114) for the print host; the first run sees the whole render
/// because the transcript replays to an empty section set.
///
/// One transcript pass (`build_session_messages`) produces all three parts:
/// the branch is already materialized for the request itself, and a second
/// full build here doubled that cost on every prompt.
fn print_system_declaration_delta(
    transcript: &[pir_ai_types::Message],
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> DeclarationParts {
    let mut previous = crate::system_prompt::SystemPromptSections::default();
    let mut recorded: Vec<pir_ai_types::Tool> = Vec::new();
    for message in transcript {
        let pir_ai_types::Message::System(system) = message else {
            continue;
        };
        if let Some(patch) = &system.sections {
            crate::system_prompt::replay_sections_patch(&mut previous, patch);
        }
        for reference in system.tools_removed.iter().flatten() {
            recorded.retain(|tool| tool.name != reference.name);
        }
        for tool in system.tools_added.iter().flatten() {
            match recorded
                .iter_mut()
                .find(|existing| existing.name == tool.name)
            {
                Some(existing) => *existing = tool.clone(),
                None => recorded.push(tool.clone()),
            }
        }
    }
    let changes = crate::system_prompt::diff_sections(&previous, sections);
    let mut patch = std::collections::BTreeMap::new();
    for (section, text) in &changes.changed {
        patch.insert(section.tag(), Some(text.clone()));
    }
    for section in &changes.removed {
        patch.insert(section.tag(), None);
    }
    let sections_json = (!patch.is_empty()).then(|| {
        serde_json::Value::Object(
            patch
                .into_iter()
                .map(|(name, value)| {
                    (
                        name,
                        value.map_or(serde_json::Value::Null, serde_json::Value::String),
                    )
                })
                .collect(),
        )
    });
    let tools_added: Vec<pir_ai_types::Tool> = tools
        .iter()
        .filter(
            |tool| match recorded.iter().find(|existing| existing.name == tool.name) {
                None => true,
                Some(existing) => {
                    existing.description != tool.description
                        || existing.parameters != tool.parameters
                        || existing.constrained_sampling != tool.constrained_sampling
                }
            },
        )
        .cloned()
        .collect();
    let tools_json =
        (!tools_added.is_empty()).then(|| serde_json::to_value(&tools_added).unwrap_or_default());
    let removed: Vec<pir_ai_types::ToolReference> = recorded
        .into_iter()
        .filter(|tool| !tools.iter().any(|current| current.name == tool.name))
        .map(|tool| pir_ai_types::ToolReference { name: tool.name })
        .collect();
    let removed_json =
        (!removed.is_empty()).then(|| serde_json::to_value(&removed).unwrap_or_default());
    DeclarationParts {
        tools_added: tools_json,
        tools_removed: removed_json,
        sections: sections_json,
    }
}

/// In-memory twin of the initial system declaration (`createInitialSystemMessage`
/// merged with `declareToolChanges`): exactly what the stored row projects to,
/// and what a store-less print run (`--no-session`) announces as its leading
/// `message_start`/`message_end` pair.
fn print_system_declaration_message(
    tools_added: Option<&serde_json::Value>,
    tools_removed: Option<&serde_json::Value>,
    sections_json: Option<&serde_json::Value>,
    timestamp: u64,
) -> pir_ai_types::Message {
    let sections_map = sections_json.and_then(|value| {
        value.as_object().map(|object| {
            object
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
                .collect()
        })
    });
    pir_ai_types::Message::System(pir_ai_types::UserMessage {
        role: pir_ai_types::UserRole::System,
        content: vec![pir_ai_types::ContentBlock::Text(
            pir_ai_types::TextContent {
                text: String::new(),
                text_signature: None,
            },
        )],
        tools_added: tools_added.and_then(|value| serde_json::from_value(value.clone()).ok()),
        tools_removed: tools_removed.and_then(|value| serde_json::from_value(value.clone()).ok()),
        sections: sections_map,
        timestamp,
    })
}

/// The initial system declaration for a host with NO session storage:
/// upstream `_prepareRun` builds the leading system message as part of the
/// prompt itself (`_preparePromptAndToolLoadout` → `messages.unshift`), not as
/// a storage side effect, so `--no-session` still announces it before the
/// starting user message. The diff is taken against the invocation's
/// in-memory transcript, so only the first positional prompt emits the full
/// declaration; a later prompt emits nothing (or the `tool_search` delta the
/// loop records itself). `None` when nothing changed.
pub fn print_initial_system_declaration(
    transcript: &[pir_ai_types::Message],
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> Option<pir_ai_types::Message> {
    let DeclarationParts {
        tools_added,
        tools_removed,
        sections: sections_json,
    } = print_system_declaration_delta(transcript, tools, sections);
    if tools_added.is_none() && tools_removed.is_none() && sections_json.is_none() {
        return None;
    }
    Some(print_system_declaration_message(
        tools_added.as_ref(),
        tools_removed.as_ref(),
        sections_json.as_ref(),
        pir_ai_types::util::now_ms(),
    ))
}

/// Re-derive the declared provider definitions for an active set captured
/// AFTER [`print_tool_loadout`]'s first build — the `tool_search` activation
/// path (`ToolSessionEnv::active_override`).
///
/// The print host builds its loadout once and replays it for every prompt of
/// the invocation; a search writes the loaded names into that cell, so the
/// next prompt's declarations must follow the cell exactly like a session's
/// per-iteration `build_tool_loadout`. The executable registry and callable
/// set stay the first build's (print never narrowed the registry by the
/// selection, so a load only widens the DECLARED set — the same names the
/// loadout would have derived had the selection named them up front).
/// Public for tests/.
pub fn print_active_definitions(
    registry: &ToolRegistry,
    active: &[String],
    plugin_hidden: &[String],
) -> Vec<pir_ai_types::Tool> {
    // `declared_tools` returns the tools in `active` order, so the request
    // array here follows the same order the prompt's `<tools>` section does
    // (PIR-BIN-064; see `PrintToolLoadout::definitions`).
    let declared = crate::agent::tool_execution::declared_tools(registry, active);
    let (descriptions, mut hidden_declarations) = loadout_hook_changes(registry, active);
    // A stateful plugin's declaration filter (`mode`'s lane/mode narrowing)
    // composes with the per-tool `prepareLoadout` hides exactly like the
    // session host's `build_tool_loadout`: the tool stays active and callable,
    // only its declaration leaves the request. This set is resolved per
    // prompt because the `mode` builtin chooses the task lane in
    // `before_agent_start`, AFTER the invocation-level loadout was frozen
    // (PIR-BIN-117).
    hidden_declarations.extend(plugin_hidden.iter().cloned());
    crate::agent::tool_execution::declared_tool_definitions(
        &declared,
        &descriptions,
        &hidden_declarations,
    )
}

/// The print host's [`ToolSessionEnv`](crate::agent::tool_execution::ToolSessionEnv)
/// for one prompt run.
///
/// Print drives `agent_loop` without an `AgentSession`, so this env is the
/// only place the tools' session services (background control, the live
/// registry, the active-set cell) live. `resolved_active` is the run's
/// resolution of the tool selection — the same names
/// [`print_tool_loadout`] declares — and it is handed over as
/// [`ToolSessionEnv::active_override`]: `tool_search`'s baseline becomes the
/// run's active set (upstream `getActiveTools()`) instead of the exposure
/// defaults, so the search's additive union keeps every selected name,
/// `tool_search` itself included. The cell is shared by every prompt of the
/// invocation ([`run_print`] builds it once) and only written by
/// `tool_search` / the JS `setActiveTools` store, never re-seeded, so both
/// keep their precedence. No other tool reads the field (grep
/// `ToolSessionEnv.active_override`): the env change is invisible to every
/// other print behavior. Public for tests/.
pub fn print_tool_session_env(
    provider_registry: Arc<ProviderRegistry>,
    model: &pir_ai_types::Model,
    thinking: pir_ai_types::ThinkingLevel,
    registry: Arc<ToolRegistry>,
    resolved_active: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    background: Option<Arc<dyn crate::agent::tool_execution::BackgroundControl>>,
) -> Arc<crate::agent::tool_execution::ToolSessionEnv> {
    print_tool_session_env_with_session(ToolSessionEnvInputs {
        provider_registry,
        model,
        thinking,
        registry,
        resolved_active,
        background,
        session_id: None,
        session_file: None,
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        // The settings-free helper has no manager to consult; the process
        // profile still applies so `PIR_PERF_PROFILE=efficient` reaches
        // subagent budgets.
        performance: crate::config::settings::PerformanceSettings::from_env(),
    })
}

/// The inputs of one print tool session environment.
///
/// [`print_tool_session_env`] forwards the run's tool-selection half with no
/// persisted-session identity; [`print_tool_session_env_with_session`] takes
/// the same bundle with the run's `PI_SESSION_ID` / `PI_SESSION_FILE` values.
pub struct ToolSessionEnvInputs<'a> {
    pub provider_registry: Arc<ProviderRegistry>,
    pub model: &'a pir_ai_types::Model,
    pub thinking: pir_ai_types::ThinkingLevel,
    pub registry: Arc<ToolRegistry>,
    pub resolved_active: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    pub background: Option<Arc<dyn crate::agent::tool_execution::BackgroundControl>>,
    pub session_id: Option<String>,
    pub session_file: Option<std::path::PathBuf>,
    pub cwd: std::path::PathBuf,
    /// Effective performance settings for child-agent budgets.
    pub performance: crate::config::settings::PerformanceSettings,
}

/// [`print_tool_session_env`] with the run's persisted-session identity: the
/// print host exposes these through `PI_SESSION_ID` / `PI_SESSION_FILE` in
/// shell children exactly like an `AgentSession` run (upstream
/// `ctx.sessionManager.getSessionId()` / `getSessionFile()`). An ephemeral
/// `--no-session` run passes `None` for both.
pub fn print_tool_session_env_with_session(
    inputs: ToolSessionEnvInputs<'_>,
) -> Arc<crate::agent::tool_execution::ToolSessionEnv> {
    let ToolSessionEnvInputs {
        provider_registry,
        model,
        thinking,
        registry,
        resolved_active,
        background,
        session_id,
        session_file,
        cwd,
        performance,
    } = inputs;
    Arc::new(crate::agent::tool_execution::ToolSessionEnv {
        live_model: None,
        live_thinking: None,
        provider_registry,
        model: model.clone(),
        thinking,
        session_id,
        session_file,
        base_tools: Arc::clone(&registry),
        has_ui: false,
        project_trusted: crate::extensions::project_trust::resolve_project_trust(
            &cwd,
            &crate::coding_agent::context::agent_dir(),
        ),
        user_agents_dir: None,
        // Print has no explicit agent-directory identity: it reads the same
        // process-resolved directory its own settings/model resolution used,
        // so a child run resolves the identical inputs.
        agent_dir: Some(crate::coding_agent::context::agent_dir()),
        // Print's request key is resolved per prompt by its stream options,
        // not stored on a session; child runs resolve their own from the
        // authority above (models.json/auth/env), exactly like this host.
        credential: None,
        // The loop's `tool_updates` channel takes precedence over this one
        // (`ToolContext::update_channel`), so no duplicate source.
        on_update: None,
        live_tools: Some(registry),
        active_override: Some(resolved_active),
        background,
        // Print has no AgentSession to own a ledger: each prompt environment
        // resolves the mode once from the process environment. A single print
        // invocation is one prompt run, so reads and mutations it performs
        // share this ledger.
        read_ledger: Arc::new(
            crate::agent::read_ledger::ReadLedger::from_env_with_profile(performance.profile()),
        ),
        performance,
        // Print runs a bare prompt, not an AgentSession: there is no parent
        // session for a child's `send_to_parent` to reach.
        session: None,
    })
}

/// This prompt's request declarations ([`run_print`]'s `Context::tools`).
///
/// The loadout's first build (`first_build`) unless the env's active-set cell
/// has moved away from the selection it was seeded with: then the declared
/// set is re-derived from the cell, the print twin of a session's
/// per-iteration `build_tool_loadout` (the cell is the loadout chain's FIRST
/// precedence source, so it is followed verbatim rather than unioned).
/// `tool_search` only ever writes `[..., active, ...matches]`, and the seed is
/// the selection, so a search always ADDS declarations; a JS
/// `setActiveTools` narrowing is honoured the same way a session honours it.
/// `active` is the selection the loadout resolved (the cell's seed), so an
/// unchanged cell never re-derives. Public for tests/.
pub fn print_request_definitions(
    registry: &ToolRegistry,
    first_build: &[pir_ai_types::Tool],
    active: &[String],
    cell: Option<&[String]>,
    plugin_hidden: &[String],
) -> Vec<pir_ai_types::Tool> {
    let mut definitions = match cell {
        Some(names) if names != active => print_active_definitions(registry, names, plugin_hidden),
        _ => first_build.to_vec(),
    };
    // A stateful plugin's declaration filter resolved AFTER this invocation's
    // loadout was frozen (the `mode` builtin chooses the task lane in
    // `before_agent_start`, PIR-BIN-117): drop those names from the wire while
    // leaving the tools active and callable, exactly like a session's
    // per-iteration `build_tool_loadout` does.
    if !plugin_hidden.is_empty() {
        definitions.retain(|tool| !plugin_hidden.iter().any(|name| name == &tool.name));
    }
    definitions
}

/// Run the Rust `prepareLoadout` fan-out for `active` (upstream
/// `_applyToolLoadout`): the union of every declared tool's description
/// rewrites and hidden declarations.
///
/// Shared by [`print_tool_loadout`]'s one-time build and
/// [`print_active_definitions`]'s per-prompt rebuild, so the two agree
/// exactly. Only the Rust hooks run (see the build's comment); the in-tree
/// hook users are Rust.
///
/// This is a prompt RENDER, not a run loadout: `print_tool_loadout` runs it
/// once at startup to derive the declared/hidden surface, long before any
/// provider request. The bash hook warms the persistent shell pool from
/// `prepare_loadout`, so without the [`shell_pool::without_prewarm`] gate
/// `pir print` held a shell member (and its dedicated runtime) at startup
/// even when the invocation never called a tool. The gate keeps the lazy
/// get-or-start path for the first real `bash` call intact.
///
/// [`shell_pool::without_prewarm`]: crate::coding_agent::tools::shell_pool::without_prewarm
fn loadout_hook_changes(
    registry: &ToolRegistry,
    active: &[String],
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeSet<String>,
) {
    crate::coding_agent::tools::shell_pool::without_prewarm(|| {
        crate::agent::tool_execution::ToolLoadout::from_active(registry, active).rust_hook_changes()
    })
}

/// The declared names and the prompt's `hiddenTools` input for one active set,
/// re-derived exactly like [`print_tool_loadout`]'s one-time build (upstream
/// `_rebuildSystemPrompt`'s `selectedTools` + `hiddenTools`,
/// agent-session.ts:1705-1731).
///
/// The declared names keep the active order ([`crate::agent::tool_execution::
/// declared_tools`]); the hidden list is the loadout's: every registered name
/// the declared set leaves out, then the `prepareLoadout` hidden declarations
/// (already-active tools whose declarations requests omit). This is the same
/// pair `print_tool_loadout` builds, so a rebuild renders the same surface a
/// loadout resolved that way would have declared up front.
fn print_prompt_state(
    registry: &ToolRegistry,
    active: &[String],
    plugin_hidden: &[String],
) -> (Vec<String>, Vec<String>) {
    let declared: Vec<String> = crate::agent::tool_execution::declared_tools(registry, active)
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    let declared_set: std::collections::BTreeSet<&str> =
        declared.iter().map(String::as_str).collect();
    let mut hidden: Vec<String> = registry
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !declared_set.contains(name.as_str()))
        .collect();
    let (_, hidden_declarations) = loadout_hook_changes(registry, active);
    let not_already_hidden: Vec<String> = hidden_declarations
        .iter()
        .filter(|name| !hidden.iter().any(|hidden| hidden == *name))
        .cloned()
        .collect();
    hidden.extend(not_already_hidden);
    // Plugin-level declaration filters resolved for THIS prompt (the `mode`
    // builtin's lane/mode narrowing, PIR-BIN-117). They join the prompt's
    // `hiddenTools` input so the `<tools>`/`<rules>` sections describe exactly
    // what the request declares, exactly like a session's
    // `build_tool_loadout` → `sync_context_prompt` pair.
    for name in plugin_hidden {
        if !hidden.iter().any(|existing| existing == name) {
            hidden.push(name.clone());
        }
    }
    (declared, hidden)
}

/// What a [`PrintPromptCache`] last rendered, keyed by the declared surface.
struct PrintedPrompt {
    /// The active set the prompt was rendered from (the loadout's selection or
    /// the run's active-set cell) — the cheap steady-state key.
    active: Vec<String>,
    /// The declared names the render saw, in active order.
    declared: Vec<String>,
    /// The prompt's `hiddenTools` input: every registered name the declared
    /// set leaves out, plus the `prepareLoadout` hidden declarations.
    hidden: Vec<String>,
    /// The plugin-level declaration filter the render applied (`mode`'s
    /// lane/mode narrowing, resolved per prompt by the caller). Part of the
    /// cache key because the same active set under a different lane renders
    /// different `<tools>`/`<rules>` sections.
    plugin_hidden: Vec<String>,
    /// The `mcp_servers` section the prompt was rendered with (`None` = no
    /// such section). Re-read per prompt; a change re-renders.
    mcp_servers: Option<String>,
    /// The rendered system prompt.
    prompt: String,
    /// The structured sections the prompt text was joined from (upstream
    /// `SystemMessage.sections`). Recorded on the session's first system
    /// message so the stored prompt matches pi's shape.
    sections: crate::system_prompt::SystemPromptSections,
}

/// The discovery inputs one [`PrintPromptCache`] is built from.
///
/// They are captured once before the first prompt; [`PrintPromptCache::sync`]
/// re-renders only from these values, never from disk. The `mcp_servers`
/// section is the only input that may also be refreshed later through
/// [`PrintPromptCache::set_mcp_servers`].
pub struct PrintPromptCacheInputs {
    pub preamble_override: Option<String>,
    pub append: Vec<String>,
    pub project_files: Vec<(PathBuf, String)>,
    pub skills: Vec<crate::skills::SkillInfo>,
    pub cwd: PathBuf,
    pub package_dir: Option<PathBuf>,
    pub mcp_servers: Option<String>,
}

/// The print system prompt, re-rendered per prompt when the DECLARED set
/// moves — the session host's D6 behavior (`AgentSession::build_tool_loadout`
/// → `sync_context_prompt`) for the host that drives `agent_loop` itself.
///
/// Print resolves one loadout for the whole invocation, but `tool_search` (and
/// any other writer of `ToolSessionEnv`'s active-set cell: a JS
/// `setActiveTools`, MCP discovery activation) can widen the declared set
/// between prompts. The request declarations already follow the cell
/// ([`print_request_definitions`]); without this the prompt's `<tools>` /
/// `<rules>` / skills hint would keep describing the first prompt's surface,
/// so a loaded match would be declared in the request body but absent from the
/// system prompt. Rendering uses the SAME discovered inputs captured before
/// the first prompt — context files and skills are never re-read — and the
/// `--system-prompt` / `SYSTEM.md` override stays the first build's.
///
/// Steady state is one comparison: when the active set is the one the cached
/// prompt was rendered from, the prompt is returned byte-identically (no hook
/// fan-out, no render). A changed active set re-derives the declared set and
/// hidden declarations and re-renders only when that visible surface actually
/// differs (upstream `_rebuildSystemPrompt` on every active-set change,
/// agent-session.ts:1705-1731). Public for tests/.
pub struct PrintPromptCache {
    /// The fixed prompt override (`--system-prompt` / SYSTEM.md), if any.
    preamble_override: Option<String>,
    /// `--append-system-prompt` addenda (+ APPEND_SYSTEM.md).
    append: Vec<String>,
    /// Context files, read once before the first prompt.
    project_files: Vec<(PathBuf, String)>,
    /// Discovered skills, read once before the first prompt.
    skills: Vec<crate::skills::SkillInfo>,
    /// Working directory (the prompt's `cwd` section).
    cwd: PathBuf,
    /// Package asset dir, resolved once per invocation.
    package_dir: Option<PathBuf>,
    /// The `mcp_servers` section captured from the MCP manager's synchronous
    /// status snapshot (upstream re-renders it per `before_agent_start`,
    /// `extensions/mcp/index.ts:1176-1184`). `None` when MCP is off or has no
    /// enabled servers, so an MCP-less prompt keeps its previous bytes.
    mcp_servers: Option<String>,
    /// Emit the advisory final self-check rule (`efficient` = false).
    self_check: bool,
    /// The last render, if any.
    rendered: Option<PrintedPrompt>,
}

/// The print host's tool surface for one invocation: the executable registry,
/// the active (declared) names, and the registered names the model is not told
/// about.
///
/// The registry stays the FULL registered set — the selection is the
/// ACTIVE-set override, never a registry filter, exactly as the session host
/// applies it ([`crate::agent_session::AgentSession::active_tool_snapshot`] /
/// `resolve_active_override`): every registered tool remains reachable through
/// `ctx.executeTool`, `tool_search` and nested calls, and only the declared
/// set narrows to the selected names.
///
/// This is the parity seam between the two hosts. Print used to hard-filter
/// the registry to the selection, which dropped a tool the selection never
/// named — with `--exclude-tools bash` alone the shared resolver's base is the
/// CORE registry, so every plugin tool the print host merges (`ctx_*`,
/// `todo`, ...) fell out of the registry and became un-callable,
/// while the same selection left it callable in a session.
///
/// `hidden` exposure is the one exception, unchanged: those tools are
/// registered but unreachable (upstream `hidden`), so they never join the
/// executable registry.
///
/// Public for tests/.
pub struct PrintToolLoadout {
    /// The executable registry: every registered tool with `hidden` exposure
    /// removed. The selection never removes a tool from it.
    pub registry: ToolRegistry,
    /// The active names (the override); declared after exposure filtering.
    pub active: Vec<String>,
    /// Names declared to the model, in active order (the declared set BEFORE
    /// the `prepareLoadout` hooks). A hook-hidden name
    /// ([`Self::hidden_declarations`]) stays in this list — it is active and
    /// callable — but [`Self::definitions`] omits its declaration and the
    /// prompt's tool list leaves it out via [`Self::hidden`].
    pub declared: Vec<String>,
    /// Names tools may call through `ctx.executeTool()` (upstream
    /// `_getCallableTools`): active `direct` tools plus every registered
    /// `codemode`/`deferred` tool. `model-only` tools are never callable.
    pub callable: std::collections::BTreeSet<String>,
    /// Registered names the declared set leaves out — the system prompt's
    /// `hiddenTools` input.
    pub hidden: Vec<String>,
    /// Active tools whose declaration a `prepareLoadout` hook hides from
    /// requests (upstream `hiddenDeclarations`): they stay active and callable
    /// and the prompt's tool list leaves them out, but the registry keeps
    /// them.
    pub hidden_declarations: std::collections::BTreeSet<String>,
    /// Model-facing description rewrites a `prepareLoadout` hook returned, by
    /// tool name (upstream `descriptions`).
    pub descriptions: std::collections::BTreeMap<String, String>,
}

/// Resolve the tool selection for a print run and apply it to `registry`
/// (see [`PrintToolLoadout`]). The settings `defaultTools` list arrives
/// already resolved by the caller, exactly as the CLI flags do.
///
/// Errors are the shared resolver's validation failures (`--tools` mixing
/// plain names and `+`/`-` modifiers, patterns in a modifier list).
pub fn print_tool_loadout(
    registry: ToolRegistry,
    settings_default_tools: Option<&[String]>,
    cli_tools: &[String],
    cli_exclude_tools: &[String],
    no_tools: bool,
    no_builtin_tools: bool,
) -> Result<PrintToolLoadout, String> {
    print_tool_loadout_with_profile(
        registry,
        settings_default_tools,
        cli_tools,
        cli_exclude_tools,
        no_tools,
        no_builtin_tools,
        crate::config::settings::PerformanceSettings::from_env().profile(),
    )
}

/// Apply the MCP discovery activation a `codemode`/`deferred` server asks for
/// to a print loadout built with the default tool selection.
///
/// The interactive host performs this through the plugin context bound by
/// `AgentSession` (`McpPlugin::on_context`). Print drives the loop without a
/// session, so no context is bound and `McpPlugin::recompute_discovery_activation`
/// has nothing to write; the same pure decision is applied here before the
/// loadout is frozen. An explicit `--tools` / `settings.defaultTools` choice
/// is authoritative (upstream `setActiveTools`), so callers skip this helper
/// for those.
fn auto_activate_mcp_discovery(loadout: &mut PrintToolLoadout, plugins: Option<&PluginHost>) {
    #[cfg(feature = "mcp")]
    {
        let Some(mcp) = plugins.and_then(mcp_plugin_of) else {
            return;
        };
        let activate = mcp
            .discovery_activation(&loadout.registry, &loadout.active)
            .activate;
        if activate.is_empty() {
            return;
        }
        for name in activate {
            if !loadout.active.iter().any(|active| active == &name) {
                loadout.active.push(name);
            }
        }
        loadout.declared =
            crate::agent::tool_execution::declared_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        loadout.callable =
            crate::agent::tool_execution::callable_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        let hidden = {
            let declared_set: std::collections::BTreeSet<&str> =
                loadout.declared.iter().map(String::as_str).collect();
            loadout
                .registry
                .iter()
                .map(|tool| tool.name().to_string())
                .filter(|name| !declared_set.contains(name.as_str()))
                .collect()
        };
        loadout.hidden = hidden;
    }
    #[cfg(not(feature = "mcp"))]
    let _ = (loadout, plugins);
}

/// Apply a mode plugin's tool contract to a print loadout: the plugin-wide
/// hidden declarations plus the tools a stateful plugin requires to stay
/// active.
///
/// The session host applies both in `AgentSession::build_tool_loadout`
/// (`agent_session/tools.rs`): `required_active_tools()` is unioned back into
/// the default-tools selection, and `hidden_tool_declarations()` narrows what
/// the request declares. Print used to apply neither, which produced a hard
/// failure rather than a weaker declaration:
///
/// - `--perf-profile efficient` (or an explicit `--tools read,bash,edit,write`)
///   narrows the active set to the core four. A large prompt then still routed
///   into foreman, whose whole contract is "delegate through `subagent`" — but
///   `subagent` was outside the narrowed active set, so every delegation
///   answered `Tool subagent not found` while every direct tool answered
///   `Foreman mode: direct tool ... is blocked`, and the run settled
///   successfully having done nothing. (Print now refuses the foreman lane
///   outright; the union still matters for any mode plugin that requires a
///   tool, and for a host that does drive a gated lane.)
/// - A small/medium lane narrows the DECLARATION (`lane_declared_set`) in the
///   session host; print ignored that too and declared the full loadout.
///
/// An explicit selection still wins for the `required` union, exactly as in
/// the session host: `--tools` is the user's instruction and a profile is a
/// preset, so only `uses_default_tools()` sessions get the union. The hidden
/// declarations apply either way — they narrow what is *told*, never what is
/// callable.
fn apply_mode_tool_contract(
    loadout: &mut PrintToolLoadout,
    plugins: Option<&PluginHost>,
    uses_default_tools: bool,
) {
    let Some(plugins) = plugins else {
        return;
    };
    let mut widened = false;
    if uses_default_tools {
        let required = plugins.required_active_tools();
        for name in required {
            if !loadout.active.iter().any(|active| active == &name) {
                loadout.active.push(name);
                widened = true;
            }
        }
    }
    if widened {
        loadout.declared =
            crate::agent::tool_execution::declared_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        loadout.callable =
            crate::agent::tool_execution::callable_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
    }
    let plugin_hidden = plugins.hidden_tool_declarations();
    if plugin_hidden.is_empty() {
        return;
    }
    let declared: std::collections::BTreeSet<String> = loadout.declared.iter().cloned().collect();
    let mut hidden: Vec<String> = loadout
        .registry
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !declared.contains(name))
        .collect();
    for name in plugin_hidden {
        if !hidden.iter().any(|existing| existing == &name) {
            hidden.push(name);
        }
    }
    loadout.hidden = hidden;
    // The same names must ALSO leave the request declarations. `hidden` is the
    // system prompt's `hiddenTools` input; `hidden_declarations` is what
    // `definitions()` filters out of the wire. Writing only the first left
    // `submit_plan` — a plan-mode-only tool — in every normal-mode print
    // request's `tools` array (measured: 881 B of a 20 268 B body) even though
    // the prompt's tool list already hid it. A name is hidden here for the
    // same reason in both places: the host says the model cannot use it.
    let plugin_hidden = plugins.hidden_tool_declarations();
    loadout.hidden_declarations.extend(plugin_hidden);
}

/// Test seam: the exact function `run_print` calls where the loadout is
/// frozen, without building a whole run. The regression tests in
/// `tests/print_mode_contract.rs` use it so they pin production behavior
/// rather than a copy of it.
#[doc(hidden)]
pub fn apply_mode_tool_contract_for_test(
    loadout: &mut PrintToolLoadout,
    plugins: Option<&PluginHost>,
    uses_default_tools: bool,
) {
    apply_mode_tool_contract(loadout, plugins, uses_default_tools);
}

/// Output mode for one print run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Final assistant text only.
    Text,
    /// `--mode json`: header + JSON event lines on stdout.
    Json,
}

impl OutputMode {
    /// The extension-runtime `mode` label for this print host. Both the print
    /// host and the CLI's strict-validation/pre-trust bootstrap config use
    /// this single mapping: a `"print"`/`"json"` mismatch makes
    /// `take_validated_extension_runtime` reject the parked runtime, which
    /// re-evaluates every extension factory (and, before the rejection path
    /// suppressed it, emitted a startup-time `session_shutdown`).
    ///
    /// JSON is protocol-safe in the runtime's stdio routing
    /// (`ext_stdio.rs`); it is a distinct mode upstream too (`ctx.mode`).
    pub fn extension_mode(self) -> &'static str {
        match self {
            Self::Text => "print",
            Self::Json => "json",
        }
    }
}

/// Finish a print run's diagnostics: when the collector was enabled
/// (`PI_TIMING=1`), print the summary block to stderr and — in `--mode json` —
/// emit the final `{"type":"run_diagnostics", ...}` frame on stdout after
/// every event line. A no-op (and no output) otherwise.
fn finish_run_diagnostics(
    collector: &crate::diagnostics::RunDiagnosticsCollector,
    mode: OutputMode,
) {
    let Some(summary) = collector.finish() else {
        return;
    };
    summary.print_to_stderr();
    if mode == OutputMode::Json {
        crate::coding_agent::json::print_run_diagnostics(&summary);
    }
}

/// The stderr warning for a final response cut off at the model's output token
/// limit (upstream print-mode.ts:161, verbatim).
pub const TRUNCATION_WARNING: &str =
    "Response was truncated: the model reached its output token limit.";

/// Text-mode terminal disposition of the final assistant message (upstream
/// print-mode.ts:155-166): a `length` stop reason still prints the partial
/// text, warns on stderr, and produces a nonzero exit code; every other
/// non-`error`/`aborted` reason exits 0.
pub fn truncation_notice(stop_reason: pir_ai_types::StopReason) -> Option<&'static str> {
    (stop_reason == pir_ai_types::StopReason::Length).then_some(TRUNCATION_WARNING)
}

/// Whether a resumed session's leaf ends at a failed assistant request
/// (`stopReason: error`, e.g. an HTTP 10054 connection reset). This is the
/// recovery signal for opt-in "resume and continue from the breakpoint":
/// the branch path is already persisted entry-by-entry, so the interrupted
/// turn's context survives even though that request produced no answer.
///
/// Only the LAST message entry on the projected branch counts: a mid-run
/// `error` followed by later user/toolResult entries is not a breakpoint.
pub fn session_tail_is_error(session: &crate::session_manager::SessionManager) -> bool {
    use crate::session_manager::{FileEntry, StoredMessage};
    session
        .projected_branch_path(None)
        .iter()
        .rev()
        .find_map(|entry| match entry {
            FileEntry::Message(m) => match &m.message {
                StoredMessage::Assistant(a) => {
                    Some(a.stop_reason == pir_ai_types::StopReason::Error)
                }
                // Skip non-assistant message entries while scanning back, but
                // do not let an assistant buried under a later user turn count.
                StoredMessage::User(_) | StoredMessage::Custom(_) => Some(false),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or(false)
}

/// The synthetic continuation prompt injected when `PIR_RESUME_ON_ERROR=1`
/// and a resumed session's leaf is a failed request. The approved plan (if
/// any) is already in the replayed transcript as a `PLAN APPROVED` user turn,
/// so the model sees it; this prompt only tells it to resume rather than
/// re-planning or re-asking.
pub const RESUME_ON_ERROR_PROMPT: &str = "The previous request ended in an error. Continue from where you left off: resume the approved plan using the work already done (files and progress are on disk), do not restart or re-plan, and verify the final result before reporting done.";

/// Fallback continuation text when an explicit resume has no prompt but the
/// leaf is not a failed request (e.g. a clean stop). Keeps a bare `--resume`
/// from issuing an empty-string turn.
pub const RESUME_CONTINUATION_PROMPT: &str = "Continue the previous task from where it left off using the work already done, without restarting, and verify the final result before reporting done.";

/// Env switch for opt-in breakpoint continuation on resume. Off by default so
/// ordinary `--resume` semantics are unchanged.
pub fn resume_on_error_enabled() -> bool {
    std::env::var("PIR_RESUME_ON_ERROR")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// What a print run produced: the text to write on stdout plus the process
/// exit code (upstream `runPrintMode` returns an exit code alongside the
/// output it already wrote).
#[derive(Debug, Clone)]
pub struct PrintOutcome {
    /// Final assistant text (text mode; empty in json mode), with the
    /// `backgroundToolResult` frames of every observed completion appended
    /// ([`text_with_background_reports`]).
    pub text: String,
    /// Whether text mode must write [`Self::text`] as one stdout line. Upstream
    /// prints only inside the loop over the final assistant's text blocks: a
    /// run that produced no text block writes NOTHING (not even a bare `\n`),
    /// while a genuine empty text block still emits its newline. Background
    /// report frames count as emitted text ([`text_with_background_reports`]).
    pub emit_stdout_line: bool,
    /// The process exit status of the run. Nonzero when:
    /// - the final result's stop reason is `error` — in BOTH modes
    ///   ([`TERMINAL_ERROR_EXIT_CODE`]; text mode instead returns `Err`, the
    ///   upstream `runPrintMode` shape, which also exits 1);
    /// - the final response was truncated at the model's output token limit
    ///   (text mode only);
    /// - a background call the run started had to be aborted at exit
    ///   (text mode only).
    pub exit_code: i32,
    /// `true` when the run's own verification gate ended UNVERIFIED — the
    /// declared `--check` was never satisfied. The text/JSON output is
    /// unchanged (the model's answer is still there); the CLI maps this to a
    /// nonzero exit so a caller cannot mistake "claimed done" for "verified
    /// done".
    ///
    /// On this host that is always the declared-check floor: `pir print`
    /// reports [`ExtensionMode::Print`](crate::plugins::services::ExtensionMode::Print),
    /// so the mode builtin refuses the foreman lane (its reviewer gate has
    /// nobody to answer it) and no reviewer budget can be spent here.
    ///
    /// Read from the mode plugin's live phase status cell before the plugin
    /// host shuts down, not from the journal: print only opens a journal when
    /// a mode is active at `session_start`, so a plain `--check` run never has
    /// one. A run with no mode plugin is never unverified — there is no gate
    /// to have failed.
    pub unverified: bool,
}

/// The exit status of a print run whose final result carries
/// `stopReason: "error"` in `--mode json`.
///
/// Upstream `runPrintMode` throws for invocation-level failures (a missing
/// credential is thrown by `session.prompt` before the request) and
/// `print-mode.ts` returns 1 from its `catch`; a CI job on a misconfigured
/// provider therefore fails. pir keeps the failure IN the event stream (the
/// terminal `turn_end`/`agent_end` frames carry `stopReason`/`errorMessage`,
/// which is more useful than upstream's stderr-only report), but the process
/// exit code must still report failure: a JSONL consumer that only checks
/// the exit code must not read a terminal error as success. Text mode keeps
/// its upstream `Err`-propagation path, which produces the same status.
pub const TERMINAL_ERROR_EXIT_CODE: i32 = 1;

/// Exit status of a print run whose verification gate ended UNVERIFIED.
///
/// Distinct from [`TERMINAL_ERROR_EXIT_CODE`]: the run itself completed and
/// produced an answer, but nothing proved the answer is correct. A caller can
/// tell "the request failed" (1) from "the request finished without proving
/// the work" (3) — the same split `scripts/perf/ab-ar/run_ab.mjs` uses for a
/// quality verdict.
pub const UNVERIFIED_EXIT_CODE: i32 = 3;

/// Options for [`run_print`].
pub struct PrintOptions {
    /// The prompt to execute.
    pub prompt: String,
    /// Additional prompts sent in order after `prompt`, each in its own turn
    /// (upstream `runPrintMode`'s `messages`: the positional arguments left
    /// after the initial message).
    pub additional_messages: Vec<String>,
    /// Output mode.
    pub mode: OutputMode,
    /// Resolved session plan (see [`crate::coding_agent::session_resolve`]).
    pub session: SessionPlan,
    /// `--no-context-files`: skip AGENTS.md/CLAUDE.md discovery.
    pub no_context_files: bool,
    /// `--provider` + `--model` (upstream CLI selection takes priority).
    pub cli_provider: Option<String>,
    /// `--model <pattern[:thinking]>`.
    pub cli_model: Option<String>,
    /// `--thinking` (overrides the model-pattern suffix and settings).
    pub cli_thinking: Option<pir_ai_types::ThinkingLevel>,
    /// `--api-key` (overrides every other credential source for the run).
    pub api_key_override: Option<String>,
    /// `--models` patterns: `None` when the flag was absent (the settings
    /// `enabledModels` scope applies), `Some([])` for an explicit empty
    /// `--models ""` (upstream `parsed.models ?? getEnabledModels()`).
    pub model_patterns: Option<Vec<String>>,
    /// `--name`: the session display name.
    pub session_name: Option<String>,
    /// `--system-prompt`: replaces the default preamble.
    pub system_prompt_override: Option<String>,
    /// `--append-system-prompt` entries (text or `@file` contents).
    pub append_system_prompt: Vec<String>,
    /// The settings `defaultTools` selection (already resolved).
    pub settings_default_tools: Option<Vec<String>>,
    /// `--tools` entries (allowlist or pure modifiers).
    pub cli_tools: Vec<String>,
    /// `--exclude-tools` entries.
    pub cli_exclude_tools: Vec<String>,
    /// `--no-tools`.
    pub no_tools: bool,
    /// `--no-builtin-tools`.
    pub no_builtin_tools: bool,
    /// Whether this run continues/resumes an existing session (skips the
    /// "first scoped model" step of the resolution order).
    pub is_continuing: bool,
    /// `--skill` / `--prompt-template` CLI paths and the `--no-skills` /
    /// `--no-prompt-templates` disable flags.
    pub resources: crate::coding_agent::resources::ResourcePathOptions,
    /// Images attached to the FIRST prompt (upstream `PrintModeOptions
    /// .initialImages`, forwarded into `session.prompt(initialMessage,
    /// { images })` as image content blocks; text + images share the one user
    /// message). Later prompts are text-only, like upstream.
    pub images: Vec<pir_ai_types::ImageContent>,
}

/// Run a single prompt in print mode through the configured provider.
///
/// `extension_paths` carries the `-e/--extension` entries plus the default
/// discovery paths resolved by the CLI (see
/// [`crate::extensions::loader::default_extension_paths`]); an empty list
/// skips the extension runtime entirely.
pub async fn run_print(
    options: PrintOptions,
    config: &crate::config::Config,
    extension_paths: &[PathBuf],
) -> crate::Result<PrintOutcome> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let environment = crate::ai::providers::load_pi_environment(Some(&cwd))?;
    // A malformed `models.json` degrades to the built-in catalog with pi's
    // warning on stderr (PIR-BIN-098); never silent, never a startup abort.
    if let Some(warning) = crate::ai::providers::take_models_json_load_warning() {
        eprintln!("{warning}");
    }
    run_print_with_environment(options, config, extension_paths, cwd, environment).await
}

/// A terminal assistant message carrying `message` as the error stop reason
/// (mirrors `crate::ai::provider::error_message` for the no-model case, where
/// no `Model` exists yet).
fn terminal_error_message(message: &str) -> pir_ai_types::AssistantMessage {
    pir_ai_types::AssistantMessage {
        role: pir_ai_types::AssistantRole::Assistant,
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        response_model: None,
        response_id: None,
        diagnostics: Vec::new(),
        usage: Default::default(),
        stop_reason: pir_ai_types::StopReason::Error,
        deferred: None,
        error_message: Some(message.to_owned()),
        raw_stop_reason: None,
        end_turn: None,
        provider_thinking_level: None,
        thinking_level: None,
        duration_ms: None,
        timestamp: pir_ai_types::util::now_ms(),
    }
}

/// A no-prompt JSON print pass (upstream `print-mode.ts:122-127`): create or
/// open the planned session and emit its header line, then exit without a run.
/// Text mode keeps its explicit "no prompt given" diagnostic instead.
pub fn run_empty_json_print(
    plan: &SessionPlan,
    session_dir: &std::path::Path,
    cwd: &str,
) -> crate::Result<()> {
    match open_session_manager(plan, cwd, session_dir)? {
        Some(session) => match session.header() {
            Some(header) => crate::coding_agent::json::print_session_header(header),
            None => print_ephemeral_header(cwd),
        },
        None => print_ephemeral_header(cwd),
    }
    Ok(())
}

/// Print a synthesized session header for an ephemeral (`--no-session`) JSON
/// run (upstream print-mode.ts writes the in-memory session manager's header
/// first): the same `{type:"session",version,id,timestamp,cwd}` shape as a
/// persisted header.
fn print_ephemeral_header(cwd: &str) {
    let header = crate::session_manager::SessionHeader::new(
        crate::session_manager::new_session_id(),
        cwd,
        crate::session_manager::iso_from_ms(pir_ai_types::util::now_ms()),
    );
    crate::coding_agent::json::print_session_header(&header);
}

/// Resolve one `--append-system-prompt` entry: an existing file path's
/// contents (BOM-stripped like [`resolve_prompt_input`], upstream
/// `resolvePromptInput` applies to every append source,
/// resource-loader.ts:663-669), otherwise the literal text. A read failure on
/// an existing path is a hard error here (upstream downgrades it to a
/// warning; pir keeps the stricter surface).
pub fn resolve_text_or_file(entry: &str) -> crate::Result<String> {
    let path = PathBuf::from(entry);
    if path.is_file() {
        let text = std::fs::read_to_string(&path).map_err(|error| {
            anyhow::anyhow!("cannot read --append-system-prompt file {entry}: {error}")
        })?;
        return Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned());
    }
    Ok(entry.to_string())
}

/// Resolve the `--system-prompt` value with upstream `resolvePromptInput`
/// semantics (resource-loader.ts:167-182): a value naming an existing
/// filesystem path is read as a file and BOM-stripped; a read failure warns
/// (upstream `console.error(chalk.yellow(...))`) and the literal value still
/// stands; anything else is the literal text. Mirrors the text-or-file
/// resolution `--append-system-prompt` already applies.
pub fn resolve_prompt_input(input: &str) -> String {
    let path = PathBuf::from(input);
    if path.exists() {
        match std::fs::read_to_string(&path) {
            Ok(text) => return text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
            Err(error) => {
                eprintln!("Warning: Could not read system prompt file {input}: {error}");
            }
        }
    }
    input.to_owned()
}

// ---------------------------------------------------------------------------
// Termination handlers (upstream print-mode.ts:50-68)
// ---------------------------------------------------------------------------

/// Upper bound on the graceful termination window. The abort wakes the shell
/// tool's cancel branch, whose `ProcessTreeKill::terminate` is synchronous
/// (the Windows sweeps take ~150-300 ms, Unix is one `killpg`); the run then
/// settles and clears `run_active`. A wedged run still exits with the
/// conventional code.
const SIGNAL_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Process-termination state shared with the signal listeners.
///
/// This is deliberately NOT the per-prompt run signal: [`Self::signal`] only
/// aborts when the OS asks the process to terminate, while `ctx.abort()` from
/// an extension aborts the current prompt's own signal. The distinction is
/// what lets an extension abort settle normally (`agent_settled`, drain) and
/// continue with the next positional prompt instead of exiting the process.
#[derive(Debug)]
struct PrintTermination {
    signal: pir_ai_types::AbortSignal,
    requested: AtomicBool,
    exit_code: AtomicI32,
}

/// Abort the in-flight run, give it [`SIGNAL_ABORT_GRACE`] to settle (the tool
/// result, including the process-tree kill, is persisted during the run), then
/// exit with the signal's conventional code.
async fn terminate_after_abort(
    termination: Arc<PrintTermination>,
    run_active: Arc<std::sync::atomic::AtomicBool>,
    name: &'static str,
    code: i32,
) -> ! {
    eprintln!("pir: terminated by {name}");
    termination.request(code);
    let deadline = std::time::Instant::now() + SIGNAL_ABORT_GRACE;
    while run_active.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    std::process::exit(code);
}

/// Install the print host's termination handlers: each listener aborts the
/// in-flight run and then exits the process with the conventional code —
/// SIGTERM→143, SIGHUP→129 and SIGINT→130 (upstream print-mode.ts registers
/// SIGTERM/SIGHUP only and exits directly; pir adds the SIGINT abort and lets
/// the abort reach the foreground command's process tree). On Windows there is
/// no SIGTERM/SIGHUP delivery for `pir -p`; the console control events are
/// mapped instead: console close and Ctrl+Break → 143 (the SIGTERM analog),
/// Ctrl+C → 130 (the abort/SIGINT analog, 128+2). Session persistence is
/// per-message (`persist_message` sink), so the exit keeps every message
/// already streamed — the upstream `disposeRuntime` counterpart that pir needs
/// is the completed per-message writes themselves.
fn install_signal_handlers(
    termination: Arc<PrintTermination>,
    run_active: Arc<std::sync::atomic::AtomicBool>,
) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        for (kind, code, name) in [
            (SignalKind::terminate(), 143, "SIGTERM"),
            (SignalKind::hangup(), 129, "SIGHUP"),
            (SignalKind::interrupt(), 130, "SIGINT"),
        ] {
            let Ok(mut stream) = signal(kind) else {
                eprintln!("pir: cannot listen for {name}");
                continue;
            };
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, name, code).await;
                }
            });
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut stream) = tokio::signal::windows::ctrl_close() {
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, "console close", 143).await;
                }
            });
        }
        if let Ok(mut stream) = tokio::signal::windows::ctrl_break() {
            let termination = Arc::clone(&termination);
            let run_active = Arc::clone(&run_active);
            tokio::spawn(async move {
                if stream.recv().await.is_some() {
                    terminate_after_abort(termination, run_active, "ctrl-break", 143).await;
                }
            });
        }
        // `tokio::signal::ctrl_c()` is an async registration on this tokio
        // version; the abort (SIGINT) analog exits 130 (128+2).
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                terminate_after_abort(termination, run_active, "ctrl-c", 130).await;
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Extension commands (upstream print-mode.ts:78-100 commandContextActions)
// ---------------------------------------------------------------------------

/// Execute a leading `/name args` prompt as a NATIVE (Rust backend) plugin
/// command (`/todos`, `/mcp`, ...), the print twin of the TUI worker's
/// native-command route. The command lives in the plugin host's unified
/// registry; it is NOT in the JS runtime's `command_defs()`, so without this
/// branch a builtin command is sent to the model as a prompt.
///
/// Only a `CommandBackend::Rust` registration is claimed here; JS commands
/// keep the existing runtime dispatch
/// ([`try_extension_command_with_events`]) so their legacy registration and
/// reload behavior is unchanged. The outcome's `error` field carries the
/// command's display text even on success (the `/todos` list), so it is
/// reported on stderr as `[ext] command:<name>: <text>` for both faces —
/// the same mapping the TUI worker uses. The turn is consumed either way.
async fn try_native_plugin_command(
    plugins: &crate::plugins::PluginHost,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
) -> bool {
    if !prompt.starts_with('/') {
        return false;
    }
    let (name, args) = match prompt.find(' ') {
        Some(index) => (&prompt[1..index], &prompt[index + 1..]),
        None => (&prompt[1..], ""),
    };
    if name.is_empty() {
        return false;
    }
    let Some(command) = plugins.registry().find_command(name) else {
        return false;
    };
    if !matches!(
        command.backend.as_ref(),
        Some(crate::plugins::CommandBackend::Rust(_))
    ) {
        return false;
    }
    match plugins.dispatch_command(name, args).await {
        Ok(outcome) => {
            if let Some(text) = outcome.error {
                if !text.is_empty() {
                    eprintln!("[ext] command:{name}: {text}");
                }
            }
        }
        Err(error) => eprintln!("[ext] command:{name}: {error}"),
    }
    apply_print_command_actions(name, session, session_dir, navigate_summary, session_events).await;
    true
}

/// Execute a leading `/name args` prompt as an extension command (upstream
/// `AgentSession.prompt` → `_tryExecuteExtensionCommand`, whose command
/// context carries the `commandContextActions` surface): the first registered
/// command wins and the handler runs over the extension actor's RPC mailbox
/// (`dispatch_command`). A registered `reload` command dispatches the
/// runtime's reload action. Session-control actions the handler requested
/// through the command ctx (`ctx.newSession` / `ctx.fork` /
/// `ctx.navigateTree` / `ctx.switchSession` / `ctx.reload` — upstream
/// print-mode.ts:78-100 `commandContextActions`) are drained from the
/// crate-level action queue and applied against this host's shared session
/// storage after the handler settles; application failures surface on stderr
/// like upstream `emitError`, and the turn is consumed either way, like
/// upstream's "handled". `false` means no extension command matched and the
/// prompt falls through to the model.
pub async fn try_extension_command(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
) -> bool {
    try_extension_command_impl(
        runtime,
        prompt,
        session,
        session_dir,
        navigate_summary,
        None,
    )
    .await
}

/// [`try_extension_command`] with the host's out-of-loop session-event sink.
///
/// `run_print` installs it in JSON mode so a `navigateTree({summarize})`
/// branch summary's own retry lifecycle (upstream
/// `summarization_retry_scheduled` / `summarization_retry_attempt_start` /
/// `summarization_retry_finished`) reaches the `--mode json` stream. Text mode
/// passes `None` and emits nothing, exactly like every other print session
/// event.
async fn try_extension_command_with_events(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
) -> bool {
    try_extension_command_impl(
        runtime,
        prompt,
        session,
        session_dir,
        navigate_summary,
        session_events,
    )
    .await
}

async fn try_extension_command_impl(
    runtime: &crate::extensions::ExtensionHandle,
    prompt: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
) -> bool {
    if !prompt.starts_with('/') {
        return false;
    }
    let (name, args) = match prompt.find(' ') {
        Some(index) => (&prompt[1..index], &prompt[index + 1..]),
        None => (&prompt[1..], ""),
    };
    if name.is_empty() {
        return false;
    }
    if !runtime
        .command_defs()
        .iter()
        .any(|command| command.name == name)
    {
        return false;
    }
    match runtime.dispatch_command(name, args).await {
        Ok(outcome) => {
            if let Some(error) = outcome.error {
                eprintln!("[ext] command:{name}: {error}");
            }
        }
        Err(error) => eprintln!("[ext] command:{name}: {error}"),
    }
    apply_print_command_actions(name, session, session_dir, navigate_summary, session_events).await;
    true
}

/// The print host's summarizer-retry observer: maps the compaction module's
/// retry transitions onto the upstream `summarization_retry_*` session events
/// for `source` and writes them through `sink`.
///
/// One mapping serves both out-of-loop summarizer paths — the extension
/// command context's `navigateTree({summarize})` (source `branchSummary`) and
/// the threshold compaction summarizer (source `compaction`, reason
/// `threshold`) — so the wire shapes cannot drift apart. Public for tests/.
pub fn print_summarization_retry_observer(
    sink: PrintSessionEventSink,
    source: crate::agent_session::SummarizationRetrySource,
) -> compaction::SummarizationRetryObserver {
    Arc::new(move |event| {
        let session_event = match event {
            compaction::SummarizationRetryEvent::Scheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => SessionEvent::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            },
            compaction::SummarizationRetryEvent::AttemptStart => {
                SessionEvent::SummarizationRetryAttemptStart { source }
            }
            compaction::SummarizationRetryEvent::Finished => {
                SessionEvent::SummarizationRetryFinished
            }
        };
        sink(&session_event);
    })
}

/// Run one threshold-compaction summarizer pipeline with that run's retry
/// observer installed (upstream `_runAutoCompaction("threshold")` wraps its
/// summarizer in `_summarizationRetryCallbacks({source: "compaction",
/// reason: "threshold"})`).
///
/// The observer is the compaction module's task-local seam
/// ([`compaction::with_summarization_retry`]), so every nested summarizer call
/// of the run (history + split-turn prefix + chunk folds) reports its single
/// dropped-stream retry as `summarization_retry_scheduled` /
/// `summarization_retry_attempt_start` (source `compaction`, reason
/// `threshold`) / `summarization_retry_finished` through the host's
/// out-of-loop sink. Text mode (`None`) runs the future untouched and emits
/// nothing, like every other print session event.
async fn with_threshold_compaction_retry_events<F, T>(
    session_events: &Option<PrintSessionEventSink>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    match session_events {
        Some(sink) => {
            compaction::with_summarization_retry(
                print_summarization_retry_observer(
                    Arc::clone(sink),
                    crate::agent_session::SummarizationRetrySource::Compaction {
                        reason: "threshold",
                    },
                ),
                future,
            )
            .await
        }
        None => future.await,
    }
}

/// Run the branch summarizer with the summarizer-retry observer installed and
/// its lifecycle frames written to `sink`.
///
/// The storage-level [`crate::agent_session::generate_navigation_summary`]
/// accepts no observer (it is shared with hosts that build their own event
/// channel), so the print host installs the compaction module's public
/// task-local observer around the call itself — the same seam the session
/// wraps its navigate summary in (`compaction::with_summarization_retry`).
/// The summarizer's dropped-stream retry then reports upstream
/// `summarization_retry_scheduled` / `summarization_retry_attempt_start`
/// (source `branchSummary`) / `summarization_retry_finished` through the
/// host's out-of-loop sink. Public for tests/.
pub async fn generate_navigation_summary_with_retry_events(
    plan: &crate::agent_session::PreparedNavigateTree,
    binding: &crate::agent_session::NavigateSummaryBinding,
    sink: PrintSessionEventSink,
) -> Result<crate::agent_session::NavigateSummaryOutcome, String> {
    let observer = print_summarization_retry_observer(
        sink,
        crate::agent_session::SummarizationRetrySource::BranchSummary,
    );
    compaction::with_summarization_retry(
        observer,
        crate::agent_session::generate_navigation_summary(plan, binding),
    )
    .await
}

// ---------------------------------------------------------------------------
// Automatic compaction (upstream AgentSession threshold compaction)
// ---------------------------------------------------------------------------

/// Whether a settling print run should wait for in-flight background calls and
/// give the model one more turn to consume a late completion. Extracted as a
/// pure function so every guard is unit-testable without driving the run loop.
#[doc(hidden)]
pub fn should_replay_background(
    aborted: bool,
    termination_requested: bool,
    in_flight: usize,
    settle_iterations: usize,
) -> bool {
    !aborted
        && !termination_requested
        && in_flight > 0
        && settle_iterations < AGENT_BEFORE_SETTLE_CONTINUATION_CAP
}

/// The model compaction thresholds are checked against. The implementation
/// lives in [`crate::compaction`] because every `AgentSession` host needs it
/// (rpc / TUI / server as well as print); re-exported here so the historical
/// `coding_agent::print::threshold_model_for` path keeps working.
pub use crate::agent_session::threshold_model_for;

/// The session hosts' compaction config from the settings `compaction` block.
/// Re-exported from [`crate::compaction`] for the same reason: it is not
/// print-specific, and an `rpc`-only build has no `print` module at all.
pub use crate::agent_session::settings_compaction_config;

/// The print host's out-of-loop session-event sink: every compaction
/// lifecycle frame (`compaction_start` / `compaction_end`) is written through
/// this closure. JSON mode installs [`json_session_event_sink`] — the stdout
/// frame writer [`crate::coding_agent::json::print_session_event`] the
/// transport retry observers above already use — and text mode installs
/// `None`, so a text print run emits no session events (upstream text print
/// mode is silent). Public for tests/, which record the frames instead of
/// writing stdout.
pub type PrintSessionEventSink = Arc<dyn Fn(&SessionEvent) + Send + Sync>;

/// Ordered bridge from the print host's synchronous SessionEvent sink to the
/// plugin faces. A dedicated thread owns a small current-thread runtime so the
/// sink never blocks the print run (and never re-enters the print runtime),
/// while events are dispatched in emission order.
struct PrintPluginSessionBridge {
    tx: std::sync::mpsc::SyncSender<SessionEvent>,
}

impl PrintPluginSessionBridge {
    pub(crate) fn new(plugins: Arc<PluginHost>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<SessionEvent>(256);
        let spawned = std::thread::Builder::new()
            .name("pir-print-session-events".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("[ext] print session-event bridge runtime failed: {error}");
                        return;
                    }
                };
                runtime.block_on(async move {
                    while let Ok(event) = rx.recv() {
                        crate::agent_session::dispatch_session_event_to_plugins(
                            &plugins, &event, true,
                        )
                        .await;
                    }
                });
            });
        if let Err(error) = spawned {
            eprintln!("[ext] print session-event bridge thread failed: {error}");
        }
        Self { tx }
    }

    pub(crate) fn send(&self, event: &SessionEvent) {
        if self.tx.try_send(event.clone()).is_err() {
            crate::ext_diag!("[ext] print session-event bridge queue full; event dropped");
        }
    }
}

/// Build the print host's SessionEvent sink: JSON mode writes stdout frames,
/// and every plugin host receives the same events through the ordered bridge.
/// Text mode with no plugin host stays `None` (upstream text print is silent).
fn print_session_event_sink(
    mode: OutputMode,
    plugins: Option<&Arc<PluginHost>>,
) -> Option<PrintSessionEventSink> {
    let json_sink = (mode == OutputMode::Json).then(json_session_event_sink);
    let plugin_bridge =
        plugins.map(|plugins| Arc::new(PrintPluginSessionBridge::new(Arc::clone(plugins))));
    if json_sink.is_none() && plugin_bridge.is_none() {
        return None;
    }
    Some(Arc::new(move |event: &SessionEvent| {
        if let Some(json_sink) = &json_sink {
            json_sink(event);
        }
        if let Some(plugin_bridge) = &plugin_bridge {
            plugin_bridge.send(event);
        }
    }))
}

/// The JSON-mode sink: the print host's stdout session-event frame writer
/// (see [`crate::coding_agent::json::print_session_event`]).
pub fn json_session_event_sink() -> PrintSessionEventSink {
    Arc::new(crate::coding_agent::json::print_session_event)
}

/// Emit one compaction lifecycle frame to the installed sink. A `None` sink
/// (text mode) is silent — there is no other surface for these frames.
fn emit_compaction_event(sink: &Option<PrintSessionEventSink>, event: SessionEvent) {
    if let Some(sink) = sink {
        sink(&event);
    }
}

/// Report a failed threshold compaction: the matching `compaction_end` frame
/// (when the run had emitted its `compaction_start` — `started`) followed by
/// the extension `session_compact_failed` event (only when a handler exists,
/// upstream's `hasHandlers` gate). This is agent_session's catch order
/// (`compaction_end` first, then the extension event,
/// agent-session.ts:3272-3296; `agent_session/compact.rs`'s
/// `emit_threshold_compaction_persistence_failure`).
async fn report_threshold_compaction_failure(
    plugins: &Option<Arc<PluginHost>>,
    runtime: &Option<crate::extensions::ExtensionHandle>,
    session_events: &Option<PrintSessionEventSink>,
    error: &str,
    started: bool,
) {
    if started {
        emit_compaction_event(session_events, compaction_end_failure(error));
    }
    crate::agent_session::emit_session_compact_failed(
        plugins.as_deref(),
        runtime.as_ref(),
        "threshold",
        Some(&format!("Auto-compaction failed: {error}")),
        false,
        false,
        false,
    )
    .await;
}

/// Report an extension-cancelled threshold compaction: the matching terminal
/// `compaction_end` (aborted, no errorMessage) followed by
/// `session_compact_failed`, exactly the AgentSession threshold-cancel order.
async fn report_threshold_compaction_cancel(
    plugins: &Option<Arc<PluginHost>>,
    runtime: &Option<crate::extensions::ExtensionHandle>,
    session_events: &Option<PrintSessionEventSink>,
) {
    emit_compaction_event(
        session_events,
        SessionEvent::CompactionEnd {
            reason: "threshold",
            result: None,
            aborted: true,
            will_retry: false,
            error_message: None,
        },
    );
    crate::agent_session::emit_session_compact_failed(
        plugins.as_deref(),
        runtime.as_ref(),
        "threshold",
        None,
        true,
        false,
        false,
    )
    .await;
}

/// The session identity a paged compaction was captured from (see the paged
/// fast path in [`print_compaction_hook`]). The provider call runs with the
/// shared session lock RELEASED; this stamp is re-checked before the
/// compaction entry is appended.
struct PagedStamp {
    session_id: String,
    session_file: Option<PathBuf>,
    leaf_id: Option<String>,
}

/// Whether a paged compaction captured at `stamp` may still be committed to
/// `session`: same session identity/file, and the captured leaf still lies on
/// the current leaf path. Appends that landed during the summarizer keep the
/// captured leaf an ancestor of the new leaf (valid: their messages stay in
/// the retained tail); a session switch or a branch move off the captured
/// path invalidates the plan and the entry is NOT appended.
fn paged_compaction_target_valid(
    session: &crate::session_manager::SessionManager,
    stamp: &PagedStamp,
) -> bool {
    if session.id() != stamp.session_id.as_str() {
        return false;
    }
    if session.session_file() != stamp.session_file.as_deref() {
        return false;
    }
    match stamp.leaf_id.as_deref() {
        None => true,
        Some(leaf) => session
            .branch_path_meta(None)
            .iter()
            .any(|entry| entry.id.as_deref() == Some(leaf)),
    }
}

/// `compaction_start` for a threshold run (upstream `_runAutoCompaction`
/// `_emit({type: "compaction_start", reason: "threshold"})`).
fn compaction_start_frame() -> SessionEvent {
    SessionEvent::CompactionStart {
        reason: "threshold",
    }
}

/// The successful `compaction_end`: the upstream wire `CompactionResult`
/// ([`print_compaction_result_wire`]) with `estimatedTokensAfter` estimated
/// from the rebuilt context.
fn compaction_end_success(
    result: &compaction::CompactionResult,
    rebuilt_messages: &[Message],
) -> SessionEvent {
    SessionEvent::CompactionEnd {
        reason: "threshold",
        result: Some(print_compaction_result_wire(
            result,
            compaction::estimate_context_tokens(rebuilt_messages).tokens,
        )),
        aborted: false,
        will_retry: false,
        error_message: None,
    }
}

/// The failed `compaction_end`: upstream's `Auto-compaction failed: …`
/// message (agent_session's threshold hook uses the same text), `result`
/// absent.
fn compaction_end_failure(error: impl std::fmt::Display) -> SessionEvent {
    SessionEvent::CompactionEnd {
        reason: "threshold",
        result: None,
        aborted: false,
        will_retry: false,
        error_message: Some(format!("Auto-compaction failed: {error}")),
    }
}

/// The wire `CompactionResult` object for a `compaction_end` frame
/// (agent_session `compaction_result_wire`, upstream `CompactionResult`):
/// summary / firstKeptEntryId / tokensBefore / estimatedTokensAfter / usage /
/// details.
fn print_compaction_result_wire(
    result: &compaction::CompactionResult,
    estimated_tokens_after: u64,
) -> serde_json::Value {
    serde_json::json!({
        "summary": result.summary,
        "firstKeptEntryId": result.first_kept_entry_id,
        "tokensBefore": result.tokens_before,
        "estimatedTokensAfter": estimated_tokens_after,
        "usage": serde_json::to_value(result.usage).unwrap_or(serde_json::Value::Null),
        "details": print_compaction_details(result),
    })
}

/// The threshold gate over a borrowed cut basis — the resident pipeline's own
/// rule (upstream `_checkCompaction`), shared with the widened fallback:
/// projected tokens when a compaction boundary/context edit makes the plain
/// usage unreliable, the plain message-list estimate otherwise. Both branches
/// estimate the FULL request: a transcript without a usage record also pays
/// for `system_prompt` and `tools`, which live outside `messages`.
fn print_compaction_threshold_met(
    refs: &[compaction::CutEntryRef<'_>],
    branch: &[compaction::PathEntryMeta],
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: Option<&[pir_ai_types::Tool]>,
    model: &pir_ai_types::Model,
    config: &CompactionConfig,
) -> bool {
    let plain_estimate = branch.is_empty() && refs.iter().all(|entry| !entry.is_compaction());
    let context_tokens = if plain_estimate {
        compaction::estimate_request_messages_tokens(messages, system_prompt, tools).tokens
    } else {
        compaction::estimate_request_projected_context_tokens(refs, branch, system_prompt, tools)
            .tokens
    };
    compaction::should_compact_tokens(context_tokens, model.context_window, config)
}

/// Build the print host's loop compaction hook (agent_session
/// `compaction_hook`, threshold reason): when the trigger fires, the cut point
/// is computed over the projection snapshot plus the run's newer messages, the
/// extension `session_before_compact` event may cancel or replace the run, and
/// otherwise the summarizer call(s) run against the threshold model. On
/// success the compaction entry is appended to session storage with the cut
/// point as `firstKeptEntryId`, `session_compact` is emitted, and the
/// `compaction_end` session event closes the pair. Failure returns the original
/// context unchanged (the run continues un-compacted) and reports the failure
/// to extensions as `session_compact_failed` (reason `threshold`), the same
/// event agent_session's hook emits.
///
/// The snapshot is the cut basis only while no compaction succeeded in this
/// run. A successful compaction rebuilds the context (`[summary, retained
/// tail]`) and moves the session leaf onto the compaction entry, so the next
/// threshold trigger of the SAME run re-reads the live session's per-entry
/// metadata and leaf-path metadata (metadata only; no second materialization
/// of the conversation) — `agent_session/compact.rs`'s `snapshot_stale` rule.
/// Without it, a second compaction zips the pre-compaction entry counts/ids
/// against the rebuilt context and persists a `firstKeptEntryId` from before
/// the earlier boundary (or `None`, which self-retains and drops the newest
/// kept messages).
///
/// Session-event parity (upstream `_runAutoCompaction("threshold")`): every
/// run that starts emits `compaction_start {reason: "threshold"}` through
/// `session_events`, and every outcome emits its matching `compaction_end` —
/// the wire result on success, `aborted: false, willRetry: false,
/// errorMessage: Some(..)` on failure. A run that never starts (threshold
/// unmet, nothing to compact) emits NOTHING: in particular the paged fast
/// path's `ThresholdNotMet` no-op stays silent, which is why its trigger is
/// checked before the call ([`compaction::paged::threshold_met`]).
///
/// The summarizer's own single retry is a separate budget: each summarizer
/// pipeline runs inside [`with_threshold_compaction_retry_events`], so a
/// dropped summarizer stream emits the upstream `summarization_retry_*`
/// lifecycle (source `compaction`, reason `threshold`) between the
/// `compaction_start` / `compaction_end` pair. A run without a retry emits no
/// `summarization_retry_*` frame at all.
/// Rebuild a complete context after a paged compaction attempt failed.
/// The live context is normally the resident tail window; sending it as the
/// "full" history would silently drop the skipped prefix. Returns `None` when
/// the session is not paged (the caller then has a complete resident context).
async fn widen_paged_context(
    session: &SharedSession,
    context: &pir_ai_types::Context,
) -> Option<Arc<pir_ai_types::Context>> {
    let projection = {
        let mut guard = session.lock().await;
        let session = guard.as_mut()?;
        if !session.is_paged() {
            return None;
        }
        if let Err(error) = session.widen_to_full() {
            eprintln!("[session] paged widening failed: {error}");
            return None;
        }
        session.build_session_projection().ok()
    };
    let projection = projection?;
    Some(Arc::new(pir_ai_types::Context {
        system_prompt: context.system_prompt.clone(),
        messages: projection.messages,
        tools: context.tools.clone(),
    }))
}

/// The persisted `CompactionEntry` wire shape for a `session_compact` payload
/// (`None` when the run has no storage or the entry id is unknown).
async fn print_compaction_entry_wire(
    session: &SharedSession,
    entry_id: Option<&str>,
) -> Option<JsonValue> {
    let entry_id = entry_id?;
    let guard = session.lock().await;
    let entry = guard.as_ref()?.entry(entry_id)?;
    serde_json::to_value(entry).ok()
}

/// Persist one successful threshold compaction and publish its full success
/// surface: the extension `session_compact` event (with the persisted
/// `compactionEntry`) followed by the `compaction_end` session event — the
/// same order `agent_session/compact.rs` uses. A storage append failure is
/// returned to the caller, which keeps the pre-compaction context.
async fn apply_print_compaction_result(
    compacted: compaction::CompactionResult,
    from_extension: bool,
    context: &Arc<Context>,
    session: &SharedSession,
    plugins: &Option<Arc<PluginHost>>,
    session_events: &Option<PrintSessionEventSink>,
) -> Result<Arc<Context>, String> {
    let appended_entry_id = {
        let mut guard = session.lock().await;
        match guard.as_mut() {
            Some(manager) => Some(
                manager
                    .append_compaction_with_usage(
                        compacted.summary.clone(),
                        compacted.first_kept_entry_id.as_deref(),
                        compacted.tokens_before,
                        Some(print_compaction_details(&compacted)),
                        Some(compacted.usage),
                        from_extension,
                    )
                    .map_err(|error| error.to_string())?,
            ),
            None => None,
        }
    };
    let rebuilt = Arc::new(compaction::rebuilt_context(context, &compacted));
    let estimated_tokens_after = compaction::estimate_context_tokens(&rebuilt.messages).tokens;
    // No plugin host means `emit_session_compact_success` returns immediately;
    // do not serialize the compaction entry (which carries the full system
    // message/tool declarations) and the wire result on that path.
    if plugins.is_some() {
        crate::agent_session::emit_session_compact_success(
            plugins.as_deref(),
            "threshold",
            print_compaction_result_wire(&compacted, estimated_tokens_after),
            print_compaction_entry_wire(session, appended_entry_id.as_deref()).await,
            from_extension,
        )
        .await;
    }
    emit_compaction_event(
        session_events,
        compaction_end_success(&compacted, &rebuilt.messages),
    );
    Ok(rebuilt)
}

/// Dispatch `session_before_compact` for the print threshold hook through the
/// shared AgentSession adapter. `Proceed` when no handler exists (the common
/// case: no branch read, no payload built).
async fn dispatch_print_before_compact(
    plugins: &Option<Arc<PluginHost>>,
    preparation: &compaction::BorrowedCompactionPreparation<'_>,
    session: &SharedSession,
    aborted: bool,
) -> crate::agent_session::BeforeCompactDecision {
    let Some(plugins) = plugins.as_ref() else {
        return crate::agent_session::BeforeCompactDecision::Proceed;
    };
    if !plugins.has_handlers("session_before_compact") {
        return crate::agent_session::BeforeCompactDecision::Proceed;
    }
    let branch_entries = {
        let guard = session.lock().await;
        guard
            .as_ref()
            .map(|session| session.branch_entries(None).unwrap_or_default())
            .unwrap_or_default()
    };
    crate::agent_session::dispatch_before_compact(crate::agent_session::BeforeCompactDispatch {
        plugins: Some(plugins),
        reason: "threshold",
        will_retry: false,
        custom_instructions: None,
        preparation,
        branch_entries: &branch_entries,
        aborted,
    })
    .await
}

/// The run-scoped inputs shared by every [`print_compaction_hook`] variant.
pub struct PrintCompactionInputs {
    pub config: CompactionConfig,
    pub model: pir_ai_types::Model,
    pub registry: Arc<ProviderRegistry>,
    pub api_key: Option<String>,
    pub thinking_level: pir_ai_types::ThinkingLevel,
    pub hooks: pir_ai_types::ProviderStreamHooks,
    pub session: SharedSession,
    pub projected: Option<ProjectionSnapshot>,
    pub plugins: Option<Arc<PluginHost>>,
    pub runtime: Option<crate::extensions::ExtensionHandle>,
    pub session_events: Option<PrintSessionEventSink>,
    /// The run's `settings.retry.provider.*` (upstream sdk.ts:341-352): the
    /// summarizer request carries the same transport budget as every other
    /// request of the run. `Default` keeps the transport defaults.
    pub provider_retry: crate::config::settings::ProviderRetryOverrides,
}

/// Public for tests/.
pub fn print_compaction_hook(inputs: PrintCompactionInputs) -> CompactionFn {
    print_compaction_hook_impl(inputs, None)
}

/// [`print_compaction_hook`] with the run's abort signal: the
/// `session_before_compact.signal.aborted` field reflects the live print run
/// (AgentSession's threshold path passes `compaction_aborted()`; the plain
/// wrapper keeps `false` for host-less callers/tests).
pub fn print_compaction_hook_with_signal(
    inputs: PrintCompactionInputs,
    aborted: pir_ai_types::AbortSignal,
) -> CompactionFn {
    print_compaction_hook_impl(inputs, Some(aborted))
}

/// Compaction entry `details` object: the file-operation lists persisted
/// alongside the summary (agent_session `compaction_details`).
fn print_compaction_details(result: &compaction::CompactionResult) -> serde_json::Value {
    serde_json::json!({
        "readFiles": result.read_files,
        "modifiedFiles": result.modified_files,
    })
}

// paths through these glob re-exports; siblings reach them via `super::`.
// Sub-module surfaces: the print host stages below the facade keep their
// historical `coding_agent::print::…` paths; siblings reach them via `super::`.

mod background;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use background::*;
mod commands;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use commands::*;
mod compaction_hook;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use compaction_hook::*;
mod declarations;
pub use declarations::*;
mod hooks_dispatch;
pub use hooks_dispatch::*;
mod loadout;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use loadout::*;
mod plugins_sync;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use plugins_sync::*;
mod prompt_cache;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use prompt_cache::*;
mod run_env;
pub use run_env::*;
mod send;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use send::*;
mod signals;
#[allow(unused_imports)] // impl-only module: the facade declares the types
pub(crate) use signals::*;
