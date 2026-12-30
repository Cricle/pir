use super::*;

/// The scope chain a focused selector overlay resolves against: the `Overlay`
/// scope (where the generic `tui.select.*` ids live) above the global app
/// actions.
fn overlay_scope_chain() -> &'static [pir_keymap::KeyScope] {
    crate::keybindings::KeyContext::editor()
        .with_overlay(true)
        .scope_chain()
}

/// Resolve one key press against the tree-filter ids, in upstream's priority
/// order (`tree-selector.ts:1030-1078`): copy first, then the direct modes,
/// then the cycle pair.
///
/// The cycle pair needs the physical SHIFT bit: pir's chord matcher ignores
/// SHIFT for alphabetic keys (terminals disagree on whether Ctrl+Shift+X
/// reports SHIFT), so the upstream defaults `ctrl+o` (forward) and
/// `shift+ctrl+o` (backward) both match a plain `ctrl+o` event. The SHIFT bit
/// disambiguates exactly like the pre-keybinding hardcoded handler did; a
/// user rebinding either id to a non-colliding chord still resolves
/// independently.
pub fn tree_filter_key_action(
    kb: &crate::keybindings::Keybindings,
    key: &KeyEvent,
) -> Option<TreeFilterKeyAction> {
    use TreeFilterKeyAction as Action;
    if kb.matches_app_id("app.message.copy", key) {
        return Some(Action::Copy);
    }
    let direct = [
        ("app.tree.filter.default", Action::Default),
        ("app.tree.filter.noTools", Action::NoTools),
        ("app.tree.filter.userOnly", Action::UserOnly),
        ("app.tree.filter.labeledOnly", Action::LabeledOnly),
        ("app.tree.filter.all", Action::All),
    ];
    for (id, action) in direct {
        if kb.matches_app_id(id, key) {
            return Some(action);
        }
    }
    let forward = kb.matches_app_id("app.tree.filter.cycleForward", key);
    let backward = kb.matches_app_id("app.tree.filter.cycleBackward", key);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if backward && (!forward || shift) {
        return Some(Action::CycleBackward);
    }
    if forward {
        return Some(Action::CycleForward);
    }
    None
}

/// Apply one [`TreeFilterKeyAction`] to the current mode (upstream's
/// toggle/cycle switch); `Copy` has no mode effect.
pub fn tree_filter_mode_after_key(
    mode: TreeFilterMode,
    action: TreeFilterKeyAction,
) -> Option<TreeFilterMode> {
    use TreeFilterKeyAction as Action;
    match action {
        Action::Copy => None,
        Action::Default => Some(TreeFilterMode::Default),
        Action::NoTools => Some(if mode == TreeFilterMode::NoTools {
            TreeFilterMode::Default
        } else {
            TreeFilterMode::NoTools
        }),
        Action::UserOnly => Some(if mode == TreeFilterMode::UserOnly {
            TreeFilterMode::Default
        } else {
            TreeFilterMode::UserOnly
        }),
        Action::LabeledOnly => Some(if mode == TreeFilterMode::LabeledOnly {
            TreeFilterMode::Default
        } else {
            TreeFilterMode::LabeledOnly
        }),
        Action::All => Some(if mode == TreeFilterMode::All {
            TreeFilterMode::Default
        } else {
            TreeFilterMode::All
        }),
        Action::CycleForward => Some(mode.next()),
        Action::CycleBackward => Some(mode.previous()),
    }
}

/// Resolve one key press against the `app.session.*` selector ids, in
/// upstream's handler order (`session-selector.ts:566-608`).
pub fn sessions_key_action(
    kb: &crate::keybindings::Keybindings,
    key: &KeyEvent,
) -> Option<SessionsKeyAction> {
    use SessionsKeyAction as Action;
    const ROWS: &[(&str, Action)] = &[
        ("app.session.toggleSort", Action::ToggleSort),
        ("app.session.toggleNamedFilter", Action::ToggleNamedFilter),
        ("app.session.togglePath", Action::TogglePath),
        ("app.session.delete", Action::Delete),
        ("app.session.rename", Action::Rename),
        ("app.session.deleteNoninvasive", Action::DeleteNoninvasive),
    ];
    ROWS.iter()
        .find(|(id, _)| kb.matches_app_id(id, key))
        .map(|(_, action)| *action)
}

/// Resolve one management action against the selected row
/// (upstream `startDeleteConfirmationForSelectedSession`, rename, and the
/// ctrl+backspace alias).
///
/// The active session is refused for deletion: its file is open by the live
/// writing manager, and a switch away is the upstream-supported way to drop
/// it. Renaming it is safe (an append-only `session_info` entry).
pub fn session_manage_decision(
    action: SessionsKeyAction,
    target: Option<&SessionManageTarget>,
    active_path: Option<&str>,
    query_empty: bool,
) -> SessionManageDecision {
    match action {
        SessionsKeyAction::ToggleSort
        | SessionsKeyAction::ToggleNamedFilter
        | SessionsKeyAction::TogglePath => SessionManageDecision::None,
        SessionsKeyAction::DeleteNoninvasive if !query_empty => SessionManageDecision::ClearQuery,
        SessionsKeyAction::Rename => match target {
            None => SessionManageDecision::Unavailable("No session selected"),
            Some(SessionManageTarget::NewSession) => {
                SessionManageDecision::Unavailable("The '+ New session' row cannot be renamed")
            }
            Some(SessionManageTarget::File(path)) => SessionManageDecision::Rename(path.clone()),
        },
        SessionsKeyAction::Delete | SessionsKeyAction::DeleteNoninvasive => match target {
            None => SessionManageDecision::Unavailable("No session selected"),
            Some(SessionManageTarget::NewSession) => {
                SessionManageDecision::Unavailable("The '+ New session' row cannot be deleted")
            }
            Some(SessionManageTarget::File(path))
                if active_path
                    .is_some_and(|active| std::path::Path::new(active) == path.as_path()) =>
            {
                SessionManageDecision::Unavailable(
                    "The active session cannot be deleted; switch to another tab first",
                )
            }
            Some(SessionManageTarget::File(path)) => SessionManageDecision::Delete(path.clone()),
        },
    }
}

impl Default for SessionsViewOptions {
    fn default() -> Self {
        Self {
            show_path: true,
            named_only: false,
            sort_by_name: false,
        }
    }
}

impl SessionsViewOptions {
    /// Apply one selector toggle. Non-toggle actions leave the options
    /// untouched.
    pub fn toggled(self, action: SessionsKeyAction) -> Self {
        match action {
            SessionsKeyAction::ToggleSort => Self {
                sort_by_name: !self.sort_by_name,
                ..self
            },
            SessionsKeyAction::ToggleNamedFilter => Self {
                named_only: !self.named_only,
                ..self
            },
            SessionsKeyAction::TogglePath => Self {
                show_path: !self.show_path,
                ..self
            },
            SessionsKeyAction::Delete
            | SessionsKeyAction::Rename
            | SessionsKeyAction::DeleteNoninvasive => self,
        }
    }
}

/// Resolve one key press against the editor-level `app.session.*` ids.
pub fn session_action_key(
    kb: &crate::keybindings::Keybindings,
    key: &KeyEvent,
) -> Option<SessionActionKey> {
    use SessionActionKey as Action;
    const ROWS: &[(&str, Action)] = &[
        ("app.session.new", Action::New),
        ("app.session.tree", Action::Tree),
        ("app.session.fork", Action::Fork),
        ("app.session.resume", Action::Resume),
    ];
    ROWS.iter()
        .find(|(id, _)| kb.matches_app_id(id, key))
        .map(|(_, action)| *action)
}

/// Resolve one key press against the scoped-model selector ids, in upstream's
/// handler order.
pub fn scoped_models_key_action(
    kb: &crate::keybindings::Keybindings,
    key: &KeyEvent,
) -> Option<ScopedModelsKeyAction> {
    use ScopedModelsKeyAction as Action;
    const ROWS: &[(&str, Action)] = &[
        ("app.models.reorderUp", Action::ReorderUp),
        ("app.models.reorderDown", Action::ReorderDown),
        ("app.models.enableAll", Action::EnableAll),
        ("app.models.clearAll", Action::ClearAll),
        ("app.models.toggleProvider", Action::ToggleProvider),
        ("app.models.save", Action::Save),
    ];
    ROWS.iter()
        .find(|(id, _)| kb.matches_app_id(id, key))
        .map(|(_, action)| *action)
}

pub(crate) fn handle_overlay_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) {
    // The generic external-overlay slot (upstream `ctx.ui.custom`'s focused
    // component) is a modal raised ABOVE the typed selectors: while one is
    // visible it is the only overlay that can be open (admission queues it
    // behind a typed dialog and it is painted first), and it owns every key.
    if handle_external_overlay_key(key, app, entries) {
        return;
    }
    // The command overlays (settings / fork / trust / import confirm /
    // login / tree label editor) take priority; each consumes every key
    // while open, like the extension dialogs do.
    if handle_command_overlay_key(key, app, entries, worker) {
        return;
    }
    // `tui.input.tab` inside the model selector: switch the catalog scope
    // while the selector is open (upstream model-selector.ts:363-370). Only a
    // configured `--models` scope toggles (`scopedModelItems.length > 0`);
    // without one the key is consumed like upstream's early return.
    if app.keybindings.matches(TuiAction::AutocompleteAccept, key) {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.model {
            selector.toggle_scope();
            return;
        }
    }
    // `app.tree.foldOrUp` / `app.tree.unfoldOrDown` (upstream
    // tree-selector.ts fold navigation) while the tree is open. Checked
    // BEFORE the cursorLeft/cursorRight paging fallback so ctrl+left/right
    // fold instead of paging (the paging keys remain pageUp/pageDown and the
    // plain arrow keys).
    let tree_fold = app.keybindings.matches_app_id("app.tree.foldOrUp", key);
    let tree_unfold = app.keybindings.matches_app_id("app.tree.unfoldOrDown", key);
    if tree_fold || tree_unfold {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.tree {
            if tree_fold {
                selector.fold_or_up();
            } else {
                selector.unfold_or_down();
            }
            return;
        }
    }
    // Tree paging also answers `tui.editor.cursorLeft` / `cursorRight`
    // (left/ctrl+b and right/ctrl+f) next to `tui.select.pageUp`/`pageDown`
    // (upstream tree-selector.ts:1026-1031 matches cursorLeft/cursorRight for
    // its page-up/page-down rows).
    let cursor_left = app.keybindings.matches_id("tui.editor.cursorLeft", key);
    if cursor_left || app.keybindings.matches_id("tui.editor.cursorRight", key) {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.tree {
            if cursor_left {
                selector.page_up();
            } else {
                selector.page_down();
            }
            return;
        }
    }
    // `tui.select.up/down/pageUp/pageDown` (upstream `SelectList.handleInput`
    // through the typed selectors): ONE id lookup over the focused-overlay
    // scope chain, so a settings override moves the navigation keys. An
    // override REPLACES the default (upstream `userKeys === undefined ?
    // defaultKeys : normalizeKeys(userKeys)`), so when the arrow was rebound
    // away it no longer navigates. With no selector open the key falls
    // through to the editor/history handling.
    let select_key = app.keybindings.select_action(overlay_scope_chain(), key);
    let select_nav = select_key.and_then(|action| match action {
        crate::keybindings::SelectKey::Up => Some(SelectorNav::Up),
        crate::keybindings::SelectKey::Down => Some(SelectorNav::Down),
        crate::keybindings::SelectKey::PageUp => Some(SelectorNav::PageUp),
        crate::keybindings::SelectKey::PageDown => Some(SelectorNav::PageDown),
        // Confirm/cancel are handled by the dedicated blocks below.
        crate::keybindings::SelectKey::Confirm | crate::keybindings::SelectKey::Cancel => None,
    });
    if let Some(nav) = select_nav {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let handled = if let Some(selector) = &overlay.model {
            match nav {
                SelectorNav::Up => selector.move_up(),
                SelectorNav::Down => selector.move_down(),
                SelectorNav::PageUp => selector.page_up(),
                SelectorNav::PageDown => selector.page_down(),
            }
            true
        } else if let Some(selector) = &overlay.thinking {
            match nav {
                SelectorNav::Up => selector.move_up(),
                SelectorNav::Down => selector.move_down(),
                SelectorNav::PageUp => selector.page_up(),
                SelectorNav::PageDown => selector.page_down(),
            }
            true
        } else if let Some(selector) = &overlay.tree {
            match nav {
                SelectorNav::Up => selector.move_up(),
                SelectorNav::Down => selector.move_down(),
                SelectorNav::PageUp => selector.page_up(),
                SelectorNav::PageDown => selector.page_down(),
            }
            true
        } else if let Some(selector) = &overlay.scoped_models {
            match nav {
                SelectorNav::Up => selector.move_up(),
                SelectorNav::Down => selector.move_down(),
                SelectorNav::PageUp => selector.page_up(),
                SelectorNav::PageDown => selector.page_down(),
            }
            true
        } else {
            false
        };
        if handled {
            return;
        }
    }
    // `app.models.save` / `app.thinking.save` (upstream
    // model-selector.ts:399-405 / thinking-selector.ts:131-135): persist the
    // highlighted selection as the DEFAULT model / thinking level and close
    // the selector. Resolved through the ids BEFORE the key shape so a rebind
    // to a non-character chord applies as well.
    let save_model = app.keybindings.matches_app_id("app.models.save", key);
    let save_thinking = app.keybindings.matches_app_id("app.thinking.save", key);
    if save_model || save_thinking {
        let (outcome, selector_open) = {
            let overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let model_open = overlay.model.is_some();
            let thinking_open = overlay.thinking.is_some();
            let model = if save_model && model_open {
                overlay
                    .model
                    .as_ref()
                    .and_then(|selector| selector.selected())
                    .map(|reference| ("model", reference))
            } else {
                None
            };
            let outcome = model.or_else(|| {
                if save_thinking && thinking_open {
                    overlay
                        .thinking
                        .as_ref()
                        .and_then(|selector| selector.selected())
                        .map(|level| ("thinking", level))
                } else {
                    None
                }
            });
            (outcome, model_open || thinking_open)
        };
        if let Some((kind, value)) = outcome {
            save_selector_default(app, worker, kind, &value);
            return;
        }
        // The save chord belongs to the selector even when nothing is
        // highlighted; with no selector open it falls through to the tree
        // filter ids and the control-chord swallow.
        if selector_open {
            return;
        }
    }
    // `/tree` filter keys are resolved through the `app.tree.filter.*` ids
    // (upstream defaults ctrl+d/ctrl+t/ctrl+u/ctrl+l/ctrl+a, ctrl+o forward,
    // shift+ctrl+o backward), and copy goes through `app.message.copy`
    // (default ctrl+x). A rebind in `keybindings.json` / settings moves the
    // behavior — including a function-key or otherwise non-character chord,
    // which is why this lives BEFORE the key-shape match. The label-edit,
    // label-timestamp and cancel ids keep upstream's higher priority
    // (tree-selector.ts:1030-1038 handles copy/cancel before the filters).
    let tree_higher_priority = app.keybindings.matches_app_id("app.tree.editLabel", key)
        || app
            .keybindings
            .matches_app_id("app.tree.toggleLabelTimestamp", key)
        || app.keybindings.matches_id("tui.select.cancel", key);
    if let Some(tree_action) = tree_filter_key_action(&app.keybindings, key) {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.tree {
            if !tree_higher_priority {
                if tree_action == TreeFilterKeyAction::Copy {
                    let selected_text = selector.selected().and_then(|entry_id| {
                        app.tree_entries
                            .iter()
                            .find(|entry| entry.id == entry_id)
                            .map(|entry| entry.display.clone())
                    });
                    drop(overlay);
                    let copied = selected_text
                        .as_deref()
                        .is_some_and(crate::clipboard::write_text);
                    entries.push(ChatEntry::Notice {
                        kind: if copied {
                            crate::app::NoticeKind::Status
                        } else {
                            crate::app::NoticeKind::Warning
                        },
                        text: if copied {
                            "Copied the selected entry to the clipboard".to_string()
                        } else {
                            "Nothing to copy".to_string()
                        },
                    });
                    return;
                }
                if let Some(next) = tree_filter_mode_after_key(selector.filter_mode(), tree_action)
                {
                    selector.set_filter_mode(next);
                }
                return;
            }
        }
    }
    // `/scoped-models` actions are resolved through the `app.models.*` ids
    // (upstream scoped-models-selector.ts:299-376): enable/clear all, provider
    // toggle, reorder and save. Reorder chords are arrow keys, so this sits
    // BEFORE the key-shape match. A rebind moves the behavior;
    // save-to-settings remains documented as session-only in pir.
    if let Some(action) = scoped_models_key_action(&app.keybindings, key) {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.scoped_models {
            let refs = match action {
                ScopedModelsKeyAction::EnableAll => Some(selector.enable_all()),
                ScopedModelsKeyAction::ClearAll => Some(selector.clear_all()),
                ScopedModelsKeyAction::ToggleProvider => selector.toggle_provider(),
                ScopedModelsKeyAction::ReorderUp => selector.reorder(-1),
                ScopedModelsKeyAction::ReorderDown => selector.reorder(1),
                // Upstream writes the enabled set to settings here; pir's
                // selector is session-only (documented gap).
                ScopedModelsKeyAction::Save => None,
            };
            drop(overlay);
            if let Some(refs) = refs {
                worker.set_scoped_models(refs.clone());
                *app.scoped_refs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = refs;
                app.refresh_footer_caches();
            }
            return;
        }
    }
    // `tui.select.confirm` (upstream default: Enter) applies the highlighted
    // row. The id owns the key, so a rebind moves it here too.
    if select_key == Some(crate::keybindings::SelectKey::Confirm) {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &overlay.scoped_models {
            // Toggle the highlighted model, then apply the new session
            // scope through the worker (upstream `onChange` →
            // `updateSessionModels` → `session.setScopedModels`).
            let refs = selector.toggle_selected();
            drop(overlay);
            worker.set_scoped_models(refs.clone());
            *app.scoped_refs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = refs;
            app.refresh_footer_caches();
            refresh_model_completions(app, None);
            return;
        }
        if overlay.tree.is_some() {
            if let Some(entry_id) = overlay
                .tree
                .as_ref()
                .and_then(|selector| selector.selected())
            {
                drop(overlay);
                app.overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tree = None;
                *app.selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
                // Summarize-branch prompt (upstream
                // interactive-mode.ts:5582-5617): an internal select asks
                // "Summarize branch?" unless
                // `branchSummary.skipPrompt` skips it; "with custom
                // prompt" opens a second internal editor. The choice
                // completes in the loop's internal-reply drain.
                let skip_prompt = {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    pir_core::config::settings::SettingsManager::load(
                        &super::global_agent_dir(),
                        &cwd.join(".pi"),
                        &cwd,
                        pir_core::config::trust::resolve_cwd_trust(
                            &cwd,
                            &super::global_agent_dir(),
                        ),
                    )
                    .branch_summary_settings()
                    .skip_prompt
                    .unwrap_or(false)
                };
                app.program_status_session_reset();
                reset_session_transcript(app, entries);
                if skip_prompt {
                    pre_navigation_abort(app, worker);
                    // The navigation IS the switch: arm the gate here and
                    // hold it until the worker acknowledges the deferred
                    // storage swap.
                    let switch_epoch = app.session_switch.begin();
                    let sent = worker.navigate_tree(entry_id, switch_epoch);
                    arm_session_switch(app, sent, switch_epoch);
                } else {
                    // The summarize prompt may be cancelled: the gate is
                    // armed only when the navigation is actually
                    // dispatched (drain_internal_replies), so an
                    // abandoned dialog can never leave it stuck.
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
                    let body = crate::dialogs::DialogBody::Select {
                        title: "Summarize branch?".to_string(),
                        options: branch_summary_options(),
                        default: Some(0),
                    };
                    app.open_dialog(DialogOverlay::internal(id, body));
                }
            }
            return;
        }
        if let Some(selector) = &overlay.thinking {
            let selected = selector.selected();
            drop(overlay);
            if let Some(level) = selected {
                // Apply through the worker (persists + affects prompts);
                // the worker reports the applied level as a status line.
                worker.set_thinking(level.clone(), true);
                app.apply_local_thinking(&level);
            }
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .thinking = None;
        } else if let Some(selector) = &overlay.model {
            let selected = selector.selected();
            drop(overlay);
            if let Some(model) = selected {
                // `provider/id` reference → apply through the worker and
                // update the local footer state (upstream setModel).
                if let Some((provider, model_id)) = model.split_once('/') {
                    worker.set_model(provider.to_string(), model_id.to_string(), true);
                    app.apply_local_model(provider, model_id);
                }
            }
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .model = None;
        }
        return;
    }
    // `tui.select.cancel` (upstream defaults: Escape + Ctrl+C) unwinds the
    // open selector. The id owns the key, so a rebind cancels on the new
    // chord as well.
    if select_key == Some(crate::keybindings::SelectKey::Cancel) {
        if key.code == KeyCode::Esc {
            // F9: overlays stack (the `/tree` label editor opens over the
            // tree selector); Esc unwinds ONE layer, the topmost. The
            // command-overlay handlers above already close themselves on
            // Esc, so the slots that can still co-open here are the label
            // editor, the tree selector, and the model/thinking/scoped-model
            // selectors. An Esc with nothing open still resets the filter
            // query (previous behavior).
            let mut overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let reset_query = |app: &App| {
                *app.selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
            };
            if overlay.tree_label.is_some() {
                overlay.tree_label = None;
            } else if overlay.tree.is_some() {
                // With a non-empty filter query the first Esc clears the
                // filter and keeps the selector open; a second Esc (empty
                // query) closes it (upstream tree selector input handling).
                let query_active = !app
                    .selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty();
                if query_active {
                    if let Some(selector) = &overlay.tree {
                        selector.set_query("");
                    }
                    reset_query(app);
                } else {
                    overlay.tree = None;
                    reset_query(app);
                }
            } else if overlay.model.is_some() {
                overlay.model = None;
                reset_query(app);
            } else if overlay.thinking.is_some() {
                overlay.thinking = None;
            } else if overlay.scoped_models.is_some() {
                overlay.scoped_models = None;
                // Plain characters typed while the scope selector is open
                // land in the shared filter buffer (the local selector has
                // no query field yet); drop them on close so they cannot
                // silently filter the NEXT model/tree selector.
                reset_query(app);
            } else {
                reset_query(app);
            }
            return;
        }
        // The other cancel shape (Ctrl+C by default): a non-empty filter
        // query is cleared first, an empty one closes the selector —
        // upstream tree / scoped-model selector input; the model and
        // thinking selectors cancel outright.
        let mut overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let query_active = !app
            .selector_query
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let keep_open_on_query = overlay.tree.is_some() || overlay.scoped_models.is_some();
        if keep_open_on_query && query_active {
            // Clear the filter, keep the selector open.
            if let Some(selector) = &overlay.tree {
                selector.set_query("");
            }
            if let Some(selector) = &overlay.scoped_models {
                selector.set_query("");
            }
        } else if overlay.tree.is_some() {
            overlay.tree = None;
        } else if overlay.scoped_models.is_some() {
            overlay.scoped_models = None;
        } else if overlay.model.is_some() {
            overlay.model = None;
        } else if overlay.thinking.is_some() {
            overlay.thinking = None;
        }
        // The shared filter buffer is cleared on every cancel path.
        *app.selector_query
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
        return;
    }
    match key.code {
        KeyCode::Backspace => {
            // Filter editing: pop the last query character (model, tree and
            // thinking selectors all filter — upstream type-to-filter).
            let query = {
                let mut query = app
                    .selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                query.pop();
                *app.selector_query
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = query.clone();
                query
            };
            let overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &overlay.model {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.thinking {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.tree {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.scoped_models {
                selector.set_query(&query);
            }
        }
        KeyCode::Char(c) => {
            // `/tree` label edit (`app.tree.editLabel`, default shift+l) and
            // the label-timestamp toggle (`app.tree.toggleLabelTimestamp`,
            // default shift+t): resolved through the ids so settings
            // overrides apply. Tree-only — in the other selectors the
            // character is ordinary filter input (upstream routes it to the
            // focused component, whose own handler ignores the chord).
            let tree_open = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tree
                .is_some();
            if tree_open && app.keybindings.matches_app_id("app.tree.editLabel", key) {
                let mut overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(selector) = &overlay.tree {
                    if let Some((entry_id, label)) = selector.selected_label() {
                        overlay.tree_label = Some(TreeLabelEditor::new(entry_id, label.as_deref()));
                    }
                }
                return;
            }
            if tree_open
                && app
                    .keybindings
                    .matches_app_id("app.tree.toggleLabelTimestamp", key)
            {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(selector) = &overlay.tree {
                    selector.toggle_label_timestamps();
                }
                return;
            }
            // Control combos never reach the tree search query; a plain
            // unbound character falls through to it.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if overlay.tree.is_some() {
                    return;
                }
            }
            // Any other control chord aimed at a model/thinking/scoped-model
            // selector is swallowed: upstream forwards it to the component's
            // search input, which only accepts printable data — a control
            // character must never land in the filter query.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                let overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if overlay.model.is_some()
                    || overlay.thinking.is_some()
                    || overlay.scoped_models.is_some()
                {
                    return;
                }
            }
            let mut query = app
                .selector_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            query.push(c);
            *app.selector_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = query.clone();
            let overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &overlay.model {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.thinking {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.tree {
                selector.set_query(&query);
            } else if let Some(selector) = &overlay.scoped_models {
                // Upstream `ScopedModelsSelectorComponent.searchInput`: every
                // printable key narrows the model list.
                selector.set_query(&query);
            }
        }
        _ => {}
    }
}

/// Persist the highlighted model/thinking selection as the new default
/// (upstream `selectModel(model, true)` / thinking-selector's save callback)
/// and close the selector. `kind` is `"model"` or `"thinking"`.
fn save_selector_default(app: &mut App, worker: &WorkerHandle, kind: &str, value: &str) {
    if kind == "model" {
        if let Some((provider, model_id)) = value.split_once('/') {
            worker.set_default_model(provider.to_string(), model_id.to_string());
            app.apply_local_model(provider, model_id);
            // Upstream `_addPersistedDefaultToNonEmptyScope`
            // (agent-session.ts:2499-2511): a non-empty scope gains the saved
            // model; the UI mirror follows so the footer's provider count and
            // the selector scope stay in step (the session scope +
            // `enabledModels` write ride the worker leg).
            let mut scoped = app
                .scoped_refs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let reference = format!("{provider}/{model_id}");
            if !scoped.is_empty()
                && !scoped
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&reference))
            {
                scoped.push(reference);
                *app.scoped_refs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = scoped;
                // `footerData.availableProviderCount` reads this scope; the
                // built-in footer's prefix derives from it too.
                app.refresh_footer_caches();
            }
        }
    } else {
        worker.set_default_thinking(value.to_string());
        app.apply_local_thinking(value);
    }
    let mut overlay = app
        .overlay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if kind == "model" {
        overlay.model = None;
    } else {
        overlay.thinking = None;
    }
    *app.selector_query
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
}

/// Extension dialog keys (modal: every key is consumed; Enter/Esc resolve the
/// dialog and route the reply through `ExtensionHandle::respond_dialog`).
pub(crate) fn handle_dialog_key(key: &KeyEvent, app: &App) {
    // Editor dialog: Shift+Enter inserts a newline (upstream extension-editor
    // wires the editor's Enter-submit with Shift+Enter newlines).
    let shift_enter = key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT);
    let (is_editor_dialog, list_body) = {
        let dialog = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match dialog.as_ref() {
            Some(dialog) => (
                dialog.is_editor(),
                matches!(
                    dialog.body(),
                    crate::dialogs::DialogBody::Select { .. }
                        | crate::dialogs::DialogBody::Confirm { .. }
                ),
            ),
            None => (false, false),
        }
    };
    if is_editor_dialog && shift_enter {
        let mut dialog = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(overlay) = dialog.as_mut() {
            overlay.editor_newline();
        }
        return;
    }
    // `tui.select.confirm` / `tui.select.cancel` / `tui.select.up` / `down`
    // own the list keys (settings overridable); the dialog's editor key map
    // handles the rest of the surface.
    let Some(dialog_key) = crate::dialogs::dialog_key_from_event(&app.keybindings, key, list_body)
    else {
        return;
    };
    let outcome = {
        let mut dialog = app
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match dialog.as_mut() {
            Some(overlay) => overlay.handle_key(dialog_key),
            None => return,
        }
    };
    match outcome {
        DialogOutcome::None => {}
        DialogOutcome::Submit(value) => app.settle_dialog(value),
        DialogOutcome::Cancel => app.settle_dialog(serde_json::Value::Null),
    }
}

/// Trigger the bounded async extension completion pipeline after an editor
/// mutation: slash-command argument completions (JS `getArgumentCompletions`
/// and/or the native per-command provider) and `ui.addAutocompleteProvider`
/// suggesters (JS and/or native). One dispatcher request consults both faces;
/// results arrive merged as [`WorkerEvent::AutocompleteItems`] and apply only
/// while the prefix still matches.
pub(crate) fn request_extension_completions(app: &App) {
    let Some(dispatcher) = app.ext_dispatcher.as_ref() else {
        return;
    };
    let native_completions = app
        .native_completions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let state = app.editor.state_snapshot();
    let Some(line) = state.lines.get(state.cursor_line) else {
        return;
    };
    let before: String = line.chars().take(state.cursor_col).collect();
    // Argument position: `/command <prefix>` on the current line.
    if before.starts_with('/') && before.contains(' ') {
        let (name, argument) = before.split_once(' ').unwrap_or((before.as_str(), ""));
        // `def.name` stores the registered name WITHOUT the leading slash
        // (the JS registry keys `commands[name]` the same way): "/deploy"
        // never matched "deploy", so argument completions never fired.
        let name = name.strip_prefix('/').unwrap_or(name);
        let js_argument_completions = app.ext.as_ref().is_some_and(|extensions| {
            extensions
                .command_defs()
                .iter()
                .any(|def| def.name == name && def.argument_completions)
        });
        let native_argument_completions = native_completions
            .as_ref()
            .is_some_and(|service| service.has_argument_provider(name));
        if !js_argument_completions && !native_argument_completions {
            return;
        }
        let mut pending = app
            .pending_completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.as_deref() == Some(argument) {
            return;
        }
        *pending = Some(argument.to_string());
        drop(pending);
        dispatcher.request_argument_completions(name.to_string(), argument.to_string());
        return;
    }
    // General suggestions from `addAutocompleteProvider` suggesters (only
    // when they are registered and the built-in provider found nothing).
    let js_suggesters = app
        .ext
        .as_ref()
        .is_some_and(|extensions| extensions.has_autocomplete_suggesters());
    let native_suggesters = native_completions
        .as_ref()
        .is_some_and(|service| service.has_providers());
    if !js_suggesters && !native_suggesters {
        return;
    }
    if app
        .autocomplete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
    {
        return;
    }
    if before.is_empty() || before.starts_with('/') {
        return;
    }
    let mut pending = app
        .pending_completions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pending.as_deref() == Some(before.as_str()) {
        return;
    }
    *pending = Some(before.clone());
    drop(pending);
    let context = serde_json::json!({
        "lines": state.lines,
        "cursorLine": state.cursor_line,
        "cursorCol": state.cursor_col,
        "prefix": before,
    });
    dispatcher.request_suggestions(context.to_string());
}

/// Merge arrived extension completions into the popup — only while the
/// editor's current prefix still matches the request.
pub(crate) fn apply_extension_completions(app: &App, prefix: &str, items: Vec<serde_json::Value>) {
    let requested = app
        .pending_completions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let state = app.editor.state_snapshot();
    let Some(line) = state.lines.get(state.cursor_line) else {
        return;
    };
    let before: String = line.chars().take(state.cursor_col).collect();
    // An argument-completion reply carries the ARGUMENT prefix (the text
    // after `/command ` — see the dispatcher's `AutocompleteItems`), while
    // a suggester reply carries the whole editor prefix. Accept while the
    // matching piece still precedes the cursor (`before` = "/deploy api",
    // reply prefix = "api"), AND — L11 — only while the COMMAND in front of
    // the cursor is still the one the reply was requested for. Otherwise a
    // reply for `/deploy api` would populate the popup after the user
    // retyped `/destroy api`.
    let requested = requested.as_deref().unwrap_or(&before);
    if !completion_response_is_current_for(requested, &before, prefix) || items.is_empty() {
        return;
    }
    let converted: Vec<AutocompleteItem> = items
        .iter()
        .filter_map(autocomplete_item_from_json)
        .collect();
    if converted.is_empty() {
        return;
    }
    *app.autocomplete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
        AutocompletePopup::new(AutocompleteSuggestions {
            items: converted,
            prefix: prefix.to_string(),
        })
        .with_max_visible(app.autocomplete_max_visible),
    );
}
