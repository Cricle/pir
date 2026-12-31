//! Plugin-defined modes: the `registerMode` channel, end to end.
//!
//! This is the acceptance test for the split. `foreman` and `plan` became two
//! ordinary builtins that each contribute a [`ModeDefinition`]; if the engine
//! still knew those two by name, a *third-party* label could not work. So the
//! tests below register a mode the engine has never heard of (`audit`) and
//! drive it through the same public surface a user has:
//!
//! 1. a plugin's definition is discoverable through `ModeService`;
//! 2. `/mode audit` enters it, and its own prompt section and tool allowlist
//!    take effect — with the baseline untouched in between;
//! 3. the mode host refuses a label no loaded plugin defines;
//! 4. a host that did not load `builtin:plan` has no `submit_plan` and cannot
//!    enter plan mode — which is what "the mode belongs to the plugin" means.
//!
//! What must stay true regardless of who defines a mode: the mode host is the
//! single owner of the active mode and the `"mode"`/`"mode_phase"` cells, and
//! duplicate labels resolve first-wins the way tools and commands do.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};

use pir::plugins::builtin::mode::Phase;
use pir::plugins::context::PluginContext;
use pir::plugins::mode_registry::{EvidenceSpec, ModeDefinition, ModeInstallError, ModeRegistry};
use pir::plugins::services::{
    ExtensionMode, PluginServices, ServiceResult, SessionService, StatusService, ToolInfo,
};
use pir::plugins::{
    instantiate_builtin, AgentPlugin, EventInterest, PluginHost, PluginRegistrations,
    RegistrationContext,
};

const AUDIT_SECTION: &str = "audit_mode";

/// The prompt contract of a mode the engine has never seen. The text is
/// distinctive on purpose: asserting it reaches the system prompt is how the
/// test proves the definition (not a builtin) supplied it.
const AUDIT_PROMPT: &str = "<audit_mode>\nYou are auditing the tree read-only.\n</audit_mode>";

/// A mode defined entirely by a test plugin.
struct AuditPlugin;

impl AgentPlugin for AuditPlugin {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::builtin("audit"))
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_mode(
            ModeDefinition::new("audit", AUDIT_SECTION, |_| AUDIT_PROMPT.to_owned())
                .read_only(&["read", "grep", "find", "ls"])
                .initial_phase(Phase::Review)
                .switch_message("Audit mode enabled: read-only inspection."),
        );
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::None
    }
}

#[derive(Default)]
struct FakeStatus {
    cells: Mutex<Vec<(String, String)>>,
}

impl FakeStatus {
    fn text(&self, key: &str) -> Option<String> {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(cell, _)| cell == key)
            .map(|(_, text)| text.clone())
    }
}

impl StatusService for FakeStatus {
    fn set_status(&self, key: &str, text: Option<&str>) {
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match text {
            Some(text) => {
                if let Some((_, slot)) = cells.iter_mut().find(|(cell, _)| cell == key) {
                    *slot = text.to_owned();
                } else {
                    cells.push((key.to_owned(), text.to_owned()));
                }
            }
            None => cells.retain(|(cell, _)| cell != key),
        }
    }
}

struct FakeSession {
    idle: AtomicBool,
    active: Vec<String>,
    all: Vec<ToolInfo>,
}

impl FakeSession {
    fn new(active: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            idle: AtomicBool::new(true),
            active: active.iter().map(|name| (*name).to_owned()).collect(),
            all: active
                .iter()
                .map(|name| {
                    serde_json::from_value(json!({ "name": name })).expect("tool info fixture")
                })
                .collect(),
        })
    }
}

impl SessionService for FakeSession {
    fn is_idle(&self) -> bool {
        self.idle.load(Ordering::SeqCst)
    }

    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Headless
    }

    fn active_tools(&self) -> Arc<[Arc<str>]> {
        self.active
            .iter()
            .map(|name| Arc::<str>::from(name.as_str()))
            .collect::<Vec<_>>()
            .into()
    }

    fn all_tools(&self) -> Arc<[ToolInfo]> {
        self.all.clone().into()
    }
}

/// The mode host plus whatever mode plugins the case calls for.
fn host_with(plugins: Vec<Arc<dyn AgentPlugin>>, status: Arc<FakeStatus>) -> PluginHost {
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(FakeSession::new(&[
                "read",
                "grep",
                "subagent",
                "bash",
                "submit_plan",
            ]))
            .with_status(status)
            .build(),
    );
    host
}

fn mode_host() -> Arc<dyn AgentPlugin> {
    instantiate_builtin("mode").expect("mode builtin is compiled in")
}

async fn emit_prompt(host: &PluginHost) -> Value {
    let mut payload = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": "look at @src/lib.rs",
        "systemPrompt": "base prompt",
        "systemPromptOptions": { "sections": {} }
    });
    let outcome = host
        .emit("before_agent_start", &mut payload)
        .await
        .expect("emit before_agent_start");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    payload
}

// ---------------------------------------------------------------------------
// The registry itself
// ---------------------------------------------------------------------------

#[test]
fn a_registry_keeps_registration_order_and_names_the_owner() {
    let mut registry = ModeRegistry::new();
    registry
        .install(
            ModeDefinition::new("beta", "beta_mode", |_| "beta".to_owned()),
            "some/plugin",
        )
        .expect("install beta");
    registry
        .install(
            ModeDefinition::new("alpha", "alpha_mode", |_| "alpha".to_owned()),
            "other/plugin",
        )
        .expect("install alpha");

    // Registration order, not alphabetical: this is the order `/mode` lists.
    assert_eq!(registry.labels(), vec!["beta", "alpha"]);
    assert_eq!(registry.owner("alpha"), Some("other/plugin"));
    assert_eq!(registry.len(), 2);
    // `normal` always resolves; it is the absence of a mode, not a definition.
    assert!(registry.contains("normal"));
    assert!(!registry.contains("audit"));
}

#[test]
fn the_first_definition_of_a_label_wins() {
    let mut registry = ModeRegistry::new();
    registry
        .install(
            ModeDefinition::new("audit", "first", |_| "first".to_owned()),
            "plugin-a",
        )
        .expect("first install");
    let error = registry
        .install(
            ModeDefinition::new("audit", "second", |_| "second".to_owned()),
            "plugin-b",
        )
        .expect_err("a duplicate must be refused");
    match error {
        ModeInstallError::Duplicate { label, existing } => {
            assert_eq!(label, "audit");
            assert_eq!(existing, "plugin-a");
        }
        other => panic!("expected a duplicate error, got {other:?}"),
    }
    // The refusal must not have replaced the winner.
    assert_eq!(
        registry.get("audit").expect("kept").section.as_ref(),
        "first"
    );
    assert_eq!(registry.len(), 1);
}

#[test]
fn a_label_that_is_not_one_token_is_refused() {
    let mut registry = ModeRegistry::new();
    for label in ["", "  ", "two words", "normal"] {
        let error = registry
            .install(
                ModeDefinition::new(label, "section", |_| String::new()),
                "plugin",
            )
            .expect_err("invalid label");
        assert!(
            matches!(error, ModeInstallError::InvalidLabel(_)),
            "`{label}`: {error:?}"
        );
    }
    assert!(registry.is_empty());
}

#[test]
fn a_persisted_label_whose_plugin_is_gone_resolves_to_the_baseline() {
    let mut registry = ModeRegistry::new();
    registry
        .install(
            ModeDefinition::new("audit", "audit_mode", |_| String::new()),
            "plugin",
        )
        .expect("install");

    assert!(registry.resolve("audit").expect("defined").is_some());
    assert!(registry.resolve("normal").expect("baseline").is_none());
    // The caller must be able to tell "not defined" from "baseline", so an
    // unregistered label is an error naming it rather than an `Ok(None)`.
    assert_eq!(registry.resolve("gone").err(), Some("gone"));
}

// ---------------------------------------------------------------------------
// The host folds definitions into the service
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn plugins_definitions_reach_the_mode_service() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(vec![mode_host(), Arc::new(AuditPlugin)], status);

    let registry = host.current_mode_registry();
    assert_eq!(registry.labels(), vec!["audit"]);
    let definition = registry.get("audit").expect("audit is installed");
    assert!(definition.read_only);
    assert_eq!(definition.section.as_ref(), AUDIT_SECTION);
    assert_eq!(
        definition.allowed_tools.as_ref(),
        ["read", "grep", "find", "ls"]
    );

    // The same registry is what the bound context exposes, so a plugin can
    // enumerate modes without a host-specific accessor.
    let context = host.context().expect("context bound");
    let service = context.modes().expect("mode service bound");
    assert_eq!(service.labels(), vec!["audit".to_owned()]);
    assert_eq!(
        service.definition("audit").expect("json view")["section"],
        json!(AUDIT_SECTION)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_builtin_modes_come_from_their_own_plugins() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(
        vec![
            mode_host(),
            instantiate_builtin("foreman").expect("foreman builtin"),
            instantiate_builtin("plan").expect("plan builtin"),
        ],
        status,
    );
    let registry = host.current_mode_registry();
    assert_eq!(registry.labels(), vec!["foreman", "plan"]);
    assert_eq!(registry.owner("foreman"), Some("builtin:foreman"));
    assert_eq!(registry.owner("plan"), Some("builtin:plan"));

    // And the mode host itself defines nothing: it is the state owner, not a
    // mode. If it did, disabling both mode plugins would not remove them.
    let host = host_with(vec![mode_host()], Arc::new(FakeStatus::default()));
    assert!(
        host.current_mode_registry().is_empty(),
        "the mode host must contribute no definition of its own"
    );
}

// ---------------------------------------------------------------------------
// End to end: the engine runs a mode it has never heard of
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_plugin_defined_mode_is_enterable_and_owns_its_prompt_and_tools() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(
        vec![mode_host(), Arc::new(AuditPlugin)],
        Arc::clone(&status),
    );

    // Before any switch the baseline applies: no mode cell, no mode section.
    let payload = emit_prompt(&host).await;
    assert_eq!(status.text("mode"), None, "the baseline publishes no badge");
    assert!(
        payload["systemPromptOptions"]["sections"]
            .get(AUDIT_SECTION)
            .is_none(),
        "an inactive mode must not write its section: {payload}"
    );

    let outcome = host
        .dispatch_command("mode", "audit")
        .await
        .expect("command resolves");
    assert!(outcome.ok, "{outcome:?}");

    // The mode host published the badge, from the definition's own label.
    assert_eq!(status.text("mode").as_deref(), Some("MODE: AUDIT"));
    // The phase is the definition's initial phase, not a builtin default.
    assert_eq!(status.text("mode_phase").as_deref(), Some("PHASE: REVIEW"));

    // The definition's prompt is what the model is told, verbatim.
    let payload = emit_prompt(&host).await;
    assert_eq!(
        payload["systemPromptOptions"]["sections"][AUDIT_SECTION],
        json!(AUDIT_PROMPT),
        "{payload}"
    );

    // And its allowlist is the fence: a mutation is refused even though the
    // session advertises the tool, because the definition does not allow it.
    let mut call = json!({
        "type": "tool_call",
        "toolCallId": "call-1",
        "toolName": "bash",
        "input": { "command": "rm -rf target" }
    });
    let result = host.emit("tool_call", &mut call).await.expect("emit");
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.result["block"], json!(true), "{result:?}");

    // A read is allowed, so the fence is the allowlist and not "block
    // everything in a plugin-defined mode".
    let mut call = json!({
        "type": "tool_call",
        "toolCallId": "call-2",
        "toolName": "read",
        "input": { "path": "src/lib.rs" }
    });
    let result = host.emit("tool_call", &mut call).await.expect("emit");
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_ne!(
        result.result["block"],
        json!(true),
        "a read must pass under a read-only definition: {result:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn switching_out_of_a_plugin_mode_clears_everything_it_published() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(
        vec![mode_host(), Arc::new(AuditPlugin)],
        Arc::clone(&status),
    );

    host.dispatch_command("mode", "audit")
        .await
        .expect("enter audit");
    assert!(status.text("mode").is_some());

    let outcome = host
        .dispatch_command("mode", "normal")
        .await
        .expect("leave audit");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(status.text("mode"), None, "the badge is withdrawn");
    let payload = emit_prompt(&host).await;
    assert!(
        payload["systemPromptOptions"]["sections"]
            .get(AUDIT_SECTION)
            .is_none(),
        "the inactive mode must stop writing its section: {payload}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_unknown_label_is_refused_and_the_usage_names_only_loaded_modes() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(vec![mode_host(), Arc::new(AuditPlugin)], status);

    let outcome = host
        .dispatch_command("mode", "deploy")
        .await
        .expect("command resolves");
    assert!(!outcome.ok, "an unknown mode must be refused: {outcome:?}");
    let error = outcome.error.unwrap_or_default();
    assert!(
        error.contains("audit"),
        "the usage must offer the loaded modes: {error}"
    );
    assert!(
        !error.contains("foreman") && !error.contains("plan"),
        "it must not advertise modes this host did not load: {error}"
    );
}

// ---------------------------------------------------------------------------
// The mode belongs to the plugin: load one, not the other
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_host_without_builtin_plan_has_no_submit_plan_and_no_plan_mode() {
    let status = Arc::new(FakeStatus::default());
    // The mode state owner and foreman, but NOT plan.
    let host = host_with(
        vec![
            mode_host(),
            instantiate_builtin("foreman").expect("foreman builtin"),
        ],
        status,
    );

    assert_eq!(host.current_mode_registry().labels(), vec!["foreman"]);

    let outcome = host
        .dispatch_command("mode", "plan")
        .await
        .expect("command resolves");
    assert!(
        !outcome.ok,
        "plan mode must not exist without `builtin:plan`: {outcome:?}"
    );

    // `submit_plan` was registered by the plan plugin, so it is not in the
    // table at all — the tool and the mode left together.
    assert!(
        !host
            .tool_defs()
            .iter()
            .any(|tool| tool.name == "submit_plan"),
        "`submit_plan` must not be registered by a host without `builtin:plan`"
    );
    // Foreman still works: it is its own plugin.
    let outcome = host
        .dispatch_command("mode", "foreman")
        .await
        .expect("command resolves");
    assert!(outcome.ok, "{outcome:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_host_without_builtin_foreman_still_enters_plan_mode() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(
        vec![
            mode_host(),
            instantiate_builtin("plan").expect("plan builtin"),
        ],
        Arc::clone(&status),
    );

    let outcome = host
        .dispatch_command("mode", "plan")
        .await
        .expect("command resolves");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: PLAN"));
    assert!(
        host.tool_defs()
            .iter()
            .any(|tool| tool.name == "submit_plan"),
        "the plan plugin registers the tool the plan mode needs"
    );
}

// ---------------------------------------------------------------------------
// A plugin that registers a definition must not need the engine changed
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_mode_definition_carries_no_state_and_is_reusable() {
    // Two hosts built from the same definition factory must not share state:
    // the definition is data, and the active mode lives in each host's mode
    // state. This is the property that makes a plugin-defined mode safe to
    // register from a static, which is how a real plugin would do it.
    let status_a = Arc::new(FakeStatus::default());
    let status_b = Arc::new(FakeStatus::default());
    let host_a = host_with(
        vec![mode_host(), Arc::new(AuditPlugin)],
        Arc::clone(&status_a),
    );
    let host_b = host_with(vec![mode_host(), Arc::new(AuditPlugin)], status_b.clone());

    host_a
        .dispatch_command("mode", "audit")
        .await
        .expect("enter audit on A");

    assert_eq!(status_a.text("mode").as_deref(), Some("MODE: AUDIT"));
    assert_eq!(
        status_b.text("mode"),
        None,
        "the other host must not observe host A's mode"
    );
}

#[test]
fn a_definition_is_debug_and_clone_but_the_prompt_is_a_function_pointer() {
    // A definition has to be clonable to travel through the registry snapshot,
    // and debuggable for a registration diagnostic. Neither copy can drift the
    // prompt: it is a plain `fn`, so two clones build the same text.
    let definition = ModeDefinition::new("audit", AUDIT_SECTION, |_| AUDIT_PROMPT.to_owned())
        .read_only(&["read"])
        .accepts_plans()
        .read_only_children();
    let copy = definition.clone();
    let settings = pir::plugins::mode_registry::DefinitionSettings::default();
    assert_eq!(definition.prompt_for(&settings), copy.prompt_for(&settings));
    assert!(format!("{definition:?}").contains("audit"));
    assert!(definition.accepts_plans);
    assert!(!definition.wants_settle_handler);
    assert!(definition.allows_tool("read"));
    assert!(!definition.allows_tool("bash"));
}

#[test]
fn an_evidence_spec_admits_its_tool_and_serializes() {
    let definition = ModeDefinition::new("audit", AUDIT_SECTION, |_| String::new())
        .read_only(&["read"])
        .evidence(EvidenceSpec {
            tool: "submit_evidence",
            judge_agent: "auditor",
        });
    // The exit surface is admitted even though the read-only allowlist does
    // not list it; everything outside both sets stays fenced.
    assert!(definition.allows_tool("submit_evidence"));
    assert!(definition.allows_tool("read"));
    assert!(!definition.allows_tool("bash"));

    let mut registry = ModeRegistry::new();
    registry
        .install(definition, "some/plugin")
        .expect("install evidence mode");
    assert_eq!(
        registry.to_json()[0]["evidence"],
        json!({ "tool": "submit_evidence", "judgeAgent": "auditor" }),
        "the JSON face carries the contract so a UI can explain the gate"
    );
}

// ---------------------------------------------------------------------------
// A third-party evidence mode: the shared gate under its own tool and judge
// ---------------------------------------------------------------------------

const INSPECTOR_SECTION: &str = "inspector_mode";

/// A mode whose verification contract is its own: `submit_evidence` judged by
/// an `auditor` agent, not foreman's `reviewer`. Nothing in the engine knows
/// either name.
struct InspectorPlugin;

impl AgentPlugin for InspectorPlugin {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::builtin("inspector"))
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_mode(
            ModeDefinition::new("inspector", INSPECTOR_SECTION, |_| {
                "<inspector_mode>\nVerify with an auditor.\n</inspector_mode>".to_owned()
            })
            // `subagent` is in the allowlist because this mode delegates; the
            // evidence tool is admitted by the definition's evidence spec even
            // though it is not listed here.
            .read_only(&["read", "grep", "find", "ls", "subagent"])
            .delegates()
            .evidence(EvidenceSpec {
                tool: "submit_evidence",
                judge_agent: "auditor",
            })
            .switch_message("Inspector mode enabled."),
        );
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::None
    }
}

async fn emit_tool(host: &PluginHost, tool: &str, call_id: &str, input: Value) -> Value {
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": call_id,
        "toolName": tool,
        "input": input
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit tool_call");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    outcome.result
}

fn completed_turn(tool_results: Vec<Value>) -> Vec<Value> {
    let mut messages = vec![json!({
        "role": "user",
        "content": [{ "type": "text", "text": "audit the tree" }]
    })];
    messages.extend(tool_results);
    messages.push(json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "stopReason": "stop"
    }));
    messages
}

fn judge_result(call_id: &str, agent: &str, text: &str) -> Value {
    json!({
        "role": "toolResult",
        "toolCallId": call_id,
        "toolName": "subagent",
        "isError": false,
        "content": [{ "type": "text", "text": text }],
        "details": {
            "mode": "single",
            "results": [{
                "agent": agent,
                "task": "audit the tree",
                "exitCode": 0,
                "messages": [{
                    "role": "assistant",
                    "content": [{ "type": "text", "text": text }]
                }],
                "usage": {},
                "stderr": null,
                "stopReason": "stop"
            }]
        }
    })
}

async fn emit_settle(host: &PluginHost, messages: Vec<Value>) -> Value {
    let mut payload = json!({
        "type": "agent_before_settle",
        "outcome": "completed",
        "entries": [],
        "continue": false,
        "context": {
            "contextEntries": [],
            "contextMessages": messages.clone(),
            "llmMessages": messages,
            "pendingMessages": [],
            "canContinue": false
        }
    });
    let outcome = host
        .emit("agent_before_settle", &mut payload)
        .await
        .expect("emit agent_before_settle");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    outcome.result
}

#[tokio::test(flavor = "current_thread")]
async fn an_evidence_mode_gates_on_its_own_submission_and_judge() {
    let status = Arc::new(FakeStatus::default());
    let host = host_with(
        vec![mode_host(), Arc::new(InspectorPlugin)],
        Arc::clone(&status),
    );
    host.dispatch_command("mode", "inspector")
        .await
        .expect("enter inspector");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: INSPECTOR"));

    emit_tool(
        &host,
        "subagent",
        "call-worker",
        json!({ "agent": "worker", "task": "write the file" }),
    )
    .await;

    // No submission at all: a worker exists, so the gate must keep the run.
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(
        result["continue"], true,
        "a delegated run without submitted evidence must stay gated: {result}"
    );

    // A pass submission alone is not enough: the auditor's call has no result
    // in this transcript, so the proof half is missing.
    let submitted = emit_tool(
        &host,
        "submit_evidence",
        "call-evidence-1",
        json!({ "verdict": "pass", "summary": "looks right" }),
    )
    .await;
    assert_ne!(submitted["block"], json!(true), "{submitted:?}");
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(
        result["continue"], true,
        "a pass without the auditor result must stay gated: {result}"
    );

    // Auditor call + a fresh pass for the same generation settles the run.
    emit_tool(
        &host,
        "subagent",
        "call-auditor",
        json!({ "agent": "auditor", "task": "audit the tree" }),
    )
    .await;
    emit_tool(
        &host,
        "submit_evidence",
        "call-evidence-2",
        json!({
            "verdict": "pass",
            "summary": "auditor checked the tree",
            // A pass must cite the tool calls its claim rests on, and the
            // auditor's call is the one that really ran in this turn.
            "checks": [{
                "claim": "the auditor accepted the tree",
                "toolCallIds": ["call-auditor"]
            }]
        }),
    )
    .await;
    // The gate validates a cited id against both halves of the transcript:
    // the assistant's `toolCall` block and its settled result.
    let mut messages = completed_turn(vec![judge_result("call-auditor", "auditor", "PASS")]);
    messages.insert(
        1,
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-auditor",
                "name": "subagent",
                "arguments": {}
            }]
        }),
    );
    let result = emit_settle(&host, messages).await;
    assert_ne!(
        result["continue"], true,
        "submission plus a successful auditor call must settle: {result}"
    );

    // The baseline is untouched: leaving the mode removes the gate.
    host.dispatch_command("mode", "normal")
        .await
        .expect("back to normal");
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_ne!(result["continue"], true, "{result}");
}

// ---------------------------------------------------------------------------
// Unused-import guard: this file compiles against the same public surface a
// third-party native plugin does.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn _plugin_surface_is_public(plugin: &Arc<dyn AgentPlugin>) {
    let _ = plugin.info();
    let _: Option<&PluginContext> = None;
    let _: PluginRegistrations = PluginRegistrations::default();
    let _: ServiceResult<()> = Ok(());
    let _: Option<RwLock<()>> = None;
}

// ---------------------------------------------------------------------------
// The default evidence procedure
// ---------------------------------------------------------------------------

use pir_builtin_mode::ModeSettings;

/// The procedure is the part of the foreman contract that does not belong to
/// the foreman: delegate, judge, submit, never settle unverified. A mode that
/// asks for it gets that procedure written for its own judge and tool.
#[test]
fn the_default_procedure_is_written_for_the_modes_own_judge_and_tool() {
    let definition = ModeDefinition::new("audit", "audit_mode", |_| String::new())
        .evidence_with_procedure(EvidenceSpec {
            tool: "submit_evidence",
            judge_agent: "auditor",
        });
    let prompt = definition.prompt_for(&ModeSettings::default());

    assert!(prompt.contains("<evidence_procedure>"), "{prompt}");
    assert!(prompt.contains("`auditor`"), "{prompt}");
    assert!(prompt.contains("`submit_evidence`"), "{prompt}");
    // It must stand on its own: a mode's author has not read the foreman.
    for foreman_only in ["reviewer", "FOREMAN", "foreman", "worktree", "approval"] {
        assert!(
            !prompt.contains(foreman_only),
            "`{foreman_only}` is the foreman's, not this mode's: {prompt}"
        );
    }
}

/// A procedure that left out a step would leave the model stuck at the gate,
/// so each step the settle gate enforces is one the prompt asks for.
#[test]
fn the_default_procedure_names_every_step_the_gate_enforces() {
    let prompt = pir::plugins::builtin::mode::evidence_procedure("auditor", "submit_evidence");
    for step in [
        "`subagent`",
        "worker",
        "`PASS`",
        "`FAIL`",
        "`submit_evidence`",
        "verdict \"pass\"",
        "`checks`",
        "tool calls",
        "AFTER the last change",
        "at most three",
        "UNVERIFIED",
        "sleep/poll",
    ] {
        assert!(
            prompt.contains(step),
            "the procedure must cover {step}: {prompt}"
        );
    }
}

/// An author may add to the procedure without restating it. The procedure
/// comes first so the gate's rules are never softened by what follows.
#[test]
fn an_authored_prompt_is_kept_after_the_procedure() {
    let definition = ModeDefinition::new("audit", "audit_mode", |_| {
        "<audit_rules>\nCite the file and line for every finding.\n</audit_rules>".to_owned()
    })
    .evidence_with_procedure(EvidenceSpec {
        tool: "submit_evidence",
        judge_agent: "auditor",
    });
    let prompt = definition.prompt_for(&ModeSettings::default());

    let procedure_end = prompt
        .find("</evidence_procedure>")
        .expect("procedure present");
    let rules_at = prompt
        .find("<audit_rules>")
        .expect("the author's text is kept");
    assert!(
        procedure_end < rules_at,
        "the procedure comes first: {prompt}"
    );
    assert!(
        prompt.contains("Cite the file and line for every finding."),
        "{prompt}"
    );
}

/// An empty prompt means "procedure only": the JS face has no way to pass a
/// closure, so this is how a mode asks for the procedure and nothing else.
#[test]
fn an_empty_prompt_yields_the_procedure_alone() {
    let definition = ModeDefinition::new("audit", "audit_mode", |_| String::new())
        .evidence_with_procedure(EvidenceSpec {
            tool: "submit_evidence",
            judge_agent: "auditor",
        });
    assert_eq!(
        definition.prompt_for(&ModeSettings::default()),
        pir::plugins::builtin::mode::evidence_procedure("auditor", "submit_evidence")
    );
}

/// `.evidence(spec)` is the author-writes-everything path. Taking the
/// procedure must be a choice, never a side effect of declaring a judge.
#[test]
fn declaring_evidence_alone_does_not_add_the_procedure() {
    let definition = ModeDefinition::new("audit", "audit_mode", |_| "my own contract".to_owned())
        .evidence(EvidenceSpec {
            tool: "submit_evidence",
            judge_agent: "auditor",
        });
    assert_eq!(
        definition.prompt_for(&ModeSettings::default()),
        "my own contract"
    );
}

/// The foreman keeps its own contract word for word. Its prompt is the
/// reference the procedure was distilled from, not a customer of it.
#[test]
fn the_foreman_prompt_is_unchanged() {
    let definition = pir::plugins::builtin::foreman::foreman_definition();
    let settings = ModeSettings::default();
    assert_eq!(
        definition.prompt_for(&settings),
        format!(
            "{}{}",
            pir::plugins::builtin::foreman::FOREMAN_PROMPT,
            settings.prompt_addendum()
        )
    );
    assert!(
        !definition
            .prompt_for(&settings)
            .contains("<evidence_procedure>"),
        "the foreman must not be rewritten onto the procedure"
    );
    assert!(!definition.use_default_procedure);
}

/// The procedure ignores the settings. It describes the evidence gate, which
/// is the same whatever the approval, router and worktree settings are.
#[test]
fn the_procedure_is_the_same_under_every_setting() {
    let definition = ModeDefinition::new("audit", "audit_mode", |_| String::new())
        .evidence_with_procedure(EvidenceSpec {
            tool: "submit_evidence",
            judge_agent: "auditor",
        });
    let default = definition.prompt_for(&ModeSettings::default());
    let configured = definition.prompt_for(&ModeSettings {
        approvals: pir_builtin_mode::ApprovalMode::Manual,
        router: pir_builtin_mode::RouterMode::Process,
        worktree: true,
    });
    assert_eq!(default, configured);
}

// ---------------------------------------------------------------------------
// `pi.registerMode`: a mode contributed by a JS extension
// ---------------------------------------------------------------------------

/// A JS runtime with one extension, and a host that has the mode host and
/// that extension in its plugin list. `PluginHost::build` imports the JS
/// definitions at build time, so a mode registered while the extension loads
/// is in the registry before the first bind.
async fn js_host(source: &str) -> (PluginHost, pir::extensions::ExtensionHandle, JsTempDir) {
    let dir = JsTempDir::new();
    let path = dir.0.join("ext.ts");
    std::fs::write(&path, source).expect("write extension");
    let config = pir::extensions::ExtensionConfig {
        cwd: dir.0.clone(),
        mode: "headless".to_owned(),
        has_ui: false,
        model: Some("fake-model".to_owned()),
        session_id: Some("register-mode".to_owned()),
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    };
    let runtime = pir::extensions::ExtensionHandle::start(config).expect("runtime");
    let loaded = runtime.load(&[path.clone()]).await.expect("load extension");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    runtime.set_path_plan(vec![path]);
    let plugins: Vec<Arc<dyn AgentPlugin>> = vec![
        mode_host(),
        instantiate_builtin("subagent").expect("subagent builtin"),
    ];
    let host = PluginHost::build(Some(runtime.clone()), plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(FakeSession::new(&["read", "grep", "subagent"]))
            .with_status(Arc::new(FakeStatus::default()))
            .build(),
    );
    (host, runtime, dir)
}

struct JsTempDir(PathBuf);

impl JsTempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pir-register-mode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for JsTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The definition shape `pi.registerMode` takes, spelled out in the test so a
/// reader does not have to open the prelude to know what the JS face is.
const JS_AUDIT_MODE: &str = r#"
    export default function (pi) {
        pi.registerMode({
            label: "jsaudit",
            prompt: "<js_audit>\nAudit read-only and cite every finding.\n</js_audit>",
            readOnly: true,
            allowedTools: ["read", "grep", "ls"],
            switchMessage: "JS audit mode enabled.",
        });
    }
"#;

/// A mode an extension registers at load time is a mode like any other: it is
/// in the registry with the fields the definition gave, and `/mode` enters it
/// with its own prompt and tool allowlist.
#[tokio::test(flavor = "current_thread")]
async fn a_js_extension_can_register_a_mode() {
    let (host, _runtime, _dir) = js_host(JS_AUDIT_MODE).await;

    let registry = host.current_mode_registry();
    let definition = registry.get("jsaudit").expect("the JS mode is registered");
    assert!(definition.read_only);
    assert_eq!(definition.label.as_ref(), "jsaudit");
    assert_eq!(definition.allowed_tools.as_ref(), &["read", "grep", "ls"]);
    assert_eq!(definition.switch_message.as_ref(), "JS audit mode enabled.");
    assert_eq!(
        definition.prompt_for(&ModeSettings::default()),
        "<js_audit>\nAudit read-only and cite every finding.\n</js_audit>"
    );
    assert_eq!(
        registry.owner("jsaudit").map(str::to_owned),
        Some("<inline:js-extensions>".to_owned())
    );

    let entered = host
        .dispatch_command("mode", "jsaudit")
        .await
        .expect("/mode jsaudit");
    assert!(entered.ok, "{entered:?}");
}

/// `eval_json` answers a JSON string; `null` when the global is unset.
async fn probe(runtime: &pir::extensions::ExtensionHandle, expression: &str) -> Value {
    runtime
        .eval_json(&format!("JSON.stringify({expression} ?? null)"))
        .await
        .expect("probe")
}

/// An extension that calls `pi.registerMode` once and records what happened:
/// `"ok"`, or the message of the error it threw.
const JS_TRY_REGISTER: &str = r#"
    export default function (pi) {
        globalThis.__registerMode = (definition) => {
            try {
                pi.registerMode(definition);
                return "ok";
            } catch (error) {
                return String(error.message);
            }
        };
    }
"#;

/// The JS face has no functions to hand over, so a prompt function cannot be
/// honoured. The call must say so, rather than register a mode whose prompt
/// `JSON.stringify` silently dropped.
#[tokio::test(flavor = "current_thread")]
async fn a_js_mode_with_a_prompt_function_is_refused() {
    let (_host, runtime, _dir) = js_host(JS_TRY_REGISTER).await;
    let outcome = probe(
        &runtime,
        r#"globalThis.__registerMode({ label: "bad", prompt: () => "no" })"#,
    )
    .await;
    let message = outcome.as_str().unwrap_or_default();
    assert!(
        message.contains("prompt must be a string"),
        "the reason must name the prompt: {message}"
    );
    assert_ne!(message, "ok");
}

/// Each rule a mode label and an evidence spec must satisfy is enforced at
/// the call, with the reason, so an ill-formed definition never reaches the
/// registry as a mode that cannot work.
#[tokio::test(flavor = "current_thread")]
async fn an_ill_formed_js_mode_is_refused_with_a_reason() {
    let (host, runtime, _dir) = js_host(JS_TRY_REGISTER).await;

    let cases: [(&str, &str); 7] = [
        (r#"{ label: "" }"#, "label must be a non-empty string"),
        (r#"{ label: "two words" }"#, "label must be one word"),
        (r#"{ label: "normal" }"#, "not `normal`"),
        (
            r#"{ label: "a", evidence: { tool: "submit_evidence" } }"#,
            "evidence must be {tool, judgeAgent}",
        ),
        (
            r#"{ label: "b", evidence: { tool: "", judgeAgent: "auditor" } }"#,
            "evidence must be {tool, judgeAgent}",
        ),
        (
            r#"{ label: "c", subagent: "sometimes" }"#,
            "subagent must be one of",
        ),
        (
            r#"{ label: "d", initialPhase: "dreaming" }"#,
            "initialPhase must be one of",
        ),
    ];
    for (definition, expected) in cases {
        let outcome = probe(
            &runtime,
            &format!(r#"globalThis.__registerMode({definition})"#),
        )
        .await;
        let message = outcome.as_str().unwrap_or_default();
        assert!(
            message.contains(expected),
            "{definition} -> {message:?} (wanted {expected:?})"
        );
    }

    // None of them became a mode. `normal` is not in the list on purpose: it
    // is the baseline every registry has, not a definition anyone registers.
    for label in ["two", "words", "a", "b", "c", "d"] {
        assert!(
            !host.current_mode_registry().contains(label),
            "`{label}` must not be registered"
        );
    }
    // A well-formed definition through the same path still works.
    let ok = probe(
        &runtime,
        r#"globalThis.__registerMode({ label: "goodone", prompt: "x" })"#,
    )
    .await;
    assert_eq!(ok, json!("ok"));
}

/// An evidence mode from JS gets the shared procedure with its own judge and
/// tool, because a JS definition has no function to spell the procedure out
/// with. The string prompt, when given, follows the procedure.
#[tokio::test(flavor = "current_thread")]
async fn a_js_evidence_mode_gets_the_shared_procedure() {
    let source = r#"
        export default function (pi) {
            pi.registerMode({
                label: "jsaudit",
                evidence: { tool: "submit_evidence", judgeAgent: "auditor" },
                subagent: "delegate",
                prompt: "<js_audit>\nCite the file and line.\n</js_audit>",
            });
        }
    "#;
    let (host, _runtime, _dir) = js_host(source).await;
    let registry = host.current_mode_registry();
    let definition = registry
        .get("jsaudit")
        .expect("the JS evidence mode is registered");

    let spec = definition.evidence.expect("evidence spec");
    assert_eq!(spec.judge_agent, "auditor");
    assert_eq!(spec.tool, "submit_evidence");
    assert!(definition.use_default_procedure);
    assert!(matches!(
        definition.subagent,
        pir::plugins::mode_registry::SubagentPolicy::Delegate
    ));

    let prompt = definition.prompt_for(&ModeSettings::default());
    let procedure_end = prompt
        .find("</evidence_procedure>")
        .expect("the shared procedure leads");
    let own_text_at = prompt
        .find("<js_audit>")
        .expect("the mode's own prompt follows");
    assert!(procedure_end < own_text_at, "{prompt}");
    assert!(prompt.contains("`auditor`"), "{prompt}");
}

/// A mode registered from `session_start` lands after the context is bound.
/// It must still be enterable in the same session: the rebuild imports it,
/// the host publishes the merged registry to the handle the context shares,
/// and `/mode` reads that handle.
#[tokio::test(flavor = "current_thread")]
async fn a_mode_registered_in_session_start_is_usable_in_the_same_session() {
    let source = r#"
        export default function (pi) {
            pi.on("session_start", () => {
                pi.registerMode({
                    label: "lateaudit",
                    prompt: "<late_audit>\nRegistered once the session started.\n</late_audit>",
                });
            });
        }
    "#;
    let (host, _runtime, _dir) = js_host(source).await;

    // Bound, and the mode is not there yet: nothing has run `session_start`.
    assert!(
        !host.current_mode_registry().contains("lateaudit"),
        "the mode is registered by the session_start handler, not at load"
    );
    let refused = host
        .dispatch_command("mode", "lateaudit")
        .await
        .expect("/mode");
    assert!(!refused.ok, "not registered yet: {refused:?}");

    let mut start = json!({ "type": "session_start", "reason": "startup" });
    host.emit("session_start", &mut start)
        .await
        .expect("session_start");

    assert!(
        host.current_mode_registry().contains("lateaudit"),
        "the rebuild after session_start imports the mode"
    );
    let entered = host
        .dispatch_command("mode", "lateaudit")
        .await
        .expect("/mode");
    assert!(
        entered.ok,
        "a mode registered in session_start is enterable in the same session: {entered:?}"
    );
    // And it is the mode that is active, with the prompt the extension wrote.
    let mut payload = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": "audit",
        "systemPrompt": "base",
        "systemPromptOptions": { "sections": {} }
    });
    host.emit("before_agent_start", &mut payload)
        .await
        .expect("before_agent_start");
    let sections = payload["systemPromptOptions"]["sections"]
        .as_object()
        .expect("sections");
    let rendered: String = sections
        .values()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("Registered once the session started."),
        "the JS mode's prompt reaches the system prompt: {rendered}"
    );
}
