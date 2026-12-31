use super::*;

impl Default for TranscriptWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptWindow {
    pub fn new() -> Self {
        Self {
            start: 0,
            following: false,
            hold_top: false,
            payload: PayloadCache::default(),
            installed: None,
        }
    }

    /// [`regular_window_start`] over the cached payload bytes: same hysteresis
    /// (keep the current start until the exact tail drifts a full window),
    /// but the tail budget is planned from cached per-entry sizes instead of
    /// re-measuring up to 512 entries per frame.
    pub fn regular_start(&mut self, entries: &[ChatEntry], current: usize) -> usize {
        self.regular_start_tracked(entries, current, None)
    }

    /// [`Self::regular_start`] with the transcript content epoch: a settled
    /// epoch reuses the range/tail memos without a per-entry revision scan.
    pub fn regular_start_tracked(
        &mut self,
        entries: &[ChatEntry],
        current: usize,
        entry_epoch: Option<u64>,
    ) -> usize {
        self.regular_start_tracked_with_delta(entries, current, entry_epoch, None)
    }

    /// [`Self::regular_start_tracked`] with the per-entry delta the app
    /// recorded since the previous sync (see [`EntryDelta`]).
    pub fn regular_start_tracked_with_delta(
        &mut self,
        entries: &[ChatEntry],
        current: usize,
        entry_epoch: Option<u64>,
        delta: Option<EntryDelta>,
    ) -> usize {
        self.payload.begin_sync(entry_epoch, delta);
        if entries.len() <= TRANSCRIPT_WINDOW_MAX_ENTRIES {
            return 0;
        }
        let current = current.min(entries.len().saturating_sub(1));
        let exact = self.payload.tail_start(
            entries,
            TRANSCRIPT_WINDOW_MAX_ENTRIES,
            TRANSCRIPT_WINDOW_MAX_BYTES,
        );
        if exact < current || exact.saturating_sub(current) >= TRANSCRIPT_WINDOW_MAX_ENTRIES {
            exact
        } else {
            current
        }
    }

    /// Whether the current slice differs from the last installed one. The
    /// fingerprint is the entries' RENDER identity (the same fields the
    /// container's private `EntryTag` compares, including
    /// `ToolExecution::{pending, duration_ms, is_error, started_at}` and the
    /// `RawRender` phase), not the payload-byte identity: an in-place
    /// pending→settled flip or a duration update reinstalls even when every
    /// payload pointer/length is unchanged. `entry_epoch` is the transcript
    /// content epoch that lets a settled window answer from the memo without a
    /// scan; it must move whenever the entry list may have changed.
    pub fn should_install(&mut self, entries: &[ChatEntry], entry_epoch: u64) -> bool {
        self.payload.set_epoch(Some(entry_epoch));
        Some(self.install_key(entries)) != self.installed
    }

    /// Record that the current slice is now committed to the container under
    /// `entry_epoch`. The entry data did not move at install time, so the
    /// render memo stays valid.
    pub fn mark_installed(&mut self, entries: &[ChatEntry], entry_epoch: u64) {
        self.payload.set_epoch(Some(entry_epoch));
        self.installed = Some(self.install_key(entries));
    }

    fn install_key(&mut self, entries: &[ChatEntry]) -> InstalledSliceKey {
        let start = self.start.min(entries.len());
        let fingerprint = self
            .payload
            .render_fingerprint(entries, start, entries.len());
        InstalledSliceKey {
            start,
            len: entries.len() - start,
            fingerprint,
            theme: crate::theme::Theme::generation(),
        }
    }

    /// Drop the per-entry caches (a prepend shifts every index; a reset
    /// replaces the list).
    pub fn reset_payload_cache(&mut self) {
        self.payload.reset();
    }

    /// Forget all per-session window state: `/clear`, `/new`, fork or a
    /// session switch replaces the transcript wholesale, and the outgoing
    /// session's payload cache and installed-slice key must not survive even
    /// when the incoming list happens to reach the same length (the old
    /// `ensure_len` early return left stale per-entry bytes behind).
    pub fn reset_for_session(&mut self) {
        self.start = 0;
        self.following = false;
        self.hold_top = false;
        self.payload.reset();
        self.installed = None;
    }

    /// Payload traversal work of the most recent [`Self::sync`] call
    /// (test/probe seam; a steady window reports all zeroes).
    pub fn last_payload_work(&self) -> PayloadScanWork {
        self.payload.work
    }

    /// First entry index of the materialized window.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Hold (or release) the band's top for the live search walk; see the
    /// field docs. Refreshed by the loop before every [`Self::sync`].
    pub fn set_hold_top(&mut self, hold: bool) {
        self.hold_top = hold;
    }

    /// Whether the band's top is currently held (diagnostics/tests).
    pub fn hold_top(&self) -> bool {
        self.hold_top
    }

    /// Materialize the whole resident list (window start 0). The backward
    /// search walk prepends the page it found, so covering that page means
    /// covering everything resident; the walk's own byte bound is what keeps
    /// the step bounded.
    pub fn materialize_from_oldest(&mut self) {
        self.start = 0;
    }

    /// Materialize from `start` upward (the walk found its match in a
    /// resident but unmaterialized slice at this index): the band becomes
    /// `entries[start..]`, exactly like a prepend's shift leaves it.
    /// Saturates, so a stale index can never move the top forward.
    pub fn materialize_from(&mut self, start: usize) {
        self.start = start.min(self.start);
    }

    /// Set the first materialized entry directly. The regular (main-screen)
    /// bounded fallback plans through [`regular_window_start`] and installs the
    /// result here; the windowed path keeps using [`Self::sync`].
    pub fn set_start(&mut self, start: usize) {
        self.start = start;
    }

    /// Shift the window's first entry index by `inserted` (the paged
    /// load-more prepend: older entries are inserted at the FRONT of the live
    /// list, so the same materialized slice lives `inserted` entries further
    /// in; see [`prepend_older_entries`]). Saturating: a reset window (`/clear`)
    /// shifted past `usize::MAX` is clamped, and [`Self::sync`] re-plans it.
    /// `hold_top` is a flag, not an index, so it needs no adjustment: the
    /// held position is "wherever the band top is", which this shift keeps.
    pub fn shift_start(&mut self, inserted: usize) {
        self.start = self.start.saturating_add(inserted);
    }

    /// The slice of `entries` that must be materialized for the current
    /// viewport state; empty when there are no entries.
    pub fn slice<'a>(&self, entries: &'a [ChatEntry]) -> &'a [ChatEntry] {
        let start = self.start.min(entries.len());
        &entries[start..]
    }

    /// Re-plan the window against the live viewport state. Returns `true`
    /// when the window MOVED (the caller re-slices the container and
    /// re-anchors the scroll pin through [`TuiCore::resync_window`]).
    pub fn sync(&mut self, entries: &[ChatEntry], core: &TuiCore) -> bool {
        self.sync_tracked(entries, core, None)
    }

    /// [`Self::sync`] with the transcript content epoch. The app passes its
    /// content revision so a settled window's tail/window planning answers
    /// from the range memos without a per-entry fingerprint scan; `None`
    /// keeps the conservative per-call scan (test/direct callers).
    pub fn sync_tracked(
        &mut self,
        entries: &[ChatEntry],
        core: &TuiCore,
        entry_epoch: Option<u64>,
    ) -> bool {
        self.sync_tracked_with_delta(entries, core, entry_epoch, None)
    }

    /// [`Self::sync_tracked`] with the app's per-entry mutation delta since
    /// the previous sync (see [`EntryDelta`]); the delta lets the payload /
    /// install caches re-read only the entries that moved.
    pub fn sync_tracked_with_delta(
        &mut self,
        entries: &[ChatEntry],
        core: &TuiCore,
        entry_epoch: Option<u64>,
        delta: Option<EntryDelta>,
    ) -> bool {
        self.payload.begin_sync(entry_epoch, delta);
        let total = entries.len();
        if self.start > total {
            // Transcript reset (`/clear`, session switch): both the window
            // and the container snap back to empty and grow from there. The
            // defense-in-depth branch also drops the installed-slice key: a
            // stale key would otherwise short-circuit the first install of
            // the incoming (shorter/same-length) list.
            self.start = 0;
            self.following = false;
            self.payload.reset();
            self.installed = None;
            return true;
        }
        if total == 0 {
            self.following = core.is_following();
            return false;
        }
        let following = core.is_following();
        let previous_following = self.following;
        let next = if following {
            let exact = self.payload.tail_start(
                entries,
                TRANSCRIPT_WINDOW_MAX_ENTRIES,
                TRANSCRIPT_TAIL_BYTES,
            );
            if !previous_following {
                // Returning to the live end: release everything above the
                // tail budget in this one step (the LRU side of the window).
                exact
            } else if exact > self.start {
                // Over budget while following: trim in chunks so a streamed
                // entry does not move the window (and rebuild its blocks) on
                // every message 鈥?unless the window is already over the byte
                // budget, where the budget must bind THIS frame (an oversized
                // entry otherwise keeps the window over budget for many
                // chunks).
                let over_budget =
                    self.payload.window_bytes(entries, self.start, total) > TRANSCRIPT_TAIL_BYTES;
                if over_budget {
                    exact
                } else {
                    (self.start + TRANSCRIPT_WINDOW_STEP_ENTRIES).min(exact)
                }
            } else if exact < self.start {
                // The transcript shortened or the cached window sits below the
                // exact tail: grow back to the exact tail window.
                exact
            } else {
                self.start
            }
        } else {
            let count = total - self.start;
            let bytes = self.payload.window_bytes(entries, self.start, total);
            let rows = core.rows().max(1);
            let dock = core.dock_height().min(rows.saturating_sub(1));
            let viewport_rows = rows.saturating_sub(dock).max(1);
            let band_rows = core.frame_buffer_length();
            // Whole-band average rows per entry, rounded UP: the release's
            // `gap / rows_per_entry` estimate must not over-drop a
            // uniform-height band (see [`band_rows_per_entry`]).
            let rows_per_entry = band_rows_per_entry(band_rows, count);
            advance_window(
                self.start,
                total,
                bytes,
                core.visible_top(),
                viewport_rows,
                rows_per_entry,
                core.scroll_offset() > 0,
            )
        };
        self.following = following;
        // The search walk's hold (see `set_hold_top`) only ever blocks the
        // window from moving the top FORWARD: extending the band upward, or a
        // reset to a smaller list, still runs (both move `next` at or below
        // the held top, and a moving reset is clamped by `.min(total)` below).
        let next = if self.hold_top {
            next.min(self.start)
        } else {
            next
        };
        if next != self.start {
            self.start = next.min(total);
            return true;
        }
        false
    }
}

/// Quantized wall-clock tick of the newest pending tool block (`Elapsed`
/// tail) in the MATERIALIZED band, or 0 when none is running.
///
/// The scan starts at the window's first materialized entry, so a pending
/// block in an older scrolled band keeps ticking instead of freezing when it
/// falls out of the last [`TRANSCRIPT_WINDOW_MAX_ENTRIES`] entries. The
/// pre-window default start (0 before the first sync) costs one O(transcript)
/// scan on the first dirty frame; every later frame uses the planned band.
pub(crate) fn live_tool_timer_tick(entries: &[ChatEntry], band_start: usize) -> u64 {
    let start = band_start.min(entries.len());
    let mut tick = 0u64;
    for entry in &entries[start..] {
        if let ChatEntry::ToolExecution {
            pending: true,
            duration_ms: None,
            started_at: Some(started),
            ..
        } = entry
        {
            tick = tick.max(started.elapsed().as_millis() as u64 / 100);
        }
    }
    tick
}

impl ChatBlockCache {
    pub fn new(tools_expanded: Arc<AtomicBool>, hide_thinking: bool) -> Self {
        Self {
            primed: false,
            settings_epoch: 0,
            live_tick: 0,
            hide_thinking,
            // Upstream `SETTINGS_DEFAULTS.outputPad` is 1.
            output_pad: 1,
            hidden_label: None,
            tools_expanded,
            blocks: Vec::new(),
            retired: std::collections::HashMap::new(),
            window_start: 0,
            truncation_start: 0,
            truncation_load_key: None,
            revisions_cache: None,
        }
    }

    fn fresh_container(&self) -> ChatContainer {
        let mut container = ChatContainer::new();
        container.set_tools_expanded(Arc::clone(&self.tools_expanded));
        container.set_output_pad(self.output_pad);
        if self.hide_thinking {
            container.set_hide_thinking(true);
        }
        if let Some(label) = &self.hidden_label {
            container.set_hidden_thinking_label(Some(label.clone()));
        }
        container
    }

    fn revision(&self, entry: &ChatEntry, user_before: bool) -> u64 {
        Self::revision_for(entry, user_before, self.settings_epoch, self.live_tick)
    }

    fn revision_for(
        entry: &ChatEntry,
        user_before: bool,
        settings_epoch: u64,
        live_tick: u64,
    ) -> u64 {
        let mut hash =
            crate::core::mix_content_revision(entry_render_revision(entry), u64::from(user_before));
        hash = crate::core::mix_content_revision(hash, settings_epoch);
        if let ChatEntry::ToolExecution {
            pending: true,
            started_at: Some(_),
            ..
        } = entry
        {
            // The pending block's Elapsed tail is wall-clock state that is not
            // part of the entry payload; the quantized tick is a render input.
            hash = crate::core::mix_content_revision(hash, live_tick);
        }
        hash
    }

    /// Rebuild every block container for a changed render posture
    /// (`hideThinkingBlock` / hidden label). The old implementation reset the
    /// cache (`primed = false`), which left `SharedChat` on the whole-container
    /// path until the next structural install — every streaming token then
    /// re-rendered the entire materialized band. Rebuilding in place keeps the
    /// cache primed: the settings epoch moves every block revision, so the
    /// next frame re-renders all blocks once and streaming resumes per block.
    fn rebuild_for_settings(&mut self) {
        if !self.primed {
            return;
        }
        let tools = Arc::clone(&self.tools_expanded);
        let hide_thinking = self.hide_thinking;
        let output_pad = self.output_pad;
        let hidden_label = self.hidden_label.clone();
        let settings_epoch = self.settings_epoch;
        let live_tick = self.live_tick;
        for slot in &mut self.blocks {
            let mut container = ChatContainer::new();
            container.set_tools_expanded(Arc::clone(&tools));
            container.set_output_pad(output_pad);
            if hide_thinking {
                container.set_hide_thinking(true);
            }
            if let Some(label) = &hidden_label {
                container.set_hidden_thinking_label(Some(label.clone()));
            }
            container.set_entries(std::slice::from_ref(&slot.entry));
            slot.container = container;
            slot.caches_released = false;
            slot.revision =
                Self::revision_for(&slot.entry, slot.user_before, settings_epoch, live_tick);
        }
    }

    /// Bump the frame-time render epoch (Ctrl+O / `ctx.ui.setToolsExpanded`):
    /// every block's rendered rows can move without an entry edit, so every
    /// block revision moves and TuiCore re-renders the blocks (the tool
    /// components read the live expansion cell during render).
    pub fn bump_render_epoch(&mut self) {
        self.settings_epoch = self.settings_epoch.wrapping_add(1);
        let settings_epoch = self.settings_epoch;
        let live_tick = self.live_tick;
        for slot in &mut self.blocks {
            slot.revision =
                Self::revision_for(&slot.entry, slot.user_before, settings_epoch, live_tick);
        }
    }

    /// Publish the quantized live-tool tick. Pending tool blocks get a new
    /// revision, so the frame renderer re-renders only those blocks.
    pub fn set_live_tick(&mut self, tick: u64) {
        if self.live_tick == tick {
            return;
        }
        self.live_tick = tick;
        let settings_epoch = self.settings_epoch;
        let live_tick = self.live_tick;
        for slot in &mut self.blocks {
            if !matches!(
                &slot.entry,
                ChatEntry::ToolExecution {
                    pending: true,
                    started_at: Some(_),
                    ..
                }
            ) {
                continue;
            }
            slot.revision =
                Self::revision_for(&slot.entry, slot.user_before, settings_epoch, live_tick);
        }
    }

    /// Publish the materialized entry slice anchored at absolute transcript
    /// index 0. Test/direct-call convenience wrapper for
    /// [`Self::set_entries_windowed`].
    pub fn set_entries(&mut self, entries: &[ChatEntry]) {
        self.set_entries_windowed(entries, 0);
    }

    /// Publish the truncation row's inputs (PIR-TUI-027): the absolute index of
    /// the first materialized entry and the chord that loads older history.
    ///
    /// `absolute_start` is `0` whenever the whole transcript is materialized
    /// (the row is then suppressed), and equals the window start otherwise, so
    /// the count the row shows is exactly the number of entries not on screen.
    /// [`Self::block_revisions`] folds both inputs into block 0's revision, so
    /// a changed count or key repaints the lead row on the next frame while a
    /// steady window keeps reusing the cached rows.
    pub fn set_truncation(&mut self, absolute_start: usize, load_key: Option<String>) {
        if self.truncation_start == absolute_start && self.truncation_load_key == load_key {
            return;
        }
        self.truncation_start = absolute_start;
        self.truncation_load_key = load_key;
        self.revisions_cache = None;
    }

    /// First materialized transcript index (the truncation count the lead row
    /// reports; test/diagnostic seam).
    pub fn truncation_start(&self) -> usize {
        self.truncation_start
    }

    /// The truncation row the band paints above block 0, without terminal
    /// styling (`None` when the whole transcript is materialized). This is the
    /// row `SharedChat::render_into` emits first, and the exact text a screen
    /// dump must show once a session crosses the window cap.
    pub fn truncation_hint_text(&self) -> Option<String> {
        self.lead_rows()
            .map(|row| crate::ansi::strip_ansi(&row))
            .filter(|text| !text.trim().is_empty())
    }

    /// The styled lead row painted above block 0 (currently just the
    /// truncation hint; `None` when nothing is truncated). Called on the render
    /// path, so it builds at most one row.
    fn lead_rows(&self) -> Option<String> {
        if self.truncation_start == 0 || self.blocks.is_empty() {
            return None;
        }
        let key = self.truncation_load_key.as_deref();
        Some(crate::theme::with_theme(|theme| {
            crate::messages::transcript_truncation_hint(theme, self.truncation_start, key)
        }))
    }

    /// Publish the materialized entry slice and its ABSOLUTE transcript
    /// origin (window start). Called when the app installs a slice / moves
    /// the window — not on steady frames.
    ///
    /// Slots are matched by absolute entry index + render revision, so an
    /// entry that is dropped from one window and materialized again by a
    /// later one (search reveal, history paging) keeps its container and
    /// every memoized row instead of rebuilding. Slots that leave the window
    /// are retained in `retired` up to [`CHAT_BLOCK_RETENTION_MAX`].
    pub fn set_entries_windowed(&mut self, entries: &[ChatEntry], window_start: usize) {
        // PIR-TUI-027: the window origin IS the truncation count — entries
        // `[0, window_start)` are not in the band, and the lead row must say
        // so. Kept in step here (rather than requiring every caller to call
        // `set_truncation` first) so no install path can publish a silent
        // truncation.
        self.truncation_start = window_start;
        // Retire the current window's slots under their absolute indices.
        let old_start = self.window_start;
        for (index, slot) in std::mem::take(&mut self.blocks).into_iter().enumerate() {
            self.retired.insert(old_start + index, slot);
        }
        self.window_start = window_start;
        // NOTE: the retention cap is enforced AFTER the reuse pass below. The
        // slots just retired are precisely the ones an entry that STAYS in
        // the window is matched against (a slide changes positions, not
        // absolute indices), so enforcing the cap here drops all of them
        // before a single reuse can happen: every slide step then takes the
        // fresh-container path for every entry and rebuilds one
        // `ChatContainer` (and its per-entry component tree) per materialized
        // block. The bound itself is unchanged: what remains in `retired`
        // after the pass is the slots OUTSIDE the new window, and that set is
        // capped/cleared exactly as before. The slide-install reuse is pinned by
        // `production_band_frames_keep_the_block_path_allocation_flat`
        // (tests/tui_frame_reuse.rs), which compares it against a cold
        // install's per-entry rebuild cost.
        let mut user_before = false;
        for (index, entry) in entries.iter().enumerate() {
            let revision = self.revision(entry, user_before);
            let absolute = window_start + index;
            let mut old = self.retired.remove(&absolute);
            let reuse = old
                .as_ref()
                .is_some_and(|slot| slot.revision == revision && slot.user_before == user_before);
            let slot = if reuse {
                // Same revision == same render inputs: the retained container
                // (and its committed children + row caches) already renders
                // exactly this entry. Do NOT re-feed the live entry: its
                // buffers can be a different allocation than the slot-owned
                // clone the container's tags point at, and a feed would only
                // force a rebuild.
                // The reuse test above already proved the slot present. An
                // absent slot is impossible here; the fresh slot keeps this
                // production source infallible.
                old.take().unwrap_or_else(|| ChatBlockSlot {
                    entry: entry.clone(),
                    revision,
                    user_before,
                    container: self.fresh_container(),
                    caches_released: false,
                })
            } else {
                let mut container = match old {
                    // A changed entry at the same absolute index reuses its
                    // container so the retained-child diff keeps unchanged
                    // children. Raw blocks are recreated from scratch: the
                    // private EntryTag does not compare `RawToolRender::is_error`,
                    // so a reused container would retain the old error/success
                    // paint.
                    Some(mut slot) if !matches!(entry, ChatEntry::Raw { .. }) => {
                        let mut container =
                            std::mem::replace(&mut slot.container, ChatContainer::new());
                        container.set_tools_expanded(Arc::clone(&self.tools_expanded));
                        container
                    }
                    _ => self.fresh_container(),
                };
                let new_entry = entry.clone();
                if !matches!(entry, ChatEntry::Raw { .. }) {
                    // Feed the retained child diff while the OLD slot entry is
                    // still alive: its committed `TextTag` points at that
                    // buffer, so dropping it first would leave a tag whose
                    // pointer the allocator could recycle.
                    container.set_entries(std::slice::from_ref(&new_entry));
                }
                ChatBlockSlot {
                    entry: new_entry,
                    revision,
                    user_before,
                    container,
                    caches_released: false,
                }
            };
            self.blocks.push(slot);
            user_before |= matches!(entry, ChatEntry::User(_));
        }
        // Enforce the retention bound on the slots the pass did NOT adopt:
        // entries outside the new window. (Running this before the pass would
        // drop the very slots the pass matches against — see the note above.)
        if self.retired.len() > CHAT_BLOCK_RETENTION_MAX {
            self.retired.clear();
        }
        self.release_rendered_caches_behind_tail();
        self.primed = true;
    }

    /// Drop the rendered-row caches of every materialized block behind the
    /// retained tail window (see [`BLOCK_RENDER_CACHE_TAIL_ENTRIES`]).
    ///
    /// The release is a `ChatContainer` swap: the container's whole point is
    /// its children's row caches, and a fresh container is exactly the shape a
    /// first-ever block has. The slot keeps its entry payload, revision and
    /// spacer state, so:
    ///
    /// - [`ChatBlockCache::block_revisions`] is unchanged (the frame cache's
    ///   identity does not move — no row is repainted);
    /// - a later render of the block re-feeds the SAME entry and rebuilds the
    ///   identical children and rows (a cache miss, never a different result);
    /// - the live tail's in-place streaming patch still has its retained
    ///   handles (the tail is inside the window, and a patched slot clears
    ///   `caches_released`).
    ///
    /// Only the caches are released: in the live turn loop this is what makes
    /// per-turn retained heap stop growing with the session (every turn
    /// appends to the tail and pushes one older entry's rendered rows out).
    fn release_rendered_caches_behind_tail(&mut self) {
        let cutoff = self
            .blocks
            .len()
            .saturating_sub(BLOCK_RENDER_CACHE_TAIL_ENTRIES);
        if cutoff == 0 {
            return;
        }
        // Everything a fresh container bakes at construction; captured before
        // the loop borrows `self.blocks` mutably.
        let tools = Arc::clone(&self.tools_expanded);
        let output_pad = self.output_pad;
        let hide_thinking = self.hide_thinking;
        let hidden_label = self.hidden_label.clone();
        for slot in &mut self.blocks[..cutoff] {
            if slot.caches_released {
                continue;
            }
            let mut container = ChatContainer::new();
            container.set_tools_expanded(Arc::clone(&tools));
            container.set_output_pad(output_pad);
            if hide_thinking {
                container.set_hide_thinking(true);
            }
            if let Some(label) = &hidden_label {
                container.set_hidden_thinking_label(Some(label.clone()));
            }
            slot.container = container;
            slot.caches_released = true;
        }
    }

    /// Retained per-entry render-cache state as `(blocks, released)`: how many
    /// blocks the cache holds and how many of them had their rendered rows
    /// released (test seam for [`BLOCK_RENDER_CACHE_TAIL_ENTRIES`]).
    #[doc(hidden)]
    pub fn render_cache_retention(&self) -> (usize, usize) {
        (
            self.blocks.len(),
            self.blocks
                .iter()
                .filter(|slot| slot.caches_released)
                .count(),
        )
    }

    /// Shift every cached ABSOLUTE index by `inserted`: the paged load-more
    /// prepend spliced `inserted` older entries at the FRONT of the live list
    /// ([`prepend_older_entries`], which shifts the window start and the live
    /// indices the same way).
    ///
    /// Neither the block sequence nor any slot's render identity changes: each
    /// resident entry simply lives `inserted` further in, so the window origin
    /// and the retired slots' keys move with it. Without this the next
    /// [`Self::set_entries_windowed`] matches no retired slot — every entry's
    /// absolute index is new — and rebuilds one `ChatContainer` per
    /// materialized block (up to [`TRANSCRIPT_WINDOW_MAX_ENTRIES`] per page).
    /// The match rule itself is untouched: it still keys on absolute index +
    /// revision, it just receives indices that stayed truthful.
    pub fn shift_indices(&mut self, inserted: usize) {
        if inserted == 0 {
            return;
        }
        // Keys are distinct before and after (the inserted range has no slots
        // yet), so the shifted set cannot collide.
        self.retired = std::mem::take(&mut self.retired)
            .into_iter()
            .map(|(index, slot)| (index.saturating_add(inserted), slot))
            .collect();
        self.window_start = self.window_start.saturating_add(inserted);
        // The first materialized entry is the same entry, now `inserted`
        // further in; the truncation count it publishes moves with it.
        self.truncation_start = self.truncation_start.saturating_add(inserted);
        // Block 0's frame identity folds the lead row (truncation count), so
        // the cached revision vector must be rebuilt.
        self.revisions_cache = None;
    }

    /// Patch one materialized slot in place (the per-token streaming fast path
    /// bypasses `set_entries`). `block_index` is relative to the window slice.
    pub fn patch_entry(&mut self, block_index: usize, entry: &ChatEntry) {
        if !self.primed {
            return;
        }
        let Some(slot) = self.blocks.get_mut(block_index) else {
            return;
        };
        let revision =
            Self::revision_for(entry, slot.user_before, self.settings_epoch, self.live_tick);
        if slot.revision == revision {
            return;
        }
        if matches!(entry, ChatEntry::Raw { .. }) {
            let mut container = ChatContainer::new();
            container.set_tools_expanded(Arc::clone(&self.tools_expanded));
            container.set_output_pad(self.output_pad);
            if self.hide_thinking {
                container.set_hide_thinking(true);
            }
            if let Some(label) = &self.hidden_label {
                container.set_hidden_thinking_label(Some(label.clone()));
            }
            slot.container = container;
        } else {
            // Apply the new entry before replacing (and dropping) the old
            // slot-owned text buffer the container's committed tag points at.
            slot.container.set_entries(std::slice::from_ref(entry));
        }
        slot.entry = entry.clone();
        slot.revision = revision;
        // A patched block is live again (its container was just re-fed).
        slot.caches_released = false;
    }

    /// Incremental live-stream patch: append the exact bytes the event loop
    /// appended to the transcript entry onto this slot's OWN accumulator, then
    /// feed the container its retained entry. The slot buffer keeps its
    /// allocation identity across deltas, so `ChatContainer`'s
    /// `appended_text` fast path receives the delta alone instead of
    /// re-parsing the whole accumulated body (`patch_entry` used to replace
    /// the slot with a fresh clone, which defeated that pointer check).
    ///
    /// The length check is the resync guard: if this slot missed an install
    /// (or the caller passed the wrong deltas) the fast path falls back to the
    /// full copy in [`Self::patch_entry`].
    pub fn patch_streaming_delta(
        &mut self,
        block_index: usize,
        entry: &ChatEntry,
        text_delta: &str,
        thinking_delta: &str,
    ) {
        if !self.primed {
            return;
        }
        let Some(slot) = self.blocks.get(block_index) else {
            return;
        };
        let in_sync = match (&slot.entry, entry) {
            (
                ChatEntry::Streaming {
                    text: slot_text,
                    thinking: slot_thinking,
                    ..
                },
                ChatEntry::Streaming { text, thinking, .. },
            ) => {
                slot_text.len().checked_add(text_delta.len()) == Some(text.len())
                    && slot_thinking.len().checked_add(thinking_delta.len()) == Some(thinking.len())
            }
            _ => false,
        };
        if !in_sync {
            self.patch_entry(block_index, entry);
            return;
        }
        let revision = {
            let slot = &mut self.blocks[block_index];
            let ChatEntry::Streaming { text, thinking, .. } = &mut slot.entry else {
                return;
            };
            text.push_str(text_delta);
            thinking.push_str(thinking_delta);
            let revision = Self::revision_for(
                &slot.entry,
                slot.user_before,
                self.settings_epoch,
                self.live_tick,
            );
            slot.container
                .set_entries(std::slice::from_ref(&slot.entry));
            slot.caches_released = false;
            revision
        };
        self.blocks[block_index].revision = revision;
    }

    pub fn reset(&mut self) {
        self.blocks.clear();
        self.retired.clear();
        self.window_start = 0;
        self.primed = false;
    }

    pub fn set_hide_thinking(&mut self, hide_thinking: bool) {
        if self.hide_thinking == hide_thinking {
            return;
        }
        self.hide_thinking = hide_thinking;
        self.settings_epoch = self.settings_epoch.wrapping_add(1);
        self.rebuild_for_settings();
    }

    /// Move `outputPad` (upstream `onOutputPadChange`): every materialized
    /// block is re-committed under the new inset and every block revision
    /// moves, so the very next frame repaints the transcript.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        if self.output_pad == output_pad {
            return;
        }
        self.output_pad = output_pad;
        self.settings_epoch = self.settings_epoch.wrapping_add(1);
        self.rebuild_for_settings();
    }

    pub fn set_hidden_label(&mut self, label: Option<String>) {
        if self.hidden_label == label {
            return;
        }
        self.hidden_label = label;
        self.settings_epoch = self.settings_epoch.wrapping_add(1);
        self.rebuild_for_settings();
    }

    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// The installed block sequence's origin identity (see
    /// [`crate::core::Component::content_blocks_origin`]): the ABSOLUTE
    /// transcript index the first block is anchored at plus the block count,
    /// mixed into one value. Unprimed returns `None` (the component then
    /// stays on the whole-container cache path). Folding the count in keeps a
    /// same-origin append from aliasing a previous frame whose blocks shifted
    /// position without the origin moving (window `start` changes on every
    /// position shift, so this is belt-and-braces).
    #[doc(hidden)]
    pub fn origin_key(&self) -> Option<u64> {
        if !self.primed {
            return None;
        }
        Some(crate::core::mix_content_revision(
            self.window_start as u64,
            self.blocks.len() as u64,
        ))
    }

    /// Test seam: `(ptr, len, capacity)` of one slot's live text accumulator.
    /// [`Self::patch_streaming_delta`] must keep this allocation alive across
    /// deltas (a clone-per-delta replacement resets `capacity` to `len`).
    #[doc(hidden)]
    pub fn block_streaming_text_tag(&self, index: usize) -> Option<(usize, usize, usize)> {
        let ChatEntry::Streaming { text, .. } = &self.blocks.get(index)?.entry else {
            return None;
        };
        Some((text.as_ptr() as usize, text.len(), text.capacity()))
    }

    pub fn block_revisions(&mut self) -> Option<Arc<[u64]>> {
        if !self.primed {
            return None;
        }
        let mut hash = self.blocks.len() as u64;
        for slot in &self.blocks {
            hash = crate::core::mix_content_revision(hash, slot.revision);
        }
        // The truncation lead row is part of block 0's rendered identity, so
        // its state belongs in the cache key too (otherwise a frame whose
        // entries are unchanged but whose lead row moved would reuse the
        // cached vector and keep painting the stale row). `lead_revision`
        // already folds in the load-key bytes, and is `0` when nothing is
        // truncated so an untruncated band's keys stay exactly as before.
        let lead = self.lead_revision();
        if lead != 0 {
            hash = crate::core::mix_content_revision(hash, lead);
        }
        if let Some((len, cached_hash, cached)) = &self.revisions_cache {
            if *len == self.blocks.len() && *cached_hash == hash {
                return Some(Arc::clone(cached));
            }
        }
        let revisions: Arc<[u64]> = self
            .blocks
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                // Block 0 also owns the truncation lead row (PIR-TUI-027), so
                // its frame identity must move whenever that row's text does.
                if index == 0 {
                    crate::core::mix_content_revision(slot.revision, lead)
                } else {
                    slot.revision
                }
            })
            .collect::<Vec<_>>()
            .into();
        self.revisions_cache = Some((self.blocks.len(), hash, Arc::clone(&revisions)));
        Some(revisions)
    }

    /// Revision contribution of the truncation lead row, folded into block 0's
    /// frame identity (see [`Self::block_revisions`]). `0` when nothing is
    /// truncated, so an untruncated band's revisions stay byte-identical to
    /// the pre-PIR-TUI-027 values.
    fn lead_revision(&self) -> u64 {
        if self.truncation_start == 0 || self.blocks.is_empty() {
            return 0;
        }
        let mut hash = crate::core::mix_content_revision(
            0x5452_554e_4300_0001, // "TRUNC" domain tag: never collides with 0
            self.truncation_start as u64,
        );
        if let Some(key) = &self.truncation_load_key {
            for byte in key.as_bytes() {
                hash = crate::core::mix_content_revision(hash, u64::from(*byte));
            }
        }
        hash
    }

    /// Render one block into the frame's recycled canvas. `TuiCore` calls this
    /// only when the block's revision moved or its frame position changed.
    pub fn render_block(&mut self, index: usize, width: usize, out: &mut Rows<'_>) {
        // PIR-TUI-027: block 0 carries the truncation lead row above the band
        // (see `lead_rows`). It is part of this block's rows, so the frame
        // cache's "row 0 of this block changed" diff reaches it naturally.
        if index == 0 {
            if let Some(lead) = self.lead_rows() {
                push_padded_row(out, &lead, width);
            }
        }
        let Some(slot) = self.blocks.get_mut(index) else {
            return;
        };
        slot.container
            .set_entries(std::slice::from_ref(&slot.entry));
        // Rendering re-fills the slot's row caches, so it is no longer in the
        // "released" state (see `release_rendered_caches_behind_tail`): the
        // next install re-releases it if it is still behind the tail window.
        slot.caches_released = false;
        if slot.user_before && matches!(slot.entry, ChatEntry::User(_)) {
            // The full container inserts `Spacer::new(1)` before a USER entry
            // when an earlier user message exists; the per-entry container
            // sees no prefix, so the block cache owns that spacer row. The
            // other entry kinds ignore `user_before` in `build_entry` (their
            // Notice/Raw/Streaming branches push their own unconditional
            // Spacer), so injecting one here would duplicate that row.
            crate::core::push_blank(out, width);
        }
        slot.container.render_into(width, out);
    }
}
