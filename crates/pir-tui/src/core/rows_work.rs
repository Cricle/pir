use super::*;

impl RowsWork {
    /// The process-wide counters as of now (tests / probes).
    #[doc(hidden)]
    pub fn snapshot() -> Self {
        Self {
            row_writes: ROWS_WORK.row_writes.load(Ordering::Relaxed),
            row_write_bytes: ROWS_WORK.row_write_bytes.load(Ordering::Relaxed),
            row_reuse_bytes: ROWS_WORK.row_reuse_bytes.load(Ordering::Relaxed),
            rows_reused: ROWS_WORK.rows_reused.load(Ordering::Relaxed),
            pool_growth: ROWS_WORK.pool_growth.load(Ordering::Relaxed),
            row_compare_bytes: ROWS_WORK.row_compare_bytes.load(Ordering::Relaxed),
            rows_carried: ROWS_WORK.rows_carried.load(Ordering::Relaxed),
        }
    }

    /// Zero every counter.
    #[doc(hidden)]
    pub fn reset() {
        ROWS_WORK.row_writes.store(0, Ordering::Relaxed);
        ROWS_WORK.row_write_bytes.store(0, Ordering::Relaxed);
        ROWS_WORK.row_reuse_bytes.store(0, Ordering::Relaxed);
        ROWS_WORK.rows_reused.store(0, Ordering::Relaxed);
        ROWS_WORK.pool_growth.store(0, Ordering::Relaxed);
        ROWS_WORK.row_compare_bytes.store(0, Ordering::Relaxed);
        ROWS_WORK.rows_carried.store(0, Ordering::Relaxed);
    }
}

impl std::ops::AddAssign for RowsWork {
    fn add_assign(&mut self, other: Self) {
        self.row_writes += other.row_writes;
        self.row_write_bytes += other.row_write_bytes;
        self.row_reuse_bytes += other.row_reuse_bytes;
        self.rows_reused += other.rows_reused;
        self.pool_growth += other.pool_growth;
        self.row_compare_bytes += other.row_compare_bytes;
        self.rows_carried += other.rows_carried;
    }
}

/// Pack a component/block pair into the id recorded on [`DirtyRange`]s.
///
/// The high 32 bits hold the top-level component index and the low 32 bits
/// the block index inside it (0 for a whole-component slot). The packing is
/// only an attribution/debug key; rows are the authoritative coordinates.
#[doc(hidden)]
pub const fn pack_block_id(component: usize, block: usize) -> u64 {
    ((component as u64) << 32) | (block as u64 & 0xffff_ffff)
}

/// Inverse of [`pack_block_id`].
#[doc(hidden)]
pub const fn unpack_block_id(id: u64) -> (usize, usize) {
    ((id >> 32) as usize, (id & 0xffff_ffff) as usize)
}
