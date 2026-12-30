//! Task G10 (upstream P1-11): the action ids missing from pir's keybinding
//! registries — `app.thinking.save`, `app.message.copy`, the six
//! `app.models.*` selector actions, the seven `app.tree.filter.*` modes and
//! the three `tui.altScreen.*` prompt-navigation ids — registered with
//! upstream-verbatim defaults (`core/keybindings.ts:37-197`).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use pir::config::keybindings::{
    default_keybinding_definitions, default_keys_for, is_valid_chord, use_windows_keybindings,
};
use pir::tui::keybindings::{Keybindings, TuiAction};

/// Every chord in the G10 registry must parse with the shared key parser.
#[test]
fn g10_default_chords_all_parse() {
    for definition in default_keybinding_definitions() {
        assert!(
            !definition.default_keys.is_empty(),
            "{} must define at least one default chord",
            definition.id
        );
        for chord in &definition.default_keys {
            assert!(
                is_valid_chord(chord),
                "{} default chord {chord:?} must parse",
                definition.id
            );
        }
    }
}

/// The registry carries the upstream ids pir's TuiAction does not mirror:
/// the 18 G10 additions plus the two tree label ids wired through
/// `app.tree.editLabel` / `app.tree.toggleLabelTimestamp`.
#[test]
fn g10_registry_has_the_missing_upstream_ids() {
    let ids: Vec<&str> = default_keybinding_definitions()
        .iter()
        .map(|definition| definition.id)
        .collect();
    let expected: &[&str] = &[
        "app.editor.external",
        "app.message.dequeue",
        "app.thinking.save",
        "app.message.copy",
        "app.models.save",
        "app.tree.editLabel",
        "app.tree.toggleLabelTimestamp",
        "app.tree.foldOrUp",
        "app.tree.unfoldOrDown",
        "app.models.enableAll",
        "app.models.clearAll",
        "app.models.toggleProvider",
        "app.models.reorderUp",
        "app.models.reorderDown",
        "app.tree.filter.default",
        "app.tree.filter.noTools",
        "app.tree.filter.userOnly",
        "app.tree.filter.labeledOnly",
        "app.tree.filter.all",
        "app.tree.filter.cycleForward",
        "app.tree.filter.cycleBackward",
        "tui.altScreen.previousPrompt",
        "tui.altScreen.nextPrompt",
        "tui.altScreen.search",
    ];
    assert_eq!(ids.len(), expected.len());
    for id in expected {
        assert!(ids.contains(id), "missing action id {id}");
    }
}

/// Platform-independent defaults are verbatim from upstream
/// `core/keybindings.ts`; the `tui.altScreen.*` ids follow the
/// `windowsKeybindings` branch (keybindings.ts:186-196).
#[test]
fn g10_defaults_match_upstream_verbatim() {
    let expect = |id: &str| -> Vec<String> {
        default_keys_for(id).unwrap_or_else(|| panic!("{id} must be registered"))
    };
    assert_eq!(expect("app.thinking.save"), vec!["ctrl+s"]);
    assert_eq!(expect("app.message.copy"), vec!["ctrl+x"]);
    assert_eq!(expect("app.models.save"), vec!["ctrl+s"]);
    assert_eq!(expect("app.tree.editLabel"), vec!["shift+l"]);
    assert_eq!(expect("app.tree.toggleLabelTimestamp"), vec!["shift+t"]);
    assert_eq!(expect("app.models.enableAll"), vec!["ctrl+a"]);
    assert_eq!(expect("app.models.clearAll"), vec!["ctrl+x"]);
    assert_eq!(expect("app.models.toggleProvider"), vec!["ctrl+p"]);
    assert_eq!(expect("app.models.reorderUp"), vec!["alt+up"]);
    assert_eq!(expect("app.models.reorderDown"), vec!["alt+down"]);
    assert_eq!(expect("app.tree.filter.default"), vec!["ctrl+d"]);
    assert_eq!(expect("app.tree.filter.noTools"), vec!["ctrl+t"]);
    assert_eq!(expect("app.tree.filter.userOnly"), vec!["ctrl+u"]);
    assert_eq!(expect("app.tree.filter.labeledOnly"), vec!["ctrl+l"]);
    assert_eq!(expect("app.tree.filter.all"), vec!["ctrl+a"]);
    assert_eq!(expect("app.tree.filter.cycleForward"), vec!["ctrl+o"]);
    assert_eq!(
        expect("app.tree.filter.cycleBackward"),
        vec!["shift+ctrl+o"]
    );
    let windows = use_windows_keybindings();
    if windows {
        assert_eq!(expect("tui.altScreen.previousPrompt"), vec!["ctrl+up"]);
        assert_eq!(expect("tui.altScreen.nextPrompt"), vec!["ctrl+down"]);
        assert_eq!(expect("tui.altScreen.search"), vec!["ctrl+f"]);
    } else {
        assert_eq!(
            expect("tui.altScreen.previousPrompt"),
            vec!["ctrl+shift+up", "ctrl+up"]
        );
        assert_eq!(
            expect("tui.altScreen.nextPrompt"),
            vec!["ctrl+shift+down", "ctrl+down"]
        );
        assert_eq!(expect("tui.altScreen.search"), vec!["ctrl+shift+f"]);
    }
}

/// Unknown ids resolve to `None`.
#[test]
fn g10_default_keys_for_unknown_id_is_none() {
    assert!(default_keys_for("app.nonexistent").is_none());
    assert!(default_keys_for("tui.input.submit").is_none());
}

/// The wireable G10 action (`app.message.copy`) is bound to ctrl+x in the
/// TUI keybinding map and dispatches through `TuiAction::CopyMessage`.
#[test]
fn g10_copy_message_binding_matches_ctrl_x() {
    let kb = Keybindings::new();
    let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    };
    assert!(kb.matches(
        TuiAction::CopyMessage,
        &key(KeyCode::Char('x'), KeyModifiers::CONTROL)
    ));
    // Unmodified x must not trigger the copy.
    assert!(!kb.matches(
        TuiAction::CopyMessage,
        &key(KeyCode::Char('x'), KeyModifiers::NONE)
    ));
}

// ---------------------------------------------------------------------------
// Phase 2d: the windowed-list surfaces resolve their keys through the ids
//
// The pager, the settings menu, the `/resume` session picker and the missing-
// cwd prompt are all lists: each drives the REAL routing helper its handler
// uses, so a `tui.select.*` / `tui.altScreen.*` override moves the keys in the
// live surface too.
// ---------------------------------------------------------------------------

use pir::tui::keybindings::{parse_key, SelectKey};
use pir::tui::session_cwd::{missing_cwd_prompt_step_with, MissingCwdChoice, MissingCwdPromptStep};
use pir::tui::session_pick::{session_picker_key, SessionPickerKey};
use pir::tui::settings_menu::MenuKey;
use pir::tui::terminal::{settings_menu_key, tool_pager_key_data, SessionsKeyAction};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    }
}

fn event(chord: &str) -> KeyEvent {
    let combo = parse_key(chord).unwrap_or_else(|| panic!("chord {chord:?} must parse"));
    let mut modifiers = KeyModifiers::NONE;
    if combo.ctrl {
        modifiers |= KeyModifiers::CONTROL;
    }
    if combo.alt {
        modifiers |= KeyModifiers::ALT;
    }
    if combo.shift {
        modifiers |= KeyModifiers::SHIFT;
    }
    key(combo.code, modifiers)
}

fn with_settings(value: serde_json::Value) -> Keybindings {
    Keybindings::from_settings(Some(&value)).expect("settings must be an object")
}

/// The tool-output pager scrolls from the `tui.select.*` ids and jumps from
/// the `tui.altScreen.top`/`bottom` ids; overrides move all of them.
#[test]
fn tool_pager_keys_follow_the_select_and_alt_screen_ids() {
    let kb = Keybindings::new();
    assert_eq!(
        tool_pager_key_data(&kb, &event("up")),
        Some("\u{1b}[A".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("down")),
        Some("\u{1b}[B".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("pageup")),
        Some("\u{1b}[5~".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("pagedown")),
        Some("\u{1b}[6~".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("escape")),
        Some("\u{1b}".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("ctrl+home")),
        Some("\u{1b}[H".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("ctrl+end")),
        Some("\u{1b}[F".to_string())
    );
    // The vim aliases are extras next to the ids.
    assert_eq!(tool_pager_key_data(&kb, &event("j")), Some("j".to_string()));
    assert_eq!(tool_pager_key_data(&kb, &event("q")), Some("q".to_string()));
    // Enter is not a pager key (nothing to confirm).
    assert_eq!(tool_pager_key_data(&kb, &event("enter")), None);

    let kb = with_settings(serde_json::json!({
        "tui.select.up": "f1",
        "tui.select.pageDown": "f2",
        "tui.select.cancel": "f3",
        "tui.altScreen.top": "f4",
        "tui.altScreen.bottom": "f5"
    }));
    assert_eq!(
        tool_pager_key_data(&kb, &event("f1")),
        Some("\u{1b}[A".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("f2")),
        Some("\u{1b}[6~".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("f3")),
        Some("\u{1b}".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("f4")),
        Some("\u{1b}[H".to_string())
    );
    assert_eq!(
        tool_pager_key_data(&kb, &event("f5")),
        Some("\u{1b}[F".to_string())
    );
    // The replaced defaults no longer scroll or close.
    assert_eq!(tool_pager_key_data(&kb, &event("up")), None);
    assert_eq!(tool_pager_key_data(&kb, &event("escape")), None);
    assert_eq!(tool_pager_key_data(&kb, &event("ctrl+home")), None);
}

/// The settings menu navigates from the `tui.select.*` ids; an override moves
/// the navigation and the confirm key.
#[test]
fn settings_menu_keys_follow_the_select_ids() {
    let kb = Keybindings::new();
    assert_eq!(settings_menu_key(&kb, &event("up")), Some(MenuKey::Up));
    assert_eq!(settings_menu_key(&kb, &event("down")), Some(MenuKey::Down));
    assert_eq!(
        settings_menu_key(&kb, &event("pageup")),
        Some(MenuKey::PageUp)
    );
    assert_eq!(
        settings_menu_key(&kb, &event("pagedown")),
        Some(MenuKey::PageDown)
    );
    assert_eq!(
        settings_menu_key(&kb, &event("enter")),
        Some(MenuKey::Enter)
    );
    assert_eq!(settings_menu_key(&kb, &event("escape")), Some(MenuKey::Esc));
    // ←/→ cycle a row's value and plain characters type-to-search.
    assert_eq!(settings_menu_key(&kb, &event("left")), Some(MenuKey::Left));
    assert_eq!(
        settings_menu_key(&kb, &event("right")),
        Some(MenuKey::Right)
    );
    assert_eq!(
        settings_menu_key(&kb, &event("t")),
        Some(MenuKey::Char('t'))
    );

    let kb = with_settings(serde_json::json!({
        "tui.select.down": "f1",
        "tui.select.confirm": "f2",
        "tui.select.cancel": "f3"
    }));
    assert_eq!(settings_menu_key(&kb, &event("f1")), Some(MenuKey::Down));
    assert_eq!(settings_menu_key(&kb, &event("down")), None);
    assert_eq!(settings_menu_key(&kb, &event("f2")), Some(MenuKey::Enter));
    assert_eq!(settings_menu_key(&kb, &event("enter")), None);
    assert_eq!(settings_menu_key(&kb, &event("f3")), Some(MenuKey::Esc));
    assert_eq!(settings_menu_key(&kb, &event("escape")), None);
}

/// The `/resume` session picker: selection ids, the `app.session.*` selector
/// ids, and the picker-only scope toggle — all override-aware.
#[test]
fn session_picker_keys_follow_the_ids() {
    let kb = Keybindings::new();
    assert_eq!(session_picker_key(&kb, &event("up")), SessionPickerKey::Up);
    assert_eq!(
        session_picker_key(&kb, &event("down")),
        SessionPickerKey::Down
    );
    assert_eq!(
        session_picker_key(&kb, &event("pageup")),
        SessionPickerKey::PageUp
    );
    assert_eq!(
        session_picker_key(&kb, &event("pagedown")),
        SessionPickerKey::PageDown
    );
    assert_eq!(
        session_picker_key(&kb, &event("enter")),
        SessionPickerKey::Confirm
    );
    assert_eq!(
        session_picker_key(&kb, &event("escape")),
        SessionPickerKey::Cancel
    );
    assert_eq!(
        session_picker_key(&kb, &event("ctrl+c")),
        SessionPickerKey::Cancel
    );
    assert_eq!(
        session_picker_key(&kb, &event("tab")),
        SessionPickerKey::Scope
    );
    assert_eq!(
        session_picker_key(&kb, &event("x")),
        SessionPickerKey::Char('x')
    );
    assert_eq!(
        session_picker_key(&kb, &event("backspace")),
        SessionPickerKey::Backspace
    );
    let expected: &[(&str, SessionsKeyAction)] = &[
        ("ctrl+s", SessionsKeyAction::ToggleSort),
        ("ctrl+n", SessionsKeyAction::ToggleNamedFilter),
        ("ctrl+p", SessionsKeyAction::TogglePath),
        ("ctrl+r", SessionsKeyAction::Rename),
        ("ctrl+d", SessionsKeyAction::Delete),
        ("ctrl+backspace", SessionsKeyAction::DeleteNoninvasive),
    ];
    for (chord, action) in expected {
        assert_eq!(
            session_picker_key(&kb, &event(chord)),
            SessionPickerKey::Manage(*action),
            "{chord} must dispatch {action:?}"
        );
    }

    let kb = with_settings(serde_json::json!({
        "tui.select.confirm": "f1",
        "tui.select.down": "f2",
        "app.session.toggleSort": "f3"
    }));
    assert_eq!(
        session_picker_key(&kb, &event("f1")),
        SessionPickerKey::Confirm
    );
    assert_eq!(
        session_picker_key(&kb, &event("enter")),
        SessionPickerKey::Ignore
    );
    assert_eq!(
        session_picker_key(&kb, &event("f2")),
        SessionPickerKey::Down
    );
    assert_eq!(
        session_picker_key(&kb, &event("down")),
        SessionPickerKey::Ignore
    );
    assert_eq!(
        session_picker_key(&kb, &event("f3")),
        SessionPickerKey::Manage(SessionsKeyAction::ToggleSort)
    );
    assert_eq!(
        session_picker_key(&kb, &event("ctrl+s")),
        SessionPickerKey::Ignore
    );
}

/// The missing-cwd prompt (Continue/Fork/Cancel) resolves from the selection
/// ids; a rebind moves the confirm key and stops Enter from choosing.
#[test]
fn missing_cwd_prompt_keys_follow_the_select_ids() {
    let kb = Keybindings::new();
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("enter"), 0, 3),
        MissingCwdPromptStep::Choose(MissingCwdChoice::Continue)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("enter"), 1, 3),
        MissingCwdPromptStep::Choose(MissingCwdChoice::Fork)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("down"), 0, 3),
        MissingCwdPromptStep::Move(1)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("up"), 2, 3),
        MissingCwdPromptStep::Move(1)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("escape"), 0, 3),
        MissingCwdPromptStep::Choose(MissingCwdChoice::Cancel)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("ctrl+c"), 0, 3),
        MissingCwdPromptStep::Choose(MissingCwdChoice::Cancel)
    );

    let kb = with_settings(serde_json::json!({
        "tui.select.confirm": "f1",
        "tui.select.up": "f2"
    }));
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("f1"), 1, 3),
        MissingCwdPromptStep::Choose(MissingCwdChoice::Fork)
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("f2"), 2, 3),
        MissingCwdPromptStep::Move(1)
    );
    // The replaced defaults answer nothing: Enter belongs to the editor's
    // submit id in this focus, and `up` to no binding at all.
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("enter"), 1, 3),
        MissingCwdPromptStep::Ignore
    );
    assert_eq!(
        missing_cwd_prompt_step_with(&kb, &event("up"), 1, 3),
        MissingCwdPromptStep::Ignore
    );
}

/// `SelectKey::from_id` is the inverse of `SelectKey::id`, so a dispatch site
/// matching on the enum can always name the id it resolved.
#[test]
fn select_key_ids_round_trip() {
    for action in [
        SelectKey::Up,
        SelectKey::Down,
        SelectKey::PageUp,
        SelectKey::PageDown,
        SelectKey::Confirm,
        SelectKey::Cancel,
    ] {
        assert_eq!(SelectKey::from_id(action.id()), Some(action));
    }
    assert_eq!(SelectKey::from_id("tui.input.submit"), None);
}
