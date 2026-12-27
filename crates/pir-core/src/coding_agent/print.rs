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

/// Parse a provider-level `compat` block (upstream `ProviderConfigInput.compat`;
/// `provider-composer.ts:211-213` merges it under each model's own compat).
fn sync_print_provider_compat(
    provider_id: &str,
    config: &JsonValue,
) -> Result<Option<pir_ai_types::OpenAiCompat>, String> {
    match config.get("compat") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| {
                format!("provider `{provider_id}` has an invalid compat block: {error}")
            }),
    }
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
        for (field, label) in [
            ("contextWindow", "contextWindow"),
            ("maxTokens", "maxTokens"),
        ] {
            if let Some(value) = model.get(field).filter(|value| !value.is_null()) {
                if value.as_u64().is_none_or(|amount| amount == 0) {
                    return Err(format!(
                        "model `{id}`: invalid {label} (expected a positive integer)"
                    ));
                }
            }
        }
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
            .or_insert(JsonValue::from(16_384u64));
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
        let provider_compat = match sync_print_provider_compat(id, &config) {
            Ok(compat) => compat,
            Err(error) => {
                crate::ext_diag!("[ext] print provider `{id}` skipped: {error}");
                continue;
            }
        };
        let dynamic = crate::ai::providers::DynamicProviderConfig {
            base_url,
            api_key: config
                .get("apiKey")
                .and_then(JsonValue::as_str)
                .map(crate::util::interpolate_env_vars)
                .filter(|key| !key.is_empty()),
            api,
            models,
            compat: provider_compat,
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
    block_images: bool,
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
        let mut context = crate::agent::agent_loop::context_into_owned(request.context);
        if block_images {
            context = crate::agent_session::block_images::apply_block_images(context);
        }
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
mod background_tools;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use background_tools::*;
mod termination;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use termination::*;
mod extension_commands;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use extension_commands::*;
mod compaction_stage;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use compaction_stage::*;
