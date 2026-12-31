use super::*;

/// Run the interactive loop. Blocks until the user exits (Ctrl+D on an
/// empty editor or double Ctrl+C). `theme` is an explicit `--theme/--use-theme`
/// override applied after the settings default (custom themes from
/// `<agent_dir>/themes/*.json` are registered first, so either name resolves).
/// `session` is the resolved session plan (picker already applied upstream in
/// `main.rs`); the worker attaches that storage once and drives every prompt
/// through one `AgentSession`. `initial_messages` are the upstream positional
/// entry messages: each is displayed and enqueued to the agent in order
/// (upstream `initialMessage` + `initialMessages`). `tool_selection` is the
/// host-resolved `--tools`/settings selection; it is only the active override
/// (the F12 rule: the registry is never filtered, so every registered tool
/// stays callable) and activates `defaultActive: false` tools exactly when the
/// selection names them.
/// `settings_diagnostics` are the deduplicated startup settings load failures:
/// each becomes a `Warning: …` chat notice before the crash notice, matching
/// the interactive upstream host (the CLI prints them to stderr only for
/// non-interactive modes).
// The options mirror the upstream `createInteractiveTui` options object
// one-to-one; they travel as one struct so every caller names its fields.
/// Append decoded input to the pending queue under the DROP-OLDEST overflow
/// rule.
///
/// The old backpressure stopped pulling console records once the decoded
/// queue was full and left the rest in the OS console buffer. A paste storm
/// then overflows that bounded OS buffer, and conhost drops the NEWEST
/// records — exactly the user's last keystrokes. The queue is a burst
/// buffer whose tail defines typing latency, so the OLDEST queued events are
/// the ones to discard; the tail is always preserved (a single burst larger
/// than the cap keeps its last `PENDING_INPUT_MAX_EVENTS` events).
fn push_pending_input(
    pending: &mut VecDeque<Event>,
    mut events: Vec<Event>,
    trace: &mut InputLoopTrace,
) {
    if events.is_empty() {
        return;
    }
    if events.len() > PENDING_INPUT_MAX_EVENTS {
        let excess = events.len() - PENDING_INPUT_MAX_EVENTS;
        events.drain(..excess);
        trace.note_dropped_input(excess as u64);
    }
    let overflow = pending
        .len()
        .saturating_add(events.len())
        .saturating_sub(PENDING_INPUT_MAX_EVENTS);
    if overflow > 0 {
        let dropped = overflow.min(pending.len());
        pending.drain(..dropped);
        trace.note_dropped_input(dropped as u64);
    }
    pending.extend(events);
}

pub fn run(options: TuiRunOptions<'_>) -> pir_core::Result<()> {
    let TuiRunOptions {
        extension_paths,
        theme,
        session,
        session_dir,
        resource_paths,
        initial_messages,
        tool_selection,
        cli_tui_mode,
        settings,
        package_themes,
        settings_diagnostics,
        overrides,
    } = options;
    // TUI phase timings (PI_TIMING=1 / PI_STARTUP_BENCHMARK): the startup
    // slice run_mode's pre-mode report cannot see (config/theme/extension
    // loads, first frame) plus the exit slice; reported after the terminal
    // is restored so the report never corrupts the frame.
    let mut timings = pir_core::config::timings::StartupTimings::new();
    // Load the pi configuration (models.json + the CLI's settings snapshot).
    // The full model ENVIRONMENT (not only the configured default) is loaded
    // so a CLI `--model/--provider` can select any available model, including
    // a built-in provider absent from models.json (upstream
    // `ModelRuntime.getAvailable` + `findInitialModel`).
    let environment = match pir_core::ai::providers::load_pi_environment_with_settings(settings) {
        Ok(environment) => Some(environment),
        Err(error) => {
            eprintln!("pir: {error}");
            None
        }
    };
    // The starting model: CLI flags first (`--provider/--model/--thinking/
    // --api-key/--models`), then the configured/settings default — the same
    // resolution order print mode applies.
    //
    // The models.json-only snapshot is a fallback for when the full
    // environment is unavailable or resolves no usable model. Loading it
    // eagerly composed every models.json provider a second time on every TUI
    // start even though the resolution below replaced it immediately.
    let load_configured = || match pir_core::ai::providers::load_pi_config_with_settings(settings) {
        Ok(configured) => configured,
        Err(error) => {
            eprintln!("pir: {error}");
            None
        }
    };
    let configured;
    let mut startup_model_pairs: Option<Vec<(String, String)>> = None;
    let mut scoped_refs_from_cli: Vec<String> = Vec::new();
    let mut resolved_thinking: Option<pir_core::ai::types::ThinkingLevel> = None;
    match environment {
        Some(environment) => {
            match pir_core::coding_agent::overrides::resolve_model(
                &overrides.model,
                &environment.models,
                &environment.api_keys,
                &environment.settings,
            ) {
                Ok(selection) => {
                    for diagnostic in &selection.diagnostics {
                        eprintln!("Warning: {diagnostic}");
                    }
                    scoped_refs_from_cli =
                        pir_core::coding_agent::overrides::scoped_refs(&selection.scoped_models);
                    // Reuse the environment's materialized model list for the
                    // `/model` candidates; `registry.get_models()` would deep
                    // clone every `Model` again just to read provider/id.
                    startup_model_pairs = Some(
                        environment
                            .models
                            .iter()
                            .map(|model| (model.provider.clone(), model.id.clone()))
                            .collect(),
                    );
                    // Move the environment fields: resolution is done and the
                    // TUI only needs this one snapshot.
                    configured = Some(pir_core::ai::providers::PiConfiguredModel {
                        registry: environment.registry,
                        model: selection.model,
                        api_key: selection.api_key,
                        api_keys: environment.api_keys,
                        settings: environment.settings,
                    });
                    // The resolved thinking level is handed to the worker
                    // through the overrides below (the session build reads it).
                    resolved_thinking = Some(selection.thinking);
                }
                Err(error) => {
                    if overrides.model.requested() {
                        // An explicit CLI selection that cannot be resolved is
                        // fatal, like print mode: silently falling back would
                        // run a different model than the user asked for.
                        return Err(error);
                    }
                    configured = load_configured();
                }
            }
        }
        None => configured = load_configured(),
    }
    timings.time("tui.loadConfig");

    // `tuiMode`: the `--tui-mode` CLI flag wins over settings.json (upstream
    // `createInteractiveTui` options override `getTuiMode`); default
    // fullscreen (upstream SETTINGS_DEFAULTS).
    let tui_mode = match cli_tui_mode.as_deref() {
        Some("regular") => TuiMode::Regular,
        // P1-1: an explicit `--tui-mode fullscreen` wins outright — only an
        // ABSENT flag falls back to the `tuiMode` setting (upstream
        // `createInteractiveTui` options override `getTuiMode`; a settings
        // value of "regular" must not demote an explicit CLI request).
        Some("fullscreen") => TuiMode::Fullscreen,
        None => match configured.as_ref().and_then(|c| c.settings.tui_mode) {
            Some(TuiMode::Regular) => TuiMode::Regular,
            _ => TuiMode::Fullscreen,
        },
        // main.rs validates the value before the host runs.
        Some(_) => TuiMode::Fullscreen,
    };

    // Skills + prompt templates for this run (CLI paths, settings paths,
    // default dirs; project dirs trust-gated). They back the `/skill:<name>`
    // and `/template` prompt-command expansion, the autocomplete entries, and
    // the system-prompt skills section (via the facade's context builder).
    let cwd = std::env::current_dir().unwrap_or_default();
    let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &super::global_agent_dir());
    let resources = std::sync::Arc::new(
        pir_core::coding_agent::resources::DiscoveredResources::discover(
            &pir_core::coding_agent::resources::ResourceDiscoveryOptions {
                cwd: &cwd,
                agent_dir: &super::global_agent_dir(),
                project_trusted: trusted,
                cli_skill_paths: &resource_paths.skill_paths,
                cli_prompt_paths: &resource_paths.prompt_paths,
                no_skills: resource_paths.no_skills,
                no_prompt_templates: resource_paths.no_prompt_templates,
            },
        ),
    );
    register_resource_commands(&configured, &resources);
    timings.time("tui.resources");

    // Custom themes: `<agent_dir>/themes/*.json` (upstream
    // `getCustomThemesDir`). Register before resolving the theme name so
    // `settings.theme` and `--theme/--use-theme <name>` can select them;
    // invalid files are reported and skipped. `--no-themes` skips every
    // discovery source (upstream `noThemes`), while `--theme <path>` registers
    // exactly the named files/directories.
    let global_dir = Some(super::global_agent_dir());
    if !overrides.no_themes {
        if let Some(global_dir) = &global_dir {
            match load_custom_themes(&global_dir.join("themes")) {
                Ok(loaded) => {
                    for (file, error) in &loaded.errors {
                        eprintln!("pir: skipping theme {file}: {error}");
                    }
                }
                Err(error) => eprintln!("pir: cannot read themes directory: {error}"),
            }
        }
        // Package-contributed themes (settings.packages; upstream
        // resource-loader.ts merges them into the same registry): resolved once
        // by the CLI and handed through, so the package tree is not scanned
        // again here.
        {
            let loaded = crate::theme::load_custom_theme_files(package_themes);
            for (file, error) in &loaded.errors {
                eprintln!("pir: skipping package theme {file}: {error}");
            }
        }
    }
    // `--theme <path>` entries: files load directly; directories contribute
    // every `*.json` inside them (upstream `additionalThemePaths`).
    {
        let mut theme_files: Vec<std::path::PathBuf> = Vec::new();
        for path in &overrides.theme_paths {
            if path.is_dir() {
                if let Ok(entries) = std::fs::read_dir(path) {
                    for entry in entries.flatten() {
                        let candidate = entry.path();
                        if candidate
                            .extension()
                            .is_some_and(|extension| extension == "json")
                        {
                            theme_files.push(candidate);
                        }
                    }
                }
            } else {
                theme_files.push(path.clone());
            }
        }
        if !theme_files.is_empty() {
            let loaded = crate::theme::load_custom_theme_files(&theme_files);
            for (file, error) in &loaded.errors {
                eprintln!("pir: skipping theme {file}: {error}");
            }
        }
    }
    timings.time("tui.themes");

    // Keybindings: `<agent_dir>/keybindings.json` (upstream
    // `KeybindingsManager.create`) with the settings.json `keybindings`
    // object merged on top. The file loader migrates legacy names and drops
    // invalid chords; settings win per action id.
    let loaded_keybindings =
        pir_core::config::keybindings::load_keybindings_file(&super::global_agent_dir());
    for error in &loaded_keybindings.errors {
        eprintln!("pir: {error}");
    }
    let keybindings = Keybindings::from_settings_and_file(
        settings.settings.keybindings.as_ref(),
        Some(&loaded_keybindings),
    );
    let keybindings = match keybindings {
        Ok(keybindings) => keybindings,
        Err(error) => {
            eprintln!("pir: invalid keybindings in settings.json ({error}); using defaults");
            Keybindings::from_settings_and_file(None, Some(&loaded_keybindings))
                .unwrap_or_else(|_| Keybindings::new())
        }
    };
    timings.time("tui.keybindings");
    // The plugin half of the keymap: settings entries naming a plugin id
    // (`plugin:<owner>:<canonical-key>`) rebind or disable a plugin default.
    // They are also held here and layered over every shortcut snapshot the
    // host publishes, so a plugin id registered later still picks up its
    // override.
    let plugin_shortcut_overrides =
        plugin_shortcut_user_layer(settings.settings.keybindings.as_ref());

    // Inline-image capabilities: the settings-resolved set feeds the process-
    // wide cell the transcript image blocks (`ContentBlock::Image`) and the
    // `/image` preview read (upstream `setCapabilities(getCapabilities())`).
    {
        let terminal_settings = configured
            .as_ref()
            .and_then(|configured| configured.settings.terminal.as_ref())
            .or(settings.settings.terminal.as_ref());
        let capabilities = crate::terminal_image::capabilities_with_overrides(
            crate::terminal_image::overrides_from_terminal_settings(terminal_settings),
        );
        crate::terminal_image::set_resolved_capabilities(capabilities);
    }

    // Crash-log attribution (§7 #20): register the extension entry points this
    // session is about to load, so a panic whose backtrace contains an
    // extension source file records which extension it was (upstream
    // `findExtensionStackMatches` over the loaded extension list). Discovery
    // is the same pass the runtime performs below.
    #[cfg(feature = "extensions")]
    pir_core::coding_agent::crash_log::register_extensions_from_paths(&extension_paths);

    // Load the extension runtime once and share the Send+Sync handle between
    // this UI thread (commands/shortcuts) and the worker thread (events,
    // tools, prompt input). `load_extension_runtime` is async, and this
    // function runs under the host's tokio runtime (the interactive host is
    // entered from the async main body), where driving a throwaway runtime
    // with `block_on` on this very thread would panic ("cannot start a
    // runtime from within a runtime"): the throwaway current-thread runtime
    // is built and driven on its own std thread instead, like the other
    // runtime-carrying threads in this file.
    let ext: Option<Arc<ExtensionHandle>> = if extension_paths.is_empty() {
        None
    } else {
        // The pi configuration (and its provider registry) is already loaded:
        // build the catalog on this thread and move it into the loader so
        // factories that resolve models during load see it. `configured` may
        // be `None` (configuration error reported above); the loader then
        // keeps the legacy empty-catalog behavior.
        //
        // A builtin-only plan runs on the plan-only handle (no actor, no
        // JavaScript engine): the serialized catalog is only readable by the
        // JS face (`ctx.getModelsJson` / `pi.getModelsJson`), so serializing
        // every model would be pure startup cost. It is not free: with the
        // full built-in catalog configured, `ModelCatalog::from_registry`
        // plus `apply` measured 93 ms at debug opt-level 0 (`tui.extensions`
        // phase, PI_TIMING). Partition exactly like the loader does and only
        // build the catalog when an on-disk JS path survives.
        let has_js_extension_paths = !pir_core::plugins::partition_paths(&extension_paths)
            .1
            .is_empty();
        let model_catalog = if has_js_extension_paths {
            configured.as_ref().map(|configured| {
                pir_core::agent_session::ModelCatalog::from_registry(&configured.registry)
            })
        } else {
            None
        };
        let loaded = std::thread::Builder::new()
            .name("pir-ext-load".to_owned())
            .spawn({
                let extension_paths = extension_paths.clone();
                move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            eprintln!("pir: cannot start the extension loader runtime: {error}");
                            return None;
                        }
                    };
                    runtime.block_on(
                        pir_core::agent_session::load_extension_runtime_with_catalog(
                            &extension_paths,
                            pir_core::extensions::ExtensionConfig {
                                mode: "interactive".to_string(),
                                has_ui: true,
                                ..Default::default()
                            },
                            model_catalog.as_ref(),
                        ),
                    )
                }
            });
        match loaded {
            Ok(handle) => match handle.join() {
                Ok(extension_runtime) => extension_runtime.map(Arc::new),
                Err(panic) => std::panic::resume_unwind(panic),
            },
            Err(error) => {
                eprintln!("pir: cannot start the extension loader thread: {error}");
                None
            }
        }
    };
    timings.time("tui.extensions");

    // Extension-registered slash commands join the autocomplete popup.
    if let Some(extensions) = &ext {
        crate::autocomplete::register_extension_command_provider(Some(Arc::new(
            ExtensionCommandProvider {
                handle: Arc::clone(extensions),
            },
        )));
        // Push the theme registry backing `ui.getThemes/getTheme/setTheme`
        // (built-ins + custom themes from <agent_dir>/themes).
        extensions.update_theme_registry(theme_registry_json());
        // Push the settings/keybindings-file-resolved key text backing the
        // `keyText`/`keyHint` functions injected into extension render
        // contexts (upstream #11630). Headless modes never push this, so a
        // renderer there formats empty hints exactly like upstream RPC/print.
        extensions.update_keybinding_hints(keybindings.keybinding_hints_json());
    }

    // D8: keep the session root's SOURCE, not only the resolved string. The
    // CLI resolved `session_dir` once (`resolve_session_dir`) and the default
    // layout embeds the agent dir; an explicit choice (`--session-dir`, the
    // env override, settings `sessionDir`) stays pinned, the default is
    // re-resolved at each session-facing command. At startup the resolved
    // value is exactly `session_dir`, so startup behaviour is unchanged.
    let session_dir_source = SessionDirSource::from_startup(
        &session_dir,
        // The same cwd text the worker's `/new`/`/fork` seams resolve with
        // (`current_cwd_text`), so the classification compares like with like.
        &super::current_cwd_text(),
        settings.settings.session_dir.as_deref(),
        pir_core::config::env::session_dir_override().as_deref(),
        &super::global_agent_dir(),
    );

    let mut session_cwd_override: Option<String> = None;
    // `fork` on a missing-cwd resume replaces the plan itself (upstream
    // `switchToForkedSession`): the interactive start then opens the NEW
    // session, not the one it was asked for.
    let mut session = session;
    if let pir_core::coding_agent::session_resolve::SessionPlan::Open(path) = &session {
        // Upstream `main.ts` startup flow (getMissingSessionCwdIssue →
        // promptForMissingSessionCwd): a stored session whose cwd vanished is
        // continued in the CURRENT cwd (cwdOverride), forked into a NEW session
        // there, or the interactive start is cancelled. Detection reads only
        // the bounded header probe, so a huge resumed session is not fully
        // parsed just to check its cwd.
        if let Some(issue) = crate::session_cwd::detect_missing_session_cwd(path) {
            let fallback = super::current_cwd_text();
            let _vt_picker = crate::stdin_buffer::suspend_windows_vt_input_for_picker();
            let choice = crate::session_cwd::prompt_missing_session_cwd(&issue, &fallback);
            drop(_vt_picker);
            match crate::session_cwd::missing_cwd_resolution(choice, &fallback) {
                crate::session_cwd::MissingCwdResolution::ContinueIn { cwd } => {
                    session_cwd_override = Some(cwd);
                }
                crate::session_cwd::MissingCwdResolution::ForkInto { cwd } => {
                    // An explicit `--session-dir` is a real custom store; the
                    // default layout follows the FORK's cwd (upstream passes
                    // `getCustomSessionDir()`, undefined for a default store).
                    let fork_dir = match &session_dir_source {
                        SessionDirSource::Pinned(dir) => Some(std::path::Path::new(dir)),
                        SessionDirSource::AgentDirDefault => None,
                    };
                    match crate::session_cwd::fork_missing_session_into(path, &cwd, fork_dir) {
                        Ok(fork) => match fork.session_file() {
                            Some(fork_path) => {
                                session =
                                    pir_core::coding_agent::session_resolve::SessionPlan::Open(
                                        fork_path.to_path_buf(),
                                    );
                            }
                            None => {
                                eprintln!("cannot fork session: the fork has no file");
                                return Ok(());
                            }
                        },
                        Err(error) => {
                            eprintln!("cannot fork session: {error}");
                            return Ok(());
                        }
                    }
                }
                // Upstream exits without starting the interactive TUI; the
                // session file is untouched.
                crate::session_cwd::MissingCwdResolution::Cancel => return Ok(()),
            }
        }
    }
    let startup_resumed_in_current_cwd = session_cwd_override.is_some();

    // Terminal safety during `App::new`: it enters raw mode and the alternate
    // screen before the post-app guard exists. This startup guard is armed
    // first (it drops on an error return or panic) and is disarmed without
    // clearing ownership once the normal guard below takes over.
    let startup_restore = TerminalRestoreGuard::new();
    let mut app = App::new(
        configured,
        &extension_paths,
        keybindings,
        ext.clone(),
        None,
        session_dir_source,
        tui_mode,
        resolved_thinking,
    )?;
    timings.time("tui.app");
    // The settings-derived plugin-id overrides (parsed above) must be in place
    // before the first shortcut snapshot lands, so a user rebind/disable of a
    // plugin binding applies from the first keypress.
    app.set_plugin_shortcut_user_layer(plugin_shortcut_overrides);
    // W11-C: the alt-screen viewport router resolves its `tui.altScreen.*`
    // ids (pageUp/pageDown/halfPage/line/…) through the live keybinding map,
    // so a settings override for the family applies.
    app.alt
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_keybindings(app.keybindings.clone());
    // `/reload` re-discovers skills/prompts from the same CLI path inputs.
    app.resource_paths = resource_paths.clone();
    // The `--models` / settings `enabledModels` scope: the footer's provider
    // count, the model selector's `scoped` view and `/model <term>` matching
    // all read this mirror (upstream `session.scopedModels`).
    if !scoped_refs_from_cli.is_empty() {
        *app.scoped_refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = scoped_refs_from_cli.clone();
    }
    // `/model` autocomplete follows the effective scope (upstream
    // `getArgumentCompletions` narrows to `scopedModels` when one is set).
    refresh_model_completions(&app, startup_model_pairs);
    // `--name`: the session display name (upstream `setSessionName`), applied
    // to the session the worker attaches.
    app.session_name = overrides.session_name.clone();

    // P2-6: restore the terminal (raw mode + alternate screen + bracketed
    // paste) on every exit path from here on — early `?` returns out of the
    // event loop, panic unwinds, and the normal exit. The guard also holds the
    // frame writer so its drop can drain the queue before leaving the alternate
    // screen: it is declared after `app`, so it drops FIRST, and without the
    // drain the writer thread would paint the remaining frames onto the
    // restored main screen.
    let _terminal_restore = {
        let mut guard = TerminalRestoreGuard::new();
        guard.track_writer(app.core.terminal().frame_writer());
        guard
    };
    startup_restore.disarm_keeping_ownership();
    install_panic_hook();
    // E7: a SIGTERM/SIGHUP/SIGINT used to kill the process with raw mode and
    // the alternate screen still active (only panics were covered). The
    // handlers latch the signal; the loop below exits through the normal
    // teardown and the process then exits with the conventional 128+N code.
    clear_termination_signal();
    install_termination_signal_handlers();

    // Async session runs on a dedicated current-thread runtime thread; the
    // UI loop stays synchronous on the main thread. The event queue is
    // bounded ([`WORKER_EVENT_QUEUE_BOUND`]): lifecycle events apply
    // backpressure, provider deltas are coalesced by [`WorkerEventSender`]
    // so a slow frame cannot queue one heap event per token.
    let (event_tx, event_rx) = {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WorkerEvent>(WORKER_EVENT_QUEUE_BOUND);
        (WorkerEventSender::new(tx), rx)
    };
    // W10-D: factory/custom-entry renderers run on dedicated worker threads;
    // the event loop only snapshots work and installs results. The App-held
    // senders keep the workers alive; dropping them stops the threads.
    start_render_workers(&app, event_tx.clone())?;
    // The dispatcher is spawned even without a JS runtime: native plugin
    // completion providers ride the SAME thread/cadence (their service cell is
    // empty until the worker publishes it, so the no-native path is unchanged).
    let ext_dispatcher = spawn_ext_dispatcher(
        ext.clone(),
        event_tx.clone(),
        Arc::clone(&app.native_completions),
    );
    if let Some(dispatcher) = &ext_dispatcher {
        app.ext_dispatcher = Some(dispatcher.clone());
    }
    let mut worker = WorkerHandle::spawn(
        event_tx.clone(),
        WorkerParts {
            configured: app.configured.clone(),
            extensions: ext.clone(),
            session_plan: session,
            session_dir: app.session_dir.clone(),
            resources: std::sync::Arc::clone(&resources),
            tool_selection,
            native_statuses: std::sync::Arc::clone(&app.native_statuses),
            overrides: WorkerOverrides {
                thinking: resolved_thinking,
                session_name: overrides.session_name.clone(),
                scoped_refs: scoped_refs_from_cli,
                system_prompt: overrides.system_prompt.clone(),
                append_system_prompt: overrides.append_system_prompt.clone(),
                session_cwd_override,
            },
        },
    );

    // `settings.hideThinkingBlock`: assistant transcript entries collapse
    // their thinking blocks (upstream interactive-mode `hideThinkingBlock`).
    if let Some(configured) = &app.configured {
        if configured.settings.hide_thinking_block.unwrap_or(false) {
            app.chat
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_hide_thinking(true);
            app.chat_revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Explicit `--theme/--use-theme` override wins over settings.json
    // (App::new already applied the settings default).
    if let Some(theme_name) = &theme {
        set_theme(theme_name);
    }

    // Theme file hot-reload (upstream `initTheme(name, true)` /
    // `setTheme(name, true)`): while the active theme is a custom file, watch
    // `<agent_dir>/themes/<name>.json` and re-read it on change; the change
    // callback raises the render loop's dirty flag so the next frame
    // repaints with the new colors. The handle stays alive for the whole run
    // (dropping it stops the watcher).
    let _theme_watcher = {
        let dirty = Arc::clone(&app.ui_dirty);
        crate::theme::set_theme_change_listener(Arc::new(move || {
            dirty.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        crate::theme::start_theme_watcher(
            &crate::theme::current_theme_name(),
            &super::global_agent_dir().join("themes"),
        )
    };

    let mut entries: Vec<ChatEntry> = Vec::new();
    // Entry-index cache for the pointer-keyed custom render slots
    // (`apply_custom_render_result`): `Arc::as_ptr(payload) as u64 -> position
    // in entries`. A theme/width change re-renders every custom entry, and the
    // per-result `position()` scan made that O(K*N) over the transcript. Every
    // path that SHIFTS the list (older-page prepend) or swaps it (transcript
    // reset) clears the map; appends leave the stored indices valid.
    let mut custom_render_indices: std::collections::HashMap<u64, usize> =
        std::collections::HashMap::new();
    // Upstream `handleResumeSession` status after a cwdOverride resume
    // (`showStatus("Resumed session in current cwd")`).
    if startup_resumed_in_current_cwd {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Resumed session in current cwd".to_string(),
        });
    }

    // Startup notices (upstream `run()`, interactive-mode.ts:1146-1229).
    // The CLI's settings snapshot backs the startup consumption anchors
    // (markdown.mermaid / editorPaddingX / terminal.showTerminalProgress).
    use pir_core::config::settings::MermaidRenderingMode as StartupMermaidMode;
    crate::markdown::set_global_mermaid_mode(
        settings
            .settings
            .markdown
            .as_ref()
            .and_then(|markdown| markdown.mermaid)
            .unwrap_or(StartupMermaidMode::Streaming),
    );
    // `editorPaddingX` (upstream feeds the editor's `paddingX`; pir's baseline
    // inset is 1, so the setting is additive — default 0 keeps today's look).
    if let Some(padding) = settings.settings.editor_padding_x {
        app.editor.set_padding_x(1 + padding.clamp(0, 3) as usize);
    }
    // `outputPad` (upstream `this.outputPad = settingsManager.getOutputPad()`,
    // interactive-mode.ts:666/2075): the transcript's horizontal inset for
    // messages, tool output and command output.
    app.set_output_pad(
        settings
            .settings
            .output_pad
            .map(|pad| usize::from(pad.min(1)))
            .unwrap_or(1),
    );
    // `showHardwareCursor` (upstream `getShowHardwareCursor`: the settings
    // value, else env `PI_HARDWARE_CURSOR=1`): with it on, the terminal cursor
    // follows the editor cell after every frame (IME candidate positioning)
    // and the editor's focused reverse-video cell is dropped; with it off
    // (default) the cursor is hidden and that cell is what the user sees. An
    // explicit `false` wins over the environment variable (upstream `??`).
    let show_hardware_cursor = settings.show_hardware_cursor();
    app.core.set_show_hardware_cursor(show_hardware_cursor);
    app.editor.set_show_hardware_cursor(show_hardware_cursor);
    // `terminal.clearOnShrink` (upstream `interactive-mode.ts:634`
    // `this.ui.setClearOnShrink(this.settingsManager.getClearOnShrink())`):
    // startup read; the `/settings` row moves the same cell live below.
    // Default false matches upstream SETTINGS_DEFAULTS.terminal.clearOnShrink
    // and the env fallback `PI_CLEAR_ON_SHRINK=1` lives in the manager.
    app.core.set_clear_on_shrink(settings.clear_on_shrink());
    // `terminal.showTerminalProgress`: OSC 9;4 progress bar on run/compaction
    // start and settle (upstream `terminal.setProgress` gates). Upstream
    // re-reads `getShowTerminalProgress()` per event; the app field is that
    // live cell (the `/settings` row moves it, no restart needed).
    app.osc_progress = settings
        .settings
        .terminal
        .as_ref()
        .and_then(|terminal| terminal.show_terminal_progress)
        .unwrap_or(false);

    // Startup settings diagnostics (upstream `showWarning` for each collected
    // `AgentSessionRuntimeDiagnostic`, interactive-mode.ts:1146-1229): the CLI
    // hands the deduplicated list in instead of printing it to stderr in
    // interactive mode. They precede the crash notice, in collection order.
    super::push_settings_diagnostic_notices(&mut entries, settings_diagnostics);
    // Resource-discovery diagnostics (skill / prompt-template collisions and
    // load warnings), bounded warning notices after the settings ones.
    super::push_resource_diagnostic_notices(&mut entries, &resources.diagnostics);

    // Unnotified crash from a previous run (upstream
    // `takeUnnotifiedCrash` + `showWarning`, interactive-mode.ts:1220-1226).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    if let Some(crash) = pir_core::coding_agent::crash_log::take_unnotified_crash(
        // The same live resolution the panic hook records with
        // (`record_panic_live`), so the notice can never look in a different
        // directory than the one the crash was written to (env-audit §D12).
        &pir_core::coding_agent::crash_log::live_crash_log_path(),
        now_ms,
    ) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!(
                "pir crashed on {} ({}). Run /bug to report it; the crash details are attached automatically.",
                crash.timestamp, crash.message
            ),
        });
    }

    // Anthropic subscription auth warning (upstream
    // `maybeWarnAboutAnthropicSubscriptionAuth`, interactive-mode.ts:1228 +
    // :321-326): OAuth credentials or a subscription token (`sk-ant-oat…`)
    // bill per token rather than against plan limits.
    if let Some(configured) = &app.configured {
        let extra_usage_enabled = configured
            .settings
            .warnings
            .as_ref()
            .and_then(|warnings| warnings.anthropic_extra_usage)
            .unwrap_or(true);
        let on_anthropic = configured.model.provider == "anthropic";
        if extra_usage_enabled && on_anthropic {
            let subscription_auth = pir_core::ai::auth::FileAuthStorage::default_storage()
                .read_stored("anthropic")
                .ok()
                .flatten()
                .map(|credential| match credential {
                    pir_core::ai::auth::StoredCredential::OAuth(_) => true,
                    pir_core::ai::auth::StoredCredential::ApiKey(key) => key
                        .key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("sk-ant-oat")),
                })
                .unwrap_or(false);
            if subscription_auth {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: crate::slash::ANTHROPIC_SUBSCRIPTION_AUTH_WARNING.to_owned(),
                });
            }
        }
    }

    // Upstream positional entry messages (`pir "hello" @file.md …`): display
    // each and enqueue it to the agent in order (upstream `initialMessage` +
    // `initialMessages`).
    //
    // Same submission discipline as the editor's Enter (`submit_prompt`): the
    // display entry is pushed AND the optimistic `Working` label is armed.
    // Without the label the whole first-token window (worker boot → session
    // build → request → first delta) had NO in-flight state, so the adaptive
    // poll cadence (`event_loop_poll_timeout`) put the loop in the idle
    // regime and the run's own events — the `Working` row, the first delta —
    // could sit out an idle sleep each. The label is what makes the startup
    // prompt behave exactly like a typed one.
    for message in initial_messages {
        // Positional startup prompts are typed prompts as far as the echo
        // reconciliation is concerned: they paint the bubble here and their
        // persisted entry comes back as `entry_appended` exactly like an
        // editor submit (see `App::pending_echoes`).
        note_submitted_echo(&app.pending_echoes, message.as_str());
        entries.push(ChatEntry::User(message.clone()));
        worker.submit(message);
        if prompt_arms_working_label(
            worker.is_active(),
            worker.is_streaming() || worker.is_compacting(),
        ) {
            *app.working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("Working".to_string());
        }
    }
    let mut timing = KeyTimingState::default();
    // On-demand rendering: repaint only when something that shapes the frame
    // changed (worker events, keys, paste/resize, extension notifications,
    // or the spinner tick) instead of rebuilding it unconditionally at 60 fps.
    let mut dirty = true;
    // Per drained batch: whether every event was a live-text/thinking delta.
    // Only then is the transcript's sole change the final Streaming entry, and
    // the frame can patch that component in place instead of re-diffing the
    // whole committed prefix.
    let mut saw_stream_delta = false;
    let mut batch_has_non_delta = false;
    // The exact bytes this batch appended to the live entry (the block cache
    // applies the same delta to its own retained accumulator).
    let mut live_stream_batch: Option<LiveStreamBatch> = None;
    // Last rendered countdown second of the open timed extension dialog —
    // repaint on each `(Ns)` tick (upstream CountdownTimer requestRender).
    let mut dialog_countdown: Option<u64> = None;
    // Last rendered second of the transport-retry countdown (same discipline).
    let mut retry_countdown_second: Option<u64> = None;
    // P0.3: the materialized transcript window (huge sessions; see the module
    // note above [`TranscriptWindow`]). It only tracks the window's first
    // entry index — the window always ends at the live tail.
    let mut transcript_window = TranscriptWindow::new();
    // Band origin the last stale-Raw pass validated. The pass re-renders only
    // the materialized band (a 100k-entry session must not run the extension
    // renderer once per stale tool block above it), so a window slide — a
    // scroll, a page load, a search reveal — re-runs it over the newly
    // materialized band: a Raw rendered under the old width/palette must be
    // rebuilt when it comes back on screen.
    let mut stale_raw_band: Option<usize> = None;
    // P0-3: live streaming state — the index of the in-progress assistant
    // entry (upstream message_start → live deltas → message_end replacement).
    // The accumulated text lives in that entry itself: each delta appends in
    // place, so a long reply never re-clones its whole text per delta.
    let mut streaming_entry: Option<usize> = None;
    // The FIRST live `Streaming` segment this turn (recorded when a delta
    // actually CREATES one; reusing the live entry or pushing a later segment
    // below an interleaved tool card leaves it alone). `AssistantDone`,
    // `Idle` and `RunFailed` finalize from here instead of scanning
    // `entries[0..]`, so a settled turn costs O(turn tail), not O(100k).
    // `None` = the turn created no live segment: the settle does zero scanning.
    let mut live_turn_start: Option<usize> = None;
    // TUI-thread live bytes at the previous turn boundary (PIR-TUI-028
    // attribution: `PIR_ALLOC_TRACE` records what THIS thread retains across a
    // turn, separate from the worker's transcript). `None` until the first
    // sample; only read when the allocator tracing is enabled.
    let mut tui_live_at_turn_start: Option<i64> = None;
    // call_id → index of the live pending tool block in `entries` (upstream
    // `pendingTools`, interactive-mode.ts:509). Slots are revalidated against
    // the entry before use, so transcript resets (`/clear`) cannot desync it.
    let mut tool_entries: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    // call_id → (block index, digest) of the renderer inputs the block at
    // that index was produced from (row 14, W5-AB): a repeated `ToolUpdate`
    // with the same digest for the SAME block cannot change the rendered
    // lines, so it skips the renderer round-trip (`invoke_renderer_sync`
    // spins up to 50 ms on the mailbox and waits up to the 2 s callback
    // deadline on the TUI thread). The index keys the entry to the block it
    // was rendered into, so a reused call id's new pending card never hits
    // the settled block's digest.
    let mut tool_render_digests: ToolRenderDigests = ToolRenderDigests::new();
    // Per-call partial-render throttle (W5-AB follow-up): a partial
    // `ToolUpdate` for a call with a registered JS tool renderer replaces a
    // single parked payload instead of running the renderer bridge on this
    // thread per streamed snapshot; the loop flushes due payloads once per
    // drain batch (`flush_tool_renders`).
    let mut tool_render_throttle = ToolRenderThrottle::new(TOOL_PARTIAL_RENDER_WINDOW);
    // The render inputs (width, Ctrl+O expansion, renderer-definitions
    // generation) the last throttled partial render was taken under: a move
    // forces the next partial through immediately instead of parking it.
    let mut tool_partial_render_inputs: Option<(usize, bool, u64)> = None;
    // Paged load-more (scrolling up in a tail-window session; see
    // `WorkerCommand::LoadOlder`): the cursor the next request continues from
    // (`None` = the session is not paged, its prefix is exhausted, or the
    // cursor has not arrived yet), whether a request is in flight, whether the
    // last one failed (cleared when the user scrolls again, so a transient
    // error is recoverable without a retry loop), whether the file start was
    // reached, and whether its one-time notice was shown. The state travels as
    // one value ([`OlderPages`]) because the search walk reads and writes the
    // same flags through the shared reply path ([`apply_older_page`]).
    let mut older = OlderPages::default();
    let mut last_scroll_offset: Option<usize> = None;
    // Backward transcript search (windowed sessions; see the module note in
    // `altscreen_search` above `SearchWalk`): a found walk page was
    // materialized into the band and its band check must run right after the
    // next render (the check is only meaningful against the frame that
    // materialization painted). The scratch transcript container renders a
    // probed page exactly like the band render would — the walk's presence
    // test — so it mirrors the live container's thinking posture.
    let mut search_walk_check = false;
    let mut search_probe = ChatContainer::new();
    search_probe.set_tools_expanded(Arc::clone(&app.tools_expanded));
    // Git branch for the footer: the watcher probes once on spawn and sends
    // the initial `GitBranch` event immediately (a sync `git rev-parse` here
    // would put a subprocess spawn on the startup path); it then keeps the
    // HEAD live (upstream `FooterDataProvider` watches `.git/HEAD` and fires
    // `onBranchChange`; a detached HEAD reports `"detached"` instead of
    // None). The App carries the loop sender for background replies.
    *app.event_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(event_tx.clone());
    // Shared "worker event queued" flag: the loop's input wait polls it so a
    // delta/lifecycle event never waits out the poll timeout (see
    // `wait_for_win_batch_input`).
    // OSC 52 clipboard writes ride the frame writer queue (same drop
    // accounting and PI_TUI_WRITE_LOG as frames) instead of raw stdout writes
    // that can interleave with a queued frame.
    crate::clipboard::set_osc52_sink(app.core.terminal().clipboard_sink());
    let worker_wake = event_tx.wake_flag();
    // Ordered spill lane for non-delta worker events (a full bounded channel
    // must not block the worker while the UI is inside a must-send wait).
    let worker_event_overflow = event_tx.overflow_handle();
    spawn_git_branch_watcher(event_tx.clone(), Arc::clone(&app.git_branch_watcher_paused));
    app.refresh_footer();

    // OSC 7501 stdin: crossterm owns the stdin parser and never surfaces the
    // terminal's raw support reply (an OSC reply is parsed into garbage key
    // events), so `handle_program_status_reply` cannot be fed from this loop;
    // the support query is therefore left unsent (see core.rs) and reports
    // flow only with `PI_PROGRAM_STATUS=1`. This timer is the upstream DA1
    // equivalent: an unanswered query past the grace window settles the
    // negotiation as unsupported (upstream clears `programStatusQueryPending`
    // on the DA1 answer).
    const PROGRAM_STATUS_QUERY_GRACE: Duration = Duration::from_secs(3);
    let mut program_status_query_at: Option<Instant> = None;
    // Working-indicator frame interval: upstream `Loader`'s
    // `DEFAULT_INTERVAL_MS` (pi-tui components/loader.ts:12). The spinner tick
    // is the only repaint source while a turn makes no visible progress (e.g.
    // a provider streaming thinking), and it used to force a frame on every
    // 16 ms poll tick — repainting the whole transcript ~60x/s at 1/5 of the
    // upstream cadence.
    const WORKING_INDICATOR_INTERVAL: Duration = Duration::from_millis(80);
    // Streaming frame cadence: while a run is in flight the loop paints at
    // most one frame per 33 ms (30 fps) instead of one frame per drained
    // provider-delta batch. The 16 ms input clamp stays for typing (see
    // `frame_due_within`): a fast provider (200 tok/s) used to repaint the
    // full frame model at the 60 fps ceiling and write 75-102 KB/s, and a
    // slow one painted exactly once per token (frame gap == delta interval).
    // With this budget a burst of deltas coalesces into the next 30 fps tick;
    // the spinner keeps its own 80 ms tick and the cadence drops back to the
    // 16 ms clamp as soon as the stream settles (the final frame paints on
    // the 16 ms deadline).
    const STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(33);
    let mut spinner_tick_at = Instant::now();

    // Stdin-decoding gate (upstream `ProcessTerminal.setupStdinBuffer`):
    // escape/sequence timeouts + the native Shift+Enter synthesis, configured
    // from `PI_TUI_ESC_TIMEOUT` / the SSH default. `pending_input` holds the
    // events it releases (a reassembled sequence is several events).
    let mut input_gate = crate::stdin_buffer::StdinGate::from_env();
    let mut pending_input: VecDeque<Event> = VecDeque::new();

    let mut input_trace = InputLoopTrace::new();
    let mut printable_burst = PrintableBurst::new();
    #[cfg(windows)]
    let mut win_batch = crate::terminal::win_batch_input::BatchReader::new();
    #[cfg(windows)]
    let mut console_coalescer = ConsoleBatchCoalescer::new();
    #[cfg(windows)]
    let mut batch_events: Vec<Event> = Vec::new();
    // Startup input bridge: the OSC 11 color query runs before the event loop
    // and a tty has no peek, so bytes it had to take that were not a terminal
    // reply are parked (Unix only; Windows peeks without consuming). Replay
    // them through the same gate before the first poll — a key typed during
    // startup reaches the composer instead of dying in the hand-back queue.
    let handed_back = crate::theme::take_pending_stdin_bytes();
    if !handed_back.is_empty() {
        for event in crate::stdin_buffer::decode_startup_input_bytes(&handed_back) {
            pending_input.extend(input_gate.push(event, Instant::now()));
        }
    }
    // Raw terminal-input hooks (`ctx.ui.onTerminalInput`). Disabled until the
    // worker hands over the session's plugin host; with no handlers the gate
    // is one atomic load per input and the built-in path is unchanged.
    // `terminal_input_bypass` marks the events decoded from a handler's
    // replacement chunk so the hooks do not see (and possibly loop on) their
    // own output.
    let mut terminal_input = TerminalInputRouter::disabled();
    let mut terminal_input_bypass = 0usize;
    // A hook decision that missed the inline sync budget. The physical event
    // is held here (never fed to the built-in path) until the handler answers
    // or the router's defer backstop expires; the loop keeps rendering in the
    // meantime, and later physical inputs are queued behind it so input order
    // is unchanged. Out-of-band crossterm events (resize) sit in the same
    // queue by construction: they are delayed with it, never dropped.
    let mut deferred_terminal_input: Option<(Event, TerminalInputPending)> = None;

    // Windows batch handover: crossterm's global queue can still hold events
    // parsed before `BatchReader` took over (the trust prompt leaves
    // type-ahead there for the TUI). Deliver them through the same gate once;
    // from the first loop iteration on, `BatchReader` is the only reader, so
    // crossterm's parser never sees a fresh console record and can never
    // mispair a surrogate. The console queue is drained first so the flush
    // below has (almost) nothing to pre-read.
    #[cfg(windows)]
    if let Some(batch) = win_batch.as_mut() {
        // Events crossterm parsed before `App::new` switched the console to
        // VT input (trust-prompt type-ahead) are replayed first, in order.
        for event in take_early_crossterm_events() {
            pending_input.extend(input_gate.push(event, Instant::now()));
        }
        let mut preloop: Vec<Event> = Vec::new();
        batch.drain(&mut preloop);
        for event in preloop {
            pending_input.extend(input_gate.push(event, Instant::now()));
        }
        // In VT mode crossterm's `INPUT_RECORD` parser cannot round-trip the
        // console's VT translation (special keys arrive as literal
        // characters or vanish), so every record at this point belongs to
        // the batch reader; touching the crossterm queue would consume a
        // record with the wrong parser.
        if !batch.uses_vt_bytes() {
            let mut flushed = 0usize;
            while flushed < PENDING_INPUT_MAX_EVENTS && event::poll(Duration::ZERO)? {
                pending_input.extend(input_gate.push(event::read()?, Instant::now()));
                flushed += 1;
            }
        }
    }

    timings.time("tui.worker");
    let mut timing_first_frame = true;
    let ui_heartbeat = UiHeartbeat::new();
    super::spawn_ui_watchdog(Arc::clone(&ui_heartbeat));
    loop {
        ui_heartbeat.beat(UI_PHASE_DRAIN);
        // Clear the worker wake flag BEFORE the drain (the post-drain clear
        // was a lost-wakeup window, PIR-TUI-024): the frame work after the
        // drain (first paint, resize pass, the render scheduler pump) can
        // take tens of milliseconds, and a producer that queued during it
        // set the flag exactly once. Clearing after that work erased the
        // wake while the events stayed queued, so the loop slept out the
        // idle timeout instead of rendering them — the startup attach replay
        // (queued while the first frame paints) surfaced a full second late.
        // With the clear first: events queued before it are consumed by the
        // drain below; a producer that pushes after its last `try_recv`
        // stores the flag after the push, after this clear, so the wait
        // below returns early instead of sleeping on a non-empty queue.
        // Frame-paced delta flush: provider deltas arriving inside
        // [`DELTA_QUEUE_WINDOW`] were accumulated by the sender instead of
        // queueing (and waking) per token. This pass — the loop wakes on the
        // frame cadence while a run streams — hands the accumulated text to
        // the drain below, so the text stays one frame slot behind at most
        // while the wake rate follows the frame rate, not the provider's
        // delta rate. Non-blocking by contract (this thread is the consumer).
        // Flush BEFORE the clear: the flush's own `note_queued` release must
        // be consumed by this pass, or the semaphore permit it leaves behind
        // makes the wait below return immediately (one extra spin per flush).
        event_tx.flush_ui_deltas();
        worker_wake.clear();
        // Drain worker events.
        //
        // P0.3: the drain is BOUNDED per iteration. A resumed huge session
        // replays its whole (resident) transcript as one burst of
        // `TranscriptEntry` events; draining the burst unbounded delayed the
        // first paint until every entry had been pushed, committed and
        // rendered (measured: no frame at all within 40 s on a 100 MB
        // session). With the cap the loop renders after the first batch — the
        // remaining events stream in on later iterations, and `dirty` keeps
        // the poll at the active cadence while they are pending.
        const EVENT_DRAIN_BATCH: usize = 256;
        let mut drained_events = 0usize;
        while drained_events < EVENT_DRAIN_BATCH {
            // Channel first, then the spill lane: events only enter the lane
            // when the channel was full, and later sends keep appending to
            // the lane until it is empty, so this order is chronological.
            let event = match event_rx.try_recv() {
                Ok(event) => event,
                Err(_) => {
                    let mut overflow = worker_event_overflow
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match overflow.pop_front() {
                        Some(event) => event,
                        None => break,
                    }
                }
            };
            drained_events += 1;
            dirty = true;
            // Session-switch gate: an in-flight switch already reset the
            // transcript, but the worker cannot swap storage until the
            // outgoing run settled — its queued deltas/assistant/tool/usage/
            // queue events still arrive first. They describe the OLD session
            // (whose turn is persisted by the worker), so drop them instead of
            // letting them create a streaming entry in the new transcript.
            if app.session_switch.drops(session_switch_drops_event(&event)) {
                continue;
            }
            if matches!(
                &event,
                WorkerEvent::StreamDelta { .. } | WorkerEvent::ThinkingDelta { .. }
            ) {
                saw_stream_delta = true;
            } else {
                batch_has_non_delta = true;
            }
            // Entry-list length changes (append/remove) are one exact delta.
            // In-place mutations publish their index in the matching arm; a
            // footer-only event no longer bumps the transcript epoch (the old
            // blanket bump made every such event re-scan the band).
            let entries_len_before_event = entries.len();
            match event {
                WorkerEvent::TranscriptEntry(entry) => {
                    // Replay of the attached session's stored history
                    // (upstream `renderInitialMessages` renders it once at
                    // bind, interactive-mode.ts:4208). Pushed verbatim: no
                    // markdown transform and no usage accumulation for
                    // replayed turns.
                    entries.push(entry);
                }
                WorkerEvent::OlderCursor(cursor) => {
                    // Paged load-more availability, sent once after every
                    // attach/replay (startup, `/resume`, `/import`): `Some`
                    // (only for a tail-window session with a skipped prefix)
                    // turns scrolling to the materialized top into an on-disk
                    // page read; `None` keeps the old behavior exactly
                    // (nothing to load, no notice). The whole load-more state
                    // resets here — it is per attached session.
                    older = OlderPages {
                        cursor,
                        ..OlderPages::default()
                    };
                    // A search box left open across the attach (the cursor can
                    // arrive before the first query) re-arms its backward walk
                    // from the new cursor: a walk stopped against the previous
                    // cursor must not leave the query permanently "searched".
                    let mut alt = app
                        .alt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if alt.search.active {
                        let query = alt.search.query.clone();
                        if !altscreen_search::normalize_query(&query).is_empty() {
                            alt.search.walk.start(&query);
                        }
                    }
                }
                WorkerEvent::OlderTranscript {
                    entries: chunk,
                    cursor,
                    failed,
                } => {
                    // The live backward search walk's page, when it owns this
                    // reply, is materialized for the band check: the shared
                    // path (`apply_older_page`) is the loop's other half.
                    let mut alt = app
                        .alt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let entries_len_before_page = entries.len();
                    let effect = apply_older_page(
                        &mut older,
                        OlderPageReply {
                            chunk,
                            cursor,
                            failed,
                        },
                        OlderPageTranscript {
                            entries: &mut entries,
                            window: &mut transcript_window,
                            streaming_entry: &mut streaming_entry,
                            tool_entries: &mut tool_entries,
                        },
                        OlderPageSearch {
                            search: &mut alt.search,
                            probe: &mut search_probe,
                            probe_width: app.core.columns().max(1),
                            hide_thinking: app.hide_thinking,
                        },
                    );
                    // The page was PREPENDED (`prepend_older_entries` already
                    // shifted `streaming_entry`/`tool_entries`): the turn's
                    // finalize floor must move by the same inserted count or a
                    // later settle would scan from an index above the live
                    // segment and miss it. A discarded/failed reply inserts
                    // nothing, so the delta is zero.
                    let inserted = entries.len().saturating_sub(entries_len_before_page);
                    if inserted > 0 {
                        // The prepend shifted every stored entry index: the
                        // custom render index cache must not answer with the
                        // pre-shift positions, and the per-entry block cache
                        // must move its ABSOLUTE indices too. Otherwise the
                        // next slice install matches no retired slot and
                        // rebuilds one container per materialized block (up to
                        // the whole band) for a page that only ADDS entries
                        // above it.
                        custom_render_indices.clear();
                        app.chat_blocks
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .shift_indices(inserted);
                    }
                    if let Some(start) = live_turn_start.as_mut() {
                        *start += inserted;
                    }
                    drop(alt);
                    if effect == OlderPageEffect::Materialized {
                        search_walk_check = true;
                    }
                }
                WorkerEvent::StreamDelta { text } => {
                    // A live entry is one that still exists AND is still the
                    // streaming entry (`/clear` mid-stream invalidates it)
                    // AND is still the LAST entry: an interleaved tool call
                    // (text → tool → text in one assistant message) appends
                    // its card after the streaming entry, and continuing text
                    // must render BELOW the card, not jump above it.
                    let index = match live_streaming_index(&streaming_entry, &entries) {
                        Some(index) => {
                            // Append into the live entry IN PLACE instead of
                            // rebuilding it: the replacement cloned the entire
                            // accumulated text on every delta (O(n²) over a long
                            // reply). The entry is the single accumulator; the
                            // text it holds after each delta is byte-identical to
                            // the previous clone-and-replace result.
                            if let ChatEntry::Streaming {
                                text: entry_text, ..
                            } = &mut entries[index]
                            {
                                entry_text.push_str(&text);
                            }
                            index
                        }
                        None => {
                            // A fresh stream replaces any stale live entry; the
                            // assigned index is consumed on the next delta. The
                            // delta's own allocation becomes the entry text (no
                            // copy of a pre-existing payload). The first fresh
                            // segment of the turn is where finalization starts
                            // scanning; a later segment (below an interleaved
                            // tool card) keeps that floor.
                            let index = entries.len();
                            entries.push(ChatEntry::Streaming {
                                live: true,
                                thinking: String::new(),
                                text: text.clone(),
                            });
                            streaming_entry = Some(index);
                            live_turn_start.get_or_insert(index);
                            index
                        }
                    };
                    // Publish the in-place append immediately. The fast path
                    // below may take it in place, but a mixed batch (or a
                    // refused patch: text first, thinking later) runs the
                    // full sync, and without this delta/epoch move the
                    // install key would still answer from its old render
                    // memo and the appended text would never be installed.
                    app.note_entry_changed(index);
                    let batch = live_stream_batch.get_or_insert_with(|| LiveStreamBatch {
                        index,
                        ..LiveStreamBatch::default()
                    });
                    if batch.index != index {
                        *batch = LiveStreamBatch {
                            index,
                            ..LiveStreamBatch::default()
                        };
                    }
                    batch.text.push_str(&text);
                }
                WorkerEvent::ThinkingDelta { text } => {
                    // Live thinking streaming (upstream renders the thinking
                    // block of the live assistant component as its deltas
                    // arrive). Same liveness rules as the text accumulator: a
                    // thinking-only reply grows this entry and therefore
                    // repaints, where the TUI previously dropped thinking
                    // deltas entirely and stayed blank until message_done.
                    let index = match live_streaming_index(&streaming_entry, &entries) {
                        Some(index) => {
                            if let ChatEntry::Streaming { thinking, .. } = &mut entries[index] {
                                thinking.push_str(&text);
                            }
                            index
                        }
                        None => {
                            let index = entries.len();
                            entries.push(ChatEntry::Streaming {
                                live: true,
                                thinking: text.clone(),
                                text: String::new(),
                            });
                            streaming_entry = Some(index);
                            live_turn_start.get_or_insert(index);
                            index
                        }
                    };
                    app.note_entry_changed(index);
                    let batch = live_stream_batch.get_or_insert_with(|| LiveStreamBatch {
                        index,
                        ..LiveStreamBatch::default()
                    });
                    if batch.index != index {
                        *batch = LiveStreamBatch {
                            index,
                            ..LiveStreamBatch::default()
                        };
                    }
                    batch.thinking.push_str(&text);
                }
                WorkerEvent::AssistantDone(message) => {
                    // The live streaming entry becomes the final
                    // markdown-transformed message IN PLACE (upstream updates
                    // the same streaming component at message_end,
                    // interactive-mode.ts:3562-3598), so tool blocks that
                    // appeared while the message streamed stay below it.
                    // Latest cache-hit rate (upstream footer.ts:130-133) and
                    // the routed-model display (footer.ts:240-245 — a virtual
                    // model routes each request; record where THIS response
                    // went when it differs from the selection).
                    let prompt_tokens =
                        message.usage.input + message.usage.cache_read + message.usage.cache_write;
                    app.cache_hit_rate = if prompt_tokens > 0 {
                        Some((message.usage.cache_read as f64 / prompt_tokens as f64) * 100.0)
                    } else {
                        None
                    };
                    let routed_differs = app.configured.as_ref().is_some_and(|configured| {
                        message.provider != configured.model.provider
                            || message.model != configured.model.id
                    });
                    app.last_routed = if routed_differs {
                        Some((message.model.clone(), None))
                    } else {
                        None
                    };
                    // Live context percentage (upstream footer `getContextUsage`
                    // at message_end): the assistant usage is the authoritative
                    // snapshot of the request that just ran, so the footer moves
                    // during a multi-turn run instead of only at run end.
                    if let Some(configured) = &app.configured {
                        let window = configured.model.context_window;
                        let tokens = pir_core::compaction::calculate_context_tokens(&message.usage);
                        if window > 0 && tokens > 0 {
                            app.context_percent = Some(tokens as f64 / window as f64 * 100.0);
                        }
                    }
                    app.usage_totals.add(&message.usage);
                    // OSC 7501: the latest assistant response decides the run
                    // outcome (upstream message_end with role=assistant; a
                    // retried error is replaced by its successful retry).
                    app.core.program_status_reporter().assistant_message_end(
                        message.stop_reason == pir_core::ai::types::StopReason::Error,
                        message.error_message.as_deref(),
                    );
                    ui_heartbeat.beat(UI_PHASE_EXTENSION_RENDER);
                    // The worker sends the turn's shared message. A registered
                    // markdown transformer rewrites the text blocks in place,
                    // so only then does the UI take a private copy; otherwise
                    // the live entry keeps the same `Arc` and the turn pays no
                    // deep clone of text/tool-call arguments.
                    let message = if assistant_markdown_transform_needed(&app) {
                        let mut owned = (*message).clone();
                        transform_assistant_markdown(&app, &mut owned, &mut entries);
                        Arc::new(owned)
                    } else {
                        message
                    };
                    // Every live Streaming segment of THIS turn is finalized
                    // exactly once: the first (the slot the message started
                    // streaming at) becomes the authoritative message, and the
                    // later provisional segments (interleaved tool calls split
                    // the streamed text into several entries) are dropped —
                    // their text is part of the same message, so keeping them
                    // rendered the content twice. No `live == true` entry
                    // survives the turn.
                    streaming_entry = None;
                    // Only this turn's tail is scanned: `live_turn_start` is the
                    // first live segment this turn created (see the delta arms).
                    let outcome = finalize_streaming_segments_tracked_arc_from(
                        &mut entries,
                        Some(message),
                        live_turn_start,
                    );
                    // The turn settled: the next delta belongs to the next turn.
                    live_turn_start = None;
                    if let Some((start, end)) = outcome.changed {
                        // Live segments were replaced/removed at arbitrary
                        // indices; mark the affected tail only (the live
                        // segment is normally at the end, so this is O(tail),
                        // not the 100k-entry full-range delta).
                        app.note_entry_range(start, end);
                    }
                    // Usage/model/routed markers moved: both footer faces.
                    app.refresh_footer_caches();
                }
                WorkerEvent::Usage {
                    context_percent,
                    context_window,
                } => {
                    // `None` is meaningful: after a compaction the session has
                    // no projected post-compaction assistant usage yet, and
                    // upstream reports tokens/percent as unknown until the
                    // next response. Keeping the stale percentage here made
                    // the footer show the PRE-compaction size indefinitely.
                    app.context_percent = context_percent;
                    if context_window > 0 {
                        if let Some(configured) = &mut app.configured {
                            configured.model.context_window = context_window;
                        }
                    }
                    app.refresh_footer_caches();
                }
                WorkerEvent::ToolCallArgs {
                    call_id,
                    tool_name,
                    args,
                } => {
                    // Live args while the call streams (upstream
                    // `message_update` → `ToolExecutionComponent.updateArgs`).
                    if let Some(index) = upsert_pending_tool_entry(
                        &mut entries,
                        &mut tool_entries,
                        &call_id,
                        &tool_name,
                        Some(args),
                    ) {
                        app.note_entry_changed(index);
                    }
                }
                WorkerEvent::ToolExecutionStarted { call_id, tool_name } => {
                    // `tool_execution_start`: the block exists even when the
                    // stream never announced the call (upstream creates the
                    // component here from `event.args`; pir's event carries no
                    // args, so the streamed args — when seen — are reused).
                    let _ = upsert_pending_tool_entry(
                        &mut entries,
                        &mut tool_entries,
                        &call_id,
                        &tool_name,
                        None,
                    );
                    // Edit live preview (upstream `renderCall` scheduling
                    // `computeEditsDiff` once args are complete): computed
                    // off-thread from the block's current args, delivered as
                    // `ToolPreviewReady`.
                    if tool_name == "edit" {
                        if let Some(index) = locate_tool_entry(&entries, &tool_entries, &call_id) {
                            if let Some(ChatEntry::ToolExecution { args, .. }) = entries.get(index)
                            {
                                if let Some(input) =
                                    crate::messages::edit_preview_input(args.as_ref())
                                {
                                    spawn_edit_preview(event_tx.clone(), call_id.clone(), input);
                                }
                            }
                        }
                    }
                }
                WorkerEvent::ToolExecutionFinished {
                    call_id,
                    tool_name,
                    is_error,
                    blocked,
                    duration_ms,
                } => {
                    // `tool_execution_end`: flip the block's background and
                    // record the duration (upstream `updateResult`; the output
                    // text follows with the run's final tool results).
                    //
                    // Retire the call's partial-render slot FIRST: the finish
                    // and the final `ToolUpdate` can land in different drain
                    // batches, and a parked partial flushed after this branch
                    // would re-install the Raw block's pending phase over the
                    // settled one. The final update still renders immediately
                    // (its `submit` sees no slot), and a background call's
                    // completion re-sends finish + final anyway.
                    tool_render_throttle.remove(&call_id);
                    match locate_tool_entry(&entries, &tool_entries, &call_id) {
                        Some(index) => {
                            // A renderer-produced `Raw` block already carries
                            // the final rendered lines from its last
                            // `ToolUpdate`; keep it and only refresh the cache.
                            if let Some(ChatEntry::ToolExecution {
                                is_error: entry_error,
                                blocked: entry_blocked,
                                duration_ms: entry_duration,
                                pending,
                                ..
                            }) = entries.get_mut(index)
                            {
                                *entry_error = is_error;
                                *entry_blocked = blocked;
                                *entry_duration = duration_ms.or(*entry_duration);
                                *pending = false;
                            } else if let Some(ChatEntry::Raw {
                                render: Some(crate::app::RawRender::Tool(tool)),
                                ..
                            }) = entries.get_mut(index)
                            {
                                // The `renderShell: "default"` block's painted
                                // background reads this phase in place (the
                                // cached lines never change at execution end).
                                tool.pending = false;
                                tool.is_error = is_error;
                                tool.blocked = blocked;
                            }
                            tool_entries.insert(call_id, index);
                            // The flip/duration above is an IN-PLACE render
                            // change (payload pointers and lengths do not
                            // move). Publish the content epoch and the exact
                            // entry delta so the frame cache and the window's
                            // installed-slice key re-read THIS entry instead
                            // of serving the old pending paint (or scanning
                            // the whole band).
                            app.note_entry_changed(index);
                            app.chat_revision.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {
                            entries.push(ChatEntry::ToolExecution {
                                call_id: Some(call_id.clone()),
                                tool_name,
                                args: Arc::new(serde_json::Value::Null),
                                output: Arc::from(""),
                                is_error,
                                blocked,
                                duration_ms,
                                pending: false,
                                details: None,
                                started_at: None,
                                preview: None,
                                images: Arc::new(Vec::new()),
                            });
                            tool_entries.insert(call_id, entries.len() - 1);
                        }
                    }
                }
                WorkerEvent::ToolUpdate {
                    call_id,
                    request_id,
                    tool_name,
                    args,
                    output,
                    is_error,
                    blocked,
                    details,
                    images,
                    partial,
                } => {
                    if tool_name == "bash" && call_id.is_none() {
                        // Stale user-bash update: the switch reset the active
                        // request (or a newer command owns the block). Dropping
                        // it keeps Esc state and the block of the command that
                        // is actually running. A live PARTIAL keeps the request
                        // armed — only the completion (`partial: false`)
                        // settles it, so the in-flight command stays
                        // cancellable (Esc) while its output streams.
                        if let Some(request_id) = request_id {
                            if app.active_bash_request != Some(request_id) {
                                continue;
                            }
                            if !partial {
                                app.active_bash_request = None;
                            }
                        }
                        if !partial {
                            // `!` bash finished: Esc no longer needs to abort it.
                            app.bash_running.store(false, Ordering::SeqCst);
                        }
                    }
                    if call_id.is_none() && tool_name == "bash" {
                        // `!`/`!!` bash: a dedicated block (upstream
                        // `BashExecutionComponent`, interactive-mode.ts:7037-7080)
                        // — never routed through extension tool renderers.
                        // Replace the pending block created by `handle_bash`.
                        // `handle_bash` pushes it as the last entry and only
                        // this command's updates touch it (a second `!` is
                        // refused while it runs), so searching from the tail
                        // finds it after one step instead of scanning a
                        // 100k-entry transcript for every streamed chunk.
                        let pending_index = entries.iter().rposition(|entry| {
                            matches!(
                                entry,
                                ChatEntry::ToolExecution { call_id: None, tool_name: name, pending: true, .. }
                                    if name == "bash"
                            )
                        });
                        if partial {
                            // Live output snapshot while the command runs
                            // (upstream `BashExecutionComponent.appendOutput`,
                            // the `onChunk` pi wires in `handleBashCommand`):
                            // the pending block takes the snapshot IN PLACE and
                            // stays pending — the `Running…` row and the
                            // Esc-abort state survive, and the transcript diff
                            // patches the retained component through
                            // `ToolExecutionComponent::set_output` (the same
                            // pending-safe seam the model-issued live shell card
                            // uses; p2, W11-C F5), so its memo caches survive.
                            // Only the output Arc moves: the tool-name/args/
                            // start-time allocations stay put, which is exactly
                            // what the patch gate matches on (a freshly built
                            // entry would rebuild the block per snapshot).
                            if let Some(index) = pending_index {
                                if let ChatEntry::ToolExecution {
                                    output: block_output,
                                    ..
                                } = &mut entries[index]
                                {
                                    *block_output = Arc::from(output);
                                    app.note_entry_changed(index);
                                }
                            }
                        } else {
                            let entry = ChatEntry::ToolExecution {
                                call_id: None,
                                tool_name,
                                args: Arc::new(args),
                                output: Arc::from(output),
                                is_error,
                                blocked: false,
                                duration_ms: None,
                                pending: false,
                                details: None,
                                started_at: None,
                                preview: None,
                                images: Arc::new(Vec::new()),
                            };
                            match pending_index {
                                Some(index) => {
                                    entries[index] = entry;
                                    app.note_entry_changed(index);
                                }
                                None => entries.push(entry),
                            }
                        }
                    } else {
                        // Extension tool renderers: the JS bridge deep-copies
                        // the args/output and runs `invoke_renderer_sync` — a
                        // 50 ms mailbox try_send spin plus up to the 2 s
                        // callback deadline — synchronously on this thread, so
                        // a stream of partial snapshots must not each pay it.
                        let js_renderer = app.renderer.is_some() && {
                            let defs = app
                                .renderer_defs
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            renderer_registered(&defs, RendererKind::Tool, &tool_name)
                        };
                        let throttle_id = if js_renderer && partial {
                            call_id.clone()
                        } else {
                            None
                        };
                        if let Some(id) = throttle_id {
                            // PARTIAL stream snapshot: coalesce to one
                            // renderer run per [`TOOL_PARTIAL_RENDER_WINDOW`]
                            // per call. The first snapshot, an error/blocked
                            // phase and a move of the render inputs render
                            // immediately (`force`); everything else only
                            // replaces the parked payload and is installed by
                            // `flush_tool_renders` at the batch end.
                            let render_inputs = (
                                app.core.columns(),
                                app.tools_expanded.load(Ordering::SeqCst),
                                app.renderer_defs_generation,
                            );
                            // The run-settle replay (`AgentEnd` ->
                            // `ToolUpdate`) does not carry the gate's `blocked`
                            // flag (the stored `ToolResultMessage` has no such
                            // field), so keep the phase the live
                            // `tool_execution_end` already marked on this
                            // call's block.
                            let prior_blocked = call_id
                                .as_deref()
                                .and_then(|id| {
                                    locate_tool_entry(&entries, &tool_entries, id)
                                        .and_then(|index| entries.get(index))
                                })
                                .is_some_and(|entry| match entry {
                                    ChatEntry::ToolExecution { blocked, .. } => *blocked,
                                    ChatEntry::Raw {
                                        render: Some(crate::app::RawRender::Tool(tool)),
                                        ..
                                    } => tool.blocked,
                                    _ => false,
                                });
                            let blocked = blocked || prior_blocked;
                            let force = is_error
                                || blocked
                                || tool_partial_render_inputs != Some(render_inputs);
                            let payload = ToolRenderPayload {
                                call_id: Some(id.clone()),
                                tool_name,
                                args: Arc::new(args),
                                output: Arc::from(output),
                                is_error,
                                blocked,
                                details: details.map(Arc::new),
                                images: Arc::new(images),
                                pending: true,
                            };
                            let now = Instant::now();
                            if let Some(payload) =
                                tool_render_throttle.submit(&id, payload, now, force)
                            {
                                tool_partial_render_inputs = Some(render_inputs);
                                ui_heartbeat.beat(UI_PHASE_EXTENSION_RENDER);
                                install_tool_render(
                                    &mut app,
                                    &mut entries,
                                    &mut tool_entries,
                                    &mut tool_render_digests,
                                    payload,
                                );
                                // The window measures render-to-render: open
                                // the next one from this render's completion,
                                // not from its submit.
                                tool_render_throttle.note_rendered(&id, Instant::now());
                            }
                        } else {
                            // Immediate path: a final update, a call without a
                            // call id, or no registered renderer — exactly the
                            // pre-throttle behavior (the digest gate inside
                            // `install_tool_render` keeps a repeated update
                            // from re-running the renderer). It supersedes any
                            // parked snapshot for this call: the final update
                            // must never be overwritten by a stale partial,
                            // and a partial rendered here (the renderer went
                            // away mid-call) is newer than the parked one.
                            if let Some(id) = call_id.as_deref() {
                                tool_render_throttle.remove(id);
                            }
                            ui_heartbeat.beat(UI_PHASE_EXTENSION_RENDER);
                            let prior_blocked = call_id
                                .as_deref()
                                .and_then(|id| {
                                    locate_tool_entry(&entries, &tool_entries, id)
                                        .and_then(|index| entries.get(index))
                                })
                                .is_some_and(|entry| match entry {
                                    ChatEntry::ToolExecution { blocked, .. } => *blocked,
                                    ChatEntry::Raw {
                                        render: Some(crate::app::RawRender::Tool(tool)),
                                        ..
                                    } => tool.blocked,
                                    _ => false,
                                });
                            let blocked = blocked || prior_blocked;
                            install_tool_render(
                                &mut app,
                                &mut entries,
                                &mut tool_entries,
                                &mut tool_render_digests,
                                ToolRenderPayload {
                                    call_id,
                                    tool_name,
                                    args: Arc::new(args),
                                    output: Arc::from(output),
                                    is_error,
                                    blocked,
                                    details: details.map(Arc::new),
                                    images: Arc::new(images),
                                    pending: partial,
                                },
                            );
                        }
                    }
                }
                WorkerEvent::ToolPreviewReady {
                    call_id,
                    args_key,
                    result,
                } => {
                    // Apply only while the block still waits with the same
                    // args (upstream `previewArgsKey` guard): a stale preview
                    // must never overwrite a resolved result.
                    let index = locate_tool_entry(&entries, &tool_entries, &call_id);
                    if let Some(index) = index {
                        if let Some(ChatEntry::ToolExecution {
                            args,
                            preview,
                            pending,
                            ..
                        }) = entries.get_mut(index)
                        {
                            let current_key = crate::messages::edit_preview_input(args.as_ref())
                                .map(|input| input.args_key);
                            if current_key.as_deref() == Some(args_key.as_str()) && *pending {
                                let (diff, first_changed_line, error) = match result {
                                    Ok((diff, first_changed_line)) => {
                                        (Some(diff), first_changed_line, None)
                                    }
                                    Err(error) => (None, None, Some(error)),
                                };
                                *preview = Some(crate::app::ToolPreview {
                                    args_key,
                                    diff,
                                    first_changed_line,
                                    error,
                                });
                                app.note_entry_changed(index);
                                dirty = true;
                            }
                        }
                    }
                }
                WorkerEvent::FactoryRenderReady {
                    slot,
                    token,
                    inputs,
                    outcome,
                } => {
                    // Off-thread factory result: install in place only if the
                    // slot's identity + request token still match (a newer
                    // request or a re-registration wins).
                    if apply_factory_render_result(&app, slot, token, inputs, outcome) {
                        dirty = true;
                    }
                }
                WorkerEvent::CustomRenderReady {
                    entry_key,
                    token,
                    inputs,
                    outcome,
                } => {
                    if apply_custom_render_result(
                        &app.custom_renders,
                        &mut entries,
                        &mut custom_render_indices,
                        CustomRenderResult {
                            entry_key,
                            token,
                            inputs,
                            outcome,
                        },
                        &mut app.entry_delta,
                        &app.transcript_epoch,
                    ) {
                        dirty = true;
                    }
                }
                WorkerEvent::BackgroundCalls(count) => {
                    // The `bg: N` status marker's source (`TOOL-BACKGROUND-SCOPE.md`
                    // §4): the session registry's in-flight count, reported by
                    // the worker after every tool lifecycle edge.
                    app.background_running.store(count, Ordering::Relaxed);
                }
                WorkerEvent::BackgroundFinished {
                    tool_name,
                    is_error,
                    duration_ms,
                } => {
                    entries.push(ChatEntry::Notice {
                        kind: if is_error {
                            crate::app::NoticeKind::Warning
                        } else {
                            crate::app::NoticeKind::Status
                        },
                        text: background_finished_text(&tool_name, is_error, duration_ms),
                    });
                    dirty = true;
                }
                WorkerEvent::ToolCallsAborted { message } => {
                    // Error/aborted turn end: every still-pending tool block
                    // receives the error text as its result (upstream
                    // message_end, interactive-mode.ts:3575-3585).
                    let message: Arc<str> = Arc::from(message);
                    let mut changed: Option<(usize, usize)> = None;
                    for (index, entry) in entries.iter_mut().enumerate() {
                        if let ChatEntry::ToolExecution {
                            output,
                            is_error,
                            pending,
                            ..
                        } = entry
                        {
                            if *pending {
                                *output = Arc::clone(&message);
                                *is_error = true;
                                *pending = false;
                                changed = Some(match changed {
                                    Some((start, _)) => (start, index + 1),
                                    None => (index, index + 1),
                                });
                            }
                        }
                    }
                    // The abort rewrote the pending blocks' visible output
                    // outside the renderer path: drop the digest cache so a
                    // later identical update re-renders (and re-applies its
                    // result) exactly like the pre-cache shape, and publish
                    // only the entries this abort actually changed (a 100k
                    // transcript must not re-read every entry per turn end).
                    tool_render_digests.clear();
                    // The aborted turn's parked partial renders belong to
                    // blocks this abort just rewrote: drop them so no stale
                    // snapshot is installed after the error text.
                    tool_render_throttle.clear();
                    if let Some((start, end)) = changed {
                        app.note_entry_range(start, end);
                        app.chat_revision.fetch_add(1, Ordering::Relaxed);
                    }
                }
                WorkerEvent::ClipboardText { target, text } => {
                    // The pending slot is retired by the reader thread's exit
                    // hook (`spawn_read_text_with_exit`), not here: the hook
                    // also covers a panicking reader and a failed send, where
                    // this arm never runs. Retiring it here as well would
                    // double-decrement.
                    match (target, text) {
                        (ClipboardPasteTarget::AltScreen, Some(text)) => {
                            // ONE bracketed paste for the focused component —
                            // the same event the gate's `ESC[200~…ESC[201~`
                            // decoder emits. `dirty` is already set by the
                            // drain; a held event still repaints this frame,
                            // exactly like the synchronous mouse arm.
                            if text.len() > PENDING_INPUT_MAX_EVENT_BYTES {
                                // Over-cap consume with a diagnostic: the paste
                                // is refused whole (never partially applied) so
                                // the queued input order is untouched.
                                pir_core::ext_diag!(
                                    "[tui] clipboard paste dropped: {} bytes exceeds the {} byte cap",
                                    text.len(),
                                    PENDING_INPUT_MAX_EVENT_BYTES
                                );
                                // The event is consumed (never fall through to
                                // the next arm): the drain arm has more work
                                // after the match, so `continue` is wrong.
                            } else {
                                let pasted = input_gate.push(Event::Paste(text), Instant::now());
                                if !pasted.is_empty() {
                                    pending_input.extend(pasted);
                                    bound_pending_input(&mut pending_input);
                                }
                            }
                        }
                        // Same degradation as before: a right-click paste
                        // with no clipboard text is a no-op.
                        (ClipboardPasteTarget::AltScreen, None) => {}
                    }
                }
                WorkerEvent::Reloaded(outcome) => {
                    // The off-thread half of `/reload` finished: apply
                    // keybindings/themes/resources, hot-swap the session's
                    // resource set and hand the unified cross-face plugin
                    // reload to the worker.
                    apply_reload_outcome(&mut app, &mut entries, &worker, outcome);
                }
                WorkerEvent::ExtensionsReloaded => {
                    // The extension runtime's command registry may have
                    // changed: refresh the popup candidates in place
                    // (upstream rebuilds the provider with the current
                    // `extensionRunner.getRegisteredCommands()`).
                    update_autocomplete(&app);
                    app.request_ui_refresh();
                }
                WorkerEvent::ClipboardPaste { result } => {
                    // The pending slot is retired by the reader thread's exit
                    // hook (`spawn_read_paste_with_exit`), not here (same
                    // contract as `ClipboardText`).
                    match result {
                        Ok(Some(crate::clipboard::ClipboardPaste::FilePaths(paths))) => {
                            // Bash mode joins with spaces + POSIX quoting;
                            // normal mode joins with newlines. Cursor spacing
                            // is applied around the raw insert (upstream
                            // `handleClipboardPaste`).
                            if editor_is_bash_mode(&app) {
                                let paths = crate::clipboard::format_paths_for_insert(&paths, true);
                                insert_clipboard_path(&app, &paths, true);
                            } else {
                                // A copied image FILE (Explorer / Finder /
                                // uri-list) arrives here, not through the
                                // bitmap reader. Insert each image as a chip so
                                // it becomes an attachment, and keep the text
                                // insertion for everything else: a bare path
                                // has no `@`, so the model would read it as
                                // literal text.
                                for path in &paths {
                                    if crate::attachment_display::has_image_extension(path) {
                                        insert_image_chip(&app, path);
                                    } else {
                                        let text = crate::clipboard::format_paths_for_insert(
                                            std::slice::from_ref(path),
                                            false,
                                        );
                                        insert_clipboard_path(&app, &text, true);
                                    }
                                }
                            }
                        }
                        Ok(Some(crate::clipboard::ClipboardPaste::ImagePath(path))) => {
                            if editor_is_bash_mode(&app) {
                                // A `!` shell command is not a model prompt:
                                // `@` references are never expanded there, so
                                // keep the raw path the shell can use.
                                insert_clipboard_path(&app, &path, true);
                            } else {
                                // A `[image #N]` chip: the editor keeps the
                                // path in its registry and expands it to the
                                // `@"…"` reference on submit, so the composer
                                // shows a label instead of a temp-file path.
                                insert_image_chip(&app, &path);
                            }
                        }
                        Ok(Some(crate::clipboard::ClipboardPaste::Text(text))) => {
                            // Existing text semantics: the paste pipeline folds
                            // long text and adds its own leading space. An
                            // over-cap payload is refused whole.
                            if text.len() > PENDING_INPUT_MAX_EVENT_BYTES {
                                pir_core::ext_diag!(
                                    "[tui] clipboard paste dropped: {} bytes exceeds the {} byte cap",
                                    text.len(),
                                    PENDING_INPUT_MAX_EVENT_BYTES
                                );
                                entries.push(ChatEntry::Notice {
                                    kind: crate::app::NoticeKind::Warning,
                                    text: "Clipboard text too large to paste".to_string(),
                                });
                            } else {
                                app.editor.paste_text_discard(&text);
                                app.note_editor_change();
                                update_autocomplete(&app);
                            }
                        }
                        // No clipboard content (or no supported image): silent,
                        // exactly like upstream.
                        Ok(None) => {}
                        Err(message) => entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Error,
                            text: format!("Failed to paste from clipboard: {message}"),
                        }),
                    }
                }
                WorkerEvent::ImagePreview { path, result } => match result {
                    Ok(lines) => entries.push(ChatEntry::Raw {
                        call_id: None,
                        lines,
                        render: None,
                    }),
                    Err(error) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Error,
                        text: format!("/image {}: {error}", path.display()),
                    }),
                },
                WorkerEvent::Status(text) => {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text,
                    });
                    // Status notices include the AUTH-storage outcomes
                    // (`spawn_auth_storage_write`: API key saved / credential
                    // removed). The footer's `(sub)` marker and the factory
                    // footer's provider snapshot are derived from the auth
                    // file, so an auth transition must invalidate both caches
                    // here or they keep the pre-transition state.
                    app.refresh_footer_caches();
                }
                WorkerEvent::Error(text) => {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Error,
                        text,
                    });
                    // F2: a worker-level error arrives with no run in flight
                    // (`submit_prompt` armed the optimistic `Working` label
                    // and no run will ever end it) — stop the spinner here.
                    // An error raised INSIDE a run keeps it: that run's own
                    // `Idle` ends the state when the turn really settles.
                    if worker_error_ends_run_state(worker.is_streaming()) {
                        end_run_state(&app);
                    }
                }
                WorkerEvent::Working(message) => {
                    // An empty message is the reset-to-DEFAULT-label signal
                    // (session_fns.rs:153-160), not a hide.
                    let message = message.map(|message| {
                        if message.is_empty() {
                            "Working".to_string()
                        } else {
                            message
                        }
                    });
                    if message.is_none() {
                        // The run (or the summarization) settled: a stale
                        // retry countdown must not survive it (the retry wait
                        // dies with the request signal that was just
                        // aborted).
                        *app.retry_countdown
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    }
                    *app.working_message
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = message;
                }
                WorkerEvent::WorkingVisible(visible) => {
                    *app.working_visible
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = visible;
                }
                WorkerEvent::Idle => {
                    // The turn ended (or a worker-level failure reported by
                    // [`emit_worker_level_failure`]): drop the run state and
                    // settle any live streaming segment a failed/aborted turn
                    // left behind (`message_done` never arrived). Settling only
                    // clears `live`, so the streamed text stays on screen while
                    // no in-place update handle outlives the turn.
                    end_run_state(&app);
                    if crate::alloc_trace::enabled() {
                        let live = crate::alloc_trace::thread_live_bytes();
                        if let Some(before) = tui_live_at_turn_start.replace(live) {
                            crate::alloc_trace::write_turn_sample("turn", before, live);
                        }
                    }
                    // Bounded scan: `None` means this turn created no live
                    // segment, so Idle does zero work on a 100k transcript.
                    let outcome = finalize_streaming_segments_tracked_arc_from(
                        &mut entries,
                        None,
                        live_turn_start,
                    );
                    // The turn is over whether or not a segment was settled.
                    live_turn_start = None;
                    if outcome.finalized > 0 {
                        streaming_entry = None;
                        if let Some((start, end)) = outcome.changed {
                            app.note_entry_range(start, end);
                        }
                        dirty = true;
                    }
                }
                WorkerEvent::TreeEntries { entries: tree } => {
                    // Async reply guard: the `/tree` listing is answered long
                    // after the request; by then the user may have opened
                    // ANOTHER selector (e.g. the Ctrl+L model picker).
                    // Applying the stale reply would leave a hidden tree
                    // overlay whose Enter navigates the session while the
                    // screen shows the other overlay. Discard + notify once.
                    let blocked = {
                        let overlay = app
                            .overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        overlay.any_open() && overlay.tree.is_none()
                    };
                    if blocked {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: "Session tree list discarded: another selector is open — close it and run /tree again".to_string(),
                        });
                        // Do not let the discarded re-open's selection leak
                        // into a later /tree listing.
                        *app.tree_initial_selection
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    } else if tree.is_empty() {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: "Session tree is empty".to_string(),
                        });
                    } else {
                        // Initial filter = the `treeFilterMode` setting
                        // (upstream `initialFilterMode`).
                        let filter_mode = app
                            .configured
                            .as_ref()
                            .and_then(|configured| configured.settings.tree_filter_mode)
                            .map(TreeFilterMode::from_settings)
                            .unwrap_or(TreeFilterMode::Default);
                        let selector = TreeSelector::new(&tree, filter_mode);
                        // Initial selection: `showTreeSelector(initialSelectedId)`,
                        // set by the aborted branch summary's re-open.
                        if let Some(initial) = app
                            .tree_initial_selection
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                        {
                            selector.select_id(&initial);
                        }
                        app.overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .tree = Some(selector);
                        // Keep the rows for the ctrl+x copy of the selected
                        // entry (`app.message.copy` in /tree): the selector
                        // itself only exposes ids/labels.
                        app.tree_entries = tree;
                    }
                }
                WorkerEvent::UserMessages { messages } => {
                    // `/fork`: open the history user-message selector
                    // (upstream `showUserMessageSelector`). Same stale-reply
                    // guard as the tree listing: a fork reply must not land
                    // while a different overlay (model picker, settings,
                    // …) owns the focus — its Enter would fork instead of
                    // applying the overlay on screen.
                    let blocked = {
                        let overlay = app
                            .overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        overlay.any_open() && overlay.fork.is_none()
                    };
                    if blocked {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: "Fork message list discarded: another selector is open — close it and run /fork again".to_string(),
                        });
                    } else if messages.is_empty() {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "No messages to fork from".to_string(),
                        });
                    } else {
                        app.overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .fork = Some(ForkSelector::new(&messages));
                    }
                }
                WorkerEvent::SessionInfoChanged { name } => {
                    // `session_info_changed` → terminal title + footer name +
                    // the active tab's title. Covers `/name <name>` and every
                    // out-of-band caller (extension `pi.setSessionName`, RPC),
                    // including a clear (`None`), which falls back to the tab's
                    // first-user preview / file stem.
                    let first_user = entries.iter().find_map(|entry| match entry {
                        ChatEntry::User(text) => Some(text.as_str()),
                        _ => None,
                    });
                    app.session_name = name.clone();
                    apply_session_info_changed(
                        &mut app.tabs,
                        app.active_path.as_deref(),
                        name.as_deref(),
                        first_user,
                    );
                    // OSC 7501: working/done reports carry the session name
                    // as their message (upstream `session_info_changed`).
                    let reporter_name = name.clone();
                    app.core
                        .program_status_reporter()
                        .set_session_name(Arc::new(move || reporter_name.clone()));
                    let title = terminal_title(name.as_deref(), &app.core_title_cwd());
                    app.core.set_title(&title);
                    app.refresh_footer_caches();
                }
                WorkerEvent::SessionAttached { path, title } => {
                    // A switch finished: the replay is on screen. Activate the
                    // attached tab and restore ITS draft into the editor. The
                    // draft is TAKEN here so it is never duplicated: while the
                    // tab is active the editor is the single copy, and the
                    // switch helpers save it back with `save_active_draft` on
                    // the way out.
                    //
                    // The attach reply can arrive AFTER the first frame (the
                    // worker builds the agent session off-thread), so the
                    // composer may already hold keys the user typed at
                    // startup. `settle_attached_editor` keeps that live text
                    // on a startup attach and folds it into the outgoing
                    // tab's draft on a switch — never silently discard it.
                    let live = app.editor.get_text();
                    let restored = crate::app::settle_attached_editor(
                        &mut app.tabs,
                        &mut app.active_path,
                        &path,
                        &title,
                        &live,
                    );
                    app.editor.set_text(&restored);
                    app.note_editor_change();
                    // The outgoing session's name (footer/terminal title/OSC
                    // reports) must not leak into the attached one. A named
                    // attach re-announces its name right after this event
                    // (`SessionInfoChanged`), which re-applies it to this tab.
                    app.session_name = None;
                    app.core
                        .program_status_reporter()
                        .set_session_name(Arc::new(|| None));
                    let title = terminal_title(None, &app.core_title_cwd());
                    app.core.set_title(&title);
                    app.refresh_footer_caches();
                }
                WorkerEvent::SessionOpened { path, warn_abort } => {
                    // The worker finished opening/parsing the switch target.
                    // Apply the transcript-side effect BEFORE the replay
                    // events that follow on this channel: reset the outgoing
                    // transcript, warn when the switch aborts a run (the
                    // state captured at request time), then name the session
                    // being attached.
                    apply_session_switch_effect(
                        &mut app,
                        &mut entries,
                        session_switch_opened_effect(&path, warn_abort),
                    );
                }
                WorkerEvent::SessionOpenFailed { error } => {
                    // The target could not be opened: the outgoing transcript
                    // and per-session view state stay exactly as they are.
                    apply_session_switch_effect(
                        &mut app,
                        &mut entries,
                        session_switch_failed_effect(&error),
                    );
                }
                WorkerEvent::SessionSwitchSettled { switch_epoch } => {
                    // The worker finished (or refused) the switch: events from
                    // here on belong to the attached session, so stop dropping
                    // them. Older epochs never re-arm a newer switch.
                    app.session_switch.settle(switch_epoch);
                }
                WorkerEvent::ForkSelectedText { text } => {
                    // `/fork` composer re-seed (upstream
                    // `editor.setText(result.selectedText ?? "")`,
                    // interactive-mode.ts:5518): the fork branches at the
                    // picked message's parent, so its text left the
                    // transcript — the composer starts with it so the user
                    // can rephrase and resend. A draft seeded by the replay's
                    // tab restore was already taken into the editor; the seed
                    // replaces it (upstream also overwrites the composer).
                    apply_fork_selected_text(&app, text.as_deref());
                }
                WorkerEvent::RunStarted => {
                    // A fresh tab's stem title becomes the first prompt's
                    // preview as soon as the run starts (agent_start): the
                    // prompt is already in the transcript (optimistic
                    // `ChatEntry::User`), so its first non-empty line is the
                    // same input the attach path feeds
                    // `session_tab_title`. Only a still-fresh tab changes,
                    // and the footer repaints only when the title did.
                    if let Some(first_prompt) = entries.iter().find_map(|entry| match entry {
                        ChatEntry::User(text) => Some(text.as_str()),
                        _ => None,
                    }) {
                        if refresh_active_tab_title(
                            &mut app.tabs,
                            app.active_path.as_deref(),
                            app.session_name.as_deref(),
                            Some(first_prompt),
                        ) {
                            app.refresh_footer_caches();
                        }
                    }
                    // OSC 7501: an agent run began (upstream `agent_start`).
                    app.core.program_status_reporter().agent_start();
                    // OSC 9;4 indeterminate progress while the run is in
                    // flight (`terminal.showTerminalProgress` gate; upstream
                    // `terminal.setProgress(true)`, interactive-mode.ts:3426).
                    if app.osc_progress {
                        write_osc_progress(&app.core, true);
                    }
                }
                WorkerEvent::RunSettled { aborted } => {
                    // OSC 7501: the run settled; the pending outcome becomes
                    // the resting status (upstream `agent_settled`).
                    app.core.program_status_reporter().agent_settled(aborted);
                    if app.osc_progress {
                        write_osc_progress(&app.core, false);
                    }
                }
                WorkerEvent::RunFailed { error } => {
                    // OSC 7501: a dead prompt task never emits an agent end —
                    // report the failure then settle (upstream error
                    // message_end + agent_settled).
                    let mut reporter = app.core.program_status_reporter();
                    reporter.assistant_message_end(true, Some(&error));
                    reporter.agent_settled(false);
                    drop(reporter);
                    if app.osc_progress {
                        write_osc_progress(&app.core, false);
                    }
                    // No `message_done` follows a dead run: settle the live
                    // segment(s) here so the entries do not keep streaming
                    // state (and its retained update handles) past the turn.
                    // Bounded scan, exactly like the Idle arm.
                    let outcome = finalize_streaming_segments_tracked_arc_from(
                        &mut entries,
                        None,
                        live_turn_start,
                    );
                    live_turn_start = None;
                    if outcome.finalized > 0 {
                        streaming_entry = None;
                        if let Some((start, end)) = outcome.changed {
                            app.note_entry_range(start, end);
                        }
                        dirty = true;
                    }
                }
                WorkerEvent::CompactionStarted => {
                    // COMPACT-INPUT §5: the session claim is held by the
                    // compaction; prompts submitted from here on are queued
                    // by `submit_prompt` instead of being rejected by the
                    // session's synchronous compaction guard.
                    worker.set_compacting(true);
                    // OSC 7501: compaction began (upstream `compaction_start`).
                    app.core.program_status_reporter().compaction_start();
                    // The editor-border indicator carries the upstream
                    // compaction label while the summarizer runs (manual
                    // `/compact` used to set this in the command path; the
                    // session event now covers every automatic threshold/
                    // overflow run too).
                    *app.working_message
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some("Compacting context... (working)".to_string());
                    if app.osc_progress {
                        write_osc_progress(&app.core, true);
                    }
                }
                WorkerEvent::CompactionEnded {
                    aborted,
                    error,
                    manual,
                } => {
                    // COMPACT-INPUT §5: the claim released; a prompt queued
                    // behind the compaction can now start (the worker's FIFO
                    // command channel delivers it in submission order).
                    worker.set_compacting(false);
                    // OSC 7501: compaction ended (upstream `compaction_end`).
                    app.core.program_status_reporter().compaction_end(
                        aborted,
                        error.as_deref(),
                        manual,
                    );
                    // Upstream reports the aborted path explicitly
                    // (interactive-mode.ts "Compaction cancelled" /
                    // "Auto-compaction cancelled"); without it the label just
                    // disappears and the user cannot tell if it worked.
                    if aborted {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: if manual {
                                "Compaction cancelled".to_string()
                            } else {
                                "Auto-compaction cancelled".to_string()
                            },
                        });
                    }
                    // Leave the compaction label only while it is still the
                    // one this pair installed (a nested Working update wins).
                    {
                        let mut working = app
                            .working_message
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if working
                            .as_deref()
                            .is_some_and(|message| message.starts_with("Compacting"))
                        {
                            // Inside a run the generic label resumes; an
                            // idle manual compaction (extension `ctx.compact`)
                            // must clear it — no run end will follow.
                            *working = worker.is_streaming().then(|| "Working".to_string());
                        }
                    }
                    if !aborted && error.is_none() {
                        // The compaction replaced the model context: the
                        // footer's pre-compaction percentage is stale, and the
                        // session has no projected post-compaction usage until
                        // the next response (same rule as `WorkerEvent::Usage`).
                        app.context_percent = None;
                        app.refresh_footer_caches();
                    }
                    // A compaction inside a run is not the end of the run's
                    // OSC 9;4 progress; only an idle manual compaction clears
                    // it here (`RunSettled` clears the run's own progress).
                    if app.osc_progress && !worker.is_streaming() {
                        write_osc_progress(&app.core, false);
                    }
                }
                WorkerEvent::CustomEntry {
                    payload,
                    is_message,
                } => {
                    let entry = render_custom_entry(&app, payload, is_message);
                    entries.push(entry);
                }
                WorkerEvent::ExtensionUsage(payload) => {
                    // `pi.appendUsage`: fold the recorded usage into the
                    // footer totals; nothing enters the transcript (upstream
                    // only shows a notice for cache warming, which pir's
                    // warmer emits on its own path).
                    if let Some(usage) = payload
                        .get("usage")
                        .and_then(pir_core::agent::tool_execution::parse_usage_json)
                    {
                        app.usage_totals.add(&usage);
                        dirty = true;
                    }
                }
                WorkerEvent::AutocompleteItems { prefix, items } => {
                    apply_extension_completions(&app, &prefix, items);
                }
                WorkerEvent::PluginServicesReady {
                    renderers,
                    completions,
                    dialogs,
                    plugins,
                } => {
                    // The native half of the renderer/completion seams. Stored
                    // in shared cells: the completion one is also read by the
                    // extension dispatcher thread. The dialog cell is consumed
                    // by `settle_dialog` (native request/reply correlation).
                    // The plugin host backs the raw-terminal-input dispatch
                    // (`ctx.ui.onTerminalInput`, native + JS faces) and the
                    // agent-view cycle's subagent run board.
                    if let Some(host) = plugins {
                        terminal_input = TerminalInputRouter::with_host(Arc::clone(&host));
                        app.plugin_host = Some(host);
                    }
                    let native_factories_present = renderers
                        .as_ref()
                        .is_some_and(|service| service.has_native_factories());
                    *app.native_renderers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = renderers;
                    *app.native_completions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = completions;
                    *app.native_dialogs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = dialogs;
                    if native_factories_present {
                        // A native factory may already be registered (the
                        // plugin registered it during session construction,
                        // before this handoff). The cache entries arrived
                        // through the registration notifications, but the
                        // first refresh may have run while the service was
                        // still unknown and cached the JS/empty result; mark
                        // every factory slot dirty so the native face is
                        // resolved on this tick.
                        mark_all_factory_slots_dirty(&app);
                        dirty = true;
                    }
                }
                WorkerEvent::QueueUpdate {
                    steering,
                    follow_up,
                    delivered_steering,
                    delivered_follow_up,
                } => {
                    // `queue_update` owns the authoritative queue snapshot:
                    // REPLACE (never append), so a delivered steering message
                    // clears its dim line immediately and an emptied queue
                    // clears the whole block.
                    apply_queue_snapshot(
                        &app.pending_steering,
                        &app.pending_follow_up,
                        steering,
                        follow_up,
                    );
                    // The delivered texts enter the transcript now — upstream
                    // adds the user message on `message_start`, which pir's
                    // agent loop does not emit for injected prompts.
                    //
                    // No echo registration here: a steered/follow-up prompt is
                    // queued as a `PromptMessage` with no persistence sink
                    // (`agent_session::build::steer_message`), so it produces NO
                    // `entry_appended` — registering it would leave a record
                    // that a later prompt of the same text would wrongly claim.
                    for text in delivered_steering {
                        if let Some(text) =
                            collect_user_display_text(std::iter::once(text.as_str()))
                        {
                            entries.push(ChatEntry::User(text));
                        }
                    }
                    for text in delivered_follow_up {
                        if let Some(text) =
                            collect_user_display_text(std::iter::once(text.as_str()))
                        {
                            entries.push(ChatEntry::User(text));
                        }
                    }
                }
                WorkerEvent::EntryAppended { entry } => {
                    // `entry_appended` for a user message. The typed-prompt
                    // path already owns its bubble (optimistic submit) and a
                    // delivered steer/follow-up bubble is pushed by
                    // `QueueUpdate`; only an extension's `sendUserMessage`
                    // reaches the TUI for the first time here. The worker
                    // filtered every other entry shape out, so this is a
                    // ONE-ENTRY append — never a transcript reload.
                    if let Some(raw) = entry_appended_user_text(&entry) {
                        // Fast path: a typed prompt with no markdown transform
                        // and a queue-delivered bubble both already carry the
                        // raw text, so the visible-projection check needs no
                        // renderer round-trip.
                        //
                        // The IDENTITY check runs first: it is the only one that
                        // survives a notice row interleaved between the optimistic
                        // bubble and this echo (see `App::pending_echoes`), which
                        // is exactly how the typed input used to render twice.
                        let already_visible = take_submitted_echo(&app.pending_echoes, &[&raw])
                            || user_message_already_rendered(&entries, &raw, &raw);
                        let display = if already_visible {
                            None
                        } else {
                            let (display, transform_error) = transform_markdown(
                                &app,
                                &raw,
                                "user",
                                false,
                                entry.get("id").and_then(serde_json::Value::as_str),
                                entry.get("timestamp").and_then(serde_json::Value::as_str),
                            );
                            if let Some(error) = transform_error {
                                entries.push(ChatEntry::Notice {
                                    kind: crate::app::NoticeKind::Warning,
                                    text: error,
                                });
                            }
                            // Keep this spelling under the same display cap
                            // the optimistic submit path applied, so the
                            // dedupe compare below still matches for a huge
                            // pasted message.
                            let display =
                                collect_user_display_text(std::iter::once(display.as_str()))
                                    .unwrap_or_default();
                            // A transformed typed prompt stores the display
                            // spelling; compare it before deciding this is a
                            // new message.
                            if take_submitted_echo(&app.pending_echoes, &[&raw, &display])
                                || user_message_already_rendered(&entries, &raw, &display)
                            {
                                None
                            } else {
                                Some(display)
                            }
                        };
                        if let Some(display) = display {
                            // Append only the new row. A pinned (scrolled-away)
                            // viewport keeps its band: `TranscriptWindow`
                            // materializes the tail again when the view returns
                            // to follow, so no screen-wide rebuild happens for
                            // an off-screen append.
                            entries.push(ChatEntry::User(display.clone()));
                            // A tab still showing its file stem takes the
                            // first-user preview now. `RunStarted` can have
                            // fired before an extension-started user message
                            // existed, so the usual title refresh seam missed
                            // it.
                            if refresh_active_tab_title(
                                &mut app.tabs,
                                app.active_path.as_deref(),
                                app.session_name.as_deref(),
                                Some(&display),
                            ) {
                                app.refresh_footer_caches();
                            }
                        }
                    }
                }
                WorkerEvent::Dequeued {
                    steering,
                    follow_up,
                } => {
                    // `app.message.dequeue` (upstream
                    // `restoreQueuedMessagesToEditor`): the drained texts
                    // re-enter the editor above the current draft, joined by
                    // blank lines; the pending display clears.
                    let current = app.editor.get_text();
                    let mut queued = steering;
                    queued.extend(follow_up);
                    *app.pending_steering
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Vec::new();
                    *app.pending_follow_up
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Vec::new();
                    if !queued.is_empty() {
                        let mut combined = vec![queued.join("\n\n")];
                        if !current.trim().is_empty() {
                            combined.push(current);
                        }
                        app.editor.set_text(&combined.join("\n\n"));
                        app.note_editor_change();
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: dequeue_status_text(queued.len()),
                        });
                    } else {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: dequeue_status_text(0),
                        });
                    }
                }
                WorkerEvent::ThinkingCycled(level) => {
                    // Capability-aware shift+tab (upstream `cycleThinkingLevel`,
                    // interactive-mode.ts:4527-4536): the worker clamps to the
                    // model's supported levels and reports None for
                    // non-reasoning models.
                    match level {
                        Some(level) => app.apply_local_thinking(&level),
                        None => entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Current model does not support thinking".to_string(),
                        }),
                    }
                }
                WorkerEvent::ThinkingLevelChanged(level) => {
                    // Effective-level echo from the session (upstream
                    // `thinking_level_changed` → `footer.invalidate()` +
                    // `updateEditorBorderColor`): covers the clamp after a
                    // local apply and changes made through the extension /
                    // native-plugin / RPC faces, which otherwise left the
                    // footer showing the previous level until an unrelated
                    // event refreshed it.
                    app.apply_local_thinking(&level);
                }
                WorkerEvent::ModelCycled(cycle) => {
                    // Upstream `cycleModel` (interactive-mode.ts:4530-4547):
                    // apply the footer/thinking state and show
                    // `Switched to <name>[ (thinking: level)]`; an empty
                    // cycle reports the scope-aware "only one model" status.
                    match cycle {
                        Some(cycle) => {
                            app.apply_local_model(&cycle.model.provider, &cycle.model.id);
                            let level = cycle.thinking_level.wire_key();
                            app.apply_local_thinking(level);
                            let thinking = if cycle.model.reasoning && level != "off" {
                                format!(" (thinking: {level})")
                            } else {
                                String::new()
                            };
                            let name = if cycle.model.name.is_empty() {
                                cycle.model.id.clone()
                            } else {
                                cycle.model.name.clone()
                            };
                            entries.push(ChatEntry::Notice {
                                kind: crate::app::NoticeKind::Status,
                                text: format!("Switched to {name}{thinking}"),
                            });
                        }
                        None => {
                            let scoped = !app
                                .scoped_refs
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .is_empty();
                            entries.push(ChatEntry::Notice {
                                kind: crate::app::NoticeKind::Status,
                                text: if scoped {
                                    "Only one model in scope".to_string()
                                } else {
                                    "Only one model available".to_string()
                                },
                            });
                        }
                    }
                }
                WorkerEvent::CatalogRefreshed { error, query } => {
                    // `/model <term>` miss → background catalog refresh →
                    // re-open the selector with the query (upstream
                    // `findExactModelMatch`, interactive-mode.ts:5217-5249).
                    if let Some(error) = &error {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: error.clone(),
                        });
                    }
                    let models = selector_model_pairs(&app);
                    let scoped_models = scoped_model_pairs(&app);
                    let names = model_names(&app);
                    let current = app
                        .configured
                        .as_ref()
                        .map(|c| format!("{}/{}", c.model.provider, c.model.id));
                    let selector =
                        ModelSelector::new_with_names(&models, &names, current.as_deref(), None);
                    if !scoped_models.is_empty() {
                        selector.set_scoped_models_with_names(&scoped_models, &names);
                    }
                    if !query.is_empty() {
                        selector.set_query(&query);
                    }
                    app.overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .model = Some(selector);
                }
                WorkerEvent::ScopedModelsRefreshed {
                    pairs,
                    error,
                    timed_out,
                } => {
                    // `/scoped-models` live in-selector refresh (upstream
                    // `showModelsSelector`'s `refreshModelCatalogs` reply,
                    // interactive-mode.ts:5461-5494): the OPEN selector's
                    // catalog and status line update in place; a reply that
                    // lands after the selector closed is dropped (upstream
                    // `if (disposed) return`). On failure the cached catalog
                    // stays (upstream still calls `updateModels` with the
                    // cached snapshot).
                    let (message, kind) = scoped_models_refresh_status(error.as_deref(), timed_out);
                    let overlay = app
                        .overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(selector) = &overlay.scoped_models {
                        if !pairs.is_empty() {
                            selector.update_models_with_names(&pairs, &model_names(&app), None);
                        }
                        selector.set_refresh_status(message, kind);
                        dirty = true;
                    }
                }
                WorkerEvent::RetryScheduled {
                    attempt,
                    max_attempts,
                    delay_ms,
                } => {
                    // Upstream `auto_retry_start` (interactive-mode.ts:3744-
                    // 3754): start the `RetryStatusIndicator` countdown; the
                    // resolved `app.interrupt` key text rides the state.
                    let mut cancel_key = app.keybindings.hint_key_text("app.interrupt");
                    if cancel_key.is_empty() {
                        cancel_key = "esc".to_string();
                    }
                    *app.retry_countdown
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(RetryCountdown {
                            attempt,
                            max_attempts,
                            started: Instant::now(),
                            delay: Duration::from_millis(delay_ms),
                            cancel_key,
                        });
                }
                WorkerEvent::RetryFinished => {
                    // Upstream `auto_retry_end`: clear the countdown (the
                    // indicator reverts to the working message).
                    *app.retry_countdown
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                }
                WorkerEvent::AgentSessionReady(session) => {
                    // One live session for the whole interactive run (the
                    // worker rebuilds storage in place on switches). Keep only
                    // the weak handle: the UI must not extend the session's
                    // lifetime, and an upgrade after teardown falls back to
                    // the static/native login path.
                    app.session = Some(session);
                }
                WorkerEvent::NativeCommands(commands) => {
                    // Native plugin commands are static (builtins register at
                    // host build), so one startup snapshot is the whole
                    // registry. The slash router reads it on every submit;
                    // the autocomplete popup gets the same snapshot through
                    // the provider seam (no fixed command list in the TUI).
                    let mut names = Vec::with_capacity(commands.len());
                    for command in &commands {
                        names.push(command.name.clone());
                    }
                    *app.native_commands
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
                    crate::autocomplete::register_native_command_provider(
                        (!commands.is_empty()).then(|| {
                            Arc::new(NativeCommandProvider { commands }) as Arc<dyn CommandProvider>
                        }),
                    );
                    // The popup may already be open on `/` (typed before the
                    // worker's first snapshot landed): re-query so the native
                    // commands appear now instead of on the next keystroke.
                    update_autocomplete(&app);
                }
                WorkerEvent::ShortcutSnapshot(snapshot) => {
                    // The host's normalized shortcut set (native AND JS). The
                    // contributions layer over the user bindings, so the key
                    // router resolves a keypress to a stable binding id and
                    // the worker dispatches that id. `apply_shortcut_snapshot`
                    // drops a stale generation (`/reload` replies can land out
                    // of order).
                    if app.apply_shortcut_snapshot(snapshot) {
                        dirty = true;
                    }
                }
                WorkerEvent::BranchSummaryAbortHandle(abort) => {
                    // Session latch handoff (see the worker's send site): Esc
                    // fires it directly while the command loop is blocked.
                    *app.branch_summary_abort
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(abort);
                }
                WorkerEvent::BranchSummaryRunning(running) => {
                    app.branch_summary_running.store(running, Ordering::SeqCst);
                }
                WorkerEvent::BranchSummaryAborted { entry_id } => {
                    // Upstream `result.aborted` (interactive-mode.ts:5676-
                    // 5680): "Branch summarization cancelled" + re-show the
                    // tree selector with the same selection.
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text: "Branch summarization cancelled".to_string(),
                    });
                    *app.tree_initial_selection
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry_id);
                    worker.tree_list();
                }
                WorkerEvent::GitBranch(branch) => {
                    // Footer HEAD watcher (upstream
                    // `FooterDataProvider.onBranchChange` → requestRender).
                    if branch != app.git_branch {
                        app.git_branch = branch;
                        app.refresh_footer_caches();
                        dirty = true;
                    }
                }
            }
            app.note_entries_resized(entries_len_before_event, entries.len());
        }
        // (The worker wake flag was cleared BEFORE the drain, at the top of
        // this iteration — see the PIR-TUI-024 note there.)
        // P0.3: the batch cap stopped the drain with worker events still
        // queued. Do not wait out the poll this iteration — render the batch
        // that is already in hand (the timeout below turns into a zero poll).
        let overflow_pending = !worker_event_overflow
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let drain_pending = drained_events >= EVENT_DRAIN_BATCH || overflow_pending;
        // Extension presentation notifications (`ctx.ui.notify/setStatus/…`)
        // arrive from the extension actor between worker events. Drain
        // BEFORE the chat flush: a `ctx.ui.notify` notice appended to
        // `entries` must be part of THIS frame's `set_entries`.
        if app.drain_extension_notifications(&mut entries) {
            dirty = true;
        }
        // Partial tool renders parked by the per-call throttle. Flushed ONCE
        // per drained batch — not per event — so a burst of streamed
        // `ToolUpdate` snapshots costs one renderer run for the whole batch;
        // the parked payload is always the newest snapshot. A transcript
        // reset queued by this batch (session switch) is applied at the end
        // of the iteration and drops the throttle: never pay a renderer run
        // for a block that is about to be cleared.
        let transcript_resetting = app.transcript_reset;
        let entries_len_before_tool_flush = entries.len();
        if !transcript_resetting
            && flush_tool_renders(
                &mut app,
                &mut entries,
                &mut tool_entries,
                &mut tool_render_digests,
                &mut tool_render_throttle,
                &mut tool_partial_render_inputs,
                &ui_heartbeat,
                Instant::now(),
            )
        {
            app.note_entries_resized(entries_len_before_tool_flush, entries.len());
            dirty = true;
        }
        // Factory-backed widgets/footer/header (W10-D): NEVER invoke the
        // renderer on this thread. The pump only snapshots dirty slots into
        // the latest-wins scheduler and dispatches a coalesced batch to the
        // render worker; cached lines stay on screen until the result event
        // installs the new ones.
        pump_factory_render_scheduler(&app);
        // Extension TOOL renderer output is cached bytes (`ChatEntry::Raw`):
        // a width, palette or Ctrl+O expansion move must re-run the renderer,
        // or the block keeps lines built for the old inputs. The pass is
        // bounded to the MATERIALIZED band ([`raw_stale_band_floor`]): blocks
        // above it are off screen, and their provenance rebuilds them when the
        // window materializes them again, so the band origin is part of the
        // pass key and a window slide admits a fresh (still band-bounded)
        // walk. Re-rendering the whole resident transcript here ran the
        // extension renderer (up to its 2 s callback deadline) once per stale
        // tool block on every resize: minutes of stall on a 100k-entry
        // session.
        let entries_len_before_stale = entries.len();
        let stale_band = raw_stale_band_floor(
            entries.len(),
            transcript_window.start(),
            app.core.windowed_viewport(),
            app.core.is_following(),
            // The window's LAST planned state (its own follow flag, unlike
            // the core's): a band planned from entry 0 is really on screen.
            transcript_window.following,
        );
        let band_moved = stale_raw_band != Some(stale_band);
        let stale_pass = rerender_stale_raw_entries(&app, &mut entries, stale_band, band_moved);
        stale_raw_band = Some(stale_band);
        if let Some((start, end)) = stale_pass {
            // The stale-output pass replaces Raw entries with freshly
            // rendered lines (potentially different payload sizes); mark only
            // the entries it actually rewrote, plus any warning rows it
            // appended.
            app.note_entry_range(start, end);
            app.note_entries_resized(entries_len_before_stale, entries.len());
            dirty = true;
        }
        // Background threads (the login flow's internal dialogs) request a
        // repaint through the shared dirty flag.
        if app.ui_dirty.swap(false, Ordering::SeqCst) {
            dirty = true;
            // The login thread installs/drops its internal prompts directly
            // on the shared slot; mirror the result into OSC 7501 here.
            app.refresh_dialog_blocked_status();
            // The login thread also reports the OUTCOME (credential stored /
            // removed) straight into the auth overlay, not through a worker
            // `Status` event, so the footer caches are invalidated here too:
            // the `(sub)` marker and the factory footer's provider snapshot
            // both derive from the auth file.
            app.refresh_footer_caches();
        }
        // Dispatch settled INTERNAL dialog replies (the `/tree` summarize
        // flow, the `/login` API-key paste).
        if drain_internal_replies(&mut app, &worker, &mut entries) {
            dirty = true;
        }
        // Plugin/extension shortcut watch. The host's registry generation
        // moves on every rebuild: worker startup, `/reload` (native and JS
        // halves), a JS definition change after any dispatch, an MCP refresh,
        // a session bind/switch. Re-deriving the snapshot here keeps ONE
        // source of truth (a reload's re-sent event and this watch cannot
        // disagree) and drops nothing: `apply_shortcut_snapshot` ignores a
        // generation it already has.
        if let Some(host) = app.plugin_host.as_ref() {
            if host.registry_generation() > app.applied_shortcut_generation() {
                let snapshot = host.shortcut_snapshot();
                if app.apply_shortcut_snapshot(snapshot) {
                    dirty = true;
                }
            }
        }
        if dirty {
            // Per-token fast path: the whole drained batch was deltas, so the
            // live stream is the only transcript change. Patch its
            // Markdown/thinking component in place; `set_entries` then only
            // runs for structural changes, not for every token.
            let streaming_tail_only = saw_stream_delta && !batch_has_non_delta;
            // The container's committed array indexes the materialized window
            // (start 0 when the whole transcript is resident), so the fast
            // path needs the window origin or it misses whenever the tail
            // window has scrolled. Regular mode's huge-session fallback also
            // materializes a bounded tail through the same window.
            let window_start = transcript_window.start();
            if !(streaming_tail_only
                && app.patch_last_streaming(&entries, window_start, live_stream_batch.as_ref()))
            {
                // P0.3: only the materialized window reaches the chat container.
                app.sync_transcript_window(&entries, &mut transcript_window);
            }
        }
        saw_stream_delta = false;
        batch_has_non_delta = false;
        live_stream_batch = None;

        // OSC 7501: expire an unanswered support query after the grace window
        // (upstream clears `programStatusQueryPending` when the DA1 answer
        // arrives without a 7501 reply; see the comment above the loop).
        let program_status_query_pending = app
            .core
            .terminal()
            .program_status_negotiation()
            .query_pending;
        if program_status_query_pending {
            match program_status_query_at {
                None => program_status_query_at = Some(Instant::now()),
                Some(queried_at) if queried_at.elapsed() >= PROGRAM_STATUS_QUERY_GRACE => {
                    app.core.terminal().program_status_query_timeout();
                    program_status_query_at = None;
                }
                _ => {}
            }
        } else {
            program_status_query_at = None;
        }

        // Extension dialog countdown (upstream `CountdownTimer`): a
        // timed-out dialog closes through the Esc path (`settle_dialog`
        // null reply — what the extension side itself resolves on timeout),
        // and the open dialog's title repaints as its `(Ns)` countdown
        // ticks. Queued overlays past their request timeout (or the
        // runtime's global dialog TTL stamped at admission) never surface:
        // their waiter has already resolved null.
        let now = Instant::now();
        app.dialog_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|overlay| !overlay.queue_expired(now));
        loop {
            let expired = {
                let dialog = app
                    .dialog
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                dialog.as_ref().is_some_and(|overlay| overlay.expired(now))
            };
            if !expired {
                break;
            }
            app.settle_dialog(serde_json::Value::Null);
            dirty = true;
        }
        let countdown = {
            let dialog = app
                .dialog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dialog
                .as_ref()
                .and_then(|overlay| overlay.countdown_seconds_at(now))
        };
        if countdown != dialog_countdown {
            dialog_countdown = countdown;
            dirty = true;
        }
        // Externally supplied overlays (`ctx.ui.custom`): dismiss the ones
        // past their request deadline (the same sweep contract as the typed
        // dialogs; queued entries past their deadline never surface) and
        // refresh the visible component's cached frame. The component render
        // happens HERE, outside the dock's locks, so the frame path only ever
        // copies cached lines — a JS component can never run inside a paint.
        if app.sweep_external_overlays(now) {
            dirty = true;
        }
        if refresh_external_overlay(&app) {
            dirty = true;
        }
        // Transport-retry countdown second (upstream `CountdownTimer`'s
        // per-tick `requestRender`): repaint when the displayed second
        // changes.
        let retry_second = app
            .retry_countdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|retry| retry_countdown_seconds(retry.started, retry.delay, now));
        if retry_second != retry_countdown_second {
            retry_countdown_second = retry_second;
            dirty = true;
        }
        // The alt-screen wall-clock transients (the copy flash, the scrollbar
        // linger) expire on deadlines, and NOTHING else repaints an idle
        // screen: their expiry used to run only inside a dirty frame, so on a
        // quiet session the message/scrollbar stayed up until the next
        // keystroke. The idle poll already wakes at [`IDLE_POLL_TIMEOUT`], so
        // expiring here adds no wakeups and paints exactly one frame when a
        // transient actually disappears.
        if app.fullscreen {
            let mut alt = app
                .alt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if alt.expire_transients(now) {
                dirty = true;
            }
        }

        // Input handling (non-blocking poll; render coalesced to ~60fps while
        // work is in flight — see the poll-cadence note on
        // [`event_loop_poll_timeout`]). Work in flight is exactly the states
        // whose progress must reach the screen at frame rate: a run streaming
        // deltas, the optimistic `Working` label, an open dialog or its
        // countdown second, a transport-retry countdown. The gate's pending
        // sequence window clamps the wait so a held ESC/sequence tail flushes
        // on its own deadline (the pre-fix loop woke at 62.5 Hz forever, even
        // with nothing to show and no run to pace).
        let retry_countdown_running = retry_second.is_some();
        let dialog_pending = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let work_in_flight = worker.is_streaming()
            || app
                .working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            // The reload latch keeps the cadence active even if a run-end
            // event cleared the display label under it.
            || app.reload.is_active()
            || dialog_pending
            || countdown.is_some()
            || retry_countdown_running
            // An off-thread clipboard read replies on the worker channel,
            // which is not a pollable input handle: keep the active cadence
            // until the reply is drained so Ctrl+V / right-click paste does
            // not wait out the idle tick.
            || app.clipboard_pending.load(Ordering::Relaxed) > 0
            // A live backward search walk pages/probes on the worker channel,
            // which is not a pollable input handle: the poll timeout is what
            // picks its replies up, so the walk counts as work in flight
            // (bounded by its own page/byte budget).
            || app
                .alt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .search
                .walk
                .is_walking()
            // An already-dirty frame (an event drained above, an extension
            // notification, a background thread's repaint signal) must not
            // wait out an idle sleep: it renders at the frame cadence, exactly
            // as the pre-fix loop did.
            || dirty
            // A factory/custom request is queued or a render is in flight:
            // keep the active cadence so a coalesced batch dispatches at the
            // window boundary and its result event lands promptly.
            || app.factory_renders.has_work()
            || app.custom_renders.has_work()
            // A deferred raw-input hook decision is polled on the loop tick,
            // not the worker channel: the active cadence picks the answer up
            // within a frame while rendering continues.
            || deferred_terminal_input.is_some();
        // A live external overlay (subagent counters, todo/plan panels) moves
        // without a key or host event, but it rebuilds at 4 Hz — not every
        // 16 ms tick. Contribute its next refresh as a DEADLINE instead of
        // holding the active cadence for the whole time the panel is open.
        let overlay_deadline = external_overlay_live_deadline_now(&app, now);
        let gate_remaining = input_gate
            .pending_deadline()
            .map(|deadline| deadline.saturating_duration_since(now));
        // Frame budget: a dirty frame is painted at most once per
        // `TuiCore::min_frame_interval` (16 ms / 60 fps), or once per
        // [`STREAM_FRAME_INTERVAL`] (33 ms / 30 fps) while a run is streaming
        // — see the constant's note. Clamp the poll to the next frame deadline
        // so the FINAL frame of a burst (or a run that just ended) still
        // paints when no further event arrives; the streaming budget is read
        // HERE and at the render gate from the same `worker.is_streaming()`
        // state, so a settle between them can only shorten the wait (16 ms),
        // never strand the last frame.
        let stream_frame_budget = if worker.is_streaming() {
            STREAM_FRAME_INTERVAL
        } else {
            app.core.min_frame_interval()
        };
        let frame_remaining = if dirty {
            Some(
                app.core
                    .next_frame_deadline_within(stream_frame_budget)
                    .saturating_duration_since(Instant::now()),
            )
        } else {
            None
        };
        let wait_deadline = match (gate_remaining, frame_remaining, overlay_deadline) {
            (Some(gate), Some(frame), overlay) => {
                Some(gate.min(frame).min(overlay.unwrap_or(gate)))
            }
            (Some(gate), None, overlay) => Some(gate.min(overlay.unwrap_or(gate))),
            (None, Some(frame), overlay) => Some(frame.min(overlay.unwrap_or(frame))),
            (None, None, overlay) => overlay,
        };
        // A parked partial tool render becomes due after its window: fold that
        // remaining time into the wait so the flush at the top of the next
        // iteration runs on its own deadline instead of repainting a steady
        // screen at the frame cadence just to drain the throttle.
        let wait_deadline = match (wait_deadline, tool_render_throttle.next_due_in(now)) {
            (Some(wait), Some(partial)) => Some(wait.min(partial)),
            (None, partial) => partial,
            (wait, None) => wait,
        };
        let timeout = if drain_pending {
            // P0.3: a bounded drain left worker events queued — take the next
            // batch immediately instead of sleeping the frame cadence.
            Duration::ZERO
        } else {
            // Streaming turns paint on the 33 ms frame cadence and their
            // delta text is coalesced to one event per DELTA_QUEUE_WINDOW, so
            // the loop sleeps on that cadence instead of the 16 ms input
            // base; console input and the worker semaphore still wake it
            // immediately. Every other in-flight state keeps 16 ms.
            let active_poll = if worker.is_streaming() {
                STREAM_FRAME_INTERVAL
            } else {
                crate::terminal::ACTIVE_POLL_TIMEOUT
            };
            event_loop_poll_timeout_with(work_in_flight, wait_deadline, active_poll)
        };
        // TUI-P4: wake up in time to flush a coalesced printable run.
        let timeout = printable_burst
            .time_until_flush(Instant::now())
            .map_or(timeout, |remaining| timeout.min(remaining));
        // A partial paste-marker prefix is released as typed keys at its
        // deadline; wake the poll for it even with no other work pending.
        // A batch-final CR has its own (shorter) CRLF window.
        #[cfg(windows)]
        let timeout = console_coalescer
            .marker_tail_deadline()
            .into_iter()
            .chain(console_coalescer.pending_enter_deadline())
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .fold(timeout, |current, remaining| current.min(remaining));
        // A VT-mode sequence window (`ESC` waiting for its continuation, a
        // bracketed-paste marker being reassembled) must flush on its own
        // schedule even when no further console record arrives.
        #[cfg(windows)]
        let timeout = win_batch
            .as_ref()
            .and_then(|batch| batch.vt_deadline())
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .map_or(timeout, |remaining| timeout.min(remaining));
        // P1-1: snapshot the transcript length before the input poll — any
        // entries pushed while handling this event (slash-command notices
        // like /help, /hotkeys, /copy, failed pastes, …) must be flushed
        // into the chat below before this frame renders.
        ui_heartbeat.beat(UI_PHASE_INPUT);
        let entries_len_before_input = entries.len();
        // Upstream `ProcessTerminal.setupStdinBuffer`: crossterm owns the byte
        // parser, so the escape/sequence-timeout policy and the Shift+Enter
        // synthesis ride on the parsed events (see `tui::stdin_buffer`). Held
        // events and the ones the gate releases drain one per iteration, so a
        // reassembled sequence arrives in order without blocking the poll.
        pending_input.extend(input_gate.flush_due(now));
        // Release a marker prefix whose sequence window elapsed without a
        // follow-up console batch (a lone `[2` typed by hand must not stay
        // invisible). The released keys go through the same gate as any
        // other key so escape-window handling stays uniform.
        #[cfg(windows)]
        {
            // A held CR whose CRLF window elapsed is a plain submit; dispatch
            // it before any held marker keys so input order stays exact.
            for event in console_coalescer.poll_pending_enter(Instant::now()) {
                pending_input.extend(input_gate.push(event, Instant::now()));
            }
            for event in console_coalescer.poll_marker_tail(Instant::now()) {
                pending_input.extend(input_gate.push(event, Instant::now()));
            }
        }
        // VT-mode byte buffer: release a held `ESC` / sequence prefix whose
        // window elapsed without a follow-up console record.
        #[cfg(windows)]
        if let Some(batch) = win_batch.as_mut() {
            let released = batch.flush_vt_due(Instant::now());
            for event in released {
                pending_input.extend(input_gate.push(event, Instant::now()));
            }
        }
        bound_pending_input(&mut pending_input);
        // Windows batch path: `event::poll(timeout)` is the blocking input
        // wait, but its Windows source pre-reads the first console record into
        // crossterm's internal queue before returning. That record bypasses
        // `BatchReader`, and crossterm's surrogate pairing ignores `key_down`,
        // so an emoji typed after idle (high-surrogate press first) was
        // consumed by the parser and lost (QA INC-003). When the batch reader
        // is available, wait on the console queue directly; every record then
        // goes through `BatchReader`, whose pairing is key-down aware.
        let mut input_ready = false;
        if pending_input.is_empty() {
            #[cfg(windows)]
            {
                match win_batch.as_mut() {
                    Some(batch) => match wait_for_win_batch_input(batch, timeout, &worker_wake) {
                        WinBatchWake::Ready => input_ready = true,
                        // A worker event landed mid-wait (the channel is not
                        // pollable): re-enter the loop so the drain at the top
                        // picks it up and this pass can render it, instead of
                        // sleeping out the remainder of the poll timeout.
                        WinBatchWake::WorkerEvent => continue,
                        WinBatchWake::Timeout => {}
                    },
                    None => input_ready = event::poll(timeout)?,
                }
            }
            #[cfg(not(windows))]
            {
                // The worker channel is not pollable on Unix either; the wait
                // re-checks its wake flag on each short step and returns so
                // the loop re-enters and drains the queued event (see
                // `wait_for_unix_input`). An idle wait is still one long
                // `event::poll`, so idle wakeups are unchanged.
                match wait_for_unix_input(timeout, worker_wake.flag())? {
                    UnixWaitWake::Ready => input_ready = true,
                    UnixWaitWake::WorkerEvent => continue,
                    UnixWaitWake::Timeout => {}
                }
            }
        }
        if input_ready {
            // The gate gets a FRESH instant per event, not this iteration's
            // `now`: `now` was captured before the poll wait, so a window
            // re-armed from it can already be in the past when the next record
            // is read — the console-mouse claim then flushed its held `[` back
            // into the editor as typed text (ConPTY scenario
            // `s34_console_mouse_no_typing`, whose window needs the per-record
            // gap and got none of it).
            //
            // Read EVERY record already queued (bounded): Windows hands
            // crossterm one console record per read, so an escape sequence or
            // a bracketless paste is torn across reads. Collecting the ready
            // batch lets `coalesce_paste_burst` turn a pasted paragraph into
            // one editor insertion instead of one frame per character.
            #[cfg(windows)]
            if win_batch.is_some() {
                // TUI-P5: let the console producer get ahead before taking
                // records. ConPTY and the winpty console agent release a paste
                // faster while nobody drains than they can between two
                // single-record crossterm reads: a 338 KB paste fills the
                // console queue within a few ms and then leaves in ONE
                // ReadConsoleInputW call, while a zero-wait poll loop turns
                // the same bytes into ~600k one-record reads. The queue is
                // polled for a short, bounded settle window; a single key
                // (press + release already queued) settles after one 1 ms
                // step, so typing latency grows by ~1 ms, not by the burst
                // window.
                let settle_until = Instant::now() + INPUT_BATCH_SETTLE;
                let mut last = win_batch.as_mut().map(|batch| batch.pending()).unwrap_or(0);
                while Instant::now() < settle_until {
                    std::thread::sleep(Duration::from_millis(1));
                    let current = win_batch.as_mut().map(|batch| batch.pending()).unwrap_or(0);
                    if current == last {
                        break;
                    }
                    last = current;
                }
                // The wait above returned with console records queued. Never
                // call `event::poll` here: on Windows it pre-reads (and
                // parses) one console record, which is exactly the first-emoji
                // loss this path exists to prevent. `BatchReader` models every
                // console record kind (key, mouse, resize, focus), and paste
                // events are synthesized by the coalescer/gate, so no event is
                // left for crossterm to own.
                let mut reads = 0usize;
                loop {
                    batch_events.clear();
                    if let Some(batch) = win_batch.as_mut() {
                        batch.drain(&mut batch_events);
                    }
                    if batch_events.is_empty() {
                        break;
                    }
                    let drained = batch_events.len();
                    input_trace.record_batch(drained);
                    for batched in &batch_events {
                        input_trace.record_event(batched);
                    }
                    let raw = std::mem::take(&mut batch_events);
                    let coalesced = console_coalescer.coalesce(raw);
                    input_trace.note_batch(drained, coalesced.len());
                    let mut pushed = Vec::with_capacity(coalesced.len());
                    for batched in coalesced {
                        pushed.extend(input_gate.push(batched, Instant::now()));
                    }
                    push_pending_input(&mut pending_input, pushed, &mut input_trace);
                    reads += drained;
                    let more = win_batch
                        .as_mut()
                        .map(|batch| batch.pending() > 0)
                        .unwrap_or(false);
                    if reads >= INPUT_BATCH_MAX_READS {
                        break;
                    }
                    if !more {
                        break;
                    }
                }
                input_trace.note_queue(pending_input.len());
            } else {
                let mut reads = 0usize;
                loop {
                    let next_event = event::read()?;
                    input_trace.record_event(&next_event);
                    let pushed = input_gate.push(next_event, Instant::now());
                    push_pending_input(&mut pending_input, pushed, &mut input_trace);
                    reads += 1;
                    if reads >= 65536 || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                input_trace.note_queue(pending_input.len());
            }
            #[cfg(not(windows))]
            {
                let mut reads = 0usize;
                loop {
                    let next_event = event::read()?;
                    input_trace.record_event(&next_event);
                    let pushed = input_gate.push(next_event, Instant::now());
                    push_pending_input(&mut pending_input, pushed, &mut input_trace);
                    reads += 1;
                    if reads >= 65536 || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                input_trace.note_queue(pending_input.len());
            }
        }
        // A terminal without bracketed-paste markers delivers a paste as one
        // Key event per character; one insert per event is what made it appear
        // one glyph at a time and re-ran autocomplete per character.
        //
        // Only while the main editor (or a text-buffer dialog that accepts a
        // paste) owns the focus: a selector/menu swallows `Event::Paste`
        // instead of feeding it to its own filter, so coalescing there would
        // turn a typed search term (`warnings`, 8 keys) into a paste the menu
        // never sees. With an overlay open, leave the keys as keys.
        let selector_open = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .any_open();
        let (dialog_open, dialog_accepts_text) = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or((false, false), |dialog| (true, dialog.accepts_text()));
        let search_open = app
            .alt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .search
            .active;
        let coalesce_allowed =
            coalesce_paste_allowed(selector_open, dialog_open, dialog_accepts_text, search_open);
        // TUI-P4 printable-key burst: collect the run across the read-loop's
        // partial drains. A selector/search/confirm owns the focus as keys,
        // and character-jump mode consumes the next printable key as a jump —
        // never coalesce those into a paste. Replacement events inserted by a
        // terminal-input hook are one-dispatch-per-physical-input by contract
        // (`terminal_input_bypass`), and a deferred event must not let later
        // physical keys merge ahead of it, so both keep the burst off.
        let burst_allowed = coalesce_allowed
            && app.editor.jump_mode().is_none()
            && terminal_input_bypass == 0
            && deferred_terminal_input.is_none();
        if !burst_allowed && printable_burst.is_active() {
            let outcome = printable_burst.flush_now(&mut pending_input);
            input_trace.note_burst(&outcome);
        }
        let burst_now = Instant::now();
        let burst_blocked = printable_burst.absorb(&mut pending_input, burst_now, burst_allowed);
        let burst_queue_empty = pending_input.is_empty();
        if printable_burst.should_flush(burst_now, burst_blocked, burst_queue_empty) {
            let outcome =
                printable_burst.flush(&mut pending_input, !burst_blocked && burst_queue_empty);
            input_trace.note_burst(&outcome);
            if outcome.finished && outcome.total_bytes >= LARGE_PASTE_NOTICE_BYTES {
                // Report binary units consistently: the thresholds and caps
                // are powers of two, so the display must be MiB too. Calling
                // the 1024-based quotient "MB" made one 10 MiB paste read as
                // "10.0 MB" while a decimal-MB payload of the same digit
                // count read as "9.4 MB" — the unit label did not match the
                // arithmetic.
                let mut text = format!(
                    "Large paste inserted: {:.1} MiB in {} chunk{}",
                    outcome.total_bytes as f64 / (1024.0 * 1024.0),
                    outcome.chunks,
                    if outcome.chunks == 1 { "" } else { "s" }
                );
                if outcome.truncated {
                    text.push_str(&format!(
                        " (truncated at {} MiB; content beyond the cap was not inserted)",
                        PrintableBurst::MAX_BYTES / (1024 * 1024)
                    ));
                } else {
                    text.push_str(" (content complete)");
                }
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text,
                });
            }
        }
        // The batch reader may have queued a whole paste in one drain; the
        // burst above consumed its printable run, so only non-text events
        // remain to be bounded.
        bound_pending_input(&mut pending_input);
        if coalesce_allowed {
            // Replacement events at the queue front are exempt: merging them
            // with the keys behind them would consume several bypass
            // reservations with one pop and silently skip the hook for later
            // physical inputs.
            let queued_before = pending_input.len();
            let coalesced = coalesce_pending_input(&mut pending_input, terminal_input_bypass);
            input_trace.note_coalesce(queued_before, pending_input.len(), coalesced);
        }
        // A late hook answer is applied before the next physical input: the
        // held event rejoins the built-in path on `Pass`, is dropped on
        // consume/replacement (order is preserved because no later event was
        // allowed to overtake it).
        let mut input_event: Option<Event> = None;
        if let Some((held_event, mut pending_decision)) = deferred_terminal_input.take() {
            match pending_decision.try_take() {
                Some(action) => {
                    if apply_deferred_action(action, &mut terminal_input_bypass, &mut pending_input)
                    {
                        dirty = true;
                        continue;
                    }
                    input_event = Some(held_event);
                }
                None if Instant::now() >= pending_decision.deadline() => {
                    // Fail open: the handler outlived the defer backstop. Its
                    // late answer is dropped, and the router keeps new chunks
                    // out of the wedged request's queue until it settles.
                    pir_core::ext_diag!(
                        "[ext] terminal_input handler missed the TUI budget ({} ms); falling through",
                        terminal_input.defer_budget().as_millis()
                    );
                    input_event = Some(held_event);
                }
                None => {
                    deferred_terminal_input = Some((held_event, pending_decision));
                }
            }
        }
        // Upstream `handleTerminalInput` listeners run before the focused
        // component. The gate dispatches one raw chunk per physical event and
        // consumes/replaces it when a handler says so; with no handlers it is
        // an atomic check and the event proceeds unchanged. A decision that
        // misses the inline budget defers the event instead of abandoning it.
        if input_event.is_none() && deferred_terminal_input.is_none() {
            if let Some(next_event) = pending_input.pop_front() {
                match gate_event_deferred(
                    &terminal_input,
                    &mut terminal_input_bypass,
                    &next_event,
                    &mut pending_input,
                ) {
                    GateOutcome::Pass => input_event = Some(next_event),
                    GateOutcome::Handled => {
                        dirty = true;
                        continue;
                    }
                    GateOutcome::Deferred(pending_decision) => {
                        deferred_terminal_input = Some((next_event, pending_decision));
                    }
                }
            }
        }
        let mut input_priority = false;
        if let Some(input_event) = input_event {
            input_trace.record_processed(&input_event);
            // Real terminal input (key/paste/mouse/resize) bypasses the
            // frame budget: the next frame is due immediately, so typing
            // latency stays as low as before the coalescing change. A paste
            // chunk is the exception: it can arrive as several bounded chunks
            // and must not force a full transcript repaint per chunk, so it
            // renders on the normal 60 fps budget (dirty stays set).
            input_priority = !matches!(input_event, Event::Paste(_));
            match input_event {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    // Fullscreen key routing: the app-level editor actions
                    // (`app.suspend`, `app.thinking.toggle`) resolve through
                    // the keybinding table first, then the `tui.altScreen.*`
                    // viewport family (search, scroll). Dialogs, selector
                    // overlays and the autocomplete popup keep priority — they
                    // own the focus like upstream's focused component. The
                    // route resolves under the state lock and is acted on
                    // after it drops (suspend/toggle touch other fields).
                    // F4: with the autocomplete popup open the editor owns
                    // the input line; alt-screen keys (search, scroll) must
                    // not fire over it.
                    let popup_open = app
                        .autocomplete
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .is_some_and(|p| !p.suggestions.items.is_empty());
                    // The default editor owns the plain key path only while no
                    // dialog/selector overlay has the focus (upstream's
                    // focused-component model).
                    let focus_free = !popup_open
                        && !app
                            .overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .any_open()
                        && app
                            .dialog
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_none();
                    let route = if app.fullscreen && focus_free {
                        // App-level editor actions come FIRST: upstream binds
                        // `app.suspend` (default ctrl+z, EMPTY on native
                        // win32) and `app.thinking.toggle` (ctrl+t) on the
                        // default editor, not in the `tui.altScreen.*`
                        // namespace. Resolving them through the keybinding
                        // table keeps the platform default and settings
                        // overrides authoritative in fullscreen too.
                        if app.keybindings.matches_app_id("app.suspend", &key) {
                            Some(AltKeyRoute::Suspend)
                        } else if app.keybindings.matches_app_id("app.thinking.toggle", &key) {
                            Some(AltKeyRoute::ToggleThinking)
                        } else {
                            let dock_h = app.dock_height.load(std::sync::atomic::Ordering::Relaxed);
                            let mut alt = app
                                .alt
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            Some(altscreen_search::route_alt_screen_key(
                                &key,
                                &mut app.core,
                                &mut alt,
                                dock_h,
                            ))
                        }
                    } else {
                        None
                    };
                    match route {
                        Some(AltKeyRoute::Suspend) => {
                            suspend_or_notice(&mut app, &mut entries);
                            dirty = true;
                        }
                        Some(AltKeyRoute::ToggleThinking) => {
                            app.hide_thinking = !app.hide_thinking;
                            app.chat
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .set_hide_thinking(app.hide_thinking);
                            app.chat_blocks
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .set_hide_thinking(app.hide_thinking);
                            app.chat_revision.fetch_add(1, Ordering::Relaxed);
                            dirty = true;
                        }
                        Some(AltKeyRoute::Consumed) => dirty = true,
                        Some(AltKeyRoute::Passthrough) | None => {
                            dirty = true;
                            // Main-screen `app.suspend` (upstream
                            // `defaultEditor.onAction("app.suspend")`): the
                            // table default is ctrl+z outside native win32 and
                            // EMPTY on native win32 (core/keybindings.ts:29-32),
                            // so Windows stays silent unless the user binds it.
                            if focus_free && app.keybindings.matches_app_id("app.suspend", &key) {
                                suspend_or_notice(&mut app, &mut entries);
                            } else if handle_key(&key, &mut app, &mut entries, &worker, &mut timing)
                            {
                                break;
                            }
                        }
                    }
                }
                Event::Mouse(mouse) => {
                    // Alt-screen mouse family: wheel scroll + text selection
                    // (fullscreen only). D18 (`11f991145`): an unhandled wheel
                    // still scrolls the transcript under a focused
                    // overlay/dialog (upstream `routeWheel`); only the
                    // selection/drag gestures stay blocked while an overlay
                    // owns the focus.
                    let overlay_open = app
                        .overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .any_open();
                    let dialog_open = app
                        .dialog
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_some();
                    if app.fullscreen
                        && super::transcript_mouse_route(mouse.kind, overlay_open, dialog_open)
                    {
                        let dock_h = app.dock_height.load(std::sync::atomic::Ordering::Relaxed);
                        // The router reports WHAT the gesture was, so the one
                        // gesture with an app-side effect (Windows right-click
                        // paste, upstream `handleRightClickPaste`) can deliver
                        // the clipboard through the gate's own bracketed-paste
                        // path instead of the router reading the clipboard.
                        let route = {
                            let mut alt = app
                                .alt
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let config = app.alt_config.snapshot();
                            // Keep the router's `hasOverlay()` gate truthful and
                            // drop a stale scrollbar drag/hover if a dialog
                            // opened mid-gesture (the wheel still routes).
                            alt.set_overlay_focus(overlay_open || dialog_open);
                            // The selection copy runs OFF the UI thread: the
                            // OS clipboard writer shells out to `clip.exe` /
                            // `pbcopy` / `wl-copy`, which blocks while another
                            // process holds the clipboard open. A blocked
                            // copy used to freeze the whole frame loop. The
                            // flash is optimistic; a failure arrives as an
                            // error notice from the writer thread.
                            let clipboard_events = event_tx.clone();
                            let copy_text = move |text: &str| {
                                let events = clipboard_events.clone();
                                let spawned = crate::clipboard::spawn_write_text(
                                    text.to_owned(),
                                    {
                                        let events = events.clone();
                                        move |copied| {
                                            if !copied {
                                                let _ = events.send(WorkerEvent::Error(
                                                    "Copy failed: the system clipboard did not                                                      accept the text"
                                                        .to_string(),
                                                ));
                                            }
                                        }
                                    },
                                );
                                match spawned {
                                    Ok(()) => true,
                                    Err(error) => {
                                        let _ = events.send(WorkerEvent::Error(format!(
                                            "Copy failed: {error}"
                                        )));
                                        false
                                    }
                                }
                            };
                            altscreen_search::handle_mouse_event_route(
                                mouse,
                                &mut app.core,
                                &mut alt,
                                &config,
                                &mut app.wheel,
                                dock_h,
                                &copy_text,
                            )
                        };
                        match route {
                            altscreen_search::AltMouseRoute::Ignore => {}
                            altscreen_search::AltMouseRoute::Repaint => dirty = true,
                            altscreen_search::AltMouseRoute::PasteClipboard => {
                                // The clipboard read runs on a side thread; the
                                // reply re-enters this loop as
                                // `WorkerEvent::ClipboardText` and is pushed
                                // through the gate as one bracketed paste there.
                                request_clipboard_read(&app, ClipboardPasteTarget::AltScreen);
                            }
                            // Upstream `handleSelectionMouseEvent`'s
                            // hyperlink branch: a click (no drag, same cell)
                            // on an OSC-8 cell opens the URL and is consumed
                            // by the alt-screen family — `open_browser` is the
                            // same `open-browser.ts` helper the MCP OAuth flow
                            // uses. `dirty` mirrors the upstream
                            // `requestRender()` after the click cleared the
                            // selection.
                            altscreen_search::AltMouseRoute::OpenUrl(url) => {
                                pir_core::ai::auth::oauth::open_browser(&url);
                                dirty = true;
                            }
                        }
                    } else if !app.fullscreen && handle_main_screen_mouse(&mouse, &mut app) {
                        // W11-C main-screen click family: the editor hit-test
                        // and open-selector clicks (the alt screen owns its
                        // own mouse router above).
                        dirty = true;
                    }
                }
                Event::Paste(text) => {
                    if text.len() > PENDING_INPUT_MAX_EVENT_BYTES {
                        pir_core::ext_diag!(
                            "[tui] terminal paste dropped: {} bytes exceeds the {} byte cap",
                            text.len(),
                            PENDING_INPUT_MAX_EVENT_BYTES
                        );
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: "Terminal paste too large to paste".to_string(),
                        });
                        continue;
                    }
                    dirty = true;
                    // The generic overlay slot swallows paste unless the
                    // focused component understands it. `/settings` owns a
                    // text filter, so route the chunk into its query instead
                    // of losing it and letting Enter act on the stale row
                    // (A57-F01).
                    let settings_paste = {
                        let overlay = app
                            .overlay
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(menu) = overlay.settings.as_ref() {
                            menu.paste_text(&text);
                            true
                        } else {
                            false
                        }
                    };
                    if settings_paste {
                        app.request_ui_refresh();
                    }
                    if !settings_paste {
                        // An externally supplied overlay (`ctx.ui.custom`) is the
                        // focused component: a paste chunk is delivered to it in
                        // the canonical bracketed-paste form, never to the editor.
                        let external_paste = {
                            let overlay = app
                                .overlay
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let route = external_overlay_paste_route(&overlay.external, &text);
                            let visible = overlay.external.visible().cloned();
                            (route, visible)
                        };
                        if let (ExternalPasteRoute::Component(data), Some(component)) =
                            external_paste
                        {
                            // Delivered as a bracketed-paste chunk (the same form
                            // the focused component's other input takes). The rest
                            // of the paste routing is skipped — the modal owns it.
                            component.handle_input(&data);
                            app.request_ui_refresh();
                        } else {
                            // P1-1: while ANY overlay is open it owns the focus and
                            // the paste must never reach the main editor (upstream
                            // routes paste through the focused component). Buffer
                            // dialogs (input/editor) consume it into their buffer;
                            // select/confirm dialogs and the model/thinking selector
                            // swallow it.
                            let (dialog_open, dialog_accepts_text, selector_open) = {
                                let dialog = app
                                    .dialog
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let overlay = app
                                    .overlay
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                (
                                    dialog.is_some(),
                                    dialog.as_ref().is_some_and(DialogOverlay::accepts_text),
                                    overlay.any_open(),
                                )
                            };
                            // F3: an active transcript search owns the input
                            // (upstream the search overlay is the focused
                            // component). Upstream delivers a paste to the
                            // focused component's `handleInput` — the
                            // re-wrapped chunk is inserted into the search
                            // query (tui.ts:1147-1153 +
                            // terminal.ts:266-272). pir's Windows burst
                            // coalescer rewrites a fast typed run
                            // (`CONSOLE_BURST_MIN_CHARS` keys or more in one
                            // drain window) into ONE paste, so swallowing it
                            // here silently dropped every typed search term
                            // of that length from the box (PIR-TUI-023).
                            let search_active = app
                                .alt
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .search
                                .active;
                            if search_active {
                                let dock_h =
                                    app.dock_height.load(std::sync::atomic::Ordering::Relaxed);
                                let mut alt = app
                                    .alt
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                altscreen_search::paste_into_search(
                                    &mut app.core,
                                    &mut alt,
                                    dock_h,
                                    &text,
                                );
                            }
                            let route = if search_active {
                                // The box consumed the chunk: never route a
                                // paste the search owns to the hidden editor.
                                PasteRoute::Swallowed
                            } else {
                                paste_route(dialog_open, dialog_accepts_text, selector_open)
                            };
                            match route {
                                PasteRoute::DialogBuffer => {
                                    let mut dialog = app
                                        .dialog
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Some(overlay) = dialog.as_mut() {
                                        overlay.paste_text(&text);
                                    }
                                }
                                PasteRoute::Swallowed => {}
                                PasteRoute::Editor => {
                                    paste_into_editor(&app, &text, &mut entries);
                                    update_autocomplete(&app);
                                }
                            }
                        }
                    }
                }
                Event::Resize(cols, rows) => {
                    dirty = true;
                    // P1-5: keep the cached geometry in sync so the renderer
                    // never uses a stale width for the rest of the session
                    // (the diff renderer full-repaints on the width change).
                    app.core.terminal().set_size(cols as usize, rows as usize);
                    // The dock's editor budget follows the live height
                    // (`editor_rows_for`); publish it before the next frame.
                    // The dialog's own row budget is NOT set here: it depends on
                    // the rows the dock paints around the dialog, which only the
                    // dock's render knows. It re-applies
                    // `super::dialog_row_budget(rows, rows_around)` before every
                    // dialog paint, so a value written here would be both wrong
                    // (the whole terminal height) and immediately replaced.
                    app.terminal_rows.store(rows as usize, Ordering::Relaxed);
                }
                _ => {}
            }
        }

        // A session switch handled during input (`/new`, `/clone`, `/resume`,
        // `/import`, fork, `/tree` navigation, `/clear`) wiped the transcript
        // and set the one-shot flag: drop the loop-local live-stream slots so
        // nothing from the outgoing session (in-progress assistant index,
        // pending tool slots) leaks into the incoming one (upstream
        // `rebindCurrentSession` swaps the whole container).
        if std::mem::take(&mut app.transcript_reset) {
            streaming_entry = None;
            live_turn_start = None;
            tool_entries.clear();
            tool_render_digests.clear();
            // The incoming session's entries are a different list: cached
            // custom render positions name the outgoing transcript's slots.
            custom_render_indices.clear();
            // Parked partial renders describe the outgoing session's blocks.
            tool_render_throttle.clear();
            tool_partial_render_inputs = None;
            // The reset is the one point where the map is known-dead: its slot
            // array was sized by the outgoing session's tool calls (one
            // `call_id` string per call) and `clear` alone keeps that
            // allocation alive for the rest of the process.
            tool_entries.shrink_to_fit();
            // The paged load-more state belongs to the outgoing session: no
            // cursor carries over, and a read already on the wire is marked so
            // its reply is dropped instead of prepending the old session's
            // history to the new transcript (`OlderPages::mark_session_reset`).
            older.mark_session_reset();
            // A backward search walk belongs to the outgoing transcript (`/clear`,
            // a session switch): abort it now so no in-flight page read can
            // land against the new session (`take_reply` then treats the
            // reply as a plain load-more chunk of the reset session).
            app.alt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .search
                .walk
                .cancel();
            // The payload cache and installed-slice key are indexed by the
            // outgoing list; reset them even if the incoming session happens
            // to grow back to the same entry count.
            transcript_window.reset_for_session();
            dirty = true;
        }

        // P1-1: the `set_entries` flush above ran *before* the input poll and
        // `dirty` is cleared by the render below, so notices pushed during
        // input handling would only surface when a later worker event
        // happened to flush them (upstream `requestRender` is unconditional
        // on the notice path). Re-flush here when input handling appended
        // entries — this is the per-event flag, not an every-frame
        // set_entries.
        if entries.len() != entries_len_before_input {
            // P0.3: same windowed flush as the drain path above.
            app.sync_transcript_window(&entries, &mut transcript_window);
            dirty = true;
        }

        // Scroll viewport note: the fullscreen interaction family owns the
        // alt-screen scrollback (wheel + pageUp/pageDown/ctrl+home/ctrl+end
        // route through `route_alt_screen_key` above; the windowed render
        // path lives in `TuiCore::render`). On the main screen (tuiMode
        // regular) the terminal scrolls natively, so there is no viewport to
        // scroll — the scrollUp/scrollDown actions stay removed (P2-8).

        // Repaint when dirty; a running turn keeps the frame dirty so the
        // spinner animates at the ~60 fps tick. The spinner freezes while a
        // dialog is open (upstream ui_prompt: the working indicator pauses)
        // and wastes no frames while `ctx.ui.setWorkingVisible(false)` has
        // the indicator hidden.
        let dialog_open = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let working = app
            .working_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let working_visible = *app
            .working_visible
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `ctx.ui.setWorkingIndicator({frames: []})` hides the indicator;
        // like `setWorkingVisible(false)`, a hidden indicator wastes no
        // frames (the run state is untouched).
        let working_indicator_hidden = app
            .working_indicator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|options| {
                options
                    .frames
                    .as_ref()
                    .is_some_and(|frames| frames.is_empty())
            });
        // Working-indicator tick (upstream `Loader`: the frame advances every
        // `intervalMs` — the built-in default is 80 ms — and each advance
        // requests a render, pi-tui loader.ts:12/82-85). The forced-dirty flag
        // is paced at the same cadence so a quiet stretch of a turn (a
        // thinking-only provider stream) repaints at the upstream rate
        // instead of on every 16 ms poll tick; `ctx.ui.setWorkingIndicator`
        // `intervalMs` overrides it (0 = the built-in cadence).
        let spinner_interval = {
            let indicator = app
                .working_indicator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match indicator.as_ref() {
                Some(options) if options.interval_ms > 0 => {
                    Duration::from_millis(options.interval_ms)
                }
                _ => WORKING_INDICATOR_INTERVAL,
            }
        };
        if working_indicator_repaint_due(
            working,
            working_visible,
            working_indicator_hidden,
            dialog_open,
            spinner_tick_at.elapsed(),
            spinner_interval,
        ) {
            spinner_tick_at = Instant::now();
            dirty = true;
        }
        // Backward transcript search (windowed sessions; see the module note
        // above `altscreen_search::SearchWalk`): a query with no match in the
        // materialized band probes the resident prefix the window has not
        // materialized, then pages older history off disk (`LoadOlder`) until
        // it finds a match, reaches the session start, or hits its bound.
        //
        // Deliberately OUTSIDE the dirty-frame block: a step must not wait for
        // an unrelated repaint (the walk's own arms request theirs — a read
        // (`…` progress) or a probe's materialization — and `event_loop_poll_timeout`
        // counts the live walk as work in flight, so the steps pace at the
        // frame cadence instead of the idle poll).
        let (search_walking, search_revealed) = {
            let alt = app
                .alt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (alt.search.walk.is_walking(), alt.search.walk.holds_band())
        };
        if search_walking || search_revealed {
            let overlays_open = {
                let dialog = app
                    .dialog
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                dialog.is_some() || overlay.any_open()
            };
            let windowed = app.fullscreen && app.core.windowed_viewport();
            let walk_trace = crate::search_trace::Timer::new();
            let step = {
                let mut alt = app
                    .alt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if overlays_open || !windowed {
                    // A dialog/selector owns the focus (the box is not on
                    // screen) and a regular session has no unmaterialized
                    // history: an in-flight walk is aborted, and a revealed
                    // page no longer needs the band held for it.
                    alt.search.walk.cancel();
                }
                if alt.search.walk.is_walking() && windowed {
                    search_walk_step(
                        &mut alt.search,
                        windowed,
                        &mut older,
                        &mut SearchWalkView {
                            entries: &entries,
                            window: &mut transcript_window,
                        },
                        &mut SearchWalkProbe {
                            probe: &mut search_probe,
                            width: app.core.columns().max(1),
                            hide_thinking: app.hide_thinking,
                        },
                    )
                } else {
                    SearchWalkStep::Idle
                }
            };
            walk_trace.log(
                "walk_step",
                &[
                    (
                        "step",
                        match step {
                            SearchWalkStep::Idle => 0,
                            SearchWalkStep::Read { .. } => 1,
                            SearchWalkStep::Probed => 2,
                            SearchWalkStep::Materialized => 3,
                            SearchWalkStep::Stopped => 4,
                        } as u128,
                    ),
                    ("band_start", transcript_window.start() as u128),
                    ("entries", entries.len() as u128),
                ],
            );
            match step {
                SearchWalkStep::Idle => {}
                SearchWalkStep::Read { cursor } => {
                    // `older.loading` is shared with the scroll-up path (one
                    // read on the wire), so a reply attributes to exactly one
                    // requester (`SearchWalk::take_reply`).
                    if !worker.load_older(cursor) {
                        // The worker is gone, so no reply can ever clear the
                        // one-read latch. Release it and finish the walk as
                        // capped: a permanent `is_walking()` would keep the
                        // active 16 ms cadence with no reader behind it.
                        older.loading = false;
                        app.alt
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .search
                            .walk
                            .stop(altscreen_search::SearchWalkOutcome::Capped);
                    }
                    // The `…` progress label must reach the screen now.
                    dirty = true;
                }
                SearchWalkStep::Probed | SearchWalkStep::Materialized => {
                    // A probe's `…` progress — and a hit's materialization,
                    // which the post-render band check consumes — must reach
                    // the screen before the next step. Which of the two arms
                    // the check is the step's own rule (`arms_band_check`),
                    // shared with the test harness.
                    search_walk_check |= step.arms_band_check();
                    dirty = true;
                }
                SearchWalkStep::Stopped => {
                    // The walk ended while planning (a bound reached, the
                    // session start, or settles on live matches): the box's
                    // label changed from `…` to its terminal text, and this
                    // block sits outside the dirty-frame gate — repaint now.
                    dirty = true;
                }
            }
        }
        // Streaming frame cadence (see [`STREAM_FRAME_INTERVAL`]): while a
        // run is in flight the frame clock samples at 30 fps instead of one
        // frame per drained delta batch. This is the render-gate half of the
        // same budget the poll deadline above uses; `input_priority` (a
        // key/paste/mouse event) still bypasses it inside `frame_due_within`,
        // and a settled stream drops back to the 16 ms input clamp.
        let stream_frame_budget = if worker.is_streaming() {
            STREAM_FRAME_INTERVAL
        } else {
            app.core.min_frame_interval()
        };
        let frame_due = dirty
            && app
                .core
                .frame_due_within(Instant::now(), input_priority, stream_frame_budget);
        if frame_due {
            // Frame-start snapshot of the materialized band's origin. The
            // PIR-TUI-027 self-driving repaint guard AFTER the render asks
            // whether this frame actually moved the band up; if the plan below
            // could not (the band is already over `TRANSCRIPT_WINDOW_MAX_BYTES`
            // at the session top) the loop must go idle, or it repaints forever
            // with nothing changing (measured 98% CPU, 19 MB write log).
            let window_start_at_frame_start = transcript_window.start();
            if !dialog_open {
                // Frame advance: paced by `ctx.ui.setWorkingIndicator`'s
                // `intervalMs` when set (0 = advance every tick, the built-in
                // cadence); a static custom frame simply repeats.
                let advance = {
                    let mut indicator = app
                        .working_indicator
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match indicator.as_mut() {
                        Some(options) if options.interval_ms > 0 => {
                            let due = options.last_advance.elapsed()
                                >= Duration::from_millis(options.interval_ms);
                            if due {
                                options.last_advance = Instant::now();
                            }
                            due
                        }
                        _ => true,
                    }
                };
                if advance {
                    let mut spinner = app
                        .spinner_frame
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *spinner = spinner.wrapping_add(1);
                }
            }
            // Publish the dock height for the windowed scroll path AND for
            // the hardware-cursor sync: the dock component reports its rows
            // in dock-relative coordinates, so both render modes must hand
            // the core the dock height to resolve the editor cursor cell
            // (regular mode included — without it the IME cursor target
            // falls back to the frame's last row).
            app.core
                .set_dock_height(app.dock_height.load(std::sync::atomic::Ordering::Relaxed));
            if app.fullscreen {
                // Keep the search matches in sync with the latest frame and
                // expire the flash message.
                let dock_h = app.dock_height.load(std::sync::atomic::Ordering::Relaxed);
                let frame = app.core.last_frame_lines();
                let version = app.core.frame_version();
                let changed = app.core.last_frame_changed_rows();
                let mut alt = app
                    .alt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if altscreen_search::refresh_search_with_hint(
                    &mut alt, frame, dock_h, version, changed,
                ) {
                    // Match set changed (new frame or edited query): repaint.
                }
                if alt.flash.is_some() && !alt.flash_active(Instant::now()) {
                    alt.tick(Instant::now());
                }
            }
            // P0.3: (re-)plan the materialized transcript window against the
            // freshly handled viewport state — this is where scrolling up
            // through history materializes older blocks and where returning
            // to the tail releases them. Runs right before the render (and
            // after the dock height refresh above, whose viewport geometry
            // the plan reads): the very next frame is the one the new window
            // shapes. Windowed viewport only: regular mode's transcript was
            // already flushed by the two `set_entries` points above, and the
            // pre-P0.3 loop did not touch the container per render.
            if app.core.windowed_viewport() {
                let scroll_offset = app.core.scroll_offset();
                // PIR-TUI-027 jump-to-earliest target: `tui.altScreen.top`
                // (Ctrl+Home) asks for the EARLIEST content, but the band
                // extends only one chunk (64 entries, ~250 rows) per frame, so
                // a single jump left the view sitting below the freshly grown
                // band top and the proximity trigger closed for good (measured:
                // Ctrl+Home stopped at entry 191 of 900). While the jump
                // target is set, keep re-anchoring the view to the band top
                // each frame; the extension then continues until entry 0 is
                // materialized. Any other scroll clears the target (see
                // `TuiCore::scroll_to`), so ordinary paging is untouched.
                if app.core.band_top_target() && transcript_window.start() > 0 {
                    let geometry = altscreen_search::viewport_geometry(
                        app.core.frame_buffer_length(),
                        app.core.dock_height(),
                        app.core.rows().max(1),
                    );
                    // NOT `set_scroll_offset`: that path treats the call as a
                    // user scroll and would clear the very target that drove it.
                    app.core.anchor_to_band_top(geometry.max_offset);
                } else if app.core.band_top_target() {
                    // Entry 0 is materialized: the jump reached the session
                    // start, so the pin has nothing left to chase. Leaving it
                    // set would keep pinning the view at the (now whole)
                    // transcript's top forever.
                    app.core.clear_band_top_target();
                }
                if last_scroll_offset != Some(scroll_offset) {
                    last_scroll_offset = Some(scroll_offset);
                    // A user scroll retries a failed read (no auto-retry loop).
                    older.failed = false;
                }
                // Reaching the file start (the worker's `None`) is surfaced
                // ONCE, where the user is looking: the marker is PREPENDED
                // (oldest position) so it materializes at the top of the
                // history the user scrolled to — never at the live tail,
                // which is far below the current view. The prepend shifts the
                // window like any loaded chunk does, so the painted view does
                // not move.
                if older.exhausted
                    && !older.notice_shown
                    && scroll_offset > 0
                    && transcript_window.start() == 0
                {
                    older.notice_shown = true;
                    let inserted = prepend_older_entries(
                        &mut entries,
                        vec![ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Start of session (no older history on disk)".to_string(),
                        }],
                        &mut transcript_window,
                        &mut streaming_entry,
                        &mut tool_entries,
                    );
                    if inserted > 0 {
                        // Same shift as the paged load-more path: the cached
                        // custom render indices moved with their entries.
                        custom_render_indices.clear();
                    }
                    // The prepend shifts every stored index; move the turn's
                    // finalize floor with `streaming_entry`.
                    if let Some(start) = live_turn_start.as_mut() {
                        *start += inserted;
                    }
                }
                app.sync_transcript_window(&entries, &mut transcript_window);
                // Paged load-more: at the materialized top of a scrolled
                // windowed view, stream the next older page off disk. The
                // trigger re-evaluates every frame, so a second chunk is
                // requested as soon as the loaded one is consumed down to
                // `window_start == 0` again; a non-paged session never has a
                // cursor and stays exactly as before — no spinner, no silent
                // no-op.
                let viewport_rows = app
                    .core
                    .rows()
                    .max(1)
                    .saturating_sub(app.core.dock_height())
                    .max(1);
                // Smooth-scroll prefetch: a few viewports before the
                // materialized top, ask the worker to parse the next page in
                // the background. One command per cursor; the manager cache
                // also coalesces duplicates.
                if should_prefetch_older(OlderPrefetchGate {
                    windowed: true,
                    scrolled: scroll_offset > 0,
                    window_start: transcript_window.start(),
                    visible_top: app.core.visible_top(),
                    viewport_rows,
                    cursor_available: older.cursor.is_some() && !older.failed,
                    request_in_flight: older.loading,
                    already_prefetched: older.prefetched_cursor == older.cursor,
                }) {
                    if let Some(cursor) = older.cursor {
                        older.prefetched_cursor = Some(cursor);
                        worker.prefetch_older(cursor);
                    }
                }
                if should_load_older(
                    true,
                    scroll_offset > 0,
                    transcript_window.start(),
                    app.core.visible_top(),
                    viewport_rows,
                    older.cursor.is_some() && !older.failed,
                    older.loading,
                ) {
                    if let Some(cursor) = older.cursor {
                        older.loading = true;
                        if !worker.load_older(cursor) {
                            // No worker means no reply. Clear the shared
                            // one-read latch and stop the trigger from
                            // re-firing every frame; the worker failure path
                            // has already surfaced the session-level error.
                            older.loading = false;
                            older.failed = true;
                        }
                    }
                }
            }
            ui_heartbeat.beat(UI_PHASE_RENDER);
            input_trace.frames += 1;
            // A live subagent view must follow the focused run's streaming
            // transcript: rebuild the arm once per frame while it is on
            // screen (a parent-side install path would never see the child's
            // messages, which live on the plugin's activity board).
            if !matches!(app.agent_view, crate::app::AgentView::Main) {
                app.sync_agent_view();
            }
            // PIR-TUI-027: keep the renderer's `3J` gate in step with the window
            // actually installed for THIS frame. The sync paths above set it on
            // install; this per-frame assignment also covers frames where the
            // window did not move but a session switch reset it, so a windowed
            // (tail-only) frame can never take a clearing repaint that erases
            // scrollback it cannot re-emit.
            app.core.set_frame_is_complete_transcript(
                app.core.windowed_viewport() || transcript_window.start() == 0,
            );
            let render_trace = crate::search_trace::Timer::new();
            app.core.render();
            render_trace.log(
                "render",
                &[
                    ("frame", app.core.frame_buffer_length() as u128),
                    ("windowed", app.core.windowed_viewport() as u128),
                    ("offset", app.core.scroll_offset() as u128),
                ],
            );
            // No `stdout().flush()` here: `TuiCore::render` enqueues the frame
            // on `pir-tui-writer`, which writes AND flushes it on its own
            // thread. Flushing process stdout from the UI thread would take
            // the same global stdout lock the writer holds during a blocked
            // console write, freezing input/render behind a stalled sink.
            ui_heartbeat.beat(UI_PHASE_IDLE);
            dirty = false;
            // DIRTY2: a frame that hit its row budget left the remaining
            // block ids in `core.pending_dirty`/`deferred_blocks`. Keep the
            // loop dirty so the next pass (at the 16 ms deadline) paints
            // them; component state is already the latest, so nothing is
            // lost if the next pass is delayed by input.
            if app.core.has_pending_dirty() {
                dirty = true;
            }
            // A writer drop can happen while THIS frame is being enqueued
            // (the queue fills between the epoch check at render start and
            // the enqueue at its end). The frame on the wire may then be a
            // diff against a chunk that never reached the screen, so keep the
            // frame dirty: the next pass paints one self-contained keyframe.
            if app.core.needs_keyframe() {
                dirty = true;
            }
            // PIR-TUI-027: the materialized window extends ONE chunk per
            // frame, and a frame only happens while `dirty`. A scroll that
            // lands far above the band (Ctrl+Home targets the earliest
            // content) therefore extended one chunk and then sat still, so
            // the oldest entries stayed unreachable until the user pressed
            // the key again. Keep the loop dirty while the scrolled view is
            // still within load-ahead distance of the band top, entries
            // remain above it, AND the last frame actually moved the band: a
            // band that cannot extend (already over `TRANSCRIPT_WINDOW_MAX_BYTES`
            // at the top of the transcript) must go idle, otherwise this is a
            // permanent self-driving repaint loop (measured 98% CPU and a 19 MB
            // write log while the screen was not changing).
            if app.core.windowed_viewport()
                && app.core.scroll_offset() > 0
                && transcript_window.start() < window_start_at_frame_start
            {
                let viewport_rows = app
                    .core
                    .rows()
                    .max(1)
                    .saturating_sub(app.core.dock_height())
                    .max(1);
                if transcript_window.start() > 0
                    && app.core.visible_top() <= viewport_rows.saturating_mul(2).max(1)
                {
                    dirty = true;
                }
            }
            if search_walk_check {
                // The frame that materialized a walked page is painted: the
                // BAND search is the authority (the probe only decided to
                // materialize). A found match selects and reveals; a probe
                // the band render disagrees with resumes the walk.
                search_walk_check = false;
                let dock_h = app.dock_height.load(std::sync::atomic::Ordering::Relaxed);
                let mut alt = app
                    .alt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                altscreen_search::finish_search_walk_check(&mut app.core, &mut alt, dock_h);
                // Either the reveal moved the viewport (repaint it) or the
                // walk resumed and wants its next step next frame.
                dirty = true;
            }
            if timing_first_frame {
                timing_first_frame = false;
                timings.time("tui.firstFrame");
            }
        }
        input_trace.maybe_report(
            &app.editor,
            printable_burst.blocked_by(),
            worker_wake.signal_count(),
        );
        // `ctx.shutdown()`: leave through the normal teardown once no prompt
        // run is in flight (upstream `checkShutdownRequested` at
        // `agent_settled`; the idle path shuts down immediately). The run
        // that was streaming when the request arrived has settled by the
        // time the worker clears its streaming flag, so it is never
        // cancelled.
        if app.shutdown_requested && !worker.is_streaming() {
            break;
        }
        // A termination signal (SIGTERM/SIGHUP/SIGINT) ends the loop through
        // the same teardown as a quit: restoring the terminal here is what
        // makes `kill` leave a usable shell behind. Checked once per tick; the
        // handler only stores the number.
        if termination_requested() {
            break;
        }
    }

    // The session stretch (first frame → quit) is not a startup phase: reset
    // the clock so `tui.cleanup` measures the teardown alone.
    timings.mark();
    // Close the worker's command channel FIRST: its teardown
    // (`session.shutdown()` → plugin `on_shutdown` + mcp child processes)
    // then overlaps the terminal cleanup below instead of serializing
    // behind it.
    let shutdown_started = Instant::now();
    worker.begin_shutdown();
    cleanup(&mut app)?;
    timings.time("tui.cleanup");
    // Happy path already restored the terminal; the guard must not emit a
    // second restore sequence (duplicate `ESC[?2004l` on exit).
    _terminal_restore.disarm();
    // Wait — bounded — for the worker teardown so the process does not exit
    // out from under it. The wait spends the REMAINING budget of the shared
    // 3s bound (3s covers the worker's own 2s-bounded `session.shutdown()`
    // plus the prompt-task abort/await sliver); a stuck plugin cannot hang
    // the exit. `tui.workerShutdown` therefore measures only the leftover
    // wait.
    worker.wait_done(std::time::Duration::from_secs(3).saturating_sub(shutdown_started.elapsed()));
    timings.time("tui.workerShutdown");
    // Drop the process-global UI registrations this run installed: the
    // extension command provider holds the run's `ExtensionHandle` (keeping
    // the JS runtime alive past teardown) and the theme listener closes over
    // this run's dirty flag. A second `pir::tui::run()` in the same process
    // must start from a clean slate, never serve the dead handle.
    crate::autocomplete::register_extension_command_provider(None);
    crate::theme::clear_theme_change_listener();
    crate::clipboard::set_osc52_sink(None);
    timings.print_to_stderr_titled("Startup Timings: tui");
    // E7: a termination signal exits with 128+signal AFTER the normal
    // teardown ran, so the terminal is restored and the worker is joined
    // before the process reports the kill. A clean quit stays code 0.
    if let Some(code) = termination_exit_code() {
        std::process::exit(code);
    }
    Ok(())
}

/// Install due partial tool renders — the per-drain-batch flush of
/// [`ToolRenderThrottle`], called ONCE after the notification drain and before
/// the stale-Raw pass.
///
/// Each parked payload goes through the same [`install_tool_render`] body the
/// immediate path uses, so the digest gate still applies: a payload whose
/// rendered lines would be identical to the block already on screen (e.g. a
/// snapshot that repeats the last flushed one) is dropped without touching the
/// renderer.
///
/// At most [`TOOL_RENDER_FLUSH_BUDGET`] payloads are installed per call: one
/// renderer run costs up to the 2 s callback deadline, and installing every
/// due call of a wide (up to 8-call) burst here froze the TUI thread for ~16 s
/// without a heartbeat. The leftovers stay due (their throttle window already
/// closed), so [`ToolRenderThrottle::next_due_in`] reports `Some(0)` and the
/// loop flushes the next slice immediately after painting the frame. Every
/// install beats the UI heartbeat, so the watchdog sees progress between the
/// renderer runs.
/// Returns whether any transcript entry changed (the caller marks the frame
/// dirty).
// The eight parameters are the four per-call caches the install path mutates,
// the inputs key it records, the throttle, the heartbeat and the clock — the
// same set the immediate path in the drain uses. Bundling them would only move
// the list to a one-call-site struct.
#[allow(clippy::too_many_arguments)]
fn flush_tool_renders(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    tool_entries: &mut std::collections::HashMap<String, usize>,
    tool_render_digests: &mut ToolRenderDigests,
    throttle: &mut ToolRenderThrottle<ToolRenderPayload>,
    partial_render_inputs: &mut Option<(usize, bool, u64)>,
    ui_heartbeat: &UiHeartbeat,
    now: Instant,
) -> bool {
    let due = throttle.take_due_limited(now, TOOL_RENDER_FLUSH_BUDGET);
    if due.is_empty() {
        return false;
    }
    let mut changed = false;
    for (call_id, payload) in due {
        // One renderer run can hold this thread for its full 2 s callback
        // deadline: beat before each install so the watchdog measures the
        // renderer, not a freeze that started several installs ago.
        ui_heartbeat.beat(UI_PHASE_EXTENSION_RENDER);
        if install_tool_render(app, entries, tool_entries, tool_render_digests, payload) {
            changed = true;
        }
        // The window measures render-to-render: open the next one from this
        // flush's completion whether the renderer ran or the digest gate
        // kept the visible block (both leave the screen in sync with the
        // payload).
        throttle.note_rendered(&call_id, Instant::now());
    }
    *partial_render_inputs = Some((
        app.core.columns(),
        app.tools_expanded.load(Ordering::SeqCst),
        app.renderer_defs_generation,
    ));
    changed
}

/// Upstream `app.suspend` (ctrl+z → `handleCtrlZ`): restore the terminal,
/// SIGTSTP the process group, and rebuild the TUI surface on SIGCONT. On
/// Windows upstream shows a status message and does nothing (no job-control
/// equivalent) — pir mirrors that (Unix-only body).
#[cfg(unix)]
pub(crate) fn suspend_to_background(app: &mut App) {
    use crossterm::ExecutableCommand;
    // FIX-B18: `Terminal::write` only queues the frame; the `pir-tui-writer`
    // thread owns the actual stdout write. Drain the queue before the
    // synchronous leave sequence, or a queued frame can land on the main
    // screen after `LeaveAlternateScreen` and leave an ANSI residue.
    let _ = app
        .core
        .terminal()
        .flush_bounded(Duration::from_millis(100));
    let _ = disable_raw_mode();
    let mut out = std::io::stdout();
    let _ = out.execute(DisableMouseCapture);
    let _ = out.execute(LeaveAlternateScreen);
    // Send SIGTSTP to the process group (upstream `process.kill(0, …)`);
    // this call only returns after SIGCONT resumed the process.
    // SAFETY: `raise` takes no pointers, is async-signal-safe, and only targets
    // the calling thread of this process; the terminal has already been
    // restored above, so suspending here cannot leave the tty in raw mode. The
    // return value is intentionally ignored — a failed raise leaves the TUI
    // running, which is the same state as before the chord.
    #[expect(
        unsafe_code,
        reason = "libc::raise(SIGTSTP) suspends the current process"
    )]
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    // Resumed: rebuild the surface (upstream SIGCONT → ui.start() +
    // requestRender(true)); the next render is a full repaint.
    let _ = enable_raw_mode();
    let mut out = std::io::stdout();
    if app.fullscreen {
        let _ = out.execute(EnterAlternateScreen);
        let _ = out.execute(EnableMouseCapture);
    }
    app.core.invalidate_frame();
    app.core.set_scroll_offset(0);
}

#[cfg(test)]
mod input_overflow_tests {
    use super::*;

    fn keys(count: usize, ch: char) -> Vec<Event> {
        (0..count)
            .map(|_| {
                Event::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    crossterm::event::KeyModifiers::NONE,
                ))
            })
            .collect()
    }

    /// A paste storm must lose the OLDEST queued events, never the newest:
    /// the tail is what the user is typing (the old backpressure left records
    /// in the OS console buffer, whose overflow drops the newest instead).
    #[test]
    fn a_full_queue_keeps_the_newest_events() {
        let mut trace = InputLoopTrace::new();
        let mut pending = VecDeque::new();
        push_pending_input(
            &mut pending,
            keys(PENDING_INPUT_MAX_EVENTS, 'a'),
            &mut trace,
        );
        assert_eq!(pending.len(), PENDING_INPUT_MAX_EVENTS);
        push_pending_input(&mut pending, keys(3, 'z'), &mut trace);
        assert_eq!(pending.len(), PENDING_INPUT_MAX_EVENTS);
        assert!(matches!(
            pending.back(),
            Some(Event::Key(key)) if key.code == crossterm::event::KeyCode::Char('z')
        ));
        assert!(trace.dropped_input >= 3, "drop is counted for the trace");
    }

    /// A single burst larger than the cap keeps its tail, not its head.
    #[test]
    fn an_oversized_burst_keeps_its_tail() {
        let mut trace = InputLoopTrace::new();
        let mut pending = VecDeque::new();
        push_pending_input(
            &mut pending,
            keys(PENDING_INPUT_MAX_EVENTS + 5, 'q'),
            &mut trace,
        );
        assert_eq!(pending.len(), PENDING_INPUT_MAX_EVENTS);
        assert!(trace.dropped_input >= 5);
    }
}
