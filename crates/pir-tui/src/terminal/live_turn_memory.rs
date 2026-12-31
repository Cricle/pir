//! Live-turn retained-render-cache regression (PIR-TUI-028).
//!
//! The interactive turn loop appends to the transcript forever: a user entry,
//! an assistant entry that grows per streamed delta, tool blocks, and so on.
//! Every entry is materialized twice — the whole-transcript [`ChatContainer`]
//! and the per-entry [`ChatBlockCache`] the frame renderer paints from — and
//! the block cache keeps each entry's `ChatContainer` alive so a re-render can
//! reuse its children. Those containers fill up with the block's materialized
//! rows (`AssistantMessageComponent` segment lines, `Markdown`'s
//! `StreamingRender` prefix/tail rows, tool call/result rows), so an unbounded
//! cache retains a second copy of the whole rendered band and grows with the
//! session: a 60-turn hermetic TUI run measured ~70-110 KB of retained heap per
//! turn for ~5 KB replies (PIR_ALLOC_TRACE), while a fresh process that merely
//! RESUMES the same 269 KB session renders the same band once.
//!
//! [`ChatBlockCache`] now releases the rendered-row caches of the blocks behind
//! [`BLOCK_RENDER_CACHE_TAIL_ENTRIES`] (see
//! `ChatBlockCache::release_rendered_caches_behind_tail`). This test drives the
//! production install/patch sequence for N live turns and pins:
//!
//! 1. the cache's per-entry retention is BOUNDED — growing the transcript from
//!    64 to 96 entries must not grow the block cache by more than 30 %;
//! 2. the structural contract — exactly the tail window keeps its rendered
//!    containers, everything behind it is released;
//! 3. retained bytes per turn after the window saturates stay under a small
//!    ceiling (the harness measured ~70-110 KB/turn before the fix).
//!
//! Fast and deterministic: no terminal, no threads beyond the test's own, no
//! I/O. The allocator counter is test-only and counts THIS thread only.

#![allow(unsafe_code)] // test-only counting allocator; every call forwards to System

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    use super::super::*;
    use crate::app::{ChatContainer, ChatEntry};
    use pir_core::ai::types::{
        AssistantMessage, AssistantRole, ContentBlock, StopReason, TextContent,
    };

    // -- counting allocator -------------------------------------------------

    struct CountingAllocator;

    thread_local! {
        static COUNTING: Cell<bool> = const { Cell::new(false) };
        static LIVE: Cell<i64> = const { Cell::new(0) };
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                let _ = COUNTING.try_with(|on| {
                    if on.get() {
                        let _ = LIVE.try_with(|live| live.set(live.get() + layout.size() as i64));
                    }
                });
            }
            ptr
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let _ = COUNTING.try_with(|on| {
                if on.get() {
                    let _ = LIVE.try_with(|live| live.set(live.get() - layout.size() as i64));
                }
            });
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOC: CountingAllocator = CountingAllocator;

    fn live_now() -> i64 {
        LIVE.with(Cell::get)
    }

    /// Net live bytes the section allocated and did NOT free (including frees
    /// of state allocated before it opened, so a section that only drops
    /// retained memory reports a negative value).
    fn measure<T>(f: impl FnOnce() -> T) -> (T, i64) {
        COUNTING.with(|on| on.set(true));
        let before = live_now();
        let value = f();
        let delta = live_now() - before;
        COUNTING.with(|on| on.set(false));
        (value, delta)
    }

    // -- fixture -----------------------------------------------------------

    /// A hermetic stand-in for one mock-LLM reply: markdown paragraphs, a
    /// fenced code block and a bullet list, ~4 KB — the shape the hermetic
    /// TUI harness streams (`hunt.py long_reply`).
    fn reply(turn: usize) -> String {
        let para = "The quick brown fox jumps over the lazy dog while the build system keeps \
                    compiling crates in the background. Cache hits stay high when the prefix \
                    is stable, and every token counts toward the context window budget. \n";
        let mut body = format!("## Turn {turn} report\n");
        for index in 0..14 {
            body.push_str(&format!("Paragraph {index}: {para}"));
            if index % 5 == 2 {
                body.push_str("```rust\nfn hot_path(n: usize) -> usize {\n    n * 2 + 1\n}\n```\n");
            }
            if index % 7 == 4 {
                body.push_str("- bullet one\n- bullet two with `inline code`\n");
            }
        }
        body
    }

    fn assistant_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            role: AssistantRole::Assistant,
            content: vec![ContentBlock::Text(TextContent {
                text: text.into(),
                text_signature: None,
            })],
            api: "live-turn-memory".into(),
            provider: "live-turn-memory".into(),
            model: "live-turn-memory".into(),
            stop_reason: StopReason::Stop,
            ..Default::default()
        }
    }

    /// The live transcript state a turn mutates, and the two caches the app
    /// keeps for it (`App::chat` + `App::chat_blocks`).
    struct Rig {
        chat: Arc<Mutex<ChatContainer>>,
        blocks: Arc<Mutex<ChatBlockCache>>,
        entries: Vec<ChatEntry>,
        /// Revision each block was last RENDERED at (the frame cache's own
        /// contract: only a block whose identity moved is re-rendered).
        rendered: Vec<u64>,
        width: usize,
    }

    impl Rig {
        fn new() -> Self {
            // The rows carry the palette installed when the test binary
            // started; no theme swap happens inside the measured sections.
            let _ = crate::theme::Theme::generation();
            let blocks =
                ChatBlockCache::new(Arc::new(std::sync::atomic::AtomicBool::new(false)), false);
            Self {
                chat: Arc::new(Mutex::new(ChatContainer::new())),
                blocks: Arc::new(Mutex::new(blocks)),
                entries: Vec::new(),
                rendered: Vec::new(),
                width: 120,
            }
        }

        /// `App::sync_transcript_window`'s regular-mode install: the whole
        /// slice goes to the transcript container AND the per-entry block
        /// cache, then the next frame re-renders only the moved blocks.
        fn install_and_paint(&mut self) {
            self.chat.lock().unwrap().set_entries(&self.entries);
            let mut blocks = self.blocks.lock().unwrap();
            blocks.set_entries_windowed(&self.entries, 0);
            let revisions = blocks.block_revisions().expect("primed cache");
            self.rendered.resize(revisions.len(), u64::MAX);
            for (index, revision) in revisions.iter().copied().enumerate() {
                if self.rendered[index] == revision {
                    continue;
                }
                let mut rows = Vec::new();
                {
                    let mut out = Rows::new(&mut rows);
                    blocks.render_block(index, self.width, &mut out);
                    out.trim();
                }
                self.rendered[index] = revision;
            }
        }

        /// One live turn: the user entry, the streaming assistant entry that
        /// grows per delta, then the settled assistant entry — exactly the
        /// `StreamDelta` / `AssistantDone` sequence the event loop applies.
        fn turn(&mut self, turn: usize, chunk: usize) {
            self.entries
                .push(ChatEntry::User(format!("T{turn} check the build status")));
            self.install_and_paint();

            let index = self.entries.len();
            self.entries.push(ChatEntry::Streaming {
                live: true,
                thinking: String::new(),
                text: String::new(),
            });
            self.install_and_paint();
            let body = reply(turn);
            let mut rest = body.as_str();
            while !rest.is_empty() {
                let take = rest.len().min(chunk);
                let (part, tail) = rest.split_at(take);
                rest = tail;
                if let ChatEntry::Streaming { text, .. } = &mut self.entries[index] {
                    text.push_str(part);
                }
                let entry = self.entries[index].clone();
                self.blocks
                    .lock()
                    .unwrap()
                    .patch_streaming_delta(index, &entry, part, "");
                self.install_and_paint();
            }
            self.entries[index] = ChatEntry::Assistant(Arc::new(assistant_message(&body)));
            self.install_and_paint();
        }

        /// Bytes this cache currently retains: dropping it inside a measured
        /// section reports exactly what its slots (retained containers and
        /// their cached rows) hold.
        fn blocks_retained_bytes(&mut self) -> i64 {
            -(measure(|| {
                *self.blocks.lock().unwrap() =
                    ChatBlockCache::new(Arc::new(std::sync::atomic::AtomicBool::new(false)), false);
                self.rendered.clear();
            })
            .1)
        }

        fn retention(&self) -> (usize, usize) {
            self.blocks.lock().unwrap().render_cache_retention()
        }
    }

    /// Drive `turns` live turns and report `(total retained bytes of the final
    /// state, block-cache retained bytes, retention shape)`.
    fn run_turns(turns: usize, chunk: usize) -> (i64, i64, (usize, usize)) {
        let mut rig = Rig::new();
        let (_, total) = measure(|| {
            for turn in 1..=turns {
                rig.turn(turn, chunk);
            }
        });
        let retention = rig.retention();
        let blocks = rig.blocks_retained_bytes();
        (total, blocks, retention)
    }

    // -- tests -------------------------------------------------------------

    /// The per-entry render cache is bounded: growing the transcript from 64 to
    /// 96 entries (32 -> 48 live turns) must not grow the cache materially,
    /// because everything behind [`BLOCK_RENDER_CACHE_TAIL_ENTRIES`] releases
    /// its rendered rows. Unbounded, the cache grew by one assistant block's
    /// rows per turn (measured 543 KB -> 799 KB before the fix).
    #[test]
    fn live_turns_keep_rendered_row_caches_bounded() {
        let (total_32, blocks_32, retention_32) = run_turns(32, 40);
        let (total_48, blocks_48, retention_48) = run_turns(48, 40);
        println!(
            "PIR-TUI-028 live-turn caches: 32 turns total={total_32} blocks={blocks_32} \
             retention={retention_32:?}; 48 turns total={total_48} blocks={blocks_48} \
             retention={retention_48:?}"
        );

        // Structural contract: the tail window keeps rendered containers,
        // every older block has released them.
        assert_eq!(
            retention_48.0, 96,
            "48 turns materialize 96 blocks: {retention_48:?}"
        );
        assert_eq!(
            retention_48.1,
            96 - BLOCK_RENDER_CACHE_TAIL_ENTRIES,
            "every block behind the retained tail must release its rendered-row \
             caches: {retention_48:?}"
        );
        assert_eq!(
            retention_32.1,
            64 - BLOCK_RENDER_CACHE_TAIL_ENTRIES,
            "32 turns materialize 64 blocks: {retention_32:?}"
        );

        // Byte bound: 50 % more entries must not cost 30 % more retained render
        // cache. Unbounded, this ratio was ~1.5 (one assistant block's rows per
        // turn, never released).
        assert!(
            blocks_48 * 10 <= blocks_32 * 13,
            "the per-entry render cache must stay bounded as the transcript grows: \
             64 entries retain {blocks_32} bytes, 96 entries retain {blocks_48} bytes \
             (limit {})",
            blocks_32 * 13 / 10
        );
        // The whole component layer's retention grows by the new entries' text
        // and the whole-transcript container only — not by a second copy of
        // every rendered row.
        assert!(
            total_48 * 10 <= total_32 * 19,
            "50 % more entries must not double the retained component state: \
             32 turns {total_32}, 48 turns {total_48}"
        );
    }

    /// The saturated window's per-turn retention: once the cache is full, one
    /// more turn must cost only the turn's own entries (payload + the tail
    /// block's rows), never a fresh whole-band copy. Before the fix the
    /// component layer retained ~19 KB/turn here (the hermetic TUI harness
    /// measured ~70-110 KB/turn process-wide).
    #[test]
    fn saturated_live_turn_retention_per_turn_is_small() {
        let mut rig = Rig::new();
        let mut deltas = Vec::new();
        for turn in 1..=40usize {
            let (_, delta) = measure(|| rig.turn(turn, 40));
            deltas.push(delta);
        }
        // Turns past the retention window: every one of them must release as
        // much per-entry cache as it adds. Measured per turn of the window
        // (PIR-TUI-028): ~19 KB before the fix, ~5 KB after. The window's SUM is
        // not used as the bound: a Vec doubling in `entries` / the transcript's
        // commit records lands in one turn as a one-off spike (65-70 KB) in
        // BOTH builds, so the pin is the steady-state figure.
        let tail = &deltas[BLOCK_RENDER_CACHE_TAIL_ENTRIES..];
        let median = {
            let mut sorted = tail.to_vec();
            sorted.sort_unstable();
            sorted[sorted.len() / 2]
        };
        let last_four = &deltas[deltas.len() - 4..];
        println!(
            "PIR-TUI-028 saturated per-turn retention: median={median} last_turns={last_four:?} \
             first_turn={} window={:?}",
            deltas[0], tail
        );
        assert!(
            median <= 10 * 1024,
            "a turn past the retention window keeps only its own entries, not a \
             whole-band copy: median {median} B/turn (was ~19 KB/turn before the \
             cache released behind the tail)"
        );
        for (index, &delta) in last_four.iter().enumerate() {
            assert!(
                delta <= 10 * 1024,
                "the newest turns of a saturated window keep only their own entries \
                 (turn {} of {}: {delta} B): the per-entry cache is growing with the \
                 transcript",
                tail.len() + index + 1,
                tail.len()
            );
        }
    }
}
