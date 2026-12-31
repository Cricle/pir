use super::*;

/// Return the transcript to the main agent and drop the cached subagent arm.
///
/// Split out of [`reset_session_view_state`] (fronting the private
/// `SubagentChatView`) so the rebind contract is testable without a
/// terminal-bound [`App`]: every session switch must leave
/// `agent_view == Main`, the shared cell the renderer reads at `Some(Main)`,
/// and the cached arm defaulted — otherwise the outgoing session's subagent
/// header/chat stays painted over the new transcript (`sync_agent_view`
/// returns early when the new board has no such run id).
pub fn reset_agent_view_state<V: Default>(
    agent_view: &mut crate::app::AgentView,
    cell: &std::sync::RwLock<Option<crate::app::AgentView>>,
    subagent: &Mutex<V>,
) {
    *agent_view = crate::app::AgentView::Main;
    *cell
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(crate::app::AgentView::Main);
    *subagent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = V::default();
}

/// Forget the outgoing session's per-session view state: the footer's usage
/// totals / context percentage / session name, the cache-hit and routed-model
/// markers, the background/bash counters, the queued steering/follow-up
/// lines and the focused subagent view. Every session rebind runs this (via
/// [`reset_session_transcript`]): `/clear`, `/new`, `/resume`, `/fork`,
/// `/clone`, `/import`, `/tree` navigation and the `/sessions` tab switches.
///
/// The program-level status is separate ([`App::program_status_session_reset`],
/// OSC 7501): that reports the run/name to the terminal integration, this
/// resets what the footer and the dock render.
fn reset_session_view_state(app: &mut App) {
    clear_session_view_fields(
        &mut app.usage_totals,
        &mut app.context_percent,
        &mut app.session_name,
        &mut app.cache_hit_rate,
        &mut app.last_routed,
    );
    app.background_running.store(0, Ordering::Relaxed);
    app.bash_running.store(false, Ordering::SeqCst);
    // BASHMODE belongs to the outgoing composer too: a new/cleared session
    // starts in normal AI input.
    app.editor.clear_bash_mode();
    // Every in-flight `!` bash belongs to the outgoing transcript: its
    // completion must not touch the new one's block or Esc state.
    app.active_bash_request = None;
    // The subagent focus belongs to the outgoing session's run board: the new
    // board has different run ids (or none), so `sync_agent_view` would find
    // no row and return early, leaving the OLD header/chat painted over the
    // new session. Return to the main view and drop the cached arm — the same
    // state Esc leaves behind, without waiting for a keypress.
    reset_agent_view_state(
        &mut app.agent_view,
        &app.agent_view_cell,
        &app.agent_view_subagent,
    );
    app.pending_steering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    app.pending_follow_up
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    // Session switch / `/clear`: the outgoing session's name, usage, routed
    // model and auth-derived markers must not survive in EITHER footer face.
    app.refresh_footer_caches();
}

/// Shared `/clear` + `/new` command path (upstream `handleClearCommand` and
/// the `/new` built-in both call `runtimeHost.newSession()`): forget the
/// outgoing session's program status and per-session view state, wipe the
/// visible transcript/viewport/live-stream slots, and attach a fresh session
/// on the worker. The status notice uses the upstream wording
/// (`✓ New session started`, rendered dim by [`ChatEntry::Notice`]).
pub(crate) fn start_new_session(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    // Issue the switch BEFORE wiping anything: `try_send` can be refused (a
    // full command queue) or find the worker gone, and an optimistic wipe +
    // "New session started" would then claim a session that never started
    // (and destroy the visible transcript of the one still running).
    let switch_epoch = app.session_switch.begin();
    let delivery = worker.new_session(switch_epoch);
    match delivery {
        CommandDelivery::Delivered => {
            app.program_status_session_reset();
            reset_session_transcript(app, entries);
            // The run in flight dies with the old session; say so BEFORE the
            // reset notice, the same warning `/sessions new` prints. Silently
            // throwing away a streaming turn (and its partial output) reads as
            // a bug.
            if worker.is_streaming() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Starting a new session aborts the current run".to_string(),
                });
            }
            // The outgoing run's queued events must not repopulate the reset
            // transcript: arm the gate until the worker acknowledges the swap.
            arm_session_switch(app, true, switch_epoch);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "New session started".to_string(),
            });
        }
        CommandDelivery::Refused => {
            app.session_switch.settle(switch_epoch);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Warning,
                text: "New session not started: the agent worker is busy. Try again.".to_string(),
            });
        }
        CommandDelivery::Gone => {
            app.session_switch.settle(switch_epoch);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Error,
                text: "New session not started: the agent worker is not running.".to_string(),
            });
        }
    }
}

/// Arm the session-switch gate for a command that was just issued. `sent`
/// is the worker channel's result: when the worker is gone nothing will
/// acknowledge the epoch, so settle it immediately (the gate must never stay
/// armed with no reply pending).
pub(crate) fn arm_session_switch(app: &mut App, sent: bool, switch_epoch: u64) {
    if !sent {
        app.session_switch.settle(switch_epoch);
    }
}

/// Wipe the rendered transcript for a session switch/new/fork
/// (upstream `rebindCurrentSession` → `chatContainer.clear()` +
/// `renderInitialMessages`, interactive-mode.ts:2012/2212/3466): the outgoing
/// session's entries must never mix with the incoming replay. Also returns
/// the viewport to follow-end (F6: a stale offset would point into the
/// outgoing session's scrollback), resets the per-session footer counters and
/// arms the loop's live-stream reset.
pub(crate) fn reset_session_transcript(app: &mut App, entries: &mut Vec<ChatEntry>) {
    // The outgoing session's dialogs belong to the old transcript: close the
    // visible one, drop queued requests and cancel internal waiters before
    // the rebind, so nothing surfaces over the incoming session.
    app.clear_dialog_state();
    reset_session_view_state(app);
    entries.clear();
    // The transcript reset is the one point where the entries vector is known
    // to be dead: its slot array was sized by the OUTGOING session (one
    // `ChatEntry` per message/tool block — ~200 bytes each) and `clear` alone
    // keeps that allocation for the rest of the process. The entry payloads
    // (message Arcs, tool outputs) are freed by `clear` itself; the chatside
    // release (`ChatContainer::set_entries(&[])` below) covers the committed
    // children and their per-entry render caches.
    entries.shrink_to_fit();
    // F6: a scrolled-back viewport would point past the (now empty) frame.
    app.core.set_scroll_offset(0);
    app.chat
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_entries(&[]);
    app.chat_blocks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
    // Deferred/dirty ids name the outgoing transcript's blocks; drop them so
    // the next frame doesn't keep chasing a vanished block forever.
    app.core.clear_pending_frame_work();
    // Custom-entry render slots are keyed by payload allocation identity:
    // every one of them belonged to the outgoing transcript, so retire them
    // together with their entries instead of letting dead pointers pile up
    // across session switches.
    app.custom_renders.clear();
    app.transcript_epoch.fetch_add(1, Ordering::Relaxed);
    app.chat_revision.fetch_add(1, Ordering::Relaxed);
    // The event loop drops streaming_entry / tool_entries on
    // its next tick (they are loop locals; the flag is the seam).
    app.transcript_reset = true;
}

/// `/resume`: list the directory's sessions, run the full-screen picker, and
/// attach the picked session on the worker. The picker swaps the alternate
/// screen out; in fullscreen mode the surface is re-entered and the next
/// frame full-repaints (clearing first), while a regular-mode run keeps its
/// cached main-screen frame and repaints only the diff.
pub(crate) fn handle_resume_command(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    let cwd_text = super::current_cwd_text();
    // Re-resolve at the picker seam (D8): a default-layout root follows the
    // live agent dir, so the listing matches where `/new`/`/fork` would write.
    let session_dir = app.session_dir_path();
    let session_dir = std::path::Path::new(&session_dir);
    // Scope display in the picker: the current directory's sessions plus the
    // full list; Tab switches between them (upstream session-selector
    // `listAll`). One directory scan + an in-memory partition: two filtered
    // scans read and parsed every session file twice.
    let all_sessions = pir_core::session_manager::SessionManager::list_sessions(session_dir, None);
    let sessions =
        pir_core::session_manager::SessionManager::filter_sessions_by_cwd(&all_sessions, &cwd_text);
    if sessions.is_empty() && all_sessions.is_empty() {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: "No sessions found for this directory".to_string(),
        });
        return;
    }
    // The session picker is a synchronous crossterm UI, not the VT byte
    // reader. Temporarily switch the console to INPUT_RECORD mode and restore
    // exactly the flag state that was present on entry; the live BatchReader
    // keeps its startup decoder for the rest of the session.
    let _vt_picker = crate::stdin_buffer::suspend_windows_vt_input_for_picker();
    // The picker is a windowed list: resolve its keys through the live
    // keybinding map so `tui.select.*` / `app.session.*` overrides apply.
    let picked = crate::session_pick::pick_session_with_all_checked_protected_with(
        &sessions,
        &all_sessions,
        app.active_path.as_deref(),
        Some(&app.keybindings),
    )
    .ok()
    .flatten();
    drop(_vt_picker);
    // Restore the TUI surface the picker swapped out. The picker always
    // leaves raw mode + the alternate screen on return, so raw mode is
    // re-enabled unconditionally; the alternate screen is re-entered only in
    // fullscreen mode (after any cwd prompt — see
    // [`restore_tui_surface_after_prompt`]) — a regular-mode TUI lives on the
    // main screen, and entering the alternate screen here would repaint it on
    // exit (interactive-mode.ts keeps regular mode out of 1049 entirely).
    //
    // The cached frame is stale only in FULLSCREEN mode (the picker owned the
    // alternate buffer; the surface must re-enter it and repaint from
    // scratch). In regular mode the picker never touched the main screen, so
    // the cached frame is still exactly what the terminal shows: dropping it
    // would force a whole-frame re-write whose head (the startup header) is
    // emitted a second time for one app start (`/resume` is the reported
    // trigger — the attach step re-printed the boot block). Keep the diff
    // renderer's cache instead; the rebind below changes `entries`, which the
    // diff repaints incrementally.
    let _ = crossterm::terminal::enable_raw_mode();
    match picked {
        // Full open, deliberately: the rebind swaps the manager on the live
        // session, and the swap emits `session_tree` to extensions — a paged
        // manager would hand them a tail-window tree with no way to say so.
        // (The startup attach has no plugins attached yet and stays
        // tail-first; a resumed huge session's memory win needs a streamed
        // tree event first, named in the lane report.)
        Some(path) => match pir_core::session_manager::SessionManager::open(&path) {
            Ok(mut manager) => {
                // A live foreign writer owns this transcript (A28-F01): never
                // attach a second one and interleave turns. Same-process
                // reopens (a tab switch, /fork's source read) remain allowed.
                if let Err(error) = manager.ensure_exclusive_writer() {
                    restore_tui_surface_after_prompt(app);
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Error,
                        text: format!("cannot open session: {error}"),
                    });
                    return;
                }
                // §6 #16 (upstream `switchSession` → `assertSessionCwdExists`
                // + `handleResumeSession`'s MissingSessionCwdError catch): the
                // stored cwd is gone. Offer the upstream Continue/Cancel
                // choice; Continue reopens with the current cwd as the
                // override, Cancel leaves the outgoing session untouched.
                let (manager, resumed_in_current_cwd) = match manager.missing_session_cwd() {
                    Some(issue) => {
                        // Same synchronous-crossterm boundary as the session
                        // picker above.
                        let _vt_picker = crate::stdin_buffer::suspend_windows_vt_input_for_picker();
                        let choice =
                            crate::session_cwd::prompt_missing_session_cwd(&issue, &cwd_text);
                        drop(_vt_picker);
                        match crate::session_cwd::missing_cwd_override(choice, &cwd_text) {
                            Some(fallback) => {
                                match crate::session_cwd::open_session_in_current_cwd(
                                    &path, &fallback,
                                ) {
                                    Ok(manager) => (manager, true),
                                    Err(error) => {
                                        restore_tui_surface_after_prompt(app);
                                        entries.push(ChatEntry::Notice {
                                            kind: crate::app::NoticeKind::Error,
                                            text: format!("cannot open session: {error}"),
                                        });
                                        return;
                                    }
                                }
                            }
                            None => {
                                // The nested prompt left the alternate
                                // screen: restore the TUI surface before
                                // reporting the cancellation.
                                restore_tui_surface_after_prompt(app);
                                entries.push(ChatEntry::Notice {
                                    kind: crate::app::NoticeKind::Status,
                                    text: "Resume cancelled".to_string(),
                                });
                                return;
                            }
                        }
                    }
                    None => (manager, false),
                };
                // The picker (and a possible cwd prompt) left the alternate
                // screen: re-enter it and drop the stale frame so the next
                // render repaints the whole surface.
                restore_tui_surface_after_prompt(app);
                app.program_status_session_reset();
                // The switch wipes the outgoing transcript; the worker
                // replays the resumed session's stored history right after
                // the rebind (upstream `chatContainer.clear()` +
                // `renderInitialMessages`).
                reset_session_transcript(app, entries);
                let switch_epoch = app.session_switch.begin();
                let sent = worker.open_session(manager, switch_epoch);
                arm_session_switch(app, sent, switch_epoch);
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: if resumed_in_current_cwd {
                        "Resuming session in current cwd".to_string()
                    } else {
                        format!("Resuming session: {}", path.display())
                    },
                });
            }
            Err(error) => {
                restore_tui_surface_after_prompt(app);
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Error,
                    text: format!("cannot open session: {error}"),
                });
            }
        },
        None => {
            restore_tui_surface_after_prompt(app);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "No session selected".to_string(),
            });
        }
    }
}

/// Re-enter the fullscreen surface after a nested full-screen prompt (the
/// session picker or the missing-cwd prompt) left the alternate screen. The
/// cached frame is stale once the alternate buffer was released, so the next
/// render repaints from scratch; regular mode keeps its main-screen cache.
fn restore_tui_surface_after_prompt(app: &mut App) {
    // Nested crossterm prompts consume Resize events themselves. Re-read the
    // actual terminal geometry before the main renderer resumes so a resize
    // that happened while the picker/cwd prompt was active is not lost.
    if let Ok((columns, rows)) = crossterm::terminal::size() {
        app.core
            .terminal()
            .set_size(columns as usize, rows as usize);
    }
    if app.fullscreen {
        let _ = crossterm::execute!(std::io::stdout(), EnterAlternateScreen);
        app.core.invalidate_frame();
    }
}

// ---------------------------------------------------------------------------
// /sessions — same-window session tabs.
//
// The tab model is pure (see `crate::app`); this section is only the effects:
// switching attaches a tab's session file through the SAME path `/resume`
// uses (`WorkerCommand::OpenSession` → `replace_session_storage` + replay), so
// keeping N tabs open never means N live `AgentSession`s.
// ---------------------------------------------------------------------------

/// Switch to the session file at `path` (the shared attach path). The
/// outgoing tab's editor text is saved as its draft first; the worker aborts
/// an in-flight run before swapping storage (the existing deferral), and it
/// opens/parses the target file off the UI thread.
pub(crate) fn switch_to_session_path(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    path: &str,
) {
    let draft = app.editor.get_text();
    crate::app::save_active_draft(&mut app.tabs, app.active_path.as_deref(), &draft);
    attach_session_path(app, entries, worker, path);
}

/// Resolve a session's missing stored cwd into an attach target.
///
/// Upstream (`main.ts` startup flow and `handleResumeSession`'s
/// `MissingSessionCwdError` catch) offers three choices: continue in the
/// current cwd (`cwdOverride`, asks again next time), fork into it (a NEW
/// session id, the original kept, no prompt on the next resume), or cancel.
pub(crate) fn resolve_missing_session_cwd(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    path: &str,
    session_dir_source: &SessionDirSource,
    cwd: &str,
) -> CwdRecovery {
    let Some(issue) = crate::session_cwd::detect_missing_session_cwd(std::path::Path::new(path))
    else {
        // The stored cwd still exists: attach as-is.
        return CwdRecovery::Attach {
            path: path.to_string(),
            cwd_override: None,
        };
    };
    let cwd_text = cwd.to_string();
    let _vt_picker = crate::stdin_buffer::suspend_windows_vt_input_for_picker();
    let choice = crate::session_cwd::prompt_missing_session_cwd_with(
        &issue,
        &cwd_text,
        Some(&app.keybindings),
    );
    drop(_vt_picker);
    let resolution = crate::session_cwd::missing_cwd_resolution(choice, &cwd_text);
    // The prompt owned the alternate screen: restore the TUI surface before
    // the switch notices repaint.
    restore_tui_surface_after_prompt(app);
    match resolution {
        crate::session_cwd::MissingCwdResolution::ContinueIn { cwd } => CwdRecovery::Attach {
            path: path.to_string(),
            cwd_override: Some(cwd),
        },
        crate::session_cwd::MissingCwdResolution::ForkInto { cwd } => {
            // An explicit `--session-dir` is a real custom store and stays
            // pinned; the default layout follows the FORK's cwd, not the
            // source's (upstream passes `getCustomSessionDir()`, undefined for
            // a default store).
            let session_dir = match session_dir_source {
                SessionDirSource::Pinned(dir) => Some(std::path::Path::new(dir)),
                SessionDirSource::AgentDirDefault => None,
            };
            match crate::session_cwd::fork_missing_session_into(
                std::path::Path::new(path),
                &cwd,
                session_dir,
            ) {
                Ok(fork) => match fork.session_file() {
                    Some(fork_path) => CwdRecovery::Attach {
                        path: fork_path.to_string_lossy().into_owned(),
                        // The fork's header already stores the current cwd.
                        cwd_override: None,
                    },
                    None => {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Error,
                            text: "cannot fork session: the fork has no file".to_string(),
                        });
                        CwdRecovery::Cancelled
                    }
                },
                Err(error) => {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Error,
                        text: format!("cannot fork session: {error}"),
                    });
                    CwdRecovery::Cancelled
                }
            }
        }
        crate::session_cwd::MissingCwdResolution::Cancel => {
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "Resume cancelled".to_string(),
            });
            CwdRecovery::Cancelled
        }
    }
}

/// Attach `path` without touching the draft (the caller already saved or the
/// outgoing tab was closed): hand the switch to the worker, which opens and
/// parses the session FILE off the UI thread and replays it. The UI applies
/// the transcript reset and notices when the worker answers
/// [`WorkerEvent::SessionOpened`] (sent before the replay events), and keeps
/// the outgoing transcript on [`WorkerEvent::SessionOpenFailed`].
///
/// §6 #16: the target's stored cwd is checked here (bounded header probe)
/// BEFORE the worker opens it. A missing cwd offers the upstream
/// Continue/Cancel prompt; Continue passes the current cwd as the worker's
/// `cwdOverride`, Cancel leaves the outgoing session untouched.
fn attach_session_path(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    path: &str,
) {
    let session_dir = app.session_dir.clone();
    attach_session_path_with(app, entries, worker, path, &session_dir);
}

/// [`attach_session_path`] with an explicit session-dir source (the startup
/// hop already resolved one and has not built [`App`] yet).
fn attach_session_path_with(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    path: &str,
    session_dir_source: &SessionDirSource,
) {
    let cwd = super::current_cwd_text();
    match resolve_missing_session_cwd(app, entries, path, session_dir_source, &cwd) {
        CwdRecovery::Attach {
            path: attach_path,
            cwd_override,
        } => attach_session_path_with_override(app, worker, &attach_path, cwd_override),
        CwdRecovery::Cancelled => {}
    }
}

/// [`attach_session_path`] once the cwd recovery (if any) was resolved. Used
/// by `/sessions close`, which must ask the question BEFORE it removes the
/// outgoing tab: a cancelled prompt then leaves the tab model unchanged.
fn attach_session_path_with_override(
    app: &mut App,
    worker: &WorkerHandle,
    path: &str,
    cwd_override: Option<String>,
) {
    // Snapshot the run state at the SWITCH REQUEST, not when the worker-side
    // open completes: the warning describes the run the user switched away
    // from. The worker echoes the flag back on `SessionOpened`.
    let warn_abort = worker.is_streaming();
    // The transcript is reset on `SessionOpened` (the worker opens the file
    // first and leaves the outgoing session untouched on failure), but the
    // gate is armed NOW: the outgoing run's queued events must not mutate the
    // outgoing transcript between the request and its reset either.
    let switch_epoch = app.session_switch.begin();
    let sent = worker.open_session_path(path.to_string(), cwd_override, warn_abort, switch_epoch);
    arm_session_switch(app, sent, switch_epoch);
}

/// Effect of an OPENED switch target: reset, then the abort warning (only
/// when a run was streaming at request time) and the switch status line.
pub fn session_switch_opened_effect(path: &str, warn_abort: bool) -> SessionSwitchEffect {
    let mut notices = Vec::with_capacity(2);
    if warn_abort {
        notices.push((
            crate::app::NoticeKind::Warning,
            "Switching aborts the current run".to_string(),
        ));
    }
    notices.push((
        crate::app::NoticeKind::Status,
        format!("Switching session: {path}"),
    ));
    SessionSwitchEffect {
        reset_transcript: true,
        notices,
    }
}

/// Effect of a FAILED switch open: nothing is reset — the outgoing
/// transcript stays exactly as it was and only the error is reported.
pub fn session_switch_failed_effect(error: &str) -> SessionSwitchEffect {
    SessionSwitchEffect {
        reset_transcript: false,
        notices: vec![(
            crate::app::NoticeKind::Error,
            format!("cannot open session: {error}"),
        )],
    }
}

/// Apply one `/sessions` switch reply's transcript-side effect. A successful
/// open resets the outgoing transcript/view state and appends the notices in
/// order; a failed open only appends the error (the outgoing session stays
/// live on screen).
pub(crate) fn apply_session_switch_effect(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    effect: SessionSwitchEffect,
) {
    if effect.reset_transcript {
        app.program_status_session_reset();
        reset_session_transcript(app, entries);
    }
    for (kind, text) in effect.notices {
        entries.push(ChatEntry::Notice { kind, text });
    }
}

impl SessionSwitchGate {
    /// Register a switch command and return its epoch (passed to the worker).
    pub fn begin(&mut self) -> u64 {
        self.latest = self.latest.saturating_add(1);
        self.latest
    }

    /// Acknowledge `epoch`: the worker finished that switch (successfully or
    /// not) and any event that follows belongs to the attached session.
    pub fn settle(&mut self, epoch: u64) {
        if epoch > self.settled {
            self.settled = epoch;
        }
    }

    /// Whether a switch is in flight (the gate drops outgoing-run events).
    pub fn is_pending(&self) -> bool {
        self.settled < self.latest
    }

    /// Whether an event of the given nature must be ignored right now.
    /// `outgoing_run` is true for stream/assistant/tool/usage/queue events,
    /// which belong to the run the switch aborts.
    pub fn drops(&self, outgoing_run: bool) -> bool {
        self.is_pending() && outgoing_run
    }
}

/// Whether `event` describes the run a pending session switch is replacing.
/// These events are dropped while the gate is armed: the worker persists the
/// outgoing turn, and applying them would mutate the already-reset transcript
/// (a missing live entry would even create a fresh `Streaming` entry).
pub(crate) fn session_switch_drops_event(event: &WorkerEvent) -> bool {
    matches!(
        event,
        WorkerEvent::StreamDelta { .. }
            | WorkerEvent::ThinkingDelta { .. }
            | WorkerEvent::AssistantDone(_)
            | WorkerEvent::Usage { .. }
            | WorkerEvent::ToolCallArgs { .. }
            | WorkerEvent::ToolExecutionStarted { .. }
            | WorkerEvent::ToolExecutionFinished { .. }
            | WorkerEvent::ToolUpdate { .. }
            | WorkerEvent::ToolPreviewReady { .. }
            | WorkerEvent::ToolCallsAborted { .. }
            | WorkerEvent::QueueUpdate { .. }
            | WorkerEvent::EntryAppended { .. }
            | WorkerEvent::Dequeued { .. }
            | WorkerEvent::BackgroundCalls(_)
            | WorkerEvent::BackgroundFinished { .. }
            | WorkerEvent::CompactionStarted
            | WorkerEvent::CompactionEnded { .. }
            // A rename belongs to the session being replaced; the attach
            // announces the incoming session's own name after the gate opens.
            | WorkerEvent::SessionInfoChanged { .. }
    )
}

/// Refresh the ACTIVE tab's title after the first prompt of a fresh session.
///
/// A new tab is announced with its file stem as the title (`SessionAttached`)
/// because the session has no messages yet. Once the first prompt is known,
/// the stem gives way to the normal [`crate::app::session_tab_title`]
/// precedence (name > first-message preview > stem). Only a tab still showing
/// its stem is eligible, so later prompts — and tabs already titled by
/// `/name` or a replayed first message — are never renamed.
///
/// Returns whether the title changed; the caller refreshes the footer only on
/// `true` (no timer, no repaint when nothing changed).
pub fn refresh_active_tab_title(
    tabs: &mut [crate::app::SessionTab],
    active_path: Option<&str>,
    name: Option<&str>,
    first_user_message: Option<&str>,
) -> bool {
    let Some(index) = crate::app::active_tab_index(tabs, active_path) else {
        return false;
    };
    let path = tabs[index].path.as_str();
    if tabs[index].title != crate::app::session_tab_title(None, None, path) {
        return false;
    }
    let title = crate::app::session_tab_title(name, first_user_message, path);
    if tabs[index].title == title {
        return false;
    }
    tabs[index].title = title;
    true
}

/// Apply one `session_info_changed` name to the open tab list.
///
/// `Some(name)` renames the active tab exactly like `/name`; `None` (a clear
/// from an extension/RPC caller) falls back to the normal tab-title
/// precedence (`first_user_message` preview, then the file stem) instead of
/// leaving the cleared name behind. Returns the active tab's title, or
/// `None` when no tab matches `active_path` (e.g. `--no-session`).
#[doc(hidden)]
pub fn apply_session_info_changed(
    tabs: &mut [crate::app::SessionTab],
    active_path: Option<&str>,
    name: Option<&str>,
    first_user_message: Option<&str>,
) -> Option<String> {
    let path = active_path?;
    let title = crate::app::session_tab_title(name, first_user_message, path);
    let index = crate::app::active_tab_index(tabs, active_path)?;
    tabs[index].title = title.clone();
    Some(title)
}

/// Activate the next/previous open tab (wrapping), attaching its session file
/// through [`switch_to_session_path`].
pub(crate) fn cycle_session_tab(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    forward: bool,
) {
    if app.tabs.is_empty() {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "No session tabs are open".to_string(),
        });
        return;
    }
    if app.tabs.len() == 1 {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Only one session tab is open".to_string(),
        });
        return;
    }
    let Some(target) = crate::app::cycle_tab(&app.tabs, app.active_path.as_deref(), forward) else {
        return;
    };
    if app.active_path.as_deref() == Some(target.as_str()) {
        return;
    }
    switch_to_session_path(app, entries, worker, &target);
}

/// `/sessions new`: start a fresh session; the worker answers with
/// `SessionAttached` for the new tab.
pub(crate) fn start_new_session_tab(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    let draft = app.editor.get_text();
    crate::app::save_active_draft(&mut app.tabs, app.active_path.as_deref(), &draft);
    app.program_status_session_reset();
    reset_session_transcript(app, entries);
    if worker.is_streaming() {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: "Starting a new session aborts the current run".to_string(),
        });
    }
    let switch_epoch = app.session_switch.begin();
    let sent = matches!(
        worker.new_session(switch_epoch),
        crate::terminal::CommandDelivery::Delivered
    );
    arm_session_switch(app, sent, switch_epoch);
    entries.push(ChatEntry::Notice {
        kind: crate::app::NoticeKind::Status,
        text: "Starting a new session…".to_string(),
    });
}

/// `/sessions close`: drop the active tab and attach the nearest survivor; a
/// close with no tabs left starts a fresh session (`/new`) instead.
fn close_active_session_tab(app: &mut App, entries: &mut Vec<ChatEntry>, worker: &WorkerHandle) {
    let Some(active) = app.active_path.clone() else {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "No session tabs are open".to_string(),
        });
        return;
    };
    // Resolve the survivor's cwd BEFORE the close mutates the tab model: a
    // cancelled Continue/Fork/Cancel prompt must leave the outgoing tab in
    // place. A `fork` resolution returns the NEW file, which the attach then
    // opens instead of the survivor.
    let cwd = super::current_cwd_text();
    let recovery = {
        let mut preview_tabs = app.tabs.clone();
        let mut preview_active = app.active_path.clone();
        let preview_next = crate::app::close_tab(&mut preview_tabs, &mut preview_active, &active);
        match &preview_next {
            Some(path) => {
                match resolve_missing_session_cwd(
                    app,
                    entries,
                    path,
                    &app.session_dir.clone(),
                    &cwd,
                ) {
                    CwdRecovery::Attach { path, cwd_override } => Some((path, cwd_override)),
                    CwdRecovery::Cancelled => return,
                }
            }
            None => None,
        }
    };
    let next = crate::app::close_tab(&mut app.tabs, &mut app.active_path, &active);
    // Session switch: the tab indicator and (for a factory footer) the
    // extension-visible snapshot both move.
    app.refresh_footer_caches();
    match (next, recovery) {
        // The closed tab's draft dies with it; the survivor's stored draft is
        // restored by `SessionAttached`, so this attach must NOT save the
        // (empty) editor into it.
        (Some(_), Some((path, cwd_override))) => {
            attach_session_path_with_override(app, worker, &path, cwd_override)
        }
        (Some(path), None) => attach_session_path_with_override(app, worker, &path, None),
        (None, _) => start_new_session_tab(app, entries, worker),
    }
}

/// `/sessions <index>`: attach the 1-based tab position.
fn switch_to_session_index(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    index: usize,
) {
    if index == 0 || index > app.tabs.len() {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: format!(
                "No session tab {index}; {} open (use /sessions to list them)",
                app.tabs.len()
            ),
        });
        return;
    }
    let path = app.tabs[index - 1].path.clone();
    if app.active_path.as_deref() == Some(path.as_str()) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: format!("Already on session tab {index}"),
        });
        return;
    }
    switch_to_session_path(app, entries, worker, &path);
}

/// The `/sessions` argument dispatch (grammar in
/// [`crate::slash::sessions_argument`]).
pub(crate) fn handle_sessions_command(
    args: &str,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    use crate::slash::SessionsArgument;
    match crate::slash::sessions_argument(args) {
        SessionsArgument::Picker => open_sessions_selector(app),
        SessionsArgument::New => start_new_session_tab(app, entries, worker),
        SessionsArgument::Next => cycle_session_tab(app, entries, worker, true),
        SessionsArgument::Prev => cycle_session_tab(app, entries, worker, false),
        SessionsArgument::Close => close_active_session_tab(app, entries, worker),
        SessionsArgument::Index(index) => switch_to_session_index(app, entries, worker, index),
        SessionsArgument::Path(path) => {
            if app.active_path.as_deref() == Some(path) {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: format!("Already on session: {path}"),
                });
            } else {
                switch_to_session_path(app, entries, worker, path);
            }
        }
    }
}

/// Open the bare-`/sessions` selector: `+ New session` first, then the open
/// tabs (the active one marked), then the cwd's persisted sessions that are
/// not already open.
fn open_sessions_selector(app: &mut App) {
    let cwd_text = super::current_cwd_text();
    // Same seam as `/resume`: list under the root a new session would use now.
    let session_dir = app.session_dir_path();
    let all_sessions = pir_core::session_manager::SessionManager::list_sessions(
        std::path::Path::new(&session_dir),
        None,
    );
    let sessions =
        pir_core::session_manager::SessionManager::filter_sessions_by_cwd(&all_sessions, &cwd_text);
    let mut rows = vec![SessionPickRow {
        target: SessionPickTarget::New,
        label: "+ New session".to_string(),
        detail: "start a fresh session".to_string(),
        current: false,
        // The action row is never hidden by the named-only filter.
        named: true,
    }];
    for (index, tab) in app.tabs.iter().enumerate() {
        rows.push(SessionPickRow {
            target: SessionPickTarget::Tab(tab.path.clone()),
            label: format!("[{}/{}] {}", index + 1, app.tabs.len(), tab.title),
            detail: tab.path.clone(),
            current: app.active_path.as_deref() == Some(tab.path.as_str()),
            // This picker does not keep a separate name flag for open tabs
            // (the title already prefers the name); keep active tabs visible.
            named: true,
        });
    }
    for summary in sessions {
        let path = summary.path.to_string_lossy().into_owned();
        if app.tabs.iter().any(|tab| tab.path == path) {
            continue;
        }
        let first_message = (summary.message_count > 0).then_some(summary.first_message.as_str());
        let title = crate::app::session_tab_title(summary.name.as_deref(), first_message, &path);
        let named = summary
            .name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty());
        rows.push(SessionPickRow {
            target: SessionPickTarget::Session(path.clone()),
            label: title,
            detail: path,
            current: false,
            named,
        });
    }
    app.overlay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sessions = Some(SessionsSelector::new(rows));
}

/// Output tail appended when a `!` block is settled without a completion (see
/// [`settle_orphan_user_bash`]).
const USER_BASH_CANCELLED_OUTPUT: &str = "Command cancelled.";

/// Settle the LAST `!` user-bash block still marked `pending`, returning its
/// index (or `None` when nothing is pending).
///
/// Esc aborts a running `!` command only by clearing `bash_running`: the
/// block itself stays pending until the worker's completion `ToolUpdate`
/// arrives and matches `active_bash_request`. When the next `!` is submitted
/// first, `handle_bash` claims a NEW request id, so the old completion is
/// dropped as stale (the mismatch check in the `ToolUpdate` arm) and the
/// abandoned block would render its `Running…` Loader for the rest of the
/// session. Settling it at submission time gives it a durable terminal state:
///
/// - `pending = false`, so the Loader is replaced by the result body;
/// - `args.cancelled = true`, the marker the dedicated
///   `BashExecutionComponent` port paints its Warning `(cancelled)` tail
///   from — the same shape the worker's own aborted completion reports;
/// - the streamed output is preserved and an explicit
///   `Command cancelled.` tail appended to it;
/// - `is_error = false`: a user cancellation is not a tool failure (the
///   worker's aborted completion reports `is_error: false` too).
///
/// Only `call_id: None` blocks carrying the `userBash` args marker are
/// eligible: model-issued bash cards always carry a provider call id and are
/// left untouched.
///
/// Only the TAIL-most pending block is settled. At runtime the single live
/// `!` slot guarantees at most one, and `begin_user_bash_block` appends the
/// new block after this settle, so the only way to meet several is a `pre-fix`
/// transcript that already accumulated abandoned blocks in its history. Those
/// are cleaned one per later `!` submission (each settle removes the last one,
/// so repeated submissions converge) instead of paying a full-transcript
/// mutation on every submission; a legacy orphan the user never issues
/// another `!` after stays `Running…`, exactly as it did before this settle
/// existed.
///
/// The scan itself is `rposition`-shaped (from the tail): the common
/// no-orphan case is the only full pass, and the ordinary settle case stops
/// at the tail block.
pub fn settle_orphan_user_bash(entries: &mut [ChatEntry]) -> Option<usize> {
    for (index, entry) in entries.iter_mut().enumerate().rev() {
        let ChatEntry::ToolExecution {
            call_id,
            tool_name,
            args,
            output,
            is_error,
            pending,
            ..
        } = entry
        else {
            continue;
        };
        if !*pending || call_id.is_some() || tool_name.as_str() != "bash" {
            continue;
        }
        if args.get("userBash").and_then(serde_json::Value::as_bool) != Some(true) {
            continue;
        }
        *pending = false;
        // The `userBash` check above proved `args` is an object.
        let mut cancelled_args = (**args).clone();
        cancelled_args
            .as_object_mut()
            .expect("userBash marker implies an object")
            .insert("cancelled".to_string(), serde_json::Value::Bool(true));
        *args = Arc::new(cancelled_args);
        let streamed = output.as_ref();
        let settled_output: Arc<str> = if streamed.is_empty() {
            Arc::from(USER_BASH_CANCELLED_OUTPUT)
        } else if streamed.ends_with(USER_BASH_CANCELLED_OUTPUT) {
            Arc::from(streamed)
        } else {
            Arc::from(format!("{streamed}\n{USER_BASH_CANCELLED_OUTPUT}"))
        };
        *output = settled_output;
        *is_error = false;
        return Some(index);
    }
    None
}

/// Transcript half of a `!`/`!!` submission: settle any abandoned pending
/// block (see [`settle_orphan_user_bash`]) and append the new pending block
/// the worker's updates will fill. Returns the settled index so the caller
/// can invalidate exactly that entry in the transcript caches.
///
/// Split out of [`handle_bash`] so the settle-before-create ordering is
/// testable without a [`WorkerHandle`] (the running guard, parse and worker
/// submission stay there).
pub fn begin_user_bash_block(
    entries: &mut Vec<ChatEntry>,
    command_text: &str,
    exclude_from_context: bool,
) -> Option<usize> {
    let settled = settle_orphan_user_bash(entries);
    // The pending user-bash block (its `userBash` args marker selects the
    // dedicated rendering in `ToolExecutionComponent`; `excludeFromContext`
    // recolors `!!` dim, bash-execution.ts:31-38).
    entries.push(ChatEntry::ToolExecution {
        call_id: None,
        tool_name: "bash".to_string(),
        args: Arc::new(serde_json::json!({
            "command": command_text,
            "userBash": true,
            "excludeFromContext": exclude_from_context,
        })),
        output: Arc::from(""),
        is_error: false,
        blocked: false,
        duration_ms: None,
        pending: true,
        details: None,
        started_at: Some(std::time::Instant::now()),
        preview: None,
        images: Arc::new(Vec::new()),
    });
    settled
}

/// `!`/`!!` bash submission. `command` is the editor text with the first `!`
/// stripped, so a leading `!` here marks `!!` (exclude from context),
/// mirroring the worker's `WorkerCommand::Bash` parse.
///
/// Port of upstream `handleBashCommand` (interactive-mode.ts:6987-7080): the
/// command runs in a dedicated transcript block (upstream
/// `BashExecutionComponent`) — the pending entry renders the `Running…`
/// Loader until the worker reports the result; the block header carries the
/// `$ <command>` line (no separate user message).
pub(crate) fn handle_bash(
    command: &str,
    app: &mut App,
    worker: &WorkerHandle,
    entries: &mut Vec<ChatEntry>,
) {
    // Upstream interactive-mode.ts:3351-3356: a second `!` while one runs is
    // refused and the editor text restored.
    if app.bash_running.load(Ordering::SeqCst) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: "A bash command is already running. Press Esc to cancel it first.".to_string(),
        });
        app.editor.set_text(&format!("!{command}"));
        app.editor.enter_bash_mode();
        return;
    }
    let (exclude_from_context, command_text) = match command.strip_prefix('!') {
        Some(rest) => (true, rest.trim()),
        None => (false, command.trim()),
    };
    // Upstream trims and skips an empty command, restoring the editor text
    // (interactive-mode.ts:3349-3355).
    if command_text.is_empty() {
        app.editor.set_text(&format!("!{command}"));
        app.editor.enter_bash_mode();
        return;
    }
    // The worker re-parses the extra leading `!` as `excludeFromContext`.
    let payload = if exclude_from_context {
        format!("!{command_text}")
    } else {
        command_text.to_string()
    };
    // Settle any block an Esc'd command left pending BEFORE the new command
    // claims the bash slot: `next_bash_request_id` below replaces
    // `active_bash_request`, so the old completion would be dropped as stale
    // and that block would render `Running…` forever. The settlement is an
    // in-place mutation of the transcript, so record it for the caches.
    if let Some(index) = begin_user_bash_block(entries, command_text, exclude_from_context) {
        app.note_entry_changed(index);
    }
    worker.run_bash(payload, app.next_bash_request_id());
    // A `!` bash is in flight: Esc aborts it (upstream `abortBash`); the
    // flag clears when the ToolUpdate for the bash output arrives.
    app.bash_running.store(true, Ordering::SeqCst);
}
