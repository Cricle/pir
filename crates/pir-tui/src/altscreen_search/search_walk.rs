use super::*;

impl SearchWalk {
    /// Arm the walk for `query` — a query edit, so any earlier walk of the
    /// box (and its page reply) is superseded.
    pub fn start(&mut self, query: &str) {
        self.generation = self.generation.wrapping_add(1);
        self.query = query.to_owned();
        self.reset_progress();
    }

    /// Abandon the walk (box closed, dialog focused, conversation reset).
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.query.clear();
        self.reset_progress();
    }

    fn reset_progress(&mut self) {
        self.in_flight = None;
        self.probed_entries = 0;
        self.pages = 0;
        self.bytes = 0;
        self.completing = false;
        self.outcome = None;
        self.revealed = false;
    }

    /// The walk is live: armed and not stopped. The box shows `…` — a page is
    /// on the wire, a page is being checked, or the next probe/read is one
    /// frame away.
    pub fn is_walking(&self) -> bool {
        !self.query.is_empty() && self.outcome.is_none()
    }

    /// A found page is materialized and awaits the post-render band check.
    pub fn is_completing(&self) -> bool {
        self.completing
    }

    /// How the walk stopped (`None` while it is live or was never armed).
    pub fn outcome(&self) -> Option<SearchWalkOutcome> {
        self.outcome
    }

    /// Whether the walk materialized a page into the band (the loop holds the
    /// window's top — [`search_holds_band`]).
    pub fn holds_band(&self) -> bool {
        self.revealed
    }

    /// The query the walk belongs to (empty = none).
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Entries above the band top this walk has probed (see
    /// [`SearchWalk::note_probe`]).
    pub fn probed_entries(&self) -> usize {
        self.probed_entries
    }

    /// Pages probed/read by this walk.
    pub fn pages(&self) -> usize {
        self.pages
    }

    /// Payload bytes probed/read by this walk.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Whether a page read is on the wire for THIS walk.
    pub fn request_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Whether the walk may take one more page (both bounds still hold).
    pub fn budget_left(&self) -> bool {
        self.pages < SEARCH_WALK_MAX_PAGES && self.bytes < SEARCH_WALK_MAX_BYTES
    }

    /// Tag the request the loop is about to send (`plan_search_walk` calls
    /// this before returning [`SearchWalkPlan::ReadPage`]).
    pub fn note_request(&mut self) {
        self.in_flight = Some(self.generation);
    }

    /// Consume one page reply: `true` when it belongs to this walk. At most
    /// one read is ever on the wire (the loop's shared in-flight flag), so the
    /// reply is this walk's exactly when the walk tagged a request and no
    /// edit/cancel has since bumped the generation.
    pub fn take_reply(&mut self) -> bool {
        matches!(
            self.in_flight.take(),
            Some(generation) if generation == self.generation
        )
    }

    /// Count one loaded disk page: `bytes` of payload the loop read, and
    /// `inserted` entries prepended at the band's front. The page was probed
    /// by the walk, and a disk read only happens once the whole resident
    /// prefix above the band is probed — so the inserted entries extend the
    /// probed region exactly (see [`SearchWalk::probed_entries`]); without
    /// this the next plan step would re-probe the page it just read.
    pub fn note_page(&mut self, bytes: usize, inserted: usize) {
        self.pages = self.pages.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        self.probed_entries = self.probed_entries.saturating_add(inserted);
    }

    /// Count one probed resident slice (`entries` above the band top). A
    /// resident slice costs a PAGE of the bound (it is a full scratch render)
    /// but no BYTES: the byte bound exists to cap the payload the walk pulls
    /// into the resident list / materializes, and probing materializes
    /// nothing. Charging resident bytes here let a previous query's loaded
    /// prefix consume a later query's whole byte budget before it could read
    /// a single on-disk page (PIR-TUI-009: found→Esc→capped→Esc→next stopped
    /// at `Capped` without ever reaching the marker on disk).
    pub fn note_probe(&mut self, entries: usize, bytes: usize) {
        self.probed_entries = self.probed_entries.saturating_add(entries);
        self.pages = self.pages.saturating_add(1);
        let _ = bytes;
    }

    /// The transcript window grew new entries immediately above the band top
    /// that this walk did NOT probe — a release / a return to the follow
    /// window moved the band top up, or the scroll-up load-more prepended a
    /// page of its own: the probed distance no longer describes "the newest N
    /// entries above the band", so restart it. Safe (the walk re-probes
    /// newest-first, never skipping), bounded by the walk's own budget.
    pub fn reset_probe(&mut self) {
        self.probed_entries = 0;
    }

    /// A found page is materialized into the band and awaits the band check.
    pub fn note_reveal(&mut self) {
        self.completing = true;
        self.revealed = true;
    }

    /// The band check did not confirm the probe (the render disagreed, or the
    /// window dropped the page): keep walking.
    pub fn resume(&mut self) {
        self.completing = false;
    }

    /// The band check found the matches: the walk is done.
    pub fn finish(&mut self) {
        self.completing = false;
        self.in_flight = None;
        self.outcome = Some(SearchWalkOutcome::Found);
    }

    /// The materialized band holds matches (this walk's page, the live stream,
    /// or a plain query edit) — the walk is moot and must not read further.
    pub fn settle(&mut self) {
        if self.query.is_empty() {
            return;
        }
        self.in_flight = None;
        self.completing = false;
        self.outcome = Some(SearchWalkOutcome::Found);
    }

    /// Stop without a match: `Exhausted` when there is nothing older to read,
    /// `Capped` when the bound (or a failed read) ended the walk.
    pub fn stop(&mut self, outcome: SearchWalkOutcome) {
        self.in_flight = None;
        self.completing = false;
        self.outcome = Some(outcome);
    }
}

/// Decide the next step of the live backward walk (see [`SearchWalk`]). Pure:
/// the loop passes the transcript's load-more state in and performs the
/// returned action. `band_start` is the window's first materialized entry
/// index (`TranscriptWindow::start`), so `band_start > walk.probed_entries()`
/// means the resident prefix above the band still holds unprobed entries.
///
/// The walk never advances while another read is on the wire — the shared
/// single-read invariant the reply attribution relies on — and stops rather
/// than spinning when the session offers no older page or the bound is spent.
pub fn plan_search_walk(
    search: &mut SearchState,
    windowed: bool,
    band_start: usize,
    cursor: Option<u64>,
    request_in_flight: bool,
) -> SearchWalkPlan {
    let active = search.active;
    let query = search.query.clone();
    let query_empty = normalize_query(&query).is_empty();
    let has_matches = !search.matches.is_empty();
    let walk = &mut search.walk;
    if !active || query_empty {
        // A closed box / an emptied query has no walk. `SearchState::close`
        // already cancels; this also covers backspace-to-empty.
        walk.cancel();
        return SearchWalkPlan::Idle;
    }
    if has_matches {
        // The band holds matches now (the walk's own page, live content, or
        // an earlier reveal): the walk is done.
        walk.settle();
        return SearchWalkPlan::Idle;
    }
    if windowed && !walk.is_walking() && walk.outcome() == Some(SearchWalkOutcome::Found) {
        // M28: a `Found` walk only means its matches were in the band when it
        // settled. Scrolling them out (or the live tail replacing them)
        // leaves `matches` empty again, and a stopped walk never resumes — the
        // box then claimed "No matches" from a state that no longer held.
        // Re-arm the walk for the current band instead; `Exhausted`/`Capped`
        // are genuine whole-walk verdicts and stay stopped.
        walk.start(&query);
    }
    if !windowed || !walk.is_walking() || walk.is_completing() {
        // A regular session has nothing unmaterialized to search; a stopped
        // or completing walk has nothing to advance here (the post-render
        // band check resumes a completing one).
        return SearchWalkPlan::Idle;
    }
    if walk.request_in_flight() || request_in_flight {
        return SearchWalkPlan::Idle;
    }
    if band_start > walk.probed_entries() && walk.budget_left() {
        return SearchWalkPlan::ProbeResident;
    }
    match cursor {
        Some(cursor) if walk.budget_left() => {
            walk.note_request();
            SearchWalkPlan::ReadPage { cursor }
        }
        _ => {
            // `Exhausted` renders as "No matches" — a whole-session claim, so it
            // may only be made when the whole session really was searched: the
            // disk walk reached the file start (`cursor.is_none()`) AND every
            // resident entry above the band was probed (`band_start <=
            // probed_entries`, the complement of the probe condition above). A
            // fully resident prefix that outran the page budget would otherwise
            // claim the session held no match while entries above the band were
            // never looked at.
            let whole_session = cursor.is_none() && band_start <= walk.probed_entries();
            walk.stop(if whole_session {
                SearchWalkOutcome::Exhausted
            } else {
                SearchWalkOutcome::Capped
            });
            SearchWalkPlan::Idle
        }
    }
}

/// Whether the materialized band's top must be held for the live search (the
/// loop sets it on the window before planning it each frame). Two reasons, in
/// order:
///
/// - a found page is materialized and waits for its post-render band check
///   (`SearchWalk::is_completing`): it must stay in the band for the check to
///   see it, even while the viewport still follows the live end — the reveal
///   has not moved it yet, and the window's tail branch would trim the found
///   page straight back out;
/// - after the reveal (`SearchWalk::holds_band`), while the view is NOT
///   following: the user is looking at the revealed match, and the window's
///   release rule must not unmaterialize it. A return to the live end
///   (`following`) releases the hold — the tail window is what the user is
///   looking at then, and the search's matches are recomputed over it.
pub fn search_holds_band(windowed: bool, following: bool, search: &SearchState) -> bool {
    if !windowed || !search.active {
        return false;
    }
    search.walk.is_completing() || (!following && search.walk.holds_band())
}

/// The post-render half of a walk page (the loop calls this right after the
/// frame that materialized the page was painted): the BAND search is the
/// authority — the probe only decided to materialize. Non-empty matches are
/// selected and revealed with the same [`scroll_to_match`] a query edit uses;
/// the selection is the LAST match, because the walk walked backward: every
/// match it can bring in lies above the rows the query edit's anchor was on,
/// which is exactly upstream `retarget_search`'s "last match before the
/// anchor" fallback (`retarget_search`'s `matches.len() - 1`).
///
/// `true` when the reveal moved the viewport (the caller repaints).
pub fn finish_search_walk_check(
    core: &mut TuiCore,
    state: &mut AltScreenState,
    dock_height: usize,
) -> bool {
    if !state.search.walk.is_completing() {
        return false;
    }
    let matches = {
        let frame = core.last_frame_lines();
        let dock = dock_height.min(frame.len());
        find_search_matches(
            &frame[..frame.len().saturating_sub(dock)],
            &state.search.query,
        )
    };
    if matches.is_empty() {
        // The probe's page did not survive the band render (the probes are a
        // presence heuristic — see the module header — and the window's own
        // rules can drop a page): keep walking from where the walk was.
        state.search.walk.resume();
        return false;
    }
    state.search.matches = matches;
    state.search.selected = Some(state.search.matches.len() - 1);
    // The matches correspond to the frame just painted: pin the version so
    // `refresh_search` does not recompute (and drop the selection) before the
    // reveal has been painted.
    state.search.frame_version = core.frame_version();
    state.search.walk.finish();
    super::scroll_to_match(core, state, dock_height);
    true
}
