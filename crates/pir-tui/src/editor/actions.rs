//! Submit, history, undo/kill-ring, yank and paging behaviour.
//!
//! Extracted from the `impl Editor` block in `editor.rs`; child modules
//! can see the editor’s private fields, so this stays a plain impl block.

use super::*;

impl Editor {
    /// Submit: expand paste markers, snapshot the text, clear the editor,
    /// push history (newest-first, upstream `editor.ts:433`) and reset
    /// browsing (upstream `submitValue` → `exitHistoryBrowsing`,
    /// `editor.ts:1364-1386`). The expanded text is what is submitted and
    /// recorded in history (upstream `submitValue`,
    /// `editor.ts:1364-1378`).
    pub fn submit(&self) -> Option<String> {
        let text = self.get_text();
        let registry = self.paste_registry_snapshot();
        let text = Self::expand_paste_markers(&text, &registry.pastes);
        // Trim in place: `trim().to_string()` copied the whole expanded prompt
        // (a 50 MB paste paid a second 50 MB allocation just to drop
        // surrounding whitespace).
        let text = Self::trim_in_place(text);
        if text.is_empty() {
            return None;
        }
        let mut history = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if text.len() <= MAX_HISTORY_ENTRY_BYTES
            && history.first().map(String::as_str) != Some(text.as_str())
        {
            history.insert(0, text.clone());
            // Cap the history at 100 entries, dropping the oldest (upstream
            // `addToHistory`, `editor.ts:428-438`).
            if history.len() > 100 {
                history.pop();
            }
        }
        *self
            .history_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .history_draft
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        drop(history);
        self.clear();
        // Upstream `submitValue` clears the paste registry, resets the undo
        // stack and last action (the kill ring survives,
        // `editor.ts:1364-1378`).
        *self
            .paste_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = PasteRegistry::default();
        self.undo_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.set_last_action(None);
        self.clear_sticky_columns();
        Some(text)
    }

    /// `true` while the editor is browsing history (upstream
    /// `historyIndex > -1`, the `cursorUp`/`cursorDown` gating at
    /// `editor.ts:926-949`).
    pub fn is_browsing_history(&self) -> bool {
        self.history_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Leave history browsing (upstream `exitHistoryBrowsing`,
    /// `editor.ts:494-497`): drop both the index and the captured draft.
    ///
    /// Every edit path calls this before touching the buffer. Without it a
    /// user who browsed Up and then typed kept `historyIndex` set: the next
    /// Down restored the stale draft over what they had just typed, and a
    /// later Up jumped to an arbitrary entry of the old walk instead of
    /// starting from the edited text.
    pub(super) fn exit_history_browsing(&self) {
        *self
            .history_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .history_draft
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Browse history — port of upstream `navigateHistory`
    /// (`editor.ts:456-491`). History is newest-first; `direction` matches
    /// upstream: `-1` = older (Up), `1` = newer (Down) and
    /// `new_index = current - direction`. Entering browsing captures the
    /// draft snapshot (`historyDraft`); moving past the newest entry
    /// restores it. Out-of-range moves are ignored. Restores put the cursor
    /// at the start of the first line going Up and at the end of the last
    /// line going Down (`editor.ts:487` + `setTextInternal` placement,
    /// `editor.ts:493-508`).
    pub fn history_navigate(&self, direction: isize) {
        let history = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if history.is_empty() {
            return;
        }
        self.set_last_action(None);
        let mut index = self
            .history_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current: isize = match *index {
            Some(i) => i as isize,
            None => -1,
        };
        let new_index = current - direction; // Up(-1) increases → older
        if new_index < -1 || new_index >= history.len() as isize {
            return;
        }
        // First entry into browsing: capture the draft and an undo snapshot
        // (upstream `historyDraft = structuredClone(state)` +
        // `pushUndoSnapshot()`, `editor.ts:464-467`).
        if current == -1 && new_index >= 0 {
            let draft = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.push_undo(&state);
                state.clone()
            };
            *self
                .history_draft
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(draft);
        }
        *index = (new_index >= 0).then_some(new_index as usize);
        if new_index == -1 {
            // Back past the newest entry: restore the draft (:471-483).
            let draft = self
                .history_draft
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(index);
            drop(history);
            match draft {
                Some(draft) => {
                    self.end_paste_burst();
                    *self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = draft;
                    self.touch_content();
                    self.invalidate_layout_cache();
                }
                None => self.set_text_placement("", false),
            }
        } else {
            let entry = history[new_index as usize].clone();
            drop(index);
            drop(history);
            self.set_text_placement(&entry, direction == -1);
        }
    }

    // =========================================================================
    // Kill ring / undo (ports of upstream `kill-ring.ts`, `undo-stack.ts`
    // and the editor wiring at `components/editor.ts:1614-1777, 1996-2132`).
    // =========================================================================

    pub(super) fn last_action(&self) -> Option<LastAction> {
        *self
            .last_action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn set_last_action(&self, action: Option<LastAction>) {
        *self
            .last_action
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = action;
        self.end_paste_burst();
    }

    pub(super) fn last_action_is_kill(&self) -> bool {
        self.last_action() == Some(LastAction::Kill)
    }

    /// Push a snapshot of `state` plus the paste registry onto the undo
    /// stack (upstream `pushUndoSnapshot`, `editor.ts:2116-2118`). The stack
    /// is capped (pir extension): a long editing session otherwise retains
    /// every snapshot for the session lifetime.
    pub(super) fn push_undo(&self, state: &EditorState) {
        self.io_undo_pushes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let registry = self.paste_registry_snapshot();
        let mut stack = self
            .undo_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stack.len() >= MAX_UNDO_SNAPSHOTS {
            stack.remove(0);
        }
        stack.push(EditorSnapshot {
            state: state.clone(),
            pastes: registry.pastes,
            paste_counter: registry.paste_counter,
        });
    }

    /// Snapshot the current state onto the undo stack.
    pub(super) fn push_undo_snapshot(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.push_undo(&state);
    }

    /// Push killed text onto the kill ring — port of upstream `KillRing.push`
    /// (`kill-ring.ts:19-28`): empty text is dropped; `accumulate` merges
    /// into the newest entry instead of creating a new one, prepending for
    /// backward deletions and appending for forward ones. Upstream's ring is
    /// unbounded; pir caps both the number of entries and their total bytes
    /// so a long session cannot retain every large deletion forever.
    pub(super) fn kill_push(&self, text: &str, prepend: bool, accumulate: bool) {
        if text.is_empty() {
            return;
        }
        let mut ring = self
            .kill_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if accumulate {
            if let Some(last) = ring.pop_back() {
                ring.push_back(if prepend {
                    format!("{text}{last}")
                } else {
                    format!("{last}{text}")
                });
            } else {
                ring.push_back(text.to_string());
            }
        } else {
            ring.push_back(text.to_string());
        }
        while ring.len() > MAX_KILL_RING_ENTRIES {
            ring.pop_front();
        }
        while ring.len() > 1 && ring.iter().map(String::len).sum::<usize>() > MAX_KILL_RING_BYTES {
            ring.pop_front();
        }
    }

    /// Undo the most recent change — port of upstream `undo()`
    /// (`editor.ts:2120-2132`): pop the newest snapshot and restore it,
    /// including the paste registry. A no-op when the stack is empty.
    /// Upstream registers no redo keybinding (a snapshot stack, not an
    /// inverse-operation stack), so popped snapshots are discarded.
    pub fn undo(&self) {
        let snapshot = self
            .undo_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        let Some(snapshot) = snapshot else {
            return;
        };
        // Upstream `undo()` calls `exitHistoryBrowsing()` before restoring
        // the snapshot. Undo while browsing history would otherwise leave
        // `historyIndex`/`historyDraft` set, so a later Down restored a stale
        // draft instead of the editor's own content.
        *self
            .history_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .history_draft
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *state = snapshot.state;
        }
        *self
            .paste_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = PasteRegistry {
            pastes: snapshot.pastes,
            paste_counter: snapshot.paste_counter,
        };
        self.touch_content();
        self.invalidate_layout_cache();
        self.set_last_action(None);
        self.clear_sticky_columns();
    }

    /// Clear the sticky-column state (upstream `setCursorCol`,
    /// `editor.ts:1469-1473`): any non-vertical cursor move or edit resets
    /// both the preferred visual column and the pre-snap position. Callers
    /// hold no other editor lock.
    pub(super) fn clear_sticky_columns(&self) {
        *self
            .preferred_visual_col
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .snapped_from_cursor_col
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Yank (paste) the most recent kill-ring entry at the cursor — port of
    /// upstream `yank()` (`editor.ts:1996-2007`). A no-op on an empty ring.
    pub fn yank(&self) {
        let text = self
            .kill_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .back()
            .cloned();
        let Some(text) = text else {
            return;
        };
        // Upstream `insertYankedText` exits history browsing (editor.ts:2011).
        self.exit_history_browsing();
        self.push_undo_snapshot();
        self.insert_text_inner(&text);
        self.set_last_action(Some(LastAction::Yank));
    }

    /// Cycle through the kill ring — port of upstream `yankPop()`
    /// (`editor.ts:2009-2030`): only fires immediately after a yank and
    /// only with more than one entry; deletes the just-yanked text, rotates
    /// the ring (the newest entry moves to the front, making the previous
    /// entry the yank target) and yanks again.
    pub fn yank_pop(&self) {
        if self.last_action() != Some(LastAction::Yank) {
            return;
        }
        let ring_len = self
            .kill_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        if ring_len <= 1 {
            return;
        }
        self.push_undo_snapshot();
        // Delete the previously yanked text — still the ring's back entry
        // before the rotation (upstream `deleteYankedText`).
        let yanked = self
            .kill_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .back()
            .cloned();
        if let Some(yanked) = yanked {
            self.delete_yanked_text(&yanked);
        }
        // Rotate: move the back entry to the front (upstream
        // `KillRing.rotate`, `kill-ring.ts:35-41`).
        {
            let mut ring = self
                .kill_ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(last) = ring.pop_back() {
                ring.push_front(last);
            }
        }
        if let Some(text) = self
            .kill_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .back()
            .cloned()
        {
            self.insert_text_inner(&text);
        }
        self.set_last_action(Some(LastAction::Yank));
    }

    /// Delete the previously yanked text sitting immediately before the
    /// cursor (port of upstream `deleteYankedText`,
    /// `editor.ts:2078-2114`, char-indexed like the rest of pir's editor).
    pub(super) fn delete_yanked_text(&self, yanked: &str) {
        let yank_lines: Vec<&str> = yanked.split('\n').collect();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cursor_line >= state.lines.len() {
            return;
        }
        let cursor = Self::normalize_col(&state, state.cursor_line, state.cursor_col);
        if yank_lines.len() == 1 {
            // Single line: delete the yanked characters backward from the
            // cursor.
            let start = cursor.saturating_sub(yanked.chars().count());
            let line = state.lines[state.cursor_line].clone();
            let chars: Vec<char> = line.chars().collect();
            let before: String = chars[..start].iter().collect();
            let after: String = chars[cursor.min(chars.len())..].iter().collect();
            let index = state.cursor_line;
            state.lines[index] = format!("{before}{after}");
            state.cursor_col = start;
        } else {
            // Multi-line: the cursor sits at the end of the last yanked
            // line; the yank spans `yank_lines.len()` logical lines.
            let start_line = state.cursor_line.saturating_sub(yank_lines.len() - 1);
            let first_len = yank_lines[0].chars().count();
            let start_col = state.lines[start_line]
                .chars()
                .count()
                .saturating_sub(first_len);
            let line_at_cursor = state.lines[state.cursor_line].clone();
            let after_cursor: String = line_at_cursor.chars().skip(cursor).collect();
            let before_yank: String = state.lines[start_line].chars().take(start_col).collect();
            let end_line = state.cursor_line;
            state.lines.splice(
                start_line..=end_line,
                std::iter::once(format!("{before_yank}{after_cursor}")),
            );
            state.cursor_line = start_line;
            state.cursor_col = start_col;
        }
        self.touch_content();
        drop(state);
        self.invalidate_layout_cache();
    }

    /// Page up — port of upstream `pageScroll(-1)` (`editor.ts:1957-1971`):
    /// move the cursor up by a page (`max(5, terminal rows × 30%)` VISUAL
    /// lines, the same budget as the render viewport) over the editor's own
    /// wrap layout, with sticky-column and atomic-segment handling.
    pub fn page_up(&self, terminal_rows: usize) {
        self.page_scroll(terminal_rows, false);
    }

    /// Upstream `page down`, port of `pageScroll(1)`; the target clamps to
    /// the last visual line.
    pub fn page_down(&self, terminal_rows: usize) {
        self.page_scroll(terminal_rows, true);
    }
}
