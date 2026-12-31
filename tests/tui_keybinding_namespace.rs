//! `tui.*` namespace alignment (upstream `packages/tui/src/keybindings.ts`):
//! the registry only carries ids pir's TUI owns a behavior for, defaults are
//! upstream-verbatim, settings overrides under the canonical ids resolve onto
//! the wired [`TuiAction`]s, and the mapped action defaults stay equivalent to
//! the previously hardcoded behavior (tests/suites/tui_units.rs contract).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use pir::tui::keybindings::{
    parse_key, tui_default_keys_for, tui_keybinding_definition, DiagnosticKind, Keybindings,
    ResolveSource, TuiAction, KEYMAP_DEFINITIONS, TUI_KEYBINDING_DEFINITIONS,
};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    }
}

/// The upstream-verbatim expectations (id, default chords, description) for
/// the registered subset — transcribed from `TUI_KEYBINDINGS`
/// (`packages/tui/src/keybindings.ts:71-210`).
const EXPECTED: &[(&str, &[&str], &str)] = &[
    ("tui.editor.cursorUp", &["up"], "Move cursor up"),
    ("tui.editor.cursorDown", &["down"], "Move cursor down"),
    (
        "tui.editor.historyPrevious",
        &[],
        "Select previous prompt history entry",
    ),
    (
        "tui.editor.historyNext",
        &[],
        "Select next prompt history entry",
    ),
    (
        "tui.editor.cursorLeft",
        &["left", "ctrl+b"],
        "Move cursor left",
    ),
    (
        "tui.editor.cursorRight",
        &["right", "ctrl+f"],
        "Move cursor right",
    ),
    (
        "tui.editor.cursorWordLeft",
        &["alt+left", "ctrl+left", "alt+b"],
        "Move cursor word left",
    ),
    (
        "tui.editor.cursorWordRight",
        &["alt+right", "ctrl+right", "alt+f"],
        "Move cursor word right",
    ),
    (
        "tui.editor.cursorLineStart",
        &["home", "ctrl+a"],
        "Move to line start",
    ),
    (
        "tui.editor.cursorLineEnd",
        &["end", "ctrl+e"],
        "Move to line end",
    ),
    (
        "tui.editor.jumpForward",
        &["ctrl+]"],
        "Jump forward to character",
    ),
    (
        "tui.editor.jumpBackward",
        &["ctrl+alt+]"],
        "Jump backward to character",
    ),
    (
        "tui.editor.deleteCharBackward",
        &["backspace"],
        "Delete character backward",
    ),
    (
        "tui.editor.deleteCharForward",
        &["delete", "ctrl+d"],
        "Delete character forward",
    ),
    (
        "tui.editor.deleteWordBackward",
        &["ctrl+w", "alt+backspace"],
        "Delete word backward",
    ),
    (
        "tui.editor.deleteWordForward",
        &["alt+d", "alt+delete"],
        "Delete word forward",
    ),
    (
        "tui.editor.deleteToLineStart",
        &["ctrl+u"],
        "Delete to line start",
    ),
    (
        "tui.editor.deleteToLineEnd",
        &["ctrl+k"],
        "Delete to line end",
    ),
    // pir's editor owns the kill-ring/undo/page behavior (editor kill-ring),
    // so these upstream ids are registered like upstream.
    ("tui.editor.yank", &["ctrl+y"], "Yank"),
    ("tui.editor.yankPop", &["alt+y"], "Yank pop"),
    ("tui.editor.undo", &["ctrl+-"], "Undo"),
    ("tui.editor.pageUp", &["pageUp", "ctrl+pageUp"], "Page up"),
    (
        "tui.editor.pageDown",
        &["pageDown", "ctrl+pageDown"],
        "Page down",
    ),
    (
        "tui.input.newLine",
        &["shift+enter", "ctrl+j"],
        "Insert newline",
    ),
    ("tui.input.submit", &["enter"], "Submit input"),
    ("tui.input.tab", &["tab"], "Tab / autocomplete"),
    ("tui.select.up", &["up"], "Move selection up"),
    ("tui.select.down", &["down"], "Move selection down"),
    ("tui.select.pageUp", &["pageUp"], "Selection page up"),
    ("tui.select.pageDown", &["pageDown"], "Selection page down"),
    ("tui.select.confirm", &["enter"], "Confirm selection"),
    (
        "tui.select.cancel",
        &["escape", "ctrl+c"],
        "Cancel selection",
    ),
];

/// Ids pir does NOT own a behavior for must stay out of the registry.
const NOT_REGISTERED: &[&str] = &[
    "tui.input.copy",
    "tui.altScreen.pageUp",
    "tui.altScreen.pageDown",
    "tui.altScreen.halfPageUp",
    "tui.altScreen.halfPageDown",
    "tui.altScreen.lineUp",
    "tui.altScreen.lineDown",
    "tui.altScreen.previousPrompt",
    "tui.altScreen.nextPrompt",
    "tui.altScreen.search",
    "tui.altScreen.searchNext",
    "tui.altScreen.searchPrevious",
    "tui.altScreen.searchClose",
    "tui.altScreen.top",
    "tui.altScreen.bottom",
];

#[test]
fn registry_matches_upstream_ids_defaults_and_descriptions() {
    let definitions = TUI_KEYBINDING_DEFINITIONS;
    assert_eq!(definitions.len(), EXPECTED.len());
    for (definition, (id, default_keys, description)) in definitions.iter().zip(EXPECTED) {
        assert_eq!(definition.id, *id);
        assert_eq!(definition.default_keys, *default_keys);
        assert_eq!(definition.description, *description);
        assert_eq!(
            tui_default_keys_for(id)
                .unwrap_or_else(|| panic!("{id} must resolve"))
                .len(),
            default_keys.len()
        );
    }
}

#[test]
fn unowned_upstream_ids_are_not_registered() {
    for id in NOT_REGISTERED {
        assert!(
            tui_keybinding_definition(id).is_none(),
            "{id} must not be registered"
        );
        assert!(tui_default_keys_for(id).is_none());
    }
}

#[test]
fn registry_default_chords_all_parse() {
    for definition in TUI_KEYBINDING_DEFINITIONS {
        for chord in definition.default_keys {
            assert!(
                parse_key(chord).is_some(),
                "{} default chord {chord:?} must parse",
                definition.id
            );
        }
    }
}

/// The canonical id → action mapping is exactly these seven.
#[test]
fn canonical_id_mapping_covers_the_wired_actions() {
    let expected: &[(&str, TuiAction)] = &[
        ("tui.input.submit", TuiAction::Submit),
        ("tui.input.newLine", TuiAction::Newline),
        ("tui.input.tab", TuiAction::AutocompleteAccept),
        ("tui.select.up", TuiAction::AutocompleteUp),
        ("tui.select.down", TuiAction::AutocompleteDown),
        ("tui.editor.historyPrevious", TuiAction::HistoryPrevious),
        ("tui.editor.historyNext", TuiAction::HistoryNext),
    ];
    for (id, action) in expected {
        assert_eq!(action.upstream_id(), Some(*id));
        assert_eq!(TuiAction::from_upstream_id(id), Some(*action));
    }
    // Pir-specific / app-level actions have no tui.* id.
    for action in [
        TuiAction::Abort,
        TuiAction::Clear,
        TuiAction::Exit,
        TuiAction::Paste,
    ] {
        assert!(action.upstream_id().is_none());
        assert!(TuiAction::from_upstream_id(action.name()).is_none());
    }
}

/// Dispatch equivalence: with no settings, every mapped action matches exactly
/// its canonical id's upstream default chords (and pir keeps `alt+up`/`alt+down`
/// history defaults on the action layer, where upstream's id default is empty).
#[test]
fn default_dispatch_equivalent_to_upstream_id_defaults() {
    let kb = Keybindings::new();
    let wired: [(&str, TuiAction); 5] = [
        ("tui.input.submit", TuiAction::Submit),
        ("tui.input.newLine", TuiAction::Newline),
        ("tui.input.tab", TuiAction::AutocompleteAccept),
        ("tui.select.up", TuiAction::AutocompleteUp),
        ("tui.select.down", TuiAction::AutocompleteDown),
    ];
    for (id, action) in wired {
        let chords = tui_default_keys_for(id).expect("registered id");
        assert!(
            !chords.is_empty(),
            "{id} must contribute non-empty live defaults"
        );
        for chord in chords {
            let combo = parse_key(&chord).expect("parses");
            let event = key(combo.code, modifiers_of(&combo));
            assert!(
                kb.matches(action, &event),
                "{id}: {action:?} must match default chord {chord:?}"
            );
        }
    }
    // The id-keyed view of a default map resolves the registry defaults too.
    let event = key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(kb.matches_id("tui.select.confirm", &event));
    assert!(kb.matches_id("tui.input.submit", &event));
    assert!(kb.matches_id("tui.select.cancel", &key(KeyCode::Esc, KeyModifiers::NONE)));
    // History is a real editor binding in the unified registry (alt+up/down);
    // `app.message.dequeue` moved to alt+q so the two no longer collide.
    assert!(kb
        .keys_for_id("tui.editor.historyPrevious")
        .is_some_and(|combos| !combos.is_empty()));
    assert!(kb.matches_id(
        "tui.editor.historyPrevious",
        &key(KeyCode::Up, KeyModifiers::ALT)
    ));
}

#[test]
fn settings_overrides_under_tui_ids_apply_to_wired_actions() {
    let settings = serde_json::json!({
        "tui.input.submit": "ctrl+n",
        "tui.input.newLine": "ctrl+m",
        "tui.input.tab": "ctrl+i",
        "tui.select.up": "ctrl+e",
        "tui.select.down": "ctrl+y",
        "tui.editor.historyPrevious": "ctrl+r"
    });
    let kb = Keybindings::from_settings(Some(&settings)).expect("valid object");
    assert!(kb.matches(
        TuiAction::Submit,
        &key(KeyCode::Char('n'), KeyModifiers::CONTROL)
    ));
    assert!(!kb.matches(TuiAction::Submit, &key(KeyCode::Enter, KeyModifiers::NONE)));
    assert!(kb.matches(
        TuiAction::Newline,
        &key(KeyCode::Char('m'), KeyModifiers::CONTROL)
    ));
    assert!(kb.matches(
        TuiAction::AutocompleteAccept,
        &key(KeyCode::Char('i'), KeyModifiers::CONTROL)
    ));
    assert!(kb.matches(
        TuiAction::AutocompleteUp,
        &key(KeyCode::Char('e'), KeyModifiers::CONTROL)
    ));
    assert!(kb.matches(
        TuiAction::AutocompleteDown,
        &key(KeyCode::Char('y'), KeyModifiers::CONTROL)
    ));
    assert!(kb.matches(
        TuiAction::HistoryPrevious,
        &key(KeyCode::Char('r'), KeyModifiers::CONTROL)
    ));
    // The id-keyed view carries the same override.
    assert!(kb.matches_id(
        "tui.input.submit",
        &key(KeyCode::Char('n'), KeyModifiers::CONTROL)
    ));
}

/// The canonical `tui.*` id wins over the legacy camelCase name when both are
/// present, regardless of entry order.
#[test]
fn canonical_id_wins_over_legacy_name() {
    for settings in [
        serde_json::json!({ "submit": "ctrl+o", "tui.input.submit": "ctrl+n" }),
        serde_json::json!({ "tui.input.submit": "ctrl+n", "submit": "ctrl+o" }),
    ] {
        let kb = Keybindings::from_settings(Some(&settings)).expect("valid object");
        assert!(kb.matches(
            TuiAction::Submit,
            &key(KeyCode::Char('n'), KeyModifiers::CONTROL)
        ));
        assert!(!kb.matches(
            TuiAction::Submit,
            &key(KeyCode::Char('o'), KeyModifiers::CONTROL)
        ));
    }
}

/// Overrides under ids pir does not own a behavior for are ignored; overrides
/// under registered ids without a wired action are still queryable per id.
#[test]
fn unowned_ids_ignored_and_unwired_ids_queryable_per_id() {
    let settings = serde_json::json!({
        "tui.editor.yank": "ctrl+y",
        "tui.altScreen.top": "ctrl+home",
        "tui.editor.cursorLeft": "ctrl+q",
        "tui.select.confirm": "ctrl+enter"
    });
    let kb = Keybindings::from_settings(Some(&settings)).expect("valid object");
    // yank IS registered now (pir owns the kill-ring behavior): the override
    // is stored per id on top of the upstream default.
    assert!(tui_keybinding_definition("tui.editor.yank").is_some());
    assert!(kb.matches_id(
        "tui.editor.yank",
        &key(KeyCode::Char('y'), KeyModifiers::CONTROL)
    ));
    // The alt-screen viewport family is part of the unified registry now.
    assert!(kb
        .keys_for_id("tui.altScreen.top")
        .is_some_and(|combos| !combos.is_empty()));
    // Registered but unwired: stored per id, no action is disturbed.
    let ctrl_q = key(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(kb.matches_id("tui.editor.cursorLeft", &ctrl_q));
    assert!(!kb.matches_id(
        "tui.editor.cursorLeft",
        &key(KeyCode::Left, KeyModifiers::NONE)
    ));
    assert!(kb.matches_id(
        "tui.select.confirm",
        &key(KeyCode::Enter, KeyModifiers::CONTROL)
    ));
    for action in TuiAction::all() {
        // On Windows FollowUp's upstream default IS ctrl+q, so it is bound
        // by default and the per-id override does not disturb it.
        if pir::config::keybindings::use_windows_keybindings() && *action == TuiAction::FollowUp {
            continue;
        }
        assert!(
            !kb.matches(*action, &ctrl_q),
            "{} must stay unbound",
            action.name()
        );
    }
}

/// Every id the schema publishes must accept a settings override. This is the
/// acceptance contract between `KEYMAP_DEFINITIONS`, `/keys` and the loader:
/// the loader used to gate on three frozen legacy tables, so canonical ids
/// such as `tui.autocomplete.close` were advertised and silently ignored.
#[test]
fn every_registry_id_accepts_a_settings_override() {
    for definition in KEYMAP_DEFINITIONS {
        let mut settings = serde_json::Map::new();
        settings.insert(
            definition.id.to_owned(),
            serde_json::Value::String("f1".to_owned()),
        );
        let kb = Keybindings::from_settings(Some(&serde_json::Value::Object(settings)))
            .expect("valid object");
        let binding = kb
            .keymap_binding(definition.id)
            .unwrap_or_else(|| panic!("`{}` must resolve", definition.id));
        assert_eq!(
            binding.source,
            ResolveSource::User,
            "`{}` must accept a settings override",
            definition.id
        );
        assert_eq!(
            binding.chords.len(),
            1,
            "`{}` must keep the single override chord",
            definition.id
        );
        assert_eq!(
            binding.chords[0].canonical_text(),
            "f1",
            "`{}` must resolve the override chord `f1`",
            definition.id
        );
    }
}

/// The settings/file loader must accept exactly the shared grammar (the one
/// the schema, plugin registration and event matching use). These spellings
/// used to be filtered out by the second `parse_key` grammar.
#[test]
fn settings_accept_the_shared_chord_grammar() {
    for (spec, expected) in [
        ("pgup", "pageup"),
        ("+", "+"),
        ("ctrl++", "ctrl++"),
        ("PageUp", "pageup"),
        ("return", "enter"),
    ] {
        let settings = serde_json::json!({ "tui.editor.pageUp": spec });
        let kb = Keybindings::from_settings(Some(&settings)).expect("valid object");
        assert_eq!(
            kb.key_text_for("tui.editor.pageUp"),
            expected,
            "`{spec}` must survive the settings loader"
        );
    }
}

/// Camel-case aliases resolve for ids that have no `TuiAction` (select,
/// cursor, …), and the canonical id still wins when both are present.
#[test]
fn legacy_aliases_accept_overrides_and_canonical_wins() {
    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "selectCancel": "f1",
        "cursorUp": "f2",
        "tui.editor.cursorUp": "f3"
    })))
    .expect("valid object");
    assert_eq!(kb.key_text_for("tui.select.cancel"), "f1");
    assert_eq!(kb.key_text_for("tui.editor.cursorUp"), "f3");
}

/// A display-only id (no TUI handler) resolves its override but reports why it
/// cannot work instead of dropping the entry silently.
#[test]
fn display_only_override_is_diagnosed() {
    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "tui.input.copy": "f1"
    })))
    .expect("valid object");
    assert_eq!(
        kb.keymap_binding("tui.input.copy").map(|b| b.source),
        Some(ResolveSource::User)
    );
    assert!(
        kb.diagnostics().iter().any(
            |diagnostic| diagnostic.kind == DiagnosticKind::UnsupportedId
                && diagnostic.id.as_deref() == Some("tui.input.copy")
        ),
        "expected an unsupported-id diagnostic, got {:?}",
        kb.diagnostics()
    );
}

/// Load-time problems reach `/keys check` instead of disappearing before the
/// snapshot: an unknown id is diagnosed by the resolver, an invalid chord by
/// the shared parser.
#[test]
fn unknown_and_invalid_settings_entries_are_diagnosed() {
    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "tui.no.such.id": "f1",
        "tui.input.submit": "ctrl+ctrl+x"
    })))
    .expect("valid object");
    assert!(
        kb.diagnostics().iter().any(|diagnostic| {
            diagnostic.kind == DiagnosticKind::UnknownId
                && diagnostic.id.as_deref() == Some("tui.no.such.id")
        }),
        "unknown ids must be diagnosed: {:?}",
        kb.diagnostics()
    );
    assert!(
        kb.diagnostics().iter().any(|diagnostic| {
            diagnostic.kind == DiagnosticKind::InvalidChord
                && diagnostic.id.as_deref() == Some("tui.input.submit")
        }),
        "invalid chords must be diagnosed: {:?}",
        kb.diagnostics()
    );
    // A typo must not unbind the default.
    assert!(kb.matches(TuiAction::Submit, &key(KeyCode::Enter, KeyModifiers::NONE)));
}

/// Same key-sequence guarantee as the suites contract: with no settings and
/// with an untouched settings object, the previously hardcoded behavior holds
/// (submit=enter, newline=shift+enter, history=alt+up/down, …).
#[test]
fn previous_hardcoded_behavior_preserved() {
    for kb in [
        Keybindings::new(),
        Keybindings::from_settings(Some(&serde_json::json!({
            "submit": ["ctrl+enter", "enter"],
            "nonexistent": "f1"
        })))
        .expect("valid object"),
    ] {
        assert!(kb.matches(TuiAction::Submit, &key(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!kb.matches(TuiAction::Submit, &key(KeyCode::Enter, KeyModifiers::SHIFT)));
        assert!(kb.matches(
            TuiAction::Newline,
            &key(KeyCode::Enter, KeyModifiers::SHIFT)
        ));
        // `app.message.followUp` resolves to ctrl+q on Windows (upstream
        // windowsKeybindings), alt+enter elsewhere.
        if pir::config::keybindings::use_windows_keybindings() {
            assert!(kb.matches(
                TuiAction::FollowUp,
                &key(KeyCode::Char('q'), KeyModifiers::CONTROL)
            ));
        } else {
            assert!(kb.matches(TuiAction::FollowUp, &key(KeyCode::Enter, KeyModifiers::ALT)));
        }
        assert!(!kb.matches(TuiAction::Newline, &key(KeyCode::Enter, KeyModifiers::ALT)));
        assert!(kb.matches(TuiAction::Abort, &key(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(kb.matches(
            TuiAction::Clear,
            &key(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ));
        assert!(kb.matches(
            TuiAction::Exit,
            &key(KeyCode::Char('d'), KeyModifiers::CONTROL)
        ));
        assert!(kb.matches(
            TuiAction::ThinkingCycle,
            &key(KeyCode::Tab, KeyModifiers::SHIFT)
        ));
        assert!(kb.matches(
            TuiAction::ModelSelector,
            &key(KeyCode::Char('l'), KeyModifiers::CONTROL)
        ));
        assert!(kb.matches(
            TuiAction::HistoryPrevious,
            &key(KeyCode::Up, KeyModifiers::ALT)
        ));
        assert!(kb.matches(
            TuiAction::HistoryNext,
            &key(KeyCode::Down, KeyModifiers::ALT)
        ));
        // `app.clipboard.pasteImage` resolves to ["alt+v", "ctrl+v"] on
        // Windows (upstream windowsKeybindings, #11780), ctrl+v elsewhere.
        if pir::config::keybindings::use_windows_keybindings() {
            assert!(kb.matches(
                TuiAction::Paste,
                &key(KeyCode::Char('v'), KeyModifiers::ALT)
            ));
            assert!(kb.matches(
                TuiAction::Paste,
                &key(KeyCode::Char('v'), KeyModifiers::CONTROL)
            ));
        } else {
            assert!(kb.matches(
                TuiAction::Paste,
                &key(KeyCode::Char('v'), KeyModifiers::CONTROL)
            ));
        }
    }
}

/// The registry must not leak colliding default chords into the action-level
/// map: `ctrl+up`/`ctrl+down` bind no action (suites scroll-actions contract).
#[test]
fn registry_does_not_bind_scrolling_chords_to_actions() {
    let kb = Keybindings::new();
    let ctrl_up = key(KeyCode::Up, KeyModifiers::CONTROL);
    let ctrl_down = key(KeyCode::Down, KeyModifiers::CONTROL);
    for action in TuiAction::all() {
        assert!(
            !kb.matches(*action, &ctrl_up) && !kb.matches(*action, &ctrl_down),
            "{} unexpectedly bound to a scroll chord",
            action.name()
        );
    }
}

fn modifiers_of(combo: &pir::tui::keybindings::KeyCombo) -> KeyModifiers {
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
    modifiers
}

/// `alt+o` opens the tool-output pager, and the alias survives terminals that
/// swallow the alt chord (`ctrl+shift+o`). Both spellings resolve to the same
/// action; the settings key is `toolOutput`.
#[test]
fn the_tool_output_pager_is_bound_to_alt_o_and_its_alias() {
    let kb = Keybindings::new();
    for (code, modifiers, label) in [
        (KeyCode::Char('o'), KeyModifiers::ALT, "alt+o"),
        (
            KeyCode::Char('O'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
            "alt+O",
        ),
        (
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            "ctrl+shift+o",
        ),
        (
            KeyCode::Char('O'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            "ctrl+shift+O",
        ),
    ] {
        assert!(
            kb.matches(TuiAction::ToolOutput, &key(code, modifiers)),
            "{label} must open the pager"
        );
    }
    // It must not collide with Ctrl+O, which still expands the transcript.
    let ctrl_o = key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(kb.matches(TuiAction::ToolExpand, &ctrl_o));
    assert!(!kb.matches(TuiAction::ToolOutput, &ctrl_o));
    assert_eq!(TuiAction::ToolOutput.name(), "toolOutput");
}

// ---------------------------------------------------------------------------
// Phase 2d: scope-aware dispatch
//
// `handle_key` no longer walks a `matches` if-chain: it builds the active
// surface's scope chain, resolves ONE binding id and matches on it. These
// tests drive the REAL routing helpers (`editor_dispatch`,
// `dialog_key_from_event`) so a test cannot pass while the live path uses a
// different rule.
// ---------------------------------------------------------------------------

use pir::tui::keybindings::{BindingKind, KeyContext, KeyScope, SelectKey};
use pir::tui::terminal::{
    editor_dispatch, editor_key_binding, EDITOR_BINDING_IDS, EDITOR_PATH_DELEGATED_IDS,
};

/// [`key`] from a chord spec.
fn event_for(chord: &str) -> KeyEvent {
    let combo = parse_key(chord).unwrap_or_else(|| panic!("chord {chord:?} must parse"));
    key(combo.code, modifiers_of(&combo))
}

/// The editor dispatch table covers every registered id the editor path can
/// resolve — a registered editor/global chord can never lose its handler
/// silently — and every entry is a real registry id.
#[test]
fn the_editor_dispatch_table_covers_every_editor_and_global_id() {
    let mut missing: Vec<&str> = Vec::new();
    for definition in KEYMAP_DEFINITIONS {
        if definition.kind == BindingKind::DisplayOnly {
            continue;
        }
        let in_scope = definition
            .scopes
            .iter()
            .any(|scope| matches!(scope, KeyScope::Editor | KeyScope::Global));
        if !in_scope {
            continue;
        }
        if EDITOR_BINDING_IDS.contains(&definition.id)
            || EDITOR_PATH_DELEGATED_IDS.contains(&definition.id)
        {
            continue;
        }
        missing.push(definition.id);
    }
    assert!(
        missing.is_empty(),
        "editor-path ids without a dispatch arm: {missing:?}"
    );
    for id in EDITOR_BINDING_IDS
        .iter()
        .chain(EDITOR_PATH_DELEGATED_IDS.iter())
    {
        assert!(
            KEYMAP_DEFINITIONS
                .iter()
                .any(|definition| definition.id == *id),
            "{id} is not a registered keybinding id"
        );
    }
}

/// Every default chord of every editor/global id resolves back to its OWN id
/// through the scope-aware lookup and the dispatch helper `handle_key` uses.
#[test]
fn every_editor_default_chord_resolves_to_its_dispatch_id() {
    let kb = Keybindings::new();
    for definition in KEYMAP_DEFINITIONS {
        if definition.kind == BindingKind::DisplayOnly {
            continue;
        }
        let in_scope = definition
            .scopes
            .iter()
            .any(|scope| matches!(scope, KeyScope::Editor | KeyScope::Global));
        if !in_scope || EDITOR_PATH_DELEGATED_IDS.contains(&definition.id) {
            continue;
        }
        let chords = kb
            .keys_for_id(definition.id)
            .unwrap_or_else(|| panic!("{} must resolve", definition.id));
        for combo in chords {
            let event = key(combo.code, modifiers_of(&combo));
            assert_eq!(
                kb.lookup(KeyScope::Editor, &event),
                Some(definition.id),
                "{} must win for its own default chord",
                definition.id
            );
            assert_eq!(
                editor_dispatch(&kb, KeyContext::editor(), &event),
                Some(definition.id),
                "{} must dispatch through the editor table",
                definition.id
            );
        }
    }
}

/// The autocomplete popup sits ABOVE the editor: the same arrows and Enter
/// resolve to the generic selection ids there, while the editor keeps its own
/// meanings with the popup closed.
#[test]
fn the_autocomplete_chain_puts_the_select_ids_above_the_editor() {
    let kb = Keybindings::new();
    let popup = KeyContext::editor().with_autocomplete(true);
    assert_eq!(popup.lookup(&kb, &event_for("up")), Some("tui.select.up"));
    assert_eq!(
        popup.lookup(&kb, &event_for("down")),
        Some("tui.select.down")
    );
    assert_eq!(
        popup.lookup(&kb, &event_for("enter")),
        Some("tui.select.confirm")
    );
    assert_eq!(
        popup.lookup(&kb, &event_for("escape")),
        Some("tui.autocomplete.close")
    );
    assert_eq!(popup.lookup(&kb, &event_for("tab")), Some("tui.input.tab"));
    // Closed popup: the editor's own ids.
    assert_eq!(
        editor_key_binding(&kb, &event_for("up")),
        Some("tui.editor.cursorUp")
    );
    assert_eq!(
        editor_key_binding(&kb, &event_for("enter")),
        Some("tui.input.submit")
    );
    assert_eq!(
        editor_key_binding(&kb, &event_for("escape")),
        Some("app.interrupt")
    );
}

/// Dialog Enter resolves to `tui.select.confirm`; rebinding that id really
/// moves the list confirm (a text dialog keeps its own Enter-submit).
#[test]
fn dialog_enter_resolves_to_select_confirm_and_a_rebind_moves_it() {
    use pir::tui::dialogs::{dialog_key_from_event, DialogKey};

    let dialog_chain = KeyContext::editor().with_dialog(true).scope_chain();
    let kb = Keybindings::new();
    let enter = event_for("enter");
    assert_eq!(
        kb.lookup_chain(dialog_chain, &enter),
        Some("tui.select.confirm")
    );
    assert_eq!(
        kb.select_action(dialog_chain, &enter),
        Some(SelectKey::Confirm)
    );
    assert_eq!(
        dialog_key_from_event(&kb, &enter, true),
        Some(DialogKey::Enter)
    );
    assert_eq!(
        dialog_key_from_event(&kb, &event_for("escape"), true),
        Some(DialogKey::Esc)
    );
    assert_eq!(
        dialog_key_from_event(&kb, &event_for("ctrl+c"), true),
        Some(DialogKey::Esc)
    );

    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "tui.select.confirm": "ctrl+n"
    })))
    .expect("valid object");
    let ctrl_n = event_for("ctrl+n");
    assert_eq!(
        kb.lookup_chain(dialog_chain, &ctrl_n),
        Some("tui.select.confirm")
    );
    assert_eq!(
        dialog_key_from_event(&kb, &ctrl_n, true),
        Some(DialogKey::Enter)
    );
    // The replaced default no longer confirms a LIST body...
    assert_eq!(kb.select_action(dialog_chain, &enter), None);
    assert_eq!(dialog_key_from_event(&kb, &enter, true), None);
    // ...while a text dialog's editor keeps its Enter-submit, and the editor
    // itself still submits.
    assert_eq!(
        dialog_key_from_event(&kb, &enter, false),
        Some(DialogKey::Enter)
    );
    assert_eq!(
        editor_dispatch(&kb, KeyContext::editor(), &enter),
        Some("tui.input.submit")
    );
}

/// `ctrl+tab` / `ctrl+shift+tab` are the registered `app.session.nextTab` /
/// `prevTab` ids (BackTab normalizes to shift+tab), dispatched by the editor
/// path like every other binding.
#[test]
fn session_tab_chords_dispatch_the_tab_ids() {
    let kb = Keybindings::new();
    let next = key(KeyCode::Tab, KeyModifiers::CONTROL);
    let prev = key(KeyCode::Tab, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    let prev_backtab = key(KeyCode::BackTab, KeyModifiers::CONTROL);
    assert_eq!(editor_key_binding(&kb, &next), Some("app.session.nextTab"));
    assert_eq!(editor_key_binding(&kb, &prev), Some("app.session.prevTab"));
    // Terminals report ctrl+shift+tab as BackTab: the lenient pass still
    // resolves it to the same id.
    assert_eq!(
        editor_key_binding(&kb, &prev_backtab),
        Some("app.session.prevTab")
    );
    // Plain Tab stays the editor's completion key.
    assert_eq!(
        editor_key_binding(&kb, &key(KeyCode::Tab, KeyModifiers::NONE)),
        Some("tui.input.tab")
    );

    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "app.session.nextTab": "f7",
        "app.session.prevTab": "f8"
    })))
    .expect("valid object");
    assert_eq!(
        editor_key_binding(&kb, &key(KeyCode::F(7), KeyModifiers::NONE)),
        Some("app.session.nextTab")
    );
    assert_eq!(
        editor_key_binding(&kb, &key(KeyCode::F(8), KeyModifiers::NONE)),
        Some("app.session.prevTab")
    );
    assert_ne!(editor_key_binding(&kb, &next), Some("app.session.nextTab"));
}

/// `shift+backspace` / `shift+delete` are registered DEFAULTS of the delete
/// ids, not hardcoded aliases: rebinding the id moves both spellings.
#[test]
fn shift_delete_spellings_are_defaults_of_the_delete_ids() {
    let kb = Keybindings::new();
    assert!(kb.matches_id(
        "tui.editor.deleteCharBackward",
        &event_for("shift+backspace")
    ));
    assert!(kb.matches_id("tui.editor.deleteCharForward", &event_for("shift+delete")));
    let kb = Keybindings::from_settings(Some(&serde_json::json!({
        "tui.editor.deleteCharBackward": "f9",
        "tui.editor.deleteCharForward": "f10"
    })))
    .expect("valid object");
    assert_eq!(
        editor_key_binding(&kb, &key(KeyCode::F(9), KeyModifiers::NONE)),
        Some("tui.editor.deleteCharBackward")
    );
    assert!(!kb.matches_id(
        "tui.editor.deleteCharBackward",
        &event_for("shift+backspace")
    ));
    assert!(!kb.matches_id("tui.editor.deleteCharBackward", &event_for("backspace")));
    assert!(!kb.matches_id("tui.editor.deleteCharForward", &event_for("shift+delete")));
}
