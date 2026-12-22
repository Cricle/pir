use super::*;

impl SearchWalkStep {
    /// Whether this step arms the post-render band check
    /// ([`altscreen_search::finish_search_walk_check`]): a materialization must
    /// be judged against the RENDERED band right after the next render, while a
    /// probe only repaints its `…` progress.
    ///
    /// The rule lives on the step so the production loop and the test harness
    /// cannot disagree about WHICH step it applies to. The loop once read
    /// `Materialized` without arming the check, which left a resident-prefix
    /// hit unrevealed (nothing scrolled to it, and `SearchWalk::note_reveal`
    /// keeps `completing` set until the check runs, so the box sat on `…` with
    /// the band held).
    pub fn arms_band_check(self) -> bool {
        matches!(self, SearchWalkStep::Materialized)
    }
}

pub fn search_walk_step(
    search: &mut altscreen_search::SearchState,
    windowed: bool,
    pages: &mut OlderPages,
    view: &mut SearchWalkView<'_>,
    probe: &mut SearchWalkProbe<'_>,
) -> SearchWalkStep {
    let was_walking = search.walk.is_walking();
    let action = altscreen_search::plan_search_walk(
        search,
        windowed,
        view.window.start(),
        pages.cursor,
        pages.loading,
    );
    // The plan can end the walk while returning `Idle` (no page, no probe).
    // Surface that as its own step: the caller runs this block outside the
    // dirty-frame gate, so a stopped walk must explicitly dirty the frame to
    // replace the painted `…` with its terminal label.
    if was_walking && !search.walk.is_walking() {
        return SearchWalkStep::Stopped;
    }
    match action {
        altscreen_search::SearchWalkPlan::Idle => SearchWalkStep::Idle,
        altscreen_search::SearchWalkPlan::ReadPage { cursor } => {
            pages.loading = true;
            SearchWalkStep::Read { cursor }
        }
        altscreen_search::SearchWalkPlan::ProbeResident => {
            // One page-sized slice of the resident prefix immediately above
            // the band top, probed in the scratch render (no materialization
            // until it hits).
            let to = view
                .window
                .start()
                .saturating_sub(search.walk.probed_entries())
                .min(view.entries.len());
            let (from, bytes) = resident_probe_slice(
                view.entries,
                to,
                TRANSCRIPT_WINDOW_MAX_ENTRIES,
                TRANSCRIPT_TAIL_BYTES,
            );
            probe.probe.set_hide_thinking(probe.hide_thinking);
            let hit = from < to
                && probe_older_page(
                    probe.probe,
                    &view.entries[from..to],
                    &search.query,
                    probe.width,
                );
            search.walk.note_probe(to - from, bytes);
            if hit {
                // The match sits in a resident slice: materialize from that
                // slice (everything resident below it is older and stays out
                // of the band) and let the post-render band check land the
                // reveal.
                view.window.materialize_from(from);
                search.walk.note_reveal();
                SearchWalkStep::Materialized
            } else {
                SearchWalkStep::Probed
            }
        }
    }
}

/// Re-plan the materialized band and hand it to the chat container (the
/// windowed half of [`App::sync_transcript_window`], shared with the tests):
/// set the window's hold for the live search walk, plan the window against
/// the live viewport, install the slice, re-anchor the scroll pin when the
/// band moved, and restart the walk's prefix probe when the window released
/// entries above the band top. Returns whether the window moved.
pub fn sync_windowed_band(
    entries: &[ChatEntry],
    window: &mut TranscriptWindow,
    core: &mut TuiCore,
    alt: &mut AltScreenState,
    chat: &Mutex<ChatContainer>,
) -> bool {
    sync_windowed_band_tracked(entries, window, core, alt, chat, None)
}

/// [`sync_windowed_band`] with the frame-content revision used as the entry
/// epoch too (test-facing convenience): when the slice identity (window
/// start, entries, theme) is unchanged, `ChatContainer::set_entries` is
/// skipped entirely — the spinner tick no longer walks the committed entry
/// list. `None` keeps the unconditional install.
#[doc(hidden)]
pub fn sync_windowed_band_tracked(
    entries: &[ChatEntry],
    window: &mut TranscriptWindow,
    core: &mut TuiCore,
    alt: &mut AltScreenState,
    chat: &Mutex<ChatContainer>,
    chat_revision: Option<&AtomicU64>,
) -> bool {
    sync_windowed_band_tracked_with_epochs(
        entries,
        window,
        core,
        alt,
        chat,
        BandSyncInputs {
            chat_revision,
            entry_epoch: chat_revision,
            blocks: None,
            delta: None,
        },
    )
}

#[doc(hidden)]
pub fn sync_windowed_band_tracked_with_epochs(
    entries: &[ChatEntry],
    window: &mut TranscriptWindow,
    core: &mut TuiCore,
    alt: &mut AltScreenState,
    chat: &Mutex<ChatContainer>,
    inputs: BandSyncInputs<'_>,
) -> bool {
    let BandSyncInputs {
        chat_revision,
        entry_epoch,
        blocks,
        delta,
    } = inputs;
    // The live search walk's hold (see `altscreen_search::search_holds_band`):
    // a completed walk materialized an older page, and the window's own
    // tail/release rules must not unmaterialize the match the reveal put in
    // the band.
    let hold = altscreen_search::search_holds_band(
        core.windowed_viewport(),
        core.is_following(),
        &alt.search,
    );
    window.set_hold_top(hold);
    let before = window.start();
    let entry_epoch = entry_epoch.map(|cell| cell.load(Ordering::Relaxed));
    let moved = window.sync_tracked_with_delta(entries, core, entry_epoch, delta);
    let install = match entry_epoch {
        Some(epoch) => window.should_install(entries, epoch),
        None => true,
    };
    if install {
        chat.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_entries(window.slice(entries));
        if let Some(blocks) = blocks {
            blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_entries_windowed(window.slice(entries), window.start());
        }
        if let Some(cell) = chat_revision {
            cell.fetch_add(1, Ordering::Relaxed);
        }
        window.mark_installed(entries, entry_epoch.unwrap_or(0));
    }
    if moved {
        // The band's row count changed at the top: the offset-from-end is
        // invariant under that, so the pin baseline must not add the growth
        // (see `TuiCore::resync_window`).
        core.resync_window();
        if window.start() > before {
            // The window released entries ABOVE the band top (an over-budget
            // slide, or the tail window after returning to the live end): the
            // search walk's "newest N entries above the band" probe progress
            // no longer describes the region — it grew at its bottom — so the
            // walk restarts its probe (newest first, bounded by its budget).
            alt.search.walk.reset_probe();
        }
    }
    moved
}
