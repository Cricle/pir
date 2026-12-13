//! Unit tests for `src/coding_agent/session_pick.rs`, moved out of the
//! inline `#[cfg(test)] mod tests` block (source hygiene: no inline test
//! modules in `src/`). The seams they use are `#[doc(hidden)] pub`.

use pir::coding_agent::session_pick::{
    build_threaded_order, display_rows, filter_rows, PickerState, RenameKeyOutcome, RenameState,
    SessionRow, SortMode,
};
use pir::tui::dialogs::DialogKey;
use std::path::PathBuf;

fn row(
    path: &str,
    name: Option<&str>,
    first_message: &str,
    modified_ms: u128,
    parent: Option<&str>,
) -> SessionRow {
    SessionRow {
        path: PathBuf::from(path),
        id: path.to_string(),
        cwd: "/tmp".to_string(),
        name: name.map(str::to_string),
        first_message: first_message.to_string(),
        all_messages_text: first_message.to_string(),
        message_count: 1,
        modified_ms,
        parent_session_path: parent.map(str::to_string),
    }
}

fn rows() -> Vec<SessionRow> {
    // b is a child of a; the threaded tree puts a's subtree first.
    vec![
        row("/tmp/a.jsonl", None, "alpha", 1_000, None),
        row(
            "/tmp/b.jsonl",
            Some("named"),
            "beta",
            3_000,
            Some("/tmp/a.jsonl"),
        ),
        row("/tmp/c.jsonl", None, "gamma", 2_000, None),
    ]
}

/// The default picker state (Threaded, empty query) must render the tree's
/// own pre-order with each row's node attached — the same sequence
/// `filter_rows(.., Threaded, ..)` + a node lookup produced before
/// `display_rows` was made single-pass.
#[test]
fn threaded_display_reuses_the_tree_order() {
    let rows = rows();
    let state = PickerState::with_all(rows.clone(), rows.clone());
    let display = display_rows(&state);
    let nodes = build_threaded_order(&rows);
    let expected: Vec<usize> = filter_rows(&rows, "", SortMode::Threaded, false);
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(display.len(), nodes.len());
    for (entry, node) in display.iter().zip(nodes.iter()) {
        assert_eq!(entry.row, node.row);
        assert_eq!(entry.node.as_ref(), Some(node));
    }
}

/// The named-only filter keeps the tree order and the per-row nodes.
#[test]
fn threaded_display_applies_the_named_filter_to_the_same_nodes() {
    let rows = rows();
    let mut state = PickerState::with_all(rows.clone(), rows.clone());
    state.named_only = true;
    let display = display_rows(&state);
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        vec![1]
    );
    assert!(display[0].node.is_some());
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        filter_rows(&rows, "", SortMode::Threaded, true)
    );
}

/// A query (or a non-threaded sort) drops the tree metadata: rows only.
#[test]
fn queried_display_has_no_thread_nodes() {
    let rows = rows();
    let mut state = PickerState::with_all(rows.clone(), rows.clone());
    state.query = "gamma".to_string();
    let display = display_rows(&state);
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        vec![2]
    );
    assert!(display.iter().all(|entry| entry.node.is_none()));

    state.query.clear();
    state.sort_mode = SortMode::Recent;
    let display = display_rows(&state);
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        vec![1, 2, 0]
    );
    assert!(display.iter().all(|entry| entry.node.is_none()));
}

/// The all-sessions scope (Tab) displays from its own list.
#[test]
fn all_scope_display_uses_the_all_rows() {
    let scoped = vec![rows()[0].clone()];
    let all = rows();
    let mut state = PickerState::with_all(scoped, all.clone());
    state.list_all = true;
    let display = display_rows(&state);
    assert_eq!(
        display.iter().map(|entry| entry.row).collect::<Vec<_>>(),
        filter_rows(&all, "", SortMode::Threaded, false)
    );
}

// ---------------------------------------------------------------------------
// D8: the idle repaint gate (`PaintKey`)
// ---------------------------------------------------------------------------

/// The picker loop polls every 100 ms and used to rebuild the display list
/// plus clear/repaint the whole screen on every idle tick. `PaintKey` is the
/// gate that skips that work: it must change on EVERY input `render` or
/// `display_rows` reads, and stay equal when nothing changed.
#[test]
fn paint_key_covers_every_rendered_input() {
    let mut state = PickerState::with_all(rows(), rows());
    let width = 100;
    let base = state.paint_key(width);

    // Idle: nothing changed ⇒ no repaint.
    assert_eq!(
        state.paint_key(width),
        base,
        "an idle tick must not repaint"
    );

    // Every field render reads moves the key.
    state.selected = 1;
    let selected = state.paint_key(width);
    assert_ne!(selected, base, "moving the highlight must repaint");

    state.query.push('a');
    let query = state.paint_key(width);
    assert_ne!(query, selected, "a query edit must repaint");

    state.sort_mode = state.sort_mode.next();
    let sorted = state.paint_key(width);
    assert_ne!(sorted, query, "a sort change must repaint");

    state.toggle_named_filter();
    let named = state.paint_key(width);
    assert_ne!(named, sorted, "the named filter must repaint");

    state.toggle_path();
    let path = state.paint_key(width);
    assert_ne!(path, named, "the path toggle must repaint");

    state.list_all = !state.list_all;
    let scope = state.paint_key(width);
    assert_ne!(scope, path, "the scope toggle must repaint");

    state.status = Some(("Session renamed".to_string(), false));
    let status = state.paint_key(width);
    assert_ne!(status, scope, "a status line must repaint");

    state.status = Some(("Session renamed".to_string(), true));
    let error = state.paint_key(width);
    assert_ne!(error, status, "an error flip re-styles the status line");

    state.rename = Some(RenameState::new(PathBuf::from("/tmp/a.jsonl"), "draft"));
    let rename = state.paint_key(width);
    assert_ne!(rename, error, "typing a rename must repaint");

    state.confirm_delete = Some(PathBuf::from("/tmp/a.jsonl"));
    let confirm = state.paint_key(width);
    assert_ne!(confirm, rename, "the delete confirmation must repaint");

    // The terminal width is a render input too.
    assert_ne!(state.paint_key(width + 1), confirm, "a resize must repaint");
}

/// Rows can change under the picker without any state field moving (a delete
/// shrank the list, or a reload replaced it): the gate must notice.
#[test]
fn paint_key_tracks_the_list_itself() {
    let mut state = PickerState::with_all(rows(), rows());
    let width = 80;
    let base = state.paint_key(width);

    state.rows.pop();
    assert_ne!(
        state.paint_key(width),
        base,
        "a shortened list must repaint"
    );

    let mut reloaded = rows();
    reloaded[0].modified_ms += 60_000;
    let mut other = PickerState::with_all(reloaded.clone(), reloaded);
    other.selected = 0;
    assert_ne!(
        other.paint_key(width),
        state.paint_key(width),
        "a reload with different modified times must repaint"
    );

    // An equal-length rename must repaint: the checksum hashes the name's
    // bytes, not just its length. Row 1 carries "named".
    let mut renamed = rows();
    assert_eq!(
        renamed[1].name.as_deref(),
        Some("named"),
        "fixture: row 1 is the named session"
    );
    renamed[1].name = Some("zzed!".to_string());
    let mut renamed_state = PickerState::with_all(renamed.clone(), renamed);
    renamed_state.selected = 0;
    let mut original = PickerState::with_all(rows(), rows());
    original.selected = 0;
    assert_ne!(
        renamed_state.paint_key(width),
        original.paint_key(width),
        "an equal-length rename must repaint"
    );
}

/// Typing into the filter selects the top match (upstream
/// `session-selector.ts::handleSearchInput`). Without the reset, a highlight
/// set before the query survives filtering and Enter resumes a different
/// session than the row at the top of the filtered list.
#[test]
fn changing_the_query_resets_the_selection_to_the_top_match() {
    let mut state = PickerState::with_all(rows(), rows());
    state.selected = 2;
    let previous = state.query.clone();
    state.query.push('a');
    state.note_query_changed(&previous);
    assert_eq!(state.selected, 0, "a non-empty query selects the top row");

    // No-change keys leave `selected` alone.
    let previous = state.query.clone();
    state.note_query_changed(&previous);
    assert_eq!(state.selected, 0);

    // Clearing the query must NOT reset (backing out of a filter).
    state.selected = 2;
    let previous = state.query.clone();
    state.query.clear();
    state.note_query_changed(&previous);
    assert_eq!(state.selected, 2, "clearing the filter keeps the highlight");
}

/// A caterpillar tree (a continuation chain with one leaf sibling per level)
/// used to rescan each remaining subtree inside every `sort_by` comparison:
/// O(n²) work on every keystroke in the session picker. The precomputed
/// `latest[]` table makes each comparison two lookups.
#[test]
fn threaded_order_is_linear_on_a_caterpillar_tree() {
    use pir::coding_agent::session_pick::build_threaded_order_with_work;

    let mut rows = vec![row("/tmp/c0.jsonl", None, "root", 0, None)];
    const LEVELS: usize = 1500;
    for level in 1..=LEVELS {
        let parent = format!("/tmp/c{}.jsonl", level - 1);
        rows.push(row(
            &format!("/tmp/c{level}.jsonl"),
            None,
            "continuation",
            level as u128,
            Some(&parent),
        ));
        rows.push(row(
            &format!("/tmp/l{level}.jsonl"),
            None,
            "leaf",
            level as u128,
            Some(&parent),
        ));
    }
    let (order, work) = build_threaded_order_with_work(&rows);
    assert_eq!(order.len(), rows.len());
    assert!(
        work <= (rows.len() as u64) * 4,
        "comparators did {work} latest[] lookups for {} rows; expected O(n), not a subtree walk per comparison",
        rows.len()
    );
}

#[test]
fn paint_key_covers_rename_cursor_movement() {
    let mut state = PickerState::with_all(rows(), rows());
    state.rename = Some(RenameState::new(
        PathBuf::from("/tmp/a.jsonl"),
        "abcdefghij",
    ));
    let at_end = state.paint_key(80);
    state
        .rename
        .as_mut()
        .unwrap()
        .apply_rename_key(DialogKey::Home);
    assert_ne!(
        state.paint_key(80),
        at_end,
        "a caret-only move must repaint"
    );
}

#[test]
fn rename_input_navigation_matches_dialog_editor() {
    let mut rename = RenameState::new(PathBuf::from("/tmp/a.jsonl"), "abcdefghij");
    // The ledger's exact reproducer.
    assert_eq!(
        rename.apply_rename_key(DialogKey::Home),
        RenameKeyOutcome::None
    );
    rename.apply_rename_key(DialogKey::Char('X'));
    assert_eq!(rename.text(), "Xabcdefghij");
    rename.apply_rename_key(DialogKey::End);
    rename.apply_rename_key(DialogKey::Char('Y'));
    assert_eq!(rename.text(), "XabcdefghijY");
    // Word deletion is a real word, not one char.
    rename.apply_rename_key(DialogKey::Left);
    rename.apply_rename_key(DialogKey::DeleteWordBackward);
    assert!(
        rename.text().len() < "XabcdefghijY".len(),
        "word deletion must remove more than one char: {:?}",
        rename.text()
    );
    // Grapheme-cluster safety over a ZWJ emoji.
    let mut emoji = RenameState::new(PathBuf::from("/tmp/b.jsonl"), "ab👩‍💻cd");
    emoji.apply_rename_key(DialogKey::Home);
    emoji.apply_rename_key(DialogKey::Right);
    emoji.apply_rename_key(DialogKey::Right);
    emoji.apply_rename_key(DialogKey::Backspace);
    assert_eq!(
        emoji.text(),
        "a👩‍💻cd",
        "backspace must remove 'b', not split the ZWJ cluster"
    );
    // Esc cancels, Enter submits.
    assert_eq!(
        emoji.apply_rename_key(DialogKey::Esc),
        RenameKeyOutcome::Cancel
    );
    assert_eq!(
        emoji.apply_rename_key(DialogKey::Enter),
        RenameKeyOutcome::Submit("a👩‍💻cd".to_string())
    );
}
