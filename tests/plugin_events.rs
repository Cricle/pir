//! Live agent events must reach NATIVE Rust plugins, not only the JS runtime.
//!
//! Regression for the phone review's finding 2: the agent loop dispatched
//! `agent_start`, `agent_end`, `message_*`, and `tool_execution_*` only through
//! `LoopDeps::extensions` (the QuickJS handle), gated on
//! `runtime.has_handlers(event)`. In a builtin-only plan the handle is
//! plan-only (no JS runtime, no handlers), so a Rust plugin such as `phone`
//! observed almost nothing.
//!
//! `LoopDeps::plugin_events` now also fans every loop event out to the unified
//! host's non-JS plugins exactly once (the host's JS adapter is skipped), with
//! the JS face still on its direct handle. These tests pin both shapes:
//!
//! 1. a builtin-only `AgentSession` (plan-only handle, no JS) with a recording
//!    Rust plugin sees the documented event set across one scripted
//!    tool-call turn, once per occurrence (terminal events exactly once);
//! 2. with a JS runtime, the same event reaches the Rust plugin once and each
//!    JS handler once — no double dispatch on either face;
//! 3. the SESSION-level events outside the loop (`queue_update`,
//!    `compaction_start`/`_end`, `auto_retry_start`/`_end`, `status`,
//!    `extension_ui_request`) reach a builtin-only session's native plugin
//!    exactly once with their documented payloads;
//! 4. with a JS runtime, each session-level event reaches the native plugin
//!    once and each JS handler once.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use pir::agent::agent_loop::{
    run_with_options, BoxFuture, EventStreamFn, LoopDeps, LoopOptions, ProviderRequest,
};
use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, ToolContext, ToolRegistry};
use pir::agent::tool_scheduler::{ToolScheduler, ToolSchedulerConfig};
use pir::agent_session::{
    AgentSession, AgentSessionConfig, Disposition, EventHandler, SessionEvent, SharedEventStreamFn,
};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Model, ModelCost,
    ModelCostRates, StopReason, StreamOptions, TerminalReason, TextContent, ThinkingLevel,
    ToolCall,
};
use pir::extensions::Notification;
use pir::extensions::{ExtensionConfig, ExtensionHandle, ExtensionLimits, ExtensionRuntime};
use pir::plugins::{
    AgentPlugin, EventInterest, PluginEvent, PluginEventOutcome, PluginFuture, PluginHost,
    PluginInfo,
};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-plugin-events-{label}-{}-{}",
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

fn extension_config(cwd: &std::path::Path) -> ExtensionConfig {
    ExtensionConfig {
        cwd: cwd.to_path_buf(),
        mode: "headless".to_owned(),
        has_ui: false,
        model: None,
        session_id: None,
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    }
}

fn fake_model() -> Model {
    Model {
        id: "plugin-events-model".into(),
        name: "Plugin events model".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: String::new(),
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
        context_window: 4096,
        max_tokens: 512,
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

fn assistant_text(text: &str, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        api: "test".into(),
        provider: "test".into(),
        model: "plugin-events-model".into(),
        content: vec![text_block(text)],
        stop_reason,
        timestamp: 3,
        ..AssistantMessage::default()
    }
}

fn assistant_with_tool_call() -> AssistantMessage {
    AssistantMessage {
        api: "test".into(),
        provider: "test".into(),
        model: "plugin-events-model".into(),
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: "call-heartbeat".into(),
            name: "heartbeat".into(),
            arguments: BTreeMap::new(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        })],
        stop_reason: StopReason::ToolUse,
        timestamp: 4,
        ..AssistantMessage::default()
    }
}

/// Two scripted provider responses: a tool-call turn followed by a final text
/// turn. Each response streams five events (`start`, `text_start`,
/// `text_delta`, `text_end`, `done`), so `message_update` must be dispatched
/// exactly ten times per run.
fn scripted_batches() -> VecDeque<Vec<AssistantMessageEvent>> {
    let mut empty = assistant_text("", StopReason::Pending);
    empty.content.clear();
    let partial = Arc::new(assistant_text("checking", StopReason::Pending));
    let first = vec![
        AssistantMessageEvent::Start {
            partial: Arc::new(empty.clone()),
        },
        AssistantMessageEvent::TextStart {
            content_index: 0,
            partial: Arc::new(empty.clone()),
        },
        AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "checking".into(),
            partial: Arc::clone(&partial),
        },
        AssistantMessageEvent::TextEnd {
            content_index: 0,
            content: "checking".into(),
            partial,
        },
        AssistantMessageEventStream::done_event(
            TerminalReason::ToolUse,
            assistant_with_tool_call(),
        ),
    ];
    let done = Arc::new(assistant_text("done", StopReason::Stop));
    let second = vec![
        AssistantMessageEvent::Start {
            partial: Arc::new(empty.clone()),
        },
        AssistantMessageEvent::TextStart {
            content_index: 0,
            partial: Arc::new(empty.clone()),
        },
        AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "done".into(),
            partial: Arc::clone(&done),
        },
        AssistantMessageEvent::TextEnd {
            content_index: 0,
            content: "done".into(),
            partial: Arc::clone(&done),
        },
        AssistantMessageEventStream::done_event(TerminalReason::Stop, (*done).clone()),
    ];
    VecDeque::from(vec![first, second])
}

fn stream_from(events: Vec<AssistantMessageEvent>) -> AssistantMessageEventStream {
    let stream = AssistantMessageEventStream::new();
    let sink = stream.clone();
    tokio::spawn(async move {
        for event in events {
            sink.push(event);
        }
    });
    stream
}

fn shared_scripted_stream() -> SharedEventStreamFn {
    let batches = Arc::new(Mutex::new(scripted_batches()));
    Arc::new(move |_request: ProviderRequest| {
        let batch = batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        Box::pin(async move { stream_from(batch) })
    })
}

fn boxed_scripted_stream() -> EventStreamFn {
    let batches = Arc::new(Mutex::new(scripted_batches()));
    Box::new(move |_request: ProviderRequest| {
        let batch = batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        Box::pin(async move { stream_from(batch) })
    })
}

/// Events recorded by the plugin, shared with the test body.
type RecordedEvents = Arc<Mutex<Vec<(String, Value)>>>;

/// A native plugin recording every event it is handed.
struct RecordingPlugin {
    info: PluginInfo,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    full_message_update_content: bool,
}

impl RecordingPlugin {
    fn new() -> (Self, RecordedEvents) {
        Self::with_message_update_content(false)
    }

    /// A recorder whose `message_update` payloads carry the cumulative
    /// `message.content` (the opt-in native parity mode).
    fn with_full_message_update_content() -> (Self, RecordedEvents) {
        Self::with_message_update_content(true)
    }

    fn with_message_update_content(full_message_update_content: bool) -> (Self, RecordedEvents) {
        let events = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                info: PluginInfo::inline("event-recorder"),
                events: Arc::clone(&events),
                full_message_update_content,
            },
            events,
        )
    }
}

impl AgentPlugin for RecordingPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        // The documented phone set is a subset of All; a wildcard keeps the
        // recorder independent of the list under test.
        EventInterest::All
    }

    fn wants_message_update_content(&self) -> bool {
        self.full_message_update_content
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((event.name.to_string(), event.payload.clone()));
            PluginEventOutcome::None
        })
    }
}

/// A tool that emits two live partial-result snapshots (the shell heartbeat
/// shape the `tool_execution_update` seam exists for).
struct HeartbeatTool;

impl AgentTool for HeartbeatTool {
    fn name(&self) -> &'static str {
        "heartbeat"
    }

    fn description(&self) -> &'static str {
        "Emit two live partial snapshots"
    }

    fn parameters(&self) -> Option<Value> {
        Some(json!({ "type": "object" }))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let on_update = ctx.on_update.clone();
        Box::pin(async move {
            if let Some(on_update) = on_update {
                for (index, text) in ["one", "two"].into_iter().enumerate() {
                    on_update(json!({
                        "toolCallId": "call-heartbeat",
                        "toolName": "heartbeat",
                        "index": index,
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
            }
            ToolResult::ok("heartbeat ok")
        })
    }
}

fn heartbeat_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(HeartbeatTool));
    registry
}

fn event_count(events: &[(String, Value)], name: &str) -> usize {
    events.iter().filter(|(event, _)| event == name).count()
}

async fn wait_for_event(events: &Arc<Mutex<Vec<(String, Value)>>>, name: &str, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let count = {
            let events = events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            event_count(&events, name)
        };
        if count >= expected || Instant::now() >= deadline {
            assert_eq!(count, expected, "`{name}` never reached {expected}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// 1. Builtin-only session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn builtin_only_session_delivers_the_documented_event_set_once() {
    let temp = TempDir::new("builtin-only");
    let (recorder, recorded) = RecordingPlugin::new();

    // The production builtin-only shape: a plan-only extension handle (no
    // QuickJS actor, no JS handlers) whose plan names the native phone plugin.
    let plan: Vec<PathBuf> = if pir::plugins::builtin_names().contains(&"phone") {
        vec![PathBuf::from("builtin:phone")]
    } else {
        Vec::new()
    };
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0));
    handle.set_path_plan(plan);
    assert!(!handle.has_js_runtime(), "the plan is builtin-only");

    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("plugin events test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(handle),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(recorder)],
    );

    let handler: EventHandler = Arc::new(|_event| {});
    session
        .prompt("go", handler)
        .await
        .expect("the scripted turn completes");

    // `message_update` is drained by the loop before `message_end`/`agent_end`,
    // so the stream counts are already final. `tool_execution_update` is
    // dispatched fire-and-forget, so wait for both heartbeats.
    wait_for_event(&recorded, "tool_execution_update", 2).await;

    let events = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    // One scripted tool-call turn + the final text turn:
    // - agent_start / agent_end exactly once;
    // - tool_execution_start/end exactly once;
    // - tool_execution_update once per heartbeat (2);
    // - message_update once per stream event (5 + 5);
    // - message_start/message_end once per message: the starting user message
    //   (session-routed), the tool-loadout declaration, the first assistant
    //   message, the tool-result message, and the second assistant message
    //   (= 5). The declaration pair is the loop's own `declareToolChanges`.
    let expected: BTreeMap<&str, usize> = BTreeMap::from([
        ("agent_start", 1),
        ("agent_end", 1),
        ("message_start", 5),
        ("message_update", 10),
        ("message_end", 5),
        ("tool_call", 1),
        ("tool_result", 1),
        ("tool_execution_start", 1),
        ("tool_execution_update", 2),
        ("tool_execution_end", 1),
    ]);
    for (name, count) in &expected {
        assert_eq!(
            event_count(&events, name),
            *count,
            "`{name}` reached the native plugin {count} time(s); recorded: {:?}",
            events
                .iter()
                .map(|(event, _)| event.as_str())
                .collect::<Vec<_>>()
        );
    }

    // Payload parity: the native plugin sees the same wire shapes the JS face
    // documents (`type` plus the event-specific fields).
    let start = events
        .iter()
        .find(|(event, _)| event == "tool_execution_start")
        .map(|(_, payload)| payload)
        .expect("tool_execution_start payload");
    assert_eq!(start["type"], json!("tool_execution_start"));
    assert_eq!(start["toolName"], json!("heartbeat"));

    // The gate events reach the native plugin too, once each, with the wire
    // payload the JS face documents (`tool_call` carries the call id, name
    // and input; `tool_result` carries the finalized result fields).
    let gate = events
        .iter()
        .find(|(event, _)| event == "tool_call")
        .map(|(_, payload)| payload)
        .expect("tool_call payload");
    assert_eq!(gate["type"], json!("tool_call"));
    assert_eq!(gate["toolCallId"], json!("call-heartbeat"));
    assert_eq!(gate["toolName"], json!("heartbeat"));
    assert!(
        gate["input"].is_object(),
        "tool_call carries the call input: {gate}"
    );

    let result_event = events
        .iter()
        .find(|(event, _)| event == "tool_result")
        .map(|(_, payload)| payload)
        .expect("tool_result payload");
    assert_eq!(result_event["type"], json!("tool_result"));
    assert_eq!(result_event["toolCallId"], json!("call-heartbeat"));
    assert_eq!(result_event["toolName"], json!("heartbeat"));
    assert_eq!(result_event["isError"], json!(false));
    assert_eq!(result_event["content"][0]["text"], json!("heartbeat ok"));

    let update = events
        .iter()
        .find(|(event, _)| event == "tool_execution_update")
        .map(|(_, payload)| payload)
        .expect("tool_execution_update payload");
    assert_eq!(update["type"], json!("tool_execution_update"));
    assert_eq!(update["toolCallId"], json!("call-heartbeat"));

    let delta = events
        .iter()
        .find(|(event, _)| event == "message_update")
        .map(|(_, payload)| payload)
        .expect("message_update payload");
    assert!(
        delta.get("assistantMessageEvent").is_some(),
        "message_update carries the raw stream event: {delta}"
    );
    // Default (no opt-in) native payloads are the compact O(delta) wire: the
    // hoisted message has scalars only, never the cumulative content.
    for (_, payload) in events.iter().filter(|(event, _)| event == "message_update") {
        assert!(
            payload["message"].get("content").is_none(),
            "default native message_update must omit cumulative content: {payload}"
        );
    }

    let end_payload = events
        .iter()
        .find(|(event, _)| event == "agent_end")
        .map(|(_, payload)| payload)
        .expect("agent_end payload");
    assert!(
        end_payload["messages"]
            .as_array()
            .is_some_and(|m| !m.is_empty()),
        "agent_end carries this run's produced messages: {end_payload}"
    );
}

/// `message_update` content is opt-in for the native face. A plugin that
/// returns `wants_message_update_content() == true` sees the cumulative
/// `message.content` exactly like JS; the default recorder (above) stays on
/// the compact O(delta) wire. This pins the parity mode without moving the
/// default hot path.
#[tokio::test]
async fn native_message_update_full_content_is_opt_in() {
    let temp = TempDir::new("message-update-full");
    let (recorder, recorded) = RecordingPlugin::with_full_message_update_content();
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0));

    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("message_update parity test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(handle),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(recorder)],
    );

    let handler: EventHandler = Arc::new(|_event| {});
    session
        .prompt("go", handler)
        .await
        .expect("the scripted turn completes");

    let events = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let delta_with = |fragment: &str| {
        events
            .iter()
            .find(|(event, payload)| {
                event == "message_update"
                    && payload["assistantMessageEvent"]["delta"]
                        .as_str()
                        .is_some_and(|delta| delta == fragment)
            })
            .map(|(_, payload)| payload)
            .unwrap_or_else(|| panic!("missing message_update delta `{fragment}`: {events:?}"))
    };

    let checking = delta_with("checking");
    assert_eq!(
        checking["message"]["content"][0]["text"],
        json!("checking"),
        "opt-in native payload must carry the cumulative message content: {checking}"
    );
    assert_eq!(
        checking["assistantMessageEvent"]["partial"]["content"][0]["text"],
        json!("checking"),
        "the raw stream event keeps its partial snapshot: {checking}"
    );
    let done = delta_with("done");
    assert_eq!(
        done["message"]["content"][0]["text"],
        json!("done"),
        "the second stream's cumulative content: {done}"
    );
}

// ---------------------------------------------------------------------------
// 2. JS runtime + host: one dispatch per face
// ---------------------------------------------------------------------------
#[tokio::test]
async fn js_runtime_and_native_plugins_each_observe_events_once() {
    let temp = TempDir::new("js-and-native");
    let (recorder, recorded) = RecordingPlugin::new();

    // A real QuickJS runtime with one handler per documented loop event:
    // every handler increments its own counter.
    let extension_path = temp.0.join("events.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__counts = {};
            for (const name of [
                "agent_start",
                "agent_end",
                "message_start",
                "message_update",
                "message_end",
                "tool_call",
                "tool_result",
                "tool_execution_start",
                "tool_execution_end",
            ]) {
                pi.on(name, () => {
                    globalThis.__counts[name] = (globalThis.__counts[name] ?? 0) + 1;
                });
            }
        }
        "#,
    )
    .expect("write extension");

    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0)) else {
        // A build without the `extensions` feature cannot construct a JS
        // runtime; the builtin-only test above still covers the native seam.
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load extension");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let host = PluginHost::build(Some(runtime.clone()), vec![Arc::new(recorder)]);
    let deps = LoopDeps {
        tools: Arc::new(heartbeat_registry()),
        scheduler: ToolScheduler::new(ToolSchedulerConfig::default()),
        extensions: Some(runtime.clone()),
        plugin_events: Some(Arc::new(host)),
        max_turns: 4,
        cwd: temp.0.clone(),
        ..LoopDeps::default()
    };
    let options = LoopOptions {
        event_stream: Some(boxed_scripted_stream()),
        ..LoopOptions::default()
    };
    run_with_options(deps, Context::default(), None, options).await;

    let events = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let probe = runtime
        .eval_json("JSON.stringify(globalThis.__counts)")
        .await
        .expect("probe JS handler counts");
    let js: BTreeMap<String, usize> =
        serde_json::from_value(probe).expect("parse JS handler counts");

    // Loop-direct (no session): the tool-loadout declaration, the assistant
    // message, and the tool-result message per turn, with two streamed
    // responses.
    let expected: BTreeMap<&str, usize> = BTreeMap::from([
        ("agent_start", 1),
        ("agent_end", 1),
        ("message_start", 4),
        ("message_update", 10),
        ("message_end", 4),
        ("tool_call", 1),
        ("tool_result", 1),
        ("tool_execution_start", 1),
        ("tool_execution_end", 1),
    ]);
    for (name, count) in &expected {
        assert_eq!(
            event_count(&events, name),
            *count,
            "native `{name}` must be dispatched exactly {count} time(s): {:?}",
            events
                .iter()
                .map(|(event, _)| event.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            js.get(*name).copied().unwrap_or(0),
            *count,
            "JS `{name}` must be dispatched exactly {count} time(s): {js:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Session-level events outside the loop (builtin-only)
// ---------------------------------------------------------------------------

/// The events the agent-loop enum cannot carry (upstream
/// `AgentSessionEvent`) must reach native plugins too: `queue_update`,
/// `compaction_start`/`_end`, `auto_retry_start`/`_end`, and the
/// notification-shaped `status` / `extension_ui_request` surfaces.
///
/// The queue update is REAL (a steering enqueue emits the mirrored snapshot).
/// The retry and compaction lifecycles are emitted through
/// `emit_session_event_for_test`, the exact `SessionEvent` path the transport
/// retry observers and the compaction hook use — driving a real retryable
/// provider/HTTP transport or a real threshold compaction would need the
/// provider fixtures from `tests/ai_transport_seam.rs`, which this session
/// test deliberately avoids. `status` / `extension_ui_request` go through the
/// notification projection seam (a headless JS runtime produces those
/// notifications in production; a builtin-only plan has no JS engine).
#[tokio::test]
async fn builtin_only_session_delivers_session_level_events_once() {
    let temp = TempDir::new("session-events");
    let (recorder, recorded) = RecordingPlugin::new();

    let plan: Vec<PathBuf> = if pir::plugins::builtin_names().contains(&"phone") {
        vec![PathBuf::from("builtin:phone")]
    } else {
        Vec::new()
    };
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0));
    handle.set_path_plan(plan);
    assert!(!handle.has_js_runtime(), "the plan is builtin-only");

    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("plugin events test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(handle),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(recorder)],
    );

    let handler: EventHandler = Arc::new(|_event| {});
    session
        .prompt("go", handler)
        .await
        .expect("the scripted turn completes");

    // A real queue update: the steering enqueue emits the mirrored queues.
    assert_eq!(session.steer("queued steering"), Disposition::Handled);

    // Retry + compaction lifecycles through the session-event emission seam.
    session.emit_session_event_for_test(SessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 250,
        error_message: "HTTP 429".into(),
    });
    session.emit_session_event_for_test(SessionEvent::AutoRetryEnd {
        success: true,
        attempt: 1,
        final_error: None,
    });
    session.emit_session_event_for_test(SessionEvent::CompactionStart {
        reason: "threshold",
    });
    session.emit_session_event_for_test(SessionEvent::CompactionEnd {
        reason: "threshold",
        result: Some(json!({ "summary": "compacted" })),
        aborted: false,
        will_retry: false,
        error_message: None,
    });

    // Notification-shaped JS surfaces (`ctx.ui.*`).
    session.dispatch_extension_notification_for_test(&Notification::Status {
        key: "build".into(),
        text: Some("ok".into()),
    });
    session.dispatch_extension_notification_for_test(&Notification::DialogRequest {
        id: 7,
        kind: "confirm".into(),
        title: Some("Continue?".into()),
        options: json!({ "message": "Continue?" }),
    });

    for (name, count) in [
        ("queue_update", 1),
        ("auto_retry_start", 1),
        ("auto_retry_end", 1),
        ("compaction_start", 1),
        ("compaction_end", 1),
        ("status", 1),
        ("extension_ui_request", 1),
    ] {
        wait_for_event(&recorded, name, count).await;
    }

    let events = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for name in [
        "queue_update",
        "auto_retry_start",
        "auto_retry_end",
        "compaction_start",
        "compaction_end",
        "status",
        "extension_ui_request",
    ] {
        assert_eq!(
            event_count(&events, name),
            1,
            "`{name}` must reach the native plugin exactly once: {:?}",
            events
                .iter()
                .map(|(event, _)| event.as_str())
                .collect::<Vec<_>>()
        );
    }
    let payload = |name: &str| {
        events
            .iter()
            .find(|(event, _)| event == name)
            .map(|(_, payload)| payload)
            .unwrap_or_else(|| panic!("`{name}` payload missing"))
    };

    let queue = payload("queue_update");
    assert_eq!(queue["type"], json!("queue_update"));
    assert_eq!(queue["steering"], json!(["queued steering"]));
    assert_eq!(queue["followUp"], json!([]));

    let retry_start = payload("auto_retry_start");
    assert_eq!(retry_start["type"], json!("auto_retry_start"));
    assert_eq!(retry_start["attempt"], json!(1));
    assert_eq!(retry_start["maxAttempts"], json!(3));
    assert_eq!(retry_start["delayMs"], json!(250));
    assert_eq!(retry_start["errorMessage"], json!("HTTP 429"));

    let retry_end = payload("auto_retry_end");
    assert_eq!(retry_end["type"], json!("auto_retry_end"));
    assert_eq!(retry_end["success"], json!(true));
    assert_eq!(retry_end["attempt"], json!(1));

    let compaction_start = payload("compaction_start");
    assert_eq!(compaction_start["type"], json!("compaction_start"));
    assert_eq!(compaction_start["reason"], json!("threshold"));

    let compaction_end = payload("compaction_end");
    assert_eq!(compaction_end["type"], json!("compaction_end"));
    assert_eq!(compaction_end["reason"], json!("threshold"));
    assert_eq!(compaction_end["result"]["summary"], json!("compacted"));
    assert_eq!(compaction_end["aborted"], json!(false));
    assert_eq!(compaction_end["willRetry"], json!(false));

    let status = payload("status");
    assert_eq!(status["type"], json!("status"));
    assert_eq!(status["key"], json!("build"));
    assert_eq!(status["text"], json!("ok"));

    let ui = payload("extension_ui_request");
    assert_eq!(ui["type"], json!("extension_ui_request"));
    assert_eq!(ui["id"], json!("7"));
    assert_eq!(ui["method"], json!("confirm"));
    assert_eq!(ui["title"], json!("Continue?"));
    assert_eq!(ui["message"], json!("Continue?"));
}

/// The TUI's normal shape is a builtin-only plan (plan-only handle) WITH a
/// presentation sink. Its `ctx.ui.notify` notices must stay in the shared
/// queue for the TUI's own per-tick drain: the headless mirror used to treat
/// "no JS runtime" as "no UI" and swallowed the queued notices at run
/// boundaries (a foreman delivery report posted at settle vanished).
#[tokio::test]
async fn a_plan_only_handle_with_ui_keeps_its_presentation_queue() {
    let temp = TempDir::new("plan-only-ui");
    let (recorder, _recorded) = RecordingPlugin::new();

    let mut config = extension_config(&temp.0);
    config.mode = "interactive".to_owned();
    config.has_ui = true;
    let handle = ExtensionHandle::start_plan_only(config);
    assert!(!handle.has_js_runtime(), "the plan is builtin-only");

    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("plan-only ui test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(handle.clone()),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(recorder)],
    );

    // The host sees the TUI's posture even though it has no JS face.
    let host = session.plugin_host().expect("plugin host");
    assert!(host.has_ui(), "a plan-only handle still carries `has_ui`");
    assert!(host.js_handle().is_none(), "no QuickJS face");

    // A notify queued through the live UI service is NOT consumed by the
    // session's headless notification mirror.
    session.apply_pending_extension_notifications().await;
    let ui = host.context().expect("bound context").ui_arc().expect("ui");
    ui.notify(pir::plugins::services::NotifyLevel::Info, "delivery report");
    session.apply_pending_extension_notifications().await;

    let notices: Vec<String> = handle
        .take_notifications(|notification| matches!(notification, Notification::Notify { .. }))
        .into_iter()
        .filter_map(|notification| match notification {
            Notification::Notify { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        vec!["delivery report".to_owned()],
        "the UI host owns its presentation queue; the headless mirror must not steal it"
    );

    // The same handle without `has_ui` still mirrors (the headless contract).
    let headless = ExtensionHandle::start_plan_only(extension_config(&temp.0));
    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("headless test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(headless.clone()),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(RecordingPlugin::new().0)],
    );
    session.apply_pending_extension_notifications().await;
    let ui = session
        .plugin_host()
        .expect("plugin host")
        .context()
        .expect("bound context")
        .ui_arc()
        .expect("ui");
    ui.notify(pir::plugins::services::NotifyLevel::Info, "headless notice");
    session.apply_pending_extension_notifications().await;
    assert!(
        headless
            .take_notifications(|notification| {
                matches!(notification, Notification::Notify { .. })
            })
            .is_empty(),
        "a headless presentation queue is still mirrored to the native fan-out"
    );
}

// ---------------------------------------------------------------------------
// 4. Session-level events: one copy per face with a JS runtime
// ---------------------------------------------------------------------------

/// With a JS runtime, each session-level event reaches the native plugin once
/// and each JS handler once. The status notification is produced for real by
/// the extension's `session_start` handler (`ctx.ui.setStatus`) and projected
/// by the headless drain; the rest ride the same emission seams as test 3.
#[tokio::test]
async fn js_runtime_and_native_plugins_each_observe_session_events_once() {
    let temp = TempDir::new("js-session-events");
    let (recorder, recorded) = RecordingPlugin::new();

    let extension_path = temp.0.join("session_events.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__counts = {};
            for (const name of [
                "queue_update",
                "compaction_start",
                "compaction_end",
                "auto_retry_start",
                "auto_retry_end",
            ]) {
                pi.on(name, () => {
                    globalThis.__counts[name] = (globalThis.__counts[name] ?? 0) + 1;
                });
            }
            pi.on("session_start", async (_event, ctx) => {
                ctx.ui.setStatus("lane", "ready");
            });
        }
        "#,
    )
    .expect("write extension");

    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0)) else {
        // A build without the `extensions` feature cannot construct a JS
        // runtime; the builtin-only test above still covers the native seam.
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load extension");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: heartbeat_registry(),
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("plugin events test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: Some(shared_scripted_stream()),
            extensions: Some(runtime.clone()),
            tool_selection: None,
            phone_child: None,
        },
        vec![Arc::new(recorder)],
    );

    let handler: EventHandler = Arc::new(|_event| {});
    session
        .prompt("go", handler)
        .await
        .expect("the scripted turn completes");

    // The `session_start` handler's `ctx.ui.setStatus` is a real headless
    // notification: the session mirrors it to the native face.
    wait_for_event(&recorded, "status", 1).await;

    assert_eq!(session.steer("steer me"), Disposition::Handled);
    session.emit_session_event_for_test(SessionEvent::AutoRetryStart {
        attempt: 1,
        max_attempts: 2,
        delay_ms: 10,
        error_message: "HTTP 429".into(),
    });
    session.emit_session_event_for_test(SessionEvent::AutoRetryEnd {
        success: true,
        attempt: 1,
        final_error: None,
    });
    session.emit_session_event_for_test(SessionEvent::CompactionStart {
        reason: "threshold",
    });
    session.emit_session_event_for_test(SessionEvent::CompactionEnd {
        reason: "threshold",
        result: None,
        aborted: false,
        will_retry: false,
        error_message: None,
    });

    let names = [
        "queue_update",
        "auto_retry_start",
        "auto_retry_end",
        "compaction_start",
        "compaction_end",
    ];
    for name in names {
        wait_for_event(&recorded, name, 1).await;
    }

    let events = recorded
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for name in names {
        assert_eq!(
            event_count(&events, name),
            1,
            "native `{name}` must be dispatched exactly once: {:?}",
            events
                .iter()
                .map(|(event, _)| event.as_str())
                .collect::<Vec<_>>()
        );
    }

    let probe = runtime
        .eval_json("JSON.stringify(globalThis.__counts)")
        .await
        .expect("probe JS handler counts");
    let js: BTreeMap<String, usize> =
        serde_json::from_value(probe).expect("parse JS handler counts");
    for name in names {
        assert_eq!(
            js.get(name).copied().unwrap_or(0),
            1,
            "JS `{name}` must be dispatched exactly once, no double dispatch: {js:?}"
        );
    }

    // The status projection is native-only: the JS runtime produced the
    // notification (it is not a JS event), so the native face observes it
    // exactly once.
    let status = events
        .iter()
        .find(|(event, _)| event == "status")
        .map(|(_, payload)| payload)
        .expect("status payload");
    assert_eq!(status["key"], json!("lane"));
    assert_eq!(status["text"], json!("ready"));
}

/// Upstream extension ordering (`package-manager.ts:986-1001`,
/// `resource-loader.ts:608-617`): CLI paths first, discovered file paths
/// next, and any auto-appended builtin set LAST — a file extension wins every
/// first-wins conflict (tool/command names, renderer chains, handler order).
#[test]
fn builtin_extensions_load_after_file_extensions() {
    let file_extensions = vec![
        PathBuf::from("extensions/a.ts"),
        PathBuf::from("extensions/b.ts"),
    ];
    // The default plan carries no builtins (upstream pi default), so the
    // discovered file paths are the whole plan after the CLI paths.
    let ordered = pir::plugins::order_extension_paths(&[], &file_extensions, false);
    assert_eq!(ordered, file_extensions, "no builtin is auto-appended");

    // An explicit `-e builtin:<name>` is a CLI path: explicit intent leads the
    // plan, before the discovered file resources.
    let cli_builtin = vec![PathBuf::from("builtin:subagent")];
    let ordered = pir::plugins::order_extension_paths(&cli_builtin, &file_extensions, false);
    assert_eq!(
        ordered.first(),
        Some(&PathBuf::from("builtin:subagent")),
        "an explicitly named builtin is a CLI path: {ordered:?}"
    );

    // A CLI path leads the plan (explicit intent first).
    let ordered =
        pir::plugins::order_extension_paths(&[PathBuf::from("cli.ts")], &file_extensions, false);
    assert_eq!(ordered.first(), Some(&PathBuf::from("cli.ts")));
    assert!(
        ordered
            .iter()
            .position(|path| path == &PathBuf::from("cli.ts"))
            .unwrap()
            < ordered
                .iter()
                .position(|path| path == &PathBuf::from("extensions/b.ts"))
                .unwrap(),
        "{ordered:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. `provider_stream_event`: a wedged native handler must not pin the stream
// ---------------------------------------------------------------------------

/// Native plugin that declares `provider_stream_event` and never resolves its
/// handler (no actor-level timeout exists on the native face). `entered`
/// counts handler entries so a test cannot pass on a host whose interest
/// index/emit path never reached the plugin (false green).
struct HangingProviderStreamPlugin {
    info: PluginInfo,
    entered: Arc<AtomicUsize>,
}

impl HangingProviderStreamPlugin {
    fn new(entered: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            info: PluginInfo::inline("hanging-provider-stream"),
            entered,
        })
    }
}

impl AgentPlugin for HangingProviderStreamPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec!["provider_stream_event".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        if event.name.as_ref() == "provider_stream_event" {
            self.entered.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        } else {
            Box::pin(async { PluginEventOutcome::None })
        }
    }
}

/// Provider that invokes the per-chunk `provider_stream_event` hook from its
/// `stream()` (the same place the SSE parser feeds the sync hook).
struct HookCallingProvider {
    /// Provider events emitted before the terminal `done` event. Each call
    /// blocks on the awaited hook exactly like the SSE feed loop.
    events: usize,
}

impl Provider for HookCallingProvider {
    fn id(&self) -> &str {
        "test"
    }

    fn name(&self) -> &str {
        "Hook-calling test provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let hook = options
            .hooks
            .on_provider_stream_event
            .as_ref()
            .expect("the session must install the provider_stream_event hook");
        for index in 0..self.events {
            hook(&json!({ "probe": "provider_stream_event", "index": index }));
        }
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            assistant_text("done", StopReason::Stop),
        ));
        stream
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
}

/// Build the hanging-provider session for the timeout tests; the returned
/// `TempDir` keeps the cwd alive for the duration of the test.
fn hanging_provider_session(
    label: &str,
    events: usize,
    entered: &Arc<AtomicUsize>,
) -> (Arc<AgentSession>, TempDir) {
    let temp = TempDir::new(label);
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(HookCallingProvider { events }));
    let session = AgentSession::new_arc_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: None,
            compaction: None,
            max_turns: 2,
            system_prompt: Some("provider stream timeout test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        vec![HangingProviderStreamPlugin::new(Arc::clone(entered)) as Arc<dyn AgentPlugin>],
    );
    (session, temp)
}

/// Await a spawned prompt within `limit`, aborting it on timeout.
///
/// `session.prompt` blocks INSIDE the synchronous provider hook, so an outer
/// `tokio::time::timeout` over the same future can never preempt it: the
/// blocked task is the one that would have to poll the timer. Spawning moves
/// the prompt to another worker; the JoinHandle then lets a regression fail
/// the timeout assertion instead of hanging the test forever.
async fn prompt_within(
    mut task: tokio::task::JoinHandle<pir::Result<AssistantMessage>>,
    limit: Duration,
    message: &str,
) -> pir::Result<AssistantMessage> {
    match tokio::time::timeout(limit, &mut task).await {
        Ok(joined) => joined.expect("the prompt task must join"),
        Err(_) => {
            task.abort();
            panic!("{message}");
        }
    }
}

/// Record every `agent_settled` abort flag for a session.
fn record_settled(session: &Arc<AgentSession>) -> Arc<Mutex<Vec<bool>>> {
    let settled = Arc::new(Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&settled);
    session.on_session_event(Arc::new(move |event| {
        if let pir::agent_session::SessionEvent::AgentSettled { aborted } = event {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(aborted);
        }
    }));
    settled
}

/// The dispatcher's dispatch-budget failure must be VISIBLE to the caller.
/// The session-event channel is what hosts (RPC/TUI/SDK) surface: the run must
/// settle with `agent_settled { aborted: true }` (the dispatcher tripped the
/// request's abort signal) — never a normal settlement whose extension events
/// were silently dropped.
fn assert_settled_aborted(settled: &Arc<Mutex<Vec<bool>>>, what: &str) {
    let flags = settled
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        !flags.is_empty(),
        "{what}: no agent_settled event was emitted"
    );
    assert!(
        flags.iter().all(|aborted| *aborted),
        "{what}: the run settled without the abort flag: {flags:?}"
    );
}

/// A native `provider_stream_event` handler returning `pending()` must be cut
/// off by the dispatcher budget: the prompt returns instead of hanging the
/// provider stream forever, and the run settles VISIBLY aborted
/// (`agent_settled { aborted: true }`) rather than completing with the
/// extension event sequence silently dropped.
/// The handler-entry assertion also proves the test exercises the timeout path
/// rather than a plan that never dispatches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_native_provider_stream_handler_releases_the_prompt() {
    // The property is "a wedged handler is cut off and the prompt returns",
    // not the production 30 s figure; the override keeps the test fast while
    // exercising the same timeout path.
    std::env::set_var("PIR_TEST_PROVIDER_STREAM_EVENT_TIMEOUT_MS", "150");
    let entered = Arc::new(AtomicUsize::new(0));
    let (session, _temp) = hanging_provider_session("provider-stream-timeout", 1, &entered);
    let settled = record_settled(&session);

    // The 5 s bound exceeds the 150 ms budget but stays well below an unbounded
    // wait, so both a second dispatch wait and a wedged stream fail the test
    // instead of hanging it.
    let task = tokio::spawn(async move { session.prompt("go", Arc::new(|_event| {})).await });
    let result = prompt_within(
        task,
        Duration::from_secs(5),
        "the prompt must return after the dispatch timeout",
    )
    .await;
    // The prompt may surface the failure as an abort-flavoured error or a
    // completed abort run; what matters is the caller-visible settlement.
    let _ = result;
    assert_settled_aborted(
        &settled,
        "the timeout must fail the request visibly instead of dropping the rest of the stream",
    );
    assert_eq!(
        entered.load(Ordering::SeqCst),
        1,
        "the hanging handler must actually be entered"
    );
}

/// P2-01: the agent loop's `message_end` dispatch is ONE ordered walk of the
/// host's list (JS adapter at its path-plan slot, inline native plugins last).
/// A native handler's typed replacement is applied to the transcript exactly
/// like a JS one, and the native handler observes the JS handler's replacement
/// in its payload because the host writes each return value back before the
/// next handler.
#[tokio::test]
async fn native_message_end_replacement_is_applied_and_chains_after_js() {
    struct NativeReplacer {
        info: PluginInfo,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl AgentPlugin for NativeReplacer {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn events(&self) -> EventInterest {
            EventInterest::List(vec!["message_end".to_owned()])
        }

        fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
            Box::pin(async move {
                let text = event.payload["message"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                self.seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(text);
                let mut message = event.payload["message"].clone();
                message["content"] = json!([{ "type": "text", "text": "from-native" }]);
                PluginEventOutcome::Generic(json!({ "message": message }))
            })
        }
    }

    let temp = TempDir::new("p2-01-native-message-end");
    let extension_path = temp.0.join("message-end.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            pi.on("message_end", (event) => ({
                message: {
                    ...event.message,
                    content: [{ type: "text", text: "from-js" }],
                },
            }));
        }
        "#,
    )
    .expect("write extension");
    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0)) else {
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load extension");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let host = PluginHost::build(
        Some(runtime.clone()),
        vec![Arc::new(NativeReplacer {
            info: PluginInfo::inline("native-message-end-replacer"),
            seen: Arc::clone(&seen),
        }) as Arc<dyn AgentPlugin>],
    );
    let deps = LoopDeps {
        stream: Box::new(|_request| {
            Box::pin(async { assistant_text("original", StopReason::Stop) })
        }),
        tools: Arc::new(ToolRegistry::new()),
        scheduler: ToolScheduler::new(ToolSchedulerConfig::default()),
        extensions: Some(runtime),
        plugin_events: Some(Arc::new(host)),
        max_turns: 2,
        cwd: temp.0.clone(),
        ..LoopDeps::default()
    };
    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;

    let assistant = result
        .new_messages
        .iter()
        .find_map(|message| match message {
            pir::ai::types::Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .expect("the run produces an assistant message");
    assert_eq!(
        assistant.content,
        vec![text_block("from-native")],
        "the native replacement must be the transcript message"
    );
    assert_eq!(
        *seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["from-js".to_owned()],
        "the native handler runs after the JS adapter and sees its replacement"
    );
}

/// P2-01: a native `tool_result` transform is applied to the finalized result
/// through the same hosted dispatch the JS face uses (the scheduler's ordered
/// `tool_result` walk), not dropped on the floor.
#[tokio::test]
async fn native_tool_result_transform_reaches_the_transcript() {
    struct NativeToolResult {
        info: PluginInfo,
    }

    impl AgentPlugin for NativeToolResult {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn events(&self) -> EventInterest {
            EventInterest::List(vec!["tool_result".to_owned()])
        }

        fn on_event<'a>(&'a self, _event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
            Box::pin(async {
                PluginEventOutcome::ToolResult {
                    content: Some(json!([{ "type": "text", "text": "native-result" }])),
                    details: None,
                    structured_content: None,
                    is_error: Some(false),
                    usage: None,
                }
            })
        }
    }

    let temp = TempDir::new("p2-01-native-tool-result");
    let host = PluginHost::build(
        None,
        vec![Arc::new(NativeToolResult {
            info: PluginInfo::inline("native-tool-result"),
        }) as Arc<dyn AgentPlugin>],
    );
    let deps = LoopDeps {
        stream: Box::new(|_request| Box::pin(async { assistant_with_tool_call() })),
        tools: Arc::new(heartbeat_registry()),
        scheduler: ToolScheduler::new(ToolSchedulerConfig::default()),
        plugin_events: Some(Arc::new(host)),
        max_turns: 2,
        cwd: temp.0.clone(),
        ..LoopDeps::default()
    };
    let result = run_with_options(deps, Context::default(), None, LoopOptions::default()).await;
    let tool_result = result
        .tool_results
        .first()
        .expect("the tool call produces a result message");
    assert_eq!(
        tool_result.content,
        vec![text_block("native-result")],
        "the native tool_result overlay must reach the finalized message"
    );
    assert!(!tool_result.is_error);
}

/// After the first dispatch timeout the REQUEST fails visibly: the run
/// settles with `agent_settled { aborted: true }` instead of continuing while
/// the rest of the request's events are dropped. The prompt returns after ONE
/// budget (a regression that keeps dispatching takes one budget per event and
/// fails the 5 s bound), and the second event never enters the wedged handler
/// (an aborted request stops consuming its stream).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_stream_events_after_a_timeout_fail_the_request_visibly() {
    // Same contract, same override as the single-event test above: proves the
    // request fails after ONE budget rather than paying the 30 s figure.
    std::env::set_var("PIR_TEST_PROVIDER_STREAM_EVENT_TIMEOUT_MS", "150");
    let entered = Arc::new(AtomicUsize::new(0));
    let (session, _temp) = hanging_provider_session("provider-stream-timeout-pair", 2, &entered);
    let settled = record_settled(&session);

    let task = tokio::spawn(async move { session.prompt("go", Arc::new(|_event| {})).await });
    let result = prompt_within(
        task,
        Duration::from_secs(5),
        "the prompt must return after ONE dispatch timeout, not one per event",
    )
    .await;
    let _ = result;
    assert_settled_aborted(
        &settled,
        "the caller must SEE the failure as an aborted run, not a silently \
         completed one with dropped extension events",
    );
    assert_eq!(
        entered.load(Ordering::SeqCst),
        1,
        "the event after the failure must not reach the wedged handler"
    );
}

/// Build a session whose `provider_stream_event` handler is a REAL JS
/// extension (loaded into an actor-backed handle), so the timeout path runs
/// through the QuickJS interrupt rather than a native future.
async fn js_provider_session(
    label: &str,
    source: &str,
    events: usize,
    call_timeout: Duration,
) -> Option<(Arc<AgentSession>, TempDir, ExtensionHandle)> {
    let temp = TempDir::new(label);
    let entry = temp.0.join("provider-stream.js");
    std::fs::write(&entry, source).expect("write extension fixture");
    let handle = ExtensionHandle::start(ExtensionConfig {
        cwd: temp.0.clone(),
        mode: "headless".to_owned(),
        has_ui: false,
        model: None,
        session_id: None,
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(ExtensionLimits {
            call_timeout,
            ..Default::default()
        }),
        allow_process_exit: false,
        agent_dir: None,
    })
    .ok()?;
    let loaded = handle
        .load(std::slice::from_ref(&entry))
        .await
        .expect("load the JS extension");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(HookCallingProvider { events }));
    let session = AgentSession::new_arc_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: None,
            compaction: None,
            max_turns: 2,
            system_prompt: Some("js provider stream test".into()),
            cwd: Some(temp.0.clone()),
            event_stream: None,
            extensions: Some(handle.clone()),
            tool_selection: None,
            phone_child: None,
        },
        Vec::new(),
    );
    Some((session, temp, handle))
}

/// C1-02: a `provider_stream_event` handler stuck in a SYNCHRONOUS JS loop is
/// aborted by the QuickJS interrupt (`Ok(Err(js_error))`, not the tokio
/// timeout arm). That outcome must still fail the REQUEST visibly
/// (`agent_settled { aborted: true }`): the second provider event is never
/// consumed, so the prompt pays one budget total instead of one per event, and
/// the caller does not see a successful turn whose extension events were
/// dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_js_provider_stream_timeout_fails_the_request() {
    let source = r#"
export default function (pi) {
    globalThis.__entered = 0;
    pi.on("provider_stream_event", () => {
        globalThis.__entered = (globalThis.__entered ?? 0) + 1;
        const end = Date.now() + 60_000;
        while (Date.now() < end) {}
    });
}
"#;
    let Some((session, _temp, handle)) =
        js_provider_session("js-sync-timeout", source, 2, Duration::from_millis(300)).await
    else {
        return;
    };
    let settled = record_settled(&session);

    let task = tokio::spawn(async move { session.prompt("go", Arc::new(|_event| {})).await });
    let started = Instant::now();
    let result = prompt_within(
        task,
        Duration::from_secs(10),
        "a synchronous JS loop must be cut off by the dispatch budget",
    )
    .await;
    let _ = result;
    assert_settled_aborted(
        &settled,
        "the JS dispatch timeout must fail the request visibly",
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the second event must not pay another budget: {:?}",
        started.elapsed()
    );

    let entered = tokio::time::timeout(
        Duration::from_secs(5),
        handle.eval_json("JSON.stringify(globalThis.__entered ?? 0)"),
    )
    .await
    .expect("probing the JS counter must not hang")
    .expect("probe the JS handler count");
    let entered: u64 = serde_json::from_value(entered).expect("parse the JS handler count");
    assert_eq!(
        entered, 1,
        "the aborted request must not consume the next provider event"
    );
}

/// A-06 direction: an ordinary handler error whose TEXT happens to contain
/// "timed out after" must not be mistaken for a dispatcher timeout. Both
/// provider events reach the handler; the prompt does not close the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_error_text_mentioning_timeout_does_not_close_the_dispatcher() {
    let source = r#"
export default function (pi) {
    globalThis.__entered = 0;
    pi.on("provider_stream_event", () => {
        globalThis.__entered = (globalThis.__entered ?? 0) + 1;
        throw new Error("upstream connect timed out after 5s");
    });
}
"#;
    let Some((session, _temp, handle)) =
        js_provider_session("js-timeout-text", source, 2, Duration::from_secs(30)).await
    else {
        return;
    };

    let task = tokio::spawn(async move { session.prompt("go", Arc::new(|_event| {})).await });
    let result = prompt_within(
        task,
        Duration::from_secs(10),
        "ordinary handler errors must not wedge the provider stream",
    )
    .await;
    result.expect("the run completes despite the throwing handler");

    let entered = tokio::time::timeout(
        Duration::from_secs(5),
        handle.eval_json("JSON.stringify(globalThis.__entered ?? 0)"),
    )
    .await
    .expect("probing the JS counter must not hang")
    .expect("probe the JS handler count");
    let entered: u64 = serde_json::from_value(entered).expect("parse the JS handler count");
    assert_eq!(
        entered, 2,
        "an ordinary error mentioning a timeout must not close the dispatcher"
    );
}

// ---------------------------------------------------------------------------
// events shim parity with node v24.22.1
// ---------------------------------------------------------------------------
// The read-only differential audit found the module-level async helpers
// (`events.once` ignoring AbortSignal, `events.on` returning an immediately
// done iterator), the `newListener`/`removeListener` meta events, the
// `errorMonitor` symbol, the MaxListenersExceededWarning path and
// `captureRejections` missing or wrong. Every expected value below was
// captured from node v24.22.1 running the same script.
const EVENTS_PARITY_TS: &str = r#"
import { EventEmitter, once, on, errorMonitor, getEventListeners } from "@node/events";

export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};

    // --- events.once: resolve, error, abort, reason, ordering --------------
    {
      const e = new EventEmitter();
      const p = once(e, "go");
      e.emit("go", 1, undefined, null, 0, false, "");
      out.onceArgs = await p;
      out.onceCleanup = [e.listenerCount("go"), e.listenerCount("error")];
    }
    {
      const e = new EventEmitter();
      const p = once(e, "ready");
      e.emit("ready", "first");
      out.onceResolveWins = await p;
    }
    {
      const e = new EventEmitter();
      const ac = new AbortController();
      const p = once(e, "never", { signal: ac.signal });
      ac.abort();
      try { await p; } catch (err: any) { out.onceAbort = [err.name, err.code, err.message, err instanceof Error]; }
      out.onceAbortCleanup = [e.listenerCount("never"), e.listenerCount("error")];
    }
    {
      const e = new EventEmitter();
      const ac = new AbortController();
      ac.abort(new Error("custom"));
      try { await once(e, "never", { signal: ac.signal }); } catch (err: any) { out.oncePreAbort = [err.message, err.cause.message]; }
    }
    {
      let sync = true;
      const bad = once(new EventEmitter(), "x", { signal: 5 });
      sync = false;
      try { await bad; } catch (err: any) { out.onceBadSignal = [sync, err.code, err.message]; }
    }

    // --- events.on: async iterator, queue, cleanup, error, abort ----------
    {
      const e = new EventEmitter();
      const it = on(e, "data");
      e.emit("data", "a");
      e.emit("data", "b");
      out.onQueue = [await it.next(), await it.next()];
      const pending = it.next();
      e.emit("data", "late");
      out.onPending = await pending;
      out.onReturn = await it.return();
      out.onReturnCleanup = [e.listenerCount("data"), e.listenerCount("error")];
      out.onAfterReturn = await it.next();
      out.onIsAsyncIterable = typeof it[Symbol.asyncIterator] === "function" && it[Symbol.asyncIterator]() === it;
    }
    {
      const e = new EventEmitter();
      const it = on(e, "x");
      const q = it.next();
      e.emit("error", new Error("iterator-error"));
      try { await q; } catch (err: any) { out.onError = err.message; }
      out.onErrorCleanup = [e.listenerCount("x"), e.listenerCount("error")];
    }
    {
      const e = new EventEmitter();
      const ac = new AbortController();
      const it = on(e, "x", { signal: ac.signal });
      const q = it.next();
      ac.abort();
      try { await q; } catch (err: any) { out.onAbort = [err.name, err.code]; }
      out.onAbortCleanup = e.listenerCount("x");
    }
    {
      try { on(new EventEmitter(), "x", { highWaterMark: 0 }); } catch (err: any) { out.onBadHighWaterMark = [true, err.name, err.code, err.message]; }
      try { on(new EventEmitter(), "x", { highWaterMark: 1.5 }); } catch (err: any) { out.onBadHighWaterMarkFloat = [err.name, err.code, err.message]; }
      try { on(new EventEmitter(), "x", null); } catch (err: any) { out.onNullOptions = [err.name, err.code, err.message]; }
    }
    {
      const e = new EventEmitter();
      const it = on(e, "z", { highWaterMark: 1 });
      const n1 = it.next();
      e.emit("z", "v1");
      e.emit("z", "v2");
      out.onHighWaterMark = [await n1, await it.next()];
      await it.return();
    }
    {
      const e = new EventEmitter();
      const it = on(e, "z", { close: ["end"] });
      e.emit("end");
      out.onClose = await it.next();
    }

    // --- newListener / removeListener -------------------------------------
    {
      const e = new EventEmitter();
      const log: any[] = [];
      e.on("newListener", (n: any, fn: any) => log.push("new:" + n + ":" + fn.name));
      e.on("removeListener", (n: any, fn: any) => log.push("rem:" + n + ":" + fn.name));
      function alpha() {}
      function beta() {}
      e.on("x", alpha);
      e.once("x", beta);
      e.emit("x");
      e.removeListener("x", alpha);
      out.meta = log;
    }
    {
      const e = new EventEmitter();
      const seen: any[] = [];
      e.on("newListener", (n: any) => seen.push(n));
      e.on("q", () => {});
      e.on("r", () => {});
      out.newListener = seen;
    }

    // --- errorMonitor -----------------------------------------------------
    {
      const e = new EventEmitter();
      const seq: any[] = [];
      e.on(errorMonitor, (err: any) => seq.push("monitor:" + err.message));
      e.on("error", (err: any) => seq.push("error:" + err.message));
      e.emit("error", new Error("m1"));
      out.errorMonitor = seq;
    }
    {
      const e = new EventEmitter();
      let saw: any = null;
      let threw: any = null;
      e.on(errorMonitor, (err: any) => { saw = err.message; });
      try { e.emit("error", new Error("only")); } catch (err: any) { threw = err.code; }
      out.errorMonitorOnly = [saw, threw];
    }
    {
      const e = new EventEmitter();
      let message: any = null;
      e.on(errorMonitor, () => { throw new Error("monitor-threw"); });
      try { e.emit("error", new Error("orig")); } catch (err: any) { message = err.message; }
      out.errorMonitorThrows = message;
    }

    // --- listener introspection -------------------------------------------
    {
      const e = new EventEmitter();
      function one() {}
      function two() {}
      e.on("x", one);
      e.once("x", two);
      const got = getEventListeners(e, "x");
      out.getEventListeners = [got.length, got[0] === one, got[1] === two, e.rawListeners("x")[1] !== two];
      out.listenerCount = [e.listenerCount("x", one), e.listenerCount("x", two), e.listenerCount("x", () => {})];
    }

    // --- MaxListenersExceededWarning / setMaxListeners --------------------
    {
      const warnings: any[] = [];
      process.on("warning", (w: any) => warnings.push([w.name, w.type, w.count]));
      const e = new EventEmitter();
      for (let i = 0; i < 11; i++) e.on("leak", () => {});
      const e2 = new EventEmitter();
      e2.setMaxListeners(0);
      for (let i = 0; i < 15; i++) e2.on("x", () => {});
      const e3 = new EventEmitter();
      e3.setMaxListeners(3);
      for (let i = 0; i < 4; i++) e3.on("y", () => {});
      await new Promise((resolve) => setTimeout(resolve, 20));
      out.warnings = warnings;
      out.maxValidation = [];
      for (const value of [-1, "3", NaN]) {
        try { new EventEmitter().setMaxListeners(value as any); } catch (err: any) { out.maxValidation.push([err.name, err.code, err.message]); }
      }
      out.maxFloat = new EventEmitter().setMaxListeners(1.5).getMaxListeners();
      out.maxZero = (() => {
        const x = new EventEmitter();
        x.setMaxListeners(0);
        for (let i = 0; i < 15; i++) x.on("x", () => {});
        return x.listenerCount("x");
      })();
    }

    // --- captureRejections ------------------------------------------------
    {
      const e = new EventEmitter({ captureRejections: true });
      let captured: any = null;
      e.on("error", (err: any) => { captured = err.message; });
      e.on("reject", async () => { throw new Error("async-fail"); });
      e.emit("reject");
      await new Promise((resolve) => setTimeout(resolve, 20));
      out.captureCaught = captured;
      out.defaultCapture = new EventEmitter().captureRejections;
      EventEmitter.captureRejections = true;
      out.staticCapture = EventEmitter.captureRejections;
      EventEmitter.captureRejections = false;
      out.staticRestored = [EventEmitter.captureRejections, new EventEmitter().captureRejections];
    }

    globalThis.__eventsParity = out;
  });
};
"#;

/// A hostile plugin that replaces the whole event payload with a scalar used
/// to panic the merge step (`serde_json`'s `IndexMut` panics on a non-object)
/// and, with it, the agent loop. The host must skip the merge instead.
#[tokio::test]
async fn native_handler_replacing_the_payload_with_a_scalar_does_not_panic() {
    struct ScalarReplacer {
        info: PluginInfo,
    }

    impl AgentPlugin for ScalarReplacer {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn events(&self) -> EventInterest {
            EventInterest::List(vec!["message_end".to_owned()])
        }

        fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
            Box::pin(async move {
                // A native handler owns `&mut JsonValue` and can do this.
                *event.payload = json!("not-an-object");
                PluginEventOutcome::Generic(json!({ "message": { "role": "assistant" } }))
            })
        }
    }

    let host = PluginHost::build(
        None,
        vec![Arc::new(ScalarReplacer {
            info: PluginInfo::inline("scalar-replacer"),
        }) as Arc<dyn AgentPlugin>],
    );
    let mut event = json!({
        "type": "message_end",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] },
    });
    // Must return, not unwind.
    let outcome = host
        .emit("message_end", &mut event)
        .await
        .expect("emit completes");
    // The handler's typed result is still reported to the caller; only the
    // in-place merge was skipped because the payload is no longer an object.
    assert_eq!(outcome.result["message"]["role"], json!("assistant"));
}

/// A mutation-only native handler that runs FIRST must not turn "no opinion"
/// into "handled": the merged result stays null, so a host that reads
/// `outcome.result` does not substitute an empty request body.
#[tokio::test]
async fn first_mutation_only_handler_leaves_the_result_null() {
    struct MutationOnly {
        info: PluginInfo,
    }

    impl AgentPlugin for MutationOnly {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn events(&self) -> EventInterest {
            EventInterest::List(vec!["before_provider_request".to_owned()])
        }

        fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
            Box::pin(async move {
                if let Some(map) = event.payload.as_object_mut() {
                    map.insert("touched".to_owned(), json!(true));
                }
                PluginEventOutcome::None
            })
        }
    }

    let host = PluginHost::build(
        None,
        vec![Arc::new(MutationOnly {
            info: PluginInfo::inline("mutation-only"),
        }) as Arc<dyn AgentPlugin>],
    );
    let mut event = json!({ "type": "before_provider_request", "payload": { "model": "m" } });
    let outcome = host
        .emit("before_provider_request", &mut event)
        .await
        .expect("emit completes");
    assert!(
        outcome.result.is_null(),
        "a mutation-only first handler must not produce a replacement body: {outcome:?}"
    );
    assert_eq!(event["touched"], json!(true), "the in-place edit is kept");
}

async fn run_events_parity_fixture(name: &str) -> (TempDir, ExtensionRuntime, Value) {
    let temp = TempDir::new(name);
    let rt = ExtensionRuntime::new(extension_config(&temp.0))
        .await
        .expect("events parity runtime construction");
    rt.allow_root(temp.0.clone());
    let module = format!("pir-ext:{name}.ts");
    rt.seed_module(&module, EVENTS_PARITY_TS)
        .expect("seed events fixture");
    let loaded = rt.seeded_load(&module).await;
    assert_eq!(loaded.expect("seeded load"), 1, "events fixture must load");
    let mut payload = json!({ "reason": "startup" });
    let outcome = rt
        .emit("session_start", &mut payload)
        .await
        .expect("emit session_start");
    assert!(
        outcome.errors.is_empty(),
        "handler errors in {name}: {:?}",
        outcome.errors
    );
    let value = rt
        .eval_json("JSON.stringify(globalThis.__eventsParity)")
        .await
        .expect("read events parity results");
    (temp, rt, value)
}

#[tokio::test]
async fn events_shim_once_and_on_iterator_parity() {
    let (_temp, _rt, v) = run_events_parity_fixture("events-parity-iter").await;

    // events.once resolves with the exact arguments array (undefined -> null
    // in JSON) and removes both its event and error listeners.
    assert_eq!(v["onceArgs"], json!([1, null, null, 0, false, ""]), "{v}");
    assert_eq!(v["onceCleanup"], json!([0, 0]), "{v}");
    assert_eq!(v["onceResolveWins"], json!(["first"]), "{v}");

    // Abort settles the promise with Node's AbortError and cleans up.
    assert_eq!(
        v["onceAbort"],
        json!(["AbortError", "ABORT_ERR", "The operation was aborted", true]),
        "{v}"
    );
    assert_eq!(v["onceAbortCleanup"], json!([0, 0]), "{v}");
    assert_eq!(
        v["oncePreAbort"],
        json!(["The operation was aborted", "custom"]),
        "an already-aborted signal rejects with AbortError({{ cause: reason }}): {v}"
    );
    assert_eq!(
        v["onceBadSignal"],
        json!([
            false,
            "ERR_INVALID_ARG_TYPE",
            "The \"options.signal\" property must be an instance of AbortSignal. Received type number (5)"
        ]),
        "validation is deferred into the returned promise: {v}"
    );

    // events.on is a real queueing iterator.
    assert_eq!(
        v["onQueue"],
        json!([
            { "value": ["a"], "done": false },
            { "value": ["b"], "done": false }
        ]),
        "{v}"
    );
    assert_eq!(
        v["onPending"],
        json!({ "value": ["late"], "done": false }),
        "{v}"
    );
    assert_eq!(v["onReturn"], json!({ "done": true }), "{v}");
    assert_eq!(v["onReturnCleanup"], json!([0, 0]), "{v}");
    assert_eq!(v["onAfterReturn"], json!({ "done": true }), "{v}");
    assert_eq!(v["onIsAsyncIterable"], true, "{v}");
    assert_eq!(v["onError"], "iterator-error", "{v}");
    assert_eq!(v["onErrorCleanup"], json!([0, 0]), "{v}");
    assert_eq!(v["onAbort"], json!(["AbortError", "ABORT_ERR"]), "{v}");
    assert_eq!(v["onAbortCleanup"], 0, "{v}");
    assert_eq!(
        v["onBadHighWaterMark"],
        json!([
            true,
            "RangeError",
            "ERR_OUT_OF_RANGE",
            "The value of \"options.highWaterMark\" is out of range. It must be >= 1 && <= 9007199254740991. Received 0"
        ]),
        "{v}"
    );
    assert_eq!(
        v["onBadHighWaterMarkFloat"],
        json!([
            "RangeError",
            "ERR_OUT_OF_RANGE",
            "The value of \"options.highWaterMark\" is out of range. It must be an integer. Received 1.5"
        ]),
        "{v}"
    );
    assert_eq!(
        v["onNullOptions"],
        json!([
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "The \"options\" argument must be of type object. Received null"
        ]),
        "{v}"
    );
    assert_eq!(
        v["onHighWaterMark"],
        json!([
            { "value": ["v1"], "done": false },
            { "value": ["v2"], "done": false }
        ]),
        "{v}"
    );
    assert_eq!(v["onClose"], json!({ "done": true }), "{v}");
}

#[tokio::test]
async fn events_shim_meta_monitor_warning_capture_parity() {
    let (_temp, _rt, v) = run_events_parity_fixture("events-parity-meta").await;

    // newListener fires before installation, removeListener after removal;
    // a once wrapper's original function is reported.
    assert_eq!(
        v["meta"],
        json!([
            "new:removeListener:",
            "new:x:alpha",
            "new:x:beta",
            "rem:x:wrapper",
            "rem:x:alpha"
        ]),
        "{v}"
    );
    assert_eq!(v["newListener"], json!(["q", "r"]), "{v}");

    // errorMonitor runs before the 'error' listeners and does not suppress
    // the unhandled-error throw when no 'error' listener exists.
    assert_eq!(v["errorMonitor"], json!(["monitor:m1", "error:m1"]), "{v}");
    assert_eq!(v["errorMonitorOnly"], json!(["only", null]), "{v}");
    assert_eq!(v["errorMonitorThrows"], "monitor-threw", "{v}");

    // getEventListeners unwraps once wrappers; listenerCount(type, fn)
    // matches only that listener.
    assert_eq!(v["getEventListeners"], json!([2, true, true, true]), "{v}");
    assert_eq!(v["listenerCount"], json!([1, 1, 0]), "{v}");

    // Leak warnings reach process 'warning' exactly like Node's
    // MaxListenersExceededWarning (name/type/count); max 0 disables them.
    assert_eq!(
        v["warnings"],
        json!([
            ["MaxListenersExceededWarning", "leak", 11],
            ["MaxListenersExceededWarning", "y", 4]
        ]),
        "{v}"
    );
    assert_eq!(
        v["maxValidation"],
        json!([
            [
                "RangeError",
                "ERR_OUT_OF_RANGE",
                "The value of \"setMaxListeners\" is out of range. It must be >= 0. Received -1"
            ],
            [
                "TypeError",
                "ERR_INVALID_ARG_TYPE",
                "The \"setMaxListeners\" argument must be of type number. Received type string ('3')"
            ],
            [
                "RangeError",
                "ERR_OUT_OF_RANGE",
                "The value of \"setMaxListeners\" is out of range. It must be >= 0. Received NaN"
            ]
        ]),
        "{v}"
    );
    assert_eq!(v["maxFloat"], 1.5, "{v}");
    assert_eq!(v["maxZero"], 15, "{v}");

    // captureRejections routes the async rejection to 'error' instead of the
    // process-level unhandled rejection; the static flag is an on/off switch.
    assert_eq!(v["captureCaught"], "async-fail", "{v}");
    assert_eq!(v["defaultCapture"], Value::Null, "{v}");
    assert_eq!(v["staticCapture"], true, "{v}");
    assert_eq!(v["staticRestored"], json!([false, null]), "{v}");
}
