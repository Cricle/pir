//! Native plugin slash commands reachable from the TUI (`/phone-start`,
//! `/todos`, ...).
//!
//! The TUI slash handler used to consult only the JS extension runtime's
//! `command_defs()`, so a name registered by a Rust builtin (`/phone-start`,
//! `/todos`) fell through to the normal prompt submission and was sent to the
//! model. The integration fix has two seams, pinned here without a terminal:
//!
//! 1. the pure route decision ([`non_builtin_command_route`]): a native name
//!    dispatches through the worker, a JS name keeps the extension-runtime
//!    path, and an unknown name still falls through to the prompt;
//! 2. the worker seam ([`AgentSession::native_plugin_command_names`] /
//!    [`AgentSession::dispatch_plugin_command`], the calls behind
//!    `WorkerCommand::DispatchPluginCommand`): the session's `PluginHost`
//!    registry reports the native names, and dispatch runs the registered
//!    Rust handler with the typed argument.
//!
//! `handle_command` itself is crossterm/UI-bound (private `App` +
//! `WorkerHandle`), so the route helper and the worker seam are tested
//! separately, as the TUI's other dispatch contracts are.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::*;
use pir::extensions::CommandOutcome;
use pir::plugins::{
    AgentPlugin, CommandBackend, CommandHandler, PluginInfo, RegistrationContext, ShortcutBackend,
    ShortcutHandler,
};
use pir::tui::terminal::{non_builtin_command_route, unknown_command_route, UnknownCommandRoute};

// ---------------------------------------------------------------------------
// Route decision
// ---------------------------------------------------------------------------

#[test]
fn native_js_and_unknown_routes_stay_distinct() {
    // A native (Rust backend) name dispatches — NOT a prompt.
    assert_eq!(
        non_builtin_command_route(true, false),
        UnknownCommandRoute::NativePlugin
    );
    // Native wins when both registries know the name; the PluginHost
    // registry resolves its own entry first, so the worker dispatch keeps
    // the native handler.
    assert_eq!(
        non_builtin_command_route(true, true),
        UnknownCommandRoute::NativePlugin
    );
    // A JS-only name keeps the existing extension-runtime dispatcher path.
    assert_eq!(
        non_builtin_command_route(false, true),
        UnknownCommandRoute::Extension
    );
    // An unknown name still falls through to the prompt (upstream's
    // `/skill:<name>` / template path).
    assert_eq!(
        non_builtin_command_route(false, false),
        UnknownCommandRoute::Prompt
    );
    // The legacy JS-only helper is unchanged.
    assert_eq!(unknown_command_route(true), UnknownCommandRoute::Extension);
    assert_eq!(unknown_command_route(false), UnknownCommandRoute::Prompt);
}

// ---------------------------------------------------------------------------
// Worker seam: session PluginHost snapshot + dispatch
// ---------------------------------------------------------------------------

struct NativeCommandPlugin {
    info: PluginInfo,
    runs: Arc<AtomicUsize>,
    last_args: Arc<Mutex<String>>,
}

impl NativeCommandPlugin {
    fn new(runs: Arc<AtomicUsize>, last_args: Arc<Mutex<String>>) -> Self {
        Self {
            info: PluginInfo::inline("native-command-probe"),
            runs,
            last_args,
        }
    }
}

impl AgentPlugin for NativeCommandPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        let runs = Arc::clone(&self.runs);
        let last_args = Arc::clone(&self.last_args);
        let handler: CommandHandler = Arc::new(move |args: &str| {
            let runs = Arc::clone(&runs);
            let last_args = Arc::clone(&last_args);
            let args = args.to_owned();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                *last_args
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = args.clone();
                CommandOutcome {
                    ok: true,
                    error: Some(format!("started on port {args}")),
                }
            })
        });
        ctx.register_command(
            "phone-start",
            Some("Start the phone server"),
            Some(CommandBackend::Rust(handler)),
        );
        Ok(())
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
        context_window: 4096,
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

fn agent_config(cwd: PathBuf) -> AgentSessionConfig {
    AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(ProviderRegistry::default()),
        model: fake_model(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: pir::agent::tool_execution::ToolRegistry::new(),
        session: None,
        compaction: None,
        max_turns: 1,
        system_prompt: None,
        cwd: Some(cwd),
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_plugin_command_is_exposed_and_dispatches() {
    let cwd = std::env::temp_dir().join(format!(
        "pir-tui-native-commands-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&cwd).expect("temp dir");

    let runs = Arc::new(AtomicUsize::new(0));
    let last_args = Arc::new(Mutex::new(String::new()));
    let plugin: Arc<dyn AgentPlugin> = Arc::new(NativeCommandPlugin::new(
        Arc::clone(&runs),
        Arc::clone(&last_args),
    ));
    // Inline plugin, no JS runtime: exactly the builtin-only session shape
    // the TUI worker builds for a default extension plan.
    let session = AgentSession::new_with_plugins(agent_config(cwd.clone()), vec![plugin]);

    // The snapshot the worker sends as `WorkerEvent::NativeCommands`.
    let names = session.native_plugin_command_names();
    assert!(
        names.iter().any(|name| name == "phone-start"),
        "the native registry entry must be part of the TUI snapshot: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "skill:unknown"),
        "unknown names must not be advertised as native commands: {names:?}"
    );

    // The dynamic autocomplete metadata comes from the same registry entry:
    // names alone are not enough — the slash menu shows the registry's
    // description without any hardcoded list in the TUI.
    let specs = session.native_plugin_command_specs();
    let (_, description) = specs
        .iter()
        .find(|(name, _)| name == "phone-start")
        .expect("the native registry entry must carry autocomplete metadata");
    assert_eq!(description.as_deref(), Some("Start the phone server"));

    // The menu snapshot carries PRIMARY names only (a `name:2` alias stays
    // routable but must not become a selectable row) plus the dispatcher's
    // hint/marker fields.
    let full = session.native_plugin_command_specs_full();
    assert!(
        full.iter().all(|spec| !spec.name.contains(':')),
        "invocation aliases leaked into the menu: {full:?}"
    );
    let spec = full
        .iter()
        .find(|spec| spec.name == "phone-start")
        .expect("the menu snapshot carries the native command");
    assert_eq!(spec.description.as_deref(), Some("Start the phone server"));

    // The slash route built from that snapshot chooses DISPATCH (not prompt)
    // for the native name, and still falls through for an unknown name.
    let is_native = |candidate: &str| names.iter().any(|name| name == candidate);
    assert_eq!(
        non_builtin_command_route(is_native("phone-start"), false),
        UnknownCommandRoute::NativePlugin,
        "`/phone-start 8799` must not be submitted to the model"
    );
    assert_eq!(
        non_builtin_command_route(is_native("skill:unknown"), false),
        UnknownCommandRoute::Prompt
    );

    // The worker command's dispatch (`handle_session_command` →
    // `AgentSession::dispatch_plugin_command`): the handler runs and its
    // display text (the `CommandOutcome.error` channel, print-mode parity)
    // comes back.
    let outcome = session
        .dispatch_plugin_command("phone-start", "8799")
        .await
        .expect("native command dispatch");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.error.as_deref(), Some("started on port 8799"));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the registered handler ran");
    assert_eq!(
        last_args
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_str(),
        "8799"
    );

    // An unregistered name is an error (the TUI reports it as a notice), not
    // a silently swallowed prompt.
    let error = session
        .dispatch_plugin_command("no-such-command", "")
        .await
        .expect_err("unknown command must fail");
    assert!(
        error.to_string().contains("not registered"),
        "unexpected error text: {error}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// The TUI feeds native plugin commands into the slash menu through the
/// `CommandProvider` seam (never a fixed list): whatever the session registry
/// reports appears, with its description, and clearing the provider removes
/// it again.
#[test]
fn native_command_provider_feeds_the_slash_menu() {
    use pir::tui::autocomplete::{
        register_native_command_provider, CombinedAutocompleteProvider, CommandProvider,
        SlashCommand,
    };

    struct StaticCommands(Vec<SlashCommand>);
    impl CommandProvider for StaticCommands {
        fn commands(&self) -> Vec<SlashCommand> {
            self.0.clone()
        }
    }

    register_native_command_provider(Some(Arc::new(StaticCommands(vec![SlashCommand::new(
        "phone-start",
        "Start the phone server",
    )]))));
    let provider = CombinedAutocompleteProvider::with_builtin_commands(PathBuf::from("."));
    let suggestions = provider
        .suggestions(&["/phone-start".to_string()], 0, 12, false)
        .expect("the native command must appear in the slash menu");
    assert!(
        suggestions.items.iter().any(|item| {
            item.value == "phone-start"
                && item.description.as_deref() == Some("Start the phone server")
        }),
        "native suggestion missing: {:?}",
        suggestions.items
    );

    register_native_command_provider(None);
    assert!(
        pir::tui::autocomplete::native_command_provider().is_none(),
        "clearing the provider must take effect"
    );
}

// ---------------------------------------------------------------------------
// Plugin shortcut snapshot (Phase 3): normalization, dispatch by id,
// diagnostics, reload re-send and the user layer
// ---------------------------------------------------------------------------

/// A native plugin that registers Rust-backed shortcuts. `late` models a
/// registration only present after a reload (`register()` runs again).
struct NativeShortcutPlugin {
    info: PluginInfo,
    runs: Arc<AtomicUsize>,
    keys: Vec<(String, Option<String>)>,
    late: Option<(String, Arc<AtomicBool>)>,
}

impl NativeShortcutPlugin {
    fn new(name: &str, runs: Arc<AtomicUsize>, keys: Vec<(&str, Option<&str>)>) -> Self {
        Self {
            info: PluginInfo::inline(name),
            runs,
            keys: keys
                .into_iter()
                .map(|(key, description)| (key.to_owned(), description.map(str::to_owned)))
                .collect(),
            late: None,
        }
    }

    fn with_late(mut self, key: &str, flag: Arc<AtomicBool>) -> Self {
        self.late = Some((key.to_owned(), flag));
        self
    }
}

impl AgentPlugin for NativeShortcutPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        let mut keys = self.keys.clone();
        if let Some((key, flag)) = &self.late {
            if flag.load(Ordering::SeqCst) {
                keys.push((key.clone(), Some("registered on reload".to_owned())));
            }
        }
        for (key, description) in keys {
            let runs = Arc::clone(&self.runs);
            let handler: ShortcutHandler = Arc::new(move || {
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    CommandOutcome {
                        ok: true,
                        error: None,
                    }
                })
            });
            ctx.register_shortcut(
                &key,
                description.as_deref(),
                Some(ShortcutBackend::Rust(handler)),
            );
        }
        Ok(())
    }
}

fn temp_cwd(label: &str) -> PathBuf {
    let cwd = std::env::temp_dir().join(format!(
        "pir-tui-native-shortcuts-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&cwd).expect("temp dir");
    cwd
}

/// The snapshot normalizes a native registration into a stable
/// `plugin:<owner>:<canonical-key>` id, keeps the backend distinction, and
/// dispatches BY ID (the TUI contract).
#[tokio::test(flavor = "current_thread")]
async fn native_shortcut_snapshot_is_normalized_and_dispatches_by_id() {
    let cwd = temp_cwd("snapshot");
    let runs = Arc::new(AtomicUsize::new(0));
    let plugin: Arc<dyn AgentPlugin> = Arc::new(NativeShortcutPlugin::new(
        "native-shortcut-probe",
        Arc::clone(&runs),
        // Deliberately non-canonical spelling: the keymap layer owns the
        // canonical form, and the raw spelling is kept for the JS lookup.
        vec![("Ctrl+Shift+A", Some("Open the panel"))],
    ));
    let session = AgentSession::new_with_plugins(agent_config(cwd.clone()), vec![plugin]);
    let host = session.plugin_host().expect("session plugin host");

    let snapshot = host.shortcut_snapshot();
    assert_eq!(
        snapshot.generation,
        host.registry_generation(),
        "the snapshot is stamped with the live registry generation"
    );
    assert_eq!(
        snapshot.bindings.len(),
        1,
        "unexpected diagnostics: {:?}",
        snapshot.diagnostics
    );
    let binding = &snapshot.bindings[0];
    assert_eq!(binding.key, "ctrl+shift+a", "the id suffix is canonical");
    assert_eq!(
        binding.registered_key, "Ctrl+Shift+A",
        "the raw registration spelling is preserved for the runtime lookup"
    );
    assert_eq!(
        binding.backend,
        pir::plugins::host::ShortcutBackendKind::Rust
    );
    assert!(binding.id.starts_with("plugin:"), "{}", binding.id);
    assert!(binding.id.ends_with(":ctrl+shift+a"), "{}", binding.id);
    assert_eq!(
        binding.description.as_deref(),
        Some("Open the panel"),
        "the snapshot carries the registration description"
    );

    // The keymap contribution carries the same id and the canonical chord.
    let contribution = snapshot
        .contributions
        .iter()
        .find(|contribution| contribution.id == binding.id)
        .expect("the contribution uses the binding id");
    assert_eq!(contribution.chords.len(), 1);
    assert_eq!(contribution.chords[0].canonical_text(), "ctrl+shift+a");

    // Dispatch BY ID: the worker seam the TUI calls with a resolved id.
    let outcome = session
        .invoke_plugin_shortcut(&binding.id)
        .await
        .expect("by-id dispatch");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // The host entry point does the same (one path for both backends).
    let outcome = host
        .invoke_shortcut_id(&binding.id)
        .await
        .expect("host by-id dispatch");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // An id no plugin registered is an error, never a silent no-op.
    let error = host
        .invoke_shortcut_id("plugin:nobody:ctrl+shift+z")
        .await
        .expect_err("unknown id");
    assert!(
        error.to_string().contains("not registered"),
        "unexpected error: {error}"
    );

    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Invalid chords and reserved collisions become diagnostics (never stored
/// raw), a cross-plugin duplicate resolves last-wins, and a reload re-sends a
/// generation-tagged snapshot that includes a late registration.
#[tokio::test(flavor = "current_thread")]
async fn shortcut_snapshot_diagnostics_duplicates_and_reload_resend() {
    let cwd = temp_cwd("diag");
    let runs = Arc::new(AtomicUsize::new(0));
    let late = Arc::new(AtomicBool::new(false));
    let first: Arc<dyn AgentPlugin> = Arc::new(
        NativeShortcutPlugin::new(
            "shortcut-diag-a",
            Arc::clone(&runs),
            vec![
                ("ctrl+shift+n", Some("valid")),
                // Not a chord: must be a diagnostic, not a stored raw key.
                ("ctrl+shift+nosuchkey", None),
                // A builtin default (`app.model.select`): reserved.
                ("ctrl+l", Some("collides with a builtin")),
                // Also registered by the second plugin (last wins).
                ("ctrl+shift+d", Some("first owner")),
            ],
        )
        .with_late("alt+g", Arc::clone(&late)),
    );
    let second: Arc<dyn AgentPlugin> = Arc::new(NativeShortcutPlugin::new(
        "shortcut-diag-b",
        Arc::clone(&runs),
        vec![("Ctrl+Shift+D", Some("second owner"))],
    ));
    let session = AgentSession::new_with_plugins(agent_config(cwd.clone()), vec![first, second]);
    let host = session.plugin_host().expect("session plugin host");
    let snapshot = host.shortcut_snapshot();

    let ids: Vec<&str> = snapshot
        .bindings
        .iter()
        .map(|binding| binding.id.as_str())
        .collect();
    assert!(
        ids.iter()
            .all(|id| !id.ends_with(":ctrl+shift+nosuchkey") && !id.ends_with(":ctrl+l")),
        "invalid and reserved shortcuts must not be published: {ids:?}"
    );
    assert!(
        ids.iter().any(|id| id.ends_with(":ctrl+shift+n")),
        "the valid binding is published: {ids:?}"
    );
    // Invalid chord: diagnostic, and the raw string is not a binding.
    assert!(
        snapshot.diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("invalid key chord")
            && diagnostic.message.contains("ctrl+shift+nosuchkey")),
        "{:?}",
        snapshot.diagnostics
    );
    // Reserved: the diagnostic names the builtin that keeps the chord.
    assert!(
        snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("app.model.select")
                && diagnostic.message.contains("ctrl+l")),
        "{:?}",
        snapshot.diagnostics
    );
    // Duplicate across plugins: exactly one binding per chord, last owner
    // wins, and the conflict is reported.
    let duplicates: Vec<&str> = snapshot
        .bindings
        .iter()
        .filter(|binding| binding.key == "ctrl+shift+d")
        .map(|binding| binding.owner.as_str())
        .collect();
    assert_eq!(duplicates.len(), 1, "one winner per chord: {duplicates:?}");
    assert!(
        duplicates[0].contains("shortcut-diag-b"),
        "the last registration wins: {duplicates:?}"
    );
    assert!(
        snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("registered by both")),
        "{:?}",
        snapshot.diagnostics
    );

    // `/reload` re-send: the rebuild moves the generation and the late
    // registration is part of the new snapshot.
    let before = snapshot.generation;
    late.store(true, Ordering::SeqCst);
    host.rebuild_registry().await;
    let after = host.shortcut_snapshot();
    assert!(
        after.generation > before,
        "a rebuild must move the snapshot generation ({} -> {})",
        before,
        after.generation
    );
    assert!(
        after
            .bindings
            .iter()
            .any(|binding| binding.id.ends_with(":alt+g")),
        "the late registration reaches the re-sent snapshot: {:?}",
        after.bindings
    );

    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A settings `keybindings` entry naming a plugin id rebinds or disables the
/// plugin default through the keymap snapshot, and rebinding onto a builtin
/// chord is reported as a conflict the builtin wins.
#[tokio::test(flavor = "current_thread")]
async fn plugin_keybinding_user_layer_rebinds_disables_and_reports_conflicts() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pir::tui::keybindings::{Keybindings, ResolveSource};

    let cwd = temp_cwd("user-layer");
    let runs = Arc::new(AtomicUsize::new(0));
    let plugin: Arc<dyn AgentPlugin> = Arc::new(NativeShortcutPlugin::new(
        "shortcut-user-layer",
        Arc::clone(&runs),
        vec![("ctrl+shift+a", Some("Plugin default"))],
    ));
    let session = AgentSession::new_with_plugins(agent_config(cwd.clone()), vec![plugin]);
    let host = session.plugin_host().expect("session plugin host");
    let snapshot = host.shortcut_snapshot();
    let id = snapshot
        .bindings
        .first()
        .expect("the plugin binding is published")
        .id
        .clone();
    let contributions = snapshot.contributions;
    let ctrl_shift_a = KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let alt_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT);
    let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);

    // The plugin default resolves through the keymap.
    let keybindings = Keybindings::new().with_contributions(&contributions);
    let combos = keybindings
        .keys_for_id(&id)
        .expect("the plugin id resolves through the snapshot");
    assert!(combos.iter().any(|combo| combo.matches(&ctrl_shift_a)));

    // A user rebind of the plugin id (settings `keybindings`): the user layer
    // is part of `Keybindings`, so the resolver reports `User`, not `Plugin`.
    let settings = serde_json::json!({ (id.clone()): "alt+g" });
    let keybindings = Keybindings::from_settings(Some(&settings))
        .expect("valid settings")
        .with_contributions(&contributions);
    assert_eq!(
        keybindings
            .keymap_binding(&id)
            .map(|binding| binding.source),
        Some(ResolveSource::User)
    );
    let combos = keybindings.keys_for_id(&id).expect("rebound id resolves");
    assert!(
        combos.iter().any(|combo| combo.matches(&alt_g)),
        "the user chord must replace the plugin default"
    );
    assert!(
        !combos.iter().any(|combo| combo.matches(&ctrl_shift_a)),
        "the plugin default must be gone after the rebind"
    );

    // An explicit disable (`[]`) leaves the id resolved with NO chords: it
    // never matches a keypress, while `/keys` can still list it as disabled.
    let settings = serde_json::json!({ (id.clone()): [] });
    assert_eq!(
        settings.get(&id),
        Some(&serde_json::Value::Array(Vec::new())),
        "the disable entry is an explicit empty array"
    );
    let keybindings = Keybindings::from_settings(Some(&settings))
        .expect("valid settings")
        .with_contributions(&contributions);
    assert!(
        keybindings
            .keys_for_id(&id)
            .is_some_and(|combos| combos.is_empty()),
        "a disabled plugin id must resolve to an empty chord list"
    );
    assert!(
        keybindings.key_text_for(&id).is_empty(),
        "a disabled plugin id must display no chord"
    );

    // Rebinding onto a builtin chord: the user layer outranks the builtin
    // default (documented precedence user > built-in > plugin), so the
    // builtin is the reported loser.
    let settings = serde_json::json!({ (id.clone()): "ctrl+l" });
    let keybindings = Keybindings::from_settings(Some(&settings))
        .expect("valid settings")
        .with_contributions(&contributions);
    assert!(
        keybindings
            .conflicts()
            .iter()
            .any(|conflict| conflict.shadowed == "app.model.select" && conflict.winner == id),
        "{:?}",
        keybindings.conflicts()
    );
    assert!(
        keybindings
            .keys_for_id(&id)
            .is_some_and(|combos| combos.iter().any(|combo| combo.matches(&ctrl_l))),
        "the user's plugin rebind keeps the chord"
    );

    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&cwd);
}
