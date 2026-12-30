use super::*;

// File helpers
// ---------------------------------------------------------------------------

/// Cheap change detector for one configuration file: length plus modification
/// time, taken from a single `metadata` call. A config-derived cache reuses an
/// entry only while this stamp is unchanged, so an edited, replaced or deleted
/// file is re-read instead of a stale value being served.
///
/// Deliberately NOT a content hash: validating a cached value must not read the
/// file (the callers run on request/config-load paths). A same-length rewrite
/// inside the filesystem's mtime granularity is the one edit this cannot see
/// (NTFS/ext4 report 100ns/tick timestamps, so this is a corner case); the
/// `!command` consumer also exposes
/// `providers::config_value::clear_config_value_cache` for a caller that knows
/// it must not miss such an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// File length in bytes.
    pub len: u64,
    /// Last modification time, when the platform reports one.
    pub modified: Option<std::time::SystemTime>,
}

/// The current [`FileStamp`] of `path`, or `None` when it cannot be stat'ed
/// (absent, unreadable, or not a regular file). `None` is itself a stable
/// state: the file appearing later changes the stamp.
pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Read a lossy user-authored text file with a hard byte cap. The initial
/// metadata check is only a fast rejection; the bounded stream read closes the
/// stat/read race for files that grow after the check.
pub(super) fn read_text_file_lossy_capped(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<String>> {
    use std::io::Read as _;
    let file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(Some(
        text.strip_prefix('\u{feff}').unwrap_or(&text).to_string(),
    ))
}

pub(super) fn read_text_file(path: &Path) -> Option<String> {
    read_text_file_checked(path).ok().flatten()
}

/// Read a text file, stripping a UTF-8 BOM, distinguishing a missing file
/// (`Ok(None)`) from a real read failure (`Err`): a settings file that exists
/// but cannot be read (permissions, invalid UTF-8, a directory, …) must be
/// reported as a startup diagnostic instead of silently treated as absent.
/// `read_text_file` keeps the lossy `Option` shape for callers that only want
/// the content (persistence); user-authored context files use the bounded
/// lossy helper instead.
pub(super) fn read_text_file_checked(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            text.strip_prefix('\u{feff}').unwrap_or(&text).to_string(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Bounded acquisition attempts for the settings-file lock (the shared
/// advisory-lock shape).
pub use crate::config::advisory_lock::{write_private_text_atomic, write_text_atomic};

/// A lock older than this window is considered abandoned (its owner died
/// mid-write) and is taken over, matching the trust store's stale-lock policy.
const SETTINGS_LOCK_STALE_AFTER: Duration = Duration::from_secs(10);

/// Acquire an exclusive advisory lock on `path` (a sibling `<path>.lock`
/// marker, upstream `proper-lockfile` equivalent) and run `f`, releasing
/// afterwards. The write is last-writer-wins, matching degraded upstream
/// behavior when locking is impossible: a failed acquisition still runs `f`.
/// Shared with the other agent-dir file stores (models-store, trust).
pub fn with_settings_file_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    with_file_lock(path, f)
}

pub(super) fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    match crate::config::advisory_lock::acquire(path, SETTINGS_LOCK_STALE_AFTER) {
        Ok(guard) => {
            let result = f();
            drop(guard);
            result
        }
        // Locking is best effort here: a live holder for the whole retry
        // window (or a filesystem that refuses the marker) must not lose the
        // write. The atomic writer keeps a concurrent reader from seeing a
        // torn file anyway.
        Err(_) => f(),
    }
}

/// Canonicalize a path for identity comparisons, stripping the Windows `\\?\`
/// / `\\?\UNC\` extended-length prefixes that `fs::canonicalize` emits.
///
/// Single implementation, owned by [`crate::config::trust::normalize_cwd`].
pub(super) use crate::config::trust::normalize_cwd as canonicalize_lossy;
