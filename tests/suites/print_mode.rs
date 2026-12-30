//! Print-mode host units (task G3): the threshold-compaction config
//! resolution (settings `compaction` + per-model override), the `@file`
//! image/text partition (`initialImages`), the extension-command dispatch
//! gating that backs the print host's commandContextActions surface, the
//! plugin-host routes the print run installs (`print_transport_hooks`, the
//! session-context model push, and the `message_end_repair` loop seam), the
//! threshold-compaction lifecycle the JSON stream carries
//! ([`print_compaction_hook`]: `compaction_start` / `compaction_end`), and
//! `background: true` in the one-shot host (the background section: real
//! detach/delivery through [`PrintBackground`], the live follow-up injection,
//! the text/json surfaces, and the bounded exit settle).
//!
//! Fixtures are generated into per-test temp directories (the repository
//! hygiene gate forbids tracked `.ts` files and tests never touch the real
//! `~/.pi` directories).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pir::agent::agent_loop::{
    run_with_options, LoopDeps, LoopOptions, MessageEndRepairContext, MessageEndRepairFn,
    PersistMessageFn, ProviderRequest, StreamFn,
};
use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, BoxFuture, ToolContext, ToolRegistry};
use pir::agent::tool_scheduler::{ToolScheduler, ToolSchedulerConfig};
use pir::agent_session::SessionEvent;
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::providers::PiEnvironment;
use pir::ai::types::{
    AssistantMessage, ContentBlock, Context, Message, Model, ModelCost, ModelCostRates, StopReason,
    StreamOptions, TerminalReason, TextContent, ThinkingContent, ThinkingLevel, ToolCall, Usage,
    UserMessage, UserRole,
};
use pir::coding_agent::json::to_session_event_json;
use pir::coding_agent::print::{
    background_abort_diagnostic, background_abort_event, expand_prompt_file_args,
    partition_file_args, print_apply_max_turns, print_apply_retry, print_compaction_hook,
    print_loop_deps, print_plugin_host, print_retry_policy, print_tool_definitions,
    print_transport_hooks, print_transport_hooks_with_model, run_print_with_environment,
    should_replay_background, text_with_background_reports, try_extension_command, OutputMode,
    PrintBackground, PrintOptions, PrintSessionEventSink, SharedSession,
};
use pir::agent_session::{settings_compaction_config, threshold_model_for};
use pir::coding_agent::resources::ResourcePathOptions;
use pir::coding_agent::session_resolve::SessionPlan;
use pir::compaction::{CompactionConfig, PathEntryMeta, ProjectionEntryMeta};
use pir::config::settings::Settings;
use pir::config::Config;
use pir::extensions::{ExtensionConfig, ExtensionHandle, SessionContextSnapshot};
use pir::plugins::builtin::instantiate_builtin;
use pir::plugins::{AgentPlugin, PluginHost};
use pir::session_manager::{
    AppendFailure, CustomMessageEntry, FileEntry, SessionManager, StoredMessage,
};

// ---------------------------------------------------------------------------
// Fixtures and fakes
// ---------------------------------------------------------------------------

/// Per-test temp directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-print-mode-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_model() -> Model {
    Model {
        id: "test-model".into(),
        name: "Test Model".into(),
        api: "openai-completions".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        context_window: 128_000,
        max_tokens: 4_096,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: None,
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

fn settings_from_json(value: serde_json::Value) -> pir::config::settings::Settings {
    serde_json::from_value(value).expect("parse settings fixture")
}

async fn load_runtime_with_command(dir: &TempDir, command_source: &str) -> ExtensionHandle {
    let source = format!("export default function (pi) {{\n{command_source}\n}}\n");
    let path = dir.0.join("ext.ts");
    std::fs::write(&path, source).expect("write fixture");
    let runtime = ExtensionHandle::start(ExtensionConfig {
        cwd: dir.0.clone(),
        mode: "print".to_string(),
        has_ui: false,
        model: Some("fake-model".to_string()),
        session_id: Some("print-mode-session".to_string()),
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    })
    .expect("extension runtime");
    let result = runtime
        .load(std::slice::from_ref(&path))
        .await
        .expect("load extensions");
    assert!(
        result.errors.is_empty(),
        "extension load errors: {:?}",
        result.errors
    );
    runtime
}

// ---------------------------------------------------------------------------
// Compaction config resolution
// ---------------------------------------------------------------------------

#[test]
fn compaction_config_defaults_when_settings_empty() {
    let settings = settings_from_json(serde_json::json!({}));
    let config = settings_compaction_config(&settings, &test_model())
        .expect("compaction enabled by default");
    // Upstream SETTINGS_DEFAULTS.compaction.
    assert!(config.enabled);
    assert_eq!(config.reserve_tokens, 16_384);
    assert_eq!(config.keep_recent_tokens, 20_000);
}

#[test]
fn compaction_config_disabled_returns_none() {
    let settings = settings_from_json(serde_json::json!({ "compaction": { "enabled": false } }));
    assert!(settings_compaction_config(&settings, &test_model()).is_none());
}

#[test]
fn compaction_config_applies_model_override() {
    let settings = settings_from_json(serde_json::json!({
        "compaction": {
            "enabled": true,
            "reserveTokens": 8_192,
            "keepRecentTokens": 10_000,
            "modelOverrides": {
                "test/test-model": { "reserveTokens": 1_024 }
            }
        }
    }));
    let config = settings_compaction_config(&settings, &test_model()).expect("compaction enabled");
    // Per-model override wins for reserveTokens; the ordinary setting holds
    // for keepRecentTokens (SettingsManager `compactionToken` semantics).
    assert_eq!(config.reserve_tokens, 1_024);
    assert_eq!(config.keep_recent_tokens, 10_000);
}

#[test]
fn compaction_config_other_model_uses_ordinary_settings() {
    let settings = settings_from_json(serde_json::json!({
        "compaction": {
            "enabled": true,
            "reserveTokens": 8_192,
            "modelOverrides": {
                "other/other-model": { "reserveTokens": 1_024 }
            }
        }
    }));
    let config = settings_compaction_config(&settings, &test_model()).expect("compaction enabled");
    assert_eq!(config.reserve_tokens, 8_192);
}

// ---------------------------------------------------------------------------
// Threshold model (virtual routing fallback)
// ---------------------------------------------------------------------------

#[test]
fn threshold_model_for_physical_model_is_identity() {
    let registry = pir::ai::provider::ProviderRegistry::default();
    let model = test_model();
    let threshold = threshold_model_for(&registry, &model);
    assert_eq!(threshold.provider, model.provider);
    assert_eq!(threshold.id, model.id);
    assert_eq!(threshold.context_window, model.context_window);
}

// ---------------------------------------------------------------------------
// `@file` partitioning (initialImages)
// ---------------------------------------------------------------------------

#[test]
fn partition_file_args_splits_images_from_text() {
    let dir = TempDir::new("partition");
    let cwd: &Path = &dir.0;
    // A minimal PNG head (8-byte signature + IHDR length/type) and a text file.
    let png = dir.0.join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-body").expect("write png");
    let text = dir.0.join("notes.txt");
    std::fs::write(&text, "hello").expect("write text");

    let (file_text, images) =
        partition_file_args(&["shot.png".to_string(), "notes.txt".to_string()], cwd)
            .expect("partition");
    // The image positional is consumed as an attachment AND still contributes
    // its upstream marker line; the text positional renders through
    // process_file_arguments at its original position.
    assert_eq!(
        file_text,
        format!(
            "<file name=\"{}\"></file>\n<file name=\"{}\">\nhello\n</file>\n",
            png.display(),
            text.display()
        )
    );
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].mime_type, "image/png");
    let expected = base64_of(&std::fs::read(&png).expect("read png"));
    assert_eq!(images[0].data, expected);
}

#[test]
fn partition_file_args_missing_file_is_error() {
    let dir = TempDir::new("missing");
    let error = partition_file_args(&["nope.png".to_string()], &dir.0)
        .expect_err("missing file is a hard error");
    assert!(error.to_string().contains("File not found"), "{error}");
}

#[test]
fn partition_file_args_empty_is_all_text() {
    let (file_text, images) = partition_file_args(&[], Path::new(".")).expect("empty partition");
    assert!(file_text.is_empty());
    assert!(images.is_empty());
}

/// Binary content that matches no image signature must be rejected with an
/// explicit "binary file" error, never inlined as U+FFFD mojibake.
#[test]
fn partition_file_args_binary_non_image_is_rejected() {
    let dir = TempDir::new("binary");
    let bin = dir.0.join("blob.bin");
    std::fs::write(&bin, [0x00, 0x01, 0x02, 0x03]).expect("write blob");
    let error = partition_file_args(&["blob.bin".to_string()], &dir.0)
        .expect_err("binary @file must be rejected");
    let message = error.to_string();
    assert!(message.contains("Binary file"), "{message}");
    assert!(message.contains("blob.bin"), "{message}");
}

/// Invalid UTF-8 without a NUL is binary too (latin-1 bytes, truncated
/// multi-byte sequence): the lossy decoder would have produced U+FFFD.
#[test]
fn partition_file_args_invalid_utf8_is_rejected() {
    let dir = TempDir::new("invalid-utf8");
    let bin = dir.0.join("legacy.txt");
    std::fs::write(&bin, [0x41, 0xC3, 0x28, 0x42]).expect("write invalid utf8");
    let error = partition_file_args(&["legacy.txt".to_string()], &dir.0)
        .expect_err("invalid UTF-8 @file must be rejected");
    let message = error.to_string();
    assert!(message.contains("Binary file"), "{message}");
    assert!(message.contains("UTF-8"), "{message}");
}

/// Valid UTF-8 text (with a BOM) still renders through the `<file>` block.
#[test]
fn partition_file_args_utf8_text_still_inlines() {
    let dir = TempDir::new("utf8-text");
    let text = dir.0.join("notes.txt");
    std::fs::write(&text, "\u{feff}hello 中文").expect("write text");
    let (file_text, images) =
        partition_file_args(&["notes.txt".to_string()], &dir.0).expect("text partition");
    assert!(
        file_text.contains(&format!("<file name=\"{}\">", text.display())),
        "{file_text}"
    );
    assert!(file_text.contains("hello 中文"), "{file_text}");
    assert!(!file_text.contains('\u{feff}'), "BOM must be stripped");
    assert!(images.is_empty());
}

// ---------------------------------------------------------------------------
// `@file` expansion inside one `pir print` prompt string
// ---------------------------------------------------------------------------

/// Deterministic ASCII body of exactly `size` bytes.
fn sized_prompt_body(size: usize, label: &str) -> String {
    let line = format!("{label}-0123456789abcdef\n");
    let mut body = String::with_capacity(size);
    while body.len() + line.len() <= size {
        body.push_str(&line);
    }
    while body.len() < size {
        body.push('x');
    }
    body
}

fn assert_prompt_file_size(label: &str, size: usize) {
    let dir = TempDir::new(label);
    let path = dir.0.join("notes.txt");
    let body = sized_prompt_body(size, label);
    assert_eq!(body.len(), size);
    std::fs::write(&path, &body).expect("write body");

    let (expanded, images) = expand_prompt_file_args("@notes.txt summarize", &dir.0)
        .expect("expand prompt file reference");
    assert!(images.is_empty());
    assert_eq!(
        expanded,
        format!(
            "<file name=\"{}\">\n{body}\n</file>\nsummarize",
            path.display()
        ),
        "{size}-byte file must be injected byte-for-byte (no truncation)"
    );
}

#[test]
fn expand_prompt_file_args_injects_512_byte_file() {
    assert_prompt_file_size("at-file-512", 512);
}

#[test]
fn expand_prompt_file_args_injects_8_kib_file() {
    assert_prompt_file_size("at-file-8k", 8 * 1024);
}

#[test]
fn expand_prompt_file_args_injects_140_kib_file() {
    assert_prompt_file_size("at-file-140k", 140 * 1024);
}

#[test]
fn expand_prompt_file_args_expands_multiple_files_in_order() {
    let dir = TempDir::new("at-file-multi");
    let first = dir.0.join("a.txt");
    let second = dir.0.join("b.txt");
    std::fs::write(&first, "AAA").expect("write a");
    std::fs::write(&second, "BBB").expect("write b");

    let (expanded, images) = expand_prompt_file_args("@a.txt @b.txt explain both", &dir.0)
        .expect("expand multiple file references");
    assert_eq!(
        expanded,
        format!(
            "<file name=\"{}\">\nAAA\n</file>\n<file name=\"{}\">\nBBB\n</file>\nexplain both",
            first.display(),
            second.display()
        )
    );
    assert!(images.is_empty());
}

#[test]
fn expand_prompt_file_args_handles_quoted_and_escaped_paths() {
    let dir = TempDir::new("at-file-escape");
    let path = dir.0.join("my notes.txt");
    std::fs::write(&path, "SPACED").expect("write spaced path");

    // Quotes and a backslash-escaped space both group a path with whitespace.
    for prompt in ["@\"my notes.txt\" summarize", "@my\\ notes.txt summarize"] {
        let (expanded, images) =
            expand_prompt_file_args(prompt, &dir.0).expect("expand quoted path");
        assert_eq!(
            expanded,
            format!(
                "<file name=\"{}\">\nSPACED\n</file>\nsummarize",
                path.display()
            ),
            "prompt: {prompt}"
        );
        assert!(images.is_empty());
    }

    // `\@` keeps a leading at-sign literal instead of reading a file.
    let (literal, images) =
        expand_prompt_file_args("mail \\@notes.txt", &dir.0).expect("escaped at-sign");
    assert_eq!(literal, "mail @notes.txt");
    assert!(images.is_empty());
}

#[test]
fn expand_prompt_file_args_missing_file_is_error() {
    let dir = TempDir::new("at-file-missing");
    let error = expand_prompt_file_args("read @missing.txt", &dir.0)
        .expect_err("missing file is a hard error, same as the argv path");
    let message = error.to_string();
    assert!(message.contains("File not found:"), "got: {message}");
    assert!(message.contains("missing.txt"), "got: {message}");
}

#[test]
fn expand_prompt_file_args_leaves_ordinary_at_text_alone() {
    let prompt =
        "contact user@example.com or ops@example.org about (@home), a@b, @pi and version @2.0";
    let (expanded, images) =
        expand_prompt_file_args(prompt, Path::new(".")).expect("plain text stays plain");
    assert_eq!(expanded, prompt);
    assert!(images.is_empty());

    // A lone `@` in prose is punctuation, not an empty file reference.
    let prompt = "Use @ here to mention someone";
    let (expanded, images) =
        expand_prompt_file_args(prompt, Path::new(".")).expect("lone at-sign stays text");
    assert_eq!(expanded, prompt);
    assert!(images.is_empty());
}

#[test]
fn expand_prompt_file_args_rejects_files_over_the_cap() {
    let dir = TempDir::new("at-file-cap");
    let big = dir.0.join("big.txt");
    let file = std::fs::File::create(&big).expect("create big");
    file.set_len(pir::coding_agent::context::MAX_PROMPT_FILE_BYTES + 1)
        .expect("sparse big file");
    drop(file);

    let error = expand_prompt_file_args("@big.txt", &dir.0)
        .expect_err("oversized @file must be refused before reading");
    let message = error.to_string();
    assert!(message.contains("File too large:"), "{message}");
    assert!(message.contains("big.txt"), "{message}");
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Extension command dispatch (commandContextActions surface)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn extension_command_dispatch_consumes_registered_command() {
    let dir = TempDir::new("command");
    let runtime = load_runtime_with_command(
        &dir,
        r#"pi.registerCommand("greet", { handler: async () => {} });"#,
    )
    .await;
    // A registered command consumes the turn ("handled", upstream prompt()
    // semantics) and the dispatch resolves ok. The session storage is empty
    // (no context actions are requested), which the dispatch tolerates.
    let session: pir::coding_agent::print::SharedSession =
        std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let session_dir = dir.0.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    assert!(try_extension_command(&runtime, "/greet world", &session, &session_dir, None).await);
    // "/" alone and unknown commands fall through to the model.
    assert!(!try_extension_command(&runtime, "/", &session, &session_dir, None).await);
    assert!(
        !try_extension_command(&runtime, "/unknown-command", &session, &session_dir, None).await
    );
    assert!(!try_extension_command(&runtime, "plain prompt", &session, &session_dir, None).await);
}

#[tokio::test]
async fn extension_command_handler_error_is_reported_not_swallowed() {
    let dir = TempDir::new("command-error");
    let runtime = load_runtime_with_command(
        &dir,
        r#"pi.registerCommand("boom", { handler: async () => { throw new Error("kaboom"); } });"#,
    )
    .await;
    // The handler throws; the turn is still consumed (upstream marks the
    // command handled and emits the error) — the dispatch surfaces the error
    // in the outcome, and try_extension_command keeps returning true.
    let session: pir::coding_agent::print::SharedSession =
        std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let session_dir = dir.0.join("sessions");
    assert!(try_extension_command(&runtime, "/boom", &session, &session_dir, None).await);
}

#[tokio::test]
async fn extension_command_without_extensions_is_pass_through() {
    // No extension file: every prompt falls through to the model.
    let dir = TempDir::new("no-ext");
    let runtime = ExtensionHandle::start(ExtensionConfig {
        cwd: dir.0.clone(),
        mode: "print".to_string(),
        ..ExtensionConfig::default()
    })
    .expect("extension runtime");
    runtime.load(&[]).await.expect("load nothing");
    let session: pir::coding_agent::print::SharedSession =
        std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let session_dir = dir.0.join("sessions");
    assert!(!try_extension_command(&runtime, "/reload", &session, &session_dir, None).await);
    assert!(!try_extension_command(&runtime, "/anything", &session, &session_dir, None).await);
}

// ---------------------------------------------------------------------------
// Plugin-host routes: `before_provider_request` + the session-context push
// ---------------------------------------------------------------------------
//
// Print drives `agent_loop` itself, so its per-request hooks are built by
// `print_transport_hooks` from the SAME unified plugin host the session's
// streamFn seam uses (`PluginHost::emit`): the Rust builtins (`tool-repair`'s
// Phase 0 anchor sanitizer) and the JS adapter over the runtime handle the
// host owns dispatch in ONE ordered walk. These tests pin the sanitization
// through that route, the exactly-once JS dispatch (a hand-rolled
// `runtime.emit` on top would double-count), and the context push the native
// gate reads.

/// A `tool-repair` builtin instance (the construction the tool-repair suite
/// uses).
fn tool_repair_builtin() -> Arc<dyn AgentPlugin> {
    instantiate_builtin("tool-repair")
        .expect("builtin:tool-repair must be registered (src/plugins/builtin.rs:114)")
}

/// The OpenAI-family tool slot pir's `convert_tool` emits, carrying one
/// anchored string schema (`^foo$` — an `anchorBleedModels` repair target).
fn anchored_body() -> serde_json::Value {
    serde_json::json!({
        "model": "gated-model",
        "tools": [{
            "type": "function",
            "function": {
                "name": "read",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string", "pattern": "^foo$"}},
                    "required": ["path"],
                },
            },
        }],
    })
}

/// The `pattern` value of [`anchored_body`]'s one tool schema.
fn tool_pattern(body: &serde_json::Value) -> &serde_json::Value {
    &body["tools"][0]["function"]["parameters"]["properties"]["path"]["pattern"]
}

/// The model snapshot the print run pushes (`print_model_snapshot`'s shape:
/// the serialized `Model` object).
fn model_snapshot(id: &str) -> SessionContextSnapshot {
    SessionContextSnapshot {
        model: serde_json::json!({ "id": id, "provider": "test" }),
        project_trusted: true,
        ..SessionContextSnapshot::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn print_transport_hooks_route_the_native_before_provider_request_face() {
    // A host with the tool-repair builtin and NO JS runtime (the
    // plugin-only shape): the builtin's declared interest is what installs
    // the print request hook.
    let host = Arc::new(PluginHost::build(None, vec![tool_repair_builtin()]));
    let hooks = print_transport_hooks(Some(&host), None);
    assert!(
        hooks.before_provider_request.is_some(),
        "the native interest must install the print request hook"
    );
    assert!(
        hooks.after_provider_response.is_none(),
        "tool-repair registers no response observer"
    );

    // No pushed model: the gate is closed and the body round-trips untouched.
    let body = anchored_body();
    let returned = hooks.before_provider_request.as_ref().unwrap()(body.clone()).await;
    assert_eq!(returned, body, "no pushed model: no repair");

    // Gated model (the `anchorBleedModels` set): the sanitized body is the
    // merged result the transport substitutes.
    host.update_session_context(model_snapshot("glm-4.6"));
    let returned = hooks.before_provider_request.as_ref().unwrap()(body.clone()).await;
    assert_eq!(tool_pattern(&returned), &serde_json::json!("foo"));
    // Everything but the pattern survives.
    assert_eq!(
        returned["tools"][0]["function"]["name"],
        serde_json::json!("read")
    );

    // A non-gated model turns the face back off (byte-identical round-trip).
    host.update_session_context(model_snapshot("gpt-4.1"));
    let returned = hooks.before_provider_request.as_ref().unwrap()(body.clone()).await;
    assert_eq!(returned, body);

    // No host at all: the JS-only fallback seam stays unset without a
    // runtime/handlers (the pre-existing behavior).
    let fallback = print_transport_hooks(None, None);
    assert!(fallback.before_provider_request.is_none());
    assert!(fallback.after_provider_response.is_none());
}

/// The print-widen fast path: with `tool-repair` as the ONLY interested
/// handler and a model outside `anchorBleedModels`, the payload hook is not
/// installed at all, so the OpenAI adapter keeps its streamed body path
/// instead of materializing the request transcript as a `serde_json::Value`.
/// A gated model keeps the hook (and its sanitizing behavior) exactly as
/// before; the no-model entry point keeps the historical coarse gate.
#[tokio::test(flavor = "current_thread")]
async fn print_transport_hooks_skip_the_payload_hook_only_when_tool_repair_is_inert() {
    let host = Arc::new(PluginHost::build(None, vec![tool_repair_builtin()]));

    // Non-gated model (the default print run): no payload hook.
    let mut model = test_model();
    model.id = "gpt-4.1".to_owned();
    host.update_session_context(model_snapshot(&model.id));
    let inert = print_transport_hooks_with_model(Some(&host), None, Some(&model));
    assert!(
        inert.before_provider_request.is_none(),
        "an inert tool-repair must not force the value-body path"
    );

    // Gated model: the hook exists and still sanitizes through the host.
    let mut gated = test_model();
    gated.id = "glm-4.6".to_owned();
    host.update_session_context(model_snapshot(&gated.id));
    let active = print_transport_hooks_with_model(Some(&host), None, Some(&gated));
    let before = active
        .before_provider_request
        .as_ref()
        .expect("a gated model keeps the native request hook");
    let returned = before(anchored_body()).await;
    assert_eq!(tool_pattern(&returned), &serde_json::json!("foo"));

    // No model known: the historical coarse interest gate is unchanged.
    let unknown = print_transport_hooks_with_model(Some(&host), None, None);
    assert!(
        unknown.before_provider_request.is_some(),
        "unknown model must keep the pre-gate behavior"
    );
}

/// A JS extension whose `before_provider_request` handler counts its
/// dispatches and returns a replacement; the response observer records the
/// status.
const JS_HOOK_EXTENSION: &str = r#"
  globalThis.__bprCount = 0;
  globalThis.__respStatus = null;
  pi.on("before_provider_request", (event) => {
    globalThis.__bprCount += 1;
    return { ...event.payload, jsSeen: true };
  });
  pi.on("after_provider_response", (event) => {
    globalThis.__respStatus = event.status;
  });
"#;

#[tokio::test(flavor = "current_thread")]
async fn print_transport_hooks_merge_native_and_js_exactly_once() {
    let dir = TempDir::new("host-route");
    let runtime = load_runtime_with_command(&dir, JS_HOOK_EXTENSION).await;
    // The production print assembly: `order_extension_paths` inserts every
    // default `builtin:<name>` ahead of the default file paths, so the
    // tool-repair builtin and the JS adapter share ONE ordered dispatch list.
    runtime.set_path_plan(vec![
        PathBuf::from("builtin:tool-repair"),
        dir.0.join("ext.ts"),
    ]);
    let host = print_plugin_host(Some(&runtime)).expect("the runtime builds the print host");
    // The print run's session-context push: the native gate reads this id.
    host.update_session_context(model_snapshot("glm-4.6"));
    let hooks = print_transport_hooks(Some(&host), Some(&runtime));

    let before = hooks
        .before_provider_request
        .as_ref()
        .expect("native interest and the JS handler both install the hook");
    let returned = before(anchored_body()).await;
    // The Rust builtin sanitized in place BEFORE the JS handler ran: the
    // handler's spread saw the sanitized payload, and its result is the
    // merged replacement the transport uses.
    assert_eq!(tool_pattern(&returned), &serde_json::json!("foo"));
    assert_eq!(returned["jsSeen"], serde_json::json!(true));
    // Exactly ONE JS dispatch per emitted request: the host's adapter owns
    // the runtime handle, so a hand-rolled second `runtime.emit` on top would
    // count two here.
    let count = runtime
        .eval_json("JSON.stringify(globalThis.__bprCount)")
        .await
        .expect("probe the JS dispatch counter");
    assert_eq!(count, serde_json::json!(1));

    // The response observer rides the same host route.
    let after = hooks
        .after_provider_response
        .as_ref()
        .expect("the JS observer installs the hook");
    after(
        418,
        std::collections::BTreeMap::from([("x-hdr".to_string(), "y".to_string())]),
    )
    .await;
    let status = runtime
        .eval_json("JSON.stringify(globalThis.__respStatus)")
        .await
        .expect("probe the recorded status");
    assert_eq!(status, serde_json::json!(418));

    // A NON-gated model must not suppress the hook while a live JS handler
    // exists: the JS face cannot be introspected for model gating, so the
    // host keeps the value path (conservative).
    host.update_session_context(model_snapshot("gpt-4.1"));
    let mut non_gated = test_model();
    non_gated.id = "gpt-4.1".to_owned();
    let js_live = print_transport_hooks_with_model(Some(&host), Some(&runtime), Some(&non_gated));
    assert!(
        js_live.before_provider_request.is_some(),
        "a live JS handler must keep the payload hook for every model"
    );

    // Without a host the fallback still dispatches the JS side (the
    // host-less seam stays intact).
    let fallback = print_transport_hooks(None, Some(&runtime));
    assert!(fallback.before_provider_request.is_some());
}

// ---------------------------------------------------------------------------
// The `message_end_repair` loop seam
// ---------------------------------------------------------------------------

/// The print host's turn cap: `print_loop_deps` starts at the shared
/// non-interactive default (1000, not the old 100), and `run_print`'s
/// `print_apply_max_turns` seam installs `Config::max_turns` (the
/// `PIR_MAX_TURNS`-aware process value) for every prompt run.
#[test]
fn print_turn_cap_defaults_to_1000_and_follows_the_process_config() {
    let mut deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    assert_eq!(
        deps.max_turns,
        pir::config::defaults::DEFAULT_AGENT_MAX_TURNS,
        "a bare print deps builder carries the non-interactive default"
    );
    assert_eq!(deps.max_turns, 1_000);

    let config = pir::config::Config {
        max_turns: 2_500,
        ..pir::config::Config::default()
    };
    print_apply_max_turns(&mut deps, &config);
    assert_eq!(
        deps.max_turns, 2_500,
        "the process config's value is what a print prompt run uses"
    );
}

/// `print_loop_deps` is the deps builder `run_print` fills; the `tool-repair`
/// builtin's message_end hook rides `LoopDeps::message_end_repair` on the
/// returned deps (print.rs assigns it right after the call). This pins that
/// loop seam for the print path: a hook installed there runs after
/// finalization and its returned message wins over the streamed one.
#[tokio::test(flavor = "current_thread")]
async fn print_loop_deps_carry_the_message_end_repair_seam() {
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let repair: MessageEndRepairFn = Arc::new({
        let seen = Arc::clone(&seen);
        move |context: MessageEndRepairContext| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(context.model.as_ref().map(|model| model.id.clone()));
                let mut message = context.message;
                message.content = vec![ContentBlock::Text(TextContent {
                    text: "repaired".to_owned(),
                    text_signature: None,
                })];
                Some(message)
            })
        }
    });

    let mut deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        // This pin is about the repair seam, not reasoning: `off` keeps the
        // scripted run's request shape un-reasoned like before the level arg.
        ThinkingLevel::Off,
    );
    deps.stream = Box::new(|_request: pir::agent::agent_loop::ProviderRequest| {
        Box::pin(async move {
            AssistantMessage {
                api: "fake".into(),
                provider: "fake".into(),
                model: "fake-model".into(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "streamed".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                usage: Usage::default(),
                ..AssistantMessage::default()
            }
        })
    });
    deps.message_end_repair = Some(repair);

    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;
    assert_eq!(result.turns, 1);
    let text = result
        .terminal
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        text, "repaired",
        "the deps repair hook must replace the streamed message"
    );
    assert_eq!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_slice(),
        [None],
        "the model-less run hands the repair `None` (the strip gates stay off)"
    );
}

// ---------------------------------------------------------------------------
// `background: true` in the print host
// ---------------------------------------------------------------------------
//
// Upstream `pi` has NO background tool-call concept at all (grep: no
// `background` argument, no `BackgroundTool`/`waitForBackground` symbol), so
// there is no upstream behavior to mirror for the one-shot host; its closest
// relative — print-mode.ts's signal path — kills tracked detached shell
// children instead of waiting for them. The print host therefore reuses
// pir's OWN established semantics (`agent_session/background.rs`, pinned
// end-to-end by `tests/suites/background_tool_calls.rs`) and adds the one
// print-only decision, the exit settle:
//
// - `PrintBackground` installs the SAME registry + sink + delivery the
//   session builds: a `background: true` call is detached by preflight's
//   stamp, the batch answers with the scheduler's placeholder, and the real
//   completion lands as a `backgroundToolResult` transcript entry (when the
//   run is persisted), a `SessionEvent::BackgroundToolEnd` + `json` frame,
//   and — while a prompt run is live — a follow-up injection that reaches the
//   running model's next turn boundary;
// - after the last prompt the host waits `DEFAULT_BACKGROUND_EXIT_WAIT` for
//   the calls that outlived it — completion-driven: the wait returns as soon
//   as the last call settles, so the process never leaves a result behind —
//   then ABORTS what is still running: stderr always reports it, `--mode
//   json` emits the abort as a same-shaped `background_tool_end` frame, and
//   text mode exits 1 (a lost result is never silent, and a hung call can
//   never hang the process);
// - a completion whose CALL settled but whose DELIVERY outlived both the
//   budget and the abort grace has nothing left to abort: it is reported
//   through `BackgroundExit::undelivered` (stderr in both modes, text mode
//   exit 1), so even that disposition has no silent arm;
// - the declared tool set now offers the `background` argument
//   (`print_tool_definitions` uses the shared session builder), so a
//   print-mode model can actually ask for the background.

/// A probe tool that records the order of its lifecycle events around a
/// bounded delay (or a release gate), and observes its own abort signal the
/// way a real long-running tool does. The schema is strict
/// (`additionalProperties: false`) and does NOT declare `background`: if the
/// scheduler ever stopped stripping the shared argument, the call would fail
/// validation instead of running, so the recorded-args pin fails loudly.
struct BackgroundProbe {
    order: Arc<Mutex<Vec<&'static str>>>,
    received: Arc<Mutex<Vec<serde_json::Value>>>,
    delay: Duration,
    /// When set, the call parks on this gate instead of sleeping (the exit
    /// settle's "still running" state, released by the test or the abort).
    release: Option<Arc<tokio::sync::Notify>>,
    output: &'static str,
    /// When set, the call completes NORMALLY (not aborted) with a failed
    /// result: the delivery's `isError` branch, which the abort frame must
    /// stay distinguishable from.
    error: bool,
}

impl BackgroundProbe {
    fn new(delay: Duration, output: &'static str) -> Self {
        Self {
            order: Arc::new(Mutex::new(Vec::new())),
            received: Arc::new(Mutex::new(Vec::new())),
            delay,
            release: None,
            output,
            error: false,
        }
    }

    /// A call that never finishes on its own: it parks until explicitly
    /// released or aborted.
    fn held(output: &'static str) -> Self {
        Self {
            order: Arc::new(Mutex::new(Vec::new())),
            received: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::from_secs(0),
            release: Some(Arc::new(tokio::sync::Notify::new())),
            output,
            error: false,
        }
    }

    /// A call that settles by itself with a FAILED result (the delivery's
    /// `isError: true` path, as opposed to the exit-time abort frame).
    fn failing(output: &'static str) -> Self {
        Self {
            order: Arc::new(Mutex::new(Vec::new())),
            received: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::from_millis(50),
            release: None,
            output,
            error: true,
        }
    }

    fn order(&self) -> Arc<Mutex<Vec<&'static str>>> {
        Arc::clone(&self.order)
    }

    fn received(&self) -> Arc<Mutex<Vec<serde_json::Value>>> {
        Arc::clone(&self.received)
    }

    fn release(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(
            self.release
                .as_ref()
                .expect("only a held probe has a release gate"),
        )
    }
}

impl AgentTool for BackgroundProbe {
    fn name(&self) -> &'static str {
        "background-probe"
    }

    fn description(&self) -> &'static str {
        "records entry/exit order around a bounded delay or a release gate"
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": { "value": { "type": "integer" } },
            "additionalProperties": false
        }))
    }

    fn run(&self, args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let order = Arc::clone(&self.order);
        let received = Arc::clone(&self.received);
        let args = args.clone();
        let delay = self.delay;
        let release = self.release.clone();
        let output = self.output;
        let error = self.error;
        // The detached call's OWN abort signal (the scheduler installs it on
        // the call's context, `build_detached_call`); a foreground call has
        // none and simply waits for the gate.
        let signal = ctx.signal.clone();
        Box::pin(async move {
            received
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(args);
            order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("call-start");
            let waiting = async move {
                match release {
                    Some(release) => release.notified().await,
                    None => tokio::time::sleep(delay).await,
                }
            };
            tokio::select! {
                _ = waiting => {}
                _ = async {
                    match signal.as_ref() {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    order
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("call-aborted");
                    return ToolResult::error("Command aborted");
                }
            }
            order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("call-end");
            if error {
                ToolResult::error(output)
            } else {
                ToolResult::ok(output)
            }
        })
    }
}

/// The print host's background host + the loop deps `run_print` fills for one
/// prompt run: the scripted stream in the `LoopDeps::stream` seam, and the
/// REAL scheduler detach sink + follow-up channel installed through
/// [`PrintBackground::install`] — exactly the production wiring.
///
/// `gate` is the determinism seam of the live-injection pin: when set, the
/// first post-tool request waits until the in-flight background call has
/// STARTED (`call-start` recorded) and the host's registry reports it,
/// records `request-1-in-flight`, releases the probe, waits for the host to
/// drain (delivery complete: event + persistence + follow-up enqueue), and
/// only then returns its terminal message. The frame is therefore queued
/// before the turn's follow-up poll, and the loop must run one more turn
/// carrying it.
fn scripted_background_stream(
    order: Arc<Mutex<Vec<&'static str>>>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    gate: Option<(Arc<PrintBackground>, Arc<tokio::sync::Notify>)>,
) -> StreamFn {
    Box::new(move |request: ProviderRequest| {
        let order = Arc::clone(&order);
        let requests = Arc::clone(&requests);
        let gate = gate.clone();
        Box::pin(async move {
            let index = {
                let mut captured = requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                captured.push(request.context.messages.clone());
                captured.len() - 1
            };
            if index == 0 {
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::ToolCall(ToolCall {
                        id: "call-bg".into(),
                        name: "background-probe".into(),
                        arguments: BTreeMap::from([
                            ("value".into(), serde_json::json!(7)),
                            ("background".into(), serde_json::json!(true)),
                        ]),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                    })],
                    stop_reason: StopReason::ToolUse,
                    timestamp: 1,
                    ..AssistantMessage::default()
                }
            } else {
                if index == 1 {
                    if let Some((background, release)) = gate.as_ref() {
                        let deadline = std::time::Instant::now() + Duration::from_secs(20);
                        loop {
                            let started = order
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .contains(&"call-start");
                            if background.call_count() == 1 && started {
                                break;
                            }
                            assert!(
                                std::time::Instant::now() < deadline,
                                "the background call never reached the in-flight state: count={} order={:?}",
                                background.call_count(),
                                order.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                            );
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        order
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push("request-1-in-flight");
                        // `notify_one` stores a permit when the probe has not
                        // registered its waiter yet (the `call-start` marker
                        // is pushed just before it polls), so the release can
                        // never be lost between the marker and the wait.
                        release.notify_one();
                        assert!(
                            background.wait_for_idle(Duration::from_secs(20)).await,
                            "the released background call never delivered"
                        );
                    }
                }
                order
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(if index == 1 { "request-1" } else { "request-2" });
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "print done".into(),
                        text_signature: None,
                    })],
                    stop_reason: StopReason::Stop,
                    timestamp: 1,
                    ..AssistantMessage::default()
                }
            }
        })
    })
}

/// Build the print host's deps for the one probe tool, with `background`
/// installed (sink + follow-up channel) and the scripted stream in the
/// `LoopDeps::stream` seam. `gate` arms the live-injection determinism seam.
fn print_background_deps(
    probe: Arc<BackgroundProbe>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    background: Arc<PrintBackground>,
    gate: Option<Arc<tokio::sync::Notify>>,
) -> LoopDeps {
    let order = probe.order();
    let mut registry = ToolRegistry::new();
    registry.register(probe);
    let mut deps = print_loop_deps(
        Arc::new(registry),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    // The production installation (`run_print` does exactly this per prompt).
    background.install(&mut deps);
    deps.stream = scripted_background_stream(
        order,
        requests,
        gate.map(|release| (Arc::clone(&background), release)),
    );
    deps
}

/// A store-backed print session (the `SharedSession` shape `run_print`
/// builds), in memory: no temp JSONL files, same `append_custom_message_entry`
/// surface.
fn in_memory_print_session(label: &str) -> SharedSession {
    let cwd = std::env::temp_dir().join(format!("pir-print-bg-{label}-{}", std::process::id()));
    let manager =
        SessionManager::in_memory(&cwd.to_string_lossy(), None).expect("in-memory session");
    Arc::new(tokio::sync::Mutex::new(Some(manager)))
}

/// The `backgroundToolResult` entries the host persisted, in entry order.
async fn stored_background_results(session: &SharedSession) -> Vec<CustomMessageEntry> {
    let guard = session.lock().await;
    let Some(manager) = guard.as_ref() else {
        return Vec::new();
    };
    manager
        .entries()
        .into_iter()
        .filter_map(|entry| match entry {
            FileEntry::CustomMessage(entry) if entry.custom_type == "backgroundToolResult" => {
                Some(entry)
            }
            _ => None,
        })
        .collect()
}

/// Run one prompt against the given probe/host and settle the host afterwards
/// (the `run_print` sequence: begin_run → loop → end_run → settle).
async fn run_print_background_prompt(
    probe: Arc<BackgroundProbe>,
    background: Arc<PrintBackground>,
    gate: Option<Arc<tokio::sync::Notify>>,
) -> (
    pir::agent::agent_loop::LoopResult,
    Arc<Mutex<Vec<Vec<Message>>>>,
) {
    let requests: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let deps = print_background_deps(probe, Arc::clone(&requests), Arc::clone(&background), gate);
    background.begin_run();
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        run_with_options(deps, Context::default(), None, LoopOptions::default()),
    )
    .await
    .expect("the print run must settle inside the bounded wait");
    background.end_run();
    (result, requests)
}

/// Case 1 — the full live path on every delivery surface. The model asks for
/// the background on a HELD call and keeps turning: the batch answers with the
/// scheduler's placeholder immediately, the loop reaches its next provider
/// request while the call is still in flight, and the host's registry owns it.
/// The gate then releases the call and waits for the host to drain, so the
/// completion's follow-up frame is queued before the terminal turn's
/// follow-up poll: the loop runs one more turn carrying it — the print-mode
/// counterpart of the session's
/// `nested_background_via_the_real_session_sink_persists_and_reports`.
///
/// Pins: the placeholder is the only provider tool_result (the real result
/// never arrives as one), the frame reaches the live model, and the host's
/// `background_tool_end` event, text frame and `backgroundToolResult`
/// transcript entry all carry the real output; the exit settle drains clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::await_holding_lock)] // the recorded-request guard is dropped before every await
async fn print_background_call_is_detached_and_delivered_on_every_surface() {
    let probe = Arc::new(BackgroundProbe::held("probe-output"));
    let order = probe.order();
    let received = probe.received();
    let release = probe.release();
    let session = in_memory_print_session("detached");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), Some(release))
            .await;

    // Tool-call turn, the gated final turn, then the follow-up turn the
    // injected completion forced.
    assert_eq!(
        result.turns, 3,
        "tool call, final turn, injected-frame turn"
    );
    assert_eq!(result.terminal.stop_reason, StopReason::Stop);
    assert!(result
        .terminal
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(text) if text.text == "print done")));

    // Detachment ordering: the loop built request 1 WHILE the call ran (the
    // gate only releases it after `request-1-in-flight`), and the call ended
    // only after that release.
    let order = order
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        order.as_slice(),
        [
            "call-start",
            "request-1-in-flight",
            "call-end",
            "request-1",
            "request-2"
        ],
        "the loop must not await the detached call"
    );

    // The tool never saw the scheduler-owned argument (its strict schema
    // would have rejected the call if the key were still present).
    let received = received
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(received.len(), 1, "the probe must run exactly once");
    assert!(
        received[0].get("background").is_none(),
        "the argument must be stripped: {}",
        received[0]
    );
    drop(received);

    // The batch answered with the scheduler's placeholder, exactly once: the
    // real result never comes back as a provider tool_result (the pairing
    // contract), and the placeholder carries the scheduler's details marker.
    assert_eq!(result.tool_results.len(), 1);
    let placeholder = &result.tool_results[0];
    assert_eq!(placeholder.tool_call_id, "call-bg");
    assert_eq!(placeholder.tool_name, "background-probe");
    assert!(
        placeholder
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text(text)
                if text.text.contains("is running in the background (callId: call-bg)"))),
        "the placeholder must be the batch's answer: {:?}",
        placeholder.content
    );
    assert_eq!(
        placeholder
            .details
            .as_ref()
            .and_then(|details| details.get("background")),
        Some(&serde_json::Value::Bool(true)),
        "the placeholder details must mark the detach"
    );
    assert_eq!(
        result
            .new_messages
            .iter()
            .filter(|message| matches!(message, Message::ToolResult(_)))
            .count(),
        1,
        "exactly one provider tool_result (the placeholder): {:?}",
        result.new_messages
    );

    // The live model-facing delivery: request 1 was built before the call
    // settled (placeholder only — no completion frame), and the injected
    // follow-up frame reached the loop's NEXT request.
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        requests.len(),
        3,
        "tool-call turn, gated final turn, follow-up turn"
    );
    let second = serde_json::to_string(&requests[1]).expect("serialize request 1");
    assert!(
        second.contains("is running in the background"),
        "request 1 must carry the placeholder: {second}"
    );
    assert!(
        !second.contains("background-tool-result"),
        "the completion had not settled when request 1 was built: {second}"
    );
    let third = serde_json::to_string(&requests[2]).expect("serialize request 2");
    assert!(
        third.contains("background-tool-result") && third.contains("probe-output"),
        "request 2 must carry the injected completion frame: {third}"
    );
    drop(requests);

    // The host's event record: one `background_tool_end` in the RPC wire
    // shape (the same mapping `--mode json` streams).
    let reports = background.reports();
    assert_eq!(reports.len(), 1, "reports: {reports:?}");
    let json = pir::agent_session::session_event_to_json(&reports[0]);
    assert_eq!(json["type"], "background_tool_end");
    assert_eq!(json["callId"], "call-bg");
    assert_eq!(json["toolName"], "background-probe");
    assert_eq!(json["isError"], serde_json::Value::Bool(false));
    assert_eq!(json["output"], "probe-output");
    assert!(json["durationMs"].is_u64(), "json: {json}");

    // The text surface: the final answer first, then the completion frame
    // verbatim (`text_with_background_reports`, what `run_print` returns).
    let stdout_payload = text_with_background_reports("print done", &reports);
    assert!(
        stdout_payload.starts_with(
            "print done\n\n<background-tool-result tool=\"background-probe\" callId=\"call-bg\" status=\"ok\""
        ),
        "{stdout_payload}"
    );
    assert!(
        stdout_payload.contains("\nprobe-output\n</background-tool-result>"),
        "{stdout_payload}"
    );

    // The transcript entry: the framed `backgroundToolResult` custom message,
    // details in the upstream shape, written by the real delivery.
    let stored = stored_background_results(&session).await;
    assert_eq!(stored.len(), 1, "stored: {stored:?}");
    let entry = &stored[0];
    assert!(!entry.display, "display:false like the session's entry");
    let frame = entry.content.as_str().expect("the frame is a string");
    assert!(
        frame.contains("call-bg") && frame.contains("probe-output"),
        "{frame}"
    );
    let details = entry.details.as_ref().expect("entry details");
    assert_eq!(details["callId"], "call-bg");
    assert_eq!(details["toolName"], "background-probe");
    assert_eq!(details["status"], "ok");
    assert_eq!(details["details"], serde_json::json!({}));

    // The exit settle: nothing left in flight, no abort, exit 0.
    let exit = background.settle(Duration::from_secs(2)).await;
    assert!(!exit.timed_out, "the host must have drained: {exit:?}");
    assert!(exit.aborted.is_empty());
    assert_eq!(exit.exit_code(), 0);
    assert_eq!(background.call_count(), 0);
}

/// Case 2 — a call still running when the last prompt settles: the exit
/// semantics. Upstream defines nothing here (no background calls exist), so
/// the print host's conservative rule applies: bounded wait → abort → explicit
/// diagnostics. The probe parks (its own abort signal observed through
/// `ToolContext::signal`), the settle's bounded wait expires, the host aborts
/// it, and the abort reaches the call inside the grace before `settle`
/// returns.
///
/// Pins: the wait is actually bounded (not an early return), the disposition
/// is `timed_out` with the call's identity and text-mode exit code 1, the
/// aborted call delivers NOTHING (the session/RPC abort parity), and the
/// abort is reported through the same-shaped `background_tool_end` frame and
/// the stderr line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_background_call_still_running_at_exit_is_bounded_waited_then_aborted() {
    let probe = Arc::new(BackgroundProbe::new(
        Duration::from_secs(60),
        "never-delivered",
    ));
    let order = probe.order();
    let session = in_memory_print_session("timeout");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, _requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), None).await;

    // The loop reached its final message while the 60s call was still in
    // flight: the detach is real, and the host owns the call at exit.
    assert_eq!(result.turns, 2, "tool-call turn then the final turn");
    assert_eq!(
        background.call_count(),
        1,
        "the unreleased call must still be in flight at exit"
    );

    let budget = Duration::from_millis(150);
    let started = std::time::Instant::now();
    let exit = background.settle(budget).await;
    assert!(
        started.elapsed() >= budget,
        "the settle must wait the FULL bounded budget before aborting (waited {:?})",
        started.elapsed()
    );
    assert!(exit.timed_out, "the call was still running: {exit:?}");
    assert_eq!(
        exit.exit_code(),
        1,
        "text mode exits nonzero on a lost result"
    );
    assert_eq!(exit.aborted.len(), 1, "aborted: {:?}", exit.aborted);
    let aborted = &exit.aborted[0];
    assert_eq!(aborted.call_id, "call-bg");
    assert_eq!(aborted.tool_name, "background-probe");
    assert!(aborted.parent_call_id.is_none(), "a model-issued call");

    // The abort reached the call inside the grace window (`call-aborted` is
    // pushed by the probe's own cancellation branch), so the process does not
    // just drop a running task.
    let order = order
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        order.contains(&"call-aborted"),
        "the probe must observe its abort: {order:?}"
    );
    assert_eq!(background.call_count(), 0, "the registry drained");

    // Abort parity with the session/RPC surface: an aborted call delivers
    // NOTHING — no event, no text frame, no transcript entry.
    assert!(
        background.reports().is_empty(),
        "an aborted call must not be reported as a completion: {:?}",
        background.reports()
    );
    assert!(stored_background_results(&session).await.is_empty());
    assert!(
        !text_with_background_reports("print done", &background.reports())
            .contains("background-tool-result")
    );

    // The explicit diagnostics: the json abort frame keeps the completion
    // event's shape (`background_tool_end`) but marks the abort, and the
    // stderr line names the call and the reason.
    let reason = "still running 150 ms after the last prompt finished";
    let json = pir::agent_session::session_event_to_json(&background_abort_event(aborted, reason));
    assert_eq!(json["type"], "background_tool_end");
    assert_eq!(json["callId"], "call-bg");
    assert_eq!(json["toolName"], "background-probe");
    assert_eq!(json["isError"], serde_json::Value::Bool(true));
    assert_eq!(json["details"]["aborted"], serde_json::Value::Bool(true));
    assert_eq!(json["details"]["reason"], reason);
    assert!(
        json["output"]
            .as_str()
            .expect("abort output")
            .contains(reason),
        "{json}"
    );
    let line = background_abort_diagnostic(aborted, reason);
    assert!(
        line.contains("background-probe") && line.contains("call-bg") && line.contains(reason),
        "{line}"
    );
}

/// Case 3 — `--no-session`: the store-less print host. The transcript has no
/// place for the `backgroundToolResult` entry, so the completion's delivery is
/// the live follow-up injection plus the event/text surfaces. Same gated run
/// as case 1, over a `SharedSession` holding `None` (exactly what
/// `--no-session` builds).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::await_holding_lock)] // the recorded-request guard is dropped before every await
async fn print_background_without_session_delivers_live_and_on_stdout() {
    let probe = Arc::new(BackgroundProbe::held("no-session-output"));
    let release = probe.release();
    let session: SharedSession = Arc::new(tokio::sync::Mutex::new(None));
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), Some(release))
            .await;

    assert_eq!(result.turns, 3, "the injected frame forced one more turn");
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let third = serde_json::to_string(&requests[2]).expect("serialize request 2");
    assert!(
        third.contains("background-tool-result") && third.contains("no-session-output"),
        "a store-less host must still inject the completion into the live run: {third}"
    );
    drop(requests);

    let reports = background.reports();
    assert_eq!(reports.len(), 1, "reports: {reports:?}");
    let payload = text_with_background_reports("print done", &reports);
    assert!(
        payload.contains("no-session-output") && payload.contains("call-bg"),
        "the stdout payload is the store-less delivery surface: {payload}"
    );
    assert!(
        stored_background_results(&session).await.is_empty(),
        "an ephemeral run persists nothing"
    );
    let exit = background.settle(Duration::from_secs(2)).await;
    assert!(!exit.timed_out, "the host must have drained: {exit:?}");
    assert_eq!(exit.exit_code(), 0);
}

/// Case 4 — the POSITIVE half of the exit rule (the production `run_print`
/// sequence: the last prompt settles, then the host awaits
/// `background.settle(DEFAULT_BACKGROUND_EXIT_WAIT)`): the process must NOT
/// leave while a background call is in flight, and must leave as soon as the
/// call SETTLES — the wait is completion-driven, not a fixed sleep. Case 1
/// only ever settles an already-drained registry and case 2 only covers the
/// expiry-and-abort half, so neither pins this direction.
///
/// The held probe is still in flight when the prompt is over. The test starts
/// the exit settle, proves it is STILL WAITING after a delay (the process
/// would not have exited), then releases the call and proves the settle
/// returns promptly with the completion delivered in full — the "exit once
/// they settle" clause, plus the delivery surfaces reaching the late result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_background_exit_waits_while_in_flight_and_returns_on_settle() {
    let probe = Arc::new(BackgroundProbe::held("late-output"));
    let release = probe.release();
    let session = in_memory_print_session("exit-wait");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, _requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), None).await;

    // The prompt is over; the call is still in flight and the host owns it.
    assert_eq!(result.turns, 2, "tool-call turn then the final turn");
    // Order/pairing at the start of the lifecycle: the batch answered with
    // exactly one placeholder tool_result (the real result must never arrive
    // as a second one), and the completion EVENT has not happened yet.
    assert_eq!(result.tool_results.len(), 1, "the batch placeholder");
    assert_eq!(result.tool_results[0].tool_call_id, "call-bg");
    assert_eq!(
        background.call_count(),
        1,
        "the held call must still be in flight when the last prompt settles"
    );
    assert!(
        background.reports().is_empty(),
        "nothing may be delivered before the call settles"
    );

    // The exit settle (`run_print`'s last await) must not return while the
    // call is in flight: after a real delay it is still waiting.
    let settle = tokio::spawn({
        let background = Arc::clone(&background);
        async move { background.settle(Duration::from_secs(30)).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !settle.is_finished(),
        "the exit wait returned while a background call was in flight"
    );

    // Releasing the call must wake the wait immediately: the host exits as
    // soon as the call settles, delivering it in full.
    release.notify_one();
    let exit = tokio::time::timeout(Duration::from_secs(10), settle)
        .await
        .expect("the settle must return once the in-flight call settles")
        .expect("the settle task must not panic");
    assert!(
        !exit.timed_out,
        "the call settled inside the budget: {exit:?}"
    );
    assert!(exit.aborted.is_empty());
    assert_eq!(exit.exit_code(), 0);
    assert_eq!(background.call_count(), 0, "the registry drained");

    let reports = background.reports();
    assert_eq!(
        reports.len(),
        1,
        "the completion of a call that outlived the prompt is delivered: {reports:?}"
    );
    match &reports[0] {
        pir::agent_session::SessionEvent::BackgroundToolEnd {
            call_id, output, ..
        } => {
            assert_eq!(call_id, "call-bg");
            assert_eq!(output, "late-output");
        }
        other => panic!("expected a background_tool_end, got {other:?}"),
    }
    let stored = stored_background_results(&session).await;
    assert_eq!(
        stored.len(),
        1,
        "the late completion is persisted: {stored:?}"
    );
}

/// Case 5 — `PrintBackground::abort_in_flight` (the terminal-error teardown
/// `run_print` performs when a text-mode run ends with an error stop reason):
/// the headless `abort_all_background` twin of the print host. Every in-flight
/// call is aborted through its OWN signal, is reported back for the caller's
/// diagnostics, and delivers NOTHING — the same abort semantics as the session
/// and RPC surfaces (`background_tool_calls`, `rpc_commands`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_background_abort_in_flight_cancels_and_delivers_nothing() {
    let probe = Arc::new(BackgroundProbe::held("never-delivered"));
    let order = probe.order();
    let session = in_memory_print_session("abort-all");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, _requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), None).await;
    assert_eq!(result.turns, 2);
    assert_eq!(background.call_count(), 1, "the call must be in flight");

    // The teardown path: abort every in-flight call without waiting for a
    // completion (the run failed and its caller gets an error, not a payload).
    let aborted = background.abort_in_flight().await;
    assert_eq!(aborted.len(), 1, "aborted: {aborted:?}");
    assert_eq!(aborted[0].call_id, "call-bg");
    assert_eq!(aborted[0].tool_name, "background-probe");
    assert_eq!(background.call_count(), 0, "the registry drained");

    // The abort reached the call through its OWN signal (the probe observes
    // it), so nothing is left dangling for the process exit.
    let order = order
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        order.contains(&"call-aborted"),
        "the probe must observe the headless abort: {order:?}"
    );

    // Abort parity: an aborted call delivers nothing on any surface, and the
    // host is drained (a following settle cannot time out).
    assert!(
        background.reports().is_empty(),
        "an aborted call must not be reported: {:?}",
        background.reports()
    );
    assert!(stored_background_results(&session).await.is_empty());
    assert!(background.wait_for_idle(Duration::from_secs(2)).await);
    let exit = background.settle(Duration::from_secs(2)).await;
    assert!(
        !exit.timed_out,
        "the teardown already aborted everything: {exit:?}"
    );
}

/// Case 6 — a background call that completes NORMALLY with a FAILED result:
/// the delivery's `isError: true` path (distinct from the exit-time abort
/// frame, which also reports `isError: true` but marks `details.aborted`). A
/// headless consumer must be able to tell a failed call from an aborted one
/// from the event/frame/transcript alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_background_failure_is_delivered_as_an_error_completion() {
    let probe = Arc::new(BackgroundProbe::failing("boom"));
    let session = in_memory_print_session("failure");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, _requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), None).await;
    // Two turns, or three when the 50 ms failure won the race against the
    // loop's final follow-up poll (the frame is then injected into one more
    // turn). Both are correct run shapes; the delivery assertions below are
    // what this case pins.
    assert!(result.turns >= 2, "turns: {}", result.turns);

    // The call settles on its own inside the exit wait (no abort).
    let exit = background.settle(Duration::from_secs(10)).await;
    assert!(
        !exit.timed_out,
        "the failure settled inside the budget: {exit:?}"
    );
    assert!(exit.aborted.is_empty());

    // The event: `background_tool_end` with `isError: true`, the failed
    // output, and NO `aborted` marker (the abort frame's discriminator).
    let reports = background.reports();
    assert_eq!(reports.len(), 1, "reports: {reports:?}");
    let json = pir::agent_session::session_event_to_json(&reports[0]);
    assert_eq!(json["type"], "background_tool_end");
    assert_eq!(json["callId"], "call-bg");
    assert_eq!(json["toolName"], "background-probe");
    assert_eq!(json["isError"], serde_json::Value::Bool(true));
    assert_eq!(json["output"], "boom");
    assert!(
        json.get("details")
            .and_then(|details| details.get("aborted"))
            .is_none(),
        "a failed completion is not an abort: {json}"
    );

    // The text surface: the frame carries `status="error"`.
    let payload = text_with_background_reports("print done", &reports);
    assert!(
        payload.contains(
            "<background-tool-result tool=\"background-probe\" callId=\"call-bg\" status=\"error\""
        ),
        "{payload}"
    );
    assert!(
        payload.contains("\nboom\n</background-tool-result>"),
        "{payload}"
    );

    // The transcript entry stores the same error status.
    let stored = stored_background_results(&session).await;
    assert_eq!(stored.len(), 1, "stored: {stored:?}");
    let details = stored[0].details.as_ref().expect("entry details");
    assert_eq!(details["status"], "error");
    assert_eq!(details["callId"], "call-bg");
}

/// Case 7 — the last honesty check of the exit rule: a completion whose CALL
/// already settled but whose DELIVERY (the persistence leg into the shared
/// session) is still running when both the budget and the abort grace expire.
/// Nothing is left to abort, so the settle reports it through
/// `BackgroundExit::undelivered` (text mode exits 1; `run_print` warns on
/// stderr in both modes) instead of exiting silently with a half-written
/// result.
///
/// The test holds the shared session lock while the probe is released: the
/// delivery emits its event (already visible to a `--mode json` consumer,
/// since the event precedes persistence) and then parks on the lock — exactly
/// the stuck-delivery shape, without any timing guesswork.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_background_settle_reports_a_delivery_that_outlived_the_grace() {
    let probe = Arc::new(BackgroundProbe::held("stuck-output"));
    let release = probe.release();
    let session = in_memory_print_session("undelivered");
    let background = PrintBackground::new(Arc::clone(&session), None);
    let (result, _requests) =
        run_print_background_prompt(Arc::clone(&probe), Arc::clone(&background), None).await;
    assert_eq!(result.turns, 2, "tool-call turn then the final turn");
    assert_eq!(background.call_count(), 1);

    // Block the delivery's persistence leg, then settle the call: the entry
    // leaves the registry and the event fires, but the completion task parks
    // on the session lock before it can persist.
    let guard = session.lock().await;
    release.notify_one();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while background.call_count() != 0 || background.reports().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the released call's delivery never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let exit = background.settle(Duration::from_millis(150)).await;
    assert!(!exit.timed_out, "the call itself settled: {exit:?}");
    assert!(
        exit.aborted.is_empty(),
        "nothing was left to abort: {exit:?}"
    );
    assert_eq!(
        exit.undelivered, 1,
        "the still-running delivery must be reported, never exit silently: {exit:?}"
    );
    assert_eq!(
        exit.exit_code(),
        1,
        "text mode exits nonzero on a partial exit"
    );

    // Releasing the lock lets the delivery finish normally (nothing was
    // cancelled), so the transcript entry lands after the settle returned.
    drop(guard);
    assert!(
        background.wait_for_idle(Duration::from_secs(5)).await,
        "the delivery must finish once the lock is released"
    );
    assert_eq!(background.call_count(), 0);
    let stored = stored_background_results(&session).await;
    assert_eq!(stored.len(), 1, "the entry lands once persistence can run");
}

/// The provider-visible half of the feature: `run_print` declares its tools
/// through [`print_tool_definitions`], the shared session builder — so a
/// print-mode model actually learns the scheduler-owned `background` argument
/// (the argument the print scheduler then strips before validation), exactly
/// like the interactive session's declared set. The bare core builder the
/// print host used before this change declared no `background`, which is why
/// no production print run could ask for a background call even once the host
/// supported one.
#[test]
fn print_tool_schemas_do_not_inject_the_background_argument() {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(BackgroundProbe::new(
        Duration::from_millis(0),
        "schema-probe",
    )));
    let definitions = print_tool_definitions(&registry);
    assert_eq!(definitions.len(), 1);
    // Upstream pi's wire schema carries no scheduler-level `background`
    // argument: the declared schema is the tool's own properties.
    assert!(
        definitions[0].parameters["properties"]
            .get("background")
            .is_none(),
        "the print declared set must not inject the scheduler argument: {}",
        definitions[0].parameters
    );
    // The interactive declared set uses the same builder: identical schemas,
    // including the strict-sampling preference the shared builder sets.
    let declared: Vec<Arc<dyn AgentTool>> = registry.iter().cloned().collect();
    let session_definitions = pir::agent::tool_execution::declared_tool_definitions(
        &declared,
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(
        session_definitions[0].parameters, definitions[0].parameters,
        "print declares exactly the session's schema"
    );
    assert_eq!(
        session_definitions[0].constrained_sampling, definitions[0].constrained_sampling,
        "print declares exactly the session's sampling hint"
    );
    // The bare registry builder produces the same schema.
    let bare = pir::coding_agent::tools::tool_definitions(&registry);
    assert_eq!(
        bare[0].parameters, definitions[0].parameters,
        "the shared builder declares exactly the tool's own schema"
    );
}

// ---------------------------------------------------------------------------
// The resolved starting thinking level on the print request
// ---------------------------------------------------------------------------
//
// Upstream's non-interactive host resolves a fresh session's starting level in
// `createAgentSession` (sdk.ts:250-278): an explicit CLI/model level wins,
// then the per-model `modelThinkingLevels` override, then
// `settings.defaultThinkingLevel` (including `off`), then the shared
// `DEFAULT_THINKING_LEVEL`. The TUI host applies that same fallback through
// `initial_interactive_thinking` (settings verbatim → shared default).
// The print host resolved a level through `find_initial_model` but never put
// it on `LoopDeps`: the field stayed at its `off` default, and
// `registry_stream*` REPLACED the `reasoning` baked into the stream options
// with `off` whenever the two differed — so a thinking-capable model received
// no reasoning field at all. The pins below drive the production deps
// assembly (`print_loop_deps`) into the real registry stream path and assert
// what the provider receives.

/// The reported `ar/deepseek-v4.1-flash` shape: an `openai-completions`
/// reasoning model whose `thinkingLevelMap` nulls `minimal`/`medium`/`xhigh`
/// and names `low`/`high`/`max`.
fn thinking_level_map_model(provider: &str) -> Model {
    let mut model = test_model();
    model.id = "deepseek-v4.1-flash".into();
    model.name = "DeepSeek v4.1 Flash".into();
    model.api = "openai-completions".into();
    model.provider = provider.into();
    model.reasoning = true;
    model.thinking_level_map = Some(BTreeMap::from([
        ("minimal".to_owned(), None),
        ("low".to_owned(), Some("low".to_owned())),
        ("medium".to_owned(), None),
        ("high".to_owned(), Some("high".to_owned())),
        ("xhigh".to_owned(), None),
        ("max".to_owned(), Some("max".to_owned())),
    ]));
    model
}

/// Records the `reasoning` level of every provider request and completes with
/// a plain stop (one-turn run).
struct ReasoningRecorder {
    seen: Arc<Mutex<Vec<Option<ThinkingLevel>>>>,
    model: Model,
}

impl Provider for ReasoningRecorder {
    // `Provider::id` is the trait method: this double reports the model's
    // provider id, which is not `Model::id` (the model name).
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "Reasoning recorder"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new(
            "reasoning recorder key",
            vec!["PIR_TEST_REASONING_KEY".into()],
        )]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(options.reasoning);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "ok".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// Run ONE print-shaped turn at `level` through the production deps assembly
/// and return the reasoning level each provider request carried.
async fn request_levels_for(model: &Model, level: ThinkingLevel) -> Vec<Option<ThinkingLevel>> {
    let seen: Arc<Mutex<Vec<Option<ThinkingLevel>>>> = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(ReasoningRecorder {
        seen: Arc::clone(&seen),
        model: model.clone(),
    }));
    let deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        level,
    )
    .with_provider_unchecked(
        Arc::new(registry),
        model.clone(),
        StreamOptions {
            reasoning: Some(level),
            ..StreamOptions::default()
        },
    );
    assert_eq!(
        deps.thinking_level, level,
        "the print deps must carry the resolved level (the loop's request level)"
    );
    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;
    assert_eq!(
        result.turns, 1,
        "the scripted stop ends the run in one turn"
    );
    let levels = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(!levels.is_empty(), "the run must have reached the provider");
    levels
}

/// `settings.defaultThinkingLevel` reaches the print request: with `max` the
/// provider sees the mapped `reasoning_effort: "max"`. Before the deps
/// wiring, the same run sent NO reasoning field (the loop replaced the baked
/// `max` with its `off` default, and the map has no `off` entry to emit).
#[tokio::test(flavor = "current_thread")]
async fn print_request_carries_the_settings_default_thinking_level() {
    use pir::agent_session::resolve_starting_thinking_level as resolve;
    use pir::ai::providers::resolution::DEFAULT_THINKING_LEVEL;

    // The shared chain: explicit wins, then per-model, then settings, then
    // the shared default. `off` is a real settings value upstream
    // (model-resolver.ts:571/584-585), not an absent one.
    assert_eq!(
        resolve(
            Some(ThinkingLevel::High),
            Some(ThinkingLevel::Low),
            Some(ThinkingLevel::Max)
        ),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve(None, Some(ThinkingLevel::Low), Some(ThinkingLevel::Max)),
        ThinkingLevel::Low
    );
    assert_eq!(
        resolve(None, None, Some(ThinkingLevel::Max)),
        ThinkingLevel::Max
    );
    assert_eq!(
        resolve(None, None, Some(ThinkingLevel::Off)),
        ThinkingLevel::Off
    );
    assert_eq!(resolve(None, None, None), DEFAULT_THINKING_LEVEL);

    let model = thinking_level_map_model("reasoning-max");
    let level = resolve(None, None, Some(ThinkingLevel::Max));
    let levels = request_levels_for(&model, level).await;
    assert_eq!(
        levels,
        [Some(ThinkingLevel::Max)],
        "the provider must see the resolved starting level, not `off`"
    );
    // The wire field, through the adapter's own mapper: `max` -> "max".
    let mut body = serde_json::json!({});
    pir::ai::api::openai::apply_reasoning_effort(&mut body, &model, levels[0]);
    assert_eq!(body["reasoning_effort"], "max");
}

/// Unset `defaultThinkingLevel` falls back to the shared
/// `DEFAULT_THINKING_LEVEL`, and that level STILL reaches the request even
/// though the model's `thinkingLevelMap` nulls `medium`: the map's `null`
/// means "unsupported for clamping", while the wire mapping is
/// `thinkingLevelMap[level] ?? level`, so `reasoning_effort: "medium"` is
/// sent. Explicit `off` is honored instead of being rewritten
/// (model-resolver.ts:571/584-585): no reasoning field is sent.
#[tokio::test(flavor = "current_thread")]
async fn print_request_honors_the_settings_off_default() {
    use pir::agent_session::resolve_starting_thinking_level as resolve;
    use pir::ai::providers::resolution::DEFAULT_THINKING_LEVEL;

    let model = thinking_level_map_model("reasoning-default");
    let level = resolve(None, None, None);
    assert_eq!(level, DEFAULT_THINKING_LEVEL);
    let levels = request_levels_for(&model, level).await;
    assert_eq!(
        levels,
        [Some(level)],
        "the shared default must be the request level"
    );
    let mut body = serde_json::json!({});
    pir::ai::api::openai::apply_reasoning_effort(&mut body, &model, levels[0]);
    assert_eq!(
        body["reasoning_effort"], "medium",
        "a nulled map entry falls back to the wire key, it does not drop the field"
    );

    let level = resolve(None, None, Some(ThinkingLevel::Off));
    assert_eq!(level, ThinkingLevel::Off);
    let levels = request_levels_for(&model, level).await;
    assert_eq!(levels, [Some(ThinkingLevel::Off)]);
    let mut body = serde_json::json!({});
    pir::ai::api::openai::apply_reasoning_effort(&mut body, &model, levels[0]);
    assert!(
        body.get("reasoning_effort").is_none(),
        "settings off disables the reasoning field: {body}"
    );
}

// ---------------------------------------------------------------------------
// Threshold-compaction lifecycle over `--mode json`
// (`compaction_start` / `compaction_end`)
// ---------------------------------------------------------------------------

/// The summarizer double: every compaction `complete` call completes with
/// this text, counted so a run can prove the pipeline actually ran.
struct CompactionSummaryProvider {
    model: Model,
    calls: Arc<Mutex<usize>>,
}

impl Provider for CompactionSummaryProvider {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "compaction summary double"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        *self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "COMPACTION SUMMARY".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                usage: Usage {
                    total_tokens: 5,
                    ..Usage::default()
                },
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// The conversation script of the compaction probes: the FIRST request answers
/// with a tool call whose assistant message records `usage_tokens` (the usage
/// the next turn's threshold check reads), every later request stops. Two
/// requests therefore run: the tool-call turn, then the terminal turn.
fn scripted_compaction_stream(
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
    usage_tokens: u64,
) -> StreamFn {
    Box::new(move |request: ProviderRequest| {
        let requests = Arc::clone(&requests);
        Box::pin(async move {
            let index = {
                let mut captured = requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                captured.push(request.context.messages.clone());
                captured.len() - 1
            };
            if index == 0 {
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::ToolCall(ToolCall {
                        id: "call-compaction".into(),
                        name: "background-probe".into(),
                        arguments: BTreeMap::from([("value".into(), serde_json::json!(1))]),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                    })],
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input: usage_tokens,
                        total_tokens: usage_tokens,
                        ..Usage::default()
                    },
                    timestamp: 1,
                    ..AssistantMessage::default()
                }
            } else {
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "print done".into(),
                        text_signature: None,
                    })],
                    stop_reason: StopReason::Stop,
                    timestamp: 1,
                    ..AssistantMessage::default()
                }
            }
        })
    })
}

/// The JSON-mode sink of the probe: each frame is handed to the PRODUCTION
/// writer [`pir::coding_agent::json::print_session_event`] (exactly what
/// `json_session_event_sink` installs) and recorded as the wire object
/// [`to_session_event_json`] builds, the function that writer serializes, so
/// asserting on the log asserts the `--mode json` stream. The writer's stdout
/// lines are captured by libtest.
fn recording_session_event_sink(
    frames: Arc<Mutex<Vec<serde_json::Value>>>,
) -> PrintSessionEventSink {
    Arc::new(move |event: &SessionEvent| {
        pir::coding_agent::json::print_session_event(event);
        frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(to_session_event_json(event));
    })
}

/// Every `compaction` entry persisted in the probe session.
async fn stored_compactions(session: &SharedSession) -> usize {
    let guard = session.lock().await;
    guard
        .as_ref()
        .map(|manager| {
            manager
                .entries()
                .iter()
                .filter(|entry| matches!(entry, FileEntry::Compaction(_)))
                .count()
        })
        .unwrap_or(0)
}

/// The text blocks of one message, joined (assertions only).
fn message_text(message: &Message) -> String {
    let content = match message {
        Message::User(user) | Message::System(user) | Message::Developer(user) => &user.content,
        Message::Assistant(assistant) => &assistant.content,
        Message::ToolResult(result) => &result.content,
    };
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run the two-request script through the PRODUCTION print compaction hook
/// (resident path) with a real session and the recording JSON sink: the tool
/// call turn records `usage_tokens`, the threshold is checked again on the
/// second turn. Returns the loop result, the recorded frames, the request
/// contexts, and the session.
async fn run_print_compaction_probe(
    usage_tokens: u64,
) -> (
    pir::agent::agent_loop::LoopResult,
    Vec<serde_json::Value>,
    Vec<Vec<Message>>,
    SharedSession,
) {
    let frames: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let session = in_memory_print_session("compaction-events");
    let calls = Arc::new(Mutex::new(0usize));
    let registry = {
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(CompactionSummaryProvider {
            model: test_model(),
            calls: Arc::clone(&calls),
        }));
        Arc::new(registry)
    };
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BackgroundProbe::new(
        Duration::ZERO,
        "tool output",
    )));
    let mut deps = print_loop_deps(
        Arc::new(tools),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    deps.stream = scripted_compaction_stream(Arc::clone(&requests), usage_tokens);
    // `test_model().context_window` is 128_000: with a 1_000-token reserve the
    // gate sits at 127_000 tokens, and `keep_recent_tokens: 1` keeps the cut
    // plan trivial (the user message is summarized, the tool turn is kept).
    let hook = print_compaction_hook(pir::coding_agent::print::PrintCompactionInputs {
        config: CompactionConfig {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 1,
        },
        model: test_model(),
        registry,
        api_key: None,
        thinking_level: ThinkingLevel::Off,
        hooks: pir::ai::types::ProviderStreamHooks::default(),
        session: Arc::clone(&session),
        // The print host always installs the prompt-start projection
        // (`run_print`); with no branch entries it is empty, exactly like a
        // fresh transcript. `None` would put the hook on its PAGED/linear
        // full-context path, whose threshold gate is the CONTENT floor and
        // deliberately ignores the assistant usage record — the signal this
        // probe triggers on.
        projected: Some((Arc::new(Vec::new()), Arc::new(Vec::new()))),
        plugins: None,
        runtime: None,
        session_events: Some(recording_session_event_sink(Arc::clone(&frames))),
        provider_retry: Default::default(),
        agent_retry: None,
        thinking_budgets: None,
    });
    let result = run_with_options(
        deps,
        Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                role: UserRole::User,
                content: vec![ContentBlock::Text(TextContent {
                    text: "compaction probe prompt".to_owned(),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                timestamp: 1,
                sections: None,
            })],
            tools: None,
        },
        None,
        LoopOptions {
            compaction: Some(hook),
            ..LoopOptions::default()
        },
    )
    .await;
    let frames = frames
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (result, frames, requests, session)
}

/// JSON-mode parity: a run whose second request crosses the threshold emits
/// exactly one `compaction_start` / `compaction_end` pair, with the upstream
/// reason and the wire result, and the next request carries the REBUILT
/// (summary-first) context. Before the print host emitted the lifecycle,
/// `--mode json` saw NOTHING for a run that compacted.
#[tokio::test(flavor = "current_thread")]
async fn print_json_stream_carries_the_threshold_compaction_lifecycle() {
    let (result, frames, requests, session) = run_print_compaction_probe(200_000).await;
    assert_eq!(result.turns, 2, "tool-call turn, then the terminal turn");
    assert_eq!(
        frames.len(),
        2,
        "exactly one start/end pair for one threshold run: {frames:?}"
    );
    assert_eq!(
        frames[0],
        serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
    );
    let end = &frames[1];
    assert_eq!(end["type"], serde_json::json!("compaction_end"));
    assert_eq!(end["reason"], serde_json::json!("threshold"));
    assert_eq!(end["aborted"], serde_json::json!(false));
    assert_eq!(end["willRetry"], serde_json::json!(false));
    assert!(
        end.get("errorMessage").is_none(),
        "a successful run carries no errorMessage: {end}"
    );
    let wire = &end["result"];
    assert!(
        wire["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("COMPACTION SUMMARY")),
        "the wire result carries the summarizer text: {wire}"
    );
    assert!(wire["tokensBefore"].is_u64(), "{wire}");
    assert!(wire["estimatedTokensAfter"].is_u64(), "{wire}");
    assert!(wire["details"]["readFiles"].is_array(), "{wire}");
    // The compaction entry was persisted for the next turn / `--continue`.
    assert_eq!(stored_compactions(&session).await, 1);
    // The second provider request carries the rebuilt context: the framed
    // summary first, not the original user message. The loop's tool
    // declaration (the entry right after the user prompt, see the sibling
    // below-threshold test) belongs to the summarized split-turn prefix, so
    // the rebuilt context is exactly summary + retained tool turn.
    let second = &requests[1];
    assert_eq!(
        second.len(),
        3,
        "summary, tool-call assistant, tool result: {second:?}"
    );
    assert!(
        message_text(&second[0]).contains("COMPACTION SUMMARY"),
        "the post-compaction request starts with the summary: {second:?}"
    );
}

/// The below-threshold half: a run that never crosses the threshold emits
/// NEITHER frame — the no-op stays silent instead of reporting a compaction
/// that did not run — and persists no compaction entry.
#[tokio::test(flavor = "current_thread")]
async fn print_json_stream_stays_silent_below_the_threshold() {
    let (result, frames, requests, session) = run_print_compaction_probe(10).await;
    assert_eq!(result.turns, 2, "tool-call turn, then the terminal turn");
    assert!(
        frames.is_empty(),
        "a sub-threshold run emits no compaction frames: {frames:?}"
    );
    assert_eq!(stored_compactions(&session).await, 0);
    // The un-compacted transcript still reaches the second request: user,
    // the loop's tool declaration, the tool-call assistant, and its result.
    //
    // The declaration is the FOURTH entry the fixture provably produces:
    // `run_with_options` fills `context.tools` from the registry when the
    // caller passes `None` (agent_loop.rs:758-777), and `declare_tool_changes`
    // then appends the `toolsAdded` system message before the first request
    // (agent_loop.rs:930-958) — the same injection every fresh production
    // print run gets. The terminal reply is NOT among these: it is produced
    // by the second request, and a request capture can never carry its own
    // answer.
    let second = &requests[1];
    assert_eq!(
        second.len(),
        4,
        "user, tool declaration, tool-call assistant, tool result: {second:?}"
    );
    assert!(message_text(&second[0]).contains("compaction probe prompt"));
    assert!(
        matches!(&second[1], Message::System(system)
        if system.tools_added.as_ref().is_some_and(|tools| {
            tools.iter().any(|tool| tool.name == "background-probe")
        })),
        "the loop's toolsAdded declaration is the second entry: {second:?}"
    );
    assert!(
        matches!(&second[2], Message::Assistant(assistant)
            if assistant.stop_reason == StopReason::ToolUse),
        "the tool-call assistant is the third entry: {second:?}"
    );
    assert!(
        matches!(&second[3], Message::ToolResult(result)
            if result.tool_name == "background-probe"),
        "the tool result is the fourth entry: {second:?}"
    );
    assert!(
        !second
            .iter()
            .any(|message| message_text(message).contains("COMPACTION SUMMARY")),
        "no summary may appear in a sub-threshold run: {second:?}"
    );
}

/// The script of the stale-snapshot regression. Request 0 answers with a
/// SMALL tool turn: its assistant records a usage UNDER the gate, so the next
/// threshold check must stay silent (the second compaction has to happen
/// AFTER the next tool turn, not here). Request 1 answers with a LARGE tool
/// turn whose text makes the character estimate cross the gate even when a
/// stale snapshot falls back to it; its assistant also records an
/// over-window usage, so the fresh-metadata path triggers on usage. The third
/// request stops.
fn scripted_double_compaction_stream(requests: Arc<Mutex<Vec<Vec<Message>>>>) -> StreamFn {
    Box::new(move |request: ProviderRequest| {
        let requests = Arc::clone(&requests);
        Box::pin(async move {
            let index = {
                let mut captured = requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                captured.push(request.context.messages.clone());
                captured.len() - 1
            };
            // A timestamp taken now keeps the usage ordered after every
            // earlier message (`last_assistant_usage_info` rejects usage
            // recorded before a later prefix message).
            let timestamp = pir::ai::util::now_ms();
            if index < 2 {
                let call_id = format!("call-compaction-{}", index + 1);
                let (text, usage_tokens) = if index == 0 {
                    ("small turn".to_owned(), 10)
                } else {
                    ("turn payload ".repeat(150), 200_000)
                };
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![
                        ContentBlock::Text(TextContent {
                            text,
                            text_signature: None,
                        }),
                        ContentBlock::ToolCall(ToolCall {
                            id: call_id,
                            name: "background-probe".into(),
                            arguments: BTreeMap::from([("value".into(), serde_json::json!(index))]),
                            thought_signature: None,
                            namespace: None,
                            arguments_error: None,
                        }),
                    ],
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input: usage_tokens,
                        total_tokens: usage_tokens,
                        ..Usage::default()
                    },
                    timestamp,
                    ..AssistantMessage::default()
                }
            } else {
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "print done".into(),
                        text_signature: None,
                    })],
                    stop_reason: StopReason::Stop,
                    timestamp,
                    ..AssistantMessage::default()
                }
            }
        })
    })
}

/// The production print shape of the stale-snapshot regression: the session
/// carries a seeded user/assistant exchange whose usage already crosses the
/// gate (so the FIRST compaction happens at turn 0, with a persisted cut
/// point), the prompt is persisted, the hook receives the prompt-start
/// projection snapshot (metadata + branch) exactly like `run_print`, and the
/// loop's own messages are persisted per `message_end` (the production sink),
/// so the session and the hook's fresh metadata agree after a compaction.
async fn run_print_double_compaction_probe() -> (
    pir::agent::agent_loop::LoopResult,
    Vec<serde_json::Value>,
    Vec<Vec<Message>>,
    SharedSession,
) {
    let frames: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let session = in_memory_print_session("compaction-stale-snapshot");
    let calls = Arc::new(Mutex::new(0usize));
    // Gate = context_window - reserve = 200 tokens: the seeded conversation's
    // assistant usage and the LARGE second tool turn cross it; the small first
    // tool turn (10 tokens) stays below it, so the second compaction can only
    // happen after request 1. The window itself must stay above the
    // summarizer's minimum (6400 = 4096 safety + 1024 framing + 1024 output +
    // 256 chunk) or the summarizer refuses the run up front instead of
    // summarizing, so the gate is carved out of a workable window with a
    // near-window reserve.
    let mut model = test_model();
    model.context_window = 8_192;
    let registry = {
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(CompactionSummaryProvider {
            model: model.clone(),
            calls: Arc::clone(&calls),
        }));
        Arc::new(registry)
    };
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BackgroundProbe::new(
        Duration::ZERO,
        "tool output",
    )));
    let mut deps = print_loop_deps(
        Arc::new(tools),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    deps.stream = scripted_double_compaction_stream(Arc::clone(&requests));
    // The prompt-start projection exactly as `run_print` builds it: the
    // session already carries a conversation whose last assistant usage is
    // over the gate (so the FIRST threshold check — before request 0 —
    // compacts against a PERSISTED cut point, the prompt user entry), then
    // the prompt is persisted and the metadata snapshot is taken from the
    // resulting projection.
    type ProjectedSnapshot = (
        Option<(Arc<Vec<ProjectionEntryMeta>>, Arc<Vec<PathEntryMeta>>)>,
        Vec<Message>,
    );
    let (projected, messages): ProjectedSnapshot = {
        let mut guard = session.lock().await;
        let manager = guard.as_mut().expect("in-memory session");
        let now = pir::ai::util::now_ms();
        manager
            .append_message(Message::User(UserMessage {
                role: UserRole::User,
                content: vec![ContentBlock::Text(TextContent {
                    text: "earlier prompt".to_owned(),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                timestamp: now,
                sections: None,
            }))
            .expect("seed earlier user message");
        manager
            .append_message(Message::Assistant(AssistantMessage {
                api: "fake".into(),
                provider: "fake".into(),
                model: "fake-model".into(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "earlier answer".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                usage: Usage {
                    input: 200_000,
                    total_tokens: 200_000,
                    ..Usage::default()
                },
                timestamp: now,
                ..AssistantMessage::default()
            }))
            .expect("seed earlier assistant message");
        manager
            .append_message(Message::User(UserMessage {
                role: UserRole::User,
                content: vec![ContentBlock::Text(TextContent {
                    text: "compaction probe prompt".to_owned(),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                timestamp: now,
                sections: None,
            }))
            .expect("persist prompt");
        let projection = manager.build_session_projection().expect("projection");
        let branch = manager.branch_path_meta(None);
        let metas = ProjectionEntryMeta::from_projection(&projection.entries);
        (
            Some((Arc::new(metas), Arc::new(branch))),
            projection.messages,
        )
    };
    let hook = print_compaction_hook(pir::coding_agent::print::PrintCompactionInputs {
        config: CompactionConfig {
            enabled: true,
            reserve_tokens: 7_992,
            keep_recent_tokens: 1,
        },
        model,
        registry,
        api_key: None,
        thinking_level: ThinkingLevel::Off,
        hooks: pir::ai::types::ProviderStreamHooks::default(),
        session: Arc::clone(&session),
        projected,
        plugins: None,
        runtime: None,
        session_events: Some(recording_session_event_sink(Arc::clone(&frames))),
        provider_retry: Default::default(),
        agent_retry: None,
        thinking_budgets: None,
    });
    // The production per-message persistence sink (`run_print`): every
    // loop-produced message lands in the session at its `message_end`, so the
    // post-compaction metadata rebuild reads the entries the rebuilt context
    // actually came from.
    let persist_message: PersistMessageFn = Arc::new({
        let session = Arc::clone(&session);
        move |message: Message| {
            let session = Arc::clone(&session);
            Box::pin(async move {
                let mut guard = session.lock().await;
                if let Some(manager) = guard.as_mut() {
                    manager
                        .append_message(message)
                        .expect("persist loop message");
                }
            })
        }
    });
    let result = run_with_options(
        deps,
        Context {
            system_prompt: None,
            messages,
            tools: None,
        },
        None,
        LoopOptions {
            compaction: Some(hook),
            persist_message: Some(persist_message),
            ..LoopOptions::default()
        },
    )
    .await;
    let frames = frames
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (result, frames, requests, session)
}

/// Regression: a SECOND threshold compaction inside one print run must cut
/// over the LIVE session metadata, not the prompt-start snapshot. Before the
/// fix `print_compaction_hook` kept slicing its pre-compaction entry
/// counts/ids against the rebuilt context, so the second cut point landed on a
/// pre-boundary id (duplicating summarized history) or on a synthetic tail
/// entry with no id — which `append_compaction` persists as SELF-RETAINING
/// (`firstKeptEntryId == the compaction entry's own id`), dropping the newest
/// kept messages from every later turn / `--continue` projection.
#[tokio::test(flavor = "current_thread")]
async fn print_second_threshold_compaction_uses_the_live_session_metadata() {
    let (result, frames, requests, session) = run_print_double_compaction_probe().await;
    assert_eq!(result.turns, 3, "two tool turns, then the terminal turn");
    assert_eq!(
        frames.len(),
        4,
        "one start/end pair per threshold compaction: {frames:?}"
    );
    for pair in frames.chunks(2) {
        assert_eq!(
            pair[0],
            serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
        );
        assert_eq!(pair[1]["type"], serde_json::json!("compaction_end"));
        assert_eq!(pair[1]["reason"], serde_json::json!("threshold"));
        assert!(
            pair[1].get("errorMessage").is_none(),
            "a successful compaction carries no errorMessage: {}",
            pair[1]
        );
    }
    assert_eq!(stored_compactions(&session).await, 2);
    // The third request carries the SECOND summary followed by the second
    // tool turn (the loop's rebuilt context), proving both compactions ran.
    let third = &requests[2];
    assert!(
        message_text(&third[0]).contains("COMPACTION SUMMARY"),
        "the third request starts with the second summary: {third:?}"
    );
    // The persisted second tool-call assistant entry is the cut point the
    // second compaction must keep.
    let (second_call_entry_id, compaction_entries) = {
        let guard = session.lock().await;
        let manager = guard.as_ref().expect("session");
        let entries = manager.entries();
        let second_call_entry_id = entries
            .iter()
            .find_map(|entry| match entry {
                FileEntry::Message(message) => match &message.message {
                    StoredMessage::Assistant(assistant)
                        if assistant.content.iter().any(|block| {
                            matches!(block, ContentBlock::ToolCall(call)
                                if call.id == "call-compaction-2")
                        }) =>
                    {
                        Some(message.id.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("the second tool call must be persisted by the message sink");
        let compaction_entries: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Compaction(compaction) => Some(compaction.clone()),
                _ => None,
            })
            .collect();
        (second_call_entry_id, compaction_entries)
    };
    assert_eq!(compaction_entries.len(), 2);
    let second_compaction = &compaction_entries[1];
    assert_ne!(
        second_compaction.first_kept_entry_id, second_compaction.id,
        "a `None` cut point self-retains and drops the newest kept messages"
    );
    assert_eq!(
        second_compaction.first_kept_entry_id, second_call_entry_id,
        "the second compaction must keep the LIVE cut point entry (the second \
         tool call), not a pre-compaction entry id"
    );
    assert_eq!(
        frames[3]["result"]["firstKeptEntryId"],
        serde_json::json!(second_call_entry_id),
        "the wire compaction_end carries the live kept-range entry id"
    );
    // The next prompt / `--continue` projection keeps the second tool turn and
    // does not resurrect the already-summarized prompt.
    let projection_messages = {
        let guard = session.lock().await;
        guard
            .as_ref()
            .expect("session")
            .build_session_projection()
            .expect("projection")
            .messages
    };
    assert!(
        projection_messages.iter().any(|message| {
            matches!(message, Message::Assistant(assistant)
            if assistant.content.iter().any(|block| {
                matches!(block, ContentBlock::ToolCall(call)
                    if call.id == "call-compaction-2")
            }))
        }),
        "the second tool call must survive in the persisted projection: {projection_messages:?}"
    );
    assert!(
        projection_messages.iter().any(|message| {
            matches!(message, Message::ToolResult(result)
                if result.tool_call_id == "call-compaction-2")
        }),
        "the second tool result must survive in the persisted projection: {projection_messages:?}"
    );
    assert!(
        !projection_messages
            .iter()
            .any(|message| message_text(message).contains("compaction probe prompt")),
        "the summarized prompt must not reappear inside the kept range: {projection_messages:?}"
    );
}

/// The append-failure probe's script: requests 0 and 1 answer with a tool call
/// whose usage crosses the gate, request 2 stops. The FIRST threshold
/// compaction's session append fails (injected through the session manager's
/// test seam), the next turn must retry.
fn scripted_compaction_append_retry_stream(requests: Arc<Mutex<Vec<Vec<Message>>>>) -> StreamFn {
    Box::new(move |request: ProviderRequest| {
        let requests = Arc::clone(&requests);
        Box::pin(async move {
            let index = {
                let mut captured = requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                captured.push(request.context.messages.clone());
                captured.len() - 1
            };
            // A timestamp taken now keeps each turn's usage ordered after the
            // earlier messages (`last_assistant_usage_info`).
            let timestamp = pir::ai::util::now_ms();
            if index < 2 {
                let call_id = format!("call-append-failure-{}", index + 1);
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::ToolCall(ToolCall {
                        id: call_id,
                        name: "background-probe".into(),
                        arguments: BTreeMap::from([("value".into(), serde_json::json!(index))]),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                    })],
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input: 200_000,
                        total_tokens: 200_000,
                        ..Usage::default()
                    },
                    timestamp,
                    ..AssistantMessage::default()
                }
            } else {
                AssistantMessage {
                    api: "fake".into(),
                    provider: "fake".into(),
                    model: "fake-model".into(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "print done".into(),
                        text_signature: None,
                    })],
                    stop_reason: StopReason::Stop,
                    timestamp,
                    ..AssistantMessage::default()
                }
            }
        })
    })
}

/// Run the retry script through the PRODUCTION print compaction hook against a
/// FILE-BACKED session (the `fail_next_append_for_test` seam only fires when
/// `persist_entry` actually writes a file), after seeding one persisted user
/// message that flushes the session file. Returns the loop result, the recorded
/// frames, the request contexts, and the session.
async fn run_print_append_failure_probe(
    session_dir: &Path,
) -> (
    pir::agent::agent_loop::LoopResult,
    Vec<serde_json::Value>,
    Vec<Vec<Message>>,
    SharedSession,
) {
    let frames: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let session: SharedSession = Arc::new(tokio::sync::Mutex::new(Some(
        SessionManager::create(&session_dir.to_string_lossy(), session_dir)
            .expect("create session"),
    )));
    let prompt = Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: "compaction probe prompt".to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1,
        sections: None,
    });
    {
        let mut guard = session.lock().await;
        let manager = guard.as_mut().expect("file-backed session");
        // The first conversation append creates and flushes the session file, so
        // the injected failure below lands on the NEXT append: the compaction
        // entry (the run installs no per-message persistence sink).
        manager.append_message(prompt.clone()).expect("seed prompt");
        // The seeded entry only exists to flush the file; take it off the leaf
        // path so the threshold check and the cut basis run over the live
        // context (`print_compaction_threshold_met`'s plain-estimate path, which
        // trusts the assistant usage), exactly like the prompt-only probes.
        manager.reset_leaf();
        manager.fail_next_append_for_test(AppendFailure::BeforeWrite);
    }
    let calls = Arc::new(Mutex::new(0usize));
    let registry = {
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(CompactionSummaryProvider {
            model: test_model(),
            calls: Arc::clone(&calls),
        }));
        Arc::new(registry)
    };
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BackgroundProbe::new(
        Duration::ZERO,
        "tool output",
    )));
    let mut deps = print_loop_deps(
        Arc::new(tools),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    deps.stream = scripted_compaction_append_retry_stream(Arc::clone(&requests));
    let hook = print_compaction_hook(pir::coding_agent::print::PrintCompactionInputs {
        config: CompactionConfig {
            enabled: true,
            reserve_tokens: 1_000,
            keep_recent_tokens: 1,
        },
        model: test_model(),
        registry,
        api_key: None,
        thinking_level: ThinkingLevel::Off,
        hooks: pir::ai::types::ProviderStreamHooks::default(),
        session: Arc::clone(&session),
        // The print host always installs the prompt-start projection
        // (`run_print`). The seeded entry was taken off the leaf path
        // (`reset_leaf`), so the run's branch has no entries. `None` would
        // put the hook on its PAGED/linear full-context path, whose threshold
        // gate is the CONTENT floor and ignores the assistant usage record
        // this probe triggers on.
        projected: Some((Arc::new(Vec::new()), Arc::new(Vec::new()))),
        plugins: None,
        runtime: None,
        session_events: Some(recording_session_event_sink(Arc::clone(&frames))),
        provider_retry: Default::default(),
        agent_retry: None,
        thinking_budgets: None,
    });
    let result = run_with_options(
        deps,
        Context {
            system_prompt: None,
            messages: vec![prompt],
            tools: None,
        },
        None,
        LoopOptions {
            compaction: Some(hook),
            ..LoopOptions::default()
        },
    )
    .await;
    let frames = frames
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let requests = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (result, frames, requests, session)
}

/// Regression (print append-failure parity with `agent_session/compact.rs`): a
/// threshold compaction whose session append fails must NOT return the rebuilt
/// (shortened) context, must NOT report a successful `compaction_end`, and must
/// NOT persist a compaction entry. The failed event pair is
/// `compaction_end` (error form, `willRetry: false`) and the run continues
/// un-compacted; the next turn re-checks the threshold and retries, and that
/// retry succeeds.
///
/// Before the fix the failure was only printed to stderr: the hook returned the
/// summary-first context and emitted a successful `compaction_end` while no
/// compaction boundary existed in session storage, so a later turn /
/// `--continue` saw a context that could never be reconstructed from the
/// session file.
#[tokio::test(flavor = "current_thread")]
async fn print_append_failure_keeps_context_and_retries_next_turn() {
    let temp = TempDir::new("compaction-append-failure");
    let (result, frames, requests, session) = run_print_append_failure_probe(&temp.0).await;
    assert_eq!(result.turns, 3, "two tool turns, then the terminal turn");
    assert_eq!(
        frames.len(),
        4,
        "one start/end pair per threshold run (the failed one and the retry): {frames:?}"
    );
    assert_eq!(
        frames[0],
        serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
    );
    let failed = &frames[1];
    assert_eq!(failed["type"], serde_json::json!("compaction_end"));
    assert_eq!(failed["reason"], serde_json::json!("threshold"));
    assert_eq!(failed["aborted"], serde_json::json!(false));
    assert_eq!(failed["willRetry"], serde_json::json!(false));
    assert!(
        failed["result"].is_null(),
        "an append failure must not report a successful compaction result: {failed}"
    );
    let error_message = failed["errorMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("the failed compaction carries an errorMessage: {failed}"));
    assert!(
        error_message.starts_with("Auto-compaction failed: "),
        "the failure uses the upstream message: {error_message}"
    );
    assert!(
        error_message.contains("injected session append failure"),
        "the reported failure is the append error, not a summarizer error: {error_message}"
    );
    // The retry (the NEXT turn's threshold check) runs its own pair and
    // succeeds.
    assert_eq!(
        frames[2],
        serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
    );
    let succeeded = &frames[3];
    assert_eq!(succeeded["type"], serde_json::json!("compaction_end"));
    assert!(
        succeeded["result"].is_object(),
        "the retried compaction reports its wire result: {succeeded}"
    );
    assert!(
        succeeded.get("errorMessage").is_none(),
        "the retry succeeded, so it carries no errorMessage: {succeeded}"
    );
    // The failed append persisted nothing: only the retry's entry exists.
    assert_eq!(
        stored_compactions(&session).await,
        1,
        "the failed append must not leave a compaction entry behind"
    );
    // The turn after the failed append was sent the ORIGINAL context (no
    // summary), proving the hook returned the pre-compaction context unchanged.
    let second = &requests[1];
    assert!(
        second
            .iter()
            .any(|message| message_text(message).contains("compaction probe prompt")),
        "the post-failure request still carries the original prompt: {second:?}"
    );
    assert!(
        !second
            .iter()
            .any(|message| message_text(message).contains("COMPACTION SUMMARY")),
        "the failed append must not shorten the context: {second:?}"
    );
    // The successful retry rebuilds the context for the following request.
    let third = &requests[2];
    assert!(
        message_text(&third[0]).contains("COMPACTION SUMMARY"),
        "the retried compaction's rebuilt context starts with the summary: {third:?}"
    );
    drop(session);
}

/// The paged fast path's pre-run trigger is the SAME decision `compact_paged`
/// takes: `threshold_met` is false below the gate (the `ThresholdNotMet`
/// no-op the print hook must keep silent) and true above it — checked on a
/// real paged session, so the window projection (never the skipped prefix) is
/// what the decision reads.
#[test]
fn paged_threshold_met_is_the_compaction_trigger() {
    let dir = TempDir::new("paged-threshold");
    let mut manager = SessionManager::create("C:\\repo", &dir.0).expect("create session");
    // Payload entries the small page caps cannot hold: the open below parses
    // only a tail window (`is_paged()`).
    for turn in 0..8 {
        manager
            .append_message(Message::User(UserMessage {
                role: UserRole::User,
                content: vec![ContentBlock::Text(TextContent {
                    text: format!("turn {turn}\n{}", "paged payload line\n".repeat(256)),
                    text_signature: None,
                })],
                tools_added: None,
                tools_removed: None,
                timestamp: 1,
                sections: None,
            }))
            .expect("append fixture turn");
    }
    let path = manager.path().to_path_buf();
    drop(manager);
    let paged = SessionManager::open_paged(&path, 4 * 1024, 2).expect("open fixture paged");
    assert!(paged.is_paged(), "the caps must leave a tail window");

    let config = CompactionConfig {
        enabled: true,
        reserve_tokens: 1_000,
        keep_recent_tokens: 1,
    };
    // A window far above the estimate: the trigger does not fire — exactly
    // the `ThresholdNotMet` no-op that must not be framed.
    let mut huge = test_model();
    huge.context_window = 10_000_000;
    assert!(
        !pir::compaction::paged::threshold_met(
            &paged,
            &huge,
            &config,
            pir::compaction::paged::PagedRequestPrompt::default(),
        )
        .expect("projection"),
        "the resident-window estimate is far below a 10M-token window"
    );
    // Window 0: upstream `_exceedsCompactionThreshold` treats a non-positive
    // context window as "never compact" (`if (model.contextWindow <= 0)
    // return false`), so the gate does not fire even with a positive estimate.
    let mut zero = test_model();
    zero.context_window = 0;
    assert!(
        !pir::compaction::paged::threshold_met(
            &paged,
            &zero,
            &config,
            pir::compaction::paged::PagedRequestPrompt::default(),
        )
        .expect("projection"),
        "a zero-token window must never trigger compaction"
    );
}

/// Print mode is the last host that used to run unbounded turns. A measured
/// degenerate loop (one logq leg issued the same bash call 489 times, 511
/// turns / 17.4M tokens) makes that a real cost. Non-interactive hosts now
/// default to `DEFAULT_AGENT_MAX_TURNS` (1000, `PIR_MAX_TURNS`-aware); the
/// interactive TUI keeps the 100-turn guard.
#[test]
fn print_mode_caps_runaway_turns_like_the_other_hosts() {
    let deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    assert_eq!(
        deps.max_turns,
        pir::config::defaults::DEFAULT_AGENT_MAX_TURNS,
        "a runaway print-mode model loop must stay bounded by the non-interactive cap"
    );
}

// ---------------------------------------------------------------------------
// Print prompt cache: the `mcp_servers` section (CL18 audit item 11)
// ---------------------------------------------------------------------------

/// The print host renders the `mcp_servers` section like the session host
/// (upstream's `before_agent_start` re-render, `extensions/mcp/index.ts:1176`):
/// [`pir::coding_agent::print::PrintPromptCache`] inserts it as a trailing
/// `<mcp_servers>` section, with no MCP it stays byte-identical to the build
/// without one, and a refreshed section re-renders on the NEXT `sync` only.
#[test]
fn print_prompt_cache_renders_and_refreshes_the_mcp_section() {
    let dir = TempDir::new("print-mcp-section");
    let registry = ToolRegistry::new();

    let mcp =
        "MCP servers configured for this session; their tools are named mcp__<server>__<tool>.\n\
               - mcp__docs (codemode): connected · 2 tools\n\
               - mcp__slow (deferred): connecting";
    let mut cache = pir::coding_agent::print::PrintPromptCache::new_with_mcp_servers(
        pir::coding_agent::print::PrintPromptCacheInputs {
            preamble_override: None,
            append: Vec::new(),
            project_files: Vec::new(),
            skills: Vec::new(),
            cwd: dir.0.clone(),
            package_dir: None,
            mcp_servers: Some(mcp.to_owned()),
        },
    );
    let prompt = cache.sync(&registry, &[], None, &[]);
    assert!(
        prompt.contains("<mcp_servers>") && prompt.contains("</mcp_servers>"),
        "the print prompt carries the section: {prompt}"
    );
    assert!(
        prompt.contains("- mcp__docs (codemode): connected · 2 tools"),
        "the ready server is listed: {prompt}"
    );
    // The section is appended AFTER the built-ins (custom sections are last).
    let mcp_at = prompt.find("<mcp_servers>").expect("section present");
    for builtin in ["<tools>", "<rules>", "<cwd>"] {
        let at = prompt.find(builtin).expect("builtin section present");
        assert!(at < mcp_at, "{builtin} precedes the mcp_servers section");
    }

    // Steady state, unchanged section: byte-identical bytes.
    assert_eq!(
        prompt,
        cache.sync(&registry, &[], None, &[]),
        "an unchanged MCP section reuses the cached prompt"
    );

    // A transition (pending -> ready) lands on the NEXT sync.
    cache.set_mcp_servers(Some(
        "MCP servers configured for this session; their tools are named mcp__<server>__<tool>.\n\
         - mcp__docs (codemode): connected · 2 tools\n\
         - mcp__slow (deferred): connected · 1 tool"
            .to_owned(),
    ));
    let refreshed = cache.sync(&registry, &[], None, &[]);
    assert!(
        refreshed.contains("- mcp__slow (deferred): connected · 1 tool"),
        "the refreshed state lands on the next prompt: {refreshed}"
    );
    assert!(
        !refreshed.contains("mcp__slow (deferred): connecting"),
        "the stale state is gone: {refreshed}"
    );

    // Clearing it removes the section and restores the MCP-less bytes.
    cache.set_mcp_servers(None);
    let without = cache.sync(&registry, &[], None, &[]);
    assert!(!without.contains("mcp_servers"), "{without}");
    let mut plain = pir::coding_agent::print::PrintPromptCache::new(
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        dir.0.clone(),
        None,
    );
    assert_eq!(
        without,
        plain.sync(&registry, &[], None, &[]),
        "an MCP-less print prompt is byte-identical to the pre-section build"
    );
}

// ---------------------------------------------------------------------------
// settings.retry in the print host (Q19 caveat: print ignored the settings)
// ---------------------------------------------------------------------------
//
// `pir print` drives `agent_loop` itself instead of an `AgentSession`, so the
// session's per-prompt `retry: session_settings().agent_retry_policy()` wiring
// (agent_session/prompt_loop.rs:882-885) never ran for it: every print run got
// the `LoopDeps` default policy, so `retry.enabled: false` and a custom
// `maxRetries` were silently ignored. These tests pin the production path —
// [`print_loop_deps`] + [`print_apply_retry`] over a parsed settings snapshot —
// by REQUEST COUNT, with the real classified terminal error the adapters emit.

/// A retryable MID-STREAM terminal (the transport rendered no verdict), built
/// through the same finalizer the real adapters use so the loop sees the
/// structural `RetryableTurn` class.
fn retryable_mid_stream_error() -> AssistantMessage {
    pir::ai::api::terminal_error_message(
        &test_model(),
        &pir::ai::error::AiError::StreamNotTerminated,
        None,
    )
}

/// The recovered turn the retried request answers with.
fn recovered_assistant() -> AssistantMessage {
    AssistantMessage {
        api: "fake".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        content: vec![ContentBlock::Text(TextContent {
            text: "recovered".into(),
            text_signature: None,
        })],
        stop_reason: StopReason::Stop,
        timestamp: 1,
        ..AssistantMessage::default()
    }
}

/// `print_loop_deps` + the settings-derived policy: the exact production
/// assembly `run_print` performs for every prompt run.
fn print_retry_deps(
    settings: &pir::config::settings::Settings,
    calls: Arc<AtomicUsize>,
) -> LoopDeps {
    let mut deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    print_apply_retry(&mut deps, settings);
    deps.stream = Box::new(move |_request: ProviderRequest| {
        let attempt = calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if attempt == 0 {
                retryable_mid_stream_error()
            } else {
                recovered_assistant()
            }
        })
    });
    deps
}

fn print_settings(value: serde_json::Value) -> pir::config::settings::Settings {
    serde_json::from_value(value).expect("parse settings fixture")
}

/// `retry.enabled: false` yields NO policy, and a retryable mid-stream
/// failure therefore ends the print run after exactly ONE request with the
/// provider's terminal error — the behavior `pir print` was missing.
#[tokio::test]
async fn print_retry_disabled_by_settings_issues_one_request() {
    let settings = print_settings(serde_json::json!({ "retry": { "enabled": false } }));
    assert!(
        print_retry_policy(&settings).is_none(),
        "a disabled retry block must resolve to no agent-level policy"
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let deps = print_retry_deps(&settings, Arc::clone(&calls));
    assert!(deps.retry.is_none(), "the policy must reach the loop deps");

    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "retry.enabled:false means a single attempt"
    );
    assert_eq!(result.terminal.stop_reason, StopReason::Error);
    assert_eq!(
        result.terminal.error_message.as_deref(),
        Some("stream ended without a terminal event"),
        "the provider's terminal error is what the host reports"
    );
}

/// `retry.maxRetries: 1` is honored: the retryable failure is re-issued once
/// and the second (successful) attempt ends the same turn.
#[tokio::test]
async fn print_retry_max_retries_is_honored() {
    let settings = print_settings(serde_json::json!({
        "retry": { "maxRetries": 1, "baseDelayMs": 0, "maxAgentDelayMs": 0 }
    }));
    let policy = print_retry_policy(&settings).expect("an enabled, tuned policy");
    assert_eq!(policy.max_retries, 1, "the settings maxRetries wins");
    assert_eq!(policy.base_delay_ms, 0);

    let calls = Arc::new(AtomicUsize::new(0));
    let deps = print_retry_deps(&settings, Arc::clone(&calls));

    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the initial attempt plus exactly one re-issue"
    );
    assert_eq!(result.turns, 1, "a retry is the same turn");
    assert_eq!(result.terminal.content, recovered_assistant().content);
    assert_eq!(result.terminal.stop_reason, StopReason::Stop);
}

/// A `maxRetries` the settings cap to zero (`"maxRetries": 0`) is the same
/// single-attempt contract as `enabled: false` (upstream gates both).
#[tokio::test]
async fn print_retry_zero_max_retries_issues_one_request() {
    let settings = print_settings(serde_json::json!({ "retry": { "maxRetries": 0 } }));
    assert!(print_retry_policy(&settings).is_none());

    let calls = Arc::new(AtomicUsize::new(0));
    let deps = print_retry_deps(&settings, Arc::clone(&calls));
    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.terminal.stop_reason, StopReason::Error);
}

/// The default is unchanged: an ABSENT `retry` block resolves the documented
/// upstream default (enabled, 3 retries, 2 s base, 60 s cap) instead of
/// silently disabling retries — a bare `Settings::default()` must not be read
/// as "off".
#[test]
fn print_retry_defaults_to_the_enabled_policy() {
    use pir::config::defaults::settings_defaults;

    let expected = pir::ai::util::AgentRetryPolicy {
        max_retries: settings_defaults::RETRY_MAX_RETRIES,
        base_delay_ms: settings_defaults::RETRY_BASE_DELAY_MS,
        max_agent_delay_ms: settings_defaults::RETRY_MAX_AGENT_DELAY_MS,
    };
    assert_eq!(
        print_retry_policy(&pir::config::settings::Settings::default()),
        Some(expected)
    );
    assert_eq!(expected.max_retries, 3);

    // The print builder itself keeps that policy until `run_print` applies
    // the run's settings snapshot: a bare embedder stays on the documented
    // enabled default.
    let deps = print_loop_deps(
        Arc::new(ToolRegistry::new()),
        ToolScheduler::new(ToolSchedulerConfig::default()),
        PathBuf::from("."),
        None,
        None,
        None,
        ThinkingLevel::Off,
    );
    assert_eq!(
        deps.retry,
        Some(expected),
        "print_loop_deps must not silently disable agent-level retries"
    );

    // An explicit partial block keeps the unspecified fields on the defaults.
    let tuned = print_settings(serde_json::json!({ "retry": { "maxRetries": 2 } }));
    assert_eq!(
        print_retry_policy(&tuned),
        Some(pir::ai::util::AgentRetryPolicy {
            max_retries: 2,
            ..expected
        })
    );
}

// ---------------------------------------------------------------------------
// Main-loop provider resolution scope (P2-S8-4 print residual)
// ---------------------------------------------------------------------------

/// One provider double for the print main-loop scope probe: replies with a
/// fixed marker and counts the requests it serves.
struct ScopedReplyProvider {
    model: Model,
    reply: &'static str,
    calls: Arc<AtomicUsize>,
}

impl Provider for ScopedReplyProvider {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "scoped reply provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: vec![ContentBlock::Text(TextContent {
                    text: self.reply.to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// P2-S8-4 print residual: print's MAIN prompt stream must resolve through
/// the print host's own provider session, not the process-shared dynamic map.
///
/// A different LIVE session sharing the registry owns a shared dynamic entry
/// under the same provider id. Before the fix the main loop used the
/// session-less `registry_event_stream`, so that foreign entry (and its
/// credential/runtime) served print's prompt. With the run-scoped key the
/// static provider answers and the foreign provider is never called.
///
/// The run is a real `run_print_with_environment` invocation: reverting only
/// the `LoopOptions::event_stream` wiring (keeping the rest of the host)
/// makes this fail, so it pins the production seam rather than a helper.
#[tokio::test(flavor = "current_thread")]
async fn print_main_loop_stream_ignores_another_sessions_shared_provider() {
    let temp = TempDir::new("main-loop-provider-scope");
    let model = test_model();
    let static_calls = Arc::new(AtomicUsize::new(0));
    let foreign_calls = Arc::new(AtomicUsize::new(0));

    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(ScopedReplyProvider {
        model: model.clone(),
        reply: "STATIC_PROMPT_REPLY",
        calls: Arc::clone(&static_calls),
    }));
    // A different live session owns the shared dynamic entry for `test` (the
    // shape `AgentSession::sync_plugin_providers` leaves behind).
    let foreign = registry.standalone_provider_session();
    registry.register_session_owned_dynamic_provider_for_test(
        foreign.key(),
        "test",
        Arc::new(ScopedReplyProvider {
            model: model.clone(),
            reply: "FOREIGN_PROMPT_REPLY",
            calls: Arc::clone(&foreign_calls),
        }),
    );

    let session_dir = temp.0.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("create sessions dir");
    let config = Config {
        session_dir: session_dir.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let options = PrintOptions {
        prompt: "hi".to_owned(),
        additional_messages: Vec::new(),
        mode: OutputMode::Text,
        session: SessionPlan::New { id: None },
        no_context_files: true,
        cli_provider: Some("test".to_owned()),
        cli_model: Some("test-model".to_owned()),
        cli_thinking: None,
        api_key_override: Some("test-key".to_owned()),
        model_patterns: None,
        session_name: None,
        system_prompt_override: Some("BASE-SYSTEM".to_owned()),
        append_system_prompt: Vec::new(),
        settings_default_tools: None,
        cli_tools: Vec::new(),
        cli_exclude_tools: Vec::new(),
        no_tools: false,
        no_builtin_tools: false,
        is_continuing: false,
        resources: ResourcePathOptions {
            no_skills: true,
            no_prompt_templates: true,
            ..ResourcePathOptions::default()
        },
        images: Vec::new(),
    };

    let outcome = run_print_with_environment(
        options,
        &config,
        &[],
        temp.0.clone(),
        PiEnvironment {
            registry,
            models: vec![model],
            api_keys: BTreeMap::from([("test".to_owned(), "test-key".to_owned())]),
            settings: Settings::default(),
        },
    )
    .await
    .expect("run_print");

    // Keep the foreign key alive for the whole run: a dead owner would make
    // the entry invisible to a session-less lookup too, hiding the regression.
    drop(foreign);

    assert_eq!(outcome.exit_code, 0);
    assert!(
        outcome.text.contains("STATIC_PROMPT_REPLY"),
        "print's main-loop request must be served by the static provider: {:?}",
        outcome.text
    );
    assert_eq!(
        foreign_calls.load(Ordering::SeqCst),
        0,
        "a provider owned by another live session must never serve print's prompt"
    );
    assert_eq!(
        static_calls.load(Ordering::SeqCst),
        1,
        "the static provider must answer exactly the one prompt request"
    );
}

// ---------------------------------------------------------------------------
// Closed-pipe (BrokenPipe) behavior of the CLI print hosts
// ---------------------------------------------------------------------------

/// A loopback OpenAI-compatible SSE endpoint for a real print run. The
/// closed-stdout tests need the model/session setup to succeed so the first
/// emitted line is the one that hits the closed pipe; the request body is
/// irrelevant and captured only to keep the connection drain simple.
fn spawn_closed_pipe_mock() -> u16 {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let port = listener.local_addr().expect("mock addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(index + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            }
            let delta = serde_json::json!({"role":"assistant","content":"hello mock"});
            let chunk = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            let done = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            let events = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                events.len(),
                events
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

/// Write the hermetic agent dir used by the closed-pipe subprocess tests.
fn write_closed_pipe_agent(dir: &TempDir, port: u16) {
    let agent = dir.0.join("agent");
    std::fs::create_dir_all(&agent).expect("create agent dir");
    std::fs::write(
        agent.join("models.json"),
        format!(r#"{{"providers":{{"mock":{{"name":"Mock","baseUrl":"http://127.0.0.1:{port}/v1","api":"openai-completions","apiKey":"k","models":[{{"id":"mock-model","name":"M","api":"openai-completions","baseUrl":"http://127.0.0.1:{port}/v1","reasoning":false,"input":["text"],"contextWindow":100000,"maxTokens":1024}}]}}}}}}"#),
    )
    .expect("write models.json");
    std::fs::write(agent.join("settings.json"), "{}").expect("write settings.json");
}

/// [`write_closed_pipe_agent`] for the `openai-responses` API (upstream
/// `packages/ai/src/api/openai-responses.ts`). The model declares the issue's
/// fixture shape: `maxTokens: 4096`, a window wide enough that the
/// `buildBaseOptions` clamp leaves the model default untouched.
fn write_responses_pipe_agent(dir: &TempDir, port: u16) {
    let agent = dir.0.join("agent");
    std::fs::create_dir_all(&agent).expect("create agent dir");
    std::fs::write(
        agent.join("models.json"),
        format!(r#"{{"providers":{{"mock":{{"name":"Mock","baseUrl":"http://127.0.0.1:{port}/v1","api":"openai-responses","apiKey":"k","models":[{{"id":"mock-model","name":"M","api":"openai-responses","baseUrl":"http://127.0.0.1:{port}/v1","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}}]}}}}}}"#),
    )
    .expect("write models.json");
    std::fs::write(agent.join("settings.json"), "{}").expect("write settings.json");
}

/// Loopback `/responses` endpoint (the `spawn_capturing_mock` twin for the
/// Responses wire shape): records every request body and answers with the
/// golden text-stream fixture from the adapter's SSE tests.
fn spawn_capturing_responses_mock() -> (u16, Arc<Mutex<Vec<Vec<u8>>>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let port = listener.local_addr().expect("mock addr").port();
    let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(index + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            }
            sink.lock().expect("capture lock").push(
                request[header_end..]
                    .get(..content_length)
                    .unwrap_or(&request[header_end..])
                    .to_vec(),
            );
            let events = concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello mock\"}\n\n",
                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello mock\"}]}}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":3,\"total_tokens\":13}}}\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                events.len(),
                events
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, captured)
}

/// Spawn `pir` with stdout (and optionally stderr) closed from the start: the
/// parent drops the read end of the pipe immediately, so the child's first
/// write gets `BrokenPipe` — the deterministic form of `… | head -5`
/// followed by the consumer exiting.
fn spawn_with_closed_pipes(
    dir: &TempDir,
    args: &[&str],
    close_stderr: bool,
) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_pir"));
    command
        .current_dir(&dir.0)
        .args(args)
        .env("PIR_AGENT_DIR", dir.0.join("agent"))
        .env("HOME", &dir.0)
        .env("USERPROFILE", &dir.0)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("pir binary should start");
    // Closing the parent's read handles is what a downstream `head`/`true`
    // does when it exits.
    drop(child.stdout.take());
    if close_stderr {
        drop(child.stderr.take());
    }
    let output = child.wait_with_output().expect("wait for pir");
    assert!(
        !dir.0.join("agent").join("crashes.json").exists(),
        "a closed pipe must never be recorded as a crash (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn json_mode_closed_stdout_exits_zero_without_crash_record() {
    // The empty JSON print writes the session header first (upstream
    // print-mode.ts:122-127). Closing stdout at spawn makes that write fail
    // with EPIPE; the process must exit 0, not panic and leave a crash log.
    let temp = TempDir::new("closed-pipe-json-empty");
    let output = spawn_with_closed_pipes(&temp, &["--mode", "json"], true);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn print_json_closed_stdout_does_not_panic_or_record_a_crash() {
    let port = spawn_closed_pipe_mock();
    let temp = TempDir::new("closed-pipe-json");
    write_closed_pipe_agent(&temp, port);
    // stdout closed, stderr kept open so the test can prove no panic text
    // was emitted by the old print-failure path.
    let output = spawn_with_closed_pipes(
        &temp,
        &[
            "print",
            "hello mock",
            "--no-session",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
        false,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("panicked") && !stderr.contains("failed printing"),
        "closed stdout must not panic: {stderr}"
    );
}

#[test]
fn print_text_mode_closed_stdout_exits_zero_without_crash_record() {
    let port = spawn_closed_pipe_mock();
    let temp = TempDir::new("closed-pipe-text");
    write_closed_pipe_agent(&temp, port);
    let output = spawn_with_closed_pipes(
        &temp,
        &[
            "print",
            "hello mock",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
        true,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// `pir print @file` end-to-end (the provider request proves the injection)
// ---------------------------------------------------------------------------

/// A loopback OpenAI-compatible SSE endpoint that records every request body.
fn spawn_capturing_mock() -> (u16, Arc<Mutex<Vec<Vec<u8>>>>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let port = listener.local_addr().expect("mock addr").port();
    let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break Some(index + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buf[..read]),
                }
            }
            sink.lock().expect("capture lock").push(
                request[header_end..]
                    .get(..content_length)
                    .unwrap_or(&request[header_end..])
                    .to_vec(),
            );
            let delta = serde_json::json!({"role":"assistant","content":"hello mock"});
            let chunk = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            let done = serde_json::json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"mock-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            let events = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                events.len(),
                events
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (port, captured)
}

fn run_print_subcommand(dir: &TempDir, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(&dir.0)
        .args(args)
        .env("PIR_AGENT_DIR", dir.0.join("agent"))
        .env("HOME", &dir.0)
        .env("USERPROFILE", &dir.0)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run pir print")
}

/// [`run_print_subcommand`] with bytes on stdin (the piped-stdin shape).
fn run_print_subcommand_with_stdin(
    dir: &TempDir,
    args: &[&str],
    stdin: &str,
) -> std::process::Output {
    use std::io::Write as _;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(&dir.0)
        .args(args)
        .env("PIR_AGENT_DIR", dir.0.join("agent"))
        .env("HOME", &dir.0)
        .env("USERPROFILE", &dir.0)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn pir print");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for pir print")
}

/// `--mode json` stdout must carry the terminal `agent_settled` frame
/// (PIR-BIN-027): upstream's print sink (`session.subscribe`, print-mode.ts
/// 108-112) streams every session event including `_emitAgentSettled`'s
/// (agent-session.ts:1085), so the JSON stream ends
/// `... agent_end, agent_settled` — the same settle boundary the RPC host
/// forwards (`SessionEvent::AgentSettled` → stdout, rpc.rs) and the boundary
/// stdout consumers wait on. Before the fix the print host routed the settle
/// event to plugin faces only (`dispatch_print_agent_settled`), so the JSON
/// stdout stream ended at `agent_end` and a consumer waiting for settlement
/// could only fall back to process exit.
#[test]
fn print_json_stream_carries_the_agent_settled_frame() {
    let (port, _captured) = spawn_capturing_mock();
    let temp = TempDir::new("json-agent-settled-e2e");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hello mock",
            "--no-session",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .collect();
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    let agent_end = types
        .iter()
        .rposition(|kind| *kind == "agent_end")
        .expect("the run must emit agent_end before settling");
    assert_eq!(
        types.last().copied(),
        Some("agent_settled"),
        "the JSON stdout stream must end at agent_settled (upstream order): {stdout}"
    );
    assert_eq!(
        types[agent_end + 1..],
        ["agent_settled"],
        "exactly one settle frame directly after agent_end: {types:?}"
    );
    let settle_event = events.last().expect("at least one frame was parsed");
    assert_eq!(settle_event["type"], "agent_settled");
    assert_eq!(
        settle_event["aborted"], false,
        "an un-aborted run settles with aborted:false (agent-session.ts:203)"
    );
}

/// `pir print "@notes.txt"` (text and `--mode json`) must send the file body —
/// not the literal reference — in the first provider request, exactly like
/// the bare `pir @notes.txt` entry shape.
#[test]
fn print_subcommand_injects_at_file_into_request_body() {
    let marker = "ATFILE-REQUEST-MARKER-512";
    let second = "ATFILE-SECOND-MARKER";
    for json in [false, true] {
        let (port, captured) = spawn_capturing_mock();
        let temp = TempDir::new(if json {
            "at-file-e2e-json"
        } else {
            "at-file-e2e-text"
        });
        write_closed_pipe_agent(&temp, port);
        std::fs::write(temp.0.join("notes.txt"), format!("{marker}\n")).expect("write notes file");
        std::fs::write(temp.0.join("extra.txt"), format!("{second}\n")).expect("write extra file");
        let mut args = vec![
            "print",
            "@notes.txt @extra.txt",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ];
        if json {
            args.extend_from_slice(&["--mode", "json"]);
        }
        let output = run_print_subcommand(&temp, &args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "json={json} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bodies = captured.lock().expect("capture lock");
        let body = bodies.first().expect("the provider must be called once");
        let body = String::from_utf8_lossy(body);
        assert!(
            body.contains(marker),
            "json={json}: the first @file body must reach the provider request"
        );
        assert!(
            body.contains(second),
            "json={json}: the second @file body must reach the provider request"
        );
        assert!(
            !body.contains("@notes.txt") && !body.contains("@extra.txt"),
            "json={json}: literal @references must not reach the provider request"
        );
    }
}

/// PIR-BIN-060: pi's `openai-responses` request always carries
/// `prompt_cache_key` (from the session id) and `max_output_tokens` (from
/// `buildBaseOptions`' resolved budget). Upstream sends both on a one-shot
/// `--no-session` run too: its in-memory `SessionManager` mints an id
/// (`session-manager.ts:1061`) and the SDK hands it to every request
/// (`sdk.ts:427`); the adapter emits
/// `prompt_cache_key: clampOpenAIPromptCacheKey(options?.sessionId)` and
/// `max_output_tokens` when `options.maxTokens` is set
/// (`openai-responses.ts:363-375`), which `buildBaseOptions` always fills
/// (`simple-options.ts:78-84`).
#[test]
fn print_responses_body_carries_prompt_cache_key_and_max_output_tokens() {
    let (port, captured) = spawn_capturing_responses_mock();
    let temp = TempDir::new("responses-body-e2e");
    write_responses_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "first prompt",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one provider request for the one prompt");
    let one_shot: serde_json::Value =
        serde_json::from_slice(&bodies[0]).expect("responses body is JSON");

    // The model's declared maxTokens reaches the wire (pi: 4096).
    assert_eq!(
        one_shot["max_output_tokens"],
        serde_json::json!(4096),
        "max_output_tokens comes from the model budget: {one_shot}"
    );
    // A `--no-session` run mints an in-memory session id, like upstream.
    let minted_key = one_shot["prompt_cache_key"]
        .as_str()
        .expect("prompt_cache_key must be present on a one-shot run");
    assert!(
        !minted_key.is_empty(),
        "the cache key is the minted session id"
    );
    // pi's exact field set for this request shape (the issue's expected keys):
    // `{model,input,stream,prompt_cache_key,store,max_output_tokens,tools}`.
    let mut keys: Vec<&str> = one_shot
        .as_object()
        .expect("object body")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "input",
            "max_output_tokens",
            "model",
            "prompt_cache_key",
            "store",
            "stream",
            "tools",
        ],
        "the responses body must carry exactly pi's request fields"
    );
    // Release the capture lock: the mock thread takes it before answering the
    // next request, so holding it across the second run would deadlock until
    // the client's idle timeout.
    drop(bodies);

    // A persisted print session sends ITS id, not the ephemeral fallback.
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "persisted",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    let persisted: serde_json::Value =
        serde_json::from_slice(&bodies[1]).expect("persisted responses body is JSON");
    let stored_key = persisted["prompt_cache_key"]
        .as_str()
        .expect("persisted runs send the stored session id");
    assert!(!stored_key.is_empty());
    assert_ne!(
        stored_key, minted_key,
        "a persisted run must use its stored id, not a minted one"
    );
    assert_eq!(persisted["max_output_tokens"], serde_json::json!(4096));
}

/// A missing `@file` is the same hard error as the argv path: exit 1, a
/// `File not found:` diagnostic, and no provider request.
#[test]
fn print_subcommand_missing_at_file_exits_nonzero_without_a_request() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-file-e2e-missing");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "@missing.txt",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("File not found:"), "stderr: {stderr}");
    assert!(stderr.contains("missing.txt"), "stderr: {stderr}");
    assert!(
        captured.lock().expect("capture lock").is_empty(),
        "a missing file must fail before any provider request"
    );
}

/// Ordinary text containing `@` (e.g. an email address) stays literal.
#[test]
fn print_subcommand_leaves_plain_at_text_in_request_body() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-file-e2e-plain");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "contact user@example.com about the release",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    let body = bodies.first().expect("the provider must be called once");
    let body = String::from_utf8_lossy(body);
    assert!(
        body.contains("contact user@example.com about the release"),
        "ordinary @ text must stay literal in the request"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-031: `@` semantics in the print path
//
// Contract, measured against upstream pi 1.4.0
// (`node …/cli.js --print "@missing.txt"` → `Error: File not found: <abs>`,
// exit 1):
//   (a) an `@` inside prose is untouched — a token that does not START with
//       `@`, and a handle-shaped `@`-token (`@alice@example.com`), reach the
//       model verbatim;
//   (b) a token that STARTS with `@` and names a file is a file reference and
//       its content is inlined;
//   (c) a file reference to a missing/unreadable file is a loud ERROR with
//       pi's message shape (`File not found: <absolute path>`, exit 1, no
//       provider request).
//
// The defect: the print subcommand's inline scanner treated any
// `@`-prefixed token with a dot-bearing remainder as a path, so an e-mail
// handle became `File not found` and an existing file was silently eaten out
// of the sentence.
// ---------------------------------------------------------------------------

/// (a) Prose `@`-handles reach the model verbatim on every print spelling.
///
/// The issue's exact repro: `pir print "cc @alice@example.com about it"` used
/// to exit 1 with `File not found: …\alice@example.com`. Upstream's mock log
/// for the same message carries it unchanged.
#[test]
fn print_subcommand_leaves_handle_shaped_at_tokens_verbatim() {
    let bodies_seen = |prompt: &str, label: &str| {
        let (port, captured) = spawn_capturing_mock();
        let temp = TempDir::new(label);
        write_closed_pipe_agent(&temp, port);
        let output = run_print_subcommand(
            &temp,
            &[
                "print",
                prompt,
                "--no-session",
                "--provider",
                "mock",
                "--model",
                "mock-model",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{prompt}: stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bodies = captured.lock().expect("capture lock");
        assert_eq!(bodies.len(), 1, "{prompt}: exactly one provider request");
        String::from_utf8_lossy(bodies.first().expect("one body")).into_owned()
    };

    // The issue's repro string plus other handle-shaped prose. Each token
    // starts with `@` but has no path separator and no file extension, so the
    // path-shape rule keeps it as text.
    for (prompt, label) in [
        ("cc @alice@example.com about it", "at-prose-email"),
        (
            "email @bob.smith@corp.example now",
            "at-prose-dotted-handle",
        ),
        ("follow @pi for updates", "at-prose-word-handle"),
        ("try @v2.0 next", "at-prose-version"),
    ] {
        let body = bodies_seen(prompt, label);
        assert!(
            body.contains(prompt),
            "{prompt}: the prose must reach the provider verbatim, got: {body}"
        );
        assert!(
            !body.contains("<file name="),
            "{prompt}: a handle-shaped token must never inline a file"
        );
    }
}

/// (a) The same prose on the piped-stdin shape (measured: the scanner also ran
/// there) and on the top-level `--print` shape, so the rule is spelling-blind.
#[test]
fn print_prose_at_tokens_are_verbatim_on_stdin_and_the_top_level_form() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-prose-stdin");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand_with_stdin(
        &temp,
        &[
            "print",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
        "cc @alice@example.com about it\n",
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdin stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = {
        let bodies = captured.lock().expect("capture lock");
        assert_eq!(bodies.len(), 1, "exactly one provider request");
        String::from_utf8_lossy(bodies.first().expect("one body")).into_owned()
    };
    assert!(
        body.contains("cc @alice@example.com about it"),
        "piped stdin prose must stay literal: {body}"
    );

    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-prose-top-level");
    write_closed_pipe_agent(&temp, port);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(&temp.0)
        .args([
            "--print",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "cc @alice@example.com about it",
        ])
        .env("PIR_AGENT_DIR", temp.0.join("agent"))
        .env("HOME", &temp.0)
        .env("USERPROFILE", &temp.0)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run pir --print");
    assert_eq!(
        output.status.code(),
        Some(0),
        "top-level stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = {
        let bodies = captured.lock().expect("capture lock");
        assert_eq!(bodies.len(), 1, "exactly one provider request");
        String::from_utf8_lossy(bodies.first().expect("one body")).into_owned()
    };
    assert!(
        body.contains("cc @alice@example.com about it"),
        "top-level prose must stay literal: {body}"
    );
}

/// (b) A token that STARTS with `@` names a file: its content is inlined and
/// the token leaves the sentence (the contract, unchanged by PIR-BIN-031).
#[test]
fn print_at_file_tokens_still_inline_their_content() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-inline-contract");
    write_closed_pipe_agent(&temp, port);
    let notes = temp.0.join("sample.txt");
    std::fs::write(&notes, "INLINE-CONTRACT-BODY\n").expect("write sample");
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "look at @sample.txt now",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = {
        let bodies = captured.lock().expect("capture lock");
        assert_eq!(bodies.len(), 1, "exactly one provider request");
        String::from_utf8_lossy(bodies.first().expect("one body")).into_owned()
    };
    assert!(
        body.contains("INLINE-CONTRACT-BODY"),
        "an existing @file must be inlined: {body}"
    );
    // The wire body is JSON, so a Windows path arrives with escaped
    // backslashes; assert the `<file name="...sample.txt">` envelope by its
    // basename (the unit-level tests pin the absolute path shape).
    assert!(
        body.contains("<file name=\\\"") && body.contains("sample.txt\\\">"),
        "the file block carries the file name: {body}"
    );
}

/// (b) A bare `@path` argument (the `whole_prompt_files` form, where the
/// prompt is nothing but `@`-tokens) still inlines, and a handle-shaped token
/// that DOES name an existing file is still a reference — the prose rule never
/// overrides the filesystem.
#[test]
fn print_at_file_reference_rule_covers_bare_args_and_on_disk_handles() {
    let dir = TempDir::new("at-inline-shapes");
    let plain = dir.0.join("a.txt");
    std::fs::write(&plain, "AAA").expect("write a");
    let handle = dir.0.join("weird@name.txt");
    std::fs::write(&handle, "HANDLE-FILE").expect("write handle file");

    let (expanded, images) = expand_prompt_file_args("@a.txt", &dir.0).expect("bare @file inlines");
    assert!(
        expanded.contains(&format!("<file name=\"{}\">", plain.display())),
        "{expanded}"
    );
    assert!(images.is_empty());

    // `@` inside a token is prose UNLESS the named file exists.
    let (expanded, images) =
        expand_prompt_file_args(&format!("summarize @{} please", handle.display()), &dir.0)
            .expect("an on-disk handle-shaped path is a reference");
    assert!(
        expanded.contains("HANDLE-FILE"),
        "an existing file always inlines: {expanded}"
    );
    assert!(images.is_empty());
}

/// (c) A file reference to a MISSING file is a loud error with pi's shape.
///
/// Measured upstream (`prod/build/base` parity run):
/// `Error: File not found: <absolute path>` on stderr, exit 1, no request.
#[test]
fn print_missing_at_file_is_a_loud_pi_shaped_error() {
    for (argv_prompt, label) in [
        ("@missing.txt", "at-error-bare"),
        ("read @missing.txt carefully", "at-error-prose-shape"),
        ("@missing.txt @also-missing.txt", "at-error-list"),
    ] {
        let (port, captured) = spawn_capturing_mock();
        let temp = TempDir::new(label);
        write_closed_pipe_agent(&temp, port);
        let output = run_print_subcommand(
            &temp,
            &[
                "print",
                argv_prompt,
                "--no-session",
                "--provider",
                "mock",
                "--model",
                "mock-model",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{argv_prompt}: a missing reference must exit 1, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        // pi's exact shape: `Error: File not found: <absolute path>`.
        assert!(
            stderr.contains("Error: File not found: "),
            "{argv_prompt}: pi-shaped diagnostic, got: {stderr}"
        );
        assert!(
            stderr.contains(&temp.0.display().to_string()),
            "{argv_prompt}: the message carries the absolute path, got: {stderr}"
        );
        assert!(
            stderr.to_ascii_lowercase().contains("missing.txt"),
            "{argv_prompt}: the message names the reference, got: {stderr}"
        );
        assert!(
            captured.lock().expect("capture lock").is_empty(),
            "{argv_prompt}: a missing file must fail before any provider request"
        );
    }
}

/// (c) The same error on the piped-stdin shape, whose text the scanner also
/// reads (upstream: stdin is a message, so its `@`-tokens stay literal — but
/// pir's documented stdin contract is the same prompt-expansion rule, so a
/// missing reference is loud there too, matching the argv shape).
#[test]
fn print_missing_at_file_on_stdin_is_a_loud_error() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("at-error-stdin");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand_with_stdin(
        &temp,
        &[
            "print",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
        "read @missing.txt\n",
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Error: File not found: "),
        "pi-shaped diagnostic, got: {stderr}"
    );
    assert!(
        captured.lock().expect("capture lock").is_empty(),
        "no provider request for a missing stdin reference"
    );
}

/// The path-shape rule in one place: `@` inside a token and handle-shaped
/// remainders are prose, path-shaped tokens are references (existing or not).
#[test]
fn expand_prompt_file_args_distinguishes_handles_from_paths() {
    let dir = TempDir::new("at-handle-shape");

    // Handles: no path separator, no alphabetic extension -> prose. Verbatim,
    // no error, no attachment.
    for prompt in [
        "cc @alice@example.com about it",
        "email @bob.smith@corp.example",
        "follow @pi for updates",
        "try @v2.0 next",
    ] {
        let (expanded, images) = expand_prompt_file_args(prompt, &dir.0)
            .unwrap_or_else(|error| panic!("{prompt}: must stay prose, got {error}"));
        assert_eq!(expanded, prompt, "{prompt}: text must be byte-identical");
        assert!(images.is_empty());
    }

    // `@` inside a token that does not START with `@` is prose punctuation
    // (`user@example.com`, `(@home)`, `a@b`), the pre-existing rule.
    let plain = "contact user@example.com or ops@example.org about (@home), a@b";
    let (expanded, images) =
        expand_prompt_file_args(plain, &dir.0).expect("mid-token @ stays plain");
    assert_eq!(expanded, plain);
    assert!(images.is_empty());

    // Path shapes: references, and a missing one is the loud error.
    for prompt in [
        "read @missing.txt",
        "read @./missing.txt",
        "read @sub/missing.txt",
        "read @notes.csv",
    ] {
        let error = expand_prompt_file_args(prompt, &dir.0)
            .expect_err("a path-shaped token must be a reference");
        assert!(
            error.to_string().contains("File not found:"),
            "{prompt}: {error}"
        );
    }
}

#[test]
fn expand_prompt_file_args_accepts_quotes_around_the_whole_token() {
    let dir = TempDir::new("at-file-whole-quote");
    let path = dir.0.join("my notes.txt");
    std::fs::write(&path, "WHOLE").expect("write spaced path");

    // Shell-style quoting around the whole `@path` token must resolve the
    // same as `@"path"` (both shapes occur after argv quoting is stripped).
    for prompt in ["\"@my notes.txt\" summarize", "'@my notes.txt' summarize"] {
        let (expanded, images) =
            expand_prompt_file_args(prompt, &dir.0).expect("expand whole-token quote");
        assert_eq!(
            expanded,
            format!(
                "<file name=\"{}\">\nWHOLE\n</file>\nsummarize",
                path.display()
            ),
            "prompt: {prompt}"
        );
        assert!(images.is_empty());
    }
}

#[test]
fn expand_prompt_file_args_resolves_relative_paths_and_reports_absolute_missing_names() {
    let dir = TempDir::new("at-file-relative");
    let nested = dir.0.join("nested dir");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    let path = nested.join("notes.txt");
    std::fs::write(&path, "RELATIVE").expect("write nested");
    std::fs::write(dir.0.join("plain.txt"), "PLAIN").expect("write plain");

    for prompt in [
        "@./plain.txt explain",
        "@nested\\ dir/notes.txt explain",
        "\"@nested dir/notes.txt\" explain",
    ] {
        let (expanded, images) =
            expand_prompt_file_args(prompt, &dir.0).expect("expand relative path");
        assert!(
            expanded.contains("</file>\nexplain"),
            "{prompt}: {expanded}"
        );
        assert!(images.is_empty());
    }

    let missing = expand_prompt_file_args("\"@nested dir/missing.txt\"", &dir.0)
        .expect_err("missing quoted path is a hard error");
    assert!(missing.to_string().contains("File not found:"), "{missing}");
    assert!(missing.to_string().contains("missing.txt"), "{missing}");
}

#[test]
fn expand_prompt_file_args_attaches_image_references_with_mime() {
    let dir = TempDir::new("at-file-image");
    let png = dir.0.join("shot.png");
    let bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-body".to_vec();
    std::fs::write(&png, &bytes).expect("write png");

    let (expanded, images) =
        expand_prompt_file_args("describe @shot.png", &dir.0).expect("expand image ref");
    assert!(expanded.contains(&format!("<file name=\"{}\"></file>", png.display())));
    assert!(expanded.ends_with("describe"), "{expanded}");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(images[0].data, base64_of(&bytes));
}

// ---------------------------------------------------------------------------
// PIR-BIN-028 regression: the shared settings-compaction resolver is what
// EVERY AgentSession host (print / rpc / TUI / server) must apply. The old
// bug: only print resolved `settings.compaction`; the RPC/TUI/server
// factories hard-coded `CompactionConfig::default()`, so an
// agent-dir settings.json with a small `keepRecentTokens` was ignored and a
// manual `/compact` answered "nothing to compact (session too small)".
// ---------------------------------------------------------------------------

#[test]
fn settings_compaction_config_honors_small_keep_recent_window() {
    // The A/B S5b-r2 shape: three padded prompts (~485 tokens each), settings
    // keepRecentTokens 450 → the resolver must carry the setting through so
    // the cut covers the older messages instead of refusing.
    let settings = settings_from_json(serde_json::json!({
        "compaction": { "enabled": true, "reserveTokens": 1500, "keepRecentTokens": 450 }
    }));
    let config = settings_compaction_config(&settings, &test_model())
        .expect("compaction enabled with the S5b-r2 settings");
    assert_eq!(config.reserve_tokens, 1_500);
    assert_eq!(config.keep_recent_tokens, 450);
    // The old hard-coded defaults must NOT leak through.
    assert_ne!(config.keep_recent_tokens, 20_000);
    assert_ne!(config.reserve_tokens, 16_384);
}

#[test]
fn settings_compaction_config_model_override_beats_ordinary_setting() {
    // Upstream getCompactionTokenSetting: modelOverrides["provider/id"] wins
    // per field; the ordinary setting covers the rest.
    let settings = settings_from_json(serde_json::json!({
        "compaction": {
            "enabled": true,
            "reserveTokens": 2_000,
            "keepRecentTokens": 450,
            "modelOverrides": {
                "test/test-model": { "keepRecentTokens": 900 }
            }
        }
    }));
    let config = settings_compaction_config(&settings, &test_model()).expect("compaction enabled");
    assert_eq!(config.keep_recent_tokens, 900);
    assert_eq!(config.reserve_tokens, 2_000);
}

// ---------------------------------------------------------------------------
// PIR-BIN-165: text mode writes stdout only when the final assistant had a
// text block. A tool-call-only turn must not emit a bare newline.
// ---------------------------------------------------------------------------

/// Provider that returns one terminal assistant message with the given content.
struct FinalContentProvider {
    model: Model,
    content: Vec<ContentBlock>,
}

impl Provider for FinalContentProvider {
    fn id(&self) -> &str {
        &self.model.provider
    }
    fn name(&self) -> &str {
        "final-content provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: self.content.clone(),
                stop_reason: StopReason::Stop,
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// Drive one real `run_print_with_environment` prompt, returning whether the
/// host would write a stdout line and the exact text it would write.
async fn print_stdout_shape(content: Vec<ContentBlock>) -> (bool, String) {
    let temp = TempDir::new("print-stdout-shape");
    let model = test_model();
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(FinalContentProvider {
        model: model.clone(),
        content,
    }));
    let settings = Settings::default();
    let session_dir = temp.0.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("create sessions dir");
    let config = Config {
        session_dir: session_dir.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let options = PrintOptions {
        prompt: "hi".into(),
        additional_messages: Vec::new(),
        mode: OutputMode::Text,
        session: SessionPlan::New { id: None },
        no_context_files: true,
        cli_provider: Some("test".into()),
        cli_model: Some("test-model".into()),
        cli_thinking: None,
        api_key_override: Some("test-key".into()),
        model_patterns: None,
        session_name: None,
        system_prompt_override: None,
        append_system_prompt: Vec::new(),
        settings_default_tools: None,
        cli_tools: Vec::new(),
        cli_exclude_tools: Vec::new(),
        no_tools: true,
        no_builtin_tools: true,
        is_continuing: false,
        resources: ResourcePathOptions {
            no_skills: true,
            no_prompt_templates: true,
            ..ResourcePathOptions::default()
        },
        images: Vec::new(),
    };
    let outcome = run_print_with_environment(
        options,
        &config,
        &[],
        temp.0.clone(),
        PiEnvironment {
            registry,
            models: vec![model],
            api_keys: BTreeMap::from([("test".into(), "test-key".into())]),
            settings,
        },
    )
    .await
    .expect("run_print");
    (outcome.emit_stdout_line, outcome.text)
}

#[tokio::test]
async fn text_print_with_no_text_block_writes_no_stdout_line() {
    // A thinking-only final assistant: no text block, no tool call to execute,
    // so the run terminates after one prompt. Upstream writes no stdout line.
    let thinking = ContentBlock::Thinking(ThinkingContent {
        thinking: "internal only".into(),
        thinking_signature: None,
        redacted: false,
    });
    let (emit, text) = print_stdout_shape(vec![thinking]).await;
    assert!(
        !emit,
        "a thinking-only assistant must not write a stdout line"
    );
    assert!(text.is_empty());
}

#[tokio::test]
async fn text_print_with_an_empty_text_block_writes_one_newline() {
    let empty = ContentBlock::Text(TextContent {
        text: String::new(),
        text_signature: None,
    });
    let (emit, text) = print_stdout_shape(vec![empty]).await;
    assert!(emit, "a real (empty) text block still writes its newline");
    assert!(text.is_empty());
}

#[tokio::test]
async fn text_print_with_visible_text_writes_the_text() {
    let (emit, text) = print_stdout_shape(vec![ContentBlock::Text(TextContent {
        text: "hello".into(),
        text_signature: None,
    })])
    .await;
    assert!(emit);
    assert_eq!(text, "hello");
}

// ---------------------------------------------------------------------------
// PIR-BIN-057: print installs `settings.retry.provider.*` on its requests
// ---------------------------------------------------------------------------

/// Records the transport knobs of every provider request. The real
/// `run_print_with_environment` pipeline is driven (production deps assembly),
/// so reverting the wiring makes the assertions fail even though the fake
/// provider never goes on the wire.
struct RetryKnobRecorder {
    model: Model,
    seen: Arc<Mutex<Vec<StreamOptions>>>,
    calls: Arc<AtomicUsize>,
}

impl Provider for RetryKnobRecorder {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "retry knob recorder"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(options);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "RETRY_KNOB_REPLY".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// Run ONE print prompt over a recording provider with `settings`, returning
/// the `StreamOptions` the prompt request carried.
async fn print_prompt_stream_options(settings_json: &str) -> StreamOptions {
    let temp = TempDir::new("print-provider-retry");
    let model = test_model();
    let seen: Arc<Mutex<Vec<StreamOptions>>> = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));

    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(RetryKnobRecorder {
        model: model.clone(),
        seen: Arc::clone(&seen),
        calls: Arc::clone(&calls),
    }));

    let settings: Settings =
        serde_json::from_str(settings_json).expect("settings json is a valid Settings value");
    let session_dir = temp.0.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("create sessions dir");
    let config = Config {
        session_dir: session_dir.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let options = PrintOptions {
        prompt: "hi".to_owned(),
        additional_messages: Vec::new(),
        mode: OutputMode::Text,
        session: SessionPlan::New { id: None },
        no_context_files: true,
        cli_provider: Some("test".to_owned()),
        cli_model: Some("test-model".to_owned()),
        cli_thinking: None,
        api_key_override: Some("test-key".to_owned()),
        model_patterns: None,
        session_name: None,
        system_prompt_override: Some("BASE-SYSTEM".to_owned()),
        append_system_prompt: Vec::new(),
        settings_default_tools: None,
        cli_tools: Vec::new(),
        cli_exclude_tools: Vec::new(),
        no_tools: true,
        no_builtin_tools: true,
        is_continuing: false,
        resources: ResourcePathOptions {
            no_skills: true,
            no_prompt_templates: true,
            ..ResourcePathOptions::default()
        },
        images: Vec::new(),
    };

    let outcome = run_print_with_environment(
        options,
        &config,
        &[],
        temp.0.clone(),
        PiEnvironment {
            registry,
            models: vec![model],
            api_keys: BTreeMap::from([("test".to_owned(), "test-key".to_owned())]),
            settings,
        },
    )
    .await
    .expect("run_print");
    assert_eq!(outcome.exit_code, 0);

    let calls = calls.load(Ordering::SeqCst);
    assert_eq!(
        calls, 1,
        "one prompt must send exactly one provider request"
    );
    let options = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop()
        .expect("recorded request");
    options
}

/// `settings.retry.provider.*` must appear on print's prompt request
/// (upstream sdk.ts:341-352 wires it for every request of the session).
#[tokio::test(flavor = "current_thread")]
async fn print_prompt_request_carries_provider_retry_settings() {
    let options = print_prompt_stream_options(
        r#"{ "retry": { "provider": { "maxRetries": 0, "maxRetryDelayMs": 5000, "timeoutMs": 1000 } } }"#,
    )
    .await;
    assert_eq!(
        options.max_retries,
        Some(0),
        "retry.provider.maxRetries must reach print's request"
    );
    assert_eq!(options.max_retry_delay_ms, Some(5_000));
    assert_eq!(options.timeout_ms, Some(1_000));
}

/// Default path: with no `retry.provider` block the request carries the
/// upstream `?? 0` provider budget (`Some(0)`: one provider attempt per turn,
/// the agent-level 2/4/8 s ladder owns transient statuses), while the
/// cap/timeout knobs stay `None` (transport defaults: 60 s cap / no total
/// timeout). A normal (successful) run still gains no extra latency.
#[tokio::test(flavor = "current_thread")]
async fn print_prompt_request_resolves_the_upstream_zero_provider_budget() {
    let options = print_prompt_stream_options("{}").await;
    assert_eq!(options.max_retries, Some(0));
    assert_eq!(options.max_retry_delay_ms, None);
    assert_eq!(options.timeout_ms, None);
}

/// The headless background-replay guard only asks the model to consume a late
/// completion when the run is live, calls are in flight, and the settle cap is
/// not exhausted. Every guard is independently testable.
#[test]
fn should_replay_background_guards() {
    // Normal case: one in-flight call, live run, budget left.
    assert!(should_replay_background(false, false, 1, 1));
    // No background work: never wait.
    assert!(!should_replay_background(false, false, 0, 1));
    // An aborted run must not spawn another model turn.
    assert!(!should_replay_background(true, false, 1, 1));
    // A process termination signal settles immediately.
    assert!(!should_replay_background(false, true, 1, 1));
    // At the continuation cap the host settles rather than replaying.
    assert!(!should_replay_background(
        false,
        false,
        1,
        pir::agent_session::AGENT_BEFORE_SETTLE_CONTINUATION_CAP
    ));
    assert!(!should_replay_background(
        false,
        false,
        1,
        pir::agent_session::AGENT_BEFORE_SETTLE_CONTINUATION_CAP + 1
    ));
}

/// An entry an extension appends from its `session_start` handler must reach
/// `--mode json` — upstream subscribes the print sink BEFORE
/// `bindExtensions` for exactly this reason (`print-mode.ts:82-85`). The
/// print host built its sink after the `session_start` dispatch, so those
/// frames were silently dropped.
#[test]
fn print_json_stream_carries_session_start_entry_appends() {
    let (port, _captured) = spawn_capturing_mock();
    let temp = TempDir::new("json-session-start-entry");
    write_closed_pipe_agent(&temp, port);
    // The extension persists an entry from its session_start handler, before
    // the first prompt exists.
    let ext = temp.0.join("append-on-start.ts");
    std::fs::write(
        &ext,
        r#"export default function (pi) {
	pi.on("session_start", () => {
		pi.appendEntry("startup-marker", { at: "start" });
	});
}
"#,
    )
    .expect("write extension");
    let ext_arg = ext.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hello mock",
            // A real session: `pi.appendEntry` needs a persisted transcript
            // (print's drain reports "the session is not persisted" and drops
            // it under `--no-session` by design).
            "--mode",
            "json",
            "-e",
            ext_arg.as_str(),
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let appended: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .filter(|event| event["type"] == "entry_appended")
        .collect();
    assert!(
        appended
            .iter()
            .any(|event| event["entry"]["customType"] == serde_json::json!("startup-marker")),
        "the session_start appendEntry frame must reach stdout: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-115: a resumed print run announces its system declaration BEFORE
// the user message and records changed sections (`--append-system-prompt`).
// ---------------------------------------------------------------------------

#[test]
fn print_resume_announces_the_system_declaration_first() {
    let port = spawn_closed_pipe_mock();
    let temp = TempDir::new("resume-declaration-order");
    write_closed_pipe_agent(&temp, port);
    let sid = "5b7c9e11-2d34-4c56-8f90-abcdef012345";

    let run = |extra: &[&str]| {
        let mut args = vec![
            "print",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--session-id",
            sid,
        ];
        args.extend_from_slice(extra);
        args.push("hello");
        run_print_subcommand(&temp, &args)
    };
    let first = run(&[]);
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = run(&["--append-system-prompt", "EXTRA RULE"]);
    assert_eq!(
        second.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // Per-run `message_start` roles: the declaration precedes the prompt.
    let roles = |output: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
            .filter(|event| event["type"] == "message_start")
            .filter_map(|event| event["message"]["role"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(
        roles(&second),
        vec!["system", "user", "assistant"],
        "run 2 must announce the declaration before the prompt: {}",
        String::from_utf8_lossy(&second.stdout)
    );

    // The resumed row carries the addendum patch, and the file order is
    // system → user → assistant → system → user → assistant.
    let sessions = temp.0.join("agent").join("sessions");
    let mut path = None;
    let mut stack = vec![sessions];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|ext| ext == "jsonl") {
                path = Some(p);
            }
        }
    }
    let path = path.expect("session file");
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .expect("read session")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let messages: Vec<(String, serde_json::Value)> = rows
        .iter()
        .filter(|row| row["type"] == "message")
        .map(|row| {
            let message = &row["message"];
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                message["sections"].clone(),
            )
        })
        .collect();
    let roles: Vec<&str> = messages.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(
        roles,
        vec!["system", "user", "assistant", "system", "user", "assistant"],
        "the second run's declaration must be appended before its user message: {rows:?}"
    );
    let addendum = &messages[3].1;
    assert!(
        addendum["addendum"]
            .as_str()
            .is_some_and(|text| text.contains("EXTRA RULE")),
        "the resumed declaration records the append-system-prompt patch: {rows:?}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-116: `--no-session` keeps the in-memory conversation across the
// positional prompts (upstream's in-memory SessionManager).
// ---------------------------------------------------------------------------

#[test]
fn no_session_multi_prompt_keeps_the_conversation() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("no-session-multi");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "--mode",
            "json",
            "--no-session",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "first",
            "second",
            "third",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 3, "one request per positional prompt");
    let role_lists: Vec<Vec<String>> = bodies
        .iter()
        .map(|raw| {
            let body: serde_json::Value =
                serde_json::from_slice(raw).expect("request body is JSON");
            body["messages"]
                .as_array()
                .expect("messages array")
                .iter()
                .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .collect();
    assert_eq!(
        role_lists,
        vec![
            vec!["system", "user"],
            vec!["system", "user", "assistant", "user"],
            vec!["system", "user", "assistant", "user", "assistant", "user"],
        ],
        "each positional prompt must continue the in-memory transcript"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-117: the first print request honours the lane's declaration
// narrowing chosen in `before_agent_start` — a fresh print run must declare
// the same small-lane surface RPC and a resumed print declare, not the full
// pre-lane default loadout.
//
// PIR-BIN-120: a handler that explicitly chooses the active set
// (`systemPromptOptions.selectedTools`, or `pi.setActiveTools()` during the
// dispatch) must drive BOTH the request declarations and the prompt, exactly
// like upstream `_prepareRun` applying `_applyToolLoadout(options.selected
// Tools)`. Before the fix the prompt was re-rendered from the edited options
// while the wire kept the lane's original names (prompt 2 vs wire 5).
// ---------------------------------------------------------------------------

/// First provider request's declared tool names, sorted.
fn request_tool_names(raw: &[u8]) -> Vec<String> {
    let body: serde_json::Value = serde_json::from_slice(raw).expect("request body is JSON");
    let mut names: Vec<String> = body
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool.get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

/// The `<tools>` bullet names in a request's leading system message, sorted.
fn request_prompt_tool_names(raw: &[u8]) -> Vec<String> {
    let body: serde_json::Value = serde_json::from_slice(raw).expect("request body is JSON");
    let system = body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|message| message["role"].as_str() == Some("system"))
        .expect("the request carries a system message");
    let text = system["content"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            system["content"].as_array().map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
        })
        .unwrap_or_default();
    let Some(start) = text.find("<tools>") else {
        return Vec::new();
    };
    let Some(end) = text[start..].find("</tools>") else {
        return Vec::new();
    };
    let mut names: Vec<String> = text[start..start + end]
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .filter_map(|line| line.split(':').next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The `toolsAdded` names of the first persisted system row, sorted.
fn persisted_declaration_names(temp: &TempDir) -> Vec<String> {
    let sessions = temp.0.join("agent").join("sessions");
    let mut file = None;
    if let Ok(entries) = std::fs::read_dir(&sessions) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Ok(nested) = std::fs::read_dir(&path) {
                    for nested_entry in nested.flatten() {
                        let candidate = nested_entry.path();
                        if candidate.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                            file = Some(candidate);
                        }
                    }
                }
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                file = Some(path);
            }
        }
    }
    let file = file.expect("the print run persists a session file");
    let content = std::fs::read_to_string(&file).expect("read session file");
    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let message = &entry["message"];
        if entry["type"] == "message" && message["role"] == "system" {
            let mut names: Vec<String> = message["toolsAdded"]
                .as_array()
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names.dedup();
            return names;
        }
    }
    Vec::new()
}

#[test]
fn first_print_request_honours_the_lane_declaration() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("lane-declaration");
    write_closed_pipe_agent(&temp, port);
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one prompt, one request");
    let wire = request_tool_names(&bodies[0]);
    let prompt_tools = request_prompt_tool_names(&bodies[0]);

    // The small lane declares `read/bash/edit/write` plus the default `grep`
    // (a default tool since the native-grep change) — never the inspection
    // pair, background controls, todo or subagent. Before PIR-BIN-117 this
    // first request carried all twelve of the pre-lane default loadout.
    for absent in [
        "find",
        "ls",
        "bg_abort",
        "bg_status",
        "todo",
        "subagent",
    ] {
        assert!(
            !wire.iter().any(|name| name == absent),
            "the small lane must not declare `{absent}`: {wire:?}"
        );
        assert!(
            !prompt_tools.iter().any(|name| name == absent),
            "the prompt's <tools> must not list `{absent}`: {prompt_tools:?}"
        );
    }
    for expected in ["read", "bash", "edit", "write", "grep"] {
        assert!(
            wire.iter().any(|name| name == expected),
            "the lane declares `{expected}`: {wire:?}"
        );
        assert!(
            prompt_tools.iter().any(|name| name == expected),
            "the prompt's <tools> lists `{expected}`: {prompt_tools:?}"
        );
    }
    // The prompt and the wire describe ONE surface (PIR-BIN-117's second
    // half): the prompt's bullet list is exactly the wire minus the tools
    // that carry no snippet (the small lane's `send_to_agent`, which the wire
    // declares but the prompt never lists).
    let wire_without_snippetless: Vec<String> = wire
        .iter()
        .filter(|name| name.as_str() != "send_to_agent")
        .cloned()
        .collect();
    assert_eq!(
        prompt_tools, wire_without_snippetless,
        "the prompt's <tools> and the request's tools array must agree"
    );

    // The declaration persisted into the transcript records the SAME narrowed
    // set, so a later resume replays the lane surface.
    assert_eq!(
        persisted_declaration_names(&temp),
        wire,
        "the persisted `toolsAdded` row must record the lane's declaration"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-118: a `before_agent_start` handler that mutates
// `systemPromptOptions` must not re-render the prompt from the PRE-lane
// `hiddenTools` snapshot — the render uses the post-dispatch declaration
// filter, exactly like upstream `_preparePromptAndToolLoadout` overwriting
// `options.hiddenTools` after the handlers ran.
// ---------------------------------------------------------------------------

#[test]
fn before_agent_start_section_mutation_keeps_the_lane_surface() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("lane-options-mutation");
    write_closed_pipe_agent(&temp, port);
    let extension = temp.0.join("ext.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.on("before_agent_start", (event) => {
    event.systemPromptOptions.sections = {
      ...(event.systemPromptOptions.sections || {}),
      memory_brief: "BRIEF-MARKER",
    };
    return undefined;
  });
}
"#,
    )
    .expect("write extension");
    let extension = extension.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "-e",
            &extension,
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one prompt, one request");
    let wire = request_tool_names(&bodies[0]);
    let prompt_tools = request_prompt_tool_names(&bodies[0]);

    // The handler's section mutation must not widen the declaration back to
    // the pre-lane set: the lane still hides these from both the wire and the
    // prompt. `grep` is no longer in this list — it is a default-lane tool
    // since the native-grep change — but it must still be declared exactly
    // once, from the lane, not from the pre-lane snapshot.
    for absent in [
        "find",
        "ls",
        "bg_abort",
        "bg_status",
        "todo",
        "subagent",
    ] {
        assert!(
            !wire.iter().any(|name| name == absent),
            "the lane's wire must not declare `{absent}` after an options mutation: {wire:?}"
        );
        assert!(
            !prompt_tools.iter().any(|name| name == absent),
            "the prompt must not list `{absent}` after an options mutation: {prompt_tools:?}"
        );
    }
    assert!(
        wire.iter().filter(|name| name.as_str() == "grep").count() == 1,
        "the default lane declares `grep` exactly once: {wire:?}"
    );
    assert!(
        prompt_tools.iter().any(|name| name == "grep"),
        "the prompt's <tools> lists `grep` after an options mutation: {prompt_tools:?}"
    );
    let wire_without_snippetless: Vec<String> = wire
        .iter()
        .filter(|name| name.as_str() != "send_to_agent")
        .cloned()
        .collect();
    assert_eq!(
        prompt_tools, wire_without_snippetless,
        "the mutated-options prompt must still describe exactly the wire surface"
    );

    // The handler's contribution itself must survive the re-render.
    let body: serde_json::Value = serde_json::from_slice(&bodies[0]).expect("request JSON");
    let prompt = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"].as_str() == Some("system"))
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    assert!(
        prompt.contains("BRIEF-MARKER"),
        "the handler's `memory_brief` section must reach the prompt: {prompt}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-119: a handler that mutates `systemPromptOptions` must have its
// RENDERED sections recorded as the run's system declaration — otherwise a
// resume replays the pre-dispatch snapshot and silently drops the handler's
// section (a `memory_brief`, in the default `memory` builtin's shape).
// ---------------------------------------------------------------------------

#[test]
fn before_agent_start_section_mutation_is_recorded_in_the_declaration() {
    let (port, _captured) = spawn_capturing_mock();
    let temp = TempDir::new("lane-options-sections");
    write_closed_pipe_agent(&temp, port);
    let extension = temp.0.join("ext.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.on("before_agent_start", (event) => {
    event.systemPromptOptions.sections = {
      ...(event.systemPromptOptions.sections || {}),
      memory_brief: "BRIEF-MARKER",
    };
    return undefined;
  });
}
"#,
    )
    .expect("write extension");
    let extension = extension.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--session-id",
            "sections-declaration",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "-e",
            &extension,
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The `message_start(system)` frame carries the run's declared sections.
    let mut frame_sections: Option<serde_json::Value> = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if event["type"] == "message_start" && event["message"]["role"] == "system" {
            frame_sections = Some(event["message"]["sections"].clone());
            break;
        }
    }
    let frame_sections = frame_sections.expect("the run announces its system declaration");
    assert!(
        frame_sections
            .get("memory_brief")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.contains("BRIEF-MARKER")),
        "the announced declaration must record the handler's section: {frame_sections}"
    );

    // The persisted row replays the same shape.
    let sessions = temp.0.join("agent").join("sessions");
    let mut persisted: Option<serde_json::Value> = None;
    let mut stack = vec![sessions];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                let content = std::fs::read_to_string(&path).expect("read session");
                for line in content.lines() {
                    let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    if entry["type"] == "message" && entry["message"]["role"] == "system" {
                        persisted = Some(entry["message"]["sections"].clone());
                    }
                }
            }
        }
    }
    let persisted = persisted.expect("the run persists its system declaration");
    assert!(
        persisted
            .get("memory_brief")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.contains("BRIEF-MARKER")),
        "the persisted declaration must record the handler's section: {persisted}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-120: a `before_agent_start` handler's explicit active-set choice
// must drive the request declarations as well as the prompt.
// ---------------------------------------------------------------------------

#[test]
fn before_agent_start_selected_tools_edits_the_declaration() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("selected-tools-edit");
    write_closed_pipe_agent(&temp, port);
    let extension = temp.0.join("ext.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.on("before_agent_start", (event) => {
    event.systemPromptOptions.selectedTools = ["read", "edit"];
    return undefined;
  });
}
"#,
    )
    .expect("write extension");
    let extension = extension.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "-e",
            &extension,
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one prompt, one request");
    assert_eq!(
        request_tool_names(&bodies[0]),
        vec!["edit".to_owned(), "read".to_owned()],
        "the request must declare exactly the handler-chosen tools"
    );
    assert_eq!(
        request_prompt_tool_names(&bodies[0]),
        vec!["edit".to_owned(), "read".to_owned()],
        "the prompt must describe exactly the wire surface"
    );
    assert_eq!(
        persisted_declaration_names(&temp),
        vec!["edit".to_owned(), "read".to_owned()],
        "the persisted system declaration must record the same surface"
    );
}

#[test]
fn before_agent_start_set_active_tools_edits_the_declaration() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("set-active-tools-edit");
    write_closed_pipe_agent(&temp, port);
    let extension = temp.0.join("ext.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.on("before_agent_start", () => {
    pi.setActiveTools(["read", "bash"]);
    return undefined;
  });
}
"#,
    )
    .expect("write extension");
    let extension = extension.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "-e",
            &extension,
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one prompt, one request");
    // `pi.setActiveTools()` writes the runtime override store; the print host
    // must apply it to THIS run's loadout (upstream `getActiveToolNames()`),
    // not only to later prompts.
    assert_eq!(
        request_tool_names(&bodies[0]),
        vec!["bash".to_owned(), "read".to_owned()],
        "the request must declare exactly the active-tools override"
    );
    assert_eq!(
        request_prompt_tool_names(&bodies[0]),
        vec!["bash".to_owned(), "read".to_owned()],
        "the prompt must describe exactly the wire surface"
    );
}

#[test]
fn before_agent_start_selected_tools_can_add_an_inactive_tool() {
    let (port, captured) = spawn_capturing_mock();
    let temp = TempDir::new("selected-tools-add");
    write_closed_pipe_agent(&temp, port);
    // Disable the mode/plan builtins: their lane narrowing is a separate,
    // pir-specific declaration filter that would hide `grep` regardless of
    // the handler's choice (covered by the lane tests above). Without it this
    // test isolates the pure handler expansion path.
    std::fs::write(
        temp.0.join("agent").join("settings.json"),
        r#"{"disabledBuiltinExtensions":["mode","plan"]}"#,
    )
    .expect("write settings.json");
    let extension = temp.0.join("ext.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.on("before_agent_start", (event) => {
    // `grep` is inactive by default (the small lane declares a narrower set)
    // but is a registered tool; the handler's explicit choice must switch it
    // ON in both the wire and the prompt.
    event.systemPromptOptions.selectedTools = ["read", "grep"];
    return undefined;
  });
}
"#,
    )
    .expect("write extension");
    let extension = extension.to_string_lossy().into_owned();
    let output = run_print_subcommand(
        &temp,
        &[
            "print",
            "hi",
            "--mode",
            "json",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "-e",
            &extension,
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = captured.lock().expect("capture lock");
    assert_eq!(bodies.len(), 1, "one prompt, one request");
    assert_eq!(
        request_tool_names(&bodies[0]),
        vec!["grep".to_owned(), "read".to_owned()],
        "a handler-selected inactive tool must join the wire declaration"
    );
    assert_eq!(
        request_prompt_tool_names(&bodies[0]),
        vec!["grep".to_owned(), "read".to_owned()],
        "a handler-selected inactive tool must join the prompt"
    );
}

// ---------------------------------------------------------------------------
// `settings.images.blockImages` (upstream `convertToLlmWithBlockImages`)
// ---------------------------------------------------------------------------

/// Provider that records the transcript each request carries and replies with
/// one terminal text message.
struct BlockImagesRecorder {
    model: Model,
    seen: Arc<Mutex<Vec<Vec<Message>>>>,
}

impl Provider for BlockImagesRecorder {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }
    fn name(&self) -> &str {
        "block images recorder"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
    fn stream(
        &self,
        _model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context.messages.clone());
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: self.model.api.clone(),
                provider: self.model.provider.clone(),
                model: self.model.id.clone(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "ok".to_owned(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

/// One print run with an image attachment, returning the transcript the
/// provider received.
async fn print_transcript_with_block_images(setting: bool) -> Vec<Message> {
    use pir::ai::types::ImageContent;

    let temp = TempDir::new("block-images");
    let model = test_model();
    let seen: Arc<Mutex<Vec<Vec<Message>>>> = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(BlockImagesRecorder {
        model: model.clone(),
        seen: Arc::clone(&seen),
    }));
    let session_dir = temp.0.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("create sessions dir");
    let config = Config {
        session_dir: session_dir.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let settings = if setting {
        print_settings(serde_json::json!({ "images": { "blockImages": true } }))
    } else {
        Settings::default()
    };
    let options = PrintOptions {
        prompt: "look".to_owned(),
        additional_messages: Vec::new(),
        mode: OutputMode::Text,
        session: SessionPlan::New { id: None },
        no_context_files: true,
        cli_provider: Some("test".to_owned()),
        cli_model: Some("test-model".to_owned()),
        cli_thinking: None,
        api_key_override: Some("test-key".to_owned()),
        model_patterns: None,
        session_name: None,
        system_prompt_override: None,
        append_system_prompt: Vec::new(),
        settings_default_tools: None,
        cli_tools: Vec::new(),
        cli_exclude_tools: Vec::new(),
        no_tools: true,
        no_builtin_tools: true,
        is_continuing: false,
        resources: ResourcePathOptions {
            no_skills: true,
            no_prompt_templates: true,
            ..ResourcePathOptions::default()
        },
        images: vec![ImageContent {
            data: "aGVsbG8=".to_owned(),
            mime_type: "image/png".to_owned(),
        }],
    };
    let outcome = run_print_with_environment(
        options,
        &config,
        &[],
        temp.0.clone(),
        PiEnvironment {
            registry,
            models: vec![model],
            api_keys: BTreeMap::from([("test".to_owned(), "test-key".to_owned())]),
            settings,
        },
    )
    .await
    .expect("run_print");
    assert_eq!(outcome.exit_code, 0);
    let captured = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop()
        .expect("one provider request");
    captured
}

/// The print host's request must carry the placeholder instead of the image
/// when `images.blockImages` is on, and the real image when it is off.
#[tokio::test(flavor = "current_thread")]
async fn print_request_honors_images_block_images() {
    let blocked = print_transcript_with_block_images(true).await;
    let user = blocked
        .iter()
        .find_map(|message| match message {
            Message::User(user) => Some(user),
            _ => None,
        })
        .expect("starting user message");
    assert!(
        user.content
            .iter()
            .all(|block| !matches!(block, ContentBlock::Image(_))),
        "blockImages must remove every image block: {:?}",
        user.content
    );
    assert!(
        user.content.iter().any(
            |block| matches!(block, ContentBlock::Text(text) if text.text == "Image reading is disabled.")
        ),
        "blockImages must leave the upstream placeholder: {:?}",
        user.content
    );

    let allowed = print_transcript_with_block_images(false).await;
    let user = allowed
        .iter()
        .find_map(|message| match message {
            Message::User(user) => Some(user),
            _ => None,
        })
        .expect("starting user message");
    assert!(
        user.content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_))),
        "with blockImages off the image must reach the provider: {:?}",
        user.content
    );
}
