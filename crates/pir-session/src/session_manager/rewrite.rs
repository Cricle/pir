use super::*;

/// Per-process rewrite sequence, so two rewrites of the same session path
/// never share a temp file (see [`unique_rewrite_path`]).
pub(crate) static REWRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A same-directory, process-unique temp path for one atomic rewrite. The
/// session path plus pid and a process-local counter keeps concurrent
/// rewriters from interleaving their temp contents; the rename stays atomic
/// because the temp lives on the same volume.
pub(crate) fn unique_rewrite_path(path: &Path) -> PathBuf {
    let sequence = REWRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}.{sequence}", std::process::id()));
    PathBuf::from(tmp_name)
}

/// The temp-file sequence the next rewrite will draw (test probe: a test can
/// place a leftover temp on an upcoming name and pin that the rewrite SKIPS it
/// instead of truncating it).
#[doc(hidden)]
pub fn next_rewrite_temp_sequence() -> u64 {
    REWRITE_SEQUENCE.load(Ordering::Relaxed)
}

/// Temp-file names to try before giving up on a rewrite.
///
/// The name is already unique per process, so a collision means a LEFTOVER
/// temp from a crashed (or still-running) writer that happened to use the same
/// pid (a recycled pid), or the previous pid holder crashed leaving debris.
/// A small bound is enough: every retry takes a fresh process-global sequence
/// number, so the names stay unique.
pub(crate) const REWRITE_TEMP_ATTEMPTS: usize = 8;

/// Create this rewrite's temp file EXCLUSIVELY (`create_new`) next to
/// `session_path`, walking to the next unique name while an existing temp
/// blocks it.
///
/// `create_new` is the invariant, not a detail: truncating an existing temp
/// would erase bytes another writer is still filling, and their contents would
/// then be published as one mixed transcript. A blocked name is therefore
/// skipped, never reused; a rewrite that cannot find a free name fails and
/// leaves the live session file intact. Returns the opened file and the name
/// it was created under (the caller renames exactly that name).
///
/// On Windows a temp another process holds open without delete sharing fails
/// with a sharing violation (raw error 32) rather than `AlreadyExists`, so
/// that is treated as "name taken" too; a genuinely unwritable directory
/// surfaces the same error after the attempts are spent.
pub(crate) fn create_new_rewrite_temp(
    session_path: &Path,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut last_error = None;
    for _ in 0..REWRITE_TEMP_ATTEMPTS {
        let candidate = unique_rewrite_path(session_path);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if is_taken_rewrite_temp(&error) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "no free rewrite temp name next to {} after {REWRITE_TEMP_ATTEMPTS} attempts",
                session_path.display()
            ),
        )
    }))
}

/// Whether a `create_new` failure means the temp NAME is taken (retry with the
/// next one) rather than the directory being unwritable.
pub(crate) fn is_taken_rewrite_temp(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    // ERROR_SHARING_VIOLATION: the name exists and its owner holds it open.
    cfg!(windows) && error.raw_os_error() == Some(32)
}

/// Make a completed rename durable by syncing the containing directory.
///
/// On Unix the file's own `sync_all` names only its inode; the rename is
/// durable once the DIRECTORY entry is synced. Windows has no directory
/// handle to sync through `std::fs` and `MoveFileExW` is already durable in
/// the metadata journal, so this is a no-op there. Best-effort: the rename
/// already published a complete file, and a failure here only costs
/// crash durability, which no caller can repair.
pub(crate) fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(dir) = path
            .parent()
            .and_then(|parent| std::fs::File::open(parent).ok())
        {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}
