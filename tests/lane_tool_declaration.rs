//! D5: a lane declares the tools it needs, and the lane outranks the profile.
//!
//! Two axes are under test and they are easy to conflate:
//!
//! - the **declared** set is what the model is told about. Narrowing it is
//!   always safe: the tool stays active and callable, and `tool_search` is
//!   declared in the lane's own set so an undeclared tool is still reachable.
//!   That is why the lane narrows through `hidden_tool_declarations`, which the
//!   loadout only uses to omit a declaration.
//! - the **active** set decides what is callable at all. A `Direct` tool
//!   outside it is not callable, so narrowing it can break a mode — which is
//!   exactly what `--perf-profile efficient` did to foreman before this item:
//!   its implicit selection is `read/bash/edit/write`, and a foreman session
//!   without `subagent` cannot delegate anything.
//!
//! The tests below pin both, plus the two overrides that must still win: an
//! explicit `--tools` and an undeclared-but-installed extension tool.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, BoxFuture, ToolContext, ToolExposure, ToolRegistry};
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::{
    AssistantMessage, ContentBlock, Context, Message, Model, ModelCost, ModelCostRates, StopReason,
    StreamOptions, TerminalReason, TextContent, ThinkingLevel, Usage,
};
use pir::coding_agent::ToolSelection;
use pir::config::settings::PerformanceProfile;
use pir::plugins::builtin::mode::{new_mode_plugin, COMMAND_NAME};
use pir::plugins::plugin::AgentPlugin;
use pir::plugins::{instantiate_builtin, PluginHost};
use pir::session_manager::SessionManager;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-lane-tools-{label}-{}-{}",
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
        context_window: 8192,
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

/// A registered tool with a fixed name and exposure. `default_active` mirrors
/// the real core tools, which all activate on registration.
struct FakeTool {
    name: &'static str,
    exposure: ToolExposure,
    default_active: bool,
}

impl AgentTool for FakeTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        "fixture tool"
    }
    fn parameters(&self) -> Option<Value> {
        Some(json!({ "type": "object", "properties": {} }))
    }
    fn exposure(&self) -> ToolExposure {
        self.exposure
    }
    fn default_active(&self) -> bool {
        self.default_active
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some("fixture tool".to_owned())
    }
    fn run(&self, _args: &Value, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        Box::pin(async { ToolResult::ok("ran") })
    }
}

/// Registers the tools a lane decision is judged against, plus one extension
/// tool the lane's list has never heard of.
struct LaneToolsPlugin;

const STANDARD_TOOLS: &[&str] = &[
    "read",
    "grep",
    "find",
    "ls",
    "bash",
    "edit",
    "write",
    "todo",
    "subagent",
    "tool_search",
];

impl AgentPlugin for LaneToolsPlugin {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::inline("lane-tool-declaration-test"))
    }

    fn register(&self, ctx: &mut pir::plugins::RegistrationContext<'_>) -> anyhow::Result<()> {
        for name in STANDARD_TOOLS {
            ctx.register_tool(Arc::new(FakeTool {
                name,
                exposure: ToolExposure::Direct,
                default_active: true,
            }));
        }
        // The user's own tool: not in any lane table, and not the lane's to
        // hide.
        ctx.register_tool(Arc::new(FakeTool {
            name: "my_custom_tool",
            exposure: ToolExposure::Direct,
            default_active: true,
        }));
        // A deferred tool only `tool_search` can reach.
        ctx.register_tool(Arc::new(FakeTool {
            name: "deferred_gadget",
            exposure: ToolExposure::Deferred,
            default_active: false,
        }));
        Ok(())
    }
}

/// A provider that answers "done" immediately and records every request's
/// declared tool names.
#[derive(Default)]
struct CaptureProvider {
    captured: Mutex<Vec<Vec<String>>>,
    pending_prompt: AtomicBool,
}

impl CaptureProvider {
    fn declared(&self) -> Vec<Vec<String>> {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn begin_prompt(&self) {
        self.pending_prompt.store(true, Ordering::SeqCst);
    }
}

impl Provider for CaptureProvider {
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
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(
                context
                    .tools
                    .as_ref()
                    .map(|tools| tools.iter().map(|tool| tool.name.clone()).collect())
                    .unwrap_or_default(),
            );
        self.pending_prompt.store(false, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: "fake-api".into(),
                provider: "fake".into(),
                model: "fake-model".into(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "done".into(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                timestamp: 1,
                usage: Usage::default(),
                ..AssistantMessage::default()
            },
        ));
        stream
    }
}

struct Fixture {
    session: AgentSession,
    provider: Arc<CaptureProvider>,
    _dir: TempDir,
}

fn fixture(
    label: &str,
    profile: PerformanceProfile,
    tool_selection: Option<ToolSelection>,
) -> Fixture {
    let dir = TempDir::new(label);
    let provider = Arc::new(CaptureProvider::default());
    let mut registry = ProviderRegistry::default();
    registry.set_provider(provider.clone());
    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: pir::config::settings::PerformanceSettings {
                profile: Some(profile),
                ..Default::default()
            },
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            // Lane selection is a property of a TOP-LEVEL user session, so the
            // fixture has to model one: `maybe_choose_lane` refuses a host with
            // no session file (a delegated child is an in-process ephemeral
            // session and must never size or route itself, or its brief sizes
            // Large and recurses into foreman). Without a transcript file the
            // lane is never chosen and the declaration is the un-narrowed
            // default set, which proves nothing about D5.
            session: Some(
                SessionManager::create(&dir.0.display().to_string(), &dir.0)
                    .expect("session transcript"),
            ),
            compaction: None,
            max_turns: 2,
            system_prompt: Some("base system prompt".into()),
            cwd: Some(dir.0.clone()),
            event_stream: None,
            extensions: None,
            tool_selection,
            phone_child: None,
        },
        vec![
            Arc::new(LaneToolsPlugin) as Arc<dyn AgentPlugin>,
            new_mode_plugin(),
            // Foreman is its own plugin now: the state owner (`mode`) does not
            // define it, so a fixture that drives `/mode foreman` has to load
            // the plugin that does.
            instantiate_builtin("foreman").expect("foreman builtin is compiled in"),
        ],
    );
    Fixture {
        session,
        provider,
        _dir: dir,
    }
}

/// Dispatch a native slash command the way a host does.
/// Dispatch a native slash command the way a host does, asserting it succeeded.
///
/// The `ok` check matters: `switch_mode` refuses a mode change with `ok: false`
/// (a busy session, a missing `subagent` tool), and a test that ignored the
/// outcome would silently assert against a session that never entered the mode
/// under test.
async fn command(fixture: &Fixture, name: &str, args: &str) {
    let outcome = command_result(fixture, name, args).await;
    assert!(outcome.ok, "/{name} {args} was refused: {outcome:?}");
}

async fn command_result(
    fixture: &Fixture,
    name: &str,
    args: &str,
) -> pir::extensions::CommandOutcome {
    fixture
        .session
        .plugin_host()
        .expect("plugin host")
        .dispatch_command(name, args)
        .await
        .expect("dispatch command")
}

async fn prompt(fixture: &Fixture, text: &str) {
    fixture.provider.begin_prompt();
    fixture
        .session
        .prompt(text, Arc::new(|_| {}))
        .await
        .expect("prompt");
}

/// The declared names of the first request that saw any declaration.
fn first_declared(fixture: &Fixture) -> Vec<String> {
    fixture
        .provider
        .declared()
        .into_iter()
        .find(|names| !names.is_empty())
        .unwrap_or_default()
}

fn declared_contains(names: &[String], name: &str) -> bool {
    names.iter().any(|declared| declared == name)
}

/// A prompt that sizes small: one deliverable, one named file, no sequence.
const SMALL_PROMPT: &str = "fix the duration parser in @src/duration.rs";
/// A prompt that sizes large: four deliverables.
const LARGE_PROMPT: &str =
    "- fix the parser\n- add a regression test\n- update the docs\n- wire the check into CI";

/// The last request's declared names.
fn last_declared(fixture: &Fixture) -> Vec<String> {
    let requests = fixture.provider.declared();
    requests.last().cloned().unwrap_or_default()
}

/// Run one throwaway prompt so `session_start` has fired, then switch mode.
///
/// A fresh session has no sidecar, so the plugin's `session_start` handler
/// restores normal — which would silently undo a `/mode` dispatched before the
/// first prompt. Real use is the same order: the session exists, then the user
/// switches. The warm-up prompt's own request is ignored by `last_declared`.
async fn warm_up_then(fixture: &Fixture, name: &str, args: &str) {
    prompt(fixture, "warm up").await;
    command(fixture, name, args).await;
}

// ---------------------------------------------------------------------------
// The lane narrows the declaration, and discovery still reaches the rest
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_small_lane_declares_its_own_tools_and_no_more() {
    let fixture = fixture("small", PerformanceProfile::Balanced, None);
    prompt(&fixture, SMALL_PROMPT).await;

    let names = first_declared(&fixture);
    assert!(
        !names.is_empty(),
        "the fixture's tools must reach the request, or this proves nothing"
    );
    for expected in ["read", "bash", "edit", "write", "tool_search"] {
        assert!(
            declared_contains(&names, expected),
            "a small lane must declare {expected}: {names:?}"
        );
    }
    // Tools the lane does not want advertised stay out. These are active and
    // callable; they are simply not in the request. `grep` is the interesting
    // one: it is part of `DEFAULT_TOOL_NAMES` (default-declared on a fresh
    // session), so the lane hides a tool the host would otherwise advertise —
    // a small task gets the one-file edit surface, and `tool_search` is how it
    // reaches the rest. `find`/`ls` are core tools outside the default set.
    for unexpected in ["grep", "find", "ls", "subagent", "todo"] {
        assert!(
            !declared_contains(&names, unexpected),
            "a small lane declared {unexpected}, which it should have narrowed away: {names:?}"
        );
    }
    // Six declarations is the ceiling the plan sets for this lane.
    assert!(
        names.len() <= 6,
        "a small lane must not declare more than six tools: {names:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_lane_never_hides_a_tool_the_user_installed() {
    // A lane's list is a default, not a veto: a name it has never seen is
    // somebody's extension, and hiding it would be "crippled by default".
    let fixture = fixture("custom", PerformanceProfile::Balanced, None);
    prompt(&fixture, SMALL_PROMPT).await;

    let names = first_declared(&fixture);
    assert!(
        declared_contains(&names, "my_custom_tool"),
        "an installed tool must keep its declaration: {names:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_undeclared_tool_stays_reachable_through_tool_search() {
    // The claim that makes narrowing safe: the registry is not filtered, so a
    // tool the lane did not advertise is still there to be discovered. This
    // checks the mechanism (`tool_search` is declared and the tool is
    // registered and active-by-discovery), not whether a model uses it well.
    let fixture = fixture("reach", PerformanceProfile::Balanced, None);
    prompt(&fixture, SMALL_PROMPT).await;

    let names = first_declared(&fixture);
    assert!(
        declared_contains(&names, "tool_search"),
        "discovery has to be declared, or a narrowed lane is a closed world: {names:?}"
    );
    // The registry is not filtered: a tool the lane did not advertise is still
    // registered, still callable, and `tool_search` is what reaches it.
    let host = fixture.session.plugin_host().expect("plugin host");
    let (registry, _active) = fixture.session.active_tool_snapshot(Some(host));
    assert!(
        registry.get("deferred_gadget").is_some(),
        "an undeclared tool must remain registered"
    );
    assert_eq!(
        registry.exposure_of("deferred_gadget"),
        ToolExposure::Deferred,
        "the reachable tool keeps the exposure tool_search searches"
    );
}

// ---------------------------------------------------------------------------
// The lane beats the profile (the real bug D5 fixes)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_efficient_foreman_session_still_declares_subagent() {
    // `efficient`'s implicit selection is read/bash/edit/write. Without the
    // mode's requirement, a foreman session would lose `subagent` — the one
    // tool its whole contract depends on — and could not delegate at all.
    let fixture = fixture("efficient-foreman", PerformanceProfile::Efficient, None);
    warm_up_then(&fixture, COMMAND_NAME, "foreman").await;

    prompt(&fixture, "do the task").await;

    let names = last_declared(&fixture);
    assert!(
        declared_contains(&names, "subagent"),
        "the lane must outrank the profile, or efficient ships a foreman that cannot \
         delegate: {names:?}"
    );
    assert!(
        declared_contains(&names, "read"),
        "the profile's own tools must survive too: {names:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn efficient_without_a_gated_mode_keeps_the_profiles_narrow_set() {
    // The other half: outside foreman/plan the profile still does its job. A
    // fix that always unioned the allowlist in would silently undo `efficient`.
    let fixture = fixture("efficient-normal", PerformanceProfile::Efficient, None);
    prompt(&fixture, "do the task").await;

    let names = first_declared(&fixture);
    assert!(
        !declared_contains(&names, "subagent"),
        "a plain efficient session must keep the profile's set: {names:?}"
    );
    assert!(
        declared_contains(&names, "read") && declared_contains(&names, "bash"),
        "{names:?}"
    );
}

// ---------------------------------------------------------------------------
// An explicit --tools still outranks the lane
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn an_explicit_tool_selection_beats_the_lane() {
    // The user naming tools is the most explicit statement there is. A lane
    // that unioned itself back in would be a preset overriding an instruction.
    let selection = ToolSelection {
        enabled: vec!["read".to_owned()],
        ..ToolSelection::default()
    };
    let fixture = fixture("explicit", PerformanceProfile::Balanced, Some(selection));

    prompt(&fixture, "do the task").await;

    let names = first_declared(&fixture);
    assert_eq!(
        names,
        vec!["read".to_owned()],
        "`--tools read` is an instruction; neither a lane nor a mode may add to it"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_is_refused_when_the_users_selection_leaves_no_subagent() {
    // The counterpart of the precedence rule, and the reason it is not silent:
    // a foreman session with no `subagent` cannot delegate anything, so the
    // switch fails with a reason instead of shipping a mode that does nothing.
    // The mode's requirement must not override `--tools` to "fix" this.
    let selection = ToolSelection {
        enabled: vec!["read".to_owned()],
        ..ToolSelection::default()
    };
    let fixture = fixture(
        "explicit-refused",
        PerformanceProfile::Balanced,
        Some(selection),
    );
    prompt(&fixture, "warm up").await;

    let outcome = command_result(&fixture, COMMAND_NAME, "foreman").await;
    assert!(
        !outcome.ok,
        "foreman cannot work without subagent: {outcome:?}"
    );
    let reason = outcome.error.unwrap_or_default();
    assert!(reason.contains("subagent"), "{reason}");
}

// ---------------------------------------------------------------------------
// A mode-required tool that is NOT default-active
// ---------------------------------------------------------------------------

/// A plugin shaped like the plan mode's `plan_step`: the tool only means
/// something under the plugin's contract, so it is not `default_active`, yet a
/// mode must be able to require it.
struct GatedStepPlugin;

impl AgentPlugin for GatedStepPlugin {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::inline("gated-step-test"))
    }

    fn register(&self, ctx: &mut pir::plugins::RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_tool(Arc::new(FakeTool {
            name: "gated_step",
            exposure: ToolExposure::Direct,
            default_active: false,
        }));
        Ok(())
    }

    fn required_active_tools(&self) -> Option<Vec<String>> {
        Some(vec!["gated_step".to_owned()])
    }
}

fn gated_fixture(label: &str, selection: Option<ToolSelection>) -> Fixture {
    let dir = TempDir::new(label);
    let provider = Arc::new(CaptureProvider::default());
    let mut registry = ProviderRegistry::default();
    registry.set_provider(provider.clone());
    let session = AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: pir::config::settings::PerformanceSettings {
                profile: Some(PerformanceProfile::Balanced),
                ..Default::default()
            },
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: None,
            compaction: None,
            max_turns: 2,
            system_prompt: Some("base system prompt".into()),
            cwd: Some(dir.0.clone()),
            event_stream: None,
            extensions: None,
            tool_selection: selection,
            phone_child: None,
        },
        vec![
            Arc::new(LaneToolsPlugin) as Arc<dyn AgentPlugin>,
            Arc::new(GatedStepPlugin) as Arc<dyn AgentPlugin>,
            new_mode_plugin(),
            instantiate_builtin("foreman").expect("foreman builtin is compiled in"),
        ],
    );
    Fixture {
        session,
        provider,
        _dir: dir,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_required_tool_is_active_even_with_no_override() {
    // The bug: `resolve_active_override` returned `None` on a default session,
    // and the required-tool union lived AFTER its `?`. A default-inactive tool
    // a mode demands (`plan_step` under an approved plan) therefore never
    // entered the active set, and the model's call failed with
    // "Tool plan_step not found" in a real ConPTY run.
    let fixture = gated_fixture("required-no-override", None);
    let host = fixture.session.plugin_host().expect("plugin host");
    let (registry, active) = fixture.session.active_tool_snapshot(Some(host));
    assert!(
        registry.get("gated_step").is_some(),
        "the fixture must register the required tool"
    );
    assert!(
        active.iter().any(|name| name == "gated_step"),
        "a required default-inactive tool must be active: {active:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_explicit_selection_still_beats_a_required_tool() {
    // `--tools` is the user's word; the requirement is a fallback for the
    // default-tools case only (the foreman switch refuses rather than
    // overriding an explicit selection).
    let selection = ToolSelection {
        enabled: vec!["read".to_owned()],
        ..ToolSelection::default()
    };
    let fixture = gated_fixture("required-explicit", Some(selection));
    let host = fixture.session.plugin_host().expect("plugin host");
    let (_, active) = fixture.session.active_tool_snapshot(Some(host));
    assert_eq!(
        active,
        vec!["read".to_owned()],
        "an explicit selection must not be widened by a mode's requirement"
    );
}
