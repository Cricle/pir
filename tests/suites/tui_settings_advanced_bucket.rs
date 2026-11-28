//! C3: the settings menu shows the six keys that matter, and keeps the rest
//! one keypress away.
//!
//! The problem C3 names is structural, not cosmetic: 67 top-level settings keys
//! with no tiering meant there was no way to show a newcomer the handful that
//! matter without also showing the other sixty-one. The fix is a whitelist of
//! core rows plus a `ctrl+a` toggle, and these tests pin the four properties
//! that make it a real bucket rather than a hidden filter:
//!
//! | test | property |
//! |---|---|
//! | `the_default_list_is_short_enough_to_scan` | the core list is small and fits in one page |
//! | `advanced_rows_are_one_keypress_away` | `ctrl+a` reveals exactly the rest, and hides them again |
//! | `an_advanced_row_never_loses_its_own_value` | a folded row is still a real row: it cycles and persists when reached |
//! | `search_reaches_advanced_rows_without_the_toggle` | a deliberate query is never filtered by the split |
//!
//! The one deliberate non-claim: this does **not** change `settings_items`.
//! That function still returns every row, because nine suites assert its exact
//! output and because the split is a presentation decision, not a data one.

use pir::config::settings::Settings;
use pir::tui::settings_menu::{
    is_advanced_setting, settings_items, visible_settings, MenuKey, MenuOutcome, SettingsMenu,
    SettingsMenuContext, CORE_SETTING_IDS,
};

fn menu_context() -> SettingsMenuContext {
    SettingsMenuContext {
        current_theme: Some("dark".to_owned()),
        available_themes: vec!["dark".to_owned(), "light".to_owned()],
        models: Vec::new(),
        model_thinking_levels: Default::default(),
        default_thinking_level: "medium".to_owned(),
    }
}

fn menu() -> SettingsMenu {
    SettingsMenu::new(&Settings::default(), menu_context())
}

/// The core list is short, every id on it exists, and it does not fill the
/// viewport.
///
/// The last part is what stops the bucket from quietly growing: a "short list"
/// that needs paging is the same problem it was written to fix, and the menu
/// windows at 10 rows.
#[test]
fn the_default_list_is_short_enough_to_scan() {
    assert!(
        CORE_SETTING_IDS.len() <= 6,
        "the plan promises six keys, not a page: {}",
        CORE_SETTING_IDS.len()
    );
    // Every whitelisted id must be a row the menu can actually build, or the
    // list would be claiming a shortcut that does not exist.
    let items = settings_items(&Settings::default(), &menu_context());
    for id in CORE_SETTING_IDS {
        assert!(
            items.iter().any(|item| item.id == *id),
            "core id {id:?} has no row; the whitelist would hide a typo as 'missing'"
        );
    }
    // No duplicates: a repeated id would make the count lie about coverage.
    let mut seen = std::collections::BTreeSet::new();
    for id in CORE_SETTING_IDS {
        assert!(seen.insert(*id), "duplicate core id {id:?}");
    }
}

/// The menu opens showing only core rows, and `ctrl+a` swaps between the two
/// views with nothing lost in either direction.
#[test]
fn advanced_rows_are_one_keypress_away() {
    let all = settings_items(&Settings::default(), &menu_context());
    let core = visible_settings(&all, false, "");
    let every = visible_settings(&all, true, "");

    assert!(
        core.len() < every.len(),
        "the default view must be the narrower one: {core:?} vs {every:?}"
    );
    assert_eq!(every.len(), all.len(), "advanced shows every row");
    assert!(
        core.iter()
            .all(|index| !is_advanced_setting(all[*index].id)),
        "no advanced row may appear by default"
    );
    // The complement is exact: the two views partition the list.
    let advanced = every.len() - core.len();
    assert_eq!(
        advanced,
        all.iter()
            .filter(|item| is_advanced_setting(item.id))
            .count(),
        "the split must cover every row exactly once"
    );

    let menu = menu();
    assert!(!menu.shows_advanced(), "the menu starts folded");
    let folded = menu.rows().len();
    assert_eq!(
        folded,
        core.len(),
        "the open menu matches the pure function's default view"
    );

    assert!(matches!(
        menu.handle_key(MenuKey::ToggleAdvanced),
        MenuOutcome::None
    ));
    assert!(menu.shows_advanced());
    assert_eq!(menu.rows().len(), all.len(), "ctrl+a reveals the rest");

    assert!(matches!(
        menu.handle_key(MenuKey::ToggleAdvanced),
        MenuOutcome::None
    ));
    assert!(!menu.shows_advanced());
    assert_eq!(menu.rows().len(), folded, "and hides it again");
}

/// A folded row is still a working row: the split is presentation, not
/// reachability, so cycling a value that happens to be advanced still applies.
#[test]
fn an_advanced_row_never_loses_its_own_value() {
    let menu = menu();
    // Reveal everything, then find and select a row the default view hides.
    menu.handle_key(MenuKey::ToggleAdvanced);
    let advanced_label = settings_items(&Settings::default(), &menu_context())
        .into_iter()
        .find(|item| is_advanced_setting(item.id) && !item.submenu)
        .map(|item| item.label)
        .expect("at least one advanced scalar row exists");

    while menu.selected_label().as_deref() != Some(advanced_label.as_str()) {
        assert!(
            matches!(menu.handle_key(MenuKey::Down), MenuOutcome::None),
            "the advanced row is reachable by arrow keys"
        );
    }
    // Cycling is what a real edit does; it must produce an apply, not a no-op.
    let outcome = menu.handle_key(MenuKey::Right);
    assert!(
        !matches!(outcome, MenuOutcome::None),
        "an advanced row must still honour ←/→: {outcome:?}"
    );
}

/// Typing a query searches the whole list, folded rows included.
///
/// A search is a deliberate act. Reporting "no results" for a setting that
/// exists, because it sits behind a collapsed section, would be the same
/// unreachable-setting defect the bucket was meant to avoid.
#[test]
fn search_reaches_advanced_rows_without_the_toggle() {
    let all = settings_items(&Settings::default(), &menu_context());
    let advanced = all
        .iter()
        .find(|item| is_advanced_setting(item.id))
        .expect("an advanced row exists");
    let needle: String = advanced
        .label
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .take(6)
        .collect();
    assert!(!needle.is_empty(), "fixture needs a searchable label");

    let hits = visible_settings(&all, false, &needle);
    assert!(
        hits.iter().any(|index| all[*index].id == advanced.id),
        "search with the default view off must still find {:?} for {needle:?}",
        advanced.label
    );

    // End to end through the menu, with no ToggleAdvanced first.
    let menu = menu();
    for character in needle.chars() {
        assert!(matches!(
            menu.handle_key(MenuKey::Char(character)),
            MenuOutcome::None
        ));
    }
    assert!(
        !menu.rows().is_empty(),
        "the query must reach folded rows: {needle:?}"
    );
}
