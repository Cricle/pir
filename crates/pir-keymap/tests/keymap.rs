//! Registry, grammar, resolution and scope lookup.

use std::collections::{BTreeMap, BTreeSet};

use pir_keymap::{
    parse_chord, resolve, Contribution, KeyChord, KeyCode, KeyPlatform, KeyScope, KeymapSnapshot,
    ResolveInput, ResolveSource, UserEntry, UserLayer, KEYMAP_DEFINITIONS, LEGACY_ALIASES,
};

fn other_platform() -> KeyPlatform {
    KeyPlatform {
        native_windows: false,
        windows_keybindings: false,
        darwin: false,
    }
}

fn windows_platform() -> KeyPlatform {
    KeyPlatform {
        native_windows: true,
        windows_keybindings: true,
        darwin: false,
    }
}

fn user_layer(entries: &[(&str, &[&str])]) -> UserLayer {
    entries
        .iter()
        .map(|(name, specs)| {
            let chords = specs
                .iter()
                .map(|spec| parse_chord(spec).expect("test chord"))
                .collect();
            ((*name).to_owned(), UserEntry::Chords(chords))
        })
        .collect()
}

#[test]
fn settings_layer_parses_strings_arrays_and_unbind() {
    let value = serde_json::json!({
        "submit": "ctrl+y",
        "tui.input.newLine": ["alt+enter", "ctrl+j"],
        "app.clear": [],
        "unknown.id": "f9",
        "tui.editor.undo": ["definitely-not-a-key"]
    });
    let (layer, diagnostics) = pir_keymap::user_layer_from_value(&value);
    assert!(matches!(
        layer.get("submit"),
        Some(UserEntry::Chords(chords)) if chords == &vec![parse_chord("ctrl+y").unwrap()]
    ));
    assert!(matches!(
        layer.get("tui.input.newLine"),
        Some(UserEntry::Chords(chords)) if chords.len() == 2
    ));
    assert_eq!(layer.get("app.clear"), Some(&UserEntry::Unbound));
    assert!(layer.contains_key("unknown.id"));
    assert!(
        !layer.contains_key("tui.editor.undo"),
        "all-invalid non-empty keeps the default"
    );
    assert!(diagnostics
        .iter()
        .any(|diagnostic| diagnostic.id.as_deref() == Some("tui.editor.undo")));

    let output = resolve(ResolveInput {
        platform: other_platform(),
        user: &layer,
        contributions: &[],
    });
    assert!(output
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.id.as_deref() == Some("unknown.id")));
}

#[test]
fn chord_grammar_round_trips_and_normalizes_aliases() {
    let chord = parse_chord("Shift+Control+Return").expect("parsed");
    assert_eq!(chord.code, KeyCode::Enter);
    assert!(chord.ctrl && chord.shift && !chord.alt);
    assert_eq!(chord.canonical_text(), "ctrl+shift+enter");

    let chord = parse_chord("escape").expect("alias");
    assert_eq!(chord.code, KeyCode::Esc);
    assert_eq!(chord.canonical_text(), "esc");

    let plus = parse_chord("ctrl++").expect("literal plus");
    assert_eq!(plus.code, KeyCode::Char('+'));
    assert!(plus.ctrl);
    assert_eq!(plus.canonical_text(), "ctrl++");

    assert!(parse_chord("clear").is_err());
    assert!(parse_chord("ctrl+ctrl+k").is_err());
}

#[test]
fn backtab_and_space_have_portable_canonical_spellings() {
    let backtab: KeyChord = parse_chord("backtab").expect("backtab");
    let shift_tab: KeyChord = parse_chord("shift+tab").expect("shift+tab");
    // BackTab normalizes to tab+shift, so plugin ids/dedupe and matching agree.
    assert!(backtab.matches_exact(shift_tab));
    assert_eq!(backtab.normalized().canonical_text(), "shift+tab");
    assert_eq!(shift_tab.normalized().canonical_text(), "shift+tab");

    // `space` renders as a named key, not a bare space that `/keys <id>`
    // would trim away.
    let space = parse_chord("space").expect("space");
    assert_eq!(space.canonical_text(), "space");
    assert_eq!(
        parse_chord(&space.canonical_text()).expect("round trip"),
        space
    );
}

#[test]
fn exact_shift_wins_over_lenient_matching() {
    let plain = parse_chord("ctrl+o").expect("plain");
    let shifted = parse_chord("ctrl+shift+o").expect("shifted");
    assert!(!plain.matches_exact(shifted));
    assert!(plain.matches_lenient(shifted));

    let snapshot = KeymapSnapshot::build(1, other_platform(), &UserLayer::new(), &[]);
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, plain),
        Some("app.tools.expand")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, shifted),
        Some("app.tools.output")
    );
}

#[test]
fn registry_ids_are_unique_and_every_default_parses() {
    let mut ids = BTreeSet::new();
    for definition in KEYMAP_DEFINITIONS {
        assert!(ids.insert(definition.id), "duplicate id {}", definition.id);
        for platform in [other_platform(), windows_platform()] {
            for spec in definition.default_keys.resolve(platform) {
                assert!(
                    parse_chord(spec).is_ok(),
                    "{} has invalid default {spec}",
                    definition.id
                );
            }
        }
    }
    for (legacy, canonical) in LEGACY_ALIASES {
        assert!(
            KEYMAP_DEFINITIONS
                .iter()
                .any(|definition| definition.id == *canonical),
            "legacy {legacy} points at missing {canonical}"
        );
    }
}

#[test]
fn canonical_ids_beat_legacy_names() {
    let user: UserLayer = BTreeMap::from([
        (
            "clear".to_owned(),
            UserEntry::Chords(vec![parse_chord("f9").unwrap()]),
        ),
        (
            "app.clear".to_owned(),
            UserEntry::Chords(vec![parse_chord("f10").unwrap()]),
        ),
        (
            "submit".to_owned(),
            UserEntry::Chords(vec![parse_chord("f11").unwrap()]),
        ),
        (
            "tui.input.submit".to_owned(),
            UserEntry::Chords(vec![parse_chord("f12").unwrap()]),
        ),
    ]);
    let snapshot = KeymapSnapshot::build(1, other_platform(), &user, &[]);
    assert_eq!(
        snapshot.display("app.clear"),
        "f10",
        "canonical id wins over legacy `clear`"
    );
    assert_eq!(
        snapshot.display("tui.input.submit"),
        "f12",
        "canonical id wins over legacy `submit`"
    );
}

#[test]
fn scope_chain_resolves_confirm_before_editor_submit() {
    let snapshot = KeymapSnapshot::build(1, other_platform(), &UserLayer::new(), &[]);
    let enter = parse_chord("enter").unwrap();
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, enter),
        Some("tui.input.submit")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Dialog, enter),
        Some("tui.select.confirm")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::ModelSelector, enter),
        Some("tui.select.confirm")
    );
}

#[test]
fn explicit_unbind_removes_the_default() {
    let mut user = user_layer(&[]);
    user.insert("tui.input.submit".to_owned(), UserEntry::Unbound);
    let snapshot = KeymapSnapshot::build(1, other_platform(), &user, &[]);
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, parse_chord("enter").unwrap()),
        None
    );
    assert_eq!(snapshot.display("tui.input.submit"), "");
}

#[test]
fn user_chord_moves_the_action() {
    let user = user_layer(&[("tui.select.confirm", &["f2"])]);
    let snapshot = KeymapSnapshot::build(1, other_platform(), &user, &[]);
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Dialog, parse_chord("f2").unwrap()),
        Some("tui.select.confirm")
    );
    assert_ne!(
        snapshot.lookup_scope(KeyScope::Dialog, parse_chord("enter").unwrap()),
        Some("tui.select.confirm"),
        "the old enter chord no longer confirms"
    );
}

#[test]
fn same_scope_conflicts_report_a_winner() {
    let user = user_layer(&[("tui.select.up", &["enter"])]);
    let output = resolve(ResolveInput {
        platform: other_platform(),
        user: &user,
        contributions: &[],
    });
    assert!(
        output
            .conflicts
            .iter()
            .any(|conflict| conflict.chord == parse_chord("enter").unwrap()
                && conflict.winner == "tui.select.up"),
        "{:?}",
        output.conflicts
    );
    assert!(
        output
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("shadowed")),
        "{:?}",
        output.diagnostics
    );
}

#[test]
fn plugin_contribution_is_remappable_and_disableable() {
    let (contribution, diagnostics) = Contribution::parse(
        "plugin:test:deploy",
        "test",
        &["f9"],
        vec![KeyScope::Global],
        "Deploy",
    );
    assert!(diagnostics.is_empty());
    let snapshot = KeymapSnapshot::build(
        1,
        other_platform(),
        &UserLayer::new(),
        std::slice::from_ref(&contribution),
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Global, parse_chord("f9").unwrap()),
        Some("plugin:test:deploy")
    );

    let mut user = user_layer(&[]);
    user.insert(
        "plugin:test:deploy".to_owned(),
        UserEntry::Chords(vec![parse_chord("f10").unwrap()]),
    );
    let snapshot = KeymapSnapshot::build(
        1,
        other_platform(),
        &user,
        std::slice::from_ref(&contribution),
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Global, parse_chord("f10").unwrap()),
        Some("plugin:test:deploy")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Global, parse_chord("f9").unwrap()),
        None
    );

    let mut user = user_layer(&[]);
    user.insert("plugin:test:deploy".to_owned(), UserEntry::Unbound);
    let snapshot = KeymapSnapshot::build(1, other_platform(), &user, &[contribution]);
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Global, parse_chord("f9").unwrap()),
        None
    );
}

#[test]
fn default_conflicts_are_gone() {
    let snapshot = KeymapSnapshot::build(1, other_platform(), &UserLayer::new(), &[]);
    // alt+up is history; dequeue moved to alt+q.
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, parse_chord("alt+up").unwrap()),
        Some("tui.editor.historyPrevious")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, parse_chord("alt+q").unwrap()),
        Some("app.message.dequeue")
    );
    // Thinking selector keeps ctrl+shift+p; cycle-backward is alt+p.
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, parse_chord("ctrl+shift+p").unwrap()),
        Some("app.thinking.select")
    );
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Editor, parse_chord("alt+p").unwrap()),
        Some("app.model.cycleBackward")
    );
}

#[test]
fn every_user_facing_id_is_in_the_snapshot() {
    let snapshot = KeymapSnapshot::build(1, other_platform(), &UserLayer::new(), &[]);
    for definition in KEYMAP_DEFINITIONS {
        assert!(
            snapshot.binding(definition.id).is_some(),
            "{} missing from snapshot",
            definition.id
        );
    }
    assert_eq!(snapshot.version, 1);
}

#[test]
fn source_priority_is_user_then_builtin_then_plugin() {
    let (contribution, _) = Contribution::parse(
        "plugin:test:clear",
        "test",
        &["ctrl+c"],
        vec![KeyScope::Global],
        "Plugin clear",
    );
    let snapshot = KeymapSnapshot::build(
        1,
        other_platform(),
        &UserLayer::new(),
        std::slice::from_ref(&contribution),
    );
    let binding = snapshot
        .binding("plugin:test:clear")
        .expect("plugin binding");
    assert_eq!(binding.source, ResolveSource::Plugin);
    assert_eq!(
        snapshot.lookup_scope(KeyScope::Global, parse_chord("ctrl+c").unwrap()),
        Some("app.clear"),
        "builtin reserved chord keeps the plugin shadowed"
    );
}
