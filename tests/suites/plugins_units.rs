//! Unit tests for the plugin layer migrated out of `src/plugins/*` inline
//! `#[cfg(test)]` modules: builtin factory resolution, loader path semantics,
//! event-outcome merging, wire-outcome mapping, registry conflict rules, and
//! plugin identity helpers.

use std::path::PathBuf;

// ---------------------------------------------------------------------------
// src/plugins/builtin.rs
// ---------------------------------------------------------------------------

use pir::plugins::builtin::{builtin_names, instantiate_builtin};
use pir::plugins::plugin::{AgentPlugin, PluginRegistrations, RegistrationContext, ToolBackend};
use pir::plugins::registry::{PluginRegistry, RegisteredPlugin, RESERVED_KEYBINDING_IDS};
use pir::plugins::{EventInterest, PluginEvent, PluginFuture, PluginHost};

fn registered_plugin_for_test(
    plugin: std::sync::Arc<dyn AgentPlugin>,
    registrations: PluginRegistrations,
) -> RegisteredPlugin {
    RegisteredPlugin {
        info: plugin.info().clone(),
        registrations,
        source: 0,
    }
}

#[test]
fn subagent_registers_a_tool_through_the_shared_registry() {
    let plugin = instantiate_builtin("subagent").expect("subagent exists");
    let mut regs = PluginRegistrations::default();
    let mut ctx = RegistrationContext::new(&mut regs);
    plugin.register(&mut ctx).expect("register");
    assert!(regs.tools.iter().any(|(def, _)| def.name == "subagent"));

    let registry =
        PluginRegistry::build(vec![registered_plugin_for_test(plugin, regs)], Vec::new());
    let tools = registry.resolved_tools();
    assert!(tools.iter().any(|(def, _)| def.name == "subagent"));
}

/// `tool_backend` is the allocation-free lookup `PluginHost::call_tool_with_context`
/// uses; it must answer exactly what the full `resolved_tools()` list would
/// (first registration wins, same backend object), and `None` for an unknown
/// name.
#[test]
fn tool_backend_matches_the_resolved_tools_first_wins_rule() {
    use pir::extensions::ToolDef;

    let def = |label: &str| {
        let mut def: ToolDef =
            serde_json::from_value(serde_json::json!({ "name": "dup" })).expect("minimal tool def");
        def.label = Some(label.to_owned());
        def
    };
    let mut first = candidate(PluginInfo::cli_path(std::path::Path::new("/a.ts")));
    first.registrations.tools.push((
        def("first"),
        ToolBackend::Js {
            execution_mode: Default::default(),
        },
    ));
    let mut second = candidate(PluginInfo::cli_path(std::path::Path::new("/b.ts")));
    second.registrations.tools.push((
        def("second"),
        ToolBackend::Js {
            execution_mode: Default::default(),
        },
    ));

    let registry = PluginRegistry::build(vec![first, second], Vec::new());
    let resolved = registry.resolved_tools();
    assert_eq!(resolved.len(), 1, "duplicate tool name resolves once");
    assert_eq!(resolved[0].0.label.as_deref(), Some("first"));

    let backend = registry.tool_backend("dup").expect("registered tool");
    assert!(
        std::ptr::eq(&resolved[0].1, backend),
        "tool_backend must return the same first-wins backend"
    );
    assert!(registry.tool_backend("missing").is_none());
}

#[test]
fn unknown_builtins_are_absent() {
    // `builtin:mcp` is a real builtin since the MCP integration landed; the
    // absent-name probe uses a name no factory registers.
    assert!(instantiate_builtin("no-such-builtin").is_none());
    assert!(instantiate_builtin("").is_none());
    assert!(instantiate_builtin("mcp").is_some());
    assert!(instantiate_builtin("codemode").is_some());
    // The ported npm `@juicesharp/rpiv-todo` package: `todo` + `/todos`.
    assert!(instantiate_builtin("todo").is_some());
    assert_eq!(
        builtin_names(),
        vec![
            "subagent",
            "mode",
            "foreman",
            "plan",
            "mcp",
            "codemode",
            "context-mode",
            "tool-search",
            "tool-repair",
            "todo",
            "memory",
            "phone"
        ]
    );

    // The reserved-keybinding list ships with the framework for hosts.
    assert!(RESERVED_KEYBINDING_IDS.contains(&"tui.input.submit"));
}

/// The reserved set is DERIVED from the one keymap registry
/// (`pir_keymap::KEYMAP_DEFINITIONS`), not a second hand-maintained TUI list:
/// every id of the former hardcoded table is present, and the builtin default
/// chords (what a plugin shortcut is actually checked against) resolve from
/// the same definitions.
#[test]
fn reserved_keybindings_derive_from_the_keymap_registry() {
    use pir::plugins::registry::{reserved_keybinding_ids, reserved_shortcut_chords};

    for id in [
        "app.interrupt",
        "app.clear",
        "app.exit",
        "app.model.select",
        "app.tools.expand",
        "app.editor.external",
        "tui.input.submit",
        "tui.select.confirm",
        "tui.editor.deleteToLineEnd",
        // Not in the old hand-written list: derived entries prove the set
        // tracks the registry instead of a frozen table.
        "app.thinking.select",
        "tui.altScreen.search",
    ] {
        assert!(
            reserved_keybinding_ids().contains(&id),
            "`{id}` must be reserved (derived from KEYMAP_DEFINITIONS)"
        );
    }
    assert_eq!(
        &RESERVED_KEYBINDING_IDS[..],
        reserved_keybinding_ids(),
        "the compatibility static and the accessor agree"
    );

    let chords = reserved_shortcut_chords();
    assert!(
        chords.len() >= 40,
        "the reserved chord map must cover the builtin defaults, got {}",
        chords.len()
    );
    let owners: Vec<&str> = chords.values().copied().collect();
    // Only ids whose default chord is UNIQUE can be asserted by owner: a chord
    // shared by several definitions (`esc` is autocomplete-close, select-cancel
    // and interrupt) maps to the first definition that declares it.
    for id in [
        "app.model.select",
        "app.tools.expand",
        "app.editor.external",
    ] {
        assert!(
            owners.contains(&id),
            "the builtin default chords must map back to `{id}`: {owners:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// src/plugins/loader.rs
// ---------------------------------------------------------------------------

use pir::plugins::loader::{
    disabled_from_flags, filter_disabled_builtins, order_extension_paths, partition_paths,
    unknown_builtin_errors,
};
use pir::plugins::registry::DiagnosticKind;

fn builtin(name: &str) -> PathBuf {
    PathBuf::from(format!("builtin:{name}"))
}

#[test]
fn partitions_builtin_and_file_paths() {
    let (builtins, files) = partition_paths(&[builtin("mcp"), PathBuf::from("./ext.ts")]);
    assert_eq!(builtins, vec!["mcp".to_owned()]);
    assert_eq!(files, vec![PathBuf::from("./ext.ts")]);
}

#[test]
fn disabled_builtins_are_filtered_even_from_cli() {
    let mut disabled = std::collections::BTreeSet::new();
    disabled.insert("mcp".to_owned());
    let filtered = filter_disabled_builtins(
        &[builtin("mcp"), builtin("subagent"), PathBuf::from("x.ts")],
        &disabled,
    );
    assert_eq!(filtered, vec![builtin("subagent"), PathBuf::from("x.ts")]);
}

// ---------------------------------------------------------------------------
// Native-first `tool-repair` precedence (src/plugins/loader.rs)
// ---------------------------------------------------------------------------

/// The npm package's real install shape
/// (`~/.pi/agent/npm/node_modules/pi-tool-repair/tool-repair.ts`).
fn js_tool_repair_entry() -> PathBuf {
    PathBuf::from("C:/u/.pi/agent/npm/node_modules/pi-tool-repair/tool-repair.ts")
}

#[test]
fn tool_repair_precedence_is_native_first() {
    use pir::plugins::loader::{tool_repair_precedence, ToolRepairPrecedence};
    // A builtin on the effective plan wins whether or not the JS package is
    // also on it.
    assert_eq!(
        tool_repair_precedence(true, true),
        ToolRepairPrecedence::NativeBuiltin
    );
    assert_eq!(
        tool_repair_precedence(true, false),
        ToolRepairPrecedence::NativeBuiltin
    );
    // Builtin disabled/absent: the JS copy keeps the face (the fallback).
    assert_eq!(
        tool_repair_precedence(false, true),
        ToolRepairPrecedence::JsPackage
    );
    assert_eq!(
        tool_repair_precedence(false, false),
        ToolRepairPrecedence::Absent
    );
}

#[test]
fn native_builtin_wins_over_the_js_package_in_the_load_list() {
    // Both faces on the plan: the builtin survives the split and the JS
    // package's entry is dropped from the runtime load list — the JS Phase 0
    // must never run beside the native one (the native builtin is the only
    // face whose `message_end` repair lands).
    let (builtins, files) = partition_paths(&[
        builtin("mcp"),
        builtin("tool-repair"),
        js_tool_repair_entry(),
        PathBuf::from("./other-ext.ts"),
    ]);
    assert!(builtins.contains(&"tool-repair".to_owned()));
    assert_eq!(
        files,
        vec![PathBuf::from("./other-ext.ts")],
        "the JS pi-tool-repair entry must not reach the load list"
    );
}

#[test]
fn disabled_tool_repair_leaves_the_js_package_on_the_plan() {
    // `disabledBuiltinExtensions: ["tool-repair"]` drops the builtin path
    // before the precedence pass, so the JS copy stays as the only face —
    // the user must never get neither.
    let disabled = std::collections::BTreeSet::from(["tool-repair".to_owned()]);
    let filtered = filter_disabled_builtins(
        &[
            builtin("tool-repair"),
            js_tool_repair_entry(),
            PathBuf::from("./other-ext.ts"),
        ],
        &disabled,
    );
    assert_eq!(
        filtered,
        vec![js_tool_repair_entry(), PathBuf::from("./other-ext.ts")],
        "the disabled builtin must leave the JS entry on the effective plan"
    );
    // The runtime load list keeps the JS entry too (no builtin left to win).
    let (builtins, files) = partition_paths(&filtered);
    assert!(builtins.is_empty());
    assert_eq!(
        files,
        vec![js_tool_repair_entry(), PathBuf::from("./other-ext.ts")]
    );
}

#[test]
fn disabling_another_builtin_still_suppresses_the_js_package() {
    // Disabling some OTHER builtin keeps `builtin:tool-repair` on the plan,
    // so the JS copy is suppressed even though the filter ran.
    let disabled = std::collections::BTreeSet::from(["mcp".to_owned()]);
    let filtered = filter_disabled_builtins(
        &[
            builtin("mcp"),
            builtin("tool-repair"),
            js_tool_repair_entry(),
        ],
        &disabled,
    );
    assert_eq!(filtered, vec![builtin("tool-repair")]);
}

#[test]
fn no_mcp_flag_disables_the_mcp_builtin_name() {
    assert_eq!(disabled_from_flags(true), vec!["mcp".to_owned()]);
    assert!(disabled_from_flags(false).is_empty());
}

#[test]
fn cli_paths_come_first_then_project_then_global() {
    let cli = vec![PathBuf::from("cli.ts"), builtin("subagent")];
    // The caller passes default paths project-local BEFORE user-global
    // (the upstream discovery-order fix).
    let defaults = vec![
        PathBuf::from("D:/proj/.pi/extensions"),
        PathBuf::from("C:/u/.pi/agent/extensions"),
    ];
    let ordered = order_extension_paths(&cli, &defaults, false);
    // No builtin is default-enabled (upstream pi ships no default
    // extensions): the ordered plan is the CLI path first, then the discovered
    // defaults. An explicit `-e builtin:<name>` still dedups into its CLI
    // position.
    assert_eq!(ordered.len(), 4);
    assert_eq!(ordered[0], PathBuf::from("cli.ts"));
    assert_eq!(ordered[1], builtin("subagent"));
    assert_eq!(ordered[2], PathBuf::from("D:/proj/.pi/extensions"));
    assert_eq!(ordered[3], PathBuf::from("C:/u/.pi/agent/extensions"));

    let cli_only = order_extension_paths(&cli, &defaults, true);
    assert_eq!(cli_only, cli);
}

#[test]
fn unknown_builtins_error_with_upstream_text() {
    let mut diagnostics = Vec::new();
    unknown_builtin_errors(&["nope".to_owned()], &mut diagnostics);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path, "builtin:nope");
    assert_eq!(
        diagnostics[0].message,
        "Unknown built-in extension: builtin:nope"
    );
}

/// A `builtin:<name>` path that names a real builtin compiled out of this
/// build must say *why* instead of claiming the name is unknown; only a
/// genuinely unknown name keeps the upstream wording (the test above).
#[test]
fn compiled_out_builtins_name_their_cargo_feature() {
    // Every entry the diagnostic table knows is a registered builtin in a
    // full build (the default feature set this suite runs under).
    for (name, feature) in [
        ("subagent", "subagent"),
        ("mode", "subagent"),
        ("tool-repair", "tool-repair"),
        ("tool-search", "tool-search"),
        ("mcp", "mcp"),
        ("codemode", "codemode"),
        ("todo", "todo"),
        ("memory", "memory"),
    ] {
        assert!(
            builtin_names().contains(&name),
            "{name} is not a registered builtin name in a full build"
        );
        assert_eq!(
            pir::plugins::builtin::missing_builtin_message(name),
            format!(
                "Built-in extension `builtin:{name}` is not compiled into this build (the `{feature}` feature is off)"
            ),
            "the diagnostic for a compiled-out builtin must name the feature"
        );
    }
    // Unknown names are untouched by the table.
    assert_eq!(
        pir::plugins::builtin::missing_builtin_message("definitely-not-a-builtin"),
        "Unknown built-in extension: builtin:definitely-not-a-builtin"
    );
}

// ---------------------------------------------------------------------------
// src/plugins/merge.rs
// ---------------------------------------------------------------------------

use pir::plugins::merge::MergedEmit;
use pir::plugins::plugin::{InputAction, PluginEventOutcome};

#[test]
fn tool_call_block_short_circuits() {
    let mut acc = MergedEmit::new();
    acc.merge(
        "tool_call",
        "a.ts",
        PluginEventOutcome::ToolCall {
            block: false,
            reason: None,
            terminate: false,
        },
    );
    acc.merge(
        "tool_call",
        "b.ts",
        PluginEventOutcome::ToolCall {
            block: true,
            reason: Some("no".into()),
            terminate: false,
        },
    );
    assert!(acc.stop);
    assert_eq!(acc.result["block"], serde_json::Value::Bool(true));
}

#[test]
fn failing_tool_call_handler_is_fail_closed() {
    let mut acc = MergedEmit::new();
    acc.merge(
        "tool_call",
        "builtin:x",
        PluginEventOutcome::Error {
            timed_out: false,
            error: "boom".into(),
        },
    );
    assert!(acc.stop);
    assert_eq!(acc.result["block"], serde_json::Value::Bool(true));
    assert_eq!(acc.errors.len(), 1);
}

#[test]
fn input_handled_stops_dispatch() {
    let mut acc = MergedEmit::new();
    acc.merge(
        "input",
        "a.ts",
        PluginEventOutcome::Input {
            action: InputAction::Transform,
            text: Some("one".into()),
            images: None,
        },
    );
    acc.merge(
        "input",
        "b.ts",
        PluginEventOutcome::Input {
            action: InputAction::Handled,
            text: None,
            images: None,
        },
    );
    assert!(acc.stop);
    assert_eq!(
        acc.result["action"],
        serde_json::Value::String("handled".into())
    );
}

#[test]
fn before_agent_start_overlays_last_wins() {
    let mut acc = MergedEmit::new();
    acc.merge(
        "before_agent_start",
        "a.ts",
        PluginEventOutcome::BeforeAgentStart {
            system_prompt: Some("first".into()),
            message: Some(serde_json::json!({ "content": [] })),
            messages: Vec::new(),
        },
    );
    acc.merge(
        "before_agent_start",
        "b.ts",
        PluginEventOutcome::BeforeAgentStart {
            system_prompt: Some("second".into()),
            message: None,
            messages: Vec::new(),
        },
    );
    assert_eq!(
        acc.result["systemPrompt"],
        serde_json::Value::String("second".into())
    );
    assert!(acc.result.get("message").is_some());
}

// ---------------------------------------------------------------------------
// src/plugins/plugin.rs
// ---------------------------------------------------------------------------

#[test]
fn wire_outcomes_map_per_family() {
    let block = serde_json::json!({ "block": true, "reason": "nope" });
    match PluginEventOutcome::from_wire("tool_call", &block) {
        PluginEventOutcome::ToolCall { block, reason, .. } => {
            assert!(block);
            assert_eq!(reason.as_deref(), Some("nope"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(
        matches!(
            PluginEventOutcome::from_wire("input", &serde_json::json!({ "action": "handled" })),
            PluginEventOutcome::Input {
                action: InputAction::Handled,
                text: None,
                ..
            }
        ),
        "input handled outcome should map to InputAction::Handled"
    );
    assert!(
        matches!(
            PluginEventOutcome::from_wire("turn_start", &serde_json::Value::Null),
            PluginEventOutcome::None
        ),
        "null results map to None"
    );
}

// ---------------------------------------------------------------------------
// src/plugins/registry.rs
// ---------------------------------------------------------------------------

use pir::plugins::source::PluginInfo;

fn empty_registrations() -> PluginRegistrations {
    PluginRegistrations::default()
}

fn candidate(info: PluginInfo) -> RegisteredPlugin {
    RegisteredPlugin {
        info,
        registrations: empty_registrations(),
        source: 0,
    }
}

fn register_command(plugin: &mut RegisteredPlugin, name: &str) {
    let mut regs = std::mem::take(&mut plugin.registrations);
    {
        let mut ctx = RegistrationContext::new(&mut regs);
        ctx.register_command(name, None, None);
    }
    plugin.registrations = regs;
}

#[test]
fn duplicate_commands_get_occurrence_suffixes() {
    let mut a = candidate(PluginInfo::cli_path(std::path::Path::new("/a.ts")));
    let mut b = candidate(PluginInfo::cli_path(std::path::Path::new("/b.ts")));
    register_command(&mut a, "greet");
    register_command(&mut b, "greet");
    let registry = PluginRegistry::build(vec![a, b], Vec::new());
    let names: Vec<String> = registry
        .resolved_commands()
        .into_iter()
        .map(|command| command.invocation_name)
        .collect();
    assert_eq!(names, vec!["greet:1", "greet:2"]);
}

#[test]
fn replaceable_builtin_is_omitted_with_upstream_warning() {
    let mut builtin = candidate(PluginInfo::builtin("codemode"));
    builtin.info.replaceable = true;
    register_command(&mut builtin, "codemode");
    let mut js = candidate(PluginInfo::cli_path(std::path::Path::new("/x/other.ts")));
    register_command(&mut js, "codemode");

    let registry = PluginRegistry::build(vec![builtin, js], Vec::new());
    assert_eq!(registry.plugins().len(), 1);
    assert!(registry.plugins()[0].info.path.ends_with("other.ts"));
    let warning = &registry.diagnostics()[0];
    assert_eq!(warning.kind, DiagnosticKind::Warning);
    assert!(
        warning
            .message
            .contains("built-in extension `codemode` was not loaded"),
        "{}",
        warning.message
    );
}

#[test]
fn non_victim_replaceable_plugins_survive() {
    let mut builtin = candidate(PluginInfo::builtin("codemode"));
    builtin.info.replaceable = true;
    register_command(&mut builtin, "codemode");
    let registry = PluginRegistry::build(vec![builtin], Vec::new());
    assert_eq!(registry.plugins().len(), 1);
    assert!(registry.diagnostics().is_empty());
}

// ---------------------------------------------------------------------------
// src/plugins/source.rs
// ---------------------------------------------------------------------------

use pir::plugins::source::{builtin_name, is_builtin_path};

#[test]
fn builtin_paths_resolve_names() {
    assert!(is_builtin_path("builtin:mcp"));
    assert_eq!(builtin_name("builtin:mcp"), Some("mcp"));
    assert_eq!(builtin_name("mcp"), None);
    assert_eq!(builtin_name("builtin:"), None);
}

#[test]
fn synthetic_sources() {
    assert_eq!(
        PluginInfo::synthetic_source("builtin:mcp"),
        Some("builtin".to_owned())
    );
    assert_eq!(
        PluginInfo::synthetic_source("<inline:1>"),
        Some("inline".to_owned())
    );
    assert_eq!(PluginInfo::synthetic_source("/tmp/x.ts"), None);
}

// ---------------------------------------------------------------------------
// Native-first precedence table (src/plugins/loader.rs)
// ---------------------------------------------------------------------------

use pir::plugins::loader::{is_js_package_path, native_precedence_applies, NATIVE_PRECEDENCE};

#[test]
fn always_on_single_face_rules_ignore_the_opt_in() {
    assert!(native_precedence_applies(0, false)); // tool-repair
    assert!(native_precedence_applies(1, false)); // phone
}

#[test]
fn full_port_pairs_need_the_opt_in() {
    // Without PIR_PREFER_NATIVE, upstream's first-wins behavior is kept.
    assert!(!native_precedence_applies(2, false)); // subagent
    assert!(!native_precedence_applies(
        NATIVE_PRECEDENCE.len() - 1,
        false
    ));
    // With the switch, every native port wins over its JS package.
    for index in 0..NATIVE_PRECEDENCE.len() {
        assert!(native_precedence_applies(index, true));
    }
}

#[test]
fn package_path_match_is_case_insensitive_and_component_exact() {
    let path = std::path::Path::new("/x/node_modules/PI-SUBAGENTS/index.ts");
    assert!(is_js_package_path(path, "pi-subagents"));
    // A partial component must not match.
    assert!(!is_js_package_path(path, "pi-subagent"));
}

// ---------------------------------------------------------------------------
// Host build: same-path candidates are retained by SOURCE, not by path
// ---------------------------------------------------------------------------

/// A plugin whose registration can fail, with a configurable identity and an
/// event recorder. Two instances can share one `info.path`, which is the
/// ambiguity the host's dispatch retain must not resolve by path.
struct TwinPlugin {
    info: PluginInfo,
    fail_register: bool,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl AgentPlugin for TwinPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, _ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        if self.fail_register {
            return Err(std::io::Error::other("twin registration failed").into());
        }
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec!["probe_event".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        let seen = std::sync::Arc::clone(&self.seen);
        let name = event.name.to_string();
        Box::pin(async move {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(name);
            PluginEventOutcome::None
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_twin_sharing_a_path_is_not_retained_for_dispatch() {
    let ok_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let failed_seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let twin_path = "<inline:same-path-twin>";
    let ok = std::sync::Arc::new(TwinPlugin {
        info: PluginInfo {
            name: "ok-twin".to_owned(),
            path: twin_path.to_owned(),
            replaceable: false,
        },
        fail_register: false,
        seen: std::sync::Arc::clone(&ok_seen),
    });
    let failed = std::sync::Arc::new(TwinPlugin {
        info: PluginInfo {
            name: "failed-twin".to_owned(),
            path: twin_path.to_owned(),
            replaceable: false,
        },
        fail_register: true,
        seen: std::sync::Arc::clone(&failed_seen),
    });

    let host = PluginHost::build(None, vec![ok, failed]);
    let mut payload = serde_json::json!({ "type": "probe_event" });
    host.emit_native("probe_event", &mut payload).await;

    assert_eq!(
        *ok_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["probe_event".to_owned()]
    );
    assert!(
        failed_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a failed plugin must not receive events just because a sibling shares its path"
    );
}

// ---------------------------------------------------------------------------
// mode_registry: `pi.registerMode` strings are interned across rebuilds
// ---------------------------------------------------------------------------

#[test]
fn register_mode_strings_are_interned_across_rebuilds() {
    use pir::plugins::mode_registry::mode_definition_from_json;

    let definition = serde_json::json!({
        "label": "custom-label",
        "section": "custom_section",
        "evidence": { "tool": "submit_evidence", "judgeAgent": "reviewer" },
        "allowedTools": ["read", "bash"],
    });
    let first = mode_definition_from_json(&definition).expect("first parse");
    let second = mode_definition_from_json(&definition).expect("second parse");

    let first_evidence = first.evidence.expect("evidence");
    let second_evidence = second.evidence.expect("evidence");
    assert!(
        std::ptr::eq(first_evidence.tool, second_evidence.tool),
        "the same evidence tool must reuse the interned static"
    );
    assert!(
        std::ptr::eq(first_evidence.judge_agent, second_evidence.judge_agent),
        "the same judge agent must reuse the interned static"
    );
    assert!(
        std::ptr::eq(first.allowed_tools[0], second.allowed_tools[0]),
        "the same allowed tool must reuse the interned static"
    );
    assert!(
        std::ptr::eq(first.allowed_tools[1], second.allowed_tools[1]),
        "the same allowed tool must reuse the interned static"
    );
}

// ---------------------------------------------------------------------------
// check_handoff: the CLI `--check` handoff is one-shot and read-only
// ---------------------------------------------------------------------------

#[test]
fn check_handoff_is_one_shot_without_mutating_the_environment() {
    let value = "pir-check-handoff-once-probe";
    std::env::set_var("PIR_CHECK", value);
    assert!(pir::check_handoff::check_handoff_pending());
    assert_eq!(
        pir::check_handoff::take_check_handoff().as_deref(),
        Some(value)
    );
    assert!(
        !pir::check_handoff::check_handoff_pending(),
        "the same value is not handed out twice"
    );
    assert_eq!(pir::check_handoff::take_check_handoff(), None);
    assert_eq!(
        std::env::var("PIR_CHECK").as_deref(),
        Ok(value),
        "consumption must not remove the process variable"
    );
    std::env::remove_var("PIR_CHECK");
    assert!(!pir::check_handoff::check_handoff_pending());
}
