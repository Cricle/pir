use super::*;

// Engine-owned compaction adapters (the print re-export was removed): print
// resolves them from their single definition.
use crate::agent_session::{settings_compaction_config, threshold_model_for};

/// [`run_print`] with an explicit working directory and pre-built model
/// environment.
///
/// The CLI uses the public wrapper (cwd + `load_pi_environment`); integration
/// tests use this entry point to run the REAL `run_print` pipeline against a
/// deterministic provider registry, so the hook wiring (preamble lifecycle,
/// settle re-projection, actionable notifications) is exercised end to end
/// instead of through individual seams. `#[doc(hidden)]` keeps it out of the
/// stable facade.
#[doc(hidden)]
pub async fn run_print_with_environment(
    options: PrintOptions,
    config: &crate::config::Config,
    extension_paths: &[PathBuf],
    cwd: PathBuf,
    environment: crate::ai::providers::PiEnvironment,
) -> crate::Result<PrintOutcome> {
    let cwd_text = cwd.to_string_lossy().into_owned();

    // Termination handlers (upstream print-mode.ts registerSignalHandlers):
    // the process exits with the conventional codes instead of dying mid-write
    // — SIGTERM→143, SIGHUP→129 and SIGINT→130 on Unix; on Windows the console
    // control events map onto the same codes (close/break→143 = SIGTERM
    // analog, Ctrl+C→130 = SIGINT abort analog). Unlike upstream, the handler
    // first aborts the in-flight run: the shell tools observe the cancel and
    // synchronously kill their process trees (so `pir -p` does not orphan a
    // foreground command the harness just stopped waiting for), and the
    // per-message persistence sink (see `persist_message` below) keeps
    // everything already streamed. `run_active` bounds the graceful window.
    //
    // This signal is SEPARATE from the per-prompt run signal below: a process
    // termination owns the exit code, while an extension's `ctx.abort()` only
    // cancels the current run (normal settle/drain/`agent_settled`, then the
    // next positional prompt).
    let termination = PrintTermination::new();
    let run_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    install_signal_handlers(Arc::clone(&termination), Arc::clone(&run_active));

    // An abort requested while the host is still starting (`session_start`)
    // has no live run yet. Like AgentSession's pre-start run-abort request, it
    // applies to the first prompt that actually starts a run; later prompts
    // get a fresh signal after `clear_abort`.
    let mut startup_abort = Some(pir_ai_types::AbortSignal::new());

    // Session storage per the resolved plan (JSONL only), opened BEFORE model
    // resolution so a resumed branch's recorded model/thinking can participate
    // in `find_initial_model` (PIR-BIN-032). The manager lives behind a shared
    // handle: per-message persistence (LoopOptions `persist_message`) and the
    // compaction hook both append to it DURING the run, so a mid-run crash or
    // termination signal loses nothing already streamed (upstream persists per
    // `message_end` too, agent-session.ts:1144-1163).
    let mut session = open_session_manager(
        &options.session,
        &cwd_text,
        std::path::Path::new(&config.session_dir),
    )?;
    // Upstream `assertSessionCwdExists` (session-cwd.ts:54-59): the text print
    // host is headless, so a stored session cwd that no longer exists is a hard
    // error (the interactive host may instead offer to continue in the current
    // cwd).
    if let Some(session) = &session {
        if let Some(issue) = session.missing_session_cwd() {
            return Err(anyhow::anyhow!(issue.error_message(&cwd_text)));
        }
    }
    if let (Some(session), Some(name)) = (session.as_mut(), options.session_name.as_deref()) {
        session.set_session_name(Some(name))?;
    }

    // Run diagnostics (crate::diagnostics): the collector is fed from the
    // event handler built below (the layer that already consumes the loop's
    // stream), enabled by the existing `PI_TIMING=1` gate. It stays inert —
    // one bool check per event — otherwise.
    let run_diagnostics = Arc::new(crate::diagnostics::RunDiagnosticsCollector::new(
        crate::config::timings::timing_enabled(),
    ));

    // Model environment + settings (upstream `ModelRuntime` + SettingsManager).
    // The caller supplies it: `run_print` loads it from the real agent dir;
    // `run_print_with_environment` lets tests inject a deterministic registry.
    let settings = &environment.settings;
    let has_auth =
        |provider: &str| crate::ai::providers::has_configured_auth(provider, &environment.api_keys);

    // Model scope (upstream main.ts:813): a present `--models` replaces the
    // settings `enabledModels` list — including an explicit empty value, which
    // yields an empty scope instead of falling back to the settings.
    // The initial model then follows upstream `findInitialModel`: CLI
    // --provider/--model first, then the first scoped model, then the
    // settings defaults (with auth), then the first available model with auth.
    let scoped_patterns = crate::coding_agent::overrides::effective_model_patterns(
        options.model_patterns.as_deref(),
        settings.enabled_models.as_deref(),
    );
    let (scoped_models, diagnostics) = crate::ai::providers::resolution::resolve_model_scope(
        &scoped_patterns,
        &environment.models,
    );
    for diagnostic in &diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    let empty_model_thinking_levels = std::collections::BTreeMap::new();
    use crate::ai::providers::resolution::{find_initial_model, InitialModelOptions};
    // Upstream main.ts:831-839: an inline key must be scoped to an explicitly
    // chosen model; silently applying it to the settings default could send
    // the credential to the wrong provider.
    if options.api_key_override.is_some()
        && options.cli_model.is_none()
        && options.cli_provider.is_none()
        && options.model_patterns.is_none()
    {
        return Err(anyhow::anyhow!(
            "--api-key requires a model to be specified via --model, --provider/--model, or --models"
        ));
    }
    // A resumed branch continues on its recorded model/thinking unless the
    // CLI chose one (upstream `createAgentSession` on attach; TUI/SDK do the
    // same through `get_session_context_settings`). PIR-BIN-032: print used to
    // resolve only CLI/settings, silently switching a resumed session back to
    // the defaults.
    let recorded_selection = session
        .as_ref()
        .map(crate::session_manager::recorded_settings::recorded_session_settings);
    let (effective_provider, effective_model) =
        if options.cli_provider.is_none() && options.cli_model.is_none() {
            match recorded_selection
                .as_ref()
                .and_then(|recorded| recorded.model.clone())
            {
                Some((provider, model)) => (Some(provider), Some(model)),
                None => (None, None),
            }
        } else {
            (options.cli_provider.clone(), options.cli_model.clone())
        };
    let effective_thinking = options.cli_thinking.or_else(|| {
        recorded_selection
            .as_ref()
            .and_then(|recorded| recorded.thinking)
    });
    let initial = match find_initial_model(InitialModelOptions {
        cli_provider: effective_provider.as_deref(),
        cli_model: effective_model.as_deref(),
        cli_thinking: effective_thinking,
        scoped_models: &scoped_models,
        is_continuing: options.is_continuing,
        default_provider: settings.default_provider.as_deref(),
        default_model_id: settings.default_model.as_deref(),
        // `defaultThinkingLevel` is used verbatim, including `off`
        // (model-resolver.ts:571/584-585; PIR-BIN-034).
        default_thinking_level: settings.default_thinking_level,
        model_thinking_levels: settings
            .model_thinking_levels
            .as_ref()
            .unwrap_or(&empty_model_thinking_levels),
        models: &environment.models,
        has_auth: &has_auth,
        // An inline `--api-key` goes to whichever provider the model selects,
        // so it must not break ties by stored credentials.
        inline_api_key: options.api_key_override.is_some(),
    }) {
        Ok(initial) => initial,
        // An extension provider only exists after the JS factories run. When
        // extensions are present, defer the missing-model error until the
        // merged registry (environment + plugin definitions) is resolved
        // below; otherwise keep the historical immediate failure.
        Err(_error) if !extension_paths.is_empty() => {
            // Defer the diagnostic: an extension provider may still resolve
            // below. Printing here duplicated the final error for a genuinely
            // missing `--model` (A27-F10: `pir: ...` followed by `Error: ...`).
            crate::ai::providers::resolution::InitialModelResult {
                model: None,
                thinking_level: crate::ai::providers::resolution::DEFAULT_THINKING_LEVEL,
                fallback_message: None,
            }
        }
        Err(error) => return Err(anyhow::anyhow!(error)),
    };
    // Chat-only, last-applied per-model overrides from models.json are
    // already merged into the environment model list.
    let initial_model_missing = initial.model.is_none();
    let mut model = match initial.model {
        Some(model) => model,
        None if !extension_paths.is_empty() => {
            // Provisional model for the extension load: a factory that reads
            // `pi.model` gets the CLI/settings selection, and the real
            // resolution runs after the plugin providers are merged.
            let provider = options
                .cli_provider
                .clone()
                .or_else(|| settings.default_provider.clone())
                .unwrap_or_else(|| "plugin".to_owned());
            let id = options
                .cli_model
                .clone()
                .or_else(|| settings.default_model.clone())
                .unwrap_or_else(|| "pending".to_owned());
            crate::ai::providers::construction::model(
                crate::ai::providers::construction::ModelSpec {
                    provider: &provider,
                    id: &id,
                    name: &id,
                    api: "openai-completions",
                    base_url: "",
                    context_window: 128_000,
                    max_tokens: 4_096,
                    input: vec!["text"],
                },
            )
        }
        None => {
            let message = no_model_message();
            if options.mode == OutputMode::Json {
                // The failure is reported IN-BAND (the terminal message event
                // carries `stopReason: "error"` + `errorMessage`, the shape a
                // JSON consumer reads) AND in the process exit status: a
                // missing provider is an invocation failure, and a CI job
                // running `--mode json` must fail like upstream's exit-1
                // path. Both surfaces are required — the event stream alone
                // reads as a successful empty run to an exit-code check.
                crate::coding_agent::json::print_event(
                    &crate::agent::agent_loop::AgentEvent::TurnEnd {
                        turn: 0,
                        message: std::sync::Arc::new(terminal_error_message(&message)),
                        // Synthetic terminal turn: no tools ran.
                        tool_results: std::sync::Arc::from([]),
                    },
                );
                return Ok(PrintOutcome {
                    text: String::new(),
                    emit_stdout_line: false,
                    exit_code: TERMINAL_ERROR_EXIT_CODE,
                    unverified: false,
                });
            }
            return Err(anyhow::anyhow!(message));
        }
    };
    // Starting thinking level, upstream `buildSessionOptions` (main.ts:465-523)
    // → `createAgentSession` (sdk.ts:250-278): an explicit CLI level
    // (`--thinking`, else the `--model` pattern's `:level` suffix — parsed by
    // the same resolver `find_initial_model` uses, so the grammar stays
    // single-sourced), else the first scoped model's `:level` suffix, then the
    // per-model `modelThinkingLevels` override, then `defaultThinkingLevel`
    // (including `off`), then the shared `DEFAULT_THINKING_LEVEL`.
    // `find_initial_model` folds most of this chain into its
    // `initial.thinking_level`, but its CLI-args and first-available fallbacks
    // hard-code the shared default instead of consulting settings — resolving
    // through the shared helper keeps exactly one policy, the one the
    // interactive host applies.
    let mut thinking_level = {
        // PIR-BIN-078: `--thinking` is applied by upstream UNCONDITIONALLY
        // (`main.ts:522-524`: `if (parsed.thinking) options.thinkingLevel =
        // parsed.thinking`), so it must win over every model arm — including
        // the no-`--model` arm, where the old shape fell through to `None` and
        // let the settings default (or the shared `medium`) win while the same
        // flag with `--model` did apply. The model arm only refines the
        // PREFIX when the flag is absent (its `:level` suffix).
        let pattern_thinking = match effective_model.as_deref() {
            Some(pattern) => {
                // Same resolver call as `find_initial_model`: `--model`
                // without `--provider` still contributes its `:level` suffix,
                // and an explicit `--thinking` keeps a custom model id's
                // suffix intact.
                let (_, pattern_thinking, _) =
                    crate::ai::providers::resolution::resolve_cli_model_with_auth(
                        effective_provider.as_deref(),
                        pattern,
                        &environment.models,
                        &has_auth,
                        options.api_key_override.is_some(),
                        effective_thinking,
                    )
                    .map_err(anyhow::Error::msg)?;
                pattern_thinking
            }
            // No CLI model: the first scoped model's suffix is the explicit
            // source (skipped when continuing/resuming, like the model choice).
            None if !scoped_models.is_empty() && !options.is_continuing => {
                scoped_models[0].thinking_level
            }
            None => None,
        };
        let explicit = effective_thinking.or(pattern_thinking);
        let per_model = settings.model_thinking_levels.as_ref().and_then(|levels| {
            levels
                .get(&format!("{}/{}", model.provider, model.id))
                .copied()
        });
        // PIR-BIN-074: clamp to the model's supported ladder HERE, where the
        // level is RESOLVED (upstream clamps at `createAgentSession`, sdk.ts:264
        // — pir's print host drives the loop directly, so this resolution is
        // its session creation). One clamp, and every consumer of
        // `thinking_level` below (`LoopDeps::thinking_level`, the baked
        // `StreamOptions.reasoning`, the compaction/navigate summarizers, the
        // session env, the recorded assistant `thinkingLevel`) sees the value
        // the provider will actually receive.
        crate::agent_session::resolve_starting_thinking_level_for_model(
            &model,
            explicit,
            per_model,
            settings.default_thinking_level,
        )
    };
    if let Some(message) = &initial.fallback_message {
        eprintln!("pir: {message}");
    }
    let mut api_key = options
        .api_key_override
        .clone()
        .or_else(|| environment.api_keys.get(&model.provider).cloned());

    // Upstream `createAgentSession` records a NEW session's startup state
    // before the first message (sdk.ts:437-450): `model_change` then
    // `thinking_level_change` — after `--name`'s `session_info` row, exactly
    // like main.ts's order. A resumed transcript is untouched.
    if let Some(session) = session.as_mut() {
        session.append_startup_state(&model.provider, &model.id, thinking_level.wire_key())?;
    }
    let session: SharedSession = Arc::new(tokio::sync::Mutex::new(session));

    // Extensions first so `session_start`-registered tools appear in the
    // prompt's tools section. The print host resolves the model environment
    // before loading, so push that catalog onto the runtime pre-load: a
    // factory that resolves a model synchronously during load must see it.
    // Only file-backed (JS) extensions can run such a factory; a builtin-only
    // plan never starts QuickJS, so building the 1,700-model catalog there is
    // pure startup cost (~50-90 ms at debug opt-level 0, measured in
    // logs/lane-cold-start/REPORT.md).
    let (_, file_extension_paths) = crate::plugins::partition_paths(extension_paths);
    let model_catalog = (!file_extension_paths.is_empty())
        .then(|| crate::agent_session::ModelCatalog::from_registry(&environment.registry));
    let extensions = crate::agent_session::load_extension_runtime_with_catalog(
        extension_paths,
        ExtensionConfig {
            cwd: cwd.clone(),
            // JSON mode must not let extension stdout inject raw bytes into
            // the JSONL frame stream; reuse the protocol-safe routing. The
            // CLI's validation/bootstrap config derives the same label from
            // this method, so the parked runtime is accepted by this host.
            mode: options.mode.extension_mode().to_string(),
            has_ui: false,
            model: Some(model.id.clone()),
            session_id: None,
            system_prompt: String::new(),
            is_idle: true,
            limits: None,
            allow_process_exit: false,
            agent_dir: None,
        },
        model_catalog.as_ref(),
    )
    .await;

    let mut registry = ToolRegistry::new();
    crate::coding_agent::tools::register_core_tools(&mut registry);
    let mut prompt_text = options.prompt.clone();
    // Opt-in breakpoint continuation (A1+A2): on an explicit resume with no
    // new prompt, inject a synthetic "continue" turn so the existing loop
    // re-runs with the full replayed history (including any approved plan).
    // The leaf's stop reason only selects the wording; either way a bare
    // `--resume` with no prompt must never run an empty-string turn. This must
    // stay in lockstep with run_mode.rs, which relaxes the "prompt required"
    // check under the same (is_continuing && switch) condition.
    if options.is_continuing && prompt_text.trim().is_empty() && resume_on_error_enabled() {
        let tail_is_error = session
            .lock()
            .await
            .as_ref()
            .is_some_and(session_tail_is_error);
        prompt_text = if tail_is_error {
            RESUME_ON_ERROR_PROMPT.to_owned()
        } else {
            RESUME_CONTINUATION_PROMPT.to_owned()
        };
    }
    // The unified plugin host is built BEFORE `session_start`: the event is
    // dispatched through the host's ordered list, so its native plugins
    // observe the same startup event the JS face does (the JS adapter is
    // dispatched once, at its list position). It sources the MCP reach wait
    // hook below and owns the builtin plugin lifecycle for the run.
    let plugins = print_plugin_host(extensions.as_ref());
    // The session-event sinks exist before `session_start`: an extension that
    // appends an entry from its handler must produce the same `entry_appended`
    // frame as one appended later. Upstream `print-mode.ts:82-85` subscribes
    // before `bindExtensions` for exactly this reason; constructing the sink
    // after the dispatch below (as print did) dropped those frames from
    // `--mode json`.
    let print_session_events = print_session_event_sink(options.mode, plugins.as_ref());
    // The JSON stdout writer alone, without the plugin bridge: the settle
    // frame below must reach stdout but NOT the plugin faces a second time
    // (`dispatch_print_agent_settled` is print's direct settle dispatch; the
    // bridge forwards `agent_settled` too when it is handed the event, which
    // would run an extension's handler twice per run).
    let print_json_events = (options.mode == OutputMode::Json).then(json_session_event_sink);
    // Bind the durable session identity before `session_start`: native
    // builtins (the `mode` plugin) persist sidecars next to the session file
    // and read the path through `ctx.session()`. Without this bind a headless
    // `/mode plan` approval only lived in memory, so `pir foreman approve`
    // had no journal to resolve.
    //
    // The same service carries the entry snapshot (`set_entries` below): the
    // interactive host answers `SessionService::entries()` from the snapshot
    // it retains, and the `mode` builtin's verification gate fails closed on
    // `None`. A storage-less `--check` run therefore settled UNVERIFIED even
    // after the model ran the declared command.
    let mut print_session_service: Option<Arc<PrintSessionService>> = None;
    if let Some(host) = plugins.as_deref() {
        let (session_id, session_path) = {
            let guard = session.lock().await;
            match guard.as_ref() {
                Some(session) => (
                    Some(session.id().to_owned()),
                    session.session_file().map(|path| path.to_path_buf()),
                ),
                None => (None, None),
            }
        };
        let service = Arc::new(PrintSessionService::new(
            session_id,
            session_path,
            cwd.clone(),
        ));
        print_session_service = Some(Arc::clone(&service));
        host.bind_context(
            PluginServices::new()
                .with_session(service)
                .with_status(Arc::new(
                    crate::coding_agent::print_services::PrintStatusService::new(),
                ))
                .build(),
        );
    }
    // Actionable notifications queued by `session_start` handlers (an idle
    // `pi.sendMessage` is a setup message for the first prompt; appendEntry /
    // setSessionName apply immediately). Print has no `AgentSession` drain, so
    // the host's own queue is consumed here.
    let mut pending_startup_messages: Vec<Message> = Vec::new();
    if let Some(runtime) = &extensions {
        // Mirror the AgentSession extension lifecycle for this host: one
        // `session_start` before the first prompt, then the input transform,
        // then the tool merge (session_start handlers may register tools).
        if let Some(host) = plugins.as_deref() {
            dispatch_print_session_start(host, "startup").await;
        } else {
            let mut payload = serde_json::json!({ "type": "session_start", "reason": "startup" });
            if let Err(error) = runtime.emit("session_start", &mut payload).await {
                eprintln!("[ext] session_start dispatch failed: {error}");
            }
        }
        pending_startup_messages = drain_print_extension_notifications(
            plugins.as_ref(),
            Some(runtime),
            &session,
            PrintNotificationPhase::RunStart,
            startup_abort.as_ref(),
            print_session_events.as_ref(),
        )
        .await;
        // `input` runs per positional prompt inside the prompt loop (every
        // prompt must pass through the transform, not only the first).
        crate::agent::tool_execution::merge_extension_tools(&mut registry, runtime);
    }
    // PIR-BIN-122: the `mode` builtin is the only owner of the `--check`
    // verification floor — it consumes the CLI's `PIR_CHECK` handoff and arms
    // the contract at the next prompt boundary. If the handoff is still
    // UNCONSUMED after `session_start`, no mode plugin ran (the plan excluded
    // it, a non-replaceable extension replaced it, or this build has no plugin
    // at all), so the declared check would be silently ignored and this host
    // would report success. Fail loudly instead: a caller must never read
    // "claimed done" as "verified done". The CLI refuses the common flag
    // combinations earlier with the same message; this is the host-level
    // backstop for every other composition. `check_handoff_pending` reads the
    // one-shot handoff (the variable itself is never mutated: that would race
    // other threads' environment reads).
    if crate::check_handoff::check_handoff_pending() {
        return Err(anyhow::anyhow!(
            "--check requires the `mode` builtin, which owns the verification floor, but this \
             run's plugin host did not load it: the declared check could never run and the run \
             would report success. Load it explicitly with `-e builtin:mode`, or drop \
             `--no-extensions` / remove `mode` from `disabledBuiltinExtensions`."
        ));
    }
    // P2-06: apply `pi.registerProvider`/`pi.registerVirtualModel` definitions
    // to the print host's provider registry, then re-resolve the model against
    // the merged catalog. `session_start` handlers may have registered a
    // provider above; factory-time registrations are already in the snapshot
    // the host was built from. Without this pass print (and `--mode json`)
    // silently ignored both, while TUI/RPC/SDK saw them.
    if let Some(host) = plugins.as_deref() {
        let plugin_has_provider_defs = !host.registry().provider_defs().is_empty()
            || !host.registry().virtual_model_defs().is_empty();
        if plugin_has_provider_defs {
            sync_print_plugin_providers(host, &environment.registry);
            let merged_models = environment.registry.get_models();
            let (merged_scoped, _) = crate::ai::providers::resolution::resolve_model_scope(
                &scoped_patterns,
                &merged_models,
            );
            let merged_initial = find_initial_model(InitialModelOptions {
                cli_provider: effective_provider.as_deref(),
                cli_model: effective_model.as_deref(),
                cli_thinking: effective_thinking,
                scoped_models: &merged_scoped,
                is_continuing: options.is_continuing,
                default_provider: settings.default_provider.as_deref(),
                default_model_id: settings.default_model.as_deref(),
                default_thinking_level: settings.default_thinking_level,
                model_thinking_levels: settings
                    .model_thinking_levels
                    .as_ref()
                    .unwrap_or(&empty_model_thinking_levels),
                models: &merged_models,
                has_auth: &has_auth,
                inline_api_key: options.api_key_override.is_some(),
            })
            .map_err(anyhow::Error::msg)?;
            match merged_initial.model {
                Some(merged_model) => {
                    if initial_model_missing
                        || merged_model.provider != model.provider
                        || merged_model.id != model.id
                    {
                        // PIR-BIN-074/078: this arm REPLACES the level with the
                        // merged catalog's resolution, so it must carry the
                        // same rules as the main resolution above: the CLI
                        // flag applies unconditionally (`find_initial_model`
                        // only folds it in its `--model` arm, so a no-`--model`
                        // run would otherwise lose it again), and the result
                        // is clamped to the MERGED model's supported ladder.
                        let resolved =
                            crate::agent_session::clamp_starting_thinking_level_for_model(
                                &merged_model,
                                options
                                    .cli_thinking
                                    .unwrap_or(merged_initial.thinking_level),
                            );
                        model = merged_model;
                        thinking_level = resolved;
                        api_key = options
                            .api_key_override
                            .clone()
                            .or_else(|| environment.api_keys.get(&model.provider).cloned());
                    }
                }
                None if initial_model_missing => {
                    let message = no_model_message();
                    if options.mode == OutputMode::Json {
                        // In-band terminal error frame PLUS the nonzero exit:
                        // a plugin plan that registered no provider is the
                        // same invocation failure as an empty catalog (see
                        // the first no-model branch).
                        crate::coding_agent::json::print_event(
                            &crate::agent::agent_loop::AgentEvent::TurnEnd {
                                turn: 0,
                                message: std::sync::Arc::new(terminal_error_message(&message)),
                                tool_results: std::sync::Arc::from([]),
                            },
                        );
                        return Ok(PrintOutcome {
                            text: String::new(),
                            emit_stdout_line: false,
                            exit_code: TERMINAL_ERROR_EXIT_CODE,
                            unverified: false,
                        });
                    }
                    return Err(anyhow::anyhow!(message));
                }
                None => {}
            }
        }
    }
    // Deferred no-model failure: extensions loaded but none registered a
    // provider, so the provisional model never became a real one. Keep the
    // historical error (and JSON-mode in-band terminal frame).
    if initial_model_missing && model.base_url.is_empty() {
        let message = no_model_message();
        if options.mode == OutputMode::Json {
            // Same contract as the two no-model branches above: the terminal
            // error frame stays in the stream, the process still reports
            // failure.
            crate::coding_agent::json::print_event(
                &crate::agent::agent_loop::AgentEvent::TurnEnd {
                    turn: 0,
                    message: std::sync::Arc::new(terminal_error_message(&message)),
                    tool_results: std::sync::Arc::from([]),
                },
            );
            return Ok(PrintOutcome {
                text: String::new(),
                emit_stdout_line: false,
                exit_code: TERMINAL_ERROR_EXIT_CODE,
                unverified: false,
            });
        }
        return Err(anyhow::anyhow!(message));
    }
    // The unified plugin host's OWN tools join the same registry: the Rust
    // builtins (`context-mode`'s nine `ctx_*` tools, `todo`,
    // `subagent`, `tool_search`, `codemode`, the MCP bridges) and the JS
    // adapter's exports, through the one merge the session host applies in
    // `AgentSession::merged_tool_registry` (`agent_session/tools.rs`).
    //
    // Without this the builtins register into the host's registry and never
    // reach a request body: print drives `agent_loop` itself instead of an
    // `AgentSession`, so no later step merges them. Measured on the first
    // request of a default full build (`scripts/perf/body_probe.py`):
    // `tools=9` — exactly the core set minus `powershell` (registered but
    // `default_active: false`) — with no `ctx_execute`/`ctx_search`/... in the
    // body even though `builtin:context-mode` is on the plan. "Think in code"
    // cannot work if the model never sees the tools.
    //
    // Precedence is the session merge's (first name wins, CORE first, then the
    // plugin list in order); the JS tools merged just above are skipped by name
    // here, so nothing is registered twice. The `setActiveTools` override
    // prunes exactly like the session host's. Driven by the HOST, not by the
    // runtime: a builtin-only plan (no JS engine, plan-only handle) still
    // registers and must still merge.
    if let Some(host) = plugins.as_deref() {
        let active_override = host.active_tools_override();
        crate::agent::tool_execution::merge_plugin_tools(
            &mut registry,
            host,
            active_override.as_deref(),
        );
    }
    // Native half of `project_trust`: the runtime loader already consulted the
    // JS face at load time (before this host existed); dispatch the event to
    // the native plugin list once. `emit_native` skips the JS adapter, so the
    // JS face is never dispatched twice.
    if let Some(host) = plugins.as_deref() {
        let cwd_display = cwd.display().to_string();
        crate::agent_session::dispatch_project_trust(None, Some(host), &cwd_display).await;
    }

    // Skills + prompt templates for this run (CLI paths, settings paths,
    // default dirs; project dirs trust-gated). `/skill:name` and `/template`
    // commands expand into the prompt (upstream `prompt()`). The startup gate
    // already resolved and pinned this run's trust, so the print host sees the
    // same extension grant/denial and `--approve`/`--no-approve` decision as
    // the run gate (`resolve_project_trust` falls back to the store/policy
    // when there is no pinned/extension/override decision).
    let trusted = crate::extensions::project_trust::resolve_project_trust(
        &cwd,
        &crate::coding_agent::context::agent_dir(),
    );
    let mut resources = crate::coding_agent::resources::DiscoveredResources::discover(
        &crate::coding_agent::resources::ResourceDiscoveryOptions {
            cwd: &cwd,
            agent_dir: &crate::coding_agent::context::agent_dir(),
            project_trusted: trusted,
            cli_skill_paths: &options.resources.skill_paths,
            cli_prompt_paths: &options.resources.prompt_paths,
            no_skills: options.resources.no_skills,
            no_prompt_templates: options.resources.no_prompt_templates,
        },
    );
    // `resources_discover` (startup): extension-contributed skill/prompt/theme
    // paths merge into the discovered base first-wins, exactly like the
    // AgentSession startup dispatch (`session_ctx::emit_resources_discover`).
    // The event fires after `session_start` (handlers may have registered
    // theirs) and before `/skill:` expansion, so a contributed skill/template
    // is usable by this invocation's first prompt.
    if let Some(host) = plugins.as_deref() {
        if let Some(paths) =
            crate::agent_session::dispatch_resources_discover_event(host, &cwd, "startup").await
        {
            let loaded = crate::extensions::resources::load_extension_resources(&cwd, &paths);
            crate::extensions::resources::merge_skills(
                &mut resources.skills,
                loaded.skills,
                &mut resources.diagnostics,
            );
            crate::extensions::resources::merge_prompt_templates(
                &mut resources.prompt_templates,
                loaded.prompt_templates,
                &mut resources.diagnostics,
            );
            if !loaded.theme_files.is_empty() {
                resources
                    .diagnostics
                    .extend(crate::extensions::resources::register_theme_files(
                        &loaded.theme_files,
                    ));
            }
            resources.diagnostics.extend(loaded.diagnostics);
        }
    }
    // Resource-load diagnostics (collisions, malformed skills/templates):
    // upstream startup-diagnostic style on stderr, once per run; never fatal.
    for diagnostic in &resources.diagnostics {
        eprintln!("pir: {diagnostic}");
    }

    // Apply the resolved tool selection (`--tools` / `--exclude-tools` /
    // `--no-tools` / `--no-builtin-tools` / `settings.defaultTools`) through
    // the shared session rule ([`print_tool_loadout`]): the selection is the
    // ACTIVE override, never a registry cap. The declared set is therefore
    // exactly the selected registered names (the same set a session declares
    // for the same selection), while every other registered tool stays in the
    // registry for `ctx.executeTool`, `tool_search` and nested calls.
    let loadout_started = crate::config::timings::start_phase();
    let performance = environment
        .settings
        .performance
        .clone()
        .unwrap_or_default()
        .with_env_profile();
    let mut loadout = match print_tool_loadout_with_profile(
        registry,
        options.settings_default_tools.as_deref(),
        &options.cli_tools,
        &options.cli_exclude_tools,
        options.no_tools,
        options.no_builtin_tools,
        performance.profile(),
    ) {
        Ok(loadout) => loadout,
        Err(error) => return Err(anyhow::anyhow!(error)),
    };
    // A default-selection print run gets the same MCP discovery activation the
    // interactive host performs through its bound plugin context. An explicit
    // selection remains authoritative and is never widened here.
    let explicit_tool_selection = crate::coding_agent::tool_selection::tool_selection_requested(
        options.settings_default_tools.as_deref(),
        &options.cli_tools,
        &options.cli_exclude_tools,
        options.no_tools,
        options.no_builtin_tools,
    );
    if !explicit_tool_selection {
        auto_activate_mcp_discovery(&mut loadout, plugins.as_deref());
    }
    // Publish the run's tool registry to the bound session service BEFORE the
    // mode contract is applied: `hidden_tool_declarations()` walks
    // `SessionService::all_tools()`, and the trait default is an empty list —
    // so without this, a normal-mode print request hid nothing and kept
    // declaring the plan-mode-only `submit_plan` (measured: 881 B of a
    // 20 268 B request). The registry holds every tool, active or not, which
    // is exactly what that hook expects.
    if let Some(service) = &print_session_service {
        service.set_tools(loadout.tool_surface());
    }
    // A stateful plugin's tool contract (the `mode` builtin's foreman/plan
    // allowlist and its lane narrowing) is applied AFTER the merge above and
    // after `merge_plugin_tools`, which prunes non-active names: widening
    // before the prune would be undone by it. The session host applies the
    // same two hooks in `AgentSession::build_tool_loadout`; without them a
    // narrowed print run entered foreman with no callable `subagent` and no
    // way to satisfy its reviewer gate.
    apply_mode_tool_contract(&mut loadout, plugins.as_deref(), !explicit_tool_selection);
    // The provider request declares only the active direct/model-only tools;
    // `codemode`/`deferred` tools stay in the (executable) registry. The
    // declared definitions carry the `prepareLoadout` results (upstream
    // `_applyToolLoadout` + `_installHiddenDeclarationsProjection`): a
    // hook-hidden name stays active/callable but its declaration is omitted —
    // codemode mode `"only"` hides the direct tools this way — and a
    // description rewrite replaces the tool's own text. The shared session
    // builder (`declared_tool_definitions`) is what makes the print model's
    // surface the interactive one, including the scheduler-owned `background`
    // argument ([`print_tool_definitions`]); the bare core builder it replaced
    // declared none.
    let tools = loadout.definitions();
    let PrintToolLoadout {
        registry,
        active,
        declared: _,
        callable,
        ..
    } = loadout;
    // The run's resolved active set, kept for the per-prompt rebuild below and
    // seeded into the tool env's override cell (see [`ToolSessionEnv`]): the
    // search builtin's baseline is the RUN's selection, not only the exposure
    // defaults, so a search never un-declares `tool_search` itself. Print
    // resolves the selection once, so the cell starts at the selection and
    // grows by `tool_search`'s additive union.
    let resolved_active: Arc<std::sync::RwLock<Option<Vec<String>>>> =
        Arc::new(std::sync::RwLock::new(Some(active.clone())));
    // One shared nested-callable handle for every prompt run of this
    // invocation (`LoopDeps::nested_callable`).
    let nested_callable = Arc::new(callable);
    // Print's loadout preparation: registry filters, active/declared
    // classification, and the Rust `prepareLoadout` hook fan-out (description
    // rewrites + hidden declarations, applied above via
    // [`PrintToolLoadout::definitions`]). JS hooks need the async runtime
    // round trip and are not routed here — logged for the same phase name the
    // session host uses.
    crate::config::timings::log_phase_once_opt(
        "loadout.first_build",
        "loadout.first_build",
        crate::config::timings::finish_phase(loadout_started),
    );

    // Context files (AGENTS.md / CLAUDE.md), upstream `loadProjectContextFiles`,
    // injected as the ordered builder's `project_context` section.
    let context_files = if options.no_context_files {
        Vec::new()
    } else {
        crate::coding_agent::context::resolve_context_files(&cwd)
    };
    // `--system-prompt` wins, then the env/file discovery chain. The flag
    // value follows upstream `resolvePromptInput` (resource-loader.ts:167-182):
    // the CLI value becomes the resource loader's `systemPromptSource`
    // (main.ts:792 → resource-loader.ts:399), and resolvePromptInput reads it
    // as a FILE whenever `existsSync(input)` holds — so a value naming an
    // existing path is read (BOM stripped) instead of used literally. The
    // judgment basis: upstream's `--system-prompt <text>` help text promises
    // plain text, but the loader's path-exists branch is unconditional for
    // both `--system-prompt` and `--append-system-prompt` (which pir already
    // resolves text-or-file). A read failure warns and falls back to the
    // literal value, like upstream.
    let tool_agent_dir = crate::coding_agent::context::agent_dir();
    let preamble_input = options
        .system_prompt_override
        .as_deref()
        .map(resolve_prompt_input);
    // Upstream `resource-loader.ts:695-706`: a CLI append source REPLACES the
    // discovered APPEND_SYSTEM.md; discovery only runs when no source was
    // supplied. The old shape stacked both (PIR-BIN-065). The shared resolver
    // owns the env-file and discovery precedence so print, RPC and the TUI can
    // never drift apart.
    let resolved_prompt = crate::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &tool_agent_dir,
        // Same run-wide decision as the resource discovery above.
        trusted,
        preamble_input,
        crate::coding_agent::overrides::resolve_append_entries(&options.append_system_prompt)?,
    )?;
    let preamble_override = resolved_prompt.preamble;
    let append = resolved_prompt.append;
    // The package asset dir is resolved once here (upstream `getPackageDir`);
    // the builder itself never reads the process environment.
    let package_dir = crate::config::env::package_dir();
    // The prompt's `selectedTools` are the ACTIVE names (upstream
    // `_rebuildSystemPrompt` → `selectedTools: validToolNames`,
    // agent-session.ts:1706-1728), not the whole registry: the skills section's
    // reader hint is resolved against this list, so a registry-wide one would
    // name a reader the selection left inactive. Before the selection stopped
    // filtering the registry, this list WAS the registry; the loadout's
    // `hiddenTools` input still omits every non-declared name, so the rendered
    // tools/rules sections stay exactly the declared set.
    //
    // The discovery inputs are captured ONCE (upstream's resource loader loads
    // them once too): [`PrintPromptCache`] renders the first build here and
    // later re-renders from these inputs only when the DECLARED set changes
    // between prompts (a `tool_search` load / MCP activation /
    // `setActiveTools`), never re-reading context files or skills. The first
    // prompt is therefore byte-identical to the previous one-shot build.
    // The `mcp_servers` section: upstream re-renders it on every
    // `before_agent_start` (`extensions/mcp/index.ts:1176-1184`) from the
    // manager's state; pir renders it here (after `session_start`, so the
    // startup discovery's outcome is visible) and refreshes it per prompt
    // through [`PrintPromptCache::set_mcp_servers`] — cheap, synchronous reads
    // of the status mirror, never a connect. `None` when MCP is off or has no
    // enabled server, which keeps the prompt byte-identical to before.
    let mcp_servers = crate::coding_agent::context::mcp_servers_prompt_section(plugins.as_deref());
    let mut prompt_cache = PrintPromptCache::new_with_mcp_servers_and_rules(
        PrintPromptCacheInputs {
            preamble_override,
            append,
            project_files: context_files,
            skills: resources.skills.clone(),
            cwd: cwd.clone(),
            package_dir,
            mcp_servers,
        },
        performance.profile() != crate::config::settings::PerformanceProfile::Efficient,
    );
    let prompt_build_started = crate::config::timings::start_phase();
    prompt_cache.sync(&registry, &active, None, &[]);
    crate::config::timings::log_phase_once_opt(
        "prompt.system_prompt_build",
        "prompt.system_prompt_build",
        crate::config::timings::finish_phase(prompt_build_started),
    );

    // The print host's background-call surface (`TOOL-BACKGROUND-SCOPE.md`):
    // one registry + delivery for the whole invocation, installed on every
    // prompt run's deps below. Built here, after the shared session and the
    // extension handle exist (both are delivery inputs), and before the first
    // run can detach anything.
    let background = PrintBackground::new(Arc::clone(&session), extensions.clone());

    // JSON mode: session header first, then one line per event. An ephemeral
    // run (`--no-session`) still gets a header line: upstream's in-memory
    // session manager carries one (main.ts `createSessionManager` →
    // `SessionManager.inMemory`), so synthesize the same
    // `{type:"session",version,id,timestamp,cwd}` shape.
    if options.mode == OutputMode::Json {
        let guard = session.lock().await;
        if let Some(session) = guard.as_ref() {
            if let Some(header) = session.header() {
                crate::coding_agent::json::print_session_header(header);
            } else {
                print_ephemeral_header(&cwd_text);
            }
        } else {
            print_ephemeral_header(&cwd_text);
        }
        // The background completion stream rides the same stdout frame stream
        // (`background_tool_end`, the RPC host's wire shape), emitted as each
        // call settles.
        background.stream_events_as_json();
    }
    // The run's event handler: JSON mode streams every event to stdout, and
    // both modes feed the diagnostics collector on the way (a no-op while
    // disabled). One handler serves every prompt of this invocation, so the
    // summary covers the whole print run.
    let events: crate::agent_session::EventHandler = match options.mode {
        OutputMode::Json => {
            let diagnostics = Arc::clone(&run_diagnostics);
            Arc::new(move |event| {
                diagnostics.record(&event);
                crate::coding_agent::json::print_event(&event);
            })
        }
        OutputMode::Text => {
            let diagnostics = Arc::clone(&run_diagnostics);
            Arc::new(move |event| diagnostics.record(&event))
        }
    };

    // One prompt per entry (upstream `runPrintMode`): the initial message
    // first, then each remaining positional message in its own turn.
    //
    // Upstream guards the initial prompt with `if (initialMessage)`
    // (print-mode.ts:137) while iterating `messages` unconditionally
    // (:141), and `buildInitialMessage` yields `undefined` for an empty
    // join — so an EMPTY initial message runs nothing at all, but the
    // follow-up messages still run. Inserting the initial string
    // unconditionally sent one empty user turn
    // (`pir print ""` ⇒ one chat request with `""`), and the CLI's
    // "no prompt given" gate on `initial_message.is_none()` then dropped
    // the follow-ups (`pir "" "say hi"` ⇒ zero requests where upstream
    // prompts `say hi`). `prompt_text` is only non-empty here for a real
    // prompt: the resume-continuation path above substitutes a non-empty
    // synthetic turn, and the CLI gate keeps the truly-empty invocation out.
    let initial_prompt_sent = !prompt_text.is_empty();
    let mut prompts: Vec<String> = Vec::with_capacity(1 + options.additional_messages.len());
    if initial_prompt_sent {
        prompts.push(prompt_text);
    }
    prompts.extend(options.additional_messages.iter().cloned());

    let registry = Arc::new(registry);
    let provider_registry = Arc::new(environment.registry);
    // The print host's provider-session scope (P2-S8-4 print residual). Print
    // drives the agent loop without an `AgentSession`, so this invocation owns
    // one standalone provider session for the whole run. Its key scopes the
    // prompt's main-loop stream (and the branch summary), so a provider entry
    // owned by another live session sharing this registry cannot capture
    // print's requests. The scope owns the key's liveness token; it lives as
    // long as this host does. `--no-session` still gets this run-scoped key
    // (no session id/file is invented); owner-less shared registrations and
    // static providers stay resolvable.
    let print_provider_session = provider_registry.standalone_provider_session();
    // Remote catalog overlays (upstream model-runtime wraps every built-in
    // provider with `withRemoteCatalog`): background ETag revalidation,
    // delayed first hop, PI_OFFLINE-gated.
    crate::ai::providers::install_remote_catalog_overlays(&provider_registry);

    // The unified plugin host (built above, before `session_start`) plus the
    // MCP reach wait hook it sources (`LoopDeps::tool_call_wait`, D23 (b)):
    // the print host drives `agent_loop` itself instead of AgentSession, so
    // it builds the same host the session builds and hands the loop the same
    // hook — a tool batch waits for the MCP servers its calls may reach
    // before executing, like the interactive path
    // (agent_session/mcp_reach.rs). Its tools were merged into `registry`
    // above (`merge_plugin_tools`, the session host's merge), so the run's
    // declared set carries them.
    // The live session-context push (the `tool-repair` builtin's
    // `before_provider_request` model gate reads the cached id, and native
    // plugins replay persisted state — the `todo` builtin's
    // `on_session_context` rebuilds its slot from the transcript's last
    // `todo` result). This is the print twin of
    // `AgentSession::push_session_context` (agent_session/session_ctx.rs:737):
    // one push after the session is opened/resumed, before the first prompt,
    // carrying both the resolved model and the resumed transcript entries.
    // Print resolves ONE model for the whole run, so the model part needs no
    // later refresh; the entries are refreshed after every prompt run below.
    if let Some(plugins) = &plugins {
        let snapshot = print_session_snapshot(&model, &session, None).await;
        if let Some(service) = &print_session_service {
            service.set_entries(Arc::clone(&snapshot.entries));
        }
        plugins.update_session_context(snapshot);
    }

    // The print host's out-of-loop session-event channel: JSON mode writes
    // the stdout frames, and a plugin host receives the same events through an
    // ordered bridge (text mode with no plugin host stays silent).
    //
    // `print_session_events`/`print_json_events` are built next to the plugin
    // host above (before `session_start`); nothing to redo here.

    // Per-request transport hooks shared by EVERY provider request this host
    // sends (loop stream, event stream, compaction/navigate summaries) —
    // routed through the plugin host so the Rust builtins participate the way
    // the session's streamFn seam installs them (agent_session/stream.rs:112-164);
    // see [`print_transport_hooks`].
    let mut transport_hooks =
        print_transport_hooks_with_model(plugins.as_ref(), extensions.as_ref(), Some(&model));
    // Transport retry lifecycle → the JSON event stream (upstream
    // print-mode.ts:108-112 `session.subscribe` → `toJsonEvent`:
    // `auto_retry_start` / `auto_retry_end` are ordinary session events
    // there). The print host drives the agent loop without an `AgentSession`,
    // so the retry observers are installed directly on the shared per-request
    // hooks; text mode stays silent like upstream's text print mode.
    // Compaction/navigate summaries share these hooks, so a TRANSPORT-level
    // retry of a summarizer request surfaces as `auto_retry_*` here too. The
    // summarizer's own single retry (`summarization_retry_*`) is a separate
    // budget, installed as the compaction module's task-local observer around
    // each summarizer run: the navigate summary emits it through
    // `generate_navigation_summary_with_retry_events` (source `branchSummary`,
    // see `try_extension_command_with_events`) and the threshold compaction
    // hook through `with_threshold_compaction_retry_events` (source
    // `compaction`, reason `threshold`).
    if let Some(sink) = &print_session_events {
        let start_sink = Arc::clone(sink);
        transport_hooks.on_retry_start =
            Some(Arc::new(move |start: &pir_ai_types::AutoRetryStart| {
                start_sink(&crate::agent_session::SessionEvent::AutoRetryStart {
                    attempt: start.attempt,
                    max_attempts: start.max_attempts,
                    delay_ms: start.delay_ms,
                    error_message: start.error_message.clone(),
                });
            }));
        let end_sink = Arc::clone(sink);
        transport_hooks.on_retry_end = Some(Arc::new(move |end: &pir_ai_types::AutoRetryEnd| {
            end_sink(&crate::agent_session::SessionEvent::AutoRetryEnd {
                success: end.success,
                attempt: end.attempt,
                final_error: end.final_error.clone(),
            });
        }));
    }

    // Live `tool_execution_update` channel (upstream `emitToolExecutionUpdate`,
    // agent-loop.ts:779-788): the print host runs its own loop and builds no
    // `ToolSessionEnv`, so without this seam the tool partial-result stream
    // (the shell tools' throttled rolling snapshots) has no transport at all
    // and an extension `tool_execution_update` handler never fires in print /
    // `--mode json`. The channel is the session's own implementation
    // (`agent_session::extension_tool_update_channel`: same payload
    // projection — `{toolCallId, toolName, args, partialResult,
    // parentToolCallId?}` — and the same bounded fire-and-forget dispatch),
    // handed to the loop through `LoopDeps::tool_updates`.
    //
    // The JSON stdout frame is NOT written here. The loop already emits every
    // live snapshot as `AgentEvent::ToolExecutionUpdate` on `options.events`
    // (agent_loop.rs's single update seam; `print_event` serializes it), so
    // writing a second line from this channel produced TWO
    // `tool_execution_update` frames per snapshot — one with the clean
    // `partialResult` (the loop's `tool_update_parts` projection) and one
    // carrying the scheduler identity stamps inside `partialResult`
    // (`tool_update_payload`). Upstream has exactly one producer
    // (`emitToolExecutionUpdate` → the single `emit` sink), and its
    // `partialResult` is the tool's raw snapshot. The channel therefore only
    // feeds the extension runtime.
    let tool_updates = crate::agent_session::extension_tool_update_channel(extensions.as_ref());

    let tool_call_wait = print_tool_call_wait(plugins.as_ref());
    // `settings.retry.provider.*` for this invocation (upstream sdk.ts:341-352
    // resolves `getProviderRetrySettings()` for EVERY provider request the
    // session issues, prompt, compaction and branch summary alike). Resolved
    // once here, like the agent-level policy, so a settings edit mid-run
    // cannot split one turn's requests across two budgets. Absent fields stay
    // `None` (the transport defaults, unchanged).
    let provider_retry_overrides = print_provider_retry_overrides(&environment.settings);
    // The run's agent-level retry policy, resolved once: the prompt loop, the
    // threshold summarizer and a `/tree` branch summary all retry under the
    // same `settings.retry` snapshot.
    let agent_retry = print_retry_policy(&environment.settings);
    // Per-level thinking token budgets (upstream sdk.ts:436
    // `thinkingBudgets: settingsManager.getThinkingBudgets()`) for every
    // request of this print run, prompt and summary alike.
    let thinking_budgets = environment
        .settings
        .thinking_budgets
        .as_ref()
        .map(pir_ai_types::ThinkingBudgets::from);
    // The `tool-repair` builtin's assistant `message_end` repair hook, sourced
    // from the same host (agent_session/tool_repair.rs `host_tool_repair_hook`,
    // the session's `AgentSession::tool_repair_hook` twin): print drives the
    // loop itself, so the repair must ride these deps the same way it rides
    // the session's.
    let message_end_repair = crate::agent_session::host_tool_repair_hook(plugins.as_ref());

    // Navigate summarizer for the extension command-context `navigateTree`
    // action with `summarize: true` (upstream print-mode.ts:85-93 binds
    // `navigateTree` to `session.navigateTree`, which summarizes the
    // abandoned branch with the session's model): the routed model and its
    // completion function, same shape as the compaction hook's summarizer.
    let navigate_summary = crate::agent_session::NavigateSummaryBinding {
        model: model.clone(),
        complete: {
            let complete_model = model.clone();
            let complete_registry = Arc::clone(&provider_registry);
            // Standalone session scope (P2-S8-4 print residual): the branch
            // summary must not resolve a provider entry owned by another live
            // session sharing this registry. Print has no AgentSession, so it
            // owns a scope for the run; this is the SAME key the prompt's
            // main-loop stream below resolves through.
            let complete_key = print_provider_session.key().clone();
            let complete_options = pir_ai_types::StreamOptions {
                api_key: api_key.clone(),
                reasoning: Some(thinking_level),
                thinking_budgets,
                hooks: transport_hooks.clone(),
                ..Default::default()
            };
            let mut complete_options = complete_options;
            print_apply_provider_retry(&mut complete_options, provider_retry_overrides);
            let complete: Arc<compaction::CompleteFn> = Arc::new(Box::new(move |context| {
                let registry = Arc::clone(&complete_registry);
                let key = complete_key.clone();
                let model = complete_model.clone();
                let options = complete_options.clone();
                Box::pin(async move {
                    let stream =
                        registry.stream_resolving_auth_for(Some(&key), model, context, options);
                    // Completion consumer: drain while waiting (bounded queue;
                    // see `drain_and_result`).
                    match stream.drain_and_result().await {
                        Some(message) => Ok((*message).clone()),
                        None => Err("summarization stream did not terminate".to_owned()),
                    }
                })
            }));
            complete
        },
        reserve_tokens: compaction::branch_summarization::DEFAULT_BRANCH_SUMMARY_RESERVE_TOKENS,
    };
    let session_dir_path = std::path::Path::new(&config.session_dir).to_path_buf();

    // Automatic compaction (upstream print runs through AgentSession's
    // threshold compaction; pir's raw loop previously left `compaction: None`,
    // so a long prompt could exceed the context window). The config resolves
    // the settings `compaction` block with the per-model override, and the
    // threshold is checked against the ROUTED model under a virtual selection
    // (agent_session `threshold_model_for`).
    let threshold_model = threshold_model_for(&provider_registry, &model);
    let compaction_config = settings_compaction_config(&environment.settings, &threshold_model);

    // Agent-level turn retry (`settings.retry`, upstream `_prepareRetry`):
    // print drives `agent_loop` itself, so it installs on `LoopDeps::retry`
    // the policy the interactive session resolves per prompt through its
    // `SettingsManager` (`agent_session/prompt_loop.rs:882-885`).
    // [`print_apply_retry`] is that single conversion+assignment seam and runs
    // per prompt run below, over this invocation's merged settings snapshot
    // (the same snapshot the compaction config above reads):
    // `retry.enabled: false` yields no policy — one attempt — and
    // `maxRetries`/backoff are honored verbatim. This budget is the
    // AGENT-level one; transport retries stay on `StreamOptions` (`Q19`'s
    // structural verdicts are unchanged).

    // Per-message persistence sink (upstream persists each message at its
    // `message_end` during the run, agent-session.ts:1144-1163): every message
    // the run appends lands in session storage immediately, in append order —
    // tool-loadout declarations, assistant messages, tool results — so a
    // mid-run crash or termination signal keeps the transcript consistent
    // instead of dropping the whole turn.
    let persist_message: PersistMessageFn = Arc::new({
        let session = Arc::clone(&session);
        let print_session_events = print_session_events.clone();
        move |message| {
            let session = Arc::clone(&session);
            let print_session_events = print_session_events.clone();
            Box::pin(async move {
                let mut guard = session.lock().await;
                if let Some(session) = guard.as_mut() {
                    match session.append_message(message) {
                        Ok(id) => {
                            if let Some(sink) = &print_session_events {
                                if let Some(entry) = session.entry(&id) {
                                    sink(&SessionEvent::EntryAppended {
                                        entry: serde_json::to_value(entry)
                                            .unwrap_or(serde_json::Value::Null),
                                    });
                                }
                            }
                        }
                        Err(error) => eprintln!("pir: failed to persist message: {error}"),
                    }
                }
            })
        }
    });

    // `--no-session` has no `SessionManager` to rebuild the transcript from,
    // so the host keeps the invocation's in-memory conversation here: each
    // positional prompt continues the previous one, exactly like upstream's
    // in-memory manager (`runPrintMode` loops `session.prompt()` on ONE
    // session). PIR-BIN-116.
    let mut ephemeral_history: Vec<pir_ai_types::Message> = Vec::new();
    let mut final_text = String::new();
    // Whether the final assistant carried at least one text block. Upstream
    // writes stdout only inside that loop; a tool-call-only turn emits nothing
    // (PIR-BIN-165). Background report frames append visible text and count too.
    let mut has_final_text_block = false;
    // Text-mode exit code (upstream print-mode.ts:118-166 reads the LAST
    // assistant message of the session after every prompt ran): a final
    // response cut off at the model's output token limit warns and exits 1.
    // An extension-command turn (`continue` below) runs no model, so the
    // previous turn's disposition stands, like upstream reading session state.
    let mut exit_code = 0;
    // Provider-facing session identity for a storage-less (`--no-session`)
    // run. Upstream still has an in-memory `SessionManager` whose id is
    // minted at construction and passed to every request (`sdk.ts:427`,
    // `session-manager.ts:1061`: `this.sessionId = options?.id ??
    // createSessionId()`), so the runner's `prompt_cache_key` / session
    // affinity headers exist even without persistence. Mint once per
    // invocation so every prompt of the run shares the id.
    let ephemeral_provider_session_id = crate::session_manager::new_session_id();
    // Cross-prompt cache of the last linear paged prompt transcript (see
    // [`print_paged_prompt_context`]): one print invocation is ONE
    // conversation, and every positional prompt rebuilds the model context,
    // so this lives on the prompt loop, not on a single turn.
    let mut paged_prompt_prefix: Option<PagedPromptPrefix> = None;
    for (turn_index, prompt) in prompts.iter().enumerate() {
        // Abort notifications queued after the previous run settled (for
        // example by an `agent_settled` handler) have no live run to cancel;
        // drop them so they cannot abort this fresh prompt. An `input` handler
        // below may queue a new one for THIS run, which the
        // `before_agent_start` drain applies.
        if let Some(host) = plugins.as_deref() {
            let _ = host.take_notifications(|notification| {
                matches!(notification, crate::extensions::Notification::Abort)
            });
        }
        // A fresh run starts with a cleared extension abort state, the same
        // discipline AgentSession applies at every prompt start
        // (prompt_loop.rs `plugins.clear_abort()`). Without it, `ctx.isAborted()`
        // would stay true for every later positional prompt after one
        // extension-initiated abort.
        if let Some(runtime) = &extensions {
            runtime.clear_abort().await;
        }
        // Every positional prompt runs the extension `input` transform
        // (upstream `prompt()` → `emitInput`) before any command dispatch or
        // model call. `initialImages` ride the FIRST prompt only; a transform
        // may replace both text and images, and a `handled` outcome consumes
        // the prompt without starting a turn.
        let input_images: Vec<ContentBlock> = if turn_index == 0 && initial_prompt_sent {
            options
                .images
                .iter()
                .map(|image| ContentBlock::Image(image.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let input = transform_print_input_parts(
            plugins.as_deref(),
            extensions.as_ref(),
            prompt,
            input_images,
        )
        .await;
        if input.handled {
            continue;
        }
        // `/skill:name` / `/template` expansion runs after `input`, for every
        // positional prompt (upstream `prompt()` expands each one).
        let prompt = crate::coding_agent::resources::expand_prompt_commands(
            &input.text,
            &resources.skills,
            &resources.prompt_templates,
        );
        let input_images = input.images;
        // Native (Rust backend) plugin commands (`/todos`, `/mcp`, ...) are
        // registered on the plugin host's unified registry, not in the JS
        // runtime's command catalog. Print must consult that registry first,
        // or a builtin command falls through to the model as a prompt.
        // `PluginHost::dispatch_command` resolves first-registration-wins
        // across Rust and JS; only a Rust backend is claimed here so the JS
        // path below keeps its existing runtime dispatch (and its
        // command-def fallback).
        if let Some(host) = plugins.as_deref() {
            if try_native_plugin_command(
                host,
                &prompt,
                &session,
                &session_dir_path,
                Some(&navigate_summary),
                print_session_events.clone(),
                agent_retry,
            )
            .await
            {
                continue;
            }
        }
        // Upstream `prompt()` runs a leading `/name args` that matches a
        // registered extension command through the extension runtime instead
        // of prompting the model (`_tryExecuteExtensionCommand`): the
        // command-context action surface the print host binds rides the
        // extension actor's RPC mailbox (`dispatch_command`, first
        // registration wins; a registered `reload` command dispatches the
        // runtime's reload action). The turn is consumed either way; dispatch
        // failures surface on stderr like upstream `emitError`.
        if let Some(runtime) = &extensions {
            if try_extension_command_with_events(
                runtime,
                &prompt,
                &session,
                &session_dir_path,
                Some(&navigate_summary),
                print_session_events.clone(),
                agent_retry,
            )
            .await
            {
                continue;
            }
        }
        // The run-scoped abort signal for THIS prompt. `ctx.abort()` (drained
        // below and at the settle boundary) cancels only this signal; process
        // termination uses `termination.signal` and owns the process exit.
        // Taking `startup_abort` here (not at the loop top) keeps a
        // `session_start` abort attached to the first prompt that actually
        // starts a model run, even when earlier `/commands` consume a prompt.
        let prompt_abort = startup_abort.take().unwrap_or_default();
        // Resume: persist the user message, then rebuild the transcript from
        // storage so a continued session carries its prior history. The
        // projection snapshot (cut entries + branch + snapshot length) feeds
        // the compaction hook so its cut point can carry persisted entry ids.
        let user = Message::User(UserMessage {
            role: UserRole::User,
            content: {
                let mut content = vec![ContentBlock::Text(TextContent {
                    text: prompt.clone(),
                    text_signature: None,
                })];
                content.extend(input_images.clone());
                content
            },
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp: pir_ai_types::util::now_ms(),
        });
        let mut messages: Vec<Message> = Vec::new();
        // This prompt's starting user message, announced by the loop right
        // after `agent_start` (upstream runAgentLoop emits the initial
        // messages' `message_start`/`message_end` pair). The message is also
        // in `messages`/storage; the preamble only carries the announcement.
        // A handler `message_end` replacement rewrites the in-memory context
        // (the host already persisted the original, like print always did).
        let starting_preamble = PreambleMessage {
            message: user.clone(),
            wire: None,
            append: false,
            persist: None,
        };
        // `session_start`-queued sendMessage payloads join the FIRST prompt
        // that actually starts a run (upstream `_pendingSetupMessages`; a
        // `handled` earlier prompt must not swallow them).
        let prompt_startup_messages: Vec<Message> = std::mem::take(&mut pending_startup_messages);
        // A PAGED session holds a tail window only. When the threshold will
        // not fire (a window that swallows the whole session, or compaction
        // switched off) the model context must be the complete transcript.
        // The former shape widened the session (parsing the whole file into
        // `Vec<Arc<FileEntry>>`) and then built a projection that cloned every
        // message — the transcript resident TWICE for the whole run. The
        // linear paged builder instead materializes the complete message list
        // straight from the file (one copy, moving each stored message into
        // the aggregate) and leaves the manager paged; widening is deferred to
        // the compaction hook, which only pays it when the threshold actually
        // fires. Branch/compaction/context-edit sessions still widen here.
        let prefer_paged_prompt_context = print_allows_paged_prompt_context(plugins.as_ref());
        let mut paged_prompt_context_used = false;
        // Set only on the widen fallback when the streamed OpenAI body can
        // consume a file-backed transcript. `Context::messages` then carries
        // only the messages THIS run produces (the user prompt is already in
        // the session file the source pins), so the historical projection is
        // never materialized.
        let mut streamed_prompt_source: Option<Arc<crate::ai::api::openai::SessionMessageSource>> =
            None;
        let mut streamed_declared_tools: Option<std::collections::BTreeSet<String>> = None;
        let stream_support_options = {
            let mut options = pir_ai_types::StreamOptions {
                api_key: api_key.clone(),
                reasoning: Some(thinking_level),
                thinking_budgets,
                hooks: transport_hooks.clone(),
                ..Default::default()
            };
            // Same provider-retry knobs the request itself will carry; only
            // payload-shaped fields matter for `openai_streamed_body_supported`,
            // but keeping the two option sets identical avoids drift.
            print_apply_provider_retry(&mut options, provider_retry_overrides);
            options
        };
        // This prompt's request declarations AND system prompt: the loadout's
        // first build, or — once a `tool_search` has loaded matches into the
        // active-set cell (or another writer moved it) — a re-derivation from
        // that cell, exactly like the session host's per-iteration
        // `build_tool_loadout` (a match must be declared AND described on the
        // NEXT prompt; the in-flight run's request list and prompt stay
        // fixed). [`PrintPromptCache::sync`] reuses the first prompt
        // byte-identically while the declared set is unchanged.
        //
        // `before_agent_start` runs HERE, before the declaration and the
        // session lock: the `mode` builtin chooses the task lane in that
        // dispatch, and the lane narrows the DECLARED surface. Resolving the
        // prompt/definitions first froze the full pre-lane set into the first
        // request of every fresh print run (PIR-BIN-117). The dispatch payload
        // carries the pre-dispatch prompt/options, exactly like upstream's
        // `_prepareRun` handing `_baseSystemPromptOptions` to the handlers;
        // the request is re-derived from the post-dispatch plugin filter.
        let mut before_agent_injected: Vec<Message> = Vec::new();
        let (prompt_tools, run_system_prompt, run_plugin_hidden, prompt_sections) = {
            let current = resolved_active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            // Refresh the MCP section for THIS prompt (upstream re-renders it
            // per `before_agent_start`): a server that finished connecting
            // since the last prompt shows as ready here; a transition landing
            // mid-prompt shows on the next one. Cheap synchronous reads only.
            prompt_cache.set_mcp_servers(crate::coding_agent::context::mcp_servers_prompt_section(
                plugins.as_deref(),
            ));
            // The plugin-level declaration filter (`mode`'s lane/mode
            // narrowing), pre-dispatch: it seeds the handler payload only.
            let plugin_hidden = plugins
                .as_deref()
                .map(crate::plugins::PluginHost::hidden_tool_declarations)
                .unwrap_or_default();
            let run_system_prompt =
                prompt_cache.sync(&registry, &active, current.as_deref(), &plugin_hidden);
            let prompt_options = if extensions
                .as_ref()
                .is_some_and(|extensions| extensions.has_js_runtime())
                || plugins
                    .as_ref()
                    .is_some_and(|plugins| plugins.has_handlers("before_agent_start"))
            {
                prompt_cache.system_prompt_options(
                    &registry,
                    &active,
                    current.as_deref(),
                    &plugin_hidden,
                )
            } else {
                JsonValue::Null
            };
            // `before_agent_start` (per prompt, after `input`): handlers may
            // replace the system prompt, mutate the structured options, or
            // inject custom messages ahead of the turn. The injected messages
            // are user messages appended after the starting prompt, the print
            // projection of AgentSession's steering enqueue.
            let mut handler_prompt: Option<String> = None;
            let mut handler_sections: Option<crate::system_prompt::SystemPromptSections> = None;
            if let Some(host) = plugins.as_deref() {
                let before = dispatch_print_before_agent_start_with_rules(
                    Some(host),
                    &prompt,
                    &input_images,
                    run_system_prompt.clone(),
                    prompt_options.clone(),
                    performance.profile() != crate::config::settings::PerformanceProfile::Efficient,
                )
                .await;
                handler_prompt = before.system_prompt;
                handler_sections = before.system_prompt_sections;
                // PIR-BIN-120: a handler that edited `selectedTools` (or called
                // `pi.setActiveTools()` during this dispatch) chooses this
                // prompt's active set. Upstream applies the result through
                // `_applyToolLoadout(options.selectedTools)` before rendering;
                // print's twin is its active-set cell, which
                // `print_request_definitions` / `PrintPromptCache::sync` both
                // read, so the wire and prompt follow the same list.
                if let Some(names) = before.selected_tools {
                    *resolved_active
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(names);
                }
                for text in before.injected_messages {
                    before_agent_injected.push(Message::User(UserMessage {
                        role: UserRole::User,
                        content: vec![ContentBlock::Text(TextContent {
                            text,
                            text_signature: None,
                        })],
                        tools_added: None,
                        tools_removed: None,
                        sections: None,
                        timestamp: pir_ai_types::util::now_ms(),
                    }));
                }
            }
            // The lane is chosen now: re-resolve the plugin declaration filter
            // and re-derive the prompt (and its structured sections) from it.
            // A handler-returned replacement prompt still wins as the run's
            // prompt TEXT, but the recorded sections follow the post-dispatch
            // tool surface, exactly like upstream's
            // `_preparePromptAndToolLoadout` rebuilding `hiddenTools` before
            // diffing the sections.
            let plugin_hidden = plugins
                .as_deref()
                .map(crate::plugins::PluginHost::hidden_tool_declarations)
                .unwrap_or_default();
            // Re-read the active-set cell: the dispatch above may have written
            // a handler-chosen `selectedTools` into it (PIR-BIN-120), so the
            // prompt and the request definitions must use the post-dispatch
            // selection, not the pre-dispatch snapshot read at the top.
            let current = resolved_active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let rebuilt_prompt =
                prompt_cache.sync(&registry, &active, current.as_deref(), &plugin_hidden);
            // PIR-BIN-119: a handler that mutated `systemPromptOptions` produced
            // its own structured sections; record THOSE as the run's
            // declaration. Only a run whose prompt is still the cache's render
            // uses the cache's sections.
            let prompt_sections = match &handler_sections {
                Some(sections) => sections.clone(),
                None => prompt_cache.sections().cloned().unwrap_or_default(),
            };
            (
                print_request_definitions(
                    &registry,
                    &tools,
                    &active,
                    current.as_deref(),
                    &plugin_hidden,
                ),
                handler_prompt.unwrap_or(rebuilt_prompt),
                plugin_hidden,
                prompt_sections,
            )
        };
        // The initial system declaration this run appends (see the projected
        // block below): its entry id and in-memory twin, used to emit the
        // `entry_appended` frame and announce it through the run's preamble
        // so the declaration keeps its upstream `message_start`/`message_end`
        // pair, ahead of the starting/injected messages.
        let mut initial_declaration: Option<(String, pir_ai_types::Message)> = None;
        // L3: the entry id of this prompt's appended user row, captured by the
        // projection block below so a `message_end` replacement can persist a
        // `context_edit` against it.
        let mut projected_user_entry_id: Option<String> = None;
        // `--no-session`: there is no storage row, so the leading system
        // declaration is announced from memory instead (upstream builds it as
        // part of the prompt, independent of persistence).
        let session_is_absent = session.lock().await.as_ref().is_none();
        let projected: Option<ProjectionSnapshot> = {
            let mut guard = session.lock().await;
            match guard.as_mut() {
                Some(session) => {
                    let widening = match compaction_config.as_ref() {
                        Some(config) if session.is_paged() => {
                            // The paged pre-run check estimates the FULL
                            // request (messages + system prompt + tool
                            // declarations), exactly like the compaction hook;
                            // a large prompt-only or tools-only overage must
                            // keep the bounded paged path instead of paying
                            // the widening fallback.
                            let current = resolved_active
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let widening_prompt = prompt_cache.sync(
                                &registry,
                                &active,
                                current.as_deref(),
                                &run_plugin_hidden,
                            );
                            let widening_tools = print_request_definitions(
                                &registry,
                                &tools,
                                &active,
                                current.as_deref(),
                                &run_plugin_hidden,
                            );
                            compaction::paged_requires_widening(
                                session,
                                &model,
                                config,
                                compaction::paged::PagedRequestPrompt {
                                    system_prompt: Some(&widening_prompt),
                                    tools: Some(widening_tools.as_slice()),
                                },
                            )
                        }
                        Some(_) => false,
                        None => session.is_paged(),
                    };
                    let stream_widen = widening
                        && print_can_stream_widen(
                            &model,
                            plugins.as_ref(),
                            extensions.as_ref(),
                            compaction_config.as_ref(),
                            &stream_support_options,
                        );
                    // pi-shaped initial system declaration (`sections` +
                    // `toolsAdded`), appended BEFORE this prompt's user
                    // message so a new transcript opens
                    // `model_change → thinking_level_change → system → user`,
                    // and the recorded loadout keeps the loop's own tool
                    // declaration a no-op for this run. A transcript that
                    // already records a system message (a resumed session)
                    // is untouched.
                    initial_declaration = print_append_initial_system_declaration(
                        session,
                        &prompt_tools,
                        &prompt_sections,
                    )?;
                    if let Some((entry_id, _)) = &initial_declaration {
                        // The row is host-written; emit its `entry_appended`
                        // frame the loop's own declaration used to produce
                        // (the per-message sink only sees loop-persisted
                        // messages).
                        if let Some(sink) = &print_session_events {
                            if let Some(entry) = session.entry(entry_id) {
                                sink(&SessionEvent::EntryAppended {
                                    entry: serde_json::to_value(entry)
                                        .unwrap_or(serde_json::Value::Null),
                                });
                            }
                        }
                    }
                    let starting_entry_id = session.append_message(user.clone())?;
                    projected_user_entry_id = Some(starting_entry_id);
                    // Linear paged transcript. The full builder re-reads and
                    // re-parses the whole session file, which made one print
                    // process O(turns x file size). From the second prompt on
                    // the transcript is the previous turn's materialization
                    // extended by the rows the loop appended since — exactly
                    // what a full read would produce (see
                    // [`print_paged_prompt_context`], whose guards fall back
                    // to the unchanged full read on any doubt).
                    let paged_context = if widening && prefer_paged_prompt_context {
                        print_paged_prompt_context(session, &mut paged_prompt_prefix)?
                    } else {
                        None
                    };
                    if let Some(paged_messages) = paged_context {
                        messages = paged_messages;
                        paged_prompt_context_used = true;
                        None
                    } else if stream_widen {
                        // The source pins the leaf AFTER this prompt's user
                        // message, so it yields the complete model context.
                        // Later appends (assistant/tool results) stay in
                        // `Context::messages` and the OpenAI adapter chains
                        // the two, one message at a time.
                        let source = crate::ai::api::openai::SessionMessageSource::build(
                            session,
                            session.leaf_id(),
                        )?;
                        let summary = source.summary()?;
                        streamed_declared_tools =
                            Some(streamed_declared_tool_names(&summary.instruction_messages));
                        streamed_prompt_source = Some(Arc::new(source));
                        messages = Vec::new();
                        None
                    } else {
                        if widening {
                            session.widen_to_full()?;
                        }
                        let projection = session.build_session_projection()?;
                        let branch = session.branch_path_meta(None);
                        // The snapshot keeps per-entry METADATA only (shared
                        // source entries + message counts): the messages move
                        // into the loop context below and the hook slices THAT
                        // list, so the conversation is materialized once (the
                        // projection aggregate) instead of once per entry plus
                        // once for the aggregate plus once for the branch.
                        let metas =
                            compaction::ProjectionEntryMeta::from_projection(&projection.entries);
                        messages = projection.messages;
                        Some((Arc::new(metas), Arc::new(branch)))
                    }
                }
                None => None,
            }
        };
        if session_is_absent {
            // PIR-BIN-116: continue the in-memory conversation instead of
            // sending this prompt alone (`--no-session` has no projection).
            ephemeral_history.push(user.clone());
            messages = ephemeral_history.clone();
        } else if messages.is_empty() && streamed_prompt_source.is_none() {
            messages.push(user);
        }

        // The print host's session environment: print drives the loop without
        // an `AgentSession`, so without this env the model-facing
        // `bg_status` / `bg_abort` tools (registered by
        // `register_core_tools`) would report "no registry" even though this
        // host owns one. The env carries the same handles the session env
        // does, with the background control adapter over THIS invocation's
        // registry (one registry for the whole print process, so a status
        // call in a later prompt still sees earlier prompts' calls).
        // Session identity for the PI_SESSION_* child environment (upstream
        // `ctx.sessionManager`): a `--no-session` run has neither. The same
        // identity binds `turn_end` / `agent_before_settle` draft commits.
        let (session_id, session_file, run_session_id) = {
            let guard = session.lock().await;
            match guard.as_ref() {
                Some(manager) => {
                    let id = manager.id().to_owned();
                    (
                        Some(id.clone()),
                        manager.session_file().map(std::path::Path::to_path_buf),
                        Some(id),
                    )
                }
                None => (None, None, None),
            }
        };
        // The identity the provider sees (upstream sdk.ts:427 hands
        // `sessionManager.getSessionId()` to every request, persisted or
        // not): the stored session id when one exists, else the run's minted
        // id. Carried on both stream option sets below so the openai-responses
        // adapter emits `prompt_cache_key` plus the session-affinity headers
        // (`openai-responses.ts:301-322,363-375`).
        let provider_session_id = session_id
            .clone()
            .unwrap_or_else(|| ephemeral_provider_session_id.clone());
        // One prompt run may settle more than once: an `agent_before_settle`
        // continuation re-runs the loop over the settled context (upstream
        // runner boundary semantics). The deps are rebuilt per iteration —
        // they own the hook handles and `LoopDeps` itself is not cloneable.
        let build_deps = || {
            let mut deps = print_loop_deps(
                Arc::clone(&registry),
                // The background host's `install` below replays the comment
                // `print_loop_deps` carries: this builder starts sink-less, the
                // host adds the detach sink + follow-up channel for every run
                // of this invocation.
                ToolScheduler::new(config.to_scheduler_config()),
                cwd.clone(),
                extensions.clone(),
                tool_updates.clone(),
                tool_call_wait.clone(),
                // The loop's request level must equal the `reasoning` baked
                // into the stream options below, or `registry_stream*`
                // replaces the baked level with the `LoopDeps` default
                // (`off`) and the request carries no reasoning at all.
                thinking_level,
            )
            .with_provider_unchecked(Arc::clone(&provider_registry), model.clone(), {
                let mut options = pir_ai_types::StreamOptions {
                    api_key: api_key.clone(),
                    reasoning: Some(thinking_level),
                    thinking_budgets,
                    hooks: transport_hooks.clone(),
                    // Upstream `buildBaseOptions` resolves the model default
                    // before the adapter sees the request
                    // (`simple-options.ts:78-84`: `options?.maxTokens ??
                    // model.maxTokens`, then the context clamp); a zero
                    // (JS-falsy) model cap still sends nothing. The responses
                    // adapter has no `model.maxTokens` fallback of its own, so
                    // without this the request omits `max_output_tokens`
                    // (`openai-responses.ts:371-373`).
                    max_tokens: (model.max_tokens > 0).then_some(model.max_tokens),
                    // Provider session identity: `prompt_cache_key` and the
                    // session-affinity headers exist only when the request
                    // carries it (`openai-responses.ts:301-322,363-375`).
                    session_id: Some(provider_session_id.clone()),
                    message_source: streamed_prompt_source
                        .clone()
                        .map(|source| source as Arc<dyn pir_ai_types::MessageSource>),
                    ..Default::default()
                };
                // `settings.retry.provider.*` for the prompt request
                // itself (upstream sdk.ts:341-352). The settings never
                // override an explicit option already set here.
                print_apply_provider_retry(&mut options, provider_retry_overrides);
                options
            });
            // `settings.retry` for this prompt run, through the same seam
            // tests exercise: `None` means retries are disabled, so a
            // retryable mid-stream failure ends the run after a single
            // request.
            print_apply_retry(&mut deps, &environment.settings);
            // The non-interactive turn cap: `Config` defaults to the 1000-turn
            // guard and carries the `PIR_MAX_TURNS` override. Applied per
            // prompt run (the loop's `turns` counter is per run), like the
            // retry policy.
            print_apply_max_turns(&mut deps, config);
            print_apply_performance(&mut deps, &environment.settings);
            // Agent-level retry lifecycle → the same out-of-loop session-event
            // channel the interactive host uses. The loop's sink only sees
            // turns it re-issues itself, so it never duplicates the transport
            // observer on `transport_hooks`; JSON mode writes `auto_retry_start`
            // / `auto_retry_end`, text mode stays silent (sink-less, like the
            // transport observers above).
            install_print_retry_events(&mut deps, print_session_events.clone());
            deps.message_end_repair = message_end_repair.clone();
            // `ctx.executeTool` gating, the session host's exact set
            // (`build_tool_loadout` → `LoopDeps::nested_callable`): active
            // `direct` tools plus every registered `codemode`/`deferred` tool.
            // Without it the loop's default (every registered tool callable)
            // would make `model-only` tools reachable from other tools in
            // print, which upstream never allows.
            deps.nested_callable = Some(Arc::clone(&nested_callable));
            // The loop's NATIVE event face: the print host built its unified
            // plugin host before `session_start`, so every loop-level event
            // (`agent_start`/`agent_end`, `turn_*`, `message_*`,
            // `tool_execution_*`, `context`, `context_with_system`) reaches
            // the non-JS plugins exactly once, alongside the direct JS handle
            // in `deps.extensions` (the host's JS adapter is skipped by
            // `emit_native`). Without a host the field stays `None` and
            // dispatch is unchanged.
            deps.plugin_events = plugins.clone();
            // `turn_end` boundary: the shared AgentSession adapter over the
            // print host's shared session slot. `None` without a handler, so
            // the loop is byte-identical for extension-free runs.
            deps.finish_turn = print_turn_end_hook(
                plugins.clone(),
                Arc::clone(&session),
                Some(Arc::clone(&background)),
                run_session_id.clone(),
            );
            // The background sink + the follow-up channel of this invocation:
            // a `background: true` call is adopted by the host's registry from
            // here on (limit, per-call abort, cross-prompt lifespan), and a
            // completion settling while this run is live reaches the running
            // model's next turn boundary through `LoopDeps::follow_up`.
            background.install(&mut deps);
            deps.session_env = Some(print_tool_session_env_with_session(ToolSessionEnvInputs {
                provider_registry: Arc::clone(&provider_registry),
                model: &model,
                thinking: thinking_level,
                registry: Arc::clone(&registry),
                resolved_active: Arc::clone(&resolved_active),
                background: Some(Arc::clone(&background)
                    as Arc<dyn crate::agent::tool_execution::BackgroundControl>),
                session_id: session_id.clone(),
                session_file: session_file.clone(),
                cwd: cwd.clone(),
                performance: environment
                    .settings
                    .performance
                    .clone()
                    .unwrap_or_default()
                    .with_env_profile(),
            }));
            deps
        };

        // Resume restoration (upstream `_restoreToolsFromTranscript`): a
        // previous run records its `tool_search` loads in the transcript's
        // `toolsAdded` declarations, but this invocation's loadout is built
        // from the selection alone. For a default-selection run, re-activate
        // the recorded `codemode`/`deferred` names in the active-set cell
        // before the request, so a loaded tool stays declared and executable
        // across `--continue`, exactly like a resumed `AgentSession`
        // (`recorded_active_names`). An explicit selection stays
        // authoritative (upstream's `usesDefaultTools` gate).
        if !explicit_tool_selection {
            if let Some(recorded) = recorded_active_tools(&messages) {
                let mut cell = resolved_active
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let names = cell.get_or_insert_with(Vec::new);
                restore_recorded_active_tools(&registry, recorded, names);
            }
        }

        // This prompt's request declarations AND system prompt were resolved
        // above, including its `before_agent_start` dispatch (which the `mode`
        // builtin uses to choose the task lane, PIR-BIN-117). Only the
        // notification drain remains here: actionable side effects queued by
        // those handlers (`pi.sendMessage` steers into this run;
        // appendEntry/setSessionName persist). This is the print analogue of
        // AgentSession's drain while the run is starting (it counts as busy, so
        // sendMessage joins the first request instead of starting a second
        // run). The injected handler messages were collected by the dispatch.
        if plugins.is_some() {
            before_agent_injected.extend(
                drain_print_extension_notifications(
                    plugins.as_ref(),
                    None,
                    &session,
                    PrintNotificationPhase::RunStart,
                    Some(&prompt_abort),
                    print_session_events.as_ref(),
                )
                .await,
            );
        }

        // The run signal the loop/compaction observe: process termination OR
        // this prompt's extension abort. `AbortSignal::any` seeds itself from
        // already-aborted inputs, so a `ctx.abort()` drained above (before the
        // first request) deterministically cancels this run before its first
        // turn; later aborts (e.g. from a `turn_end`/`tool_call` handler
        // drained at the settle boundary) wake the same token through the
        // watcher.
        let run_signal =
            pir_ai_types::AbortSignal::any([termination.signal.clone(), prompt_abort.clone()]);

        // The threshold compaction hook is built ONCE for this prompt and
        // re-wrapped per settle iteration (the hook itself is a boxed
        // closure; the wrapper is a cheap refcount bump). It observes the
        // combined run signal so `session_before_compact.signal.aborted`
        // reflects either termination or an extension-initiated abort.
        let compaction_hook: Option<Arc<CompactionFn>> = compaction_config.clone().map(|config| {
            Arc::new(print_compaction_hook_with_signal(
                PrintCompactionInputs {
                    config,
                    model: threshold_model.clone(),
                    registry: Arc::clone(&provider_registry),
                    api_key: api_key.clone(),
                    thinking_level,
                    hooks: transport_hooks.clone(),
                    session: Arc::clone(&session),
                    projected: projected.clone(),
                    plugins: plugins.clone(),
                    runtime: extensions.clone(),
                    session_events: print_session_events.clone(),
                    provider_retry: provider_retry_overrides,
                    thinking_budgets,
                    agent_retry,
                },
                run_signal.clone(),
            ))
        });

        // The signal handler's graceful window: aborting this signal cancels
        // the in-flight tool call (and its process tree) exactly like the TUI's
        // Esc/ctrl+c path, instead of exiting with the child still running.
        run_active.store(true, Ordering::SeqCst);
        background.begin_run();
        // `--no-session`: there is no storage row, so the leading system
        // declaration is announced from memory instead (upstream builds it as
        // part of the prompt, independent of persistence). Built before
        // `prompt_tools` moves into the run context below.
        let memory_declaration = session_is_absent
            .then(|| {
                print_initial_system_declaration(
                    &ephemeral_history,
                    &prompt_tools,
                    &prompt_sections,
                )
            })
            .flatten();
        let mut run_context = Context {
            system_prompt: Some(run_system_prompt),
            messages,
            tools: Some(prompt_tools),
        };
        // Preamble messages are announced (and, with `append: true`, appended
        // and persisted by the loop) at the top of each run: the starting user
        // message (already in `messages`/storage) plus every injected message.
        // Only the FIRST settle iteration announces them; later iterations
        // rebuild from the session projection, which already contains them.
        //
        // The initial system declaration comes FIRST. Upstream `runAgentLoop`
        // builds `initialMessages = declareToolChanges(...)`, which inserts the
        // tool-declaration system message BEFORE the prompts
        // (agent-loop.ts:119-122, :342-372), and announces `initialMessages`
        // in that order. Emitting it after the starting user message (the old
        // ordering) put `message_start(user)` ahead of `message_start(system)`
        // in `--mode json` and in every extension's event stream, while the
        // persisted transcript already had `system → user` (PIR-BIN-035's file
        // half).
        //
        // Two sources: a persisted transcript got its row written by
        // `print_append_initial_system_declaration` (announce-only here — no
        // second row), and a store-less run (`--no-session`) has no row, so
        // its preamble carries the in-memory declaration as `append: true`
        // (upstream builds that message as part of the prompt itself).
        let mut run_preamble: Vec<PreambleMessage> = Vec::new();
        if let Some((_, declaration)) = initial_declaration.take() {
            run_preamble.push(PreambleMessage {
                message: declaration,
                wire: None,
                append: false,
                persist: None,
            });
        } else if let Some(declaration) = memory_declaration {
            run_preamble.push(PreambleMessage {
                message: declaration,
                wire: None,
                append: true,
                persist: None,
            });
        }
        // L3: a `message_end` replacement of the starting user message must
        // also land in storage (a resumed session would otherwise replay the
        // pre-replacement text). The host appended the row above; the sink
        // writes a `context_edit` against its entry id.
        let mut starting_preamble = starting_preamble;
        if let Some(entry_id) = projected_user_entry_id {
            let session = Arc::clone(&session);
            starting_preamble.persist = Some(Arc::new(move |message: Message| {
                let session = Arc::clone(&session);
                let entry_id = entry_id.clone();
                Box::pin(async move {
                    let mut guard = session.lock().await;
                    let Some(session) = guard.as_mut() else {
                        return Ok(());
                    };
                    let wire = serde_json::to_value(&message).unwrap_or(serde_json::Value::Null);
                    let content = wire.get("content").cloned().unwrap_or(JsonValue::Null);
                    session.append_context_edit(&entry_id, Some(content))?;
                    Ok(())
                })
            }));
        }
        run_preamble.push(starting_preamble);
        run_preamble.extend(
            prompt_startup_messages
                .into_iter()
                .map(|message| PreambleMessage {
                    message,
                    wire: None,
                    append: true,
                    persist: None,
                }),
        );
        run_preamble.extend(
            before_agent_injected
                .into_iter()
                .map(|message| PreambleMessage {
                    message,
                    wire: None,
                    append: true,
                    persist: None,
                }),
        );
        // The settle loop: an `agent_before_settle` continuation re-runs the
        // loop over the freshly projected session context (upstream runner
        // boundary semantics), capped at AgentSession's 8 iterations
        // (`settle_iterations` starts at 1 for this first run and the
        // continuation gate is `< 8`).
        let mut settle_iterations = 1usize;
        let result = loop {
            let deps = build_deps();
            let compaction = compaction_hook.as_ref().map(|hook| {
                let hook = Arc::clone(hook);
                Box::new(move |context| hook(context)) as CompactionFn
            });
            let result = agent_loop::run_with_options(
                deps,
                // Hand the transcript to the loop by MOVE. The former shape
                // deep-cloned `run_context.messages` here while the original
                // stayed alive until the prompt ended, so every print turn on
                // a large session held a second full copy of the conversation
                // (tools and system prompt were cloned too). `run_context` is
                // only rebuilt on an `agent_before_settle` continuation, so
                // the empty placeholder left behind is never observed.
                std::mem::replace(
                    &mut run_context,
                    Context {
                        system_prompt: None,
                        messages: Vec::new(),
                        tools: None,
                    },
                ),
                Some(run_signal.clone()),
                LoopOptions {
                    events: Some(Arc::clone(&events)),
                    prepare_next_turn_needs_completed: true,
                    // The starting/injected messages are announced once, at
                    // the top of the first iteration only (later iterations
                    // rebuild from the session projection).
                    preamble: std::mem::take(&mut run_preamble),
                    preamble_messages: Vec::new(),
                    // Session-scoped provider resolution (P2-S8-4 print
                    // residual): print has no `AgentSession`, so the run's
                    // standalone provider key scopes the prompt request exactly
                    // like the branch/compaction summaries. Same baked model,
                    // `StreamOptions` and transport hooks as before.
                    event_stream: Some(print_registry_event_stream(
                        Arc::clone(&provider_registry),
                        print_provider_session.key().clone(),
                        model.clone(),
                        {
                            let mut options = pir_ai_types::StreamOptions {
                                api_key: api_key.clone(),
                                reasoning: Some(thinking_level),
                                thinking_budgets,
                                hooks: transport_hooks.clone(),
                                // Same effective budget / provider session
                                // identity the deps' own stream carries (see
                                // the `with_provider_unchecked` options
                                // above).
                                max_tokens: (model.max_tokens > 0).then_some(model.max_tokens),
                                session_id: Some(provider_session_id.clone()),
                                ..Default::default()
                            };
                            // Same provider-retry knobs the deps' own stream
                            // carries, so the event-stream request and the
                            // loop request share one transport budget.
                            print_apply_provider_retry(&mut options, provider_retry_overrides);
                            options
                        },
                        settings.block_images(),
                    )),
                    // Threshold compaction over the turn's projection snapshot;
                    // the hook persists the compaction entry to session
                    // storage so the next turn (and a later `--continue`)
                    // replays the summarized context (upstream
                    // `_runAutoCompaction("threshold")`). JSON mode also
                    // streams the `compaction_start` / `compaction_end`
                    // lifecycle through the same stdout frame writer the retry
                    // observers above install; text mode stays silent like
                    // upstream's text print mode.
                    compaction,
                    // A streamed transcript prefix sits outside
                    // `Context::messages`, so the loop cannot derive the
                    // already-declared tool loadout from it. Seed the
                    // `declareToolChanges` state from the source's system
                    // declarations; `None` keeps the resident behavior.
                    initial_declared_tools: streamed_declared_tools.clone(),
                    // Per-message persistence during the run (see the sink
                    // above).
                    persist_message: Some(Arc::clone(&persist_message)),
                    ..LoopOptions::default()
                },
            )
            .await;
            // `agent_before_settle`: handlers may append entries and force one
            // more provider request over the settled context. The shared
            // AgentSession adapter owns the payload, `continue` gate and
            // draft commits; print only re-runs the loop.
            //
            // An aborted run skips the boundary entirely, exactly like
            // upstream's `if (this._agentRunAbortRequested || !(await
            // this._runBeforeSettleBoundary())) break;` (agent-session.ts:
            // 1900-1907): the cancelled turn dispatches no
            // `agent_before_settle` and never honors its `continue`.
            let continue_requested = match &plugins {
                Some(host)
                    if !result.aborted
                        && !run_signal.is_aborted()
                        && host.has_handlers("agent_before_settle") =>
                {
                    let boundary = crate::agent_session::BoundarySession::Shared(&session);
                    let pending_messages = background.has_pending_follow_up().await;
                    crate::agent_session::dispatch_agent_before_settle_boundary(
                        host,
                        Some(boundary),
                        &result.context,
                        &result.terminal,
                        pending_messages,
                        run_session_id.as_deref(),
                    )
                    .await
                }
                _ => false,
            };
            // An aborted run never continues: the signal stays aborted, so a
            // continuation iteration would only spin to the cap. Extension
            // aborts settle here and the next positional prompt gets a fresh
            // signal.
            if continue_requested
                && !result.aborted
                && settle_iterations < AGENT_BEFORE_SETTLE_CONTINUATION_CAP
            {
                settle_iterations += 1;
                // A continuation MUST observe the transcript the boundary just
                // wrote: `custom_message` drafts project as user messages,
                // `context_edit` replaces/removes its target and `compaction`
                // drafts cut the retained range. This is the same projection
                // the AgentSession settle loop runs between iterations
                // (widening included); the previous code reused
                // `result.context`, so those drafts were persisted but never
                // sent to the next request.
                //
                // A linear paged prompt deliberately left the manager
                // tail-only; the continuation needs the full session view, so
                // widen once here (the handler-driven continuation is the one
                // case that genuinely reads the manager's entries).
                if paged_prompt_context_used || streamed_prompt_source.is_some() {
                    let mut guard = session.lock().await;
                    if let Some(manager) = guard.as_mut() {
                        manager.widen_to_full()?;
                    }
                }
                let projected_messages =
                    match crate::agent_session::project_optional_session_messages_off_thread(
                        &session,
                    )
                    .await
                    {
                        Ok(Some(messages)) => messages,
                        Ok(None) => result.context.messages.clone(),
                        Err(error) => return Err(error),
                    };
                run_context = Context {
                    system_prompt: result.context.system_prompt.clone(),
                    messages: projected_messages,
                    tools: result.context.tools.clone(),
                };
                continue;
            }
            if continue_requested && result.aborted {
                crate::ext_diag!(
                    "[ext] agent_before_settle continuation ignored: the run was aborted"
                );
            } else if continue_requested {
                crate::ext_diag!("[ext] agent_before_settle continuation cap reached; settling");
            }
            // Headless background completion: a `background: true` call that
            // finished after the terminal model turn has no live loop to inject
            // into. Before settling, wait for in-flight calls and, if a
            // completion arrived, run one more turn so the model consumes it.
            if should_replay_background(
                result.aborted,
                termination.requested(),
                background.call_count(),
                settle_iterations,
            ) && background.wait_for_idle(DEFAULT_BACKGROUND_EXIT_WAIT).await
                && background.has_pending_follow_up().await
            {
                settle_iterations += 1;
                if paged_prompt_context_used || streamed_prompt_source.is_some() {
                    let mut guard = session.lock().await;
                    if let Some(manager) = guard.as_mut() {
                        manager.widen_to_full()?;
                    }
                }
                let projected_messages =
                    match crate::agent_session::project_optional_session_messages_off_thread(
                        &session,
                    )
                    .await
                    {
                        Ok(Some(messages)) => messages,
                        Ok(None) => result.context.messages.clone(),
                        Err(error) => return Err(error),
                    };
                run_context = Context {
                    system_prompt: result.context.system_prompt.clone(),
                    messages: projected_messages,
                    tools: result.context.tools.clone(),
                };
                continue;
            }
            break result;
        };
        if session_is_absent {
            // The run's final context is the in-memory transcript: the
            // starting/injected messages plus everything the loop produced.
            ephemeral_history = result.context.messages.clone();
        }
        // The run settled (the aborted tool call has already killed its process
        // tree and persisted its result). Release the signal handler's grace.
        run_active.store(false, Ordering::SeqCst);
        // The run is over: release the claim so a completion from here on is
        // stored/reported for the next prompt (or the exit settle) instead of
        // being injected into a loop that is not running.
        background.end_run();
        if termination.requested() {
            // A PROCESS termination signal (SIGINT/SIGTERM/SIGHUP or the
            // Windows console analog) aborted this run. Its handler owns the
            // conventional exit code and exits after the bounded grace; return
            // synchronously with the same code on this fast path instead of
            // sleeping a fixed fallback window that could race (and mask) the
            // handler's `process::exit`.
            std::process::exit(termination.exit_code());
        }

        // Persistence now happens per message DURING the run (the
        // `persist_message` sink above), matching upstream's per-message
        // `message_end` writes — the whole-turn batch write is gone. The
        // extension notifications still drain after the run settles (actionable
        // `appendEntry`/`sendMessage`/name/label side effects apply; Notify and
        // Status keep their diagnostic routing).
        if extensions.is_some() {
            let _ = drain_print_extension_notifications(
                plugins.as_ref(),
                extensions.as_ref(),
                &session,
                PrintNotificationPhase::Settled,
                Some(&prompt_abort),
                print_session_events.as_ref(),
            )
            .await;
        }
        // Post-run session-context refresh, the second half of
        // `AgentSession::push_session_context`'s "before every prompt and
        // after every run" contract: plugin replay caches (`todo`) must see
        // the messages this run appended (and any `appendEntry` side effect
        // the settle drain just persisted) before the NEXT positional prompt
        // in this same print invocation.
        if let Some(plugins) = &plugins {
            let snapshot = print_session_snapshot(&model, &session, Some(&ephemeral_history)).await;
            if let Some(service) = &print_session_service {
                service.set_entries(Arc::clone(&snapshot.entries));
            }
            plugins.update_session_context(snapshot);
        }
        // Upstream `_runAgentPrompt` emits `agent_settled` from its `finally`
        // (agent-session.ts:1849 → `_emitAgentSettled`), i.e. once per prompt
        // run on EVERY exit — success, error stop reason, abort — after the
        // queued side effects are flushed, with `aborted` = the run's abort
        // flag. The print host drives the loop itself instead of
        // `AgentSession::prompt`, so the settle emission lives here. One event
        // per run: an extension-command turn (`continue` above) never reaches
        // this point and emits none, matching upstream's early return from
        // `prompt()` BEFORE `_runAgentPrompt`.
        dispatch_print_agent_settled(plugins.as_ref(), extensions.as_ref(), result.aborted).await;
        // The same settle frame on the session-event stdout sink: upstream's
        // print-mode sink (`session.subscribe`, print-mode.ts:108-112) sees
        // `_emitAgentSettled`'s `_emit({type:"agent_settled"})` like any
        // other session event, so `--mode json` stdout ends
        // `... agent_end, agent_settled` — the settle boundary RPC mode also
        // forwards (rpc.rs releases its prompt claim on it; `agent_end` is
        // explicitly NOT the boundary there). Without this the JSON stream
        // carries no terminal settlement frame at all, and stdout consumers
        // that wait for `agent_settled` (PIR-BIN-027) can only fall back to
        // process exit. Text mode's sink is `None` and stays silent, like
        // upstream's text print mode. Written through the JSON writer ONLY:
        // the plugin faces already received the settle event from the direct
        // dispatch above, and `print_session_events` would forward it to the
        // bridge a second time.
        if let Some(sink) = &print_json_events {
            sink(&SessionEvent::AgentSettled {
                aborted: result.aborted,
            });
        }
        // Upstream print-mode.ts:139-156 treats an `error` OR `aborted`
        // stopReason as a process failure. Text mode reproduces that with its
        // `Err` return below (the process exits 1 after the error reaches
        // stderr). JSON mode keeps the terminal message IN the event stream
        // (`turn_end` + `agent_end`, the shape a JSON consumer reads) and no
        // second `turn_end` is re-emitted here (A18/A24: duplicate turn=0
        // after agent_end); its exit status is decided after this block, from
        // the same final result (see [`TERMINAL_ERROR_EXIT_CODE`]).
        if matches!(
            result.terminal.stop_reason,
            pir_ai_types::StopReason::Error | pir_ai_types::StopReason::Aborted
        ) {
            if result.aborted {
                // A non-termination abort can only come from an extension's
                // `ctx.abort()` (process termination is handled above). It
                // settles normally — Settled drain + `agent_settled` already
                // ran — and must not stop the remaining positional prompts;
                // upstream's text-mode abort→exit-1 path is the operator
                // cancellation path, which `termination` owns.
                crate::ext_diag!(
                    "[ext] prompt run aborted by an extension; continuing with the next prompt"
                );
            } else if options.mode != OutputMode::Json {
                // Upstream: `errorMessage || "Request " + stopReason`.
                let error_text = result
                    .terminal
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("Request {}", result.terminal.stop_reason));
                // The text-mode error return leaves no stdout payload to
                // deliver into, so in-flight background calls are aborted
                // immediately (never waited for, never left dangling) and
                // reported on stderr. The session-teardown abort
                // (`AgentSession::drop`) is the interactive counterpart.
                for status in background.abort_in_flight().await {
                    eprintln!(
                        "{}",
                        background_abort_diagnostic(&status, "the run ended with a terminal error")
                    );
                }
                if let Some(plugins) = &plugins {
                    plugins.shutdown().await;
                }
                // The failed run's diagnostics still land before the error
                // propagates (stderr; text mode emits no JSON frames).
                finish_run_diagnostics(&run_diagnostics, options.mode);
                return Err(anyhow::anyhow!(error_text));
            }
        }
        // The reported text is the LAST assistant message of the run
        // (upstream reads `state.messages[messages.length - 1]`).
        has_final_text_block = result
            .terminal
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text(_)));
        final_text = result
            .terminal
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Terminal exit status of this prompt, read from its final result
        // exactly like upstream's post-loop `state.messages[last]` check, so
        // the LAST positional prompt's disposition wins (an earlier failed
        // prompt followed by a successful one exits 0, matching upstream).
        if options.mode == OutputMode::Text {
            // Text mode only (upstream `if (mode === "text")`): the partial
            // text was already captured above and is still written to stdout;
            // the truncation warning goes to stderr and the process exits 1.
            exit_code = match truncation_notice(result.terminal.stop_reason) {
                Some(warning) => {
                    eprintln!("{warning}");
                    1
                }
                None => 0,
            };
        } else {
            // `--mode json`: the terminal error stays in the stream, but the
            // PROCESS must not report success (PIR-BIN-037: upstream's exit-1
            // path covers invocation failures such as a missing credential,
            // and a CI job checking only the exit code must not read a
            // terminal `stopReason: "error"` as a passing run). An extension
            // abort settles as a normal (0) run, which the `aborted` arm above
            // already treats as a continuation, not a failure.
            //
            // `docs/cli.md` promises `--mode json` reports the SAME codes as
            // text mode, so a truncated final answer (`length`) is exit 1
            // here too: the text branch has always warned and exited 1, and
            // leaving JSON at 0 made the same truncated/empty response look
            // successful to a JSON consumer. The warning still goes to stderr.
            exit_code = json_terminal_exit_code(result.terminal.stop_reason);
            if truncation_notice(result.terminal.stop_reason).is_some() {
                eprintln!("{TRUNCATION_WARNING}");
            }
        }
    }
    // Background calls that outlived the last prompt: the host waits (bounded,
    // `DEFAULT_BACKGROUND_EXIT_WAIT`) for their completions — a completion
    // that landed while a later prompt ran was already injected into that
    // live run, an out-of-run completion lands in the transcript and in the
    // report log — then ABORTS what is still running. Losing a result must
    // never be silent: every aborted call is reported on stderr in both
    // modes, and in `--mode json` as a same-shaped `background_tool_end`
    // frame (text mode turns the loss into exit 1 below). A completion whose
    // call settled but whose DELIVERY outlived the budget and the abort grace
    // has nothing left to abort and is reported through
    // `BackgroundExit::undelivered` below — the last disposition of the exit
    // rule, and the reason it has no silent arm.
    let background_exit = background.settle(DEFAULT_BACKGROUND_EXIT_WAIT).await;
    if background_exit.timed_out {
        let reason = format!(
            "still running {} ms after the last prompt finished",
            DEFAULT_BACKGROUND_EXIT_WAIT.as_millis()
        );
        for status in &background_exit.aborted {
            eprintln!("{}", background_abort_diagnostic(status, &reason));
            if options.mode == OutputMode::Json {
                crate::coding_agent::json::print_session_event(&background_abort_event(
                    status, &reason,
                ));
            }
        }
        // Text mode: the run started calls whose results never arrived, so
        // the process exits nonzero (the upstream text-mode convention for a
        // run that could not deliver what it promised). Json mode stays
        // in-band (the abort frames above are the report), like every other
        // json-mode failure.
        if options.mode == OutputMode::Text {
            exit_code = 1;
        }
    }
    // The one disposition with nothing to abort and no call left in flight:
    // a completion task that outlived both the budget and the abort grace is
    // still mid-delivery (the event was emitted before persistence, so the
    // frame is visible in `--mode json`; a transcript entry or a follow-up
    // injection may be incomplete). Neither a call nor a result may vanish
    // silently, so this is reported on stderr in both modes — and text mode
    // exits nonzero like every other missing-result exit.
    if background_exit.undelivered > 0 {
        eprintln!(
            "pir: {} background completion(s) were still being delivered at exit",
            background_exit.undelivered
        );
        if options.mode == OutputMode::Text {
            exit_code = 1;
        }
    }
    // Text mode: append one framed block per observed completion (the
    // `backgroundToolResult` frames, settle order), so a result that arrived
    // after the final answer is still visible on stdout.
    if options.mode == OutputMode::Text {
        final_text = text_with_background_reports(&final_text, &background.reports());
    }
    // A run whose own verification gate ended UNVERIFIED must not look like a
    // successful one to the caller. The mode plugin publishes its phase as a
    // live status cell (`mode_phase`), which is the register that exists even
    // when no journal was opened — a plain normal run with `--check` arms the
    // floor without ever writing `.foreman.jsonl`. Read it while the host is
    // still alive, before `shutdown` clears the cells.
    //
    // `REWORK` counts too: it is the gate's open state, and a run can settle
    // there when the host drops the gate's last `agent_before_settle`
    // continuation (the shared iteration cap is also spent by background
    // completions). A gate that never passed must not exit zero (measured: a
    // `pir foreman run` whose journal ended at REWORK exited 0 while the
    // final text claimed a passing review).
    //
    // The gate itself lives in the mode builtin, which is compiled only with
    // `subagent`; a `print`-only host has no gate to have failed.
    #[cfg(feature = "subagent")]
    let unverified_phase = plugins.as_ref().and_then(|plugins| {
        plugins
            .statuses()
            .into_iter()
            .find(|(key, _)| key == crate::plugins::builtin::mode::PHASE_STATUS_KEY)
            .map(|(_, text)| text)
    });
    #[cfg(feature = "subagent")]
    let unverified = unverified_phase
        .as_deref()
        .is_some_and(|text| text.contains("UNVERIFIED") || text.contains("REWORK"));
    #[cfg(not(feature = "subagent"))]
    let unverified = false;
    // The verdict must be machine-readable, not only an exit status: a JSONL
    // consumer that ignores the process code would otherwise take the model's
    // final text for a result. The reason names the actual gate state instead
    // of assuming a declared `--check` (a foreman run has none).
    #[cfg(feature = "subagent")]
    if unverified {
        if let Some(phase) = unverified_phase.as_deref() {
            if options.mode == OutputMode::Json {
                let line = serde_json::json!({
                    "type": "session_unverified",
                    "phase": phase,
                    "reason": "the verification gate never passed; the preceding text is the \
                               model's claim, not a verified result",
                });
                let _ = crate::coding_agent::output::write_stdout_line(&line.to_string());
            }
        }
    }
    // A verification note the gate could not deliver through `notify` (print
    // has no UI): "the check passed only after workspace writes". Printed on
    // stderr so a verified run still tells the human how it got there.
    #[cfg(feature = "subagent")]
    if let Some(plugins) = &plugins {
        if let Some((_, note)) = plugins
            .statuses()
            .into_iter()
            .find(|(key, _)| key == crate::plugins::builtin::mode::VERIFICATION_NOTE_STATUS_KEY)
        {
            eprintln!("pir: {note}");
        }
    }
    // The plugin host's lifecycle ends with the run (the session does the
    // same on teardown). A no-op while nothing connected.
    if let Some(plugins) = &plugins {
        plugins.shutdown().await;
    }
    // Run diagnostics (PI_TIMING=1): stderr block, plus the final JSON frame
    // in --mode json. Emitted after every event line, before the outcome.
    finish_run_diagnostics(&run_diagnostics, options.mode);
    Ok(PrintOutcome {
        emit_stdout_line: has_final_text_block || !background.reports().is_empty(),
        text: final_text,
        exit_code,
        unverified,
    })
}

/// The `--mode json` terminal exit code, shared with text mode's codes.
///
/// `docs/cli.md` promises both modes report the same codes. A terminal
/// `error` and a truncated final answer (`stopReason: "length"`) are both
/// "the request itself failed" (exit 1); everything else exits 0. Before this
/// was shared, JSON exited 0 for `length` while text exited 1 for the same
/// truncated/empty response.
fn json_terminal_exit_code(stop_reason: pir_ai_types::StopReason) -> i32 {
    if stop_reason == pir_ai_types::StopReason::Error || truncation_notice(stop_reason).is_some() {
        return TERMINAL_ERROR_EXIT_CODE;
    }
    0
}

/// One materialized linear paged transcript plus the exact session state it
/// was built from (see [`print_paged_prompt_context`]).
struct PagedPromptPrefix {
    /// [`SessionManager::storage_generation`] at the build. Every rebuild of
    /// the resident list (reload, widen, trim, path swap) moves it; a pure
    /// append does not, which is what makes the extend sound.
    generation: u64,
    /// Id of the last entry the transcript ends at: the manager's leaf at the
    /// build, which the full builder proved was the file's last row.
    leaf: String,
    /// On-disk size of the session file at the build (measured before and
    /// after the read, required equal). The extend requires the current size
    /// to be exactly this plus the serialized new rows, so a row this manager
    /// did not append (foreign writer, truncate, rewrite) misses the fast path.
    on_disk_len: u64,
    /// The complete model transcript, byte-identically what the full linear
    /// builder produces for the same file.
    messages: Vec<Message>,
}

/// Build this prompt's linear paged transcript, reusing the previous prompt's
/// materialization when the session only GREW by plain rows.
///
/// `pir print` runs several positional prompts on one session, and every
/// prompt needs the complete model context. The full
/// [`SessionManager::build_paged_prompt_context`] reads and re-parses the whole
/// session file each time (2.84 MB x 10 turns at depth 1000), which is the
/// O(depth x turns) term of print's deep-session cost. From the second prompt
/// on, the transcript is exactly the cached one plus the rows the loop
/// appended since, so this extends the aggregate with those rows only.
///
/// Byte-identical by construction: a hit is taken only when
/// [`print_extend_paged_prompt_context`] can prove the appended rows are the
/// same selection a full read would make (same storage generation, same
/// linear chain, only message/state rows, leaf == last row, file size ==
/// recorded prefix + those rows). Any miss falls back to the unchanged full
/// read, so the request bytes can never differ from the pre-cache code.
fn print_paged_prompt_context(
    session: &crate::session_manager::SessionManager,
    cache: &mut Option<PagedPromptPrefix>,
) -> crate::Result<Option<Vec<Message>>> {
    if let Some(prefix) = cache.take() {
        if let Some(messages) = print_extend_paged_prompt_context(session, prefix) {
            // The extension is proven equal to a full read, so it becomes the
            // next prefix (one deep copy, only paid once per turn).
            *cache = print_paged_prompt_prefix(session, &messages);
            return Ok(Some(messages));
        }
    }
    // Boundary-race guard for the new stamp: the builder validates the file's
    // last row against the manager's leaf, but a row landing between its last
    // read byte and our size measurement would be counted into the stamp
    // without being in the transcript. Requiring an unchanged size across the
    // read makes the stamp describe exactly the bytes the builder consumed.
    let path = session.session_file().map(std::path::Path::to_path_buf);
    let file_len = |path: Option<&std::path::Path>| {
        path.and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.len())
    };
    let len_before = file_len(path.as_deref());
    let Some(context) = session.build_paged_prompt_context()? else {
        return Ok(None);
    };
    let len_after = file_len(path.as_deref());
    if len_before.is_some() && len_before == len_after {
        *cache = print_paged_prompt_prefix(session, &context.messages);
    }
    Ok(Some(context.messages))
}

/// The cache entry for a transcript just materialized from `session` at its
/// current leaf. `None` (no cache) whenever the identity cannot be pinned.
fn print_paged_prompt_prefix(
    session: &crate::session_manager::SessionManager,
    messages: &[Message],
) -> Option<PagedPromptPrefix> {
    let path = session.session_file()?;
    let leaf = session.leaf_id()?.to_owned();
    let on_disk_len = std::fs::metadata(path).ok()?.len();
    Some(PagedPromptPrefix {
        generation: session.storage_generation(),
        leaf,
        on_disk_len,
        messages: messages.to_vec(),
    })
}

/// Extend `prefix` by the resident entries appended after its leaf, proving
/// first that the result is what a full linear read would produce for the
/// current file. `None` = rebuild from storage.
fn print_extend_paged_prompt_context(
    session: &crate::session_manager::SessionManager,
    mut prefix: PagedPromptPrefix,
) -> Option<Vec<Message>> {
    use crate::session_manager::FileEntry;
    if !session.is_paged() || session.storage_generation() != prefix.generation {
        return None;
    }
    let path = session.session_file()?;
    // The resident leaf path (shared handles: Arc bumps, no transcript deep
    // clone). A linear session's path is its file order — the order the full
    // builder reads — and a paged manager's path starts at the tail window.
    let branch = session.branch_path_shared(None);
    let cached_index = branch
        .iter()
        .position(|item| item.entry().id() == Some(prefix.leaf.as_str()))?;
    // This prompt always appended its own user row first, so an empty tail
    // means the cache is being asked about a state it was not built for.
    let new_entries = branch.get(cached_index + 1..)?;
    if new_entries.is_empty() {
        return None;
    }
    // The linear invariant the full builder enforces by re-reading: every row
    // chains onto the previous one, and only plain messages and state rows
    // exist in the delta (a compaction / branch summary / custom message /
    // context edit changes the meaning of already-projected rows and takes the
    // full path, exactly like the builder's `Ok(None)`).
    let mut expected_parent = prefix.leaf.as_str();
    let mut row_bytes = 0u64;
    for item in new_entries {
        let file_entry: &FileEntry = item.entry();
        if file_entry.parent_id() != Some(expected_parent) {
            return None;
        }
        match file_entry {
            FileEntry::Message(_)
            | FileEntry::ThinkingLevelChange(_)
            | FileEntry::ModelChange(_)
            | FileEntry::Usage(_)
            | FileEntry::Label(_)
            | FileEntry::SessionInfo(_)
            | FileEntry::Custom(_) => {}
            _ => return None,
        }
        // The row's written size (`encode_entry_row` is `to_writer` + '\n'),
        // so the on-disk stamp can prove no foreign row sits in between.
        row_bytes = row_bytes.checked_add(serde_json::to_vec(file_entry).ok()?.len() as u64 + 1)?;
        expected_parent = file_entry.entry_id();
    }
    // The manager's leaf must BE the last row, or the delta is not the path.
    if session.leaf_id() != Some(expected_parent) {
        return None;
    }
    let on_disk = std::fs::metadata(path).ok()?.len();
    if on_disk != prefix.on_disk_len.checked_add(row_bytes)? {
        return None;
    }
    for item in new_entries {
        crate::session_manager::projection::push_entry_context_messages(
            item.entry(),
            &mut prefix.messages,
        );
    }
    Some(prefix.messages)
}

#[cfg(test)]
mod exit_code_tests {
    use super::*;
    use pir_ai_types::StopReason;

    #[test]
    fn a_truncated_answer_is_a_failed_request_in_json_mode_too() {
        // Text mode already warns and exits 1 for the same reason; the JSON
        // path must agree (docs/cli.md: both modes report the same codes).
        assert!(truncation_notice(StopReason::Length).is_some());
        assert_eq!(json_terminal_exit_code(StopReason::Length), 1);
    }

    #[test]
    fn a_terminal_error_and_a_normal_stop_keep_their_codes() {
        assert_eq!(json_terminal_exit_code(StopReason::Error), 1);
        assert_eq!(json_terminal_exit_code(StopReason::Stop), 0);
    }
}

#[cfg(test)]
mod paged_prefix_tests {
    use super::*;
    use crate::session_manager::SessionManager;
    use pir_ai_types::{ContentBlock, TextContent, UserMessage, UserRole};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-print-onturn-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text: text.to_owned(),
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp: 1,
        })
    }

    fn wire(messages: &[Message]) -> Vec<u8> {
        serde_json::to_vec(messages).expect("serialize")
    }

    /// A depth-N session reopened through the paged (tail-window) reader, the
    /// exact state print's widening path starts from.
    fn paged_fixture(label: &str) -> (std::path::PathBuf, SessionManager) {
        let dir = temp_dir(label);
        let mut manager = SessionManager::create("C:\repo", &dir).expect("create session");
        for turn in 0..6 {
            manager
                .append_message(user(&format!("turn {turn} {}", "x".repeat(512))))
                .expect("append fixture turn");
        }
        let path = manager.path().to_path_buf();
        drop(manager);
        let manager = SessionManager::open_paged(&path, 512, 2).expect("open paged fixture");
        assert!(
            manager.is_paged(),
            "the fixture must start as a tail window"
        );
        (dir, manager)
    }

    /// The per-turn cache must produce EXACTLY the full read's transcript:
    /// same messages, same order, same timestamps (serialized byte equality).
    #[test]
    fn the_extended_prompt_context_is_byte_identical_to_a_full_read() {
        let (dir, mut manager) = paged_fixture("identical");
        let mut cache: Option<PagedPromptPrefix> = None;
        // Turn 1 has no cache: the unchanged full read (the pre-change path).
        manager.append_message(user("prompt 1")).expect("append");
        let first = print_paged_prompt_context(&manager, &mut cache)
            .expect("context")
            .expect("paged context");
        let full = manager
            .build_paged_prompt_context()
            .expect("full read")
            .expect("paged session");
        assert_eq!(wire(&first), wire(&full.messages), "first turn");
        // Turns 2..4 extend the cached prefix; every byte must still match.
        for turn in 2..5 {
            manager
                .append_message(user(&format!("prompt {turn}")))
                .expect("append prompt");
            let incremental = print_paged_prompt_context(&manager, &mut cache)
                .expect("context")
                .expect("paged context");
            let full = manager
                .build_paged_prompt_context()
                .expect("full read")
                .expect("paged session");
            assert_eq!(
                wire(&incremental),
                wire(&full.messages),
                "turn {turn} must match a full read byte-for-byte"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The extend itself (not just the wrapper) is the path compared above:
    /// pin it directly, so a silent full-read fallback cannot pass the test.
    #[test]
    fn the_extend_alone_reproduces_the_full_read() {
        let (dir, mut manager) = paged_fixture("extend");
        manager.append_message(user("prompt 1")).expect("append");
        let context = manager
            .build_paged_prompt_context()
            .expect("full read")
            .expect("paged session");
        let prefix = print_paged_prompt_prefix(&manager, &context.messages).expect("prefix");
        manager.append_message(user("prompt 2")).expect("append");
        let extended = print_extend_paged_prompt_context(&manager, prefix).expect("cache hit");
        let full = manager
            .build_paged_prompt_context()
            .expect("full read")
            .expect("paged session");
        assert_eq!(wire(&extended), wire(&full.messages));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A context edit rewrites already-projected rows: the fast path must
    /// refuse it and take the unchanged full-read/widen fallback.
    #[test]
    fn a_context_edit_forces_the_full_path() {
        let (dir, mut manager) = paged_fixture("edit");
        let first_id = manager.append_message(user("prompt 1")).expect("append");
        let context = manager
            .build_paged_prompt_context()
            .expect("full read")
            .expect("paged session");
        let prefix = print_paged_prompt_prefix(&manager, &context.messages).expect("prefix");
        manager
            .append_context_edit(&first_id, Some(serde_json::json!("redacted")))
            .expect("append edit");
        manager.append_message(user("prompt 2")).expect("append");
        assert!(
            print_extend_paged_prompt_context(&manager, prefix).is_none(),
            "a context edit must not be served from the append-only cache"
        );
        // The full builder agrees: this shape is not the linear transcript.
        assert!(manager
            .build_paged_prompt_context()
            .expect("full read")
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
