use super::*;

impl Drop for Rows<'_> {
    /// Publish this canvas's counters to the process-wide [`RowsWork`] as one
    /// relaxed add per field, instead of one atomic per row. The counters are
    /// read by frame tests/probes after the render returns, never mid-canvas,
    /// and `count_global == false` scratch probes stay invisible.
    fn drop(&mut self) {
        if !self.count_global {
            return;
        }
        let work = self.work;
        ROWS_WORK
            .row_writes
            .fetch_add(work.row_writes, Ordering::Relaxed);
        ROWS_WORK
            .row_write_bytes
            .fetch_add(work.row_write_bytes, Ordering::Relaxed);
        ROWS_WORK
            .row_reuse_bytes
            .fetch_add(work.row_reuse_bytes, Ordering::Relaxed);
        ROWS_WORK
            .rows_reused
            .fetch_add(work.rows_reused, Ordering::Relaxed);
        ROWS_WORK
            .pool_growth
            .fetch_add(work.pool_growth, Ordering::Relaxed);
        ROWS_WORK
            .row_compare_bytes
            .fetch_add(work.row_compare_bytes, Ordering::Relaxed);
        ROWS_WORK
            .rows_carried
            .fetch_add(work.rows_carried, Ordering::Relaxed);
    }
}
