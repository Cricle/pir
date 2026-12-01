//! Engine-side durable task host integration.
//!
//! These tests reuse the public provider/session types rather than rebuilding a
//! scheduler fixture: the scheduler's own B1-B4 invariants live in
//! `pir-durable/tests`, while this target verifies the `pir-core` adapter.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::common::unique_temp_path;

use pir::agent::tool_execution::ToolRegistry;
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::Provider;
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{
    AbortSignal, AssistantMessage, ContentBlock, Context, ErrorReason, Message, Model, ModelCost,
    ModelCostRates, StopReason, StreamOptions, TerminalReason, TextContent, ThinkingLevel,
    ToolCall, Usage,
};
use pir::coding_agent::task::{
    PausePolicy, SessionTranscript, TaskHost, TaskHostConfig, TaskSessionSpec,
};
use pir::coding_agent::tools::register_core_tools;
use pir::compaction::CompactionConfig;
use pir::config::settings::PerformanceSettings;
use pir::durable::harness::task_record::{
    CheckSpec, PhaseOutcome, PhaseStatus, TaskBudget, TaskPhase, TaskSpec, TaskStatus,
};
use pir::extensions::{ExtensionConfig, ExtensionHandle};
use pir::session_manager::SessionManager;
use pir::skills::SkillInfo;

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let path = unique_temp_path("task-host");
        std::fs::create_dir_all(&path).expect("create task test root");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn model() -> Model {
    Model {
        id: "task-model".into(),
        name: "Task model".into(),
        api: "fake-api".into(),
        provider: "task-provider".into(),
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
        context_window: 32_000,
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

struct StopProvider {
    model: Model,
    calls: Arc<AtomicUsize>,
    requests: Arc<std::sync::Mutex<Vec<Context>>>,
    started: Arc<tokio::sync::Notify>,
    wait_for_abort: bool,
    error: bool,
}

impl Provider for StopProvider {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "task integration provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new(
            "task test key",
            vec!["TASK_TEST_KEY".into()],
        )]
    }

    fn stream(
        &self,
        _model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context);
        self.started.notify_one();
        if self.wait_for_abort {
            let stream = AssistantMessageEventStream::new();
            let producer = stream.clone();
            let signal = options.signal.expect("task prompt passes an abort signal");
            tokio::spawn(async move {
                signal.cancelled().await;
                producer.push(AssistantMessageEventStream::error_event(
                    ErrorReason::Aborted,
                    AssistantMessage {
                        api: "fake-api".into(),
                        provider: "task-provider".into(),
                        model: "task-model".into(),
                        stop_reason: StopReason::Aborted,
                        error_message: Some("synthetic cancellation".into()),
                        ..AssistantMessage::default()
                    },
                ));
            });
            return stream;
        }
        let message = AssistantMessage {
            api: "fake-api".into(),
            provider: "task-provider".into(),
            model: "task-model".into(),
            content: if self.error {
                Vec::new()
            } else {
                vec![ContentBlock::Text(TextContent {
                    text: "phase complete".into(),
                    text_signature: None,
                })]
            },
            stop_reason: if self.error {
                StopReason::Error
            } else {
                StopReason::Stop
            },
            error_message: self.error.then(|| "synthetic provider failure".into()),
            usage: Usage {
                input: 30,
                output: 10,
                total_tokens: 40,
                ..Usage::default()
            },
            timestamp: 1,
            ..AssistantMessage::default()
        };
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

/// Succeeds on every turn, writing `marker` from its second turn onward so a
/// check that fails on the first pass succeeds after the repair turn.
struct MarkerProvider {
    model: Model,
    calls: Arc<AtomicUsize>,
    marker: PathBuf,
}

impl Provider for MarkerProvider {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "task marker provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new(
            "task test key",
            vec!["TASK_TEST_KEY".into()],
        )]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        // Call 0 is phase one, call 1 is the final phase (its check must fail),
        // so the marker appears only from the repair turn onward.
        if call >= 2 {
            std::fs::write(&self.marker, b"repaired").expect("write repair marker");
        }
        let message = AssistantMessage {
            api: "fake-api".into(),
            provider: "task-provider".into(),
            model: "task-model".into(),
            content: vec![ContentBlock::Text(TextContent {
                text: "phase complete".into(),
                text_signature: None,
            })],
            stop_reason: StopReason::Stop,
            usage: Usage {
                input: 30,
                output: 10,
                total_tokens: 40,
                ..Usage::default()
            },
            timestamp: 1,
            ..AssistantMessage::default()
        };
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

/// Calls the extension tool on each phase's first turn, then settles.
struct ExtensionProbeProvider {
    model: Model,
    calls: Arc<AtomicUsize>,
    requests: Arc<std::sync::Mutex<Vec<Context>>>,
}

impl Provider for ExtensionProbeProvider {
    #[allow(clippy::misnamed_getters)]
    fn id(&self) -> &str {
        &self.model.provider
    }

    fn name(&self) -> &str {
        "task extension probe provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new(
            "task test key",
            vec!["TASK_TEST_KEY".into()],
        )]
    }

    fn stream(
        &self,
        _model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context);
        let message = if call.is_multiple_of(2) {
            AssistantMessage {
                api: "fake-api".into(),
                provider: "task-provider".into(),
                model: "task-model".into(),
                content: vec![ContentBlock::ToolCall(ToolCall {
                    id: format!("probe-{call}"),
                    name: "task_probe".into(),
                    arguments: BTreeMap::new(),
                    thought_signature: None,
                    namespace: None,
                    arguments_error: None,
                })],
                stop_reason: StopReason::ToolUse,
                usage: Usage {
                    input: 30,
                    output: 10,
                    total_tokens: 40,
                    ..Usage::default()
                },
                timestamp: 1,
                ..AssistantMessage::default()
            }
        } else {
            AssistantMessage {
                api: "fake-api".into(),
                provider: "task-provider".into(),
                model: "task-model".into(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "phase complete".into(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                usage: Usage {
                    input: 30,
                    output: 10,
                    total_tokens: 40,
                    ..Usage::default()
                },
                timestamp: 1,
                ..AssistantMessage::default()
            }
        };
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

fn session_spec(
    registry: ProviderRegistry,
    transcript: Option<SessionTranscript>,
    agent_dir: Option<PathBuf>,
) -> TaskSessionSpec {
    TaskSessionSpec {
        provider_registry: Arc::new(registry),
        model: model(),
        api_key: Some("task-test-key".into()),
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        compaction: None::<CompactionConfig>,
        performance: PerformanceSettings::default(),
        default_max_turns: 4,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        cwd: Some(std::env::temp_dir()),
        agent_dir,
        extensions: None,
        tool_selection: None,
        transcript,
        skills: Vec::new(),
        prompt_templates: Vec::new(),
    }
}

async fn host(
    root: &std::path::Path,
    error: bool,
    pause: Option<PausePolicy>,
) -> (
    TaskHost,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<Vec<Context>>>,
    Arc<tokio::sync::Notify>,
    PathBuf,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StopProvider {
        model: model(),
        calls: Arc::clone(&calls),
        requests: Arc::clone(&requests),
        started: Arc::clone(&started),
        wait_for_abort: false,
        error,
    }));
    let mut transcript_manager =
        SessionManager::create(&std::env::temp_dir().to_string_lossy(), root)
            .expect("create test transcript");
    transcript_manager
        .append_custom_entry("task-test", Some(serde_json::json!({"created": true})))
        .expect("materialize test transcript");
    let transcript_path = transcript_manager
        .session_file()
        .expect("persistent session file")
        .to_path_buf();
    drop(transcript_manager);
    let agent_dir = root.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    let session = session_spec(
        registry,
        Some(SessionTranscript {
            path: transcript_path.clone(),
            dir: root.to_path_buf(),
        }),
        Some(agent_dir),
    );
    let host = TaskHost::open(TaskHostConfig {
        store: root.join("durable"),
        session,
        lane: Some("medium".into()),
        lane_reason: Some("integration test".into()),
        now: None,
        timers: None,
        pause,
    })
    .await
    .expect("open task host");
    (host, calls, requests, started, transcript_path)
}

fn spec(checks: Vec<CheckSpec>) -> TaskSpec {
    TaskSpec::new(
        "integration objective",
        vec![
            TaskPhase::new("first", "do the first phase"),
            TaskPhase::new("second", "do the second phase"),
        ],
    )
    .with_budget(TaskBudget {
        max_turns: 8,
        max_tokens: 1_000,
    })
    .with_checks(checks)
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_runs_two_phases_and_debits_one_budget() {
    let root = TestRoot::new();
    let (host, calls, requests, _started, _transcript) = host(root.path(), false, None).await;
    let outcome = host.run_task(spec(Vec::new())).await.expect("run task");
    assert_eq!(outcome.view.status, TaskStatus::Verified);
    assert_eq!(outcome.view.attempts.len(), 2);
    assert_eq!(outcome.view.budget.max_turns, 6);
    assert_eq!(outcome.view.budget.max_tokens, 920);
    assert_eq!(outcome.view.lane.as_deref(), Some("medium"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let requests = requests.lock().expect("provider requests").clone();
    assert_eq!(requests.len(), 2);
    for (request, phase) in requests.iter().zip(["first", "second"]) {
        assert!(
            request.messages.iter().any(|message| matches!(
                message,
                Message::User(user) if user.content.iter().any(|block| matches!(
                    block,
                    ContentBlock::Text(text)
                        if text.text.contains(&format!("Phase `{phase}`"))
                ))
            )),
            "phase {phase} must receive its own phase instruction"
        );
        // The objective is the transcript's opening message, not repeated on
        // every phase prompt: restating it would spend prompt tokens per phase
        // on text the model already read.
        let objective_mentions = request
            .messages
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    Message::User(user) if user.content.iter().any(|block| matches!(
                        block,
                        ContentBlock::Text(text) if text.text.contains("integration objective")
                    ))
                )
            })
            .count();
        assert!(
            objective_mentions <= 1,
            "phase {phase} must not repeat the objective (found {objective_mentions})"
        );
    }
    assert!(
        requests[1].messages.iter().any(|message| matches!(
            message,
            Message::Assistant(assistant) if assistant.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text(text) if text.text == "phase complete"
            ))
        )),
        "phase two must see phase one's committed transcript"
    );
    host.close().await.expect("close host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_applies_prompt_resources_and_append() {
    let root = TestRoot::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StopProvider {
        model: model(),
        calls: Arc::clone(&calls),
        requests: Arc::clone(&requests),
        started: Arc::new(tokio::sync::Notify::new()),
        wait_for_abort: false,
        error: false,
    }));
    let skill_path = root.path().join("SKILL.md");
    std::fs::write(&skill_path, "# sentinel skill\n").expect("write skill");
    let mut session = session_spec(registry, None, Some(root.path().join("agent")));
    let mut tools = ToolRegistry::new();
    register_core_tools(&mut tools);
    session.tools = tools;
    session.append_system_prompt = vec!["APPEND-SENTINEL".into()];
    session.skills = vec![SkillInfo {
        name: "sentinel-skill".into(),
        description: "sentinel description".into(),
        path: skill_path,
        disable_model_invocation: false,
    }];
    let host = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session,
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("open task host");
    let outcome = host.run_task(spec(Vec::new())).await.expect("run task");
    assert_eq!(outcome.view.status, TaskStatus::Verified);
    let requests = requests.lock().expect("provider requests").clone();
    let prompt = requests[0]
        .system_prompt
        .as_deref()
        .expect("derived system prompt");
    assert!(
        prompt.contains("APPEND-SENTINEL"),
        "append missing: {prompt}"
    );
    assert!(
        prompt.contains("sentinel-skill"),
        "discovered skill missing: {prompt}"
    );
    host.close().await.expect("close host");
}

#[test]
fn advisory_lane_is_metadata_only() {
    let small = pir::coding_agent::task::advisory_lane(
        "fix one line",
        &[TaskPhase::new("execute", "fix one line")],
    )
    .expect("lane");
    assert_eq!(small.0, "small");
    let large = pir::coding_agent::task::advisory_lane(
        "1. fix A\n2. fix B\n3. fix C\n4. fix D",
        &[
            TaskPhase::new("first", "1. fix A\n2. fix B"),
            TaskPhase::new("second", "3. fix C\n4. fix D"),
        ],
    )
    .expect("lane");
    assert_eq!(large.0, "large");
}

async fn probe_extension(root: &std::path::Path) -> (ExtensionHandle, PathBuf) {
    let log = root.join("extension-events.log");
    let source = r#"import fs from "node:fs";
const LOG = __LOG__;
export default function (pi) {
  fs.appendFileSync(LOG, "factory\n");
  pi.on("session_start", () => fs.appendFileSync(LOG, "start\n"));
  pi.on("session_shutdown", () => fs.appendFileSync(LOG, "shutdown\n"));
  pi.registerTool({
    name: "task_probe",
    description: "Probe the task extension runtime.",
    parameters: { type: "object", properties: {} },
    async execute() {
      fs.appendFileSync(LOG, "tool\n");
      return { content: [{ type: "text", text: "probe-ok" }] };
    },
  });
}
"#
    .replace(
        "__LOG__",
        &serde_json::to_string(log.to_string_lossy().as_ref()).expect("log path literal"),
    );
    let path = root.join("probe.ts");
    std::fs::write(&path, source).expect("write extension");
    let runtime = ExtensionHandle::start(ExtensionConfig {
        cwd: root.to_path_buf(),
        mode: "print".to_string(),
        has_ui: false,
        model: Some("task-model".to_string()),
        session_id: None,
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    })
    .expect("start extension runtime");
    let result = runtime
        .load(std::slice::from_ref(&path))
        .await
        .expect("load extension");
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    runtime.set_path_plan(vec![path]);
    (runtime, log)
}

#[test]
fn task_budget_overrides_efficient_profile_implicit_caps() {
    use pir::coding_agent::task::phase_performance_for_task;
    use pir::config::settings::PerformanceProfile;

    let efficient = PerformanceSettings {
        profile: Some(PerformanceProfile::Efficient),
        ..PerformanceSettings::default()
    };
    // The task's declared 500 turns / 500k tokens must not be silently cut to
    // the efficient profile's 48 turns / 250k tokens.
    let performance = phase_performance_for_task(
        &efficient,
        &TaskBudget {
            max_turns: 500,
            max_tokens: 500_000,
        },
    );
    assert_eq!(performance.hard_turn_budget, Some(0));
    assert_eq!(performance.max_total_tokens, Some(500_000));
    assert_eq!(performance.soft_turn_budget, Some(24));

    // An uncapped task stays uncapped: the profile's implicit token cap is not
    // allowed to become an undeclared limit.
    let unlimited = phase_performance_for_task(
        &efficient,
        &TaskBudget {
            max_turns: u64::MAX,
            max_tokens: 0,
        },
    );
    assert_eq!(unlimited.max_total_tokens, Some(0));

    // A smaller explicit user cap is preserved as a ceiling.
    let explicit = PerformanceSettings {
        profile: Some(PerformanceProfile::Efficient),
        max_total_tokens: Some(100_000),
        ..PerformanceSettings::default()
    };
    let explicit_cap = phase_performance_for_task(
        &explicit,
        &TaskBudget {
            max_turns: u64::MAX,
            max_tokens: 500_000,
        },
    );
    assert_eq!(explicit_cap.max_total_tokens, Some(100_000));
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_reuses_one_extension_runtime_across_phases() {
    let root = TestRoot::new();
    let (runtime, log) = probe_extension(root.path()).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(ExtensionProbeProvider {
        model: model(),
        calls: Arc::clone(&calls),
        requests: Arc::clone(&requests),
    }));
    let mut session = session_spec(registry, None, Some(root.path().join("agent")));
    session.extensions = Some(runtime);
    let host = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session,
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("open task host");
    let outcome = host.run_task(spec(Vec::new())).await.expect("run task");
    assert_eq!(outcome.view.status, TaskStatus::Verified);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let requests = requests.lock().expect("provider requests").clone();
    for request in [&requests[0], &requests[2]] {
        assert!(
            request
                .tools
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|tool| tool.name == "task_probe")),
            "each phase must see the extension tool: {:?}",
            request.tools
        );
    }
    let last = requests.last().expect("second phase settled");
    assert!(
        last.messages
            .iter()
            .filter(|message| matches!(
                message,
                Message::ToolResult(result)
                    if result.tool_name == "task_probe"
                        && result.content.iter().any(|block| matches!(
                            block,
                            ContentBlock::Text(text) if text.text.contains("probe-ok")
                        ))
            ))
            .count()
            >= 1,
        "the extension tool result must reach the provider: {:?}",
        last.messages
    );
    host.close().await.expect("close host");
    let events = std::fs::read_to_string(&log).expect("read extension log");
    assert_eq!(
        events.lines().filter(|line| *line == "factory").count(),
        1,
        "{events}"
    );
    assert_eq!(
        events.lines().filter(|line| *line == "start").count(),
        2,
        "one session_start per phase: {events}"
    );
    assert_eq!(
        events.lines().filter(|line| *line == "tool").count(),
        2,
        "{events}"
    );
    assert_eq!(
        events.lines().filter(|line| *line == "shutdown").count(),
        1,
        "the shared JS runtime shuts down once at host close: {events}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_rejects_duplicate_phase_names() {
    let root = TestRoot::new();
    let (host, _, _, _, _) = host(root.path(), false, None).await;
    let error = match host
        .run_task(TaskSpec::new(
            "duplicate objective",
            vec![
                TaskPhase::new("same", "first"),
                TaskPhase::new("same", "second"),
            ],
        ))
        .await
    {
        Ok(_) => panic!("duplicate phase names must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("repeats phase name"));
    host.close().await.expect("close host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_records_provider_error_as_failed() {
    let root = TestRoot::new();
    let (host, calls, _requests, _started, _transcript) = host(root.path(), true, None).await;
    let outcome = host.run_task(spec(Vec::new())).await.expect("settled task");
    assert_eq!(outcome.view.status, TaskStatus::Failed);
    assert_eq!(outcome.view.attempts[0].status, PhaseStatus::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    host.close().await.expect("close host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_enforces_a_declared_check_after_the_phase() {
    let root = TestRoot::new();
    let (host, calls, _requests, _started, _transcript) = host(root.path(), false, None).await;
    let outcome = host
        .run_task(spec(vec![CheckSpec::new("exit 7", ".")]))
        .await
        .expect("settled task");
    assert_eq!(outcome.view.status, TaskStatus::Unverified);
    assert_eq!(outcome.view.attempts.len(), 2);
    assert_eq!(outcome.view.attempts[0].status, PhaseStatus::Ran);
    assert_eq!(outcome.view.attempts[1].status, PhaseStatus::CheckFailed);
    assert!(outcome.view.attempts[1].phase.contains("second"));
    // Two phases, then exactly one repair turn for the failed final check.
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    host.close().await.expect("close host");
}

/// A failed acceptance check earns one repair turn in the same session: the
/// retried check passes, so the task verifies instead of ending `Unverified`.
#[tokio::test(flavor = "current_thread")]
async fn task_host_repairs_a_failed_check_and_then_verifies() {
    let root = TestRoot::new();
    let marker = root.path().join("repair-marker");
    // The check runs with the task cwd, so a relative name avoids embedding a
    // temp path (which differs per platform and may contain spaces).
    let check = "test -f repair-marker".to_string();

    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(MarkerProvider {
        model: model(),
        calls: Arc::clone(&calls),
        marker,
    }));
    let mut transcript_manager =
        SessionManager::create(&std::env::temp_dir().to_string_lossy(), root.path())
            .expect("create test transcript");
    transcript_manager
        .append_custom_entry("task-test", Some(serde_json::json!({"created": true})))
        .expect("materialize test transcript");
    let transcript_path = transcript_manager
        .session_file()
        .expect("persistent session file")
        .to_path_buf();
    drop(transcript_manager);
    let agent_dir = root.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    let session = session_spec(
        registry,
        Some(SessionTranscript {
            path: transcript_path,
            dir: root.path().to_path_buf(),
        }),
        Some(agent_dir),
    );
    let host = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session,
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("open task host");

    let outcome = host
        .run_task(
            // A generous budget: the repair turn must be spent on fixing the
            // check, not on exhausting the task budget (which would settle
            // `OutOfBudget` and mask what this test is about).
            TaskSpec::new(
                "integration objective",
                vec![
                    TaskPhase::new("first", "do the first phase"),
                    TaskPhase::new("second", "do the second phase"),
                ],
            )
            .with_budget(TaskBudget {
                max_turns: 16,
                max_tokens: 100_000,
            })
            .with_checks(vec![CheckSpec::new(
                check,
                root.path().to_string_lossy().into_owned(),
            )]),
        )
        .await
        .expect("settled task");
    assert_eq!(
        outcome.view.status,
        TaskStatus::Verified,
        "phases: {:?}, provider calls: {}",
        outcome.view.attempts,
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(outcome.view.attempts[0].status, PhaseStatus::Ran);
    assert_eq!(outcome.view.attempts[1].status, PhaseStatus::Ran);
    // Phase one, phase two, then one repair turn.
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    host.close().await.expect("close host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_reopens_completed_record_without_rerunning_phases() {
    let root = TestRoot::new();
    let store = root.path().join("durable");
    let (host, _, _requests, _started, transcript) = host(root.path(), false, None).await;
    let outcome = host.run_task(spec(Vec::new())).await.expect("run task");
    let id = outcome.id;
    host.close().await.expect("close first host");

    let reopened_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StopProvider {
        model: model(),
        calls: Arc::clone(&reopened_calls),
        requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        started: Arc::new(tokio::sync::Notify::new()),
        wait_for_abort: false,
        error: false,
    }));
    let reopened = TaskHost::open(TaskHostConfig {
        store,
        session: session_spec(
            registry,
            Some(SessionTranscript {
                path: transcript,
                dir: root.path().to_path_buf(),
            }),
            Some(root.path().join("agent")),
        ),
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("reopen task host");
    let record = reopened.resume_task(id).await.expect("resume task");
    assert_eq!(record.id, id);
    assert_eq!(record.view.status, TaskStatus::Verified);
    assert_eq!(record.view.attempts.len(), 2);
    assert_eq!(reopened_calls.load(Ordering::SeqCst), 0);
    reopened.close().await.expect("close reopened host");
}
#[tokio::test(flavor = "current_thread")]
async fn task_host_cancels_in_flight_phase_from_context() {
    let root = TestRoot::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StopProvider {
        model: model(),
        calls: Arc::clone(&calls),
        requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        started: Arc::clone(&started),
        wait_for_abort: true,
        error: false,
    }));
    let host = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session: session_spec(registry, None, None),
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("open task host");
    let runner = host.phase_runner();
    let context = pir::durable::Context::with_signal(AbortSignal::new());
    let signal = Arc::clone(context.signal().expect("context signal"));
    let phase = TaskPhase::new("running", "wait for cancellation");
    let budget = TaskBudget {
        max_turns: 2,
        max_tokens: 100,
    };
    let run = tokio::spawn(async move {
        runner
            .run_phase(&phase, "cancel objective", &budget, &[], context)
            .await
    });
    started.notified().await;
    signal.abort();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("cancellation must settle the phase")
        .expect("phase task join")
        .expect("runner returns a phase outcome");
    assert_eq!(result.status, PhaseStatus::Cancelled);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    host.close().await.expect("close task host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_store_lock_releases_on_close() {
    let root = TestRoot::new();
    let (host, _, _, _, _) = host(root.path(), false, None).await;
    let second = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session: session_spec(ProviderRegistry::default(), None, None),
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await;
    assert!(matches!(second, Err(error) if error.to_string().contains("already in use")));
    host.close().await.expect("close first host");
    let reopened = TaskHost::open(TaskHostConfig {
        store: root.path().join("durable"),
        session: session_spec(ProviderRegistry::default(), None, None),
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .expect("store lock releases on close");
    reopened.close().await.expect("close reopened host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_drop_releases_the_store_lock_without_close() {
    let root = TestRoot::new();
    let (host, _, _, _, _) = host(root.path(), false, None).await;
    drop(host);

    // The fallback teardown is async (storage close precedes the unlock), so
    // poll under a deadline instead of assuming one scheduling turn finishes
    // it. Bounded: a lost unlock fails the test rather than hanging it.
    let store = root.path().join("durable");
    let reopened = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut last: Option<String> = None;
        loop {
            match TaskHost::open(TaskHostConfig {
                store: store.clone(),
                session: session_spec(ProviderRegistry::default(), None, None),
                lane: None,
                lane_reason: None,
                now: None,
                timers: None,
                pause: None,
            })
            .await
            {
                Ok(host) => return (host, last),
                Err(error) => last = Some(error.to_string()),
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the dropped host never released {}", store.display()));
    let (reopened, _) = reopened;
    reopened.close().await.expect("close reopened host");
}

#[tokio::test(flavor = "current_thread")]
async fn task_host_phase_observes_an_already_aborted_context() {
    let root = TestRoot::new();
    let (host, calls, _, _, _) = host(root.path(), false, None).await;
    let signal = AbortSignal::new();
    signal.abort();
    let outcome = host
        .phase_runner()
        .run_phase(
            &TaskPhase::new("cancel", "cancelled phase"),
            "cancel objective",
            &TaskBudget {
                max_turns: 2,
                max_tokens: 100,
            },
            &[],
            pir::durable::Context::with_signal(signal),
        )
        .await
        .expect("cancelled phase returns a cancellation outcome");
    assert_eq!(outcome.status, PhaseStatus::Cancelled);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    host.close().await.expect("close host");
}

#[tokio::test(flavor = "current_thread")]
async fn engine_phase_runner_applies_host_pause_policy() {
    let root = TestRoot::new();
    let expected_until = 1_700_000_000_000;
    let pause: PausePolicy =
        Arc::new(move |phase, _spend| (phase.name == "first").then_some(expected_until));
    let (host, calls, _requests, _, _) = host(root.path(), false, Some(pause)).await;
    let runner = host.phase_runner();
    let phase = TaskPhase::new("first", "pause after this");
    let budget = TaskBudget {
        max_turns: 2,
        max_tokens: 100,
    };
    let outcome: PhaseOutcome = runner
        .run_phase(
            &phase,
            "pause objective",
            &budget,
            &[],
            pir::durable::Context::background(),
        )
        .await
        .expect("phase runs");
    assert_eq!(outcome.pause_until, Some(expected_until));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    host.close().await.expect("close host");
}

/// A failed check that dumps a large log must not copy that log verbatim into
/// the durable record, the diagnostic line and the model's repair prompt.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_check_bounds_the_output_it_records() {
    let root = TestRoot::new();
    let (host, _calls, _requests, _started, _transcript) = host(root.path(), false, None).await;
    let outcome = host
        .phase_runner()
        .run_phase(
            &TaskPhase::new("final", "finish the work"),
            "bounded output objective",
            &TaskBudget {
                max_turns: 2,
                max_tokens: 0,
            },
            &[CheckSpec::new("seq 1 40000 >&2; exit 9", ".")],
            pir::durable::Context::background(),
        )
        .await
        .expect("phase returns an outcome");
    assert_eq!(outcome.status, PhaseStatus::CheckFailed);
    let note = outcome.note.as_deref().expect("the check records why");
    assert!(
        note.chars().count() < 4_000,
        "the note must be bounded, got {} chars",
        note.chars().count()
    );
    host.close().await.expect("close host");
}

/// A cancellation that lands while an acceptance check is running must abort
/// the check, not wait out `TASK_CHECK_TIMEOUT`.
///
/// `run_check` now races the external signal against the check directly
/// instead of forwarding it through a spawned watcher, so the signal's effect
/// is decided by this call rather than by a task that outlives it.
#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_phase_stops_its_running_check() {
    let root = TestRoot::new();
    let (host, _calls, _requests, _started, _transcript) = host(root.path(), false, None).await;
    let context = pir::durable::Context::with_signal(AbortSignal::new());
    let signal = Arc::clone(context.signal().expect("context signal"));
    let long = if cfg!(windows) {
        "ping -n 30 127.0.0.1 > NUL"
    } else {
        "sleep 30"
    };
    let check = CheckSpec::new(long, ".");
    let runner = host.phase_runner();
    let run = tokio::spawn(async move {
        runner
            .run_phase(
                &TaskPhase::new("final", "finish the work"),
                "cancelled check objective",
                &TaskBudget {
                    max_turns: 2,
                    max_tokens: 0,
                },
                &[check],
                context,
            )
            .await
    });
    // Let the provider phase finish and the check start, then cancel.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    signal.abort();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("a cancelled check must not wait out its timeout")
        .expect("phase task join")
        .expect("runner returns a phase outcome");
    assert_eq!(
        outcome.status,
        PhaseStatus::Cancelled,
        "the check's cancellation is the phase's verdict"
    );
    host.close().await.expect("close host");
}
