use super::*;

/// `true` when the prefix looks like a path (contains a separator after the
/// leading `/`) rather than a bare slash command.
pub(crate) fn accepted_str_is_path(prefix: &str) -> bool {
    prefix[1..].contains('/')
}

/// Text-entry key gate: plain keys and SHIFT-composed keys are accepted,
/// CONTROL/ALT combos are not. crossterm reports uppercase A-Z as
/// `Char('A')` + SHIFT (unix parse.rs:131; Windows likewise), so an
/// `is_empty()` check silently drops uppercase input. Shared by the `/fork`
/// search box, the `/tree` label editor and the `/scoped-models` shortcuts.
/// Public for the display-layer tests.
pub fn is_text_input_key(key: &KeyEvent) -> bool {
    // `intersects`, not `contains`: bitflags `contains` needs BOTH bits, so
    // the old check only rejected Ctrl+Alt-together and let Ctrl-only /
    // Alt-only keystrokes through as text input.
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Keys for the command overlays opened by slash commands (`/settings`,
/// `/fork`, `/trust`, `/import`, `/login`, `/logout`, the `/tree` label
/// editor). Returns `true` when a command overlay is open and consumed the
/// key (upstream: each selector seizes the focus via `showSelector`).
pub(crate) fn handle_command_overlay_key(
    key: &KeyEvent,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) -> bool {
    // The tool-output pager owns every key while open: its scroll chords
    // (`j`/`k`, `g`/`G`) collide with editor and selector bindings, so it must
    // be checked before any other overlay handler can interpret them.
    let tool_output_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.tool_output.is_some()
    };
    if tool_output_open {
        handle_tool_output_key(key, app);
        return true;
    }

    let settings_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.settings.is_some()
    };
    if settings_open {
        handle_settings_menu_key(key, app, entries, worker);
        return true;
    }

    let sessions_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.sessions.is_some()
    };
    if sessions_open {
        handle_sessions_overlay_key(key, app, entries, worker);
        return true;
    }

    let fork_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.fork.is_some()
    };
    if fork_open {
        let action = match key.code {
            KeyCode::Up => ForkKey::Up,
            KeyCode::Down => ForkKey::Down,
            KeyCode::PageUp => ForkKey::PageUp,
            KeyCode::PageDown => ForkKey::PageDown,
            KeyCode::Enter => ForkKey::Enter,
            KeyCode::Esc => ForkKey::Esc,
            KeyCode::Backspace => ForkKey::Backspace,
            KeyCode::Char(c) if is_text_input_key(key) => ForkKey::Char(c),
            _ => ForkKey::Ignore,
        };
        handle_fork_key(action, app, entries, worker);
        return true;
    }

    let trust_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.trust.is_some()
    };
    if trust_open {
        handle_trust_key(key, app, entries);
        return true;
    }

    let confirm_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.confirm.is_some()
    };
    if confirm_open {
        handle_import_confirm_key(key, app, entries, worker);
        return true;
    }

    let auth_type_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.auth_type.is_some()
    };
    if auth_type_open {
        handle_auth_type_key(key, app, entries);
        return true;
    }

    let auth_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.auth.is_some()
    };
    if auth_open {
        handle_auth_key(key, app, entries);
        return true;
    }

    let label_open = {
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        overlay.tree_label.is_some()
    };
    if label_open {
        handle_tree_label_key(key, app, worker);
        return true;
    }
    false
}
