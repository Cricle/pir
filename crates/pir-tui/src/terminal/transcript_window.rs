//! Transcript window, chat-block cache and live-stream state.
//!
//! Extracted from `terminal.rs`; the facade re-exports every item so the
//! historical `pir_tui::terminal::…` paths keep working.

use super::*;

/// Bash-mode hint spliced into the editor top border while the composer is
/// in `!` shell mode (BASHMODE): the status bullet is `!`, the body says what
/// Enter/Esc do.
pub const BASH_STATUS_LABEL: &str = "BASH · shell · Enter runs · Esc exits";

/// Tail budget: payload bytes the window keeps materialized while the view
/// follows the end. 1 MiB holds hundreds of ordinary messages — far more than
/// a screenful — while staying inside the user's 20 MB interactive increment
/// budget and keeping the first transcript paint (the markdown parse of the
/// tail) inside the "usable screen in a couple of seconds" gate; 2 MiB
/// measured as the parse-latency driver on the 100 MB probe.
pub const TRANSCRIPT_TAIL_BYTES: usize = 1024 * 1024;

/// Historical soft minimum for the tail window's entry count. The strict byte
/// budget supersedes it: [`tail_window_start`] stops at the budget even when
/// that leaves fewer entries. Kept so callers/tests can name the old target;
/// a session of tiny messages still fills the window by bytes.
pub const TRANSCRIPT_TAIL_MIN_ENTRIES: usize = 64;

/// Hard entry cap on the materialized window, whatever the byte budget says.
///
/// PIR-TUI-019: lowering this to 128 was measured on the 100x5 soak and did
/// NOT move RSS (157.8 MB vs 158.2/154.2 at 512), so the cap is not the
/// resident driver and the ordinary-transcript shape stays at 512. The
/// duplicate whole-container rebuild behind the per-entry cache (below) was
/// the waste worth removing instead.
pub const TRANSCRIPT_WINDOW_MAX_ENTRIES: usize = 512;

/// Hard byte cap on the materialized window while the view is scrolled into
/// history (the release threshold; see [`advance_window`]): 4× the tail
/// budget, enough to page up through a few screens of history before the
/// rows above the view are released.
pub const TRANSCRIPT_WINDOW_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Entries materialized per on-demand step while scrolling up through history.
pub const TRANSCRIPT_WINDOW_STEP_ENTRIES: usize = 64;

/// Work counters behind [`TranscriptWindow::sync`]'s payload-byte cache — and
/// the honesty seam for fingerprint scans that the old counters hid.
///
/// - `entries_measured` / `payload_bytes_measured`: recursive
///   [`entry_payload_bytes`] calls (the args/details/images traversal) and
///   their summed bytes. A steady window reports zero; one changed entry
///   reports one.
/// - `revision_scans`: [`entry_payload_revision`] calls (the cheap per-entry
///   identity reads). These are NOT recursive payload measurements: the old
///   `PayloadScanWork` did not count them, so a "zero work" sync could still
///   walk the whole 512-entry band.
/// - `fingerprinted_entries`: entries visited by an exact delta / a full-range
///   revalidation. Block-summary range queries do not visit entries, so a
///   content frame with an [`EntryDelta`] reports only the changed entries.
///
/// A settled window (same entry epoch, same length) must report every field
/// zero: the range memos answer the tail/window/install queries without
/// touching the entries. With a delta the first sync after a one-entry change
/// reports `revision_scans == 1`; every later settled sync reports zero.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PayloadScanWork {
    pub entries_measured: u64,
    pub payload_bytes_measured: u64,
    pub revision_scans: u64,
    pub fingerprinted_entries: u64,
}

/// The entry-list delta since the last settled sync: the exact per-entry
/// version contract the window cache uses to avoid re-reading a settled band.
///
/// The app records in-place mutations by index and append/shrink transitions
/// by length (see `App::note_entry_changed` / `note_entries_resized`). A
/// cache sync that receives a delta re-reads only those entries and trusts the
/// cached per-entry revisions for the rest; a caller that omits the delta
/// (direct tests / third-party drivers) keeps the conservative full-range
/// revalidation. This is what makes `PayloadScanWork::revision_scans` grow by
/// a constant (the changed entries) instead of O(band) after a content change.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryDelta {
    /// Bounding box `[start, end)` of every range in
    /// [`Self::changed_ranges`]. Kept as the whole-delta summary, and as the
    /// only description a driver-built literal delta carries (the cache then
    /// falls back to it); the in-place mutation path records the exact ranges
    /// so two distant one-entry edits do not revalidate everything between
    /// them (P2-2).
    pub changed: Option<(usize, usize)>,
    /// Exact mutated ranges, sorted, disjoint and non-adjacent (see
    /// [`Self::note_range`]). Up to four fit inline; a fifth distinct range
    /// collapses the set back into [`Self::changed`] — a superset, so the
    /// cache stays correct at the old bounding-box cost.
    pub(crate) changed_ranges: [(usize, usize); 4],
    /// Number of valid entries in [`Self::changed_ranges`].
    pub(crate) changed_range_count: u8,
    /// First absolute index of a contiguous append (`old_len..`).
    pub appended_from: Option<usize>,
}

/// On-demand payload-byte cache for one [`TranscriptWindow`].
///
/// The window only needs bytes for the materialized band and for the tail
/// candidates it pages over (`[len - MAX_ENTRIES, len)` under the tail
/// budget), so entries above the band are never inspected. Each requested
/// entry is fingerprinted by [`entry_payload_revision`]; [`entry_payload_bytes`]
/// (the recursive JSON walk) runs only when that fingerprint moves or the
/// entry is first seen. [`EntryDelta`] names the entries the app mutated since
/// the previous sync, so a content frame re-reads those entries only; the
/// remaining per-entry versions feed 64-entry XOR block summaries
/// (`payload_blocks` / `render_blocks`), and a range fingerprint costs one
/// read per covering block plus the two partial edge blocks — never a
/// per-entry walk over the band. Range fingerprints and window results are
/// memoized on `(start, end, epoch)`, so a settled window answers `tail_start`
/// / `window_bytes` / `install_key` without touching an entry.
///
/// The per-entry vectors are indexed by absolute transcript index and grow
/// with the resident list (payload/render revisions, bytes, measured flags and
/// two validated-epoch arrays plus the block summaries), not a fixed
/// ~512-entry ring: the review corrected the old claim. Appending reuses the
/// prefix instead of resetting every entry; a prepend or session reset drops
/// the cache explicitly.
#[derive(Default)]
pub(crate) struct PayloadCache {
    pub(crate) len: usize,
    pub(crate) revisions: Vec<u64>,
    pub(crate) bytes: Vec<usize>,
    pub(crate) measured: Vec<bool>,
    /// Cached render identity per entry ([`entry_render_revision`]), kept
    /// alongside the payload revision so an install key in a settled window
    /// does not have to walk the band.
    pub(crate) render_revisions: Vec<u64>,
    /// Block-level XOR summaries of the payload revisions, 64 entries per
    /// block. A changed entry updates one block; a range fingerprint reads
    /// only the covering block summaries plus at most two partial blocks — a
    /// per-entry rolling fingerprint instead of an O(band) pointer walk.
    pub(crate) payload_blocks: Vec<u64>,
    pub(crate) render_blocks: Vec<u64>,
    /// Payload-byte sum of each 64-entry block, maintained next to the
    /// revision summaries by [`PayloadCache::recompute_block`]. `window_bytes`
    /// sums whole blocks in one read each and `tail_start` skips consumed
    /// blocks from the tail; neither walks the materialized band entry by
    /// entry per query (the old `[start, end)` loop and backward walk).
    pub(crate) block_bytes: Vec<usize>,
    /// The entry epoch (`App::transcript_epoch`) each entry's cached revision
    /// / bytes were last validated against. A query in the same epoch skips the
    /// per-entry `entry_payload_revision` read entirely; a new epoch refreshes
    /// only the entries the queried range covers (or the delta entries).
    pub(crate) validated: Vec<Option<u64>>,
    pub(crate) render_validated: Vec<Option<u64>>,
    /// Pending delta for the current epoch transition (see [`EntryDelta`]).
    pub(crate) delta: Option<EntryDelta>,
    /// Epoch whose unchanged-entry revisions are trusted globally (set after
    /// applying a delta). A later range query can then skip the re-read even
    /// though it covers entries the delta did not name.
    pub(crate) trusted_epoch: Option<u64>,
    /// `(start, end, revision fingerprint, bytes)` of the last window sum.
    pub(crate) last_window: Option<(usize, usize, u64, usize)>,
    /// `(entry count, max entries, budget, tail-range fingerprint, start)`.
    pub(crate) last_tail: Option<(usize, usize, usize, u64, usize)>,
    /// Small LRU of range fingerprints for the current and recent epochs. A
    /// settled sync re-asks the same tail/window/install ranges every frame;
    /// the memo answers them without a per-entry walk.
    pub(crate) range_memos: Vec<RangeMemo>,
    /// `(start, end, epoch, render fingerprint)` of the installed-slice
    /// identity. Render fields (`pending`, `duration_ms`, `is_error`,
    /// `RawRender::pending`, ...) are folded in; see
    /// [`entry_render_revision`].
    pub(crate) render_memo: Option<(usize, usize, Option<u64>, u64)>,
    /// The entry epoch of the current sync (see [`PayloadCache::begin_sync`]).
    pub(crate) epoch: Option<u64>,
    pub(crate) work: PayloadScanWork,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RangeMemo {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) epoch: Option<u64>,
    pub(crate) fingerprint: u64,
}

/// How many viewports before the materialized top the UI asks the worker to
/// prefetch the next older page. Deliberately earlier than
/// [`should_load_older`]'s two-viewport trigger: the page is usually parsed by
/// the time the user reaches the top, so the scroll does not wait on disk.
pub const OLDER_PREFETCH_VIEWPORTS: usize = 5;

/// Whether the scrolled view is close enough to the materialized top to
/// prefetch the next older page (the smooth-scroll companion of
/// [`should_load_older`]; pure, regression-tested).
///
/// Same windowed/scrolled/cursor gates as the load trigger, but fires with
/// [`OLDER_PREFETCH_VIEWPORTS`] of runway and takes `already_prefetched` so the
/// caller issues one command per cursor, not one per frame. The worker's page
/// cache also dedupes, so a duplicated command is harmless — this gate just
/// keeps the command queue quiet.
#[derive(Debug, Clone, Copy)]
pub struct OlderPrefetchGate {
    pub windowed: bool,
    pub scrolled: bool,
    pub window_start: usize,
    pub visible_top: usize,
    pub viewport_rows: usize,
    pub cursor_available: bool,
    pub request_in_flight: bool,
    pub already_prefetched: bool,
}

/// The transcript's paged load-more bookkeeping (one per attached session;
/// `None` cursor = the session is not paged, its prefix is exhausted, or the
/// cursor has not arrived yet). Owned by the event loop and passed through
/// [`apply_older_page`] / [`search_walk_step`], so the tests exercise the same
/// state machine the loop runs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OlderPages {
    /// Cursor the next read continues from.
    pub cursor: Option<u64>,
    /// A read is on the wire (shared by the scroll-up path and the search
    /// walk: at most one page is ever outstanding, which is what lets
    /// [`SearchWalk::take_reply`] attribute a reply without an id).
    pub loading: bool,
    /// The last read failed (cleared when the user scrolls again, so a
    /// transient error is recoverable without a retry loop).
    pub failed: bool,
    /// The file start was reached.
    pub exhausted: bool,
    /// The one-time "start of session" notice was shown.
    pub notice_shown: bool,
    /// The single outstanding read belonged to the session that was on screen
    /// BEFORE a switch: its reply is dropped instead of prepending the outgoing
    /// session's history to the new transcript (see
    /// [`OlderPages::mark_session_reset`]).
    pub discard_reply: bool,
    /// Cursor whose older page the UI already asked the worker to prefetch.
    /// Reset when the cursor advances (the prefetched page was consumed) or a
    /// read fails, so the near-top trigger issues at most one command per
    /// cursor.
    pub prefetched_cursor: Option<u64>,
}

/// What one applied `OlderTranscript` reply did (see [`apply_older_page`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OlderPageEffect {
    /// Plain load-more bookkeeping: the page was prepended, a read failed, or
    /// the prefix ended. Nothing was materialized for the search.
    Loaded,
    /// The live search walk's page held the query: it was materialized into
    /// the band, and its band check must run right after the next render
    /// (`finish_search_walk_check`).
    Materialized,
}

/// Apply ONE `WorkerEvent::OlderTranscript` reply to the live transcript: the
/// loop's event arm, minus the event plumbing, so the event loop and the
/// search-walk tests run the SAME attribution/materialization path.
///
/// The live backward walk owns the reply exactly when it tagged the read
/// ([`SearchWalk::take_reply`]); a page that lands after a query edit / Esc /
/// reset is still prepended (real history) but can neither complete the live
/// walk nor move the selection. Returns what the caller must do about the
/// frame.
/// One `OlderTranscript` reply's payload.
pub struct OlderPageReply {
    pub chunk: Vec<ChatEntry>,
    pub cursor: Option<u64>,
    pub failed: bool,
}

/// The live transcript state an applied older page mutates.
pub struct OlderPageTranscript<'a> {
    pub entries: &'a mut Vec<ChatEntry>,
    pub window: &'a mut TranscriptWindow,
    pub streaming_entry: &'a mut Option<usize>,
    pub tool_entries: &'a mut std::collections::HashMap<String, usize>,
}

/// The search-walk state a page probe borrows.
pub struct OlderPageSearch<'a> {
    pub search: &'a mut altscreen_search::SearchState,
    pub probe: &'a mut ChatContainer,
    pub probe_width: usize,
    pub hide_thinking: bool,
}

/// What the loop must do after one walk step (see [`search_walk_step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchWalkStep {
    /// Nothing to do.
    Idle,
    /// Send `WorkerCommand::LoadOlder(cursor)`. `pages.loading` is already
    /// set; the reply comes back through [`apply_older_page`].
    Read { cursor: u64 },
    /// A resident slice was probed and held no match: the caller repaints
    /// (the `…` progress) and steps again.
    Probed,
    /// The probed slice held the query and was materialized into the band:
    /// the band check must run right after the next render.
    Materialized,
    /// The plan ended the walk (a stopped state: `Capped`/`Exhausted`/`Found`
    /// while the step started from a live walk). The caller must repaint so
    /// the box leaves its stale `…` for the terminal label — the walk block
    /// runs outside the dirty-frame gate, so nothing else dirties that frame
    /// (PIR-TUI-009: the box stayed on `…` forever after a capped walk).
    Stopped,
}

/// Advance the live backward search walk by one step — the loop's walk block,
/// shared with the tests: plan against the transcript state, probe a
/// page-sized slice of the resident prefix (`altscreen_search::
/// SearchWalkPlan::ProbeResident`), or materialize the slice that holds the
/// query. The overlay/non-windowed cancellation stays with the caller (it
/// needs the app's dialog state).
/// The transcript slice a search walk step plans against.
pub struct SearchWalkView<'a> {
    pub entries: &'a [ChatEntry],
    pub window: &'a mut TranscriptWindow,
}

/// The scratch render a resident-prefix probe paints into.
pub struct SearchWalkProbe<'a> {
    pub probe: &'a mut ChatContainer,
    pub width: usize,
    pub hide_thinking: bool,
}

/// [`sync_windowed_band_tracked`] with SEPARATE epochs:
///
/// - `chat_revision` (frame cache): bumped after every install so
///   `SharedChat::content_revision` re-renders the transcript; also bumped by
///   frame-only changes (live tool timer, hidden label);
/// - `entry_epoch` (window identity): only advances when the entry list may
///   have changed. A settled epoch answers `tail_start` / `window_bytes` /
///   `install_key` from memos without scanning entries; a content revision
///   that only moved frame-time state must not force a band fingerprint walk.
/// The optional installation tracking inputs of
/// [`sync_windowed_band_tracked_with_epochs`].
#[doc(hidden)]
pub struct BandSyncInputs<'a> {
    pub chat_revision: Option<&'a AtomicU64>,
    pub entry_epoch: Option<&'a AtomicU64>,
    pub blocks: Option<&'a Mutex<ChatBlockCache>>,
    pub delta: Option<EntryDelta>,
}

/// The materialized entry window of the transcript (see the module note).
/// One per interactive run; the event loop calls [`TranscriptWindow::sync`]
/// whenever the frame is about to render.
pub struct TranscriptWindow {
    /// First entry index materialized in the chat container.
    pub(crate) start: usize,
    /// Whether the previous [`TranscriptWindow::sync`] ran at the live end
    /// (follow). Drives the exact collapse when a scrolled view RETURNS to
    /// the end: everything above the tail budget is released in that one
    /// step, where growth while following only trims in chunks
    /// ([`TRANSCRIPT_WINDOW_STEP_ENTRIES`]) so a streamed entry does not move
    /// the window — and rebuild every block in it — per message.
    pub(crate) following: bool,
    /// Hold the band's top where it is ([`Self::set_hold_top`]): a completed
    /// backward search walk materialized an older page, and neither the tail
    /// branch nor the release branch may unmaterialize it while the reveal is
    /// on screen (`altscreen_search::search_holds_band`). Only ever blocks
    /// the window from moving the top FORWARD (releasing rows); extending the
    /// band upward stays allowed.
    pub(crate) hold_top: bool,
    /// Per-entry payload-byte cache (see [`PayloadCache`]): the window's
    /// tail/advance decisions read byte totals from here instead of running
    /// the recursive `entry_payload_bytes` walk over the band every frame.
    pub(crate) payload: PayloadCache,
    /// The slice identity last handed to `ChatContainer::set_entries`:
    /// window start, slice length, per-entry RENDER fingerprint (the
    /// container's `EntryTag` inputs, including pending/duration/error) and
    /// theme generation. `sync_windowed_band` skips a redundant `set_entries`
    /// when this still matches.
    pub(crate) installed: Option<InstalledSliceKey>,
}

/// Identity of one installed transcript slice (see
/// [`TranscriptWindow::should_install`]): window origin/length, the entries'
/// render identity and the theme. The frame-cache revision is deliberately
/// absent — a content revision that only changes frame-time state (the live
/// tool timer, a hidden-label relabel) must not reinstall the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InstalledSliceKey {
    pub(crate) start: usize,
    pub(crate) len: usize,
    pub(crate) fingerprint: u64,
    pub(crate) theme: u64,
}

/// Per-entry (changed-block) cache behind [`SharedChat`].
///
/// The transcript used to be ONE frame-cache component: any content revision
/// (a streaming delta, one tool's 10 Hz `Elapsed`, one install) re-rendered
/// the whole materialized band. This cache keeps one block per materialized
/// `ChatEntry`, each with its own single-entry [`ChatContainer`] (so the
/// container's retained-child diff, streaming grow-in-place patch and tool
/// memo caches still do their normal per-block work) and exposes the blocks
/// through [`Component::content_blocks`]. `TuiCore` then re-renders only the
/// blocks whose render identity moved and serves the rest from its per-block
/// row caches; [`FrameWork::rebuilt_blocks`] proves the count.
///
/// The block key is [`entry_render_revision`] plus the `user_before` spacer
/// state and the cache's settings epoch (hide-thinking / hidden label). A
/// `Raw` block is rebuilt from a fresh container when its identity moves so a
/// field the container's private `EntryTag` does not compare (Raw
/// `is_error`, app.rs) still repaints; streaming and tool blocks reuse their
/// container so the in-place accumulators survive.
#[doc(hidden)]
pub struct ChatBlockCache {
    /// False until the app publishes the first materialized slice; a
    /// non-primed cache leaves `SharedChat` on the whole-container path.
    pub(crate) primed: bool,
    pub(crate) settings_epoch: u64,
    /// Quantized `Elapsed` tick for pending tool blocks (see
    /// [`live_tool_timer_tick`]): part of a pending block's revision so the
    /// 10 Hz timer re-renders that block alone (the whole-frame
    /// `chat_revision` bump cannot reach a per-entry cache).
    pub(crate) live_tick: u64,
    pub(crate) hide_thinking: bool,
    /// `settings.outputPad`: the horizontal inset every block container bakes
    /// into its children. Moved live by [`Self::set_output_pad`].
    pub(crate) output_pad: usize,
    pub(crate) hidden_label: Option<String>,
    pub(crate) tools_expanded: Arc<AtomicBool>,
    pub(crate) blocks: Vec<ChatBlockSlot>,
    /// Slots retired from earlier materialized windows, keyed by ABSOLUTE
    /// transcript index. `TuiCore` keys frame blocks by slice POSITION, so a
    /// window slide (search reveal, paging through history) used to rebuild
    /// every entry's container even when the entry itself was unchanged.
    /// Keeping the retired slots here lets [`Self::set_entries_windowed`]
    /// hand the same entry back its container (and every memoized row) when
    /// a later window materializes it again. Bounded by
    /// [`CHAT_BLOCK_RETENTION_MAX`]; `reset` clears it.
    pub(crate) retired: std::collections::HashMap<usize, ChatBlockSlot>,
    /// Absolute transcript index of `blocks[0]` (the installed window).
    pub(crate) window_start: usize,
    /// PIR-TUI-027: absolute index of the first materialized entry — entries
    /// `[0, truncation_start)` are NOT in the band. When non-zero, block 0
    /// paints an honest truncation row above the band
    /// (`... (N earlier entries, …)`), so a huge session's bounded window
    /// never hides history silently (PROTOCOL v8 §5a). The value is folded
    /// into block 0's revision, so a window slide repaints the row.
    pub(crate) truncation_start: usize,
    /// Resolved chord that targets/loads older history in the current TUI
    /// mode (`tui.altScreen.top`, displayed like `Ctrl+Home`). `None` when
    /// the caller has no such binding or the surface has none (regular mode
    /// uses the terminal's own scrollback), and the row then says
    /// "scroll up to load" instead of naming a key that does not work.
    pub(crate) truncation_load_key: Option<String>,
    /// Cached revision vector: `block_revisions` is called every frame, and
    /// a fresh `Vec<u64>` per frame was steady-state garbage in the hot path.
    /// Keyed by `(len, rolling hash)`; a collision only costs a stale cache
    /// hit (revisions are content hashes themselves).
    pub(crate) revisions_cache: Option<(usize, u64, Arc<[u64]>)>,
}

/// Hard cap on the cross-window retired slots (one per entry). A window is at
/// most [`TRANSCRIPT_WINDOW_MAX_ENTRIES`] entries and the search walk may
/// materialize a few pages at once. Each retired slot owns a full
/// `ChatContainer` (its component tree and memoized rows), so the old 8192
/// ceiling let a linear session retain tens of thousands of rendered rows and
/// showed up as ~0.8 MB/turn RSS growth (PIR-TUI-019); 64 keeps the recent-page
/// reuse the cache exists for while bounding it to one small search page.
/// Overflow drops the retired set wholesale (slots are recached on the next
/// window; correctness unaffected).
pub(crate) const CHAT_BLOCK_RETENTION_MAX: usize = 64;

/// Entries at the TAIL of the materialized band whose block containers keep
/// their rendered-row caches (PIR-TUI-028).
///
/// A block's [`ChatContainer`] exists so the frame cache can re-render the
/// block without rebuilding its children — and every re-render fills that
/// container with the block's materialized rows (`AssistantMessageComponent`'s
/// per-segment lines, `Markdown`'s `StreamingRender` prefix/tail rows,
/// `ToolExecutionComponent`'s call/result rows). That is a SECOND full copy of
/// the band's rows next to the frame cache's own `FrameBlockSlot::rows`, and in
/// the LIVE turn loop it grows with the transcript: every turn appends entries,
/// nothing ever walks back down the band to release them, and a 60-turn session
/// measured ~68-110 KB of retained heap per turn for ~5 KB of replies.
///
/// Only the tail can plausibly be re-rendered in the next few frames (the live
/// stream, a tool that is still running, the entries a following viewport
/// paints), so the caches behind it are pure retained state: dropping them is
/// invisible — the entry payload, its revision and its committed-tag inputs
/// stay, and the next render of that block rebuilds the identical children and
/// rows (§`ChatContainer::set_entries` is the same path a fresh block takes).
/// 32 entries is a tall screen plus one [`TRANSCRIPT_WINDOW_STEP_ENTRIES`]
/// look-back margin, so the entries a user can scroll through without paging
/// still hit their caches.
///
/// The bound composes with [`CHAT_BLOCK_RETENTION_MAX`] (retired slots) and the
/// transcript window's byte/entry budgets: those bound WHICH entries are
/// materialized, this bounds how much RENDERED state the materialized band
/// keeps behind the live tail.
pub(crate) const BLOCK_RENDER_CACHE_TAIL_ENTRIES: usize = 32;

pub(crate) struct ChatBlockSlot {
    pub(crate) entry: ChatEntry,
    pub(crate) revision: u64,
    pub(crate) user_before: bool,
    pub(crate) container: ChatContainer,
    /// Whether this slot's container already had its rendered-row caches
    /// released (see [`BLOCK_RENDER_CACHE_TAIL_ENTRIES`]). Kept so the release
    /// pass does not rebuild an empty container on every install; a re-feed
    /// (`patch_entry` / `patch_streaming_delta`, or a fresh build) clears it.
    pub(crate) caches_released: bool,
}

/// The exact in-place appends one drained token batch made to the live
/// streaming entry. `index` is the ABSOLUTE transcript index; the block cache
/// index is derived from the window origin at the commit site.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct LiveStreamBatch {
    pub index: usize,
    pub text: String,
    pub thinking: String,
}

/// Commit one token batch to the retained live-stream component and the
/// per-entry block cache. Returns whether the container took the in-place
/// patch (false means the caller must run the full transcript sync).
///
/// The entry delta/epoch are published even when the patch is REFUSED: the
/// event-loop arms mutated the entry in place first (text-first → thinking
/// later rebuilds the committed children instead of appending to a missing
/// thinking child). Not publishing that mutation left `should_install`
/// answering from its old render memo, so the thinking text could stay
/// invisible until an unrelated structural event.
/// The retained components one live-stream batch patches, plus the window
/// origin that maps absolute entry indices to block indices.
#[doc(hidden)]
pub struct LiveStreamCommit<'a> {
    pub chat: &'a Mutex<ChatContainer>,
    pub chat_blocks: &'a Mutex<ChatBlockCache>,
    pub entries: &'a [ChatEntry],
    pub window_start: usize,
}

/// Shared chat wrapper so the scroll view and entries stay in sync.
pub(crate) struct SharedChat {
    pub(crate) chat: Arc<Mutex<ChatContainer>>,
    /// The app's [`App::chat_revision`]: the frame renderer's cache key for
    /// the transcript rows.
    pub(crate) revision: Arc<AtomicU64>,
    /// Per-entry block decomposition (see [`ChatBlockCache`]).
    pub(crate) blocks: Arc<Mutex<ChatBlockCache>>,
}

/// Switchable transcript view: the main agent's chat or one subagent's
/// bounded conversation.
///
/// Two independent `ChatContainer`s (one per view) render through the same
/// entry-building pipeline, so a subagent conversation looks exactly like the
/// main transcript. The switch reads the shared view cell every frame: no
/// component-tree rebuild, and each view keeps its own content, so switching
/// back to the main agent never costs a re-install of the parent transcript.
pub(crate) struct AgentViewComponent {
    /// Main-agent transcript (the app's own container; always installed).
    pub(crate) main: SharedChat,
    /// Per-view cell: `Some(view)` selects the arm, `None` keeps the main view
    /// (the pre-handoff default).
    pub(crate) view: Arc<std::sync::RwLock<Option<crate::app::AgentView>>>,
    /// The subagent view's state, rebuilt by the app when the focused run or
    /// its transcript changes.
    pub(crate) subagent: Arc<Mutex<SubagentChatView>>,
}

/// The subagent arm's rendered state.
#[derive(Default)]
pub(crate) struct SubagentChatView {
    /// The focused run id, so a repaint can tell "same run, new snapshot" from
    /// "different run".
    pub(crate) run: Option<u64>,
    /// Number of messages the last build rendered, so a same-run frame with an
    /// unchanged count skips the rebuild.
    pub(crate) message_count: usize,
    /// Number of coordination messages the last build rendered (the
    /// parent↔child thread, which moves independently of the model turns).
    pub(crate) chat_count: usize,
    /// Header line: `agent · state · elapsed · turns/tokens`.
    pub(crate) header: String,
    /// Footer hint line (`Esc` back, `ctrl+shift+s` next).
    pub(crate) footer: String,
    /// The agent-to-agent thread, pre-rendered: `↦` for a parent instruction,
    /// `↤` for a child report, each with its delivery mode. Rendered ABOVE the
    /// child's own turns so an instruction is read before what it changed.
    pub(crate) coordination: Vec<String>,
    /// The conversation, committed into its own container so the shared entry
    /// renderer (and its wrap/markdown rules) is reused verbatim.
    pub(crate) chat: ChatContainer,
}
