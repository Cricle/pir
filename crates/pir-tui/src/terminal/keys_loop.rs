use super::*;

/// Act on the `app.suspend` chord (upstream `handleCtrlZ`): SIGTSTP on Unix.
/// On Windows — reachable only through a user binding, since upstream's
/// native-win32 default is EMPTY — upstream shows the unsupported status and
/// does nothing, which pir mirrors here.
pub(crate) fn suspend_or_notice(app: &mut App, _entries: &mut Vec<ChatEntry>) {
    #[cfg(unix)]
    suspend_to_background(app);
    #[cfg(not(unix))]
    {
        let _ = app;
        _entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Suspend to background is not supported on Windows".to_string(),
        });
    }
}

/// Upstream `matchesKey(data, "enter")` shape used by the backslash-Enter
/// workaround: a plain Enter, or the LF shape non-kitty terminals emit for
/// Ctrl+J / shift+enter fallbacks. Public for the display-layer tests.
pub fn plain_enter_key(key: &KeyEvent) -> bool {
    (key.code == KeyCode::Enter
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT))
        || (key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL)
}

/// Whether the character before the cursor is a backslash (the shared half
/// of upstream `shouldSubmitOnBackslashEnter`). Public for the
/// display-layer tests.
pub fn backslash_before_cursor(state: &EditorState) -> bool {
    state.cursor_col > 0
        && state
            .lines
            .get(state.cursor_line)
            .is_some_and(|line| line.chars().nth(state.cursor_col - 1) == Some('\\'))
}

/// `shift+backspace` (exactly shift + backspace) — the extra hardcoded alias
/// upstream keeps next to the `tui.editor.deleteCharBackward` id
/// (`matchesKey(data, "shift+backspace")`, editor.ts:841).
fn is_shift_chord(key: &KeyEvent, code: KeyCode) -> bool {
    key.code == code
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Delete-character-backward dispatch: the `tui.editor.deleteCharBackward`
/// id (settings overridable) OR the hardcoded `shift+backspace` alias
/// (upstream editor.ts:841). Public for the keybinding wiring tests.
pub fn delete_char_backward_key(kb: &crate::keybindings::Keybindings, key: &KeyEvent) -> bool {
    kb.matches_id("tui.editor.deleteCharBackward", key) || is_shift_chord(key, KeyCode::Backspace)
}

/// Delete-character-forward dispatch: the `tui.editor.deleteCharForward` id
/// OR the hardcoded `shift+delete` alias (upstream editor.ts:845). Public for
/// the keybinding wiring tests.
pub fn delete_char_forward_key(kb: &crate::keybindings::Keybindings, key: &KeyEvent) -> bool {
    kb.matches_id("tui.editor.deleteCharForward", key) || is_shift_chord(key, KeyCode::Delete)
}

/// The `app.message.dequeue` status line (upstream `handleDequeue`,
/// interactive-mode.ts:4507-4514). Public for the display-layer tests.
pub fn dequeue_status_text(restored: usize) -> String {
    if restored == 0 {
        "No queued messages to restore".to_string()
    } else {
        format!(
            "Restored {restored} queued message{} to editor",
            if restored == 1 { "" } else { "s" }
        )
    }
}

/// Number of queued steering/follow-up display messages (the
/// `app.message.dequeue` guard).
fn queued_message_count(app: &App) -> usize {
    app.pending_steering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
        + app
            .pending_follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
}

/// Abort a streaming run after restoring its queued messages to the editor.
///
/// Both abort chords share this: Esc (`defaultEditor.onEscape` →
/// `restoreQueuedMessagesToEditor({ abort: true })`) and Ctrl+C
/// (`handleCtrlC`). The ORDER is load-bearing — a dequeue after the abort
/// races the run teardown and can lose the texts — and a queue-less abort
/// skips the dequeue so it does not print a "No queued messages to restore"
/// notice on a plain interrupt.
///
/// The drain itself rides the worker's `Dequeued` event; this helper only
/// fires the request.
pub(crate) fn abort_restoring_queue(app: &App, worker: &WorkerHandle) {
    if queued_message_count(app) > 0 && worker.is_streaming() {
        worker.dequeue();
    }
    worker.abort();
}

/// The external-editor command (upstream `getExternalEditorCommand`,
/// settings-manager.ts:946-956): the `externalEditor` setting, then
/// $VISUAL/$EDITOR, then the platform default.
fn external_editor_command(configured: &Option<PiConfiguredModel>) -> String {
    if let Some(setting) = configured
        .as_ref()
        .and_then(|configured| configured.settings.external_editor.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return setting.to_string();
    }
    for variable in ["VISUAL", "EDITOR"] {
        if let Ok(value) = std::env::var(variable) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if cfg!(windows) {
        "notepad".to_string()
    } else {
        "nano".to_string()
    }
}

/// The user-facing reason an external editor run failed (upstream
/// `ExternalEditorResult`'s `message`, external-editor.ts): a launcher
/// failure names the command, an exit failure reports the code or signal.
#[doc(hidden)]
pub fn external_editor_exit_message(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!(
                "External editor exited with {}; prompt unchanged",
                external_editor_signal_name(signal)
            );
        }
    }
    match status.code() {
        Some(code) => format!("External editor exited with code {code}; prompt unchanged"),
        None => "External editor exited with an unknown status; prompt unchanged".to_string(),
    }
}

#[cfg(unix)]
fn external_editor_signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("signal {signal}"),
    };
    name.to_string()
}

/// Round-trip `content` through the user's external editor (upstream
/// `editInExternalEditor`, external-editor.ts): save to a temp file, suspend
/// the TUI (leave raw mode + the alternate screen), spawn the editor, then
/// re-import. `Ok(None)` = the editor was not launched (content unchanged);
/// `Err` carries the user-facing failure message.
fn open_external_editor(app: &App, content: &str) -> Result<Option<String>, String> {
    let command = external_editor_command(&app.configured);
    let fullscreen = app.fullscreen;
    let directory = std::env::temp_dir().join(format!("pir-editor-{}", std::process::id()));
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("External editor failed: {error}"))?;
    let file_path = directory.join("prompt.md");
    std::fs::write(&file_path, content)
        .map_err(|error| format!("External editor failed: {error}"))?;

    // FIX-B18: drain the async frame writer before the synchronous leave
    // sequence (same race as `suspend_to_background`: a queued frame would be
    // written to the main screen after `LeaveAlternateScreen`).
    let _ = app
        .core
        .terminal()
        .flush_bounded(Duration::from_millis(100));
    let _ = disable_raw_mode();
    let mut out = std::io::stdout();
    let _ = out.execute(LeaveAlternateScreen);

    // The upstream launch notice (external-editor.ts:20), printed while the
    // TUI is suspended so it lands in the normal screen buffer.
    {
        use std::io::Write;
        let mut stdout = std::io::stdout();
        let _ = write!(
            stdout,
            "Launching external editor: {command}\nPi will resume when the editor exits.\n"
        );
        let _ = stdout.flush();
    }

    let spawn_result = {
        let file_path = file_path.clone();
        // The command is the user's own editor configuration (upstream splits
        // on whitespace; a shell resolves the rest).
        let mut parts = command.split_whitespace();
        let program = parts.next().unwrap_or(command.as_str()).to_string();
        let args: Vec<String> = parts.map(str::to_string).collect();
        std::process::Command::new(program)
            .args(args)
            .arg(&file_path)
            .status()
    };
    // Restore the TUI surface regardless of the editor's fate. Fullscreen
    // mode re-enters the alternate screen; regular mode stays on the main
    // screen (the TUI's own startup rule).
    let _ = enable_raw_mode();
    if fullscreen {
        let _ = out.execute(EnterAlternateScreen);
    }
    let result = match spawn_result {
        Ok(status) if status.success() => std::fs::read_to_string(&file_path)
            .map(|read| {
                // Upstream strips a BOM and one trailing newline.
                let trimmed = read.strip_prefix('\u{feff}').unwrap_or(&read);
                Some(trimmed.strip_suffix('\n').unwrap_or(trimmed).to_string())
            })
            .map_err(|error| format!("External editor failed: {error}")),
        Ok(status) => Err(external_editor_exit_message(&status)),
        // The editor could not be launched (missing binary, PATH, or a WSL
        // cwd too deep for a Windows editor; upstream #11627). The cwd is
        // intentionally kept so project-relative paths still work.
        Err(_) => Err(format!("Failed to launch external editor: {command}")),
    };
    let _ = std::fs::remove_dir_all(&directory);
    result
}

/// Spawn the git-branch HEAD watcher (upstream `FooterDataProvider`'s
/// fs-watch on `.git/HEAD` + `onBranchChange`): resolve the checkout's HEAD
/// path ONCE at startup, then poll only that file every
/// [`GIT_BRANCH_POLL_INTERVAL`] (5 s), reporting branch names — or
/// `"detached"` on a detached HEAD — through [`WorkerEvent::GitBranch`].
/// `paused` stops the polling entirely while the built-in footer is not
/// displayed (an extension footer replaced it). A subprocess is used only as
/// a one-time fallback when the direct read cannot answer.
pub(crate) fn spawn_git_branch_watcher(events: WorkerEventSender, paused: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new()
        .name("pir-git-branch".to_owned())
        .spawn(move || {
            // The watcher is bound to the process cwd for its lifetime (the
            // TUI never changes it), so resolve it once.
            let dir = std::env::current_dir().unwrap_or_default();
            // Resolve the HEAD path once; every later tick is one
            // `read_to_string` of this file (no ancestor walk, no `.git`
            // stat per ancestor).
            let mut head = git_head_file(&dir);
            let mut git_fallback = current_git_branch_via_git;
            let mut fallback: Option<Option<String>> = None;
            let mut poll = |head: Option<&std::path::Path>,
                            fallback: &mut Option<Option<String>>|
             -> Option<String> {
                git_branch_poll_path(head, fallback, &mut git_fallback)
            };
            let mut last = poll(head.as_deref(), &mut fallback);
            let _ = events.send(WorkerEvent::GitBranch(last.clone()));
            loop {
                std::thread::sleep(GIT_BRANCH_POLL_INTERVAL);
                if paused.load(Ordering::SeqCst) {
                    continue;
                }
                // A cached path that disappeared means the checkout moved or
                // was removed: re-resolve once, then keep polling the new
                // path.
                if head.as_ref().is_some_and(|path| !path.exists()) {
                    head = git_head_file(&dir);
                    fallback = None;
                }
                let next = poll(head.as_deref(), &mut fallback);
                if next != last {
                    last = next.clone();
                    let _ = events.send(WorkerEvent::GitBranch(next));
                }
            }
        });
    if spawned.is_err() {
        // Non-fatal: the footer keeps the startup branch.
    }
}

/// The "Summarize branch?" options (upstream interactive-mode.ts:5593-5597).
/// Public for the display-layer tests.
pub fn branch_summary_options() -> Vec<crate::dialogs::DialogOption> {
    vec![
        crate::dialogs::DialogOption {
            value: serde_json::Value::String("No summary".to_string()),
            label: "No summary".to_string(),
            description: None,
        },
        crate::dialogs::DialogOption {
            value: serde_json::Value::String("Summarize".to_string()),
            label: "Summarize".to_string(),
            description: None,
        },
        crate::dialogs::DialogOption {
            value: serde_json::Value::String("Summarize with custom prompt".to_string()),
            label: "Summarize with custom prompt".to_string(),
            description: None,
        },
    ]
}

/// Upstream's pre-navigation step (interactive-mode.ts:5619-5623): a
/// committed tree navigation stops the active response FIRST (restoring the
/// queued messages to the editor, `restoreQueuedMessagesToEditor({ abort:
/// true })` shape) so the navigation cannot interleave with a run.
///
/// Delta: pir's `WorkerCommand::Abort` signals the cancellation without
/// awaiting the run teardown — a still-settling run surfaces
/// navigate_tree's own "Wait for the current response to finish" error.
pub(crate) fn pre_navigation_abort(app: &App, worker: &WorkerHandle) {
    let working = app
        .working_message
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();
    if working {
        worker.abort();
        *app.working_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    if queued_message_count(app) > 0 {
        // The drain rides the `Dequeued` event: the texts re-enter the
        // editor above the current draft and the pending display clears.
        worker.dequeue();
    }
}

/// Dispatch the settled INTERNAL dialog replies: the `/tree` summarize
/// flow (choice → optional custom-instructions editor →
/// `NavigateTreeWithSummary`), and the `/login` API-key paste (the key
/// lands in `~/.pi/agent/auth.json`). Returns `true` when anything settled.
pub(crate) fn drain_internal_replies(
    app: &mut App,
    worker: &WorkerHandle,
    entries: &mut Vec<ChatEntry>,
) -> bool {
    let settled: Vec<(InternalKind, String)> = std::mem::take(
        &mut *app
            .internal_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let settled_any = !settled.is_empty();
    for (kind, text) in settled {
        match kind {
            InternalKind::TreeSummary { entry_id } => match text.as_str() {
                "" => {
                    // Esc on the prompt re-opens the tree listing (upstream
                    // re-shows the selector with the same selection).
                    worker.tree_list();
                }
                "Summarize with custom prompt" => {
                    let id = app
                        .internal_next_id
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    app.internal_replies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            id,
                            InternalReply::TreeCustomInstructions {
                                entry_id: entry_id.clone(),
                            },
                        );
                    app.open_dialog(DialogOverlay::internal(
                        id,
                        crate::dialogs::DialogBody::Editor {
                            title: "Custom summarization instructions".to_string(),
                            prefill: String::new(),
                        },
                    ));
                }
                _ => {
                    pre_navigation_abort(app, worker);
                    // The navigation is the switch: arm the gate now and hold
                    // it until the worker acknowledges (it runs after the
                    // outgoing run settles).
                    let switch_epoch = app.session_switch.begin();
                    let sent = worker.navigate_tree_with_summary(
                        &entry_id,
                        text == "Summarize",
                        None,
                        switch_epoch,
                    );
                    arm_session_switch(app, sent, switch_epoch);
                }
            },
            InternalKind::TreeCustomInstructions { entry_id } => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    // Cancelled instructions LOOP BACK to the summary
                    // selector (upstream `interactive-mode.ts:5608-5611`:
                    // `continue` re-shows the "Summarize branch?" prompt).
                    let id = app
                        .internal_next_id
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    app.internal_replies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            id,
                            InternalReply::TreeSummary {
                                entry_id: entry_id.clone(),
                            },
                        );
                    app.open_dialog(DialogOverlay::internal(
                        id,
                        crate::dialogs::DialogBody::Select {
                            title: "Summarize branch?".to_string(),
                            options: branch_summary_options(),
                            default: Some(0),
                        },
                    ));
                } else {
                    pre_navigation_abort(app, worker);
                    let switch_epoch = app.session_switch.begin();
                    let sent = worker.navigate_tree_with_summary(
                        &entry_id,
                        true,
                        Some(trimmed.to_string()),
                        switch_epoch,
                    );
                    arm_session_switch(app, sent, switch_epoch);
                }
            }
            InternalKind::BugReport { hint } => {
                match text.as_str() {
                    // The consent answers ("yes, include" / "no").
                    "" => {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Bug report cancelled".to_string(),
                        });
                    }
                    answer => {
                        let include_session = answer == "yes";
                        worker.upload_bug_report(hint, include_session);
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Assembling bug report…".to_string(),
                        });
                    }
                }
            }
            InternalKind::DialogOverflow { message } => {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Error,
                    text: message,
                });
            }
            InternalKind::ApiKeyLogin { provider } => {
                let key = text.trim().to_string();
                if key.is_empty() {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text: format!("Login cancelled for {provider}"),
                    });
                } else {
                    // The write takes the bounded (up to 30 s) auth file lock;
                    // run it off the render thread and report through the loop's
                    // Status/Error notice events. A live session resolves the
                    // provider's api-key capability through its overlay and
                    // writes the session's own auth.json; the direct storage
                    // write remains the no-session fallback.
                    let events = app
                        .event_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(session) = live_session(app) {
                        spawn_session_api_key_login(events, session, provider, key);
                    } else {
                        spawn_auth_storage_write(
                            events,
                            provider.clone(),
                            provider,
                            AuthStorageWrite::Store(pir_core::ai::auth::StoredCredential::ApiKey(
                                pir_core::ai::types::ApiKeyCredential::new(Some(key)),
                            )),
                        );
                    }
                }
            }
        }
    }
    settled_any
}

/// Handle one key press. Returns `true` when the loop should exit.
///
/// Priority mirrors upstream `components/editor.ts` handleInput:
/// extension dialogs → selector overlays → autocomplete popup navigation →
/// keybinding actions → plain character insertion.
pub(crate) fn handle_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
    timing: &mut KeyTimingState,
) -> bool {
    // Function-local import (the settings enum for the double-Esc action).
    use pir_core::config::settings::DoubleEscapeAction;

    // Any key routed to the editor may mutate its text (typing, deletion,
    // history, undo, submit, completion, external editor); bump the
    // revision here, before the many early-return branches, so the next
    // notification drain republishes the `ctx.ui.getEditorText()` snapshot.
    // The bump itself is one atomic add.
    app.note_editor_change();
    // 0. Extension dialogs consume every key while open (modal, upstream
    //    extension-selector/extension-input/extension-editor).
    if app
        .dialog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
    {
        // `app.editor.external` (upstream extension-editor.ts:129 routes the
        // ctrl+g chord to the external editor before the dialog key map):
        // round-trip the DIALOG buffer through $EDITOR.
        if key.code == KeyCode::Char('g')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && app.keybindings.matches_app_id("app.editor.external", key)
        {
            let is_buffer_dialog = app
                .dialog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|overlay| overlay.accepts_text());
            if is_buffer_dialog {
                let content = {
                    let guard = app
                        .dialog
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.as_ref().and_then(|overlay| overlay.text())
                };
                if let Some(content) = content {
                    match open_external_editor(app, &content) {
                        Ok(Some(edited)) => {
                            let mut guard = app
                                .dialog
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(overlay) = guard.as_mut() {
                                overlay.set_text(&edited);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Error,
                            text: error,
                        }),
                    }
                    // The screen was left and re-entered: force a full
                    // repaint instead of diffing against the pre-editor frame.
                    app.core.invalidate_frame();
                }
                return false;
            }
        }
        handle_dialog_key(key, app);
        return false;
    }

    // 1. Selector overlays consume every key while open.
    let overlay_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.any_open()
    };
    if overlay_open {
        handle_overlay_key(key, app, entries, worker);
        return false;
    }

    // 1.5 Extension-registered shortcuts (upstream `registerShortcut`):
    // extension bindings take precedence over built-in actions. Matched keys
    // are dispatched asynchronously on the extension dispatcher thread (JS) or
    // the worker (Rust-backed builtin bindings); the UI loop never blocks on
    // a handler.
    if try_extension_shortcut(key, app, worker) {
        return false;
    }

    // 1.55 `app.session.*` navigation (upstream registers these on the
    // default editor, interactive-mode.ts:3075-3078). All four have an EMPTY
    // upstream default; they only fire when the user binds the id in
    // `keybindings.json` or settings. Checked before the editor actions so a
    // user binding is never shadowed by typing.
    if let Some(action) = session_action_key(&app.keybindings, key) {
        match action {
            SessionActionKey::New => start_new_session(app, entries, worker),
            SessionActionKey::Tree => worker.tree_list(),
            SessionActionKey::Fork => worker.user_message_list(),
            SessionActionKey::Resume => handle_resume_command(app, entries, worker),
        }
        return false;
    }

    let kb = &app.keybindings;

    // 1.6 Character-jump mode (upstream `jumpMode`, editor.ts:699-718, the
    // FIRST branch of the editor's handleInput): while awaiting the jump
    // character, the trigger chord again cancels; a printable character
    // jumps; any other (control) key cancels and falls through to normal
    // handling.
    if let Some(forward) = app.editor.jump_mode() {
        if kb.matches_id("tui.editor.jumpForward", key)
            || kb.matches_id("tui.editor.jumpBackward", key)
        {
            app.editor.cancel_jump_mode();
            return false;
        }
        if let KeyCode::Char(character) = key.code {
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                app.editor.cancel_jump_mode();
                app.editor.jump_to_char(character, forward);
                return false;
            }
        }
        app.editor.cancel_jump_mode();
    }

    // 2. Autocomplete popup navigation (upstream editor autocomplete mode).
    let popup_open = {
        let popup = app
            .autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        popup
            .as_ref()
            .is_some_and(|p| !p.suggestions.items.is_empty())
    };
    if popup_open {
        if kb.matches(TuiAction::AutocompleteClose, key) {
            *app.autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return false;
        }
        if kb.matches(TuiAction::AutocompleteUp, key) {
            if let Some(popup) = app
                .autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                popup.move_up();
            }
            return false;
        }
        if kb.matches(TuiAction::AutocompleteDown, key) {
            if let Some(popup) = app
                .autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                popup.move_down();
            }
            return false;
        }
        // PageUp/PageDown move the menu by one visible page (upstream
        // `getSelectPageIndex`), before any app action bound to the same key.
        if kb.matches_id("tui.select.pageUp", key) {
            if let Some(popup) = app
                .autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                popup.move_page_up();
            }
            return false;
        }
        if kb.matches_id("tui.select.pageDown", key) {
            if let Some(popup) = app
                .autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                popup.move_page_down();
            }
            return false;
        }
        if kb.matches(TuiAction::AutocompleteAccept, key) {
            accept_autocomplete(app);
            return false;
        }
        if kb.matches(TuiAction::Submit, key) {
            // Upstream: Enter accepts the completion; a slash-command prefix
            // then falls through to submit. Command ARGUMENT completions (for
            // example `/sessions new`) have a non-slash prefix and used to
            // swallow the first Enter even when accepting changed nothing, so
            // the command only ran on the second press (A32-F01). If the
            // completion was a no-op and the editor still holds a slash
            // command, submit it now.
            let before = app.editor.get_text();
            let accepted = accept_autocomplete(app);
            let changed = app.editor.get_text() != before;
            let is_slash = accepted
                .as_ref()
                .is_some_and(|prefix| prefix.starts_with('/') && !accepted_str_is_path(prefix));
            if !is_slash && !(popup_open && !changed && before.starts_with('/')) {
                return false;
            }
        } else if kb.matches(TuiAction::Abort, key) {
            // Esc closes the popup (AutocompleteClose default) — handled
            // above; any other abort-capable Esc reaches here only when
            // rebound.
            if run_action(app, Action::Interrupt, worker, entries) {
                return true;
            }
            return false;
        }
    }

    // 2.5 Session tabs: ctrl+tab / ctrl+shift+tab cycle the open tabs. The
    // keybinding registry has no tab-cycling slot, so the chord is matched
    // directly (ctrl+shift+tab arrives as BackTab on every platform).
    let tab_forward = key.code == KeyCode::Tab
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SHIFT);
    let tab_backward = (key.code == KeyCode::BackTab
        && key.modifiers.contains(KeyModifiers::CONTROL))
        || (key.code == KeyCode::Tab
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.modifiers.contains(KeyModifiers::SHIFT));
    if tab_forward || tab_backward {
        cycle_session_tab(app, entries, worker, tab_forward);
        return false;
    }

    // 3. Keybinding actions. The double-Esc picker flags defer their
    // whole-app work until after the keybindings borrow is dropped.
    let mut open_fork_picker = false;
    let mut open_tree_picker = false;
    let action = if kb.matches(TuiAction::Submit, key) {
        // Upstream Submit branch (`editor.ts:1353-1362`): a `\` before the
        // cursor on a plain Enter is UNCONDITIONAL — the backslash is
        // consumed and a newline inserted instead of submitting (the
        // shift+enter-conflation gate applies only to the newLine branch).
        let state = app.editor.state_snapshot();
        if backslash_before_cursor(&state) && plain_enter_key(key) {
            app.editor.backspace();
            app.editor.newline();
            update_autocomplete(app);
            None
        } else {
            Some(Action::Submit)
        }
    } else if kb.matches(TuiAction::Newline, key) {
        // Upstream newLine branch (`editor.ts:899-906`): when shift+enter is
        // bound to submit and the pressed key is enter-shaped, a `\` before
        // the cursor SUBMITS instead of inserting a newline.
        let state = app.editor.state_snapshot();
        if should_submit_on_backslash_enter(kb, key, &state) {
            app.editor.backspace();
            Some(Action::Submit)
        } else {
            app.editor.newline();
            update_autocomplete(app);
            None
        }
    } else if kb.matches_app_id("app.message.dequeue", key) {
        // `app.message.dequeue` (upstream `handleDequeue`): alt+up pops ALL
        // queued messages back into the editor (joined by blank lines, above
        // the current draft). Checked BEFORE history navigation so the shared
        // default chord stays history; with an EMPTY queue the press shows
        // "No queued messages to restore" instead of navigating history
        // (interactive-mode.ts:4507-4514).
        if queued_message_count(app) > 0 {
            worker.dequeue();
        } else {
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: dequeue_status_text(0),
            });
        }
        None
    } else if kb.matches_app_id("app.editor.external", key) {
        // `app.editor.external` (upstream `handleOpenExternalEditor`):
        // round-trip the editor buffer through $EDITOR/$VISUAL/the
        // `externalEditor` setting. Upstream edits the EXPANDED text
        // (`getExpandedText?.() ?? getText()`, interactive-mode.ts:4598) so
        // the editor never sees the paste markers.
        let content = app.editor.expanded_text();
        match open_external_editor(app, &content) {
            Ok(Some(content)) => app.editor.set_text(&content),
            Ok(None) => {}
            Err(error) => entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Error,
                text: error,
            }),
        }
        app.core.invalidate_frame();
        None
    } else if kb.matches(TuiAction::Abort, key) {
        // Esc semantics (upstream onAbort): streaming → interrupt; a running
        // `!` bash → abortBash; empty editor → double-Esc dispatches the
        // configured `doubleEscapeAction` (default "tree",
        // `settings-defaults.ts:44`; `interactive-mode.ts:3076-3095`).
        let working = app
            .working_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if working {
            Some(Action::Interrupt)
        } else if app.bash_running.load(Ordering::SeqCst) {
            worker.abort_bash();
            app.bash_running.store(false, Ordering::SeqCst);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "Aborting bash command…".to_string(),
            });
            None
        } else if app.editor.is_bash_mode() {
            // BASHMODE: Esc leaves `!` shell mode and returns the draft to
            // normal AI input (the leading mode `!` is stripped). While a
            // command runs the `bash_running` branch above keeps existing
            // shell semantics: the first Esc aborts it, the next exits mode.
            app.editor.exit_bash_mode();
            *app.autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            None
        } else if app.editor.get_text().trim().is_empty() {
            let double_escape_action = app
                .configured
                .as_ref()
                .and_then(|configured| configured.settings.double_escape_action)
                .unwrap_or(DoubleEscapeAction::Tree);
            // Upstream: `none` disables the gesture entirely; otherwise the
            // second press within 500ms fires and resets the timestamp.
            if double_escape_action != DoubleEscapeAction::None {
                let now = Instant::now();
                if double_press_exit(timing.last_escape, now) {
                    timing.last_escape = None;
                    match double_escape_action {
                        DoubleEscapeAction::Tree => open_tree_picker = true,
                        DoubleEscapeAction::Fork => open_fork_picker = true,
                        DoubleEscapeAction::None => {}
                    }
                } else {
                    timing.last_escape = Some(now);
                }
            }
            None
        } else {
            None
        }
    } else if kb.matches(TuiAction::FollowUp, key) {
        Some(Action::FollowUp)
    } else if kb.matches(TuiAction::CopyMessage, key) {
        Some(Action::CopyMessage)
    } else if kb.matches(TuiAction::Clear, key) {
        Some(Action::Clear)
    } else if kb.matches(TuiAction::Exit, key) {
        // F3: the ctrl+d rule is the pure, regression-tested [`ctrl_d_action`]
        // (upstream `custom-editor.ts:117-125` verbatim): exit on an empty
        // editor, otherwise the editor's own delete-char-forward runs.
        match ctrl_d_action(app.editor.get_text().is_empty()) {
            CtrlDAction::Exit => Some(Action::Exit),
            CtrlDAction::DeleteCharForward => {
                app.editor.delete_char_forward();
                None
            }
        }
    } else if kb.matches(TuiAction::HistoryPrevious, key) {
        app.editor.history_navigate(-1);
        update_autocomplete(app);
        None
    } else if kb.matches(TuiAction::HistoryNext, key) {
        app.editor.history_navigate(1);
        update_autocomplete(app);
        None
    } else if kb.matches(TuiAction::AutocompleteAccept, key) {
        // Tab with no popup: forced completion (upstream
        // `handleTabCompletion`, `editor.ts:2266-2277`) — a slash command
        // being typed on the first line completes the command list,
        // everything else forces file completion.
        handle_tab_completion(app);
        None
    } else if kb.matches(TuiAction::ThinkingCycle, key) {
        Some(Action::ThinkingCycle)
    } else if kb.matches(TuiAction::ModelSelector, key) {
        Some(Action::ModelSelector)
    } else if kb.matches(TuiAction::ThinkingSelector, key) {
        Some(Action::ThinkingSelector)
    } else if kb.matches_app_id("app.model.cycleForward", key) {
        // Upstream `app.model.cycleForward` (default ctrl+p): switch to the
        // next model instead of opening the selector. Checked AFTER the
        // thinking-selector arm so pir's `ctrl+shift+p` extension keeps
        // winning over the non-Windows `app.model.cycleBackward` default.
        Some(Action::ModelCycle { forward: true })
    } else if kb.matches_app_id("app.model.cycleBackward", key) {
        Some(Action::ModelCycle { forward: false })
    } else if kb.matches(TuiAction::ToolExpand, key) {
        Some(Action::ToolExpand)
    } else if kb.matches(TuiAction::ToolOutput, key) {
        Some(Action::ToolOutput)
    } else if kb.matches(TuiAction::AgentViewCycle, key) {
        Some(Action::AgentViewCycle)
    } else if kb.matches_app_id("app.clipboard.pasteImage", key)
        || kb.matches(TuiAction::Paste, key)
    {
        // File list → image → text runs on a side thread; the reply re-enters
        // the loop as `WorkerEvent::ClipboardPaste`, which inserts the result
        // and refreshes the autocomplete popup there.
        paste_from_clipboard(app, entries);
        None
    } else if kb.matches_id("tui.editor.yank", key) {
        // Kill ring / undo (upstream `editor.ts:751-755, 851-858`), resolved
        // through the registered `tui.editor.*` ids (`kb.matches_id`) so
        // settings overrides apply: Ctrl+Y yanks the newest kill, Alt+Y
        // rotates the ring and re-yanks (only right after a yank).
        app.editor.yank();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.yankPop", key) {
        app.editor.yank_pop();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.undo", key) {
        app.editor.undo();
        None
    } else if kb.matches_id("tui.editor.cursorUp", key) {
        // P0 id-routing (upstream `tui.editor.cursorUp`): user overrides
        // apply like the already-routed yank/undo ids. History-aware Up
        // (upstream `editor.ts:926-937`): on the FIRST VISUAL line of the
        // wrap layout, browse history when the editor is empty, we are
        // already browsing, or the cursor is at column 0; still on the
        // first visual line → jump to the line start; otherwise move the
        // cursor up one visual line.
        let state = app.editor.state_snapshot();
        let on_first = app.editor.is_on_first_visual_line();
        if on_first
            && (app.editor.get_text().is_empty()
                || app.editor.is_browsing_history()
                || state.cursor_col == 0)
        {
            app.editor.history_navigate(-1);
        } else if on_first {
            app.editor.move_cursor_home();
        } else {
            app.editor.move_cursor_up();
        }
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.cursorDown", key) {
        // History-aware Down (upstream `editor.ts:940-949`): browsing on the
        // LAST VISUAL line → newer entry (past the newest → draft restore);
        // on the last visual line otherwise → jump to the line end;
        // otherwise move the cursor down one visual line.
        let on_last = app.editor.is_on_last_visual_line();
        if app.editor.is_browsing_history() && on_last {
            app.editor.history_navigate(1);
        } else if on_last {
            app.editor.move_cursor_end();
        } else {
            app.editor.move_cursor_down();
        }
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.cursorWordLeft", key) {
        // `tui.editor.cursorWordLeft` defaults: alt+left, ctrl+left, alt+b.
        app.editor.move_word_left();
        None
    } else if kb.matches_id("tui.editor.cursorWordRight", key) {
        // `tui.editor.cursorWordRight` defaults: alt+right, ctrl+right, alt+f.
        app.editor.move_word_right();
        None
    } else if kb.matches_id("tui.editor.cursorLeft", key) {
        app.editor.move_cursor_left();
        None
    } else if kb.matches_id("tui.editor.cursorRight", key) {
        app.editor.move_cursor_right();
        None
    } else if kb.matches_id("tui.editor.cursorLineStart", key) {
        // `home` + `ctrl+a` defaults (upstream cursorLineStart).
        app.editor.move_cursor_home();
        None
    } else if kb.matches_id("tui.editor.cursorLineEnd", key) {
        // `end` + `ctrl+e` defaults (upstream cursorLineEnd).
        app.editor.move_cursor_end();
        None
    } else if delete_char_backward_key(kb, key) {
        app.editor.backspace();
        update_autocomplete(app);
        None
    } else if delete_char_forward_key(kb, key) {
        // `delete` + `ctrl+d` defaults; the ctrl+d chord reaches here only
        // with editor text (the Exit arm consumed the empty-editor case).
        app.editor.delete_char_forward();
        None
    } else if kb.matches_id("tui.editor.deleteWordBackward", key) {
        // `ctrl+w` + `alt+backspace` defaults.
        app.editor.delete_word_backward();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.deleteWordForward", key) {
        // `alt+d` + `alt+delete` defaults.
        app.editor.delete_word_forward();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.deleteToLineStart", key) {
        // `ctrl+u` default.
        app.editor.delete_to_line_start();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.deleteToLineEnd", key) {
        // `ctrl+k` default.
        app.editor.delete_to_line_end();
        update_autocomplete(app);
        None
    } else if kb.matches_id("tui.editor.pageUp", key) {
        // Page scroll moves the cursor by a page of lines (upstream
        // `pageScroll(-1)`, `editor.ts:961-963, 1957-1971`).
        app.editor.page_up(app.core.terminal().rows());
        None
    } else if kb.matches_id("tui.editor.pageDown", key) {
        app.editor.page_down(app.core.terminal().rows());
        None
    } else if kb.matches_app_id("app.thinking.toggle", key) {
        // `app.thinking.toggle` (default ctrl+t, upstream
        // `toggleThinkingBlockVisibility`) on the default editor. In
        // fullscreen the alt-screen route owns the chord first
        // (`altscreen_search.rs`), which keeps the same behavior.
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
        None
    } else if kb.matches_id("tui.editor.jumpForward", key) {
        // Character jump mode (upstream `editor.ts:971-978`): the next
        // printable key jumps forward; the pair is handled by the mode
        // interception at the top of this function.
        app.editor.set_jump_mode(true);
        None
    } else if kb.matches_id("tui.editor.jumpBackward", key) {
        app.editor.set_jump_mode(false);
        None
    } else if let KeyCode::Char(c) = key.code {
        if is_text_input_key(key) {
            // Character typing with fish-style undo coalescing (upstream
            // `insertCharacter`, `editor.ts:1201-1214`). The gate rejects
            // CONTROL and ALT combos: alt+b/alt+f and the other char combos
            // fall through as no-ops.
            app.editor.insert_char(c);
            if app.editor.is_bash_mode() {
                // `!` just switched the composer to bash mode: the slash
                // command menu must not appear over the shell prompt.
                *app.autocomplete
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            } else {
                update_autocomplete(app);
            }
        }
        None
    } else {
        None
    };

    // Ctrl+C (upstream `handleCtrlC`): while a run is streaming it aborts
    // (same effect as Esc); when idle the first press clears the editor and
    // arms, and a second press within 500ms exits regardless of content.
    if kb.matches(TuiAction::Clear, key) {
        if worker.is_streaming() {
            // Same queue restoration as Esc: a queued steering/follow-up text
            // the user typed must not vanish with the run it was aimed at. A
            // Ctrl+C is the key users reach for first, so leaving it as a
            // bare abort lost queued text that Esc preserved.
            abort_restoring_queue(app, worker);
            // Same visible state as the Esc abort path: the live status row
            // must not survive the aborted run and linger into the next turn.
            *app.working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return false;
        }
        let now = Instant::now();
        if double_press_exit(timing.last_ctrl_c, now) {
            return true;
        }
        timing.last_ctrl_c = Some(now);
        app.editor.clear();
    }

    // Double-Esc with an empty editor (upstream `doubleEscapeAction`,
    // `interactive-mode.ts:3080-3095`): "tree" (the default,
    // `settings-defaults.ts:44`) opens the session-tree overlay; "fork"
    // opens the user-message picker — the SAME path as `/fork`
    // (`showUserMessageSelector`), not the resume session-file picker.
    // Deferred here so the whole-app borrow starts after the keybindings
    // borrow ends.
    if open_fork_picker {
        worker.user_message_list();
    }
    if open_tree_picker {
        // Same path as `/tree` (slash handler): the worker lists the tree
        // and its reply opens the tree selector overlay
        // (`WorkerEvent::TreeEntries`).
        worker.tree_list();
    }

    match action {
        Some(action) => run_action(app, action, worker, entries),
        None => false,
    }
}
