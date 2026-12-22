use super::*;

pub fn should_prefetch_older(gate: OlderPrefetchGate) -> bool {
    let OlderPrefetchGate {
        windowed,
        scrolled,
        window_start,
        visible_top,
        viewport_rows,
        cursor_available,
        request_in_flight,
        already_prefetched,
    } = gate;
    if !windowed || !scrolled || request_in_flight || !cursor_available || already_prefetched {
        return false;
    }
    window_start == 0
        && visible_top
            <= viewport_rows
                .saturating_mul(OLDER_PREFETCH_VIEWPORTS)
                .max(1)
}

/// Prepend an older transcript chunk to the live entry list, shifting every
/// stored index by the inserted count.
///
/// The shift is what keeps the view anchored: `entries[window.start()..]` (the
/// slice the window manager materializes) is BIT-IDENTICAL right after the
/// prepend, so a frame rendered before the next [`TranscriptWindow::sync`]
/// paints exactly the rows it painted before, and the subsequent window
/// extension only grows the band ABOVE the view (the offset-from-end scroll
/// anchor is invariant under that). `streaming_entry`/`tool_entries` are the
/// loop's live indices; every one must be shifted or a later delta would land
/// on the wrong entry. Returns the number of entries inserted.
pub fn prepend_older_entries(
    entries: &mut Vec<ChatEntry>,
    chunk: Vec<ChatEntry>,
    window: &mut TranscriptWindow,
    streaming_entry: &mut Option<usize>,
    tool_entries: &mut std::collections::HashMap<String, usize>,
) -> usize {
    let inserted = chunk.len();
    if inserted == 0 {
        return 0;
    }
    if let Some(index) = streaming_entry.as_mut() {
        *index += inserted;
    }
    for index in tool_entries.values_mut() {
        *index += inserted;
    }
    window.shift_start(inserted);
    // The splice shifts every stored index; the per-entry payload cache
    // (aligned with the vector) is no longer valid.
    window.reset_payload_cache();
    entries.splice(0..0, chunk);
    inserted
}

/// The next page-sized slice of the resident-unmaterialized prefix a backward
/// search walk probes: the `max_entries`/`max_bytes`-capped run of entries
/// immediately ABOVE the band top that the walk has not probed yet, in index
/// order (`[from, to)` where `to` is the caller's slice end — the band top
/// minus the entries already probed). Byte-capped like the tail window
/// ([`tail_window_start`]'s scan shape), so one probe is one transcript page.
/// Returns `(from, payload_bytes)`; `from == to` when nothing is left.
pub fn resident_probe_slice(
    entries: &[ChatEntry],
    to: usize,
    max_entries: usize,
    max_bytes: usize,
) -> (usize, usize) {
    let mut from = to.min(entries.len());
    let mut bytes = 0usize;
    let mut count = 0usize;
    while from > 0 && count < max_entries {
        let entry_bytes = entry_payload_bytes(&entries[from - 1]);
        if count > 0 && bytes + entry_bytes > max_bytes {
            break;
        }
        from -= 1;
        bytes += entry_bytes;
        count += 1;
    }
    (from, bytes)
}

/// Probe one loaded older chunk for the live query (the backward search
/// walk's presence test): render `chunk` in the caller's scratch transcript
/// container at the live width and search those lines with the SAME corpus
/// and matcher the band search uses (`find_search_matches`).
///
/// The probe answers "does this page hold the query at all", which is all the
/// walk needs to decide whether to materialize it: once materialized, the
/// real band search (`finish_search_walk_check`) is the authority. The two
/// renders can only differ in blank separator rows — `ChatContainer`'s only
/// prefix-dependent output is the spacer before a first user message, and
/// blank lines carry no search text — so a probe hit the band render disagrees
/// with is handled (the walk resumes), and the scratch container's own
/// `hideThinking` posture is kept in step with the live one.
pub fn probe_older_page(
    probe: &mut ChatContainer,
    chunk: &[ChatEntry],
    query: &str,
    width: usize,
) -> bool {
    if chunk.is_empty() || altscreen_search::normalize_query(query).is_empty() {
        return false;
    }
    let trace = crate::search_trace::Timer::new();
    probe.set_entries(chunk);
    let lines = probe.render(width);
    let hit = !altscreen_search::find_search_matches(&lines, query).is_empty();
    trace.log(
        "walk_probe",
        &[
            ("entries", chunk.len() as u128),
            ("lines", lines.len() as u128),
            ("hit", hit as u128),
        ],
    );
    hit
}

impl OlderPages {
    /// The transcript was reset for a session switch (`/new`, `/resume`,
    /// `/fork`, `/import`, `/clone`, `/clear`, `/tree` navigation): the new
    /// session starts with no cursor, and the one read that may be on the wire
    /// belongs to the OUTGOING session. Its reply carries no session identity,
    /// so it is dropped when it lands ([`apply_older_page`]) instead of being
    /// prepended as ordinary history at the top of the new chat.
    ///
    /// `loading` stays true while that read is physically in flight, so the new
    /// session cannot put a second read on the wire — the shared single-read
    /// invariant the reply attribution relies on.
    pub fn mark_session_reset(&mut self) {
        self.cursor = None;
        self.failed = false;
        self.exhausted = false;
        self.notice_shown = false;
        self.prefetched_cursor = None;
        self.discard_reply = self.loading;
    }
}

pub fn apply_older_page(
    pages: &mut OlderPages,
    reply: OlderPageReply,
    transcript: OlderPageTranscript<'_>,
    search_state: OlderPageSearch<'_>,
) -> OlderPageEffect {
    let OlderPageReply {
        chunk,
        cursor,
        failed,
    } = reply;
    let OlderPageTranscript {
        entries,
        window,
        streaming_entry,
        tool_entries,
    } = transcript;
    let OlderPageSearch {
        search,
        probe,
        probe_width,
        hide_thinking,
    } = search_state;
    pages.loading = false;
    // The reply advances (or fails) the cursor this prefetch belonged to; the
    // next near-top frame may prefetch the new cursor.
    pages.prefetched_cursor = None;
    if pages.discard_reply {
        // The read was issued before a session switch (`mark_session_reset`).
        // At most one read is ever outstanding and the reset held the new
        // session back while it was physically in flight, so this reply can
        // only be the outgoing session's: drop it. Prepending it would put that
        // session's history at the top of the new one; the new session's cursor
        // arrives with its own open event.
        pages.discard_reply = false;
        return OlderPageEffect::Loaded;
    }
    let walk_owns_reply = search.walk.take_reply();
    if failed {
        // The error was already reported; keep the cursor so the user's next
        // scroll retries (no retry loop).
        pages.failed = true;
        if walk_owns_reply {
            search
                .walk
                .stop(altscreen_search::SearchWalkOutcome::Capped);
        }
        return OlderPageEffect::Loaded;
    }
    if chunk.is_empty() {
        // An empty chunk means the file start (`cursor: None`) OR a region
        // whose lines all failed to parse. The latter keeps paging only while
        // it makes progress; anything else terminates the walk, so the UI can
        // never spin on an empty page.
        match cursor {
            Some(next) if next < pages.cursor.unwrap_or(u64::MAX) => {
                pages.cursor = Some(next);
            }
            _ => {
                pages.exhausted = true;
                pages.cursor = None;
            }
        }
        if walk_owns_reply && pages.cursor.is_none() {
            // Nothing older exists: the walk searched the whole session — the
            // honest "No matches", not a partial.
            search
                .walk
                .stop(altscreen_search::SearchWalkOutcome::Exhausted);
        }
        return OlderPageEffect::Loaded;
    }
    // The walk's presence probe runs BEFORE the prepend (the chunk is moved
    // into the resident list); the prepend itself is the ordinary load-more
    // path, so the resident list stays contiguous and complete.
    let walk_hit = walk_owns_reply && {
        probe.set_hide_thinking(hide_thinking);
        probe_older_page(probe, &chunk, &search.query, probe_width)
    };
    let walked_bytes = walk_owns_reply.then(|| window_payload_bytes(&chunk, 0, chunk.len()));
    // Prepend with the index shift (see the helper): the materialized slice —
    // and with it the painted view — is unchanged until the window manager
    // extends it upward on the next sync.
    let inserted = prepend_older_entries(entries, chunk, window, streaming_entry, tool_entries);
    pages.cursor = cursor;
    if pages.cursor.is_none() {
        pages.exhausted = true;
    }
    if walk_owns_reply {
        if let Some(bytes) = walked_bytes {
            search.walk.note_page(bytes, inserted);
        }
        if walk_hit {
            // The walked page holds the query: materialize it (it was
            // prepended at the front, so the whole resident prefix is what
            // covering it means — the walk's byte bound keeps the step
            // bounded) and hold the band's top (in `sync_windowed_band`) so
            // the window rules cannot drop it before the band check.
            window.materialize_from_oldest();
            search.walk.note_reveal();
            return OlderPageEffect::Materialized;
        }
        if !search.walk.budget_left() {
            // The bound bound: older history stays unsearched, and the label
            // must say so.
            search
                .walk
                .stop(altscreen_search::SearchWalkOutcome::Capped);
        }
    } else if search.walk.is_walking() {
        // A page the walk did not probe landed immediately above the band top
        // (the scroll-up path's load, or a superseded walk's late reply): the
        // probe distance no longer describes the region, so the walk restarts
        // its prefix probe (newest first).
        search.walk.reset_probe();
    }
    OlderPageEffect::Loaded
}
