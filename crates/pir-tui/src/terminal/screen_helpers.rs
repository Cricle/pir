use super::*;

/// The editor's visible content-row budget for a terminal `rows` high.
///
/// 15% of the terminal, clamped to `[3, 8]`: a 24-row console keeps the
/// historical 3 content rows (the dock must leave the transcript room), a
/// 40-row console gets 6, and a tall console caps at 8 so the transcript still
/// owns most of the screen. Exposed for the unit tests that pin the tiers.
pub fn editor_rows_for(rows: usize) -> usize {
    (rows * 15 / 100).clamp(3, 8)
}

/// The row budget a dialog may paint.
///
/// The dialog renders at the top of the dock; the editor slot still paints
/// BELOW it (two border rows per [`editor_rows_for`] content rows), and so do
/// every other dock row the host reports (`rows_around`: pending messages,
/// widget bands, the footer, the autocomplete popup) plus one breathing row.
/// Under-reserving here pushes the dialog's own top border and title off the
/// frame, because the frame clamps the overrun from the top. The result is
/// never `0`: [`DialogOverlay::set_visible_rows`](crate::tui::dialogs::DialogOverlay)
/// reads `0` as "no budget known, render unbounded", and returning it for a
/// saturated (too-small) terminal would paint every option. One row is the
/// floor the dialog chrome can fit around.
pub fn dialog_row_budget(terminal_rows: usize, rows_around: usize) -> usize {
    let chrome = super::editor_rows_for(terminal_rows) + 2;
    let budget = terminal_rows
        .saturating_sub(chrome)
        .saturating_sub(rows_around + 1);
    // NEVER 0. `DialogOverlay::set_visible_rows(0)` means "no budget known,
    // render unbounded", which is right for a caller with no terminal but
    // catastrophic here: a short terminal saturates to 0 and the select would
    // then paint its whole option list. 1 is the honest floor — one option row
    // — and the dialog's own chrome is what the frame clamps around.
    budget.max(1)
}

/// The editor's visible content-row budget for the CURRENT terminal, read from
/// the shared dock cell (main-screen click-to-position uses it).
pub(crate) fn dock_editor_content_rows(app: &App) -> usize {
    super::editor_rows_for(app.terminal_rows.load(std::sync::atomic::Ordering::Relaxed))
}

/// Whether the transcript handles a mouse event given the overlay state
/// (DRIFT D18 = upstream `11f991145`, fixes #10769).///
/// Upstream's `TuiAltScreen.handleViewportInput` dispatches a wheel event to
/// the focused overlay first and, when no component handles it, routes it to
/// the transcript scroll (`routeWheel`). The removed
/// `shouldDeferViewportInputToOverlay()` check used to hand such a wheel to
/// the overlay's *keyboard* input instead, so a focused fullscreen overlay
/// blocked transcript scrolling. A focused overlay still defers the keyboard
/// viewport keys in pir (`handle_key` routes every key to an open overlay,
/// upstream `shouldDeferViewportInputToOverlay`); only the wheel goes to the
/// transcript. pir's overlays never implement mouse handling — they render
/// into the editor slot, leaving the transcript visible — so every wheel is
/// "unhandled" and scrolls the transcript, while selection/drag gestures stay
/// blocked as long as an overlay or dialog owns the focus.
pub fn transcript_mouse_route(
    kind: crossterm::event::MouseEventKind,
    overlay_open: bool,
    dialog_open: bool,
) -> bool {
    matches!(
        kind,
        crossterm::event::MouseEventKind::ScrollUp | crossterm::event::MouseEventKind::ScrollDown
    ) || !(overlay_open || dialog_open)
}

/// The TUI global dir (themes, keybindings settings): the agent dir from the
/// single source of truth `pir_core::ai::providers::agent_dir()` (env-alias
/// aware), so custom themes and keybindings load under an overridden dir too.
pub fn global_agent_dir() -> std::path::PathBuf {
    pir_core::ai::providers::agent_dir()
}

// ---------------------------------------------------------------------------
// Session root (env-audit W14 §D8)
// ---------------------------------------------------------------------------

impl SessionDirSource {
    /// Classify the CLI-resolved startup root. `startup` is the value the CLI
    /// handed to [`run`]; `env_session_dir` is
    /// [`pir_core::config::env::session_dir_override`] and `settings_session_dir`
    /// is the startup `Settings` value (both layers rank above the default).
    /// A `startup` value the chain cannot reproduce came from the
    /// `--session-dir` flag, which the TUI cannot see — treating it as pinned
    /// is what keeps today's behaviour (including a pinned path that happens
    /// to equal the default layout).
    pub fn from_startup(
        startup: &str,
        cwd: &str,
        settings_session_dir: Option<&str>,
        env_session_dir: Option<&str>,
        agent_dir: &std::path::Path,
    ) -> Self {
        let explicit = env_session_dir.is_some_and(|dir| !dir.is_empty())
            || settings_session_dir.is_some_and(|dir| !dir.is_empty())
            || startup != default_session_dir_under(agent_dir, cwd);
        if explicit {
            Self::Pinned(startup.to_owned())
        } else {
            Self::AgentDirDefault
        }
    }

    /// The root for a session-facing command, resolved against an EXPLICIT
    /// agent dir. Pure path arithmetic over the given inputs (the same
    /// normalization `default_session_dir_path` applies), so a command seam —
    /// or a test — can resolve it without touching the process environment.
    pub fn resolve_with(&self, agent_dir: &std::path::Path, cwd: &str) -> String {
        match self {
            Self::Pinned(dir) => dir.clone(),
            Self::AgentDirDefault => default_session_dir_under(agent_dir, cwd),
        }
    }

    /// [`Self::resolve_with`] against the live agent dir. Reads the agent-dir
    /// environment and the cwd-expansion inputs (`HOME`/`USERPROFILE`, process
    /// cwd) only — no directory listing and no session-file read, so the cost
    /// at a command seam is a string compare plus a path build.
    pub fn resolve(&self, cwd: &str) -> String {
        self.resolve_with(&super::global_agent_dir(), cwd)
    }
}

/// The default session root for `cwd` under an EXPLICIT agent dir — the pure
/// core of [`pir_core::session_manager::default_session_dir_path`] (same
/// `<agent-dir>/sessions/<encoded-cwd>` layout), so the TUI can re-resolve
/// its root without pointing the whole process at one agent dir.
pub fn default_session_dir_under(agent_dir: &std::path::Path, cwd: &str) -> String {
    agent_dir
        .join("sessions")
        .join(pir_core::session_manager::encode_cwd_dir_name(
            &pir_core::session_manager::resolve_path_str(cwd),
        ))
        .to_string_lossy()
        .into_owned()
}

/// Append one warning notice per startup settings diagnostic, preserving
/// order (upstream `showWarning` for every `AgentSessionRuntimeDiagnostic`).
/// The notice renderer adds the `Warning: ` prefix, so the diagnostic message
/// is stored verbatim.
pub fn push_settings_diagnostic_notices(
    entries: &mut Vec<ChatEntry>,
    diagnostics: Vec<pir_core::config::settings::SettingsDiagnostic>,
) {
    for diagnostic in diagnostics {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: diagnostic.message,
        });
    }
}

/// Append one warning notice per resource-discovery diagnostic (skill /
/// prompt-template collisions and load warnings), preserving order, bounded
/// by [`MAX_RESOURCE_DIAGNOSTIC_NOTICES`]. The notice renderer adds the
/// `Warning: ` prefix, so each diagnostic is stored verbatim.
pub fn push_resource_diagnostic_notices(entries: &mut Vec<ChatEntry>, diagnostics: &[String]) {
    for text in diagnostics.iter().take(MAX_RESOURCE_DIAGNOSTIC_NOTICES) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: text.clone(),
        });
    }
    if let Some(remaining) = diagnostics
        .len()
        .checked_sub(MAX_RESOURCE_DIAGNOSTIC_NOTICES)
        .filter(|remaining| *remaining > 0)
    {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!(
                "and {remaining} more resource discovery diagnostic(s); run `pir` with --print or see pir.log for the full list"
            ),
        });
    }
}

impl UiHeartbeat {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            tick: AtomicU64::new(0),
            phase: AtomicU64::new(UI_PHASE_STARTUP),
        })
    }

    pub(crate) fn beat(&self, phase: u64) {
        self.phase.store(phase, Ordering::Relaxed);
        self.tick.fetch_add(1, Ordering::Relaxed);
    }

    fn phase_name(&self) -> &'static str {
        match self.phase.load(Ordering::Relaxed) {
            UI_PHASE_STARTUP => "startup",
            UI_PHASE_DRAIN => "drain-worker-events",
            UI_PHASE_EXTENSION_RENDER => "extension-renderer",
            UI_PHASE_INPUT => "input",
            UI_PHASE_RENDER => "render",
            _ => "idle",
        }
    }
}

/// Log a stalled UI thread every [`UI_WATCHDOG_STALL_AFTER`] while it stays stuck.
pub(crate) fn spawn_ui_watchdog(heartbeat: Arc<UiHeartbeat>) {
    let _ = std::thread::Builder::new()
        .name("pir-ui-watchdog".to_owned())
        .spawn(move || {
            let mut observed = heartbeat.tick.load(Ordering::Relaxed);
            let mut last_change = Instant::now();
            let mut last_report = Instant::now();
            loop {
                std::thread::sleep(UI_WATCHDOG_CHECK_INTERVAL);
                let tick = heartbeat.tick.load(Ordering::Relaxed);
                if tick != observed {
                    observed = tick;
                    last_change = Instant::now();
                    continue;
                }
                if last_change.elapsed() >= UI_WATCHDOG_STALL_AFTER
                    && last_report.elapsed() >= UI_WATCHDOG_STALL_AFTER
                {
                    pir_core::ext_diag_fatal!(
                        "[tui] UI thread stalled for {}s in phase {} (tick {})",
                        last_change.elapsed().as_secs(),
                        heartbeat.phase_name(),
                        tick
                    );
                    last_report = Instant::now();
                }
            }
        });
}
