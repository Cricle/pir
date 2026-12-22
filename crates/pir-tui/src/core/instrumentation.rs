use super::*;

impl FrameWork {
    /// The process-wide counters as of now (tests / probes).
    #[doc(hidden)]
    pub fn snapshot() -> Self {
        Self {
            rebuilt_rows: FRAME_WORK.rebuilt_rows.load(Ordering::Relaxed),
            rebuilt_blocks: FRAME_WORK.rebuilt_blocks.load(Ordering::Relaxed),
            rerendered_rows: FRAME_WORK.rerendered_rows.load(Ordering::Relaxed),
            cached_rows: FRAME_WORK.cached_rows.load(Ordering::Relaxed),
            cache_copy_bytes: FRAME_WORK.cache_copy_bytes.load(Ordering::Relaxed),
            cache_buffer_allocs: FRAME_WORK.cache_buffer_allocs.load(Ordering::Relaxed),
            cache_buffer_reuses: FRAME_WORK.cache_buffer_reuses.load(Ordering::Relaxed),
            snapshot_rows: FRAME_WORK.snapshot_rows.load(Ordering::Relaxed),
            snapshot_bytes: FRAME_WORK.snapshot_bytes.load(Ordering::Relaxed),
            diff_scanned_rows: FRAME_WORK.diff_scanned_rows.load(Ordering::Relaxed),
            diff_skipped_rows: FRAME_WORK.diff_skipped_rows.load(Ordering::Relaxed),
            dirty_rows: FRAME_WORK.dirty_rows.load(Ordering::Relaxed),
            dirty_ranges_merged: FRAME_WORK.dirty_ranges_merged.load(Ordering::Relaxed),
            reset_rows: FRAME_WORK.reset_rows.load(Ordering::Relaxed),
        }
    }

    /// Zero every counter (tests read a per-frame delta around a render).
    #[doc(hidden)]
    pub fn reset() {
        FRAME_WORK.rebuilt_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.rebuilt_blocks.store(0, Ordering::Relaxed);
        FRAME_WORK.rerendered_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.cached_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.cache_copy_bytes.store(0, Ordering::Relaxed);
        FRAME_WORK.cache_buffer_allocs.store(0, Ordering::Relaxed);
        FRAME_WORK.cache_buffer_reuses.store(0, Ordering::Relaxed);
        FRAME_WORK.snapshot_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.snapshot_bytes.store(0, Ordering::Relaxed);
        FRAME_WORK.diff_scanned_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.diff_skipped_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.dirty_rows.store(0, Ordering::Relaxed);
        FRAME_WORK.dirty_ranges_merged.store(0, Ordering::Relaxed);
        FRAME_WORK.reset_rows.store(0, Ordering::Relaxed);
    }
}
