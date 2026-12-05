//! The print host's mode contract: no foreman lane, and the mode's tool
//! requirements reach the loadout.
//!
//! Every guarantee here was a measured failure before the fix (real task,
//! `pir print`, `deepseek-v4.1-flash`):
//!
//! 1. **`pir print` never enters the foreman lane.** It has no terminal, so
//!    nobody can answer the reviewer gate. A large prompt routed here and the
//!    model answered `Blocked — I need to stop and report` after finding
//!    `subagent` outside its tool surface, while the process still exited 0.
//! 2. **A stateful plugin's required tools survive a narrowed selection.** The
//!    session host unions `required_active_tools()` back in
//!    (`agent_session/tools.rs`); print used to skip that, so
//!    `--perf-profile efficient` left a foreman session whose every delegation
//!    answered `Tool subagent not found`.
//! 3. **The plugin-wide hidden declarations reach a print request**, so a
//!    lane's narrowed DECLARATION applies here too.

use std::sync::Arc;

use serde_json::Value;

use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, BoxFuture, ToolContext, ToolExposure, ToolRegistry};
use pir::coding_agent::print::{
    apply_mode_tool_contract_for_test, print_tool_loadout_with_profile,
};
use pir::config::settings::PerformanceProfile;
use pir::plugins::plugin::AgentPlugin;
use pir::plugins::{PluginHost, PluginInfo};

/// A registered tool with a fixed name, mirroring the core tools: all of them
/// activate on registration and are `direct` exposure.
struct ProbeTool(&'static str);

impl AgentTool for ProbeTool {
    fn name(&self) -> &'static str {
        self.0
    }
    fn description(&self) -> &'static str {
        "probe tool"
    }
    fn parameters(&self) -> Option<Value> {
        Some(serde_json::json!({ "type": "object", "properties": {} }))
    }
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }
    fn default_active(&self) -> bool {
        true
    }
    fn run(&self, _args: &Value, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        Box::pin(async { ToolResult::ok("ran") })
    }
}

fn registry(names: &[&'static str]) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for name in names {
        registry.register(Arc::new(ProbeTool(name)));
    }
    registry
}

/// A plugin that requires one tool and hides the declaration of another, the
/// shape the `mode` builtin has in foreman.
struct ContractPlugin {
    required: Vec<String>,
    hidden: Vec<String>,
}

impl AgentPlugin for ContractPlugin {
    fn info(&self) -> &PluginInfo {
        static INFO: std::sync::OnceLock<PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| PluginInfo::inline("print-mode-contract-test"))
    }

    fn required_active_tools(&self) -> Option<Vec<String>> {
        (!self.required.is_empty()).then(|| self.required.clone())
    }

    fn hidden_tool_declarations(&self) -> Vec<String> {
        self.hidden.clone()
    }
}

// ---------------------------------------------------------------------------
// The print host is not a foreman host
// ---------------------------------------------------------------------------

/// `pir print` reports `ExtensionMode::Print`. That is the signal the `mode`
/// builtin keys its foreman refusal off; a session fixture that merely has no
/// UI attached must NOT match, because it can still act on a worker
/// transcript.
#[test]
fn print_session_service_reports_the_print_mode() {
    use pir::coding_agent::print_services::PrintSessionService;
    use pir::plugins::services::{ExtensionMode, SessionService};

    let service = PrintSessionService::new(None, None, std::env::temp_dir());
    assert_eq!(
        service.mode(),
        ExtensionMode::Print,
        "the mode builtin keys the foreman refusal off this value"
    );
}

// ---------------------------------------------------------------------------
// The verification gate's evidence baseline
// ---------------------------------------------------------------------------

/// `pir print --no-session` has no session manager, so its snapshot reports
/// `entries: null`. For the `mode` gate that is *provably no history*, not
/// *unknown history*: it fails closed on an unenumerable transcript, so a
/// literal `null` here settled every storage-less `--check` run UNVERIFIED
/// even after the model ran the declared command verbatim (measured). The
/// service normalizes it to an empty array.
#[test]
fn print_session_service_reads_a_null_snapshot_as_empty_history() {
    use pir::coding_agent::print_services::PrintSessionService;
    use pir::plugins::services::SessionService;

    let service = PrintSessionService::new(None, None, std::env::temp_dir());
    assert!(
        service.entries().is_none(),
        "before the first push the host still cannot answer"
    );

    service.set_entries(Arc::new(Value::Null));
    let entries = service
        .entries()
        .expect("a pushed snapshot is always answerable");
    assert_eq!(
        entries.as_array().map(Vec::len),
        Some(0),
        "a storage-less host enumerates to zero entries, not to an unknown set"
    );
}

/// A real snapshot passes through unchanged, including a non-empty transcript.
#[test]
fn print_session_service_keeps_real_entries() {
    use pir::coding_agent::print_services::PrintSessionService;
    use pir::plugins::services::SessionService;

    let service = PrintSessionService::new(None, None, std::env::temp_dir());
    let snapshot = serde_json::json!([{ "messages": [{ "role": "user" }] }]);
    service.set_entries(Arc::new(snapshot.clone()));

    assert_eq!(
        service.entries().map(|entries| (*entries).clone()),
        Some(snapshot)
    );
}

// ---------------------------------------------------------------------------
// A plugin's required tools survive a narrowed profile
// ---------------------------------------------------------------------------

/// `--perf-profile efficient` narrows the implicit selection to the core four.
/// A mode plugin that requires `subagent` must still get it, or a delegating
/// session ships without the one tool its contract depends on.
///
/// The session host has this guarantee
/// (`lane_tool_declaration::an_efficient_foreman_session_still_declares_subagent`);
/// this is the print half of the same rule.
#[test]
fn print_loadout_honours_a_plugin_required_tool_under_a_narrow_profile() {
    let plugins = PluginHost::build(
        None,
        vec![Arc::new(ContractPlugin {
            required: vec!["subagent".to_owned()],
            hidden: vec!["write".to_owned()],
        })],
    );

    let mut loadout = print_tool_loadout_with_profile(
        registry(&["read", "bash", "edit", "write", "subagent"]),
        None,
        &[],
        &[],
        false,
        false,
        PerformanceProfile::Efficient,
    )
    .expect("the selection resolves");

    // Precondition: the profile alone does not select the plugin tool.
    assert!(
        !loadout.active.iter().any(|name| name == "subagent"),
        "efficient alone must not select the plugin tool: {:?}",
        loadout.active
    );

    apply_mode_tool_contract_for_test(&mut loadout, Some(&plugins), true);

    assert!(
        loadout.active.iter().any(|name| name == "subagent"),
        "a required tool must be unioned back in: {:?}",
        loadout.active
    );
    assert!(
        loadout.active.iter().any(|name| name == "read"),
        "the profile's own tools must survive: {:?}",
        loadout.active
    );
    // A widened active set re-derives the declared and callable sets, or the
    // new tool is active but never described to the model.
    assert!(
        loadout.declared.iter().any(|name| name == "subagent"),
        "the widened tool must be declared: {:?}",
        loadout.declared
    );
    assert!(
        loadout.callable.iter().any(|name| name == "subagent"),
        "the widened tool must be callable: {:?}",
        loadout.callable
    );
    assert!(
        loadout.hidden.iter().any(|name| name == "write"),
        "a plugin's hidden declaration must reach the print loadout: {:?}",
        loadout.hidden
    );
}

/// The required-tool union applies on default-tools runs only: `--tools` is the
/// user's instruction and a profile is a preset. This is the session host's
/// rule (`ToolSelection::uses_default_tools`), mirrored here.
#[test]
fn print_loadout_does_not_widen_an_explicit_selection() {
    let plugins = PluginHost::build(
        None,
        vec![Arc::new(ContractPlugin {
            required: vec!["subagent".to_owned()],
            hidden: Vec::new(),
        })],
    );
    let mut loadout = print_tool_loadout_with_profile(
        registry(&["read", "bash", "subagent"]),
        None,
        &["read".to_owned()],
        &[],
        false,
        false,
        PerformanceProfile::Balanced,
    )
    .expect("the selection resolves");

    apply_mode_tool_contract_for_test(&mut loadout, Some(&plugins), false);

    assert_eq!(
        loadout.active,
        vec!["read".to_owned()],
        "`--tools read` is an instruction; no plugin may add to it"
    );
}

/// No plugin host is a no-op: a build without plugins keeps the historical
/// loadout byte-for-byte.
#[test]
fn print_loadout_without_plugins_is_unchanged() {
    let mut loadout = print_tool_loadout_with_profile(
        registry(&["read", "bash", "edit", "write"]),
        None,
        &[],
        &[],
        false,
        false,
        PerformanceProfile::Balanced,
    )
    .expect("the selection resolves");
    let before = loadout.active.clone();

    apply_mode_tool_contract_for_test(&mut loadout, None, true);

    assert_eq!(loadout.active, before);
}
