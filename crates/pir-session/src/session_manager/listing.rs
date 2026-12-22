use super::*;

/// Pick a per-file read buffer for a listing. Small session headers do not
/// need a 1 MiB allocation per candidate; a directory with hundreds of tiny
/// sessions otherwise allocates hundreds of MiB in total just to read headers.
/// Large files get the full buffer because the scan is dominated by one or a
/// few multi-MiB lines.
pub(crate) fn listing_read_buffer_size(file_len: u64) -> usize {
    const SMALL: usize = 8 * 1024;
    const MEDIUM: usize = 64 * 1024;
    if file_len >= 8 * 1024 * 1024 {
        LISTING_READ_BUFFER_SIZE
    } else if file_len >= 256 * 1024 {
        MEDIUM
    } else {
        SMALL
    }
}
