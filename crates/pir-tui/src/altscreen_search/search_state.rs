use super::*;

impl SearchState {
    pub fn selected_match(&self) -> Option<&SearchMatch> {
        self.selected
            .and_then(|selected| self.matches.get(selected))
    }

    /// Record the pre-search viewport (the box just opened). The origins are
    /// kept for the whole search session: a query that ends up matching
    /// nothing must not leave the view where an intermediate prefix's reveal
    /// put it.
    pub fn begin(&mut self, offset: usize, pinned: bool) {
        self.origin_offset = Some(offset);
        self.origin_pinned = pinned;
        self.revealed = false;
    }

    /// A query edit left zero matches: undo the viewport move the search's
    /// reveal made, so the view stays where it was before searching (the
    /// report's "typing `zzz` at the follow-end scrolled up ~11 rows" — the
    /// first `z` matched `zeta` and jumped, then `zz`/`zzz` had no match).
    /// No-op when the search never moved the view or the box was not opened
    /// through the router.
    pub(crate) fn restore_origin(&mut self, core: &mut TuiCore) {
        if !self.revealed {
            return;
        }
        self.revealed = false;
        if let Some(offset) = self.origin_offset {
            core.scroll_to(offset, self.origin_pinned);
        }
    }

    /// `n/m` display text (upstream `AltScreenSearchComponent.render`), with
    /// the backward walk's honest states: `…` while a page is on the wire or
    /// a materialized page awaits its band check; "No match so far" when the
    /// walk stopped at its bound ("No matches" would claim the whole session
    /// was searched); and the upstream "No matches" once the walk reached the
    /// session start (or the session has nothing older to read at all).
    pub fn result_text(&self) -> String {
        if self.query.trim().is_empty() {
            String::new()
        } else if !self.matches.is_empty() {
            if let Some(selected) = self.selected {
                format!("{}/{}", selected + 1, self.matches.len())
            } else {
                format!("/{}", self.matches.len())
            }
        } else if self.walk.is_walking() {
            "\u{2026}".to_string()
        } else if self.walk.outcome() == Some(SearchWalkOutcome::Capped) {
            "No match so far".to_string()
        } else {
            "No matches".to_string()
        }
    }

    /// Upstream `setHoveredNavigationDirection`: `true` when the hover changed
    /// (the caller repaints).
    pub fn set_hovered_navigation(&mut self, direction: Option<SearchNav>) -> bool {
        if direction == self.hovered_nav {
            return false;
        }
        self.hovered_nav = direction;
        true
    }

    /// Close the box, clearing the query and every transient affordance
    /// (upstream `closeSearch` drops the whole `ActiveSearch`). An in-flight
    /// backward walk dies with it: its page reply then lands as an ordinary
    /// load-more chunk (see [`SearchWalk::take_reply`]).
    pub fn close(&mut self) {
        self.active = false;
        self.query.clear();
        self.matches.clear();
        self.selected = None;
        self.hovered_nav = None;
        self.cache.clear();
        self.walk.cancel();
        self.origin_offset = None;
        self.origin_pinned = false;
        self.revealed = false;
    }
}

impl SearchNav {
    /// The `navigate_search` direction sign (upstream `navigateSearch`'s
    /// `direction: -1 | 1`).
    pub fn delta(self) -> i32 {
        match self {
            SearchNav::Previous => -1,
            SearchNav::Next => 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Backward paging walk (windowed sessions; see the module header)
// ---------------------------------------------------------------------------
