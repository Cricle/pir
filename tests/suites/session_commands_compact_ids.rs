//! H12/H13 — `ctx.compact({onComplete,onError})` request settlement.
//!
//! Upstream `ExtensionContext.compact(options)` (extensions/types.ts:314-318)
//! resolves `onComplete`/`onError` from the compaction of THAT call. The
//! pre-fix prelude kept every callback in one unkeyed list and hung the
//! internal settler off the CALLING extension's handler table: a request made
//! from a command ctx (which has no owner extension at all) left the callback
//! pending forever, because the host's `has_handlers` gate skipped the
//! terminal event and nobody ever dispatched the settlement.
//!
//! The fix threads a per-request id through `requestCompact` →
//! `CompactRequest` → the `session_compact`/`session_compact_failed` payload
//! (H12), and `handlerCounts()` advertises a pending callback under both
//! event names so the host dispatches the terminal event with no user
//! handler registered (H13).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::*;
use pir::session_manager::SessionManager;

// ---------------------------------------------------------------------------
// Fixtures (the suite keeps its own copies: shard modules share a binary but
// not each other's `fn` namespace)
// ---------------------------------------------------------------------------

fn fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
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
        context_window: 1_000_000,
        max_tokens: 256,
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

fn text_block(text: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: text.into(),
        text_signature: None,
    })
}

fn assistant(content: Vec<ContentBlock>) -> AssistantMessage {
    AssistantMessage {
        api: "fake".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        content,
        stop_reason: StopReason::Stop,
        timestamp: 1,
        ..Default::default()
    }
}

struct FakeProvider {
    calls: AtomicUsize,
}

impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new("fake key", vec!["FAKE_TEST_KEY".into()])]
    }
    fn stream(
        &self,
        _model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::new();
        // The manual compaction's summarizer request is recognized by its
        // system prompt: answer with a summary, everything else with a reply.
        let body = if context.system_prompt.as_deref()
            == Some(pir::compaction::prompts::SUMMARIZATION_SYSTEM_PROMPT)
        {
            "COMPACTED SUMMARY".to_owned()
        } else {
            format!("reply {index}")
        };
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            assistant(vec![text_block(&body)]),
        ));
        stream
    }
}

fn fake_registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(FakeProvider {
        calls: AtomicUsize::new(0),
    }));
    Arc::new(registry)
}

/// Per-test temp directory removed at the end of the test body.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-compact-ids-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn extension_config(cwd: &std::path::Path) -> pir::extensions::ExtensionConfig {
    pir::extensions::ExtensionConfig {
        cwd: cwd.to_path_buf(),
        mode: "interactive".to_owned(),
        has_ui: false,
        model: Some("fake-model".to_owned()),
        session_id: None,
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    }
}

async fn load_extension(
    temp: &TempDir,
    label: &str,
    source: &str,
) -> pir::extensions::ExtensionHandle {
    let path = temp.0.join(label);
    std::fs::write(&path, source).expect("write extension fixture");
    let handle = pir::extensions::ExtensionHandle::start(extension_config(&temp.0))
        .expect("start extension runtime");
    let loaded = handle
        .load(std::slice::from_ref(&path))
        .await
        .expect("load extension fixture");
    assert!(loaded.errors.is_empty(), "load errors: {:?}", loaded.errors);
    handle
}

/// A persisted session with manual compaction enabled; the big context
/// window keeps the threshold hook idle so only the explicit request cuts.
fn session_agent(temp: &TempDir, handle: pir::extensions::ExtensionHandle) -> Arc<AgentSession> {
    let session = SessionManager::create(".", &temp.0).expect("create session");
    Arc::new(AgentSession::new(AgentSessionConfig {
        performance: Default::default(),
        provider_registry: fake_registry(),
        model: fake_model(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: pir::agent::tool_execution::ToolRegistry::new(),
        session: Some(session),
        compaction: Some(pir::compaction::CompactionConfig {
            enabled: true,
            reserve_tokens: 1,
            keep_recent_tokens: 8,
        }),
        max_turns: 4,
        system_prompt: None,
        cwd: Some(temp.0.clone()),
        event_stream: None,
        extensions: Some(handle),
        tool_selection: None,
        phone_child: None,
    }))
}

fn silent() -> pir::agent_session::EventHandler {
    Arc::new(|_| {})
}

async fn seed_two_turns(agent: &Arc<AgentSession>) {
    agent
        .prompt(&format!("u-{}", "x".repeat(400)), silent())
        .await
        .expect("seed prompt");
    agent
        .prompt(&format!("u-{}", "y".repeat(400)), silent())
        .await
        .expect("seed prompt 2");
}

/// Wait until the fixture's recorded callback state leaves "pending".
async fn await_settlement(
    handle: &pir::extensions::ExtensionHandle,
    label: &str,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let state = handle
            .eval_json("JSON.stringify(globalThis.__compact_state ?? null)")
            .await
            .expect("probe the callback state");
        if state != serde_json::json!("pending") {
            return state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {label}: the ctx.compact callback never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// Fixtures under test
// ---------------------------------------------------------------------------

/// Calls `ctx.compact` from a COMMAND context and registers NO compaction
/// handler — the pre-fix callback could never settle.
const NO_HANDLER_COMMAND: &str = r#"
export default function (pi) {
    pi.registerCommand("compact-now", {
        handler: async (_args, ctx) => {
            globalThis.__compact_state = "pending";
            ctx.compact({
                onComplete: (result) => {
                    globalThis.__compact_state = "complete:" + (result.summary ?? "");
                },
                onError: (error) => {
                    globalThis.__compact_state = "error:" + String(error.message ?? error);
                },
            });
        },
    });
}
"#;

/// The same request plus a capture handler, so the test can read the
/// `requestId` the host echoed on the event.
const CAPTURE_COMMAND: &str = r#"
export default function (pi) {
    pi.on("session_compact", (event) => {
        globalThis.__seen_request_id = event.requestId ?? null;
    });
    pi.registerCommand("compact-now", {
        handler: async (_args, ctx) => {
            globalThis.__compact_state = "pending";
            ctx.compact({
                onComplete: () => {
                    globalThis.__compact_state = "complete";
                },
                onError: (error) => {
                    globalThis.__compact_state = "error:" + String(error.message ?? error);
                },
            });
        },
    });
}
"#;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ctx_compact_callbacks_settle_with_no_compact_handler_anywhere() {
    let temp = TempDir::new("no-handler");
    let handle = load_extension(&temp, "no_handler.ts", NO_HANDLER_COMMAND).await;
    let agent = session_agent(&temp, handle.clone());
    seed_two_turns(&agent).await;
    agent.push_session_context_for_test().await;

    assert!(
        !handle.has_handlers("session_compact"),
        "the fixture registers no session_compact handler"
    );
    assert!(
        !handle.has_handlers("session_compact_failed"),
        "the fixture registers no session_compact_failed handler"
    );

    let outcome = agent
        .dispatch_plugin_command("compact-now", "")
        .await
        .expect("dispatch the extension command");
    assert!(outcome.ok, "command dispatch succeeded: {outcome:?}");
    // A pending callback advertises synthetic handler counts; the host gate
    // must now answer true for both terminal events even though no user
    // handler exists (the command dispatch refreshes the counts).
    assert!(
        handle.has_handlers("session_compact"),
        "a pending ctx.compact callback must open the dispatch gate"
    );
    assert!(
        handle.has_handlers("session_compact_failed"),
        "the failed-event gate opens too (either settlement resolves the callback)"
    );

    // The host applies the queued CompactRequest on its idle drain.
    agent.apply_pending_extension_notifications().await;
    let state = await_settlement(&handle, "the no-handler callback").await;
    assert_eq!(
        state,
        serde_json::json!("complete:COMPACTED SUMMARY"),
        "onComplete resolved the request (with the summarizer's result) without any registered compact handler"
    );
    assert!(
        !agent.is_compacting(),
        "the compaction released the session claim"
    );
    // Settlement retires the synthetic advertisement.
    assert!(
        !handle.has_handlers("session_compact"),
        "settling the last pending callback must retire the synthetic counts"
    );
}

#[tokio::test]
async fn ctx_compact_settlement_is_keyed_by_request_id() {
    let temp = TempDir::new("request-id");
    let handle = load_extension(&temp, "capture.ts", CAPTURE_COMMAND).await;
    let agent = session_agent(&temp, handle.clone());
    seed_two_turns(&agent).await;
    agent.push_session_context_for_test().await;

    let outcome = agent
        .dispatch_plugin_command("compact-now", "")
        .await
        .expect("dispatch the extension command");
    assert!(outcome.ok, "command dispatch succeeded: {outcome:?}");

    // Deliver an UNRELATED compaction terminal event first: the pending
    // request must survive it (pre-fix, any event spliced the whole list).
    let mut other = serde_json::json!({
        "type": "session_compact",
        "reason": "threshold",
        "requestId": "somebody-else",
        "compaction": { "summary": "NOT-MINE" },
    });
    handle
        .emit("session_compact", &mut other)
        .await
        .expect("dispatch the unrelated event");
    assert_eq!(
        handle
            .eval_json("JSON.stringify(globalThis.__compact_state ?? null)")
            .await
            .expect("probe after the unrelated event"),
        serde_json::json!("pending"),
        "another request's compaction must not settle this callback"
    );

    // The host's own manual compaction carries this request's id and settles
    // the callback end-to-end.
    agent.apply_pending_extension_notifications().await;
    let state = await_settlement(&handle, "the id-carrying callback").await;
    assert_eq!(state, serde_json::json!("complete"), "{state}");

    let seen = handle
        .eval_json("JSON.stringify(globalThis.__seen_request_id ?? null)")
        .await
        .expect("probe the captured request id");
    let request_id = seen.as_str().unwrap_or_default();
    assert!(
        request_id.starts_with("compact-"),
        "the session_compact payload carries the request's id, got {seen}"
    );
}
