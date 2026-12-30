use super::*;

impl App {
    // The eight parameters are the interactive host's flat "startup inputs"
    // record, copied straight from the run-mode entry point; grouping them
    // into a struct would move the same fields behind one more name and every
    // caller would have to build it. Same treatment as the other host
    // factories (`build_session_agent` in server/session.rs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        configured: Option<PiConfiguredModel>,
        extension_paths: &[std::path::PathBuf],
        keybindings: Keybindings,
        ext: Option<Arc<ExtensionHandle>>,
        ext_dispatcher: Option<ExtDispatcher>,
        session_dir: SessionDirSource,
        tui_mode: TuiMode,
        resolved_thinking: Option<pir_core::ai::types::ThinkingLevel>,
    ) -> anyhow::Result<Self> {
        // Theme from settings (upstream `applyFromSettings`).
        set_theme_from_settings(Some(
            configured
                .as_ref()
                .and_then(|c| c.settings.theme.as_deref())
                .unwrap_or("system"),
        ));

        // Terminal capability overrides from settings (upstream
        // `setCapabilityOverrides(settingsManager.getTerminalCapabilityOverrides())`
        // at TUI start: `interactive-mode.ts:610`, `main.ts:873`). Pin the
        // markdown OSC-8 gate and the theme's color mode before the first
        // render; image support is consumed on demand through
        // `terminal_image::supports_images`. pir has no settings-reload hook,
        // so unlike upstream (`interactive-mode.ts:2061`) an override takes
        // effect at start only — recorded as a residual, not hidden.
        let capability_overrides = crate::terminal_image::overrides_from_terminal_settings(
            configured
                .as_ref()
                .and_then(|c| c.settings.terminal.as_ref()),
        );
        crate::markdown::set_global_hyperlinks(capability_overrides.hyperlinks);
        set_color_mode_override(capability_overrides.true_color);

        let terminal = crate::core::Terminal::new();
        let mut core = TuiCore::new(terminal);
        // DIRTY2: bound one frame's dirty-row assembly; deferred blocks
        // repaint on the following 16 ms frame. 0 (the default) is the old
        // unbounded behaviour.
        core.set_frame_row_budget(4096);
        // FIX-B05: raw mode first, then clear the Windows console's QuickEdit
        // flag; with it still set, a mouse selection suspends console output
        // and freezes the TUI. Best-effort; non-Windows is a no-op. The
        // sequence lives in `startup_terminal_modes`, so a recorder test pins
        // the order without needing a real console (P3-新-2).
        startup_terminal_modes(&mut RealTerminalModeOps)?;
        // The surface is ours from here on. The startup guard in the event
        // loop (created before this call, so it also covers an `App::new`
        // panic) only cleans up when this flag is set; a failure before raw
        // mode leaves it false and emits no teardown sequences.
        mark_tui_thread_owns_terminal();
        let mut out = std::io::stdout();
        // Upstream `tuiMode`: fullscreen (default) owns the alternate screen;
        // regular keeps the main screen so the terminal's native scrollback
        // accumulates (upstream `TuiMainScreen`; the diff renderer is
        // screen-mode agnostic — only the 1049 enter/leave differs).
        let fullscreen = tui_mode == TuiMode::Fullscreen;
        // Live mode flag shared with the frame decorator and the runtime
        // switcher: `switchTuiMode` toggles it so alt-screen interactions
        // apply (or stop applying) without rebuilding the component tree.
        let fullscreen_flag = Arc::new(AtomicBool::new(fullscreen));
        // P0.3: with the alt screen active the frame IS the screen, so the
        // follow render may paint a window of the materialized transcript
        // instead of assembling a frame proportional to the whole transcript
        // (see `TuiCore::set_windowed_viewport`). Regular mode keeps the
        // main-screen native-scrollback behavior byte-for-byte.
        core.set_windowed_viewport(fullscreen);
        // P2-6: never leak raw mode when the alternate screen is unavailable.
        if fullscreen {
            if let Err(error) = out.execute(EnterAlternateScreen) {
                // FIX-B05: startup failed after raw mode — restore the
                // QuickEdit flag (and the VT input bit, a no-op before the
                // opt-in step below), or the user's console stays in the
                // no-selection mode for the rest of the session.
                let _ = teardown_terminal_modes(&mut RealTerminalModeOps);
                return Err(error.into());
            }
        }
        // Start from a blank console in both modes: terminals may reuse the
        // alternate buffer (fullscreen) and the main screen still shows the
        // shell's previous output (regular). Upstream's interactive start
        // clears the screen before the first frame.
        let _ = out.execute(Clear(ClearType::All));
        let _ = out.execute(MoveTo(0, 0));
        // Bracketed paste: terminals delivering `Event::Paste` batches are
        // inserted verbatim; failure to enable is non-fatal.
        let _ = out.execute(EnableBracketedPaste);
        // Mouse capture belongs to the ALTERNATE screen only. There the frame
        // IS the screen, so the alt-screen interaction family (wheel scroll,
        // selection, scrollbar, hyperlinks) has to receive the wheel itself —
        // upstream enables button+motion tracking with SGR encoding in
        // `tui-alt-screen.ts` (crossterm's `EnableMouseCapture` is the
        // all-motion SGR equivalent).
        //
        // Regular (main-screen) mode never captures the mouse: it relies on
        // the terminal's own scrollback and selection (upstream `TuiMainScreen`
        // installs no mouse tracking). Capturing here would hand the wheel
        // reports to the app, which disables the native wheel/scrollback and
        // selection and — since `handle_main_screen_mouse` only serves a left
        // press — swallow the wheel entirely. Consequence: the W11-C
        // main-screen click family (editor hit-test, selector click) is
        // therefore inactive in regular mode unless a future explicit setting
        // opts into capture; the handler stays wired for that case.
        //
        // Restored by `cleanup_terminal` on every exit path (restore guard +
        // panic hook), mirroring the bracketed-paste safety net.
        if fullscreen {
            let _ = out.execute(EnableMouseCapture);
        }
        // Upstream `enableWindowsVTInput` (terminal.ts:414-427) is the
        // DEFAULT Windows input mode: after raw mode (which resets the console
        // flags) the TUI installs `ENABLE_VIRTUAL_TERMINAL_INPUT`, and the
        // input loop owns the resulting VT byte stream through
        // `ConsoleVtInputDecoder` (see `win_batch_input`). The console then
        // reports a bracketed paste's `ESC [ 2 0 0 ~` / `ESC [ 2 0 1 ~`
        // markers and a literal `\x03` byte instead of swallowing the markers
        // and synthesizing a genuine Ctrl+C key record — the ConPTY paste
        // data-loss defect. Crossterm's `INPUT_RECORD` parser cannot
        // round-trip that translation (special keys arrive as literal
        // characters or vanish), so it is kept only as the fallback for a
        // console that refuses the mode: `PIR_TUI_VT_INPUT=0` forces the old
        // record path, and a failed `SetConsoleMode` falls back on its own.
        // `cleanup_terminal` restores the previous console mode.
        let vt_input_requested =
            vt_input_enabled(std::env::var("PIR_TUI_VT_INPUT").ok().as_deref());
        #[cfg(windows)]
        if vt_input_requested {
            // Anything crossterm parsed before this point (trust-prompt
            // type-ahead) is valid under the record parser; park it for the
            // event loop before the console switches to VT bytes.
            drain_early_crossterm_events();
        }
        enable_vt_input_if(&mut RealTerminalModeOps, vt_input_requested);

        // Ctrl+O tool expansion, shared with the transcript blocks
        // (upstream `app.tools.expand`). When an extension runtime exists this
        // is THE runtime's cell (`ctx.ui.getToolsExpanded` /
        // `setToolsExpanded`): the extension face and the TUI read and write
        // one `Arc<AtomicBool>`, never two copies.
        let tools_expanded: Arc<AtomicBool> = ext
            .as_ref()
            .map(|extensions| extensions.tools_expanded_cell())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let tools_expanded_seen = tools_expanded.load(Ordering::SeqCst);
        // `outputPad` (upstream `SETTINGS_DEFAULTS.outputPad` 1; the schema
        // admits 0|1): the transcript's horizontal inset, read once here and
        // moved live by the `/settings` row.
        let startup_output_pad = configured
            .as_ref()
            .and_then(|c| c.settings.output_pad)
            .map(|pad| usize::from(pad.min(1)))
            .unwrap_or(1);
        let chat: Arc<Mutex<ChatContainer>> = {
            // Ctrl+O expansion is shared with the transcript up front so every
            // builtin tool block reads it live (upstream `toolOutputExpanded`
            // → `ToolExecutionComponent.setExpanded`).
            let mut chat = ChatContainer::new();
            chat.set_tools_expanded(Arc::clone(&tools_expanded));
            chat.set_output_pad(startup_output_pad);
            Arc::new(Mutex::new(chat))
        };
        let chat_blocks = Arc::new(Mutex::new({
            let mut blocks = ChatBlockCache::new(
                Arc::clone(&tools_expanded),
                configured
                    .as_ref()
                    .is_some_and(|c| c.settings.hide_thinking_block.unwrap_or(false)),
            );
            blocks.set_output_pad(startup_output_pad);
            blocks
        }));
        let chat_revision = Arc::new(AtomicU64::new(0));
        let transcript_epoch = Arc::new(AtomicU64::new(0));
        // The transcript's per-view switch: `None` (pre-handoff) keeps the main
        // agent view; the agent-view cycle flips it to a subagent run. The
        // subagent arm's state is rebuilt by the app when the focused run or
        // its transcript changes.
        let agent_view_cell: Arc<std::sync::RwLock<Option<crate::app::AgentView>>> =
            Arc::new(std::sync::RwLock::new(None));
        let agent_view_subagent: Arc<Mutex<SubagentChatView>> =
            Arc::new(Mutex::new(SubagentChatView::default()));
        let editor = Arc::new(Editor::new());
        let autocomplete_provider = Arc::new(CombinedAutocompleteProvider::with_builtin_commands(
            std::env::current_dir().unwrap_or_default(),
        ));
        // `/model` argument candidates (upstream
        // `modelCommand.getArgumentCompletions`) are installed by the
        // `refresh_model_completions` call right after construction, which can
        // reuse the startup environment's model list instead of cloning every
        // registry model here.
        let autocomplete: Arc<Mutex<Option<AutocompletePopup>>> = Arc::new(Mutex::new(None));
        let footer_state = FooterState {
            cwd: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            model_id: configured
                .as_ref()
                .map(|c| c.model.id.clone())
                .unwrap_or_else(|| "no-model".to_string()),
            model_provider: configured
                .as_ref()
                .map(|c| c.model.provider.clone())
                .unwrap_or_default(),
            model_reasoning: configured
                .as_ref()
                .map(|c| c.model.reasoning)
                .unwrap_or(false),
            // PIR-TUI-032: the footer is seeded from the SAME resolved +
            // clamped level the worker's `WorkerOverrides.thinking` carries
            // (`startup_thinking_level`), so `--thinking high`, a `--model
            // m:high` suffix, a settings default and the no-setting case all
            // paint the effort the first request actually sends. Seeding from
            // `settings.default_thinking_level` alone painted `thinking off`
            // for every CLI/suffix choice. No configured model (the
            // `/login`-pending surface) keeps the old `off` placeholder.
            thinking_level: configured
                .as_ref()
                .map(|c| {
                    startup_thinking_level(
                        &c.model,
                        resolved_thinking,
                        c.settings.default_thinking_level,
                    )
                    .wire_key()
                    .to_string()
                })
                .unwrap_or_else(|| "off".to_string()),
            context_window: configured
                .as_ref()
                .map(|c| c.model.context_window)
                .unwrap_or(0),
            ..FooterState::default()
        };
        let footer = Arc::new(Footer::new(footer_state.clone()));
        // Factory-backed extension footer/header (`ctx.ui.setFooter` /
        // `setHeader`, prelude `footerFactory`/`headerFactory`) and the custom
        // working indicator (`ctx.ui.setWorkingIndicator`). Shared by the
        // notification drain (registration), the tick loop (refresh) and the
        // dock/header components (render).
        let factory_footer: Arc<Mutex<Option<FactoryWidget>>> = Arc::new(Mutex::new(None));
        let factory_header: Arc<Mutex<Option<FactoryWidget>>> = Arc::new(Mutex::new(None));
        let working_indicator: Arc<Mutex<Option<WorkingIndicatorFrames>>> =
            Arc::new(Mutex::new(None));

        // Startup header: logo + keybinding hints (upstream compact shape).
        // Header lines hold RAW text; theme styling is applied at render
        // time so `setTheme` live swaps restyle them (P2-12).
        // `quietStartup: true` hides the header entirely; `--verbose`
        // (PIR_VERBOSE, set in main.rs) overrides both quiet modes (upstream
        // `shouldShowStartupHeader`, interactive-mode.ts:1423-1425).
        let quiet_startup = configured
            .as_ref()
            .map(|c| {
                c.settings
                    .quiet_startup
                    .clone()
                    .unwrap_or(pir_core::config::settings::QuietStartup::Enabled(false))
            })
            .unwrap_or(pir_core::config::settings::QuietStartup::Enabled(false));
        let startup_verbose = std::env::var("PIR_VERBOSE").is_ok_and(|value| value == "1");
        let show_startup_header = startup_verbose
            || quiet_startup != pir_core::config::settings::QuietStartup::Enabled(true);
        let mut content: Container = Container::new();
        // Resolved `fullscreenScrollbar` (upstream `getFullscreenScrollbar`,
        // default "auto"). `"always"` reserves the transcript's last column,
        // which the transcript wrapper below needs at render time.
        let scrollbar_mode = configured
            .as_ref()
            .and_then(|c| c.settings.fullscreen_scrollbar)
            .map(|mode| match mode {
                pir_core::config::settings::FullscreenScrollbar::Auto => ScrollbarMode::Auto,
                pir_core::config::settings::FullscreenScrollbar::Always => ScrollbarMode::Always,
                pir_core::config::settings::FullscreenScrollbar::Hidden => ScrollbarMode::Hidden,
            })
            .unwrap_or(ScrollbarMode::Auto);
        // The header slot: the built-in startup header rows, replaced by the
        // `ctx.ui.setHeader` factory's cached lines once registered (upstream
        // swaps the header container's child; `setHeader(undefined)` restores
        // the built-in header). The built-in rows are derived lazily in
        // `render_builtin` from the live `tools_expanded` value (PIR-TUI-030),
        // so ctrl+o can expand the startup key list after construction; the
        // hints resolve from the LIVE keybinding registry (upstream `keyText`
        // over `getKeybindings()`, interactive-mode.ts:1021-1056).
        let header_keybindings: Arc<std::sync::RwLock<(u64, Keybindings)>> =
            Arc::new(std::sync::RwLock::new((0, keybindings.clone())));
        content.add_child(ExtensionHeaderSlot {
            builtin: Mutex::new(Vec::new()),
            show_builtin: show_startup_header,
            expanded: Arc::clone(&tools_expanded),
            built_for: Mutex::new(None),
            keybindings: Arc::clone(&header_keybindings),
            custom: Arc::clone(&factory_header),
        });
        content.add_child(AgentViewComponent {
            main: SharedChat {
                chat: Arc::clone(&chat),
                revision: Arc::clone(&chat_revision),
                blocks: Arc::clone(&chat_blocks),
            },
            view: Arc::clone(&agent_view_cell),
            subagent: Arc::clone(&agent_view_subagent),
        });
        // Upstream `createChatViewport` wraps the document container in the
        // transcript `ScrollView`; with `scrollbar: "always"` that view renders
        // its child one column narrower and pads the freed column, which the
        // scrollbar then paints (`ScrollView.getContentWidth`/`render`). The
        // dock stays a sibling and keeps the full width. Regular mode has no
        // scroll view (the terminal's own scrollback), so it never reserves.
        // The flag is LIVE: a runtime `switchTuiMode` recomputes it.
        let transcript_reserves_scrollbar_flag = Arc::new(AtomicBool::new(
            fullscreen && scrollbar_mode == ScrollbarMode::Always,
        ));
        core.push_content(Box::new(
            crate::core::ReservedScrollbarColumn::with_live_flag(
                content,
                false,
                Arc::clone(&transcript_reserves_scrollbar_flag),
            ),
        ));

        // Apply the thinking border color.
        let thinking = footer_state.thinking_level.clone();
        editor.set_border_color(with_theme(|theme| theme.thinking_border(&thinking)));

        let title = terminal_title(None, &footer_state.cwd);
        core.terminal().set_title(&title);

        // Extension dialog overlay slot: the shared Arc is both the open
        // state and the dock's render slot (one source of truth).
        let dialog: Arc<Mutex<Option<DialogOverlay>>> = Arc::new(Mutex::new(None));
        // P0-5: the dock and the event loop share the SAME state Arcs —
        // working indicator, spinner, pending-message lines and extension
        // widgets — so loop updates are visible to the dock components.
        let widgets_above: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let widgets_below: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        // Factory-backed extension widgets: one registry shared by the drain
        // (registrations/repaint signals), the tick loop (refresh) and the
        // dock's render (cached lines).
        let factory_widgets: Arc<Mutex<Vec<FactoryWidget>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_steering: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_follow_up: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        // See `App::pending_echoes`: submit-ordered display spellings whose
        // `entry_appended` echo the optimistic bubble already painted.
        let pending_echoes: Arc<Mutex<std::collections::VecDeque<String>>> =
            Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let dequeue_hint: Arc<Mutex<String>> =
            Arc::new(Mutex::new(keybindings.hint_key_text("app.message.dequeue")));
        let working_message: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // Transport-retry countdown (upstream `RetryStatusIndicator`'s
        // `CountdownTimer`): shared with the dock, which renders the
        // countdown text in place of the working indicator.
        let retry_countdown: Arc<Mutex<Option<RetryCountdown>>> = Arc::new(Mutex::new(None));
        // Visible by default; only `ctx.ui.setWorkingVisible` flips it.
        let working_visible: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));
        let spinner: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        // Running background tool calls (`TOOL-BACKGROUND-SCOPE.md` §4): the
        // worker reports the session registry's snapshot after every tool
        // lifecycle edge; the dock renders the compact `bg: N` marker in the
        // status line (shared Arc: the drain writes, the dock's render reads).
        let background_running: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        // Bottom dock height (rows), reported by the dock component on every
        // render and consumed by the windowed scroll path.
        let dock_height: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        // Live terminal height, shared with the dock so the editor's visible
        // content rows scale with the terminal (see `editor_rows_for`).
        let terminal_rows: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(core.rows().max(1)));
        // Editor cursor cell, recorded by the dock component on every render
        // and consumed by the renderer's hardware-cursor sync.
        let dock_cursor: Arc<Mutex<Option<(usize, usize)>>> = Arc::new(Mutex::new(None));
        // W11-C main-screen mouse geometry (the dock republishes it per frame).
        let dock_mouse_layout: Arc<Mutex<crate::core::DockMouseLayout>> =
            Arc::new(Mutex::new(crate::core::DockMouseLayout::default()));
        // Selector overlay state (model/thinking/tree), shared with the dock
        // so the ACTIVE selector renders in the dock's editor slot (upstream
        // `showSelector` swaps it into `editorContainer`,
        // interactive-mode.ts:4903-4905).
        let thinking_level: Arc<Mutex<String>> =
            Arc::new(Mutex::new(footer_state.thinking_level.clone()));
        let overlay: Arc<Mutex<Overlay>> = Arc::new(Mutex::new(Overlay {
            model: None,
            thinking: None,
            tree: None,
            scoped_models: None,
            settings: None,
            fork: None,
            sessions: None,
            trust: None,
            confirm: None,
            auth: None,
            auth_type: None,
            tree_label: None,
            tool_output: None,
            external: ExternalOverlaySlot::default(),
        }));
        core.push_content(Box::new(DockComponent {
            editor: Arc::clone(&editor),
            footer: Arc::clone(&footer),
            autocomplete: Arc::clone(&autocomplete),
            widgets_above: Arc::clone(&widgets_above),
            widgets_below: Arc::clone(&widgets_below),
            factory_widgets: Arc::clone(&factory_widgets),
            factory_footer: Arc::clone(&factory_footer),
            working_indicator: Arc::clone(&working_indicator),
            pending_steering: Arc::clone(&pending_steering),
            pending_follow_up: Arc::clone(&pending_follow_up),
            dequeue_hint: Arc::clone(&dequeue_hint),
            working: Arc::clone(&working_message),
            retry_countdown: Arc::clone(&retry_countdown),
            working_visible: Arc::clone(&working_visible),
            spinner: Arc::clone(&spinner),
            background_running: Arc::clone(&background_running),
            dialog: Arc::clone(&dialog),
            overlay: Arc::clone(&overlay),
            dock_height: Arc::clone(&dock_height),
            terminal_rows: Arc::clone(&terminal_rows),
            cursor_cell: Arc::clone(&dock_cursor),
            mouse_layout: Some(Arc::clone(&dock_mouse_layout)),
            thinking_level: Arc::clone(&thinking_level),
        }));
        core.set_dock_cursor_cell(Arc::clone(&dock_cursor));

        // Alt-screen interaction layer (search/selection/scrollbar/flash):
        // the renderer calls the decorator with the painted frame; the
        // interaction state lives behind an Arc the event loop shares.
        let alt: Arc<Mutex<AltScreenState>> = Arc::new(Mutex::new(AltScreenState::default()));
        let decorator_alt = Arc::clone(&alt);
        // Resolved `fullscreen*` settings (upstream `getFullscreen*` getters;
        // defaults: auto / copy-on-select / transcript).
        let alt_config = Arc::new(altscreen_search::LiveAltScreenConfig::new(
            AltScreenConfig {
                scrollbar: scrollbar_mode,
                copy_on_select: configured
                    .as_ref()
                    .and_then(|c| c.settings.fullscreen_copy_on_select)
                    .unwrap_or(true),
            },
        ));
        let exit_output = configured
            .as_ref()
            .and_then(|c| c.settings.fullscreen_exit_output)
            .map(|output| match output {
                pir_core::config::settings::FullscreenExitOutput::Transcript => {
                    FullscreenExitOutput::Transcript
                }
                pir_core::config::settings::FullscreenExitOutput::ResumeHint => {
                    FullscreenExitOutput::ResumeHint
                }
            })
            .unwrap_or(FullscreenExitOutput::Transcript);
        // `fullscreenWheelScrollLines` (upstream default "auto").
        let wheel = altscreen_search::wheel_from_setting(
            configured
                .as_ref()
                .and_then(|c| c.settings.fullscreen_wheel_scroll_lines)
                .and_then(|lines| lines.effective()),
        );
        core.set_decorator({
            let config = Arc::clone(&alt_config);
            let decorator_active = Arc::clone(&fullscreen_flag);
            let decorator_overlay = Arc::clone(&overlay);
            Some(Box::new(
                move |lines: &mut Vec<String>, context: altscreen_search::FrameDecorateContext| {
                    // A runtime `switchTuiMode("regular")` turns the alt-screen
                    // interaction layer off without rebuilding the tree. A
                    // floating custom overlay keeps painting in either mode
                    // (upstream overlays are not tied to the alt screen).
                    if decorator_active.load(Ordering::SeqCst) {
                        let mut state = decorator_alt
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // LIVE read: `/settings` may have moved
                        // `fullscreenScrollbar` / `fullscreenCopyOnSelect`
                        // after the mode switch, so the frame uses the current
                        // values instead of a startup snapshot.
                        let config = config.snapshot();
                        altscreen_search::decorate_frame(lines, context, &mut state, &config);
                    }
                    let overlay = decorator_overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    composite_floating_overlay(&overlay, lines);
                },
            )
                as Box<
                    dyn Fn(&mut Vec<String>, altscreen_search::FrameDecorateContext) + Send,
                >)
        });
        // The decorator above is installed for its whole lifetime so a
        // runtime `switchTuiMode` and floating overlays keep working, but in
        // regular mode with no floating overlay it paints nothing. Tell the
        // core so DIRTY2's raw-frame fast path (dirty markers, row budget)
        // stays alive instead of a no-op closure forcing a full scan per
        // frame.
        core.set_decorator_paint_probe({
            let decorator_active = Arc::clone(&fullscreen_flag);
            let decorator_overlay = Arc::clone(&overlay);
            Some(Box::new(move || {
                if decorator_active.load(Ordering::SeqCst) {
                    return true;
                }
                let overlay = decorator_overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                overlay.external.visible().is_some_and(|external| {
                    !external.is_hidden() && external.is_floating() && external.bounds().is_some()
                })
            }) as Box<dyn Fn() -> bool + Send>)
        });

        let _ = extension_paths;
        let hide_thinking = configured
            .as_ref()
            .is_some_and(|c| c.settings.hide_thinking_block.unwrap_or(false));
        // `autocompleteMaxVisible` (upstream editor.ts:380-381): the startup
        // snapshot; the `/settings` row updates the App field live below.
        let autocomplete_max_visible = configured
            .as_ref()
            .and_then(|c| c.settings.autocomplete_max_visible);
        Ok(Self {
            core,
            chat,
            chat_blocks,
            chat_revision,
            transcript_epoch,
            entry_delta: EntryDelta::default(),
            live_timer_tick: 0,
            editor,
            editor_rev: AtomicU64::new(0),
            raw_render_epoch: std::sync::Mutex::new(None),
            clipboard_pending: Arc::new(AtomicUsize::new(0)),
            editor_snapshot_rev: 0,
            autocomplete_provider,
            autocomplete,
            autocomplete_max_visible,
            keybindings,
            header_keybindings,
            extension_widgets_above: widgets_above,
            extension_widgets_below: widgets_below,
            factory_widgets,
            factory_footer,
            factory_header,
            factory_renders: RenderScheduler::new(crate::renderers::FACTORY_RENDER_COALESCE_WINDOW),
            custom_renders: RenderScheduler::new(crate::renderers::FACTORY_RENDER_COALESCE_WINDOW),
            factory_jobs: Mutex::new(None),
            custom_jobs: Mutex::new(None),
            working_indicator,
            extension_statuses: Arc::new(Mutex::new(Vec::new())),
            native_statuses: Arc::new(Mutex::new(Vec::new())),
            native_statuses_seen: Mutex::new(Vec::new()),
            working_message,
            working_visible,
            pending_steering,
            pending_follow_up,
            pending_echoes,
            dequeue_hint,
            footer,
            footer_cwd: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            footer_subscription: Mutex::new(FooterSubscriptionCache::default()),
            git_branch: None,
            git_branch_watcher_paused: Arc::new(AtomicBool::new(false)),
            context_percent: None,
            usage_totals: UsageTotals::default(),
            session_name: None,
            tabs: Vec::new(),
            active_path: None,
            agent_view: crate::app::AgentView::Main,
            plugin_host: None,
            agent_view_cell: Arc::clone(&agent_view_cell),
            agent_view_subagent: Arc::clone(&agent_view_subagent),
            background_running: Arc::clone(&background_running),
            bash_running: Arc::new(AtomicBool::new(false)),
            bash_request_seq: 0,
            active_bash_request: None,
            session_switch: SessionSwitchGate::default(),
            reload: ReloadGuard::default(),
            configured,
            tools_expanded,
            tools_expanded_seen,
            shutdown_requested: false,
            thinking_level,
            overlay,
            selector_query: Arc::new(Mutex::new(String::new())),
            spinner_frame: spinner,
            dialog,
            dialog_queue: Arc::new(Mutex::new(VecDeque::new())),
            pending_completions: Arc::new(Mutex::new(None)),
            renderer: ext.as_ref().map(|extensions| -> Arc<dyn RendererInvoker> {
                Arc::new(ExtensionRendererInvoker::new(Arc::clone(extensions)))
            }),
            renderer_defs: Arc::new(Mutex::new(serde_json::Value::Null)),
            renderer_defs_generation: 0,
            native_renderers: Arc::new(Mutex::new(None)),
            native_completions: Arc::new(Mutex::new(None)),
            native_dialogs: Arc::new(Mutex::new(None)),
            ext,
            ext_dispatcher,
            native_commands: Arc::new(Mutex::new(Vec::new())),
            plugin_shortcuts: Arc::new(Mutex::new(PluginShortcuts::default())),
            session: None,
            session_dir,
            scoped_refs: Arc::new(Mutex::new(Vec::new())),
            branch_summary_abort: Arc::new(Mutex::new(None)),
            branch_summary_running: Arc::new(AtomicBool::new(false)),
            tree_initial_selection: Arc::new(Mutex::new(None)),
            retry_countdown,
            fullscreen,
            fullscreen_flag,
            transcript_reserves_scrollbar: transcript_reserves_scrollbar_flag,
            alt,
            alt_config,
            wheel,
            dock_height,
            terminal_rows,
            hide_thinking,
            output_pad: startup_output_pad,
            osc_progress: false,
            exit_output,
            resource_paths: pir_core::coding_agent::resources::ResourcePathOptions::default(),
            transcript_reset: false,
            tree_entries: Vec::new(),
            cache_hit_rate: None,
            last_routed: None,
            ui_dirty: Arc::new(AtomicBool::new(false)),
            internal_replies: Arc::new(Mutex::new(std::collections::HashMap::new())),
            internal_settled: Arc::new(Mutex::new(Vec::new())),
            internal_next_id: std::sync::atomic::AtomicU64::new(1 << 32),
            event_tx: std::sync::Mutex::new(None),
            mouse_layout: Arc::clone(&dock_mouse_layout),
        })
    }

    /// The dirty flag background threads raise to force a repaint.
    pub(crate) fn request_ui_refresh(&self) {
        self.ui_dirty.store(true, Ordering::SeqCst);
    }

    /// The subagent run ids the agent-view cycle walks: one row per run the
    /// activity board currently holds, in board order.
    pub(crate) fn agent_run_ids(&self) -> Vec<u64> {
        self.plugin_host
            .as_ref()
            .map(|host| {
                host.subagent_run_rows()
                    .iter()
                    .filter_map(|row| row.get("id").and_then(serde_json::Value::as_u64))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Rebuild the subagent view's rendered state for the currently focused
    /// run: the bounded transcript is deserialized back into `Message`s (the
    /// host's JSON is the same wire form a replay reads) and run through the
    /// main transcript's entry builder, so the subagent view looks exactly
    /// like the main one.
    pub(crate) fn sync_agent_view(&mut self) {
        let view = self.agent_view;
        {
            let mut cell = self
                .agent_view_cell
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *cell == Some(view) {
                // Same arm as the last frame: the caller only needs a repaint
                // when the focused run's transcript actually moved, and that
                // decision is made below.
            } else {
                *cell = Some(view);
            }
        }
        let crate::app::AgentView::Subagent(id) = view else {
            self.request_ui_refresh();
            return;
        };
        let Some(row) = self.plugin_host.as_ref().and_then(|host| {
            host.subagent_run_rows()
                .into_iter()
                .find(|row| row.get("id").and_then(serde_json::Value::as_u64) == Some(id))
        }) else {
            self.request_ui_refresh();
            return;
        };
        let messages_len = row
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        let chat_len = row
            .get("chat")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        // The header is derived entirely from cheap scalars; compute it
        // BEFORE the unchanged guard so a live run's state/elapsed/turns/token
        // changes repaint the header even when the transcript counts do not.
        let agent = row
            .get("agent")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("subagent");
        let state = row
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("running");
        let elapsed = row
            .get("elapsed_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let turns = row
            .get("turns")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tokens = row
            .get("tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let header = format!(
            "● {agent} · {state} · {}s · {turns} turns / {} tok",
            elapsed / 1000,
            pir_core::text::format_tokens(tokens)
        );
        // A live run streams new messages; unchanged counts with the same
        // focused run AND the same header mean this frame has nothing new to
        // show (a re-render would rebuild the whole arm for identical bytes).
        // Check the counts BEFORE cloning: the focused transcript can be
        // thousands of JSON values, and this runs on every tick of the live
        // overlay.
        let unchanged = {
            let view = self
                .agent_view_subagent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            subagent_view_unchanged(
                view.run,
                view.message_count,
                view.chat_count,
                &view.header,
                id,
                messages_len,
                chat_len,
                &header,
            )
        };
        if unchanged {
            return;
        }
        let messages = row
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let chat = row
            .get("chat")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parsed: Vec<pir_core::ai::types::Message> = messages
            .iter()
            .filter_map(|message| serde_json::from_value(message.clone()).ok())
            .collect();
        let entries = transcript_entries_from_messages(parsed);
        let mut chat_container = ChatContainer::new();
        chat_container.set_tools_expanded(Arc::clone(&self.tools_expanded));
        chat_container.set_entries(&entries);
        let footer = "Esc back · ctrl+shift+s next".to_owned();
        // The coordination thread: a parent instruction (`↦`) and a child
        // report (`↤`) are marked apart from the child's model turns, so a
        // reader can tell "the parent asked for this" from "the child decided
        // this". Each line names its delivery mode.
        let coordination: Vec<String> = chat
            .iter()
            .map(|entry| {
                let from = entry
                    .get("from")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("parent");
                let kind = entry
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("steer");
                let text = entry
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let (arrow, label) = if from == "child" {
                    ("↤", "child → parent")
                } else {
                    ("↦", "parent → child")
                };
                with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Dim,
                        &format!("{arrow} {label} · {kind} · {text}"),
                    )
                })
            })
            .collect();
        let mut view = self
            .agent_view_subagent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        view.run = Some(id);
        view.message_count = messages.len();
        view.chat_count = chat.len();
        view.header = header;
        view.footer = footer;
        view.coordination = coordination;
        view.chat = chat_container;
        drop(view);
        self.request_ui_refresh();
    }

    /// Apply `outputPad` live (upstream `onOutputPadChange`): move the app
    /// copy, re-commit the whole-container transcript and every materialized
    /// per-entry block under the new inset, and publish a content revision so
    /// the next frame repaints it.
    pub(crate) fn set_output_pad(&mut self, output_pad: usize) {
        self.output_pad = output_pad;
        self.chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_output_pad(output_pad);
        self.chat_blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_output_pad(output_pad);
        self.chat_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an editor text change (any edit path). The per-tick drain uses
    /// the revision to decide whether the `ctx.ui.getEditorText()` snapshot
    /// needs rebuilding — `Editor::get_text()` joins every line, which an
    /// idle tick must not pay.
    pub(crate) fn note_editor_change(&self) {
        self.editor_rev.fetch_add(1, Ordering::SeqCst);
    }

    /// Claim the next `!`/`!!` bash request id and make it the active one (the
    /// completion echoes it back; a mismatch means the completion is stale).
    pub(crate) fn next_bash_request_id(&mut self) -> u64 {
        self.bash_request_seq = self.bash_request_seq.wrapping_add(1);
        self.active_bash_request = Some(self.bash_request_seq);
        self.bash_request_seq
    }

    /// Returns `true` when at least one presentation notification was
    /// applied (the render loop uses it to mark the frame dirty; the drain
    /// itself must run every tick because notifications arrive from the
    /// extension actor without a worker event). `ctx.ui.notify` notices are
    /// appended to `entries` directly so the caller's chat flush renders
    /// them in the same frame.
    pub(crate) fn drain_extension_notifications(&mut self, entries: &mut Vec<ChatEntry>) -> bool {
        // Native plugin statuses ride a separate channel (the worker's
        // `PluginHost::statuses` snapshot, shared through `native_statuses`):
        // a change here repaints the footer exactly like a JS `setStatus`
        // notification does.
        let mut applied = self.refresh_native_statuses();
        // `ctx.ui.setToolsExpanded` writes the shared cell between frames (no
        // notification rides it), so the drain is the observation point: a
        // moved value dirties the frame and every tool block restyles on this
        // tick. The TUI's own Ctrl+O write is caught here too (harmless: the
        // key path already marked the frame dirty).
        let expanded = self.tools_expanded.load(Ordering::SeqCst);
        if expanded != self.tools_expanded_seen {
            self.tools_expanded_seen = expanded;
            // Tool blocks restyle live from the shared cell; the transcript's
            // rendered rows move without an entry edit, so publish a content
            // revision for the frame cache AND move every per-entry block
            // revision (the block cache cannot infer this from the entries).
            self.chat_blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .bump_render_epoch();
            self.chat_revision.fetch_add(1, Ordering::Relaxed);
            applied = true;
        }
        // The shared extension handle is the same runtime the worker's
        // AgentSession drives. Drains are partitioned by notification class:
        // the TUI takes ONLY presentation notifications (status line,
        // widgets, working message, terminal title) — the session host takes
        // the actionable ones (steer/followUp queues, custom entries,
        // labels, model/thinking level) — so neither steals the other's
        // side effects. `ShutdownRequest` is the one deliberate exception:
        // the TUI owns the main loop, so it consumes the host-level exit
        // request below.
        let Some(extensions) = self.ext.as_ref() else {
            return applied;
        };
        // `ctx.shutdown()` is a HOST-level graceful exit, not a presentation
        // notification (the session consumer records it for headless hosts).
        // The TUI owns the main loop, so it takes the request here: an idle
        // request exits on the next tick, while one raised during a run waits
        // for that run to settle (upstream `shutdownHandler` sets
        // `shutdownRequested` and shuts down immediately only when the
        // session is idle; `checkShutdownRequested` covers `agent_settled`).
        // This is never an abort: the in-flight turn settles normally.
        let shutdown_requests = extensions.take_notifications(|notification| {
            matches!(
                notification,
                pir_core::extensions::Notification::ShutdownRequest
            )
        });
        if !shutdown_requests.is_empty() {
            self.shutdown_requested = true;
            applied = true;
        }
        let notifications =
            extensions.take_notifications(|notification| notification.is_presentation());
        applied |= !notifications.is_empty();
        for notification in notifications {
            match notification {
                pir_core::extensions::Notification::Notify { message, level } => {
                    // `ctx.ui.notify` → a transcript notice (upstream
                    // `showExtensionNotify` appends a message component).
                    entries.push(ChatEntry::Notice {
                        kind: match level.as_str() {
                            "error" => crate::app::NoticeKind::Error,
                            "warning" => crate::app::NoticeKind::Warning,
                            _ => crate::app::NoticeKind::Status,
                        },
                        text: message,
                    });
                }
                pir_core::extensions::Notification::Status { key, text } => {
                    // External overlay control events (`ctx.ui.custom`):
                    // `{"component": "<key>", "op": "repaint"}` from the
                    // component's `tui.requestRender()` stub, and
                    // `{"component": "<key>", "op": "done", "result": <json>}`
                    // from the factory's `done(result)` callback. The same
                    // reserved channel serves both faces, so completion runs
                    // through ONE settlement funnel. The key never reaches the
                    // status line.
                    if key == CUSTOM_OVERLAY_EVENT_KEY {
                        if let Some(event) = text
                            .as_deref()
                            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                        {
                            let component = event
                                .get("component")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            match event.get("op").and_then(serde_json::Value::as_str) {
                                Some("repaint") => {
                                    let visible = {
                                        self.overlay
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .external
                                            .find_key(component)
                                            .cloned()
                                    };
                                    if let Some(overlay) = visible {
                                        overlay.mark_dirty();
                                    }
                                }
                                Some("hidden") => {
                                    // `OverlayHandle.setHidden` / `hide` /
                                    // `focus` / `unfocus` from the JS face: a
                                    // hidden overlay keeps its slot and its
                                    // waiter but paints nothing and releases
                                    // the keyboard to the editor.
                                    let hidden = event
                                        .get("hidden")
                                        .and_then(serde_json::Value::as_bool)
                                        .unwrap_or(true);
                                    let visible = {
                                        self.overlay
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .external
                                            .find_key(component)
                                            .cloned()
                                    };
                                    if let Some(overlay) = visible {
                                        overlay.set_hidden(hidden);
                                        self.refresh_dialog_blocked_status();
                                        self.request_ui_refresh();
                                        applied = true;
                                    }
                                }
                                Some("done") => {
                                    let result = event
                                        .get("result")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null);
                                    // `settle_key` covers the visible overlay
                                    // AND one that completed while still
                                    // queued; both answer their caller.
                                    let settled = {
                                        let mut slot = self
                                            .overlay
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        slot.external.settle_key(component)
                                    };
                                    if let Some(settled) = settled {
                                        settled.dispose();
                                        self.resolve_external_reply(settled.id, result);
                                        self.refresh_dialog_blocked_status();
                                        applied = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    // The prelude's `tui.requestRender()` stub (widget
                    // component factories) pushes the reserved key as a
                    // repaint signal; it must never reach the status line.
                    if key == WIDGET_RENDER_REQUEST_KEY {
                        // W10-D: a factory's `tui.requestRender()` carries
                        // its own slot key (widget key / footer / header), so
                        // only that slot is dirtied. An absent/unreadable
                        // payload is the legacy broadcast (mark everything).
                        match parse_factory_render_request(text.as_deref()) {
                            Some(slots) => {
                                for slot in slots {
                                    mark_factory_slot_dirty_scoped(self, &slot);
                                }
                            }
                            None => mark_all_factory_slots_dirty(self),
                        }
                        continue;
                    }
                    {
                        let mut statuses = self
                            .extension_statuses
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        apply_extension_status(&mut statuses, key, text);
                    }
                    // `ctx.ui.setStatus` feeds the footer's extension status
                    // line: refresh the footer state or an otherwise idle
                    // loop never repaints the changed status. The factory
                    // footer's `footerData` observes the same snapshot, so its
                    // cached lines must be invalidated too.
                    self.refresh_footer_caches();
                }
                pir_core::extensions::Notification::Widget { id, content } => {
                    let placement = content
                        .get("placement")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("above_transcript");
                    let factory_marker = content
                        .get("factory")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    // Native factories win at the same widget key (the
                    // documented cross-face order): a JS static registration
                    // or removal for a native-owned key must not retire the
                    // factory slot. Native registrations themselves arrive as
                    // factory markers and flow through the branch below.
                    if !factory_marker
                        && native_renderer_service(self)
                            .is_some_and(|service| service.has(ServiceRendererKind::Widget, &id))
                    {
                        continue;
                    }
                    if factory_marker {
                        // `ctx.ui.setWidget(key, factory, options)` (upstream
                        // types.ts:188-193 overload 2; prelude
                        // `widgetRenderers`): the dock renders the factory's
                        // cached lines; the tick loop refreshes them through
                        // the renderer callback. A factory registration
                        // replaces any static text under the same key.
                        let mut widgets = self
                            .factory_widgets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        upsert_factory_widget(&mut widgets, &id, placement);
                        drop(widgets);
                        // A re-registration replaces the factory identity:
                        // any in-flight result for the old component must not
                        // install. The upsert already marked the slot dirty.
                        invalidate_factory_slot(self, FactorySlotKey::Widget(id.clone()));
                        let mut above = self
                            .extension_widgets_above
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        above.retain(|(k, _)| *k != id);
                        let mut below = self
                            .extension_widgets_below
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        below.retain(|(k, _)| *k != id);
                        continue;
                    }
                    let text = content
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    let target = match placement {
                        "below_transcript" => &self.extension_widgets_below,
                        _ => &self.extension_widgets_above,
                    };
                    let mut widgets = target
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match text {
                        Some(text) => {
                            // A static (re-)registration replaces a
                            // factory-backed widget under the same key.
                            let mut factories = self
                                .factory_widgets
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            remove_factory_widget(&mut factories, &id);
                            drop(factories);
                            // A static widget owns the key now: the factory
                            // slot is retired for good (no dead keys left in
                            // the scheduler's slot map).
                            discard_factory_slot(self, FactorySlotKey::Widget(id.clone()));
                            if let Some(slot) = widgets.iter_mut().find(|(k, _)| *k == id) {
                                slot.1 = text;
                            } else {
                                widgets.push((id, text));
                            }
                        }
                        None => {
                            let mut factories = self
                                .factory_widgets
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            remove_factory_widget(&mut factories, &id);
                            drop(factories);
                            // Removed entirely: retire the scheduler slot too.
                            discard_factory_slot(self, FactorySlotKey::Widget(id.clone()));
                            widgets.retain(|(k, _)| *k != id);
                        }
                    }
                }
                pir_core::extensions::Notification::Footer(active) => {
                    // `ctx.ui.setFooter(factory|undefined)`: register/clear the
                    // footer factory slot (the tick refresh renders it; the
                    // dock paints the cached lines in place of the built-in
                    // footer). A JS removal must not clear a native-owned slot
                    // (native wins at the same slot); mark it dirty instead so
                    // the next refresh resolves the JS face once the native
                    // registration is gone.
                    let native_owns = native_renderer_service(self).is_some_and(|service| {
                        service.has(ServiceRendererKind::Footer, "__footer")
                    });
                    let mut slot = self
                        .factory_footer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !active && native_owns {
                        mark_factory_slot_dirty(&mut slot);
                    } else {
                        set_factory_slot(&mut slot, "__footer", active);
                    }
                    drop(slot);
                    // An extension footer replaces the built-in one (and with
                    // it the branch line): idle HEAD polling would render
                    // nothing, so pause it until the built-in footer returns.
                    self.git_branch_watcher_paused
                        .store(active, Ordering::SeqCst);
                    if active || native_owns {
                        // A JS registration — or a native factory that still
                        // owns the bar — needs the slot; a fresh render is
                        // issued on the next tick.
                        invalidate_factory_slot(self, FactorySlotKey::Footer);
                    } else {
                        // The built-in footer owns the bar again: retire the
                        // scheduler slot (no per-removal leak).
                        discard_factory_slot(self, FactorySlotKey::Footer);
                    }
                }
                pir_core::extensions::Notification::Header(active) => {
                    // `ctx.ui.setHeader(factory|undefined)`: register/clear the
                    // header factory slot (rendered at the top of the content).
                    let native_owns = native_renderer_service(self).is_some_and(|service| {
                        service.has(ServiceRendererKind::Header, "__header")
                    });
                    let mut slot = self
                        .factory_header
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !active && native_owns {
                        mark_factory_slot_dirty(&mut slot);
                    } else {
                        set_factory_slot(&mut slot, "__header", active);
                    }
                    drop(slot);
                    if active {
                        invalidate_factory_slot(self, FactorySlotKey::Header);
                    } else {
                        // Built-in header again: retire the scheduler slot.
                        discard_factory_slot(self, FactorySlotKey::Header);
                    }
                }
                pir_core::extensions::Notification::WorkingIndicator(options) => {
                    // `ctx.ui.setWorkingIndicator(options?)`: an options object
                    // replaces the frames/interval (missing `frames` keeps the
                    // built-in frames, `frames: []` hides the indicator); Null
                    // restores the default animated spinner.
                    let mut indicator = self
                        .working_indicator
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if options.is_object() {
                        let frames = options
                            .get("frames")
                            .and_then(serde_json::Value::as_array)
                            .map(|frames| {
                                frames
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<String>>()
                            });
                        let interval_ms = options
                            .get("intervalMs")
                            .and_then(serde_json::Value::as_f64)
                            .filter(|ms| ms.is_finite() && *ms > 0.0)
                            .map(|ms| ms.min(u32::MAX as f64) as u64)
                            .unwrap_or(0);
                        *indicator = Some(WorkingIndicatorFrames {
                            frames,
                            interval_ms,
                            last_advance: Instant::now(),
                        });
                    } else {
                        *indicator = None;
                    }
                }
                pir_core::extensions::Notification::HiddenThinkingLabel(label) => {
                    // `ctx.ui.setHiddenThinkingLabel(label?)`: re-label every
                    // assistant component live (None restores "Thinking...").
                    self.chat
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_hidden_thinking_label(label.clone());
                    self.chat_blocks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_hidden_label(label);
                    // The label is rendered into every collapsed thinking row.
                    self.chat_revision.fetch_add(1, Ordering::Relaxed);
                }
                pir_core::extensions::Notification::WorkingMessage(message) => {
                    // `setWorkingMessage(undefined)` arrives as the empty
                    // string (session_fns.rs:153-160): it restores the
                    // DEFAULT label — never a hide request (visibility rides
                    // the separate `WorkingVisible` channel below).
                    let label = if message.is_empty() {
                        "Working".to_string()
                    } else {
                        message
                    };
                    *self
                        .working_message
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(label);
                }
                pir_core::extensions::Notification::WorkingVisible(visible) => {
                    // `ctx.ui.setWorkingVisible` (upstream types.ts:171-172):
                    // show/hide the built-in working loader row. Runs state
                    // stays derived from the working-message slot, so a
                    // hidden row is still a live turn.
                    *self
                        .working_visible
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = visible;
                }
                pir_core::extensions::Notification::SetTitle(title) => {
                    // `ctx.ui.setTitle` → the OSC-0 terminal title helper.
                    self.core.set_title(&title);
                }
                pir_core::extensions::Notification::DialogRequest {
                    id,
                    kind,
                    title: _,
                    options,
                } => {
                    // `ctx.ui.custom` rides the same request channel as the
                    // typed prompts; the component is resolved first and
                    // admitted into the generic external-overlay slot. A
                    // request whose component cannot be resolved (an
                    // unsupported shape, a throwing factory, a size cap) is
                    // answered with the cancel reply so the caller's await
                    // resolves and the input loop is never wedged.
                    if kind == CUSTOM_OVERLAY_DIALOG_KIND {
                        self.open_custom_overlay(id, &options);
                    } else {
                        // Interactive dialog request over the request/reply
                        // channel (`ctx.ui.select/confirm/input/editor`): open
                        // a real modal overlay (or queue behind the current
                        // one); the reply routes back through `respond_dialog`
                        // when the user answers. The working indicator freezes
                        // while a dialog is open (upstream ui_prompt
                        // semantics).
                        let overlay = DialogOverlay::from_request(id, &kind, &options);
                        self.open_dialog(overlay);
                    }
                }
                pir_core::extensions::Notification::EditorSetText(text) => {
                    // `ctx.ui.setEditorText` — replace the live editor text.
                    self.editor.set_text(&text);
                    self.note_editor_change();
                }
                pir_core::extensions::Notification::EditorPaste(text) => {
                    // `ctx.ui.pasteToEditor` — normalized paste at the cursor.
                    self.editor.paste_text_discard(&text);
                    self.note_editor_change();
                }
                pir_core::extensions::Notification::SetTheme(name) => {
                    // `ctx.ui.setTheme` — live theme swap (the JS side
                    // validated the name against the pushed registry).
                    set_theme(&name);
                    // Upstream invalidates widget components on theme
                    // changes (their next render reads the new theme); pir
                    // re-renders every factory slot on the next pump. The
                    // palette generation also moves, so the scheduler issues
                    // fresh tokens and drops in-flight old-theme results.
                    mark_all_factory_slots_dirty(self);
                    let thinking = self
                        .thinking_level
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    self.editor
                        .set_border_color(with_theme(|theme| theme.thinking_border(&thinking)));
                    if let Some(extensions) = self.ext.as_ref() {
                        extensions.update_theme_registry(theme_registry_json());
                    }
                }
                pir_core::extensions::Notification::AutocompleteProviderRegistered => {
                    // The fast-path flag lives in the runtime state; the
                    // completion request fires lazily on the next keystroke.
                }
                _ => {}
            }
        }

        // Keep the `ctx.ui.getEditorText()` snapshot in sync — only when the
        // editor actually moved. Every edit path bumps `editor_rev`; an idle
        // tick (no input, no editor notification) skips the full
        // `lines.join("\n")` rebuild entirely.
        if let Some(extensions) = self.ext.as_ref() {
            let revision = self.editor_rev.load(Ordering::SeqCst);
            if revision != self.editor_snapshot_rev {
                self.editor_snapshot_rev = revision;
                extensions.update_editor_state(self.editor.get_text());
            }
        }
        // Refresh the exported renderer registry snapshot only when the JS
        // registry generation moved (`defs_gen` is bumped by every renderer
        // registration AND by the export commit). `renderer_defs()` clones the
        // whole JSON tree; an unchanged generation would republish the same
        // value on every tick.
        if let Some(extensions) = self.ext.as_ref() {
            let generation = extensions.defs_gen();
            if generation != self.renderer_defs_generation {
                self.renderer_defs_generation = generation;
                *self
                    .renderer_defs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    extensions.renderer_defs();
            }
        }
        applied
    }

    /// Admit one externally supplied overlay (`ctx.ui.custom`) into the
    /// generic slot. `options` is the request payload: `{component, timeout?}`
    /// where `component` names the face that owns the component (a
    /// `native:<id>` registration, otherwise the prelude's component key).
    ///
    /// The same invariants as [`Self::open_dialog`] apply — the queue is
    /// bounded, expired entries are swept, and a rejected request is answered
    /// with the ordinary cancel reply — so a custom overlay behaves exactly
    /// like `select`/`confirm`/`input`/`editor` at every boundary.
    fn open_custom_overlay(&self, id: u64, options: &serde_json::Value) {
        let Some(component_spec) = options.get("component").and_then(serde_json::Value::as_str)
        else {
            // Not a component request at all: answer the cancel reply rather
            // than park a waiter nobody can satisfy.
            self.resolve_external_reply(id, serde_json::Value::Null);
            return;
        };
        // Native face first: the component was registered by
        // `LiveUiService::custom` under this dialog id, and its key carries the
        // `native:` prefix. Otherwise the JS face owns it and the component
        // lives behind the renderer bridge. A `native:` key whose registration
        // vanished (the caller cancelled before the drain) fails closed rather
        // than being mistaken for a JS component key.
        let bounds_cell: Arc<Mutex<Option<OverlayBounds>>> = Arc::new(Mutex::new(None));
        let component: Option<Arc<dyn OverlayComponent>> = if component_spec.starts_with("native:")
        {
            native_overlay_component(self, id)
        } else {
            self.ext.as_ref().map(|extensions| {
                let component: Arc<dyn OverlayComponent> = Arc::new(JsOverlayComponent {
                    key: component_spec.to_string(),
                    extensions: Arc::clone(extensions),
                    bounds: Arc::clone(&bounds_cell),
                });
                component
            })
        };
        let Some(component) = component else {
            // The component is gone (cancelled request, or a host with no UI
            // sink). Answer the cancel reply: the caller's await resolves and
            // nothing is left queued.
            self.resolve_external_reply(id, serde_json::Value::Null);
            return;
        };
        let now = Instant::now();
        let deadline = external_overlay_deadline(options, now);
        let mut overlay =
            ExternalOverlay::with_bounds_cell(id, component_spec, component, deadline, bounds_cell);
        // `ctx.ui.custom(..., { overlay: true })`: float the component over
        // the frame (upstream `showOverlay(component, overlayOptions)`). The
        // default (no `overlay`) keeps the full-width editor slot.
        if let Some(position) = OverlayOptions::from_request(options) {
            overlay = overlay.with_position(position);
        }
        // Upstream `ctx.ui.custom(..., {blocked})`: the component reports pi
        // as blocked on the user for as long as its interaction runs. Both
        // forms participate (an overlay keeps its own status source upstream)
        // and hiding does not clear it.
        overlay = overlay.with_blocked(custom_overlay_blocked(options));
        // Native `UiService::custom` face: the UI service bound its
        // `NativeOverlayHandle` to this dialog id on the same runtime handle
        // (`start_custom_overlay` → `NativeOverlayHandle::bind`), so the
        // geometry computed below must be echoed there or `getBounds()`
        // reports `None` forever. The JS face needs no echo — its bounds ride
        // every render request.
        if component_spec.starts_with("native:") {
            if let Some(extensions) = self.ext.as_ref() {
                overlay = overlay.with_native_bounds(Arc::clone(extensions));
            }
        }
        let overlay = Arc::new(overlay);
        // `onHandle` may have hidden the overlay before the request reached
        // the host: honor the opening visibility so it never flashes.
        if options.get("hidden").and_then(serde_json::Value::as_bool) == Some(true) {
            overlay.set_hidden(true);
        }
        let admitted = {
            let mut slot = self
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.external.admit(Arc::clone(&overlay), now)
        };
        match admitted {
            Ok(true) => {
                self.refresh_dialog_blocked_status();
                self.request_ui_refresh();
            }
            Ok(false) => {}
            Err(rejected) => {
                // Queue overflow keeps the Esc/timeout cancel shape: the
                // extension's await resolves `undefined` exactly as if the
                // user had dismissed the overlay, and the component is
                // disposed so nothing leaks.
                rejected.dispose();
                self.resolve_external_reply(rejected.id, serde_json::Value::Null);
            }
        }
    }

    /// The single settlement funnel for external overlays — the counterpart of
    /// [`Self::settle_dialog`]. Takes the visible entry (when `predicate`
    /// accepts it) AND promotes the queue head under one [`Overlay`] lock,
    /// then routes the reply outside it (routing takes other locks).
    pub(crate) fn settle_external_overlay(
        &self,
        predicate: impl FnOnce(&ExternalOverlay) -> bool,
        reply: serde_json::Value,
    ) -> bool {
        let settled = {
            let mut slot = self
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.external.settle(predicate)
        };
        let Some(settled) = settled else {
            return false;
        };
        settled.dispose();
        self.resolve_external_reply(settled.id, reply);
        self.refresh_dialog_blocked_status();
        self.request_ui_refresh();
        true
    }

    /// Route a reply/id-null to the face that opened the external overlay:
    /// the native dialog cell for a native id, the JS dialog waiter otherwise.
    fn resolve_external_reply(&self, id: u64, reply: serde_json::Value) {
        if NativeDialogCell::is_native_dialog_id(id) {
            if let Some(cell) = self
                .native_dialogs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                cell.respond(id, reply);
            }
        } else if let Some(extensions) = self.ext.as_ref() {
            extensions.respond_dialog(&id.to_string(), reply);
        }
    }

    /// Dismiss every external overlay whose request deadline passed, plus the
    /// queued entries whose deadline passed before they surfaced (their
    /// waiter already resolved `null`). Called from the per-tick sweep next to
    /// the typed-dialog countdown.
    pub(crate) fn sweep_external_overlays(&self, now: Instant) -> bool {
        let mut changed = false;
        loop {
            let settled = {
                let mut slot = self
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slot.external.sweep_expired(now)
            };
            let Some(settled) = settled else {
                break;
            };
            settled.dispose();
            self.resolve_external_reply(settled.id, serde_json::Value::Null);
            changed = true;
        }
        changed
    }

    /// Queue (or directly open) a dialog overlay. The shared `dialog` Arc is
    /// both the open-state and the dock's render slot, so there is exactly one
    /// source of truth.
    pub(crate) fn open_dialog(&self, overlay: DialogOverlay) {
        match admit_dialog(&self.dialog, &self.dialog_queue, overlay) {
            Ok(true) => {
                // OSC 7501: the open dialog blocks on the user (upstream
                // setBlocked from the ui contexts; pir's dialogs are extension
                // `ctx.ui.*` prompts, so the kind is always `question`).
                self.refresh_dialog_blocked_status();
            }
            Ok(false) => {}
            Err(overlay) if overlay.internal => self.reject_internal_dialog(overlay),
            Err(overlay) => {
                // Extension overflow keeps the Esc/timeout cancel shape; the
                // extension-side waiter resolves exactly as if the user had
                // dismissed the prompt.
                self.route_dialog_reply(&overlay, serde_json::Value::Null);
            }
        }
    }

    /// Cancel an internal dialog rejected by the queue cap and surface a
    /// visible transcript error. Dropping the waiter without routing an empty
    /// reply prevents flow-specific cancellation paths (e.g. `/tree`'s
    /// re-open loop) from immediately creating another prompt.
    fn reject_internal_dialog(&self, overlay: DialogOverlay) {
        let message = format!(
            "Dialog queue full ({} internal prompts queued); cancelled an internal prompt",
            MAX_QUEUED_INTERNAL_DIALOGS
        );
        self.internal_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&overlay.id);
        self.internal_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                InternalKind::DialogOverflow {
                    message: message.clone(),
                },
                String::new(),
            ));
        self.request_ui_refresh();
    }

    /// Route one settled dialog reply. Internal dialogs never reach
    /// `ExtensionHandle::respond_dialog`: the reply text routes down the
    /// pending waiter's channel (Esc / timeout → the empty string, the
    /// built-in flows' cancel signal). Native `UiService` dialogs share the
    /// overlay/queue with JS but keep their one-shot waiter on the host's
    /// dialog cell; JS ids keep the runtime's `respond_dialog` channel. The
    /// id ranges are disjoint (`NativeDialogCell::is_native_dialog_id`), so
    /// exactly one branch answers each request.
    fn route_dialog_reply(&self, overlay: &DialogOverlay, reply: serde_json::Value) {
        if overlay.internal {
            let text = dialog_reply_text(&reply);
            let pending = self
                .internal_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&overlay.id);
            if let Some(pending) = pending {
                match pending {
                    // Background waiters consume their reply directly; the
                    // built-in flows park (kind, text) for the loop's
                    // dispatch and the dirty flag wakes the drain.
                    // The OAuth login prompt awaits a tokio oneshot so the
                    // login runtime keeps driving the callback server.
                    InternalReply::ForwardedAsync(sender) => {
                        let _ = sender.send(text);
                    }
                    InternalReply::TreeSummary { entry_id } => {
                        self.internal_settled
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((InternalKind::TreeSummary { entry_id }, text));
                    }
                    InternalReply::TreeCustomInstructions { entry_id } => {
                        self.internal_settled
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((InternalKind::TreeCustomInstructions { entry_id }, text));
                    }
                    InternalReply::ApiKeyLogin { provider } => {
                        self.internal_settled
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((InternalKind::ApiKeyLogin { provider }, text));
                    }
                    InternalReply::BugReport { hint } => {
                        self.internal_settled
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((InternalKind::BugReport { hint }, text));
                    }
                }
            }
            self.request_ui_refresh();
            return;
        }
        if NativeDialogCell::is_native_dialog_id(overlay.id) {
            if let Some(cell) = self
                .native_dialogs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                cell.respond(overlay.id, reply);
            }
        } else if let Some(extensions) = self.ext.as_ref() {
            extensions.respond_dialog(&overlay.id.to_string(), reply);
        }
    }

    /// The single settlement funnel for every path — Submit/Esc, the
    /// countdown expiry sweep and the login prompt guard's manual drop.
    ///
    /// Take and promote happen under ONE slot-lock acquisition, so the slot is
    /// never observable as empty between the two: a background prompt
    /// installed on the login thread (or any `ctx.ui.*` request admitted from
    /// the extension thread) can therefore never slip in AHEAD of an overlay
    /// that was already queued, and the queue head can never be stranded
    /// behind an empty slot. The reply routes AFTER the swap: routing takes
    /// the extension/native reply channels (and `internal_replies`), which are
    /// a different lock order, so holding the slot lock across it would be a
    /// deadlock risk; it touches no slot state.
    pub(crate) fn settle_dialog(&self, reply: serde_json::Value) {
        let Some(settled) = take_dialog_and_promote(&self.dialog, &self.dialog_queue, |_| true)
        else {
            return;
        };
        self.route_dialog_reply(&settled, reply);
        self.refresh_dialog_blocked_status();
    }

    /// OSC 7501: mirror the visible dialog slot into the
    /// `extension-dialog` blocked source. Called after every open/settle/
    /// promote and from the loop when a background prompt (the login
    /// thread's [`LoginPromptGuard`]) changed the slot. The reporter
    /// deduplicates identical statuses, so repeated calls emit nothing.
    pub(crate) fn refresh_dialog_blocked_status(&self) {
        let open_title = {
            let dialog = self
                .dialog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dialog
                .as_ref()
                .map(|overlay| (overlay.blocked_title(), overlay.blocked_kind))
        };
        // A `ctx.ui.custom` component that opted into `blocked` reports for as
        // long as its interaction runs. v1.5.2 keeps that status while
        // `setHidden()` hides an overlay ("An overlay stays blocked until its
        // interaction ends, also while setHidden() hides it"), so hiding does
        // NOT clear it here. A typed dialog above it wins, since that is the
        // prompt actually waiting for the user.
        let custom_blocked = if open_title.is_none() {
            self.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .external
                .visible()
                .and_then(|overlay| overlay.blocked.clone())
        } else {
            None
        };
        let mut reporter = self.core.program_status_reporter();
        match (open_title, custom_blocked) {
            (Some((message, kind)), _) => {
                reporter.set_blocked("extension-dialog", Some(BlockedStatus { kind, message }))
            }
            (None, Some(blocked)) => {
                reporter.set_blocked("extension-dialog", Some(blocked));
            }
            (None, None) => reporter.set_blocked("extension-dialog", None),
        }
    }

    /// Reset every dialog slot for a session switch (`/new`, `/clear`,
    /// `/resume`, `/fork`, `/clone`, `/import`, `/tree` navigation and tab
    /// switches). The outgoing session's prompts must never surface over the
    /// incoming transcript and their waiters must not hang:
    /// - extension/native waiters receive the ordinary cancel reply (`null`,
    ///   the same shape Esc/timeout produce);
    /// - internal oneshot waiters are resolved with a cancellation error by
    ///   dropping their sender (the login flow maps a closed channel to
    ///   `login prompt closed`);
    /// - pending settled internal replies are discarded so the old session's
    ///   `/tree`/`/bug` intents cannot fire against the new one.
    pub(crate) fn clear_dialog_state(&self) {
        // Take the visible slot and drain the queue under the same slot lock:
        // an install from the login thread must not land in either half after
        // we cleared it, or the outgoing session's prompt leaks into the new
        // one (or is stranded with no visible slot).
        let (open, queued) = {
            let mut slot = self
                .dialog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let open = slot.take();
            let queued: VecDeque<DialogOverlay> = std::mem::take(
                &mut *self
                    .dialog_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            (open, queued)
        };
        // Dropping the map closes every `ForwardedAsync` oneshot; the
        // built-in flows' pending intents go with it.
        self.internal_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.internal_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        for overlay in open.into_iter().chain(queued) {
            if !overlay.internal {
                self.route_dialog_reply(&overlay, serde_json::Value::Null);
            }
        }
        // The generic external-overlay slot rides the same reset: every live
        // entry is disposed and answered with the cancel reply, so an outgoing
        // session's `ctx.ui.custom` component can neither linger over the
        // incoming transcript nor leave its caller parked.
        let cleared = {
            let mut slot = self
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.external.clear()
        };
        for overlay in cleared {
            overlay.dispose();
            self.resolve_external_reply(overlay.id, serde_json::Value::Null);
        }
        self.refresh_dialog_blocked_status();
        self.request_ui_refresh();
    }

    /// OSC 7501: a session switch (`/new`, `/fork`, `/clone`, `/resume`) —
    /// forget the previous session's run state (upstream reporter `reset`)
    /// and its name.
    pub(crate) fn program_status_session_reset(&self) {
        let mut reporter = self.core.program_status_reporter();
        reporter.set_session_name(Arc::new(move || -> Option<String> { None }));
        reporter.reset();
    }

    /// Record an in-place entry mutation for the next transcript sync. The
    /// payload/render caches re-read only this entry instead of revalidating
    /// the materialized band.
    pub(crate) fn note_entry_changed(&mut self, index: usize) {
        self.entry_delta.note_changed(index);
        self.transcript_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an in-place mutation range (a streaming finalize replaces a
    /// contiguous run, a reset can touch several entries).
    pub(crate) fn note_entry_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.entry_delta.note_range(start, end);
        self.transcript_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an append/shrink between two event-loop checkpoints.
    pub(crate) fn note_entries_resized(&mut self, old_len: usize, new_len: usize) {
        if old_len == new_len {
            return;
        }
        if new_len > old_len {
            self.entry_delta.note_appended(old_len);
        } else {
            self.entry_delta.note_range(new_len, old_len);
        }
        self.transcript_epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn take_entry_delta(&mut self) -> Option<EntryDelta> {
        let delta = std::mem::take(&mut self.entry_delta);
        (!delta.is_empty()).then_some(delta)
    }

    /// Per-token fast path: hand the final live `Streaming` entry to the
    /// retained component for an in-place text patch. False when the entry is
    /// not committed yet or the last entry is not a live stream (the caller
    /// then runs the full transcript diff).
    ///
    /// The entry epoch/delta are published whether or not the retained
    /// component accepted the patch: a refused patch (text arrived before the
    /// first thinking delta, so the committed child has no thinking block)
    /// still mutated the entry in place and the fallback `set_entries` pass
    /// must observe it. `batch` carries the exact delta bytes for the block
    /// cache's incremental update; without it the block cache falls back to
    /// the full entry copy.
    pub(crate) fn patch_last_streaming(
        &mut self,
        entries: &[ChatEntry],
        window_start: usize,
        batch: Option<&LiveStreamBatch>,
    ) -> bool {
        commit_live_stream_batch(
            LiveStreamCommit {
                chat: &self.chat,
                chat_blocks: &self.chat_blocks,
                entries,
                window_start,
            },
            batch,
            &mut self.entry_delta,
            &self.transcript_epoch,
            &self.chat_revision,
        )
    }

    /// Materialize the transcript window (P0.3, see the module note above
    /// [`TranscriptWindow`]): re-plan the entry window against the live
    /// viewport state, hand the window's slice to
    /// `ChatContainer::set_entries` — blocks outside the window are never
    /// built, and a slide drops their components together with every cached
    /// row — and re-anchor the scroll pin when the window moved.
    ///
    /// Returns whether the window moved. In regular mode (no app-owned
    /// viewport) an ordinary transcript keeps the pre-P0.3 whole-entry shape;
    /// above [`TRANSCRIPT_WINDOW_MAX_ENTRIES`] the materialized set becomes a
    /// bounded tail ([`regular_window_start`]) so a 100k-entry session never
    /// builds every block on the main screen. A regular-window slide invalidates
    /// the frame cache: the frame's head changed, and a top-diff repaint on the
    /// main screen would duplicate the old head into native scrollback. The
    /// invalidate clears screen + scrollback, the only correct rebase there.
    pub(crate) fn sync_transcript_window(
        &mut self,
        entries: &[ChatEntry],
        window: &mut TranscriptWindow,
    ) -> bool {
        // A pending tool block's `Elapsed` tail is derived from wall time, not
        // from the entry payload: publish a quantized tick so the transcript
        // row cache refreshes it even when no entry changed. The scan covers
        // the MATERIALIZED band, not a blind last-512 tail: a tool scrolled
        // into an older band must keep ticking, and a pending block outside
        // the band must not invalidate the visible frame every 100 ms. The
        // tick is computed AFTER the window plan below so a regular window
        // that just moved uses this frame's band (no one-frame lag).
        let delta = self.take_entry_delta();
        if !self.core.windowed_viewport() {
            let entry_epoch = self.transcript_epoch.load(Ordering::Relaxed);
            let start = window.regular_start_tracked_with_delta(
                entries,
                window.start(),
                Some(entry_epoch),
                delta,
            );
            let moved = start != window.start();
            window.set_start(start);
            let live_tick = live_tool_timer_tick(entries, start);
            if live_tick != self.live_timer_tick {
                self.live_timer_tick = live_tick;
                self.chat_revision.fetch_add(1, Ordering::Relaxed);
            }
            self.chat_blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_live_tick(live_tick);
            if moved && self.core.frame_buffer_length() > 0 {
                // PIR-TUI-027: a regular-mode window slide used to call
                // `invalidate_frame`, whose next full repaint emits `2J` +
                // home + `3J` — and `3J` ERASES the terminal's scrollback,
                // i.e. exactly the history the user had already scrolled
                // through. The repaint still has to start from a cleared
                // screen (a plain re-write would stack the new frame's head
                // onto the old one), but it must NOT discard scrollback:
                // `2J` + home leaves the rows already scrolled off intact.
                self.core.invalidate_baseline_keep_scrollback();
            }
            if window.should_install(entries, entry_epoch) {
                self.chat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_entries(&entries[start..]);
                self.chat_blocks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_entries_windowed(&entries[start..], start);
                self.chat_revision.fetch_add(1, Ordering::Relaxed);
                window.mark_installed(entries, entry_epoch);
            }
            // Regular mode has no app-owned viewport: the truncation row's
            // "load" affordance is the terminal's own scrollback (`None` makes
            // the row say "scroll up to load"), and the count is the window's
            // absolute start — the exact number of entries not materialized.
            self.chat_blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_truncation(window.start(), None);
            // PIR-TUI-027: a non-zero window start means the frame below is a
            // bounded TAIL, so the renderer must never emit `3J` while it is
            // installed — that would erase scrollback the frame cannot
            // re-emit. Set before the render this sync precedes.
            self.core.set_frame_is_complete_transcript(start == 0);
            return moved;
        }
        let mut alt = self
            .alt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let band_trace = crate::search_trace::Timer::new();
        let band_before = window.start();
        let band_len_before = window.slice(entries).len();
        let moved = sync_windowed_band_tracked_with_epochs(
            entries,
            window,
            &mut self.core,
            &mut alt,
            &self.chat,
            BandSyncInputs {
                chat_revision: Some(&self.chat_revision),
                entry_epoch: Some(&self.transcript_epoch),
                blocks: Some(&self.chat_blocks),
                delta,
            },
        );
        band_trace.log(
            "band_sync",
            &[
                ("entries", entries.len() as u128),
                ("start_before", band_before as u128),
                ("len_before", band_len_before as u128),
                ("start_after", window.start() as u128),
                ("len_after", window.slice(entries).len() as u128),
                ("moved", moved as u128),
            ],
        );
        drop(alt);
        // Use the band the sync just planned (not last frame's start) so a
        // window that moved this frame does not leave its pending tool's
        // Elapsed ticking one frame late.
        let live_tick = live_tool_timer_tick(entries, window.start());
        if live_tick != self.live_timer_tick {
            self.live_timer_tick = live_tick;
            self.chat_revision.fetch_add(1, Ordering::Relaxed);
        }
        self.chat_blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_live_tick(live_tick);
        // PIR-TUI-027: the truncation row's count is the band's absolute start
        // (set by the install above); the windowed surface has a real
        // jump-to-earliest binding, so the row names it. Refreshed every frame
        // (not only on install) because a `/settings` rebind can change the
        // displayed chord without moving the window.
        self.chat_blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_truncation(window.start(), altscreen_search::load_older_key_text());
        // The alt screen has no terminal scrollback to protect (its history is
        // the app-owned band), so the clearing repaint keeps upstream's byte
        // shape there; only the main-screen regular path needs the `3J` gate
        // (PIR-TUI-027).
        self.core.set_frame_is_complete_transcript(true);
        moved
    }

    /// Poll the worker-published native status snapshot
    /// (`PluginHost::statuses`); `true` when it changed since the last drain
    /// (a change repaints the footer, exactly like a JS `setStatus`
    /// notification).
    fn refresh_native_statuses(&self) -> bool {
        let current = self
            .native_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut seen = self
            .native_statuses_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *seen == *current {
            return false;
        }
        *seen = current.clone();
        drop(seen);
        drop(current);
        self.refresh_footer();
        // The factory footer receives the same merged statuses through
        // `footerData`; invalidate its cached lines as well.
        mark_factory_footer_dirty(self);
        true
    }

    /// The footer's status snapshot: the JS `ctx.ui.setStatus` entries merged
    /// with the native plugin statuses. Native entries win on a same-key
    /// collision (the builtin owns its key; see
    /// [`pir_core::plugins::host::merge_statuses`]) and distinct keys from both
    /// channels are kept, so one key never renders twice.
    pub(crate) fn merged_extension_statuses(&self) -> Vec<(String, String)> {
        let js = self
            .extension_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let native = self
            .native_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        pir_core::plugins::host::merge_statuses(&js, &native)
    }

    /// How many rows the dock paints besides an inline external overlay.
    ///
    /// Excludes the editor slot itself: an inline overlay REPLACES it. It
    /// counts every other row the dock can paint in one frame: above-editor
    /// widgets, pending messages, below-editor widgets/factory widgets, the
    /// footer (built-in or the `ctx.ui.setFooter` replacement), and the
    /// autocomplete popup. Under-reserving is the direction that clips the
    /// overlay's HEADER (the frame clamps the overrun from the top), so the
    /// count errs generous: a spare row only trims the scroll viewport.
    ///
    /// A `ctx.ui.setFooter` factory replaces the built-in footer, so its row
    /// count wins when one is registered.
    pub(crate) fn dock_rows_below_overlay(&self, width: usize) -> usize {
        let static_rows = |widgets: &Mutex<Vec<(String, String)>>| -> usize {
            widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, text)| text.lines().count())
                .sum()
        };
        let above = static_rows(&self.extension_widgets_above);
        let below = static_rows(&self.extension_widgets_below);
        let factory_widgets = self
            .factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|widget| widget.lines.len())
            .sum::<usize>();
        let factory_footer = self
            .factory_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|footer| footer.lines.len())
            .unwrap_or(0);
        let footer = if factory_footer > 0 {
            factory_footer
        } else {
            self.footer.render(width).len()
        };
        let pending = {
            let steering = self
                .pending_steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let follow_up = self
                .pending_follow_up
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if steering.is_empty() && follow_up.is_empty() {
                0
            } else {
                // One blank separator + one row per message + the hint.
                1 + steering.len() + follow_up.len() + 1
            }
        };
        let popup = self
            .autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|popup| popup.render_lines(width).len())
            .unwrap_or(0);
        above + below + factory_widgets + footer + pending + popup
    }

    /// Recompute the built-in footer state AND mark the extension/factory
    /// footer's cached lines dirty.
    ///
    /// Every footer-visible input change must go through this pair. The
    /// built-in footer memo re-keys itself from the state (its `FooterState`
    /// compare catches every field), but a `ctx.ui.setFooter` factory only
    /// re-runs when its slot is marked dirty — so a status/scope/provider/
    /// model/auth change that refreshed only the built-in footer left the
    /// factory footer serving lines built from the previous snapshot.
    pub(crate) fn refresh_footer_caches(&self) {
        self.refresh_footer();
        // Actually mark the factory footer dirty (the earlier sites each
        // repeated this pair by hand; the helper keeps them from drifting).
        mark_factory_footer_dirty(self);
    }

    /// Recompute [`FooterState`] from the live app state and push it into the
    /// shared footer (P0-6: `Footer::update` was never called before).
    pub(crate) fn refresh_footer(&self) {
        let thinking = self
            .thinking_level
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let extension_statuses = self.merged_extension_statuses();
        // Available-provider count (upstream `updateAvailableProviderCount`,
        // interactive-mode.ts:5252-5259): the session's SCOPED models when a
        // scope is active, else the available snapshot; the footer prefixes
        // the provider only when there is more than one.
        let available_providers = {
            let scoped = self
                .scoped_refs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if scoped.is_empty() {
                self.configured
                    .as_ref()
                    .map(|configured| distinct_catalog_providers(&configured.registry))
                    .unwrap_or(0)
            } else {
                scoped
                    .iter()
                    .filter_map(|reference| reference.split_once('/'))
                    .map(|(provider, _)| provider)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            }
        };
        // Subscription-backed billing (upstream `isUsingSubscription`,
        // model-runtime.ts:540-542): kimi-coding is subscription-backed
        // despite API-key auth; otherwise an OAuth credential on a provider
        // whose registry OAuth metadata declares `isSubscription === true`.
        // Cached by the auth-file metadata stamp: the previous shape read and
        // JSON-parsed `auth.json` on the TUI thread every refresh.
        let subscription = self
            .configured
            .as_ref()
            .map(|configured| self.subscription_backed(&configured.model.provider))
            .unwrap_or(false);
        let state = FooterState {
            cwd: self.footer_cwd.clone(),
            git_branch: self.git_branch.clone(),
            session_name: self.session_name.clone(),
            session_tab: crate::app::session_tab_indicator(&self.tabs, self.active_path.as_deref()),
            usage: self.usage_totals,
            context_percent: self.context_percent,
            context_window: self
                .configured
                .as_ref()
                .map(|c| c.model.context_window)
                .unwrap_or(0),
            model_id: self
                .configured
                .as_ref()
                .map(|c| c.model.id.clone())
                .unwrap_or_else(|| "no-model".to_string()),
            model_provider: self
                .configured
                .as_ref()
                .map(|c| c.model.provider.clone())
                .unwrap_or_default(),
            model_reasoning: self
                .configured
                .as_ref()
                .map(|c| c.model.reasoning)
                .unwrap_or(false),
            thinking_level: thinking,
            extension_statuses,
            cache_hit_rate: self.cache_hit_rate,
            // Experimental-features marker (upstream
            // `areExperimentalFeaturesEnabled`, experimental.ts:1-3).
            experimental: std::env::var("PI_EXPERIMENTAL").is_ok_and(|v| v == "1"),
            routed: self.last_routed.clone(),
            available_providers,
            subscription,
            ..FooterState::default()
        };
        self.footer.update(state);
    }

    /// Whether `provider` is subscription-backed (upstream
    /// `isUsingSubscription`, model-runtime.ts:540-542), cached by the auth
    /// file's (mtime, length) stamp. A hit costs one metadata syscall; only a
    /// stamp or provider change pays the `auth.json` read + JSON parse.
    fn subscription_backed(&self, provider: &str) -> bool {
        if provider == "kimi-coding" {
            return true;
        }
        let auth_path = pir_core::ai::auth::default_auth_path();
        let stamp = std::fs::metadata(&auth_path)
            .ok()
            .map(|metadata| (metadata.modified().ok(), metadata.len()));
        {
            let cache = self
                .footer_subscription
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.valid
                && cache.provider == provider
                && cache.auth_path == auth_path
                && cache.stamp == stamp
            {
                return cache.is_subscription;
            }
        }
        let Ok(stored) =
            pir_core::ai::auth::FileAuthStorage::new(auth_path.clone()).read_stored(provider)
        else {
            // A transient read failure keeps the uncached behavior: report
            // false now and retry on the next refresh.
            return false;
        };
        let is_subscription = stored.is_some_and(|credential| {
            matches!(credential, pir_core::ai::auth::StoredCredential::OAuth(_))
        }) && pir_core::ai::auth::oauth_flow_for(provider, None)
            .is_some_and(|flow| flow.is_subscription());
        let mut cache = self
            .footer_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.provider = provider.to_string();
        cache.auth_path = auth_path;
        cache.stamp = stamp;
        cache.is_subscription = is_subscription;
        cache.valid = true;
        is_subscription
    }

    /// Swap the active model locally (footer state) after a selection; the
    /// worker confirms/errs via a Status/Error event.
    ///
    /// DISPLAY ONLY. The live [`pir_core::agent_session::AgentSession`] behind
    /// `WorkerCommand::SetModel` is authoritative for the model AND for the
    /// credential: the session resolves the key for the provider of whatever
    /// model it holds at request time, so this optimistic footer copy can
    /// never pair a newly displayed model with the previous provider's key.
    pub(crate) fn apply_local_model(&mut self, provider: &str, model_id: &str) {
        if let Some(configured) = &mut self.configured {
            if let Some(model) = configured
                .registry
                .get_models()
                .iter()
                .find(|m| m.provider == provider && m.id == model_id)
                .cloned()
            {
                configured.model = model;
            }
        }
        self.footer_changed();
    }

    /// Set the thinking level locally (border color + footer state).
    ///
    /// Mirrors upstream `selectThinkingLevel`/`cycleThinkingLevel`
    /// (`interactive-mode.ts:5166-5178`, `4527-4536`): update the level,
    /// repaint the editor border, then invalidate BOTH footer faces and mark
    /// the frame dirty. The footer is updated in place through
    /// [`Footer::update_thinking_level`] (the same host seam a model change
    /// uses via [`App::footer_changed`]), so a level change can never depend
    /// on some later, unrelated event to repaint the two status rows.
    pub(crate) fn apply_local_thinking(&self, level: &str) {
        *self
            .thinking_level
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = level.to_string();
        self.editor
            .set_border_color(with_theme(|theme| theme.thinking_border(level)));
        self.footer.update_thinking_level(level);
        self.footer_changed();
    }

    /// Invalidate every footer cache and request a repaint: the shared tail
    /// of both local-apply funnels (model and thinking). `dirty` is set on
    /// input/worker paths already, but the explicit wake makes a change that
    /// arrives from an out-of-band host path repaint without waiting for an
    /// unrelated event (the reported stale status rows).
    fn footer_changed(&self) {
        self.refresh_footer_caches();
        self.request_ui_refresh();
    }

    /// The session storage root for a session-facing command (`/resume`,
    /// `/sessions`; the worker re-resolves its own copy for `/new` and
    /// `/fork`). Resolved per command, never cached (D8) — and the frame path
    /// never calls it, so a steady frame pays nothing.
    pub(crate) fn session_dir_path(&self) -> String {
        self.session_dir.resolve(&super::current_cwd_text())
    }

    /// cwd used for the terminal title (upstream `updateTerminalTitle`).
    pub(crate) fn core_title_cwd(&self) -> String {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Working directory `/image` resolves a relative path against: the active
    /// session header's cwd when a session file is attached (a resumed session
    /// can have been created in a different directory than the one the TUI was
    /// launched from), else the process cwd captured at startup. The bounded
    /// header probe only runs for `/image`, never on the frame path.
    pub(crate) fn image_cwd(&self) -> std::path::PathBuf {
        let session_cwd = self.active_path.as_deref().and_then(|path| {
            pir_core::session_manager::SessionTailPage::open(
                std::path::Path::new(path),
                pir_core::session_manager::DEFAULT_TAIL_PAGE_BYTES,
                pir_core::session_manager::DEFAULT_TAIL_PAGE_ENTRIES,
            )
            .ok()
            .flatten()
            .and_then(|page| page.file_header())
            .map(|header| header.cwd)
            .filter(|cwd| !cwd.is_empty() && std::path::Path::new(cwd).is_dir())
        });
        session_cwd
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(&self.footer_cwd))
    }
}
