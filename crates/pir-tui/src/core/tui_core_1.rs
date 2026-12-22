use super::*;

impl TuiCore {
    /// Whether `block` (packed component/block id) exists in the frame slots
    /// this build produced. Mirrors [`TuiCore::block_row_range`]'s geometry:
    /// a whole-component slot (no block decomposition) owns block 0, a
    /// decomposed slot owns its cached block indexes.
    fn frame_slot_contains_block(
        slots: &[FrameComponentSlot],
        decomposed_components: &[usize],
        block: u64,
    ) -> bool {
        let (component, block_index) = unpack_block_id(block);
        let Some(slot) = slots.get(component) else {
            return false;
        };
        if slot.blocks.is_empty() {
            block_index == 0 && !decomposed_components.contains(&component)
        } else {
            slot.blocks.get(block_index).is_some()
        }
    }

    /// Build the raw (undecorated) frame off the recycle pool: components
    /// write their rows into `frame_scratch` — a component that has not
    /// migrated to [`Component::render_into`] bridges its `render` lines into
    /// the same canvas, so every path yields the identical lines. The pool is
    /// refilled wherever a frame buffer is retired (see the `frame_scratch`
    /// assignments in [`TuiCore::render`]).
    pub(crate) fn frame_lines(&mut self, width: usize) -> Vec<String> {
        let trace = crate::search_trace::Timer::new();
        let mut scratch = std::mem::take(&mut self.frame_scratch);
        // Only a canvas that still holds the previous frame's RAW rows may
        // serve a same-position cache hit without comparing: a decorator or
        // width clamp may have rewritten rows that the cache would restore.
        let scratch_was_raw = self.frame_scratch_raw;
        let previous_scratch_len = scratch.len();
        // The pool is the previous RAW frame only when it also has the
        // previous frame's length. The first full repaint parks the retired
        // baseline (empty on the first frame), so an empty short pool must not
        // be treated as "every row already matches".
        let scratch_matches_last = scratch_was_raw && previous_scratch_len == self.last_frame.len();
        let theme = crate::theme::Theme::generation();
        let mut new_slots: Vec<FrameComponentSlot> = Vec::new();
        // Added after the slot push (or reused below) so the component slot's
        // shape (decomposed vs whole) is unambiguous even when a decomposed
        // component reports an empty block list.
        let mut decomposed_components: Vec<usize> = Vec::new();
        let mut work = RowsWork::default();
        let mut rerendered_rows = 0u64;
        let mut rebuilt_blocks = 0u64;
        let mut cached_rows = 0u64;
        let mut cache_copy_bytes = 0u64;
        let mut cache_buffer_allocs = 0u64;
        let mut cache_buffer_reuses = 0u64;
        // DIRTY2: take the marks producers accumulated since the last frame.
        // The set is already coalesced (adjacent/overlapping ranges merged)
        // and latest-wins per block, so N streaming deltas cost one tail
        // interval, not N entries. Deferred whole-block ranges from a
        // budget-limited frame are a separate input: their stale revisions
        // are re-processed without counting their old rows as new work.
        let mut dirty = std::mem::take(&mut self.pending_dirty);
        let deferred_in = std::mem::take(&mut self.deferred_blocks);
        let mut forced_blocks = std::mem::take(&mut self.pending_forced_blocks);
        for range in dirty.ranges() {
            if range.block != u64::MAX && !forced_blocks.contains(&range.block) {
                forced_blocks.push(range.block);
            }
        }
        for block in &deferred_in {
            if !forced_blocks.contains(block) {
                forced_blocks.push(*block);
            }
        }
        let mut assembled_rows = 0usize;
        let mut deferred_out: Vec<u64> = Vec::new();
        let mut processed_blocks: Vec<u64> = Vec::new();
        let row_budget = self.frame_row_budget;
        // Dirty markers are exact only when every append compared against the
        // previous frame's raw bytes. A decorated/clamped canvas (or a pool
        // that does not hold that whole frame) invalidates the comparison
        // baseline, so the regular diff falls back to a scan.
        let dirty_known = scratch_matches_last;
        if !dirty_known {
            // Pending absolute rows describe a canvas that no longer exists;
            // the full scan below is authoritative. Deferred block ids and
            // their forced flags stay valid: they name frame blocks, not
            // canvas rows, and the next frame must still retry them.
            dirty.clear();
        }
        let mut cursor = 0usize;
        {
            let content = self
                .content
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            new_slots.reserve(content.len());
            for (index, component) in content.iter().enumerate() {
                let revision = component.content_revision();
                let component_start = cursor;
                let previous = if index < self.frame_slots.len() {
                    Some(std::mem::take(&mut self.frame_slots[index]))
                } else {
                    None
                };
                let geometry_matches = previous
                    .as_ref()
                    .is_some_and(|slot| slot.width == width && slot.theme == theme);
                // The block sequence's origin: when the component reports one
                // and the previous frame's slot carries the same value (with
                // matching geometry), no block can have changed position —
                // the moved-block index below is skipped entirely. `None` on
                // either side keeps the conservative always-index behavior.
                let previous_origin = previous.as_ref().and_then(|slot| slot.origin);
                let blocks_origin = component.content_blocks_origin();
                let origin_moved = match (previous_origin, blocks_origin) {
                    (Some(previous), Some(current)) => previous != current,
                    _ => true,
                };
                if let Some(block_revisions) = component.content_blocks() {
                    let mut previous_blocks: Vec<Option<FrameBlockSlot>> = previous
                        .map(|slot| slot.blocks.into_iter().map(Some).collect())
                        .unwrap_or_default();
                    // Cross-position block reuse: a window slide (search
                    // reveal, transcript paging) changes block POSITIONS but
                    // not the entries' content revisions. Index the previous
                    // frame's blocks by revision so a block that MOVED is
                    // served from its cached rows instead of re-rendered.
                    // Revisions are content hashes: an equal revision implies
                    // byte-identical rows at this width/theme (geometry is
                    // checked at the component slot). Built only when the
                    // origin may have moved (see
                    // [`Component::content_blocks_origin`]): a steady band
                    // frame otherwise pays one `HashMap` insert plus one
                    // `Vec` allocation per materialized block every frame for
                    // an index that can never be consulted.
                    let mut previous_by_revision: std::collections::HashMap<u64, Vec<usize>> =
                        std::collections::HashMap::new();
                    if geometry_matches && origin_moved {
                        for (previous_index, slot) in previous_blocks.iter().enumerate() {
                            if let Some(block) = slot {
                                previous_by_revision
                                    .entry(block.revision)
                                    .or_default()
                                    .push(previous_index);
                            }
                        }
                    }
                    let mut blocks = Vec::with_capacity(block_revisions.len());
                    for (block_index, block_revision) in block_revisions.iter().copied().enumerate()
                    {
                        let block_id = pack_block_id(index, block_index);
                        let forced = forced_blocks.contains(&block_id);
                        let same_position = !forced
                            && geometry_matches
                            && previous_blocks
                                .get(block_index)
                                .and_then(Option::as_ref)
                                .is_some_and(|block| block.revision == block_revision);
                        let mut reused_moved = false;
                        let previous_block = if same_position {
                            previous_blocks.get_mut(block_index).and_then(Option::take)
                        } else if !forced && geometry_matches {
                            let mut found = None;
                            if let Some(indices) = previous_by_revision.get_mut(&block_revision) {
                                while let Some(previous_index) = indices.pop() {
                                    if previous_index == block_index {
                                        continue;
                                    }
                                    if let Some(block) = previous_blocks
                                        .get_mut(previous_index)
                                        .and_then(Option::take)
                                    {
                                        found = Some(block);
                                        reused_moved = true;
                                        break;
                                    }
                                }
                            }
                            match found {
                                Some(block) => Some(block),
                                None => previous_blocks.get_mut(block_index).and_then(Option::take),
                            }
                        } else {
                            previous_blocks.get_mut(block_index).and_then(Option::take)
                        };
                        let hit = same_position || reused_moved;
                        let previous_start = previous_block.as_ref().map(|block| block.start);
                        let had_previous = previous_block.is_some();
                        // Frame budget: once this frame has assembled its
                        // dirty row allowance, defer the remaining blocks.
                        // Deferral is only safe for an unchanged position on a
                        // clean raw canvas: the old rows stay exactly where
                        // they are, the old revision stays in the slot (so
                        // the next frame sees the miss again), and the range
                        // is carried in `pending_dirty`. No token is lost —
                        // the component state is already the newest one.
                        if !hit
                            && !forced
                            && row_budget > 0
                            && assembled_rows >= row_budget
                            && scratch_matches_last
                            && previous_block
                                .as_ref()
                                .is_some_and(|block| block.start == cursor)
                        {
                            if let Some(block) = previous_block {
                                let len = block.rows.len();
                                cursor += len;
                                if !deferred_out.contains(&block_id) {
                                    deferred_out.push(block_id);
                                }
                                blocks.push(block);
                                continue;
                            }
                        }
                        let mut rows = previous_block.map(|block| block.rows).unwrap_or_default();
                        let mut carried_rows = 0u64;
                        // Exact local rows the block's own recycled pool had
                        // to rewrite. On an unchanged block position with a
                        // clean raw canvas the frame assembly can advance over
                        // the clean rows without comparing or copying them;
                        // only these local rows enter the frame's dirty set.
                        let mut block_changed: Vec<usize> = Vec::new();
                        if !hit {
                            let reused = had_previous;
                            if reused {
                                cache_buffer_reuses += 1;
                            } else {
                                cache_buffer_allocs += 1;
                            }
                            let rendered_len;
                            {
                                let mut out = Rows::new(&mut rows);
                                component.render_block_into(block_index, width, &mut out);
                                out.trim();
                                work += out.work();
                                rendered_len = out.len();
                                carried_rows = out.carried_rows();
                                block_changed.extend_from_slice(out.changed_rows());
                            }
                            // A streaming block whose append-stable prefix was
                            // carried over in the block's own row pool did not
                            // actually rebuild those rows. `rerendered_rows`
                            // reports the rows the block wrote past the
                            // carried prefix; the full prefix is still served
                            // from that block cache below.
                            rerendered_rows += (rendered_len as u64).saturating_sub(carried_rows);
                            rebuilt_blocks += 1;
                        }
                        // A hit at the SAME frame position on a clean raw
                        // canvas already holds exactly these bytes: serve it
                        // with no comparison and no write.
                        if hit
                            && previous_start == Some(cursor)
                            && scratch_matches_last
                            && cursor + rows.len() <= scratch.len()
                        {
                            cached_rows += rows.len() as u64;
                        } else {
                            let scratch_len = scratch.len();
                            let mut out = Rows::at(&mut scratch, cursor);
                            // A block miss at an unchanged position on the
                            // previous raw frame: the canvas rows outside
                            // `block_changed` already hold this block's bytes,
                            // so the dirty interval is exactly the local
                            // changes (a streaming delta is its tail rows).
                            let local_tail =
                                !hit && previous_start == Some(cursor) && scratch_matches_last;
                            if local_tail {
                                let before = out.work().row_write_bytes;
                                let mut local_pos = 0usize;
                                for &local in &block_changed {
                                    if local < local_pos || local >= rows.len() {
                                        continue;
                                    }
                                    out.skip_clean(local - local_pos);
                                    out.push(&rows[local]);
                                    local_pos = local + 1;
                                }
                                if local_pos < rows.len() {
                                    out.skip_clean(rows.len() - local_pos);
                                }
                                cache_copy_bytes += out.work().row_write_bytes - before;
                            } else {
                                // A block miss whose Markdown prefix was carried
                                // in the block pool is also carried in the frame
                                // canvas only when the block did not move (the
                                // rows at `cursor..` are still last frame's raw
                                // block) and the canvas is the previous raw frame.
                                // Scrolling, decorators, width changes and any
                                // other position move fall back to the full
                                // compare-and-copy path.
                                let frame_carried = if !hit
                                    && carried_rows > 0
                                    && previous_start == Some(cursor)
                                    && scratch_matches_last
                                    && cursor + carried_rows.min(rows.len() as u64) as usize
                                        <= scratch_len
                                {
                                    carried_rows.min(rows.len() as u64) as usize
                                } else {
                                    0
                                };
                                if frame_carried > 0 {
                                    out.skip_unchanged(frame_carried);
                                    let actual = out.carried_rows() as usize;
                                    cache_copy_bytes += out.append_cached(&rows[actual..]);
                                } else {
                                    cache_copy_bytes += out.append_cached(&rows);
                                }
                            }
                            if dirty_known {
                                for &row in out.changed_rows() {
                                    dirty.mark(block_id, row, row.saturating_add(1));
                                }
                            }
                            work += out.work();
                            if hit {
                                cached_rows += rows.len() as u64;
                            } else {
                                // The carried prefix was served from the block
                                // pool without re-rendering it this frame.
                                cached_rows += carried_rows;
                            }
                        }
                        assembled_rows += rows.len();
                        cursor += rows.len();
                        blocks.push(FrameBlockSlot {
                            revision: block_revision,
                            start: cursor.saturating_sub(rows.len()),
                            rows,
                        });
                        processed_blocks.push(block_id);
                    }
                    // Previous blocks beyond the new count are dropped with
                    // `previous_blocks`; their rows are not part of the frame.
                    new_slots.push(FrameComponentSlot {
                        revision,
                        width,
                        theme,
                        start: component_start,
                        rows: Vec::new(),
                        blocks,
                        origin: blocks_origin,
                    });
                    decomposed_components.push(index);
                    continue;
                }
                let component_block_id = pack_block_id(index, 0);
                let forced_component = forced_blocks.contains(&component_block_id);
                let cache_hit = !forced_component
                    && revision.is_some_and(|revision| {
                        geometry_matches
                            && previous.as_ref().is_some_and(|slot| {
                                slot.revision == Some(revision) && slot.blocks.is_empty()
                            })
                    });
                // Whole-component frame-budget deferral (same contract as the
                // per-block branch): keep the old slot/canvas and carry the
                // range to the next frame.
                if !cache_hit
                    && row_budget > 0
                    && assembled_rows >= row_budget
                    && scratch_matches_last
                {
                    let deferrable = previous.as_ref().is_some_and(|slot| {
                        slot.start == cursor && slot.blocks.is_empty() && slot.revision.is_some()
                    });
                    if deferrable {
                        if let Some(slot) = previous {
                            let len = slot.rows.len();
                            cursor += len;
                            if !deferred_out.contains(&component_block_id) {
                                deferred_out.push(component_block_id);
                            }
                            new_slots.push(slot);
                            continue;
                        }
                    }
                }
                if cache_hit {
                    // The slot's rows were produced under this exact
                    // (revision, width, theme). A same-position hit on a clean
                    // raw canvas is served without touching the canvas; a hit
                    // whose position moved (or whose canvas was decorated)
                    // re-appends through the exact-content check.
                    let start = previous.as_ref().map_or(usize::MAX, |slot| slot.start);
                    let rows = previous.map(|slot| slot.rows).unwrap_or_default();
                    if start == cursor
                        && scratch_matches_last
                        && cursor + rows.len() <= scratch.len()
                    {
                        cached_rows += rows.len() as u64;
                    } else {
                        let mut out = Rows::at(&mut scratch, cursor);
                        cache_copy_bytes += out.append_cached(&rows);
                        if dirty_known {
                            for &row in out.changed_rows() {
                                dirty.mark(component_block_id, row, row.saturating_add(1));
                            }
                        }
                        work += out.work();
                        cached_rows += rows.len() as u64;
                    }
                    assembled_rows += rows.len();
                    cursor += rows.len();
                    new_slots.push(FrameComponentSlot {
                        revision,
                        width,
                        theme,
                        start: component_start,
                        rows,
                        blocks: Vec::new(),
                        origin: blocks_origin,
                    });
                    processed_blocks.push(component_block_id);
                } else if let Some(revision) = revision {
                    // Content changed: rebuild this component's cached rows
                    // in the slot's recycled buffer (a first render allocates
                    // the Vec; every later miss rewinds the same one), then
                    // append them at the current frame position with the
                    // exact-content check.
                    let (mut rows, previous_start, had_previous) = match previous {
                        Some(slot) if slot.revision.is_some() => {
                            let start = slot.start;
                            (slot.rows, Some(start), true)
                        }
                        _ => (Vec::new(), None, false),
                    };
                    if had_previous {
                        cache_buffer_reuses += 1;
                    } else {
                        cache_buffer_allocs += 1;
                    }
                    let mut component_changed: Vec<usize> = Vec::new();
                    {
                        let mut out = Rows::new(&mut rows);
                        component.render_into(width, &mut out);
                        out.trim();
                        work += out.work();
                        component_changed.extend_from_slice(out.changed_rows());
                    }
                    let local_tail =
                        had_previous && previous_start == Some(cursor) && scratch_matches_last;
                    if local_tail {
                        let mut out = Rows::at(&mut scratch, cursor);
                        let before = out.work().row_write_bytes;
                        let mut local_pos = 0usize;
                        for &local in &component_changed {
                            if local < local_pos || local >= rows.len() {
                                continue;
                            }
                            out.skip_clean(local - local_pos);
                            out.push(&rows[local]);
                            local_pos = local + 1;
                        }
                        if local_pos < rows.len() {
                            out.skip_clean(rows.len() - local_pos);
                        }
                        cache_copy_bytes += out.work().row_write_bytes - before;
                        if dirty_known {
                            for &row in out.changed_rows() {
                                dirty.mark(component_block_id, row, row.saturating_add(1));
                            }
                        }
                        work += out.work();
                    } else {
                        let mut out = Rows::at(&mut scratch, cursor);
                        cache_copy_bytes += out.append_cached(&rows);
                        if dirty_known {
                            for &row in out.changed_rows() {
                                dirty.mark(component_block_id, row, row.saturating_add(1));
                            }
                        }
                        work += out.work();
                    }
                    rerendered_rows += rows.len() as u64;
                    rebuilt_blocks += 1;
                    assembled_rows += rows.len();
                    cursor += rows.len();
                    new_slots.push(FrameComponentSlot {
                        revision: Some(revision),
                        width,
                        theme,
                        start: component_start,
                        rows,
                        blocks: Vec::new(),
                        origin: blocks_origin,
                    });
                    processed_blocks.push(component_block_id);
                } else {
                    // Unversioned component: render it into the frame
                    // directly, exactly like the pre-cache path.
                    let mut out = Rows::at(&mut scratch, cursor);
                    component.render_into(width, &mut out);
                    let len = out.len() - cursor;
                    if dirty_known {
                        for &row in out.changed_rows() {
                            dirty.mark(component_block_id, row, row.saturating_add(1));
                        }
                    }
                    work += out.work();
                    rerendered_rows += len as u64;
                    rebuilt_blocks += 1;
                    cursor += len;
                    new_slots.push(FrameComponentSlot {
                        revision: None,
                        width,
                        theme,
                        start: component_start,
                        rows: Vec::new(),
                        blocks: Vec::new(),
                        origin: None,
                    });
                    processed_blocks.push(component_block_id);
                }
            }
        }
        // Rows the new frame shrank away are removals the diff must process
        // even though no remaining row was written.
        if cursor < previous_scratch_len && dirty_known {
            dirty.mark(u64::MAX, cursor, previous_scratch_len);
        }
        scratch.truncate(cursor);
        if dirty_known {
            // `dirty` is already sorted, non-overlapping and non-adjacent:
            // the interval set is what the snapshot copy and the changed-line
            // scan consume, so a 100-row tail travels as one range instead of
            // a 100-entry Vec.
            self.last_frame_dirty = Some(dirty);
        } else {
            self.last_frame_dirty = None;
        }
        // Carried to the next frame only when this frame hit its row budget
        // or a block could not be safely deferred; the stale slot revision
        // makes the next frame see the miss again, so the newest component
        // state is eventually painted (tokens are never dropped). A deferred
        // block id whose block WAS processed this frame is dropped, and an id
        // whose block/component no longer exists in the new frame is dropped
        // too: a vanished id would otherwise stay in `deferred_blocks`
        // forever, keeping `has_pending_dirty()` true and the idle loop
        // repainting at the 60 fps cadence with no work to do.
        for block in deferred_in {
            if !processed_blocks.contains(&block)
                && !deferred_out.contains(&block)
                && Self::frame_slot_contains_block(&new_slots, &decomposed_components, block)
            {
                deferred_out.push(block);
            }
        }
        self.deferred_blocks = deferred_out;
        let dirty_rows = self
            .last_frame_dirty
            .as_ref()
            .map_or(0, |dirty| dirty.rows() as u64);
        let dirty_ranges_merged = self
            .last_frame_dirty
            .as_ref()
            .map_or(0, DirtyRanges::merges);
        // Every row of the rebuilt canvas was either left as the previous raw
        // row (a same-position hit) or pushed through the exact-content check;
        // the canvas therefore holds raw frame bytes again.
        self.frame_scratch_raw = true;
        self.frame_slots = new_slots;
        self.last_rows_work = work;
        self.last_frame_work = FrameWork {
            rebuilt_rows: rerendered_rows,
            rebuilt_blocks,
            rerendered_rows,
            cached_rows,
            cache_copy_bytes,
            cache_buffer_allocs,
            cache_buffer_reuses,
            dirty_rows,
            dirty_ranges_merged,
            ..FrameWork::default()
        };
        FRAME_WORK
            .rebuilt_rows
            .fetch_add(rerendered_rows, Ordering::Relaxed);
        FRAME_WORK
            .rebuilt_blocks
            .fetch_add(rebuilt_blocks, Ordering::Relaxed);
        FRAME_WORK
            .rerendered_rows
            .fetch_add(rerendered_rows, Ordering::Relaxed);
        FRAME_WORK
            .cached_rows
            .fetch_add(cached_rows, Ordering::Relaxed);
        FRAME_WORK
            .cache_copy_bytes
            .fetch_add(cache_copy_bytes, Ordering::Relaxed);
        FRAME_WORK
            .cache_buffer_allocs
            .fetch_add(cache_buffer_allocs, Ordering::Relaxed);
        FRAME_WORK
            .cache_buffer_reuses
            .fetch_add(cache_buffer_reuses, Ordering::Relaxed);
        FRAME_WORK
            .dirty_rows
            .fetch_add(dirty_rows, Ordering::Relaxed);
        FRAME_WORK
            .dirty_ranges_merged
            .fetch_add(dirty_ranges_merged, Ordering::Relaxed);
        trace.log(
            "frame_lines",
            &[
                ("rows", scratch.len() as u128),
                ("rebuilt", rebuilt_blocks as u128),
                ("rerendered", rerendered_rows as u128),
                ("cached", cached_rows as u128),
            ],
        );
        scratch
    }

    /// Upstream `SEGMENT_RESET` (tui.ts:423), applied per line by
    /// `applyLineResets` (tui-main-screen.ts:275). The diff renderer erases
    /// rows with `2K`, which clears cells but NOT attributes, so a line
    /// ending with an open SGR run (or an OSC-8 hyperlink) would bleed its
    /// style into the next row's clear — visible as colored/underlined
    /// leftovers after content shrinks or streams.
    ///
    /// The reset is LAZY (this lane): it is appended to a row at the moment
    /// the frame writes that row, never to rows the frame did not write. A
    /// row that is not written keeps the baseline bytes it was written with —
    /// reset included — so the terminal never needs a whole-frame pass, the
    /// unpainted rows are no longer re-touched every frame, and
    /// [`FrameWork::reset_rows`] equals the frame's WRITTEN row count.
    pub(crate) fn append_line_reset(line: &mut String) {
        line.push_str(SEGMENT_RESET);
    }
}
