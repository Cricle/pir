use super::*;

#[doc(hidden)]
pub fn commit_live_stream_batch(
    target: LiveStreamCommit<'_>,
    batch: Option<&LiveStreamBatch>,
    entry_delta: &mut EntryDelta,
    transcript_epoch: &AtomicU64,
    chat_revision: &AtomicU64,
) -> bool {
    let LiveStreamCommit {
        chat,
        chat_blocks,
        entries,
        window_start,
    } = target;
    let patched = chat
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .patch_last_streaming(entries, window_start);
    let Some(absolute_index) = entries.len().checked_sub(1) else {
        return patched;
    };
    // `EntryDelta` indexes the ABSOLUTE transcript; `ChatBlockCache` indexes
    // the materialized window slice. They differ whenever a huge session has
    // scrolled its tail window, and mixing them revalidated the wrong entry.
    if let Some(batch) = batch {
        entry_delta.note_changed(batch.index.min(absolute_index));
        transcript_epoch.fetch_add(1, Ordering::Relaxed);
    } else if patched {
        entry_delta.note_changed(absolute_index);
        transcript_epoch.fetch_add(1, Ordering::Relaxed);
    }
    if patched {
        let entry = &entries[absolute_index];
        if let Some(block_index) = entries.len().checked_sub(1 + window_start) {
            let mut blocks = chat_blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match batch {
                Some(batch) => {
                    blocks.patch_streaming_delta(block_index, entry, &batch.text, &batch.thinking)
                }
                None => blocks.patch_entry(block_index, entry),
            }
        }
        chat_revision.fetch_add(1, Ordering::Relaxed);
    }
    patched
}

/// Test seam: the production [`SharedChat`] wrapper over a [`ChatBlockCache`]
/// (integration tests pin the real block path, not a synthetic component).
#[doc(hidden)]
pub fn shared_chat_component(
    chat: Arc<Mutex<ChatContainer>>,
    revision: Arc<AtomicU64>,
    blocks: Arc<Mutex<ChatBlockCache>>,
) -> Box<dyn crate::core::Component> {
    Box::new(SharedChat {
        chat,
        revision,
        blocks,
    })
}

impl Component for SharedChat {
    /// Canvas-first (the frame bridge would allocate a `Vec<String>` per row
    /// only to re-parse it into the canvas): the transcript is the frame's
    /// biggest row producer, so it writes into the pooled rows directly.
    fn render_into(&self, width: usize, out: &mut crate::core::Rows<'_>) {
        let mut blocks = self
            .blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if blocks.is_primed() {
            let count = blocks
                .block_revisions()
                .map_or(0, |revisions| revisions.len());
            for index in 0..count {
                blocks.render_block(index, width, out);
            }
            return;
        }
        drop(blocks);
        self.chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_into(width, out);
    }

    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = crate::core::Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// The transcript's rendered rows depend on the committed `ChatEntry`
    /// set and every per-block state cell; all mutation paths publish through
    /// `App::chat_revision`. `None` before the first publish would disable
    /// the cache — revision 0 is a valid initial state.
    fn content_revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::Relaxed))
    }

    /// Per-entry decomposition: `TuiCore` caches one row block per materialized
    /// entry and re-renders only the blocks whose identity moved. Unprimed
    /// (before the first app slice install) returns `None`, keeping the
    /// whole-container cache path.
    fn content_blocks(&self) -> Option<std::sync::Arc<[u64]>> {
        let mut blocks = self
            .blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        blocks.block_revisions()
    }

    /// The materialized window's identity (absolute origin + block count):
    /// the frame renderer skips its cross-position block-reuse index while
    /// this value is unchanged, because without a window move no block can
    /// have changed position (see `Component::content_blocks_origin`). A
    /// settled band therefore pays no per-block index allocation per frame.
    fn content_blocks_origin(&self) -> Option<u64> {
        self.blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .origin_key()
    }

    fn render_block_into(&self, index: usize, width: usize, out: &mut Rows<'_>) {
        self.blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_block(index, width, out);
    }

    fn invalidate(&self) {
        self.blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset();
        self.chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
    }
}

/// Whether a focused subagent view can reuse its last rebuild. The header
/// carries live run metadata (state, elapsed, turns, tokens), so it must be
/// part of the fingerprint: a running child changes that header every second
/// without necessarily adding a transcript row.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn subagent_view_unchanged(
    run: Option<u64>,
    message_count: usize,
    chat_count: usize,
    header: &str,
    id: u64,
    messages_len: usize,
    next_chat_len: usize,
    next_header: &str,
) -> bool {
    run == Some(id)
        && message_count == messages_len
        && chat_count == next_chat_len
        && header == next_header
}

impl Component for AgentViewComponent {
    fn render_into(&self, width: usize, out: &mut crate::core::Rows<'_>) {
        let view = *self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match view {
            None | Some(crate::app::AgentView::Main) => self.main.render_into(width, out),
            Some(crate::app::AgentView::Subagent(_)) => {
                let subagent = self
                    .subagent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                out.push(&subagent.header);
                out.push("");
                if !subagent.coordination.is_empty() {
                    for line in &subagent.coordination {
                        out.push(line);
                    }
                    out.push("");
                }
                subagent.chat.render_into(width, out);
                out.push("");
                out.push(&subagent.footer);
            }
        }
    }

    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = crate::core::Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// The main arm keeps the transcript's block cache; the subagent arm is a
    /// whole-container render (its conversation is already bounded, so the
    /// per-entry cache would add bookkeeping without saving rows).
    fn content_revision(&self) -> Option<u64> {
        match *self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            None | Some(crate::app::AgentView::Main) => self.main.content_revision(),
            Some(crate::app::AgentView::Subagent(_)) => None,
        }
    }

    fn content_blocks(&self) -> Option<std::sync::Arc<[u64]>> {
        match *self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            None | Some(crate::app::AgentView::Main) => self.main.content_blocks(),
            Some(crate::app::AgentView::Subagent(_)) => None,
        }
    }

    fn content_blocks_origin(&self) -> Option<u64> {
        match *self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            None | Some(crate::app::AgentView::Main) => self.main.content_blocks_origin(),
            Some(crate::app::AgentView::Subagent(_)) => None,
        }
    }

    fn render_block_into(&self, index: usize, width: usize, out: &mut Rows<'_>) {
        match *self
            .view
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            None | Some(crate::app::AgentView::Main) => {
                self.main.render_block_into(index, width, out)
            }
            Some(crate::app::AgentView::Subagent(_)) => self.render_into(width, out),
        }
    }

    fn invalidate(&self) {
        self.main.invalidate();
    }
}

/// W11-C main-screen mouse: resolve a left click against the regions the last
/// frame published ([`crate::core::DockMouseLayout`]). A click on the editor's
/// content rows positions the cursor (upstream `Editor.handleMouse`'s click
/// branch, the gesture the renderer synthesizes once press and release land on
/// the same cell); a click on an open selector overlay selects the row it
/// landed on (upstream `SelectList.handleMouse` press). Returns whether the
/// frame must repaint.
///
/// The alt-screen family (fullscreen) keeps its own richer router — selection,
/// scrollbar, wheel, hyperlinks — so this never runs there.
pub(crate) fn handle_main_screen_mouse(
    mouse: &crossterm::event::MouseEvent,
    app: &mut App,
) -> bool {
    use crossterm::event::{MouseButton, MouseEventKind};
    // Only a left press positions/selects; the release completes the gesture
    // (there is no drag-selection on the main screen — the terminal's own
    // scrollback and selection handle that).
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
        return false;
    }
    let layout = *app
        .mouse_layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The dock publishes FRAME rows; map the screen row through the layout
    // the last render left behind (main-screen scrollback included).
    let Some(frame_row) = app.core.screen_row_to_buffer_row(mouse.row as usize) else {
        return false;
    };
    let row = frame_row;
    let col = mouse.column as usize;
    // An open selector/dialog overlay owns the click: select the row it
    // landed on. The overlay is painted into the editor slot, so only its
    // painted rows are clickable.
    let overlay_open = app
        .overlay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .any_open();
    let dialog_open = app
        .dialog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();
    if overlay_open || dialog_open {
        let Some(overlay_row) = layout.overlay_row_at(row) else {
            return false;
        };
        // A dialog's only mouse affordance is nothing: upstream dialogs are
        // keyboard-driven, and so are the confirm/label editors. Selectors
        // click.
        let overlay = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if overlay.settings.is_some() {
            return overlay
                .settings
                .as_ref()
                .is_some_and(|menu| menu.click_row(overlay_row));
        }
        if overlay.model.is_some() {
            return overlay
                .model
                .as_ref()
                .is_some_and(|selector| selector.click_row(overlay_row));
        }
        if overlay.thinking.is_some() {
            return overlay
                .thinking
                .as_ref()
                .is_some_and(|selector| selector.click_row(overlay_row));
        }
        if overlay.fork.is_some() {
            return overlay
                .fork
                .as_ref()
                .is_some_and(|selector| selector.click_row(overlay_row));
        }
        if overlay.tree.is_some() {
            return overlay
                .tree
                .as_ref()
                .is_some_and(|selector| selector.click_row(overlay_row));
        }
        if overlay.scoped_models.is_some() {
            return overlay
                .scoped_models
                .as_ref()
                .is_some_and(|selector| selector.click_row(overlay_row));
        }
        return false;
    }
    // No overlay: resolve the click through the published regions (editor
    // block, then the autocomplete popup below it — the popup wins a click on
    // one of its item rows; upstream `Editor.handleMouse` routes the press
    // into `SelectList.handleMouse` first, editor.ts:632-654).
    let Some(region) = layout.region_at(row, col) else {
        return false;
    };
    match region {
        crate::core::MouseRegion::Autocomplete { row: top, .. } => {
            let item_row = row - top;
            let mut popup = app
                .autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(popup) = popup.as_mut() else {
                return false;
            };
            popup.click_row(item_row)
        }
        // The editor block: the border rows are not content, so they are
        // ignored (upstream `if (event.y <= 0 || event.y > visibleLineCount)`).
        crate::core::MouseRegion::Editor { .. } => {
            let Some(content_row) = layout.editor_content_row(row) else {
                return false;
            };
            let width = app.core.columns();
            let editor_rows = super::dock_editor_content_rows(app);
            let Some((line, column)) =
                app.editor
                    .cursor_position_at(width, editor_rows, content_row, col)
            else {
                return false;
            };
            app.editor.set_cursor_position(line, column);
            update_autocomplete(app);
            true
        }
        // An overlay region is handled above; nothing else is clickable.
        crate::core::MouseRegion::Selector { .. } => false,
    }
}
