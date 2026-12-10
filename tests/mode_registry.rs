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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};

use pir::plugins::builtin::mode::Phase;
use pir::plugins::context::PluginContext;
use pir::plugins::mode_registry::{ModeDefinition, ModeInstallError, ModeRegistry};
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
