use super::*;

use crate::keybindings::SelectKey;

/// The scope chain a focused selector overlay resolves against (the `Overlay`
/// scope holding the generic `tui.select.*` ids, above the global actions).
fn overlay_scope_chain() -> &'static [pir_keymap::KeyScope] {
    crate::keybindings::KeyContext::editor()
        .with_overlay(true)
        .scope_chain()
}

/// The `/sessions` picker: its own scope first (the `app.session.*` selector
/// ids), then the generic list ids.
fn session_picker_scope_chain() -> &'static [pir_keymap::KeyScope] {
    pir_keymap::KeyScope::SessionPicker.chain()
}

/// The `/settings` menu: its own scope first, then the generic list ids.
fn settings_scope_chain() -> &'static [pir_keymap::KeyScope] {
    pir_keymap::KeyScope::Settings.chain()
}

/// The tool-output pager: its own scope first, then the generic list ids.
fn tool_pager_scope_chain() -> &'static [pir_keymap::KeyScope] {
    pir_keymap::KeyScope::Pager.chain()
}

/// The status row text for the whole-session `/fork`+`/clone` pair and the
/// picker fork — upstream verbatim (`interactive-mode.ts:1996/:5519`
/// "Forked to new session", `:5549` "Cloned to new session"; PIR-TUI-019
/// final parity fix: pir used to print "Forked/Cloned session: <path>",
/// which no upstream fork/clone path does).
///
/// `#[doc(hidden)] pub`: pinned verbatim by
/// `tests/suites/tui_surface_units.rs`.
#[doc(hidden)]
pub fn fork_status_text(label: &str) -> String {
    format!("{label} to new session")
}

/// The [`apply_fork_selected_text`] seed split out of `App` so the contract
/// is testable without a live terminal (`App::new` owns one): `Some(text)`
/// replaces the composer (`Editor::set_text`) and bumps the extension-visible
/// revision (the same bump [`App::note_editor_change`] does); `None` returns
/// `false` and leaves both untouched.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/tui_surface_units.rs`.
#[doc(hidden)]
pub fn seed_fork_composer(editor: &Editor, editor_rev: &AtomicU64, text: Option<&str>) -> bool {
    let Some(text) = text else {
        return false;
    };
    editor.set_text(text);
    editor_rev.fetch_add(1, Ordering::SeqCst);
    true
}

/// `/fork` picker interaction (upstream `UserMessageSelectorComponent`
/// handleInput): navigate, filter, Enter forks from the selected entry,
/// Esc cancels and keeps the current position.
pub(crate) fn handle_fork_key(
    action: ForkKey,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    match action {
        ForkKey::Ignore => {}
        ForkKey::Up | ForkKey::Down | ForkKey::PageUp | ForkKey::PageDown => {
            let overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &overlay.fork {
                match action {
                    ForkKey::Up => selector.move_up(),
                    ForkKey::Down => selector.move_down(),
                    ForkKey::PageUp => selector.page_up(),
                    _ => selector.page_down(),
                }
            }
        }
        ForkKey::Enter => {
            let selected = {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                overlay
                    .fork
                    .as_ref()
                    .and_then(|selector| selector.selected())
            };
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fork = None;
            *app.selector_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
            if let Some(entry_id) = selected {
                // Upstream `runtimeHost.fork(entryId)`: a NEW session
                // branched from the selected user message. The fork rewrites
                // the transcript: clear the outgoing entries + viewport (F6)
                // and let the worker replay the branched history.
                app.program_status_session_reset();
                reset_session_transcript(app, entries);
                let switch_epoch = app.session_switch.begin();
                let sent = worker.fork_from_entry(entry_id, switch_epoch);
                arm_session_switch(app, sent, switch_epoch);
            }
        }
        ForkKey::Esc => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fork = None;
            *app.selector_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        }
        ForkKey::Backspace | ForkKey::Char(_) => {
            let query = {
                let mut query = app
                    .selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                match action {
                    ForkKey::Backspace => {
                        query.pop();
                    }
                    ForkKey::Char(c) => query.push(c),
                    _ => {}
                }
                *app.selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = query.clone();
                query
            };
            let overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &overlay.fork {
                selector.set_query(&query);
            }
        }
    }
}

/// `/sessions` selector keys: navigate, Enter switches (or starts a new
/// session), Esc closes, printable characters filter, and the
/// `app.session.*` ids drive the display toggles plus the rename/delete flow.
///
/// The management keys follow the upstream session selector
/// (`session-selector.ts:540-646`): `ctrl+d` arms delete confirmation,
/// `ctrl+r` opens the inline rename editor, and `ctrl+backspace` is the
/// non-invasive delete alias only while the query is empty (otherwise it is
/// ordinary filter deletion). Delete confirmation and rename capture every key
/// until Enter/Esc.
pub(crate) fn handle_sessions_overlay_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    // Tab-model mutations are applied after the overlay guard is released.
    enum TabEffect {
        None,
        Renamed {
            path: std::path::PathBuf,
            name: String,
        },
        Removed {
            path: std::path::PathBuf,
        },
    }
    let key_action = sessions_key_action(&app.keybindings, key);
    // The generic list ids own navigation/confirm/cancel in the picker
    // (upstream `SelectList.handleInput`), so a `tui.select.*` override moves
    // the session-picker keys as well.
    let select = app
        .keybindings
        .select_action(session_picker_scope_chain(), key);
    let mut tab_effect = TabEffect::None;
    let (target, close) = {
        let mut overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(selector) = overlay.sessions.as_mut() else {
            return;
        };
        // Delete confirmation intercepts every key (upstream
        // `session-selector.ts:543-557`).
        if let Some(path) = selector.confirm_delete.clone() {
            match select {
                Some(SelectKey::Confirm) => {
                    match selector.apply_delete(&path) {
                        Ok(method) => {
                            selector.confirm_delete = None;
                            selector.status = Some((method.status_message().to_string(), false));
                            tab_effect = TabEffect::Removed { path };
                        }
                        Err(error) => {
                            // Upstream: confirmation clears and the header
                            // carries `Failed to delete: {error}`.
                            selector.confirm_delete = None;
                            selector.status = Some((format!("Failed to delete: {error}"), true));
                        }
                    }
                }
                Some(SelectKey::Cancel) => selector.confirm_delete = None,
                _ => {}
            }
            (None, false)
        } else if selector.rename.is_some() {
            // Rename input intercepts every key (upstream `mode == "rename"`),
            // routed through the shared dialog/Editor keymap (PIR-BIN-168).
            if let Some(dialog_key) =
                crate::dialogs::dialog_key_from_event(&app.keybindings, key, false)
            {
                use crate::session_pick::RenameKeyOutcome;
                let outcome = selector
                    .rename
                    .as_mut()
                    .map(|rename| rename.apply_rename_key(dialog_key));
                match outcome {
                    Some(RenameKeyOutcome::Submit(value)) => {
                        if !value.trim().is_empty() {
                            // Submit came from the same `rename` state borrowed
                            // above, so this take is present; keep it infallible.
                            if let Some(state) = selector.rename.take() {
                                match selector.apply_rename(state.path(), &value) {
                                    Ok(()) => {
                                        selector.status =
                                            Some(("Session renamed".to_string(), false));
                                        tab_effect = TabEffect::Renamed {
                                            path: state.path().clone(),
                                            name: value.trim().to_string(),
                                        };
                                    }
                                    Err(error) => {
                                        selector.status =
                                            Some((format!("Rename failed: {error}"), true));
                                    }
                                }
                            }
                        }
                        // Blank submit: upstream stays in rename mode.
                    }
                    Some(RenameKeyOutcome::Cancel) => selector.rename = None,
                    _ => {}
                }
            }
            (None, false)
        } else if let Some(action) = key_action {
            if matches!(
                action,
                SessionsKeyAction::ToggleSort
                    | SessionsKeyAction::ToggleNamedFilter
                    | SessionsKeyAction::TogglePath
            ) {
                selector.toggle_view(action);
            } else {
                let target = selector.selected_manage_target();
                match session_manage_decision(
                    action,
                    target.as_ref(),
                    app.active_path.as_deref(),
                    selector.query.is_empty(),
                ) {
                    SessionManageDecision::Rename(path) => selector.begin_rename(path),
                    SessionManageDecision::Delete(path) => {
                        selector.status = None;
                        selector.confirm_delete = Some(path);
                    }
                    SessionManageDecision::ClearQuery => {
                        let mut query = selector.query.clone();
                        query.pop();
                        selector.set_query(&query);
                    }
                    SessionManageDecision::Unavailable(message) => {
                        selector.status = Some((message.to_string(), true));
                    }
                    SessionManageDecision::None => {}
                }
            }
            (None, false)
        } else {
            match select {
                Some(SelectKey::Up) => {
                    selector.move_up();
                    (None, false)
                }
                Some(SelectKey::Down) => {
                    selector.move_down();
                    (None, false)
                }
                Some(SelectKey::PageUp) => {
                    selector.page_up();
                    (None, false)
                }
                Some(SelectKey::PageDown) => {
                    selector.page_down();
                    (None, false)
                }
                Some(SelectKey::Confirm) => (selector.selected_target().cloned(), true),
                Some(SelectKey::Cancel) => (None, true),
                None => match key.code {
                    KeyCode::Backspace => {
                        let mut query = selector.query.clone();
                        query.pop();
                        selector.set_query(&query);
                        (None, false)
                    }
                    KeyCode::Char(c) if is_text_input_key(key) => {
                        let mut query = selector.query.clone();
                        query.push(c);
                        selector.set_query(&query);
                        (None, false)
                    }
                    _ => (None, false),
                },
            }
        }
    };
    // Apply tab-model effects of the management action (the picker rows are
    // already updated inside the guard).
    let tab_changed = !matches!(tab_effect, TabEffect::None);
    match tab_effect {
        TabEffect::Renamed { path, name } => {
            let mut renamed = false;
            for tab in app.tabs.iter_mut() {
                if std::path::Path::new(&tab.path) == path.as_path() {
                    tab.title = name.clone();
                    renamed = true;
                }
            }
            if renamed {
                app.refresh_footer_caches();
            }
        }
        TabEffect::Removed { path } => {
            let before = app.tabs.len();
            app.tabs
                .retain(|tab| std::path::Path::new(&tab.path) != path.as_path());
            // The decision refuses the ACTIVE session, so the active tab is
            // never removed here.
            if app.tabs.len() != before {
                app.refresh_footer_caches();
            }
        }
        TabEffect::None => {}
    }
    if tab_changed {
        // Recompute `[i/n] title` labels now that the tab list changed.
        if let Some(selector) = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .as_mut()
        {
            selector.rebuild_tab_labels(&app.tabs);
        }
    }
    if !close {
        return;
    }
    app.overlay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sessions = None;
    match target {
        Some(SessionPickTarget::New) => start_new_session_tab(app, entries, worker),
        Some(SessionPickTarget::Tab(path)) | Some(SessionPickTarget::Session(path)) => {
            if app.active_path.as_deref() == Some(path.as_str()) {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: format!("Already on session: {path}"),
                });
            } else {
                switch_to_session_path(app, entries, worker, &path);
            }
        }
        None => {}
    }
}

/// The `alt+o` pager's keys: scroll, page, jump, close.
///
/// The pager is a windowed list, so its keys are the registered ids: the
/// generic selection family (`tui.select.up`/`down`/`pageUp`/`pageDown`/
/// `cancel`) plus the viewport family (`tui.altScreen.top`/`bottom`). Raw
/// escape sequences are still what the component consumes, because the
/// overlay slot hands it raw terminal chunks — the ids only decide WHICH
/// escape sequence a key press produces, so a settings override moves the
/// pager keys like every other list.
/// The pager's raw component input for one key press, resolved from the
/// registered ids: the generic selection family (`tui.select.up`/`down`/
/// `pageUp`/`pageDown`/`cancel`) and the viewport family
/// (`tui.altScreen.top`/`bottom`). `None` = the key is not a pager key.
///
/// This is the real routing [`handle_tool_output_key`] uses (the wiring tests
/// call it directly), so a `tui.select.*` / `tui.altScreen.*` override moves
/// the pager keys.
pub fn tool_pager_key_data(kb: &crate::keybindings::Keybindings, key: &KeyEvent) -> Option<String> {
    if let Some(action) = kb.select_action(tool_pager_scope_chain(), key) {
        return match action {
            SelectKey::Up => Some("\u{1b}[A".to_owned()),
            SelectKey::Down => Some("\u{1b}[B".to_owned()),
            SelectKey::PageUp => Some("\u{1b}[5~".to_owned()),
            SelectKey::PageDown => Some("\u{1b}[6~".to_owned()),
            // Nothing to confirm in a read-only pager.
            SelectKey::Confirm => None,
            SelectKey::Cancel => Some("\u{1b}".to_owned()),
        };
    }
    if kb.matches_id("tui.altScreen.top", key) {
        return Some("\u{1b}[H".to_owned());
    }
    if kb.matches_id("tui.altScreen.bottom", key) {
        return Some("\u{1b}[F".to_owned());
    }
    // Vim aliases kept next to the ids (they duplicate no registered binding,
    // so no override can disagree with them).
    Some(match key.code {
        KeyCode::Char('j') if is_text_input_key(key) => "j".to_owned(),
        KeyCode::Char('k') if is_text_input_key(key) => "k".to_owned(),
        KeyCode::Char('g') if is_text_input_key(key) => "g".to_owned(),
        KeyCode::Char('G') => "\u{1b}[F".to_owned(),
        KeyCode::Char('q') if is_text_input_key(key) => "q".to_owned(),
        // Plain Home/End stay available next to the registered
        // `tui.altScreen.top`/`bottom` (ctrl+home / ctrl+end).
        KeyCode::Home if is_text_input_key(key) => "\u{1b}[H".to_owned(),
        KeyCode::End if is_text_input_key(key) => "\u{1b}[F".to_owned(),
        _ => return None,
    })
}

pub(crate) fn handle_tool_output_key(key: &KeyEvent, app: &mut App) {
    let Some(data) = tool_pager_key_data(&app.keybindings, key) else {
        return;
    };
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(pager) = &overlay.tool_output else {
            return;
        };
        pager.handle_key(&data)
    };
    if matches!(outcome, crate::tool_output::ToolOutputOutcome::Close) {
        app.overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tool_output = None;
        // The editor slot switches back; the transcript behind it must
        // repaint from scratch (its rows were the pager's).
        app.core.invalidate_frame();
    }
}

/// Open the `alt+o` pager over the newest finished tool call.
///
/// With no tool output to show, say so instead of doing nothing: a chord that
/// silently no-ops reads as an unbound key. The check runs over the transcript
/// entries the event loop owns (the pager reads the same block the user saw).
pub(crate) fn open_tool_output(app: &mut App, entries: &[ChatEntry]) {
    let width = app.core.columns();
    match crate::tool_output::latest_tool_output(entries) {
        Some(source) => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tool_output = Some(crate::tool_output::ToolOutputOverlay::new(source, width));
            app.core.invalidate_frame();
        }
        None => {
            // No finished block with output: route the press to the same
            // expander Ctrl+O drives, so the key is never a dead end.
            app.tools_expanded.fetch_xor(true, Ordering::SeqCst);
            app.core.invalidate_frame();
        }
    }
}

/// `/trust` selector keys (upstream `TrustSelectorComponent.handleInput`):
/// navigate, Enter saves the decision into trust.json, Esc cancels.
pub(crate) fn handle_trust_key(key: &KeyEvent, app: &mut App, entries: &mut Vec<ChatEntry>) {
    // The generic list ids own the keys (defaults up/down/enter/escape), so a
    // settings override moves the trust prompt like every other list.
    let select = app.keybindings.select_action(overlay_scope_chain(), key);
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(selector) = &overlay.trust else {
            return;
        };
        match select {
            Some(SelectKey::Up) => selector.handle_key(TrustKey::Up),
            Some(SelectKey::Down) => selector.handle_key(TrustKey::Down),
            Some(SelectKey::Confirm) => selector.handle_key(TrustKey::Enter),
            Some(SelectKey::Cancel) => selector.handle_key(TrustKey::Esc),
            _ => TrustOutcome::None,
        }
    };
    match outcome {
        TrustOutcome::None => {}
        TrustOutcome::Cancel => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .trust = None;
        }
        TrustOutcome::Save(index) => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .trust = None;
            // Recompute the option list (a pure function of the cwd) so the
            // store updates carry the upstream `updates` payloads.
            let cwd = std::env::current_dir().unwrap_or_default();
            let options = pir_core::config::trust::get_project_trust_options(&cwd);
            let Some(option) = options.get(index) else {
                return;
            };
            let store = pir_core::config::trust::ProjectTrustStore::new(&super::global_agent_dir());
            match pir_core::config::trust::save_project_trust_option(&store, option) {
                Ok(()) => entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: format!(
                        "Saved trust decision: {}. Restart pir for this to take effect.",
                        if option.trusted {
                            "trusted"
                        } else {
                            "untrusted"
                        }
                    ),
                }),
                Err(error) => entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Error,
                    text: format!("Failed to save trust decision: {error}"),
                }),
            }
        }
    }
}

/// `/import` confirmation keys (upstream `showExtensionConfirm` → Yes/No
/// selector in `handleImportCommand`).
pub(crate) fn handle_import_confirm_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    // `tui.select.confirm` / `tui.select.cancel` own Enter/Esc (settings
    // overridable); the y/n and arrow toggles stay this prompt's own keys.
    let select = app.keybindings.select_action(overlay_scope_chain(), key);
    let confirm_key = match select {
        Some(SelectKey::Confirm) => Some(ConfirmKey::Enter),
        Some(SelectKey::Cancel) => Some(ConfirmKey::Esc),
        _ => match key.code {
            KeyCode::Left => Some(ConfirmKey::Left),
            KeyCode::Right => Some(ConfirmKey::Right),
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(ConfirmKey::Yes),
            KeyCode::Char('n') | KeyCode::Char('N') => Some(ConfirmKey::No),
            _ => None,
        },
    };
    let Some(confirm_key) = confirm_key else {
        return;
    };
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((dialog, _pending)) = &overlay.confirm else {
            return;
        };
        dialog.handle_key(confirm_key)
    };
    let Some(answered) = outcome else {
        return;
    };
    let pending = {
        let mut overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.confirm.take().map(|(_dialog, pending)| pending)
    };
    match answered {
        ConfirmOutcome::Cancelled => entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Import cancelled".to_string(),
        }),
        ConfirmOutcome::Answered(false) => entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Import cancelled".to_string(),
        }),
        ConfirmOutcome::Answered(true) => {
            if let Some(PendingConfirm::ImportSession { path }) = pending {
                // The import replaces the session: forget the outgoing
                // session's OSC 7501 run state + name (same as /new, /fork,
                // /clone and /resume do at their rebind), clear the outgoing
                // transcript at the rebind; the worker replays the imported
                // history right after (upstream `chatContainer.clear()` +
                // `renderInitialMessages`).
                app.program_status_session_reset();
                reset_session_transcript(app, entries);
                // Upstream `importFromJsonl` copies the file into the session
                // dir FIRST and only then checks the cwd of the COPY; a missing
                // cwd there offers the same continue/fork/cancel prompt, and a
                // refusal drops the copy so nothing stray is left behind.
                let cwd = super::current_cwd_text();
                let import_path = match resolve_missing_session_cwd(
                    app,
                    entries,
                    &path,
                    &app.session_dir.clone(),
                    &cwd,
                ) {
                    CwdRecovery::Attach {
                        path: recovered, ..
                    } => recovered,
                    CwdRecovery::Cancelled => {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Import cancelled".to_string(),
                        });
                        return;
                    }
                };
                let switch_epoch = app.session_switch.begin();
                let sent = worker.import_session(import_path, switch_epoch);
                arm_session_switch(app, sent, switch_epoch);
            }
        }
    }
}

/// `/login` + `/logout` provider selector keys (upstream
/// `OAuthSelectorComponent`).
pub(crate) fn handle_auth_key(key: &KeyEvent, app: &mut App, entries: &mut Vec<ChatEntry>) {
    // Generic list ids (up/down/confirm/cancel), settings overridable.
    let select = app.keybindings.select_action(overlay_scope_chain(), key);
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(selector) = &overlay.auth else {
            return;
        };
        match select {
            Some(SelectKey::Up) => selector.handle_key(AuthKey::Up),
            Some(SelectKey::Down) => selector.handle_key(AuthKey::Down),
            Some(SelectKey::Confirm) => selector.handle_key(AuthKey::Enter),
            Some(SelectKey::Cancel) => selector.handle_key(AuthKey::Esc),
            _ => AuthOutcome::None,
        }
    };
    match outcome {
        AuthOutcome::None => {}
        AuthOutcome::Cancel => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auth = None;
        }
        AuthOutcome::Select(index) => {
            let (mode, provider) = {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(selector) = &overlay.auth else {
                    return;
                };
                let provider = selector.providers().get(index).cloned();
                (selector.mode(), provider)
            };
            let Some(provider) = provider else {
                return;
            };
            match mode {
                AuthMode::Login => start_provider_login(app, entries, provider),
                AuthMode::Logout => start_tui_logout(app, entries, provider),
            }
        }
    }
}

/// The worker's live session, when the UI has already received it. Callers
/// that need session-scoped provider auth (`/login`, model refresh, Radius
/// token) upgrade this weak handle; `None` keeps the static/native path.
pub(crate) fn live_session(app: &App) -> Option<Arc<pir_core::agent_session::AgentSession>> {
    app.session.as_ref().and_then(std::sync::Weak::upgrade)
}

/// Resolve an OAuth flow for a TUI login/list row: the live session's provider
/// overlay when one exists (SNAP10 P2-S8-2), otherwise the process-static
/// provider table exactly as before. Public as a display-layer/test seam so
/// the session-overlay selection can be asserted without a terminal.
#[doc(hidden)]
pub fn tui_oauth_flow_for(
    session: Option<&pir_core::agent_session::AgentSession>,
    provider_id: &str,
) -> Option<pir_core::ai::auth::OAuthFlowBox> {
    match session {
        Some(session) => session.oauth_flow_for_provider(provider_id),
        None => pir_core::ai::auth::oauth_flow_for(provider_id, None),
    }
}

/// The `/login` provider rows (upstream `getLoginProviderOptions`,
/// interactive-mode.ts:5788-5821): one OAuth row AND one API-key row per
/// OAuth-capable provider, sorted by display name, each carrying the
/// stored-credential status (upstream oauth-selector.ts:36-53 markers) and
/// the registry `isSubscription` flag (model-runtime.ts:540-542). The Radius
/// row carries the RADIUS_LOGIN_INTRO description
/// (interactive-mode.ts:6269).
///
/// The storage and OAuth metadata come from the live session when available
/// (its agent dir and provider overlay), so a child's registration cannot
/// change a parent row; without a session both fall back to the process
/// static storage/providers.
pub(crate) fn login_provider_options(app: &App) -> Vec<AuthProviderOption> {
    let session = live_session(app);
    let storage = match session.as_deref() {
        Some(session) => session.auth_storage(),
        None => pir_core::ai::auth::FileAuthStorage::default_storage(),
    };
    let mut providers: Vec<AuthProviderOption> = Vec::new();
    for provider in pir_core::ai::auth::OAUTH_PROVIDERS {
        let id = (*provider).to_string();
        let (status, status_kind) = match pir_core::ai::auth::stored_status(&storage, provider) {
            Ok(pir_core::ai::auth::StoredAuthStatus::OAuth { .. }) => (
                "stored credential".to_string(),
                Some(crate::command_dialogs::AuthProviderKind::OAuth),
            ),
            Ok(pir_core::ai::auth::StoredAuthStatus::ApiKey) => (
                "stored credential".to_string(),
                Some(crate::command_dialogs::AuthProviderKind::ApiKey),
            ),
            _ => (String::new(), None),
        };
        let subscription = tui_oauth_flow_for(session.as_deref(), provider)
            .is_some_and(|flow| flow.is_subscription());
        let description =
            (*provider == "radius").then(|| crate::command_dialogs::RADIUS_LOGIN_INTRO.to_string());
        providers.push(AuthProviderOption {
            id: id.clone(),
            label: id.clone(),
            status: status.clone(),
            status_kind,
            kind: crate::command_dialogs::AuthProviderKind::OAuth,
            subscription,
            description: description.clone(),
        });
        providers.push(AuthProviderOption {
            id,
            label: (*provider).to_string(),
            status,
            status_kind,
            kind: crate::command_dialogs::AuthProviderKind::ApiKey,
            subscription,
            description,
        });
    }
    providers.sort_by(|a, b| a.label.cmp(&b.label));
    // The dedicated Radius entry renders LAST (upstream keeps the Radius
    // row last in the auth-type menu; in the provider list upstream sorts by
    // name — pir pins Radius last to keep the intro row discoverable).
    providers.sort_by_key(|provider| provider.id != "radius");
    providers
}

/// The `/login` auth-type selector keys (upstream `showLoginAuthTypeSelector`,
/// interactive-mode.ts:5921-5938): Enter opens the provider list filtered to
/// the chosen auth type (Radius starts its flow directly); Esc closes.
pub(crate) fn handle_auth_type_key(key: &KeyEvent, app: &mut App, entries: &mut Vec<ChatEntry>) {
    // Generic list ids (up/down/confirm/cancel), settings overridable.
    let select = app.keybindings.select_action(overlay_scope_chain(), key);
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(selector) = &overlay.auth_type else {
            return;
        };
        match select {
            Some(SelectKey::Up) => selector.handle_key(AuthKey::Up),
            Some(SelectKey::Down) => selector.handle_key(AuthKey::Down),
            Some(SelectKey::Confirm) => selector.handle_key(AuthKey::Enter),
            Some(SelectKey::Cancel) => selector.handle_key(AuthKey::Esc),
            _ => AuthOutcome::None,
        }
    };
    match outcome {
        AuthOutcome::None => {}
        AuthOutcome::Cancel => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auth_type = None;
        }
        AuthOutcome::Select(_) => {
            use crate::command_dialogs::{AuthTypeChoice, AuthTypeSelector};
            let choice = {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                overlay
                    .auth_type
                    .as_ref()
                    .and_then(AuthTypeSelector::selected)
            };
            let Some(choice) = choice else {
                return;
            };
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auth_type = None;
            match choice {
                AuthTypeChoice::Radius => {
                    let provider = AuthProviderOption {
                        id: "radius".to_string(),
                        label: "radius".to_string(),
                        status: String::new(),
                        status_kind: None,
                        kind: crate::command_dialogs::AuthProviderKind::OAuth,
                        subscription: true,
                        description: Some(crate::command_dialogs::RADIUS_LOGIN_INTRO.to_string()),
                    };
                    start_provider_login(app, entries, provider);
                }
                auth_type => {
                    // The provider list filtered to the chosen auth type
                    // (upstream `showLoginProviderSelector(authType)`).
                    let kind = match auth_type {
                        AuthTypeChoice::OAuth => crate::command_dialogs::AuthProviderKind::OAuth,
                        AuthTypeChoice::ApiKey => crate::command_dialogs::AuthProviderKind::ApiKey,
                        // Radius started its flow above.
                        AuthTypeChoice::Radius => return,
                    };
                    let providers: Vec<AuthProviderOption> = login_provider_options(app)
                        .into_iter()
                        .filter(|provider| provider.kind == kind)
                        .collect();
                    app.overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .auth = Some(AuthSelector::login(providers));
                }
            }
        }
    }
}

/// Start the login for `provider` (upstream `startProviderLogin`,
/// interactive-mode.ts:5875-5883): OAuth rows run the browser/device flow;
/// API-key rows open the paste dialog (upstream `showApiKeyLoginDialog`) —
/// an INTERNAL input dialog whose reply stores the key.
pub(crate) fn start_provider_login(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    provider: AuthProviderOption,
) {
    if provider.kind == crate::command_dialogs::AuthProviderKind::OAuth {
        start_tui_login(app, entries, provider);
        return;
    }
    let provider_label = provider.id.clone();
    let id = app
        .internal_next_id
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    app.internal_replies
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            id,
            InternalReply::ApiKeyLogin {
                provider: provider_label.clone(),
            },
        );
    app.open_dialog(DialogOverlay::internal(
        id,
        crate::dialogs::DialogBody::Input {
            title: format!("Paste the API key for {provider_label}:"),
            placeholder: String::new(),
            default_value: String::new(),
        },
    ));
}

/// The `/tree` label editor keys (upstream `LabelInput`): Enter saves
/// (empty clears), Esc cancels; the tree refreshes locally.
pub(crate) fn handle_tree_label_key(key: &KeyEvent, app: &mut App, worker: &WorkerHandle) {
    // A text input: `tui.select.confirm`/`cancel` own Enter/Esc, the rest of
    // the line editor key map handles motion and typing.
    let Some(dialog_key) = crate::dialogs::dialog_key_from_event(&app.keybindings, key, false)
    else {
        return;
    };
    let (outcome, entry_id) = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(editor) = &overlay.tree_label else {
            return;
        };
        (editor.handle_key(dialog_key), editor.entry_id())
    };
    match outcome {
        crate::selector::LabelEditOutcome::None => {}
        crate::selector::LabelEditOutcome::Cancel => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tree_label = None;
        }
        crate::selector::LabelEditOutcome::Submit(label) => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tree_label = None;
            // Update the local selector copy (upstream `updateNodeLabel`)
            // and persist through the session manager (upstream
            // `sessionManager.appendLabelChange`).
            {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(selector) = &overlay.tree {
                    selector.set_label(&entry_id, label.clone());
                }
            }
            worker.set_label(entry_id, label);
        }
    }
}

/// `/settings` menu keys (upstream `SettingsList`): ↑/↓ move, ←/→ cycle the
/// value, Enter opens the warnings submenu or cycles right, Esc closes the
/// submenu first then the menu.
/// The settings menu's resolved key for one press: the generic list ids
/// (`tui.select.up`/`down`/`pageUp`/`pageDown`/`confirm`/`cancel`, settings
/// overridable) first, then the menu's own keys (left/right cycle a row's
/// value, type-to-search, ctrl+a for the advanced rows).
///
/// This is the real routing [`handle_settings_menu_key`] uses (the wiring
/// tests call it directly).
pub fn settings_menu_key(kb: &crate::keybindings::Keybindings, key: &KeyEvent) -> Option<MenuKey> {
    match kb.select_action(settings_scope_chain(), key) {
        Some(SelectKey::Up) => Some(MenuKey::Up),
        Some(SelectKey::Down) => Some(MenuKey::Down),
        Some(SelectKey::PageUp) => Some(MenuKey::PageUp),
        Some(SelectKey::PageDown) => Some(MenuKey::PageDown),
        Some(SelectKey::Confirm) => Some(MenuKey::Enter),
        Some(SelectKey::Cancel) => Some(MenuKey::Esc),
        None => match key.code {
            KeyCode::Left => Some(MenuKey::Left),
            KeyCode::Right => Some(MenuKey::Right),
            KeyCode::Backspace => Some(MenuKey::Backspace),
            // C3: Ctrl+A reveals the advanced rows. It is a control chord
            // precisely so it never collides with type-to-search (which owns
            // printable characters only) and never needs a keybinding id.
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(MenuKey::ToggleAdvanced)
            }
            // Type-to-search (upstream `SettingsList` with `enableSearch`):
            // printable chars filter the row list; modified chords stay with
            // the host.
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                Some(MenuKey::Char(c))
            }
            _ => None,
        },
    }
}

pub(crate) fn handle_settings_menu_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    let Some(menu_key) = settings_menu_key(&app.keybindings, key) else {
        return;
    };
    let outcome = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(menu) = &overlay.settings else {
            return;
        };
        menu.handle_key(menu_key)
    };
    match outcome {
        MenuOutcome::None => {}
        MenuOutcome::Close => {
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settings = None;
        }
        MenuOutcome::Apply(action) => apply_menu_action(action, app, entries, worker),
    }
}

/// Runtime TUI-mode switch (upstream `switchTuiMode`,
/// interactive-mode.ts:892-928; the `/settings` `tui-mode` row calls it).
///
/// Flips the alternate screen, mouse capture, the windowed viewport, the
/// alt-screen interaction decorator and the transcript scrollbar reservation
/// in one step, then forces a full repaint. The whole component tree (chat
/// cache, dock, editor) survives — upstream keeps its component list too.
///
/// A no-op when the requested mode is already active. Unlike upstream's
/// `hasOverlayEntries` guard there is no overlay refusal: pir's selector
/// overlays live in the editor slot, not in a separate overlay stack, and a
/// full-screen overlay switch is exactly what the settings menu wants.
fn switch_tui_mode(app: &mut App, mode: TuiMode) {
    let fullscreen = mode == TuiMode::Fullscreen;
    if app.fullscreen == fullscreen {
        return;
    }
    // Drain the async frame writer first: the mode sequences below are
    // written synchronously and must not interleave a queued frame's bytes.
    let _ = app
        .core
        .terminal()
        .flush_bounded(Duration::from_millis(100));
    let mut out = std::io::stdout();
    if fullscreen {
        let _ = out.execute(EnterAlternateScreen);
        let _ = out.execute(EnableMouseCapture);
    } else {
        // Order matters on terminals that tie mouse reporting to the alt
        // buffer: stop reporting before leaving the alternate screen.
        let _ = out.execute(DisableMouseCapture);
        let _ = out.execute(LeaveAlternateScreen);
    }
    app.fullscreen = fullscreen;
    app.fullscreen_flag.store(fullscreen, Ordering::SeqCst);
    app.transcript_reserves_scrollbar.store(
        altscreen_search::transcript_reserves_scrollbar(fullscreen, &app.alt_config.snapshot()),
        Ordering::SeqCst,
    );
    app.core.set_windowed_viewport(fullscreen);
    // The alt-screen interaction state (search, selection, flash) belongs to
    // the mode it was captured in; do not carry it across.
    *app.alt
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = AltScreenState::default();
    app.core.set_scroll_offset(0);
    app.core.invalidate_frame();
    app.request_ui_refresh();
}

/// Execute one settings-menu action: persist through the global settings
/// store (upstream `settingsManager.setXxx`) and link the keys pir can apply
/// live (theme, auto-compact, steering/follow-up modes, fullscreen wheel
/// lines, the terminal image settings).
fn apply_menu_action(
    action: SettingsAction,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    match &action {
        SettingsAction::SetTheme(name) => {
            // Live apply (upstream `onThemeChange` →
            // `themeController.setThemeSetting`), then persist.
            crate::theme::set_theme(name);
        }
        SettingsAction::SetModelThinking { level, .. } => {
            // The manager write is the persistence half; the worker's session
            // resolves `modelThinkingLevels` at model selection, so the next
            // session start (or model switch) picks the new default up. Report
            // it so the change is visible now.
            let target = match &action {
                SettingsAction::SetModelThinking {
                    provider, model, ..
                } => {
                    format!("{provider}/{model}")
                }
                _ => String::new(),
            };
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: match level {
                    Some(level) => format!("Default thinking level for {target}: {level}"),
                    None => format!("Cleared the thinking-level override for {target}"),
                },
            });
        }
        SettingsAction::Set { id, value } => match *id {
            // Live keys (upstream `onAutoCompactChange` /
            // `onSteeringModeChange` / `onFollowUpModeChange` route to the
            // session, not the settings file).
            "autocompact" => {
                worker.set_auto_compaction(value.as_bool().unwrap_or(true));
            }
            "hide-thinking" => {
                // `settings.hideThinkingBlock` has no session round-trip: the
                // transcript renderer owns the whole effect, so apply it to
                // the settled chat and the block cache (including the live
                // streaming thinking child) immediately instead of waiting
                // for the next session start. Persistence happens below.
                let hide = value.as_bool().unwrap_or(false);
                app.hide_thinking = hide;
                app.chat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_hide_thinking(hide);
                app.chat_blocks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_hide_thinking(hide);
                app.chat_revision.fetch_add(1, Ordering::Relaxed);
            }
            "steering-mode" => {
                if let Ok(mode) = serde_json::from_value::<pir_core::config::settings::SteeringMode>(
                    value.clone(),
                ) {
                    worker.set_steering_mode(matches!(
                        mode,
                        pir_core::config::settings::SteeringMode::All
                    ));
                }
            }
            "follow-up-mode" => {
                if let Ok(mode) = serde_json::from_value::<pir_core::config::settings::FollowUpMode>(
                    value.clone(),
                ) {
                    worker.set_follow_up_mode(matches!(
                        mode,
                        pir_core::config::settings::FollowUpMode::All
                    ));
                }
            }
            "tui-mode" => {
                // Upstream `onTuiModeChange` → `switchTuiMode`
                // (interactive-mode.ts:5103-5109): switch the surface live;
                // the settings write below persists it for the next start.
                match serde_json::from_value::<TuiMode>(value.clone()) {
                    Ok(mode) => {
                        switch_tui_mode(app, mode);
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: format!(
                                "TUI mode: {}",
                                if mode == TuiMode::Fullscreen {
                                    "fullscreen"
                                } else {
                                    "regular"
                                }
                            ),
                        });
                    }
                    Err(_) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text: "TUI mode: unsupported value".to_string(),
                    }),
                }
            }
            // Upstream `onFullscreenWheelScrollLinesChange`
            // (interactive-mode.ts:5146-5148): persist AND hand the value to
            // the renderer (`TuiAltScreen.setWheelScrollLines`). pir's wheel
            // accelerator is the renderer side, so the next wheel event uses
            // the new value.
            "fullscreen-wheel-scroll-lines" => {
                let lines = match value.as_u64() {
                    Some(lines) => crate::wheel_scroll::WheelScrollLines::Lines(
                        u32::try_from(lines).unwrap_or(u32::MAX),
                    ),
                    None => crate::wheel_scroll::WheelScrollLines::Auto,
                };
                app.wheel.set_lines(lines);
            }
            // Upstream `onEditorPaddingXChange`
            // (interactive-mode.ts:5067-5073): persist (below) and apply the
            // clamped inset to the live editor immediately. pir's baseline
            // inset is 1, so the effective value is `1 + setting` (same
            // mapping as the startup path above).
            "editor-padding" => {
                if let Some(padding) = value.as_u64() {
                    app.editor.set_padding_x(1 + padding.min(3) as usize);
                    app.request_ui_refresh();
                }
            }
            // Upstream `onOutputPadChange` (interactive-mode.ts:5074-5085):
            // persist (below) and forward the new inset to every transcript
            // child; the block cache rebuilds the already-rendered entries so
            // the current session shows the change instead of "Saved" lying.
            "output-padding" => {
                if let Some(padding) = value.as_u64() {
                    app.set_output_pad(usize::try_from(padding.min(1)).unwrap_or(0));
                }
            }
            // Upstream `onShowHardwareCursorChange`
            // (interactive-mode.ts:5059-5066): the UI cell flips immediately;
            // the settings write below persists it for the next start.
            "show-hardware-cursor" => {
                if let Some(show) = value.as_bool() {
                    app.core.set_show_hardware_cursor(show);
                    app.editor.set_show_hardware_cursor(show);
                    app.request_ui_refresh();
                }
            }
            // Upstream `onShowTerminalProgressChange` persists only, but each
            // event reads `settingsManager.getShowTerminalProgress()` live
            // (interactive-mode.ts:5100-5102): mirror that by moving the app
            // cell the next RunStarted/RunSettled gate reads.
            "terminal-progress" => {
                app.osc_progress = value.as_bool().unwrap_or(false);
            }
            // Upstream `onClearOnShrinkChange` (interactive-mode.ts:5094-5095):
            // persist (below) and hand the enabled flag to the UI immediately.
            "clear-on-shrink" => {
                if let Some(enabled) = value.as_bool() {
                    app.core.set_clear_on_shrink(enabled);
                    app.request_ui_refresh();
                }
            }
            // Upstream `onShowImagesChange` / `onImageWidthCellsChange`
            // (interactive-mode.ts:4979-4993): persist, then re-point every
            // image consumer. pir resolves the pair at render time from the
            // settings snapshot, so the update lands there and the next
            // preview/`read` image block honors it.
            "show-images" => {
                if let Some(configured) = &mut app.configured {
                    let terminal = configured
                        .settings
                        .terminal
                        .get_or_insert_with(Default::default);
                    terminal.show_images = value.as_bool();
                }
            }
            "image-width-cells" => {
                if let Some(configured) = &mut app.configured {
                    let terminal = configured
                        .settings
                        .terminal
                        .get_or_insert_with(Default::default);
                    terminal.image_width_cells =
                        value.as_u64().and_then(|width| u32::try_from(width).ok());
                }
            }
            // Upstream `onAutocompleteMaxVisibleChange` (editor.ts:411-416
            // `setAutocompleteMaxVisible`): apply the clamped value to the
            // open popup immediately and keep it for every popup constructed
            // afterwards (new popups read `app.autocomplete_max_visible`).
            "autocomplete-max-visible" => {
                app.autocomplete_max_visible = value.as_u64().and_then(|v| u32::try_from(v).ok());
                let requested = app.autocomplete_max_visible;
                if let Some(popup) = app
                    .autocomplete
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    popup.set_max_visible(requested);
                }
                app.request_ui_refresh();
            }
            // `fullscreenScrollbar` / `fullscreenCopyOnSelect` are read LIVE
            // by the frame decorator and the mouse/key paths. Update the
            // shared cell here so a change made after a runtime
            // `switchTuiMode` applies on the very next frame (the settings
            // write below persists it for the next start).
            "fullscreen-scrollbar" => {
                if let Ok(mode) = serde_json::from_value::<
                    pir_core::config::settings::FullscreenScrollbar,
                >(value.clone())
                {
                    let scrollbar = match mode {
                        pir_core::config::settings::FullscreenScrollbar::Auto => {
                            ScrollbarMode::Auto
                        }
                        pir_core::config::settings::FullscreenScrollbar::Always => {
                            ScrollbarMode::Always
                        }
                        pir_core::config::settings::FullscreenScrollbar::Hidden => {
                            ScrollbarMode::Hidden
                        }
                    };
                    app.alt_config.set_scrollbar(scrollbar);
                    app.transcript_reserves_scrollbar.store(
                        altscreen_search::transcript_reserves_scrollbar(
                            app.fullscreen,
                            &app.alt_config.snapshot(),
                        ),
                        Ordering::SeqCst,
                    );
                    app.request_ui_refresh();
                }
            }
            "fullscreen-copy-on-select" => {
                if let Some(enabled) = value.as_bool() {
                    app.alt_config.set_copy_on_select(enabled);
                }
            }
            _ => {}
        },
    }
    // Persist (theme included) through the global settings store.
    let cwd = std::env::current_dir().unwrap_or_default();
    let global_dir = super::global_agent_dir();
    let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &global_dir);
    let mut manager = pir_core::config::settings::SettingsManager::load(
        &global_dir,
        &cwd.join(".pi"),
        &cwd,
        trusted,
    );
    let status = match &action {
        SettingsAction::SetTheme(name) => {
            manager.drain_errors();
            manager.set_global_field("theme", serde_json::Value::String(name.clone()));
            // A refused write must not report success (see
            // `apply_settings_action`).
            let errors = manager.drain_errors();
            match errors.first() {
                Some(error) => Some(format!("Theme not saved: {}", error.message)),
                None => Some(format!("Theme: {name}")),
            }
        }
        other => apply_settings_action(&mut manager, other),
    };
    if let Some(status) = status {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: status,
        });
    }
}

/// Selector overlay keys (previous loop behavior, extracted). Enter APPLIES
/// the selection: model/thinking selectors route through the worker
/// (`session.setModel`/`session.setThinkingLevel`, upstream 5194-5215) and
/// update the local footer state; the tree selector branches the session.
/// Route one key to the generic external-overlay slot (part of the ONE
/// overlay key path: `handle_key` step 1 → `handle_overlay_key` → here).
/// Returns whether the key was consumed (always true when an overlay is
/// visible: a focused modal owns every key, exactly like the typed dialogs).
pub(crate) fn handle_external_overlay_key(
    key: &KeyEvent,
    app: &mut App,
    _entries: &mut Vec<ChatEntry>,
) -> bool {
    let route = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        external_overlay_key_route(&overlay.external, key)
    };
    let Some(route) = route else {
        return false;
    };
    match route {
        ExternalOverlayKey::Consumed => {}
        ExternalOverlayKey::Input(data) => {
            // Deliver without holding the overlay lock: the component may be
            // a JS round trip (bounded by CUSTOM_OVERLAY_CALL_TIMEOUT).
            let visible = {
                app.overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .external
                    .visible()
                    .cloned()
            };
            if let Some(overlay) = visible {
                overlay.handle_input(&data);
                // The component may have called `done(result)` during the
                // round trip; the prelude reports it over the reserved event
                // channel, handled by the drain.
                app.request_ui_refresh();
            }
        }
        ExternalOverlayKey::Dismiss => {
            // The dialog family's cancel chord. Routes the ordinary cancel
            // reply (JS `undefined`) through the single settlement funnel.
            app.settle_external_overlay(|_| true, serde_json::Value::Null);
        }
    }
    true
}
