use super::*;

impl DirtyRanges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark `[start, end)` dirty. Empty ranges are ignored.
    pub fn mark(&mut self, block: u64, start: usize, end: usize) {
        self.marks += 1;
        if start >= end {
            return;
        }
        self.merges += self.insert(block, start, end);
    }

    /// Mark one row dirty.
    pub fn mark_row(&mut self, block: u64, row: usize) {
        self.mark(block, row, row.saturating_add(1));
    }

    /// Replace the set with one whole-frame interval.
    pub fn mark_full(&mut self, rows: usize) {
        self.ranges.clear();
        self.merges = 0;
        self.marks = 1;
        if rows > 0 {
            self.ranges.push(DirtyRange {
                block: u64::MAX,
                start: 0,
                end: rows,
            });
        }
    }

    /// Absorb `other`'s intervals. Its historical merge/mark counts are
    /// preserved so a frame that carries pending marks into its own set
    /// reports the coalescing that already happened.
    pub fn extend(&mut self, other: DirtyRanges) {
        self.merges += other.merges;
        self.marks += other.marks;
        for range in other.ranges {
            self.merges += self.insert(range.block, range.start, range.end);
        }
    }

    /// Drop every interval and its per-set counters.
    pub fn clear(&mut self) {
        self.ranges.clear();
        self.merges = 0;
        self.marks = 0;
    }

    /// Number of coalesced intervals.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Distinct dirty rows after merging.
    pub fn rows(&self) -> usize {
        self.ranges
            .iter()
            .map(|range| range.end - range.start)
            .sum()
    }

    /// Coalescing insertions since this set was created/last cleared.
    pub fn merges(&self) -> u64 {
        self.merges
    }

    /// Marks accepted since this set was created/last cleared.
    pub fn marks(&self) -> u64 {
        self.marks
    }

    pub fn ranges(&self) -> &[DirtyRange] {
        &self.ranges
    }

    /// First dirty row, if any.
    pub fn first_row(&self) -> Option<usize> {
        self.ranges.first().map(|range| range.start)
    }

    /// One past the last dirty row, if any.
    pub fn last_row_end(&self) -> Option<usize> {
        self.ranges.last().map(|range| range.end)
    }

    pub fn contains_row(&self, row: usize) -> bool {
        self.ranges
            .binary_search_by(|range| {
                if row < range.start {
                    std::cmp::Ordering::Greater
                } else if row >= range.end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    /// Clamp every interval to `[0, max_rows)`; intervals starting past the
    /// end are dropped.
    pub fn clamp_rows(&mut self, max_rows: usize) {
        self.ranges.retain_mut(|range| {
            range.start = range.start.min(max_rows);
            range.end = range.end.min(max_rows);
            range.start < range.end
        });
    }

    /// Binary-search insertion with adjacency/overlap coalescing. Returns the
    /// number of existing intervals absorbed.
    fn insert(&mut self, block: u64, start: usize, end: usize) -> u64 {
        let mut new_start = start;
        let mut new_end = end;
        let mut new_block = block;
        let mut first = 0usize;
        while first < self.ranges.len() && self.ranges[first].end < new_start {
            first += 1;
        }
        let mut last = first;
        while last < self.ranges.len() && self.ranges[last].start <= new_end {
            let range = self.ranges[last];
            new_start = new_start.min(range.start);
            new_end = new_end.max(range.end);
            // Attribution follows frame order: the earliest block whose rows
            // are part of the merged interval.
            new_block = new_block.min(range.block);
            last += 1;
        }
        let absorbed = (last - first) as u64;
        if absorbed > 0 {
            self.ranges.splice(
                first..last,
                [DirtyRange {
                    block: new_block,
                    start: new_start,
                    end: new_end,
                }],
            );
        } else {
            self.ranges.insert(first, DirtyRange { block, start, end });
        }
        absorbed
    }
}

impl DirtyInbox {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(DirtyInboxState::default()),
            capacity: capacity.max(1),
        }
    }

    /// Record the newest revision of one block. O(pending blocks) worst case,
    /// no allocation once the block is present; callable from any thread and
    /// never blocked by a render (the renderer only holds the inner lock for
    /// the tiny drain swap).
    pub fn note_block(&self, block: u64, revision: u64) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pushes += 1;
        if state.overflow {
            return;
        }
        if let Some(entry) = state.blocks.iter_mut().find(|(id, _)| *id == block) {
            entry.1 = revision;
            state.coalesced += 1;
            return;
        }
        if state.blocks.len() >= self.capacity {
            state.blocks.clear();
            state.overflow = true;
            return;
        }
        state.blocks.push((block, revision));
    }

    /// Mark the whole next frame dirty (a structural change the per-block
    /// queue cannot describe). Collapses any pending blocks.
    pub fn note_full(&self) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pushes += 1;
        state.blocks.clear();
        state.overflow = true;
    }

    /// Swap the pending state out without ever waiting on the renderer.
    pub fn drain(&self) -> DirtyInboxBatch {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        DirtyInboxBatch {
            blocks: std::mem::take(&mut state.blocks),
            overflow: std::mem::take(&mut state.overflow),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .blocks
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total notes received (coalesced notes included).
    pub fn pushes(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pushes
    }

    /// Notes that replaced an already-pending block (latest-wins).
    pub fn coalesced(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .coalesced
    }
}
