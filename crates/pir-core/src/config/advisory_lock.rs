//! The ONE advisory-lock implementation for the agent-dir file stores.
//!
//! `trust.json`, `settings.json`, the models store and `auth.json` all use the
//! same cross-process protocol, which used to be written twice (`config::trust`
//! and `config::settings::files`) with the liveness helpers in a third module
//! that the two imported in opposite directions. This module owns it:
//!
//! - lock file: a sibling `<target>.lock`, created with `create_new(true)` so
//!   exactly one writer wins;
//! - body: the owner token `"{pid}-{seq}"` (the pid keeps stale-lock takeover
//!   honest — age alone deleted a slow writer's lock);
//! - acquisition: up to [`LOCK_ATTEMPTS`] tries, [`LOCK_RETRY_DELAY`] apart,
//!   taking over a lock whose owner is provably gone after the caller's stale
//!   window;
//! - release: RAII; the body is re-read before unlinking, so a process that
//!   lost a takeover race never deletes the new owner's lock;
//! - atomic write: same-directory temp file + `sync_all` + rename.
//!
//! The on-disk bytes are unchanged from both former copies, so a running
//! process of either build interoperates with this one.
//!
//! Callers keep their own stale window (10 s for trust and settings); it is a
//! parameter, not a policy in this module.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Bounded acquisition attempts (the shape both former copies used).
pub const LOCK_ATTEMPTS: u32 = 10;

/// Delay between acquisition attempts.
pub const LOCK_RETRY_DELAY: Duration = Duration::from_millis(20);

/// A held advisory lock. Dropping it releases the lock, but only when the
/// file still carries THIS owner's token.
pub struct Lock {
    path: PathBuf,
    token: String,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path)
            .ok()
            .is_some_and(|contents| contents == self.token)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Acquire the sibling `<target>.lock` exclusively.
///
/// The parent directory is created first. On contention the lock is taken
/// over only when its owner is provably gone (see
/// [`reclaim_if_owner_is_gone`]); after [`LOCK_ATTEMPTS`] the error is
/// `TimedOut`. The caller decides whether that is fatal (the trust store) or
/// degraded (the settings writers run anyway, last-writer-wins).
pub fn acquire(target: &Path, stale_after: Duration) -> io::Result<Lock> {
    static LOCK_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let lock_path = PathBuf::from(format!("{}.lock", target.display()));
    let token = format!(
        "{}-{}",
        std::process::id(),
        LOCK_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    for attempt in 0..LOCK_ATTEMPTS {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = file.write_all(token.as_bytes()) {
                    let _ = fs::remove_file(&lock_path);
                    return Err(error);
                }
                return Ok(Lock {
                    path: lock_path,
                    token,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if reclaim_if_owner_is_gone(&lock_path, stale_after) {
                    continue;
                }
                if attempt + 1 < LOCK_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("failed to acquire advisory lock: {}", lock_path.display()),
    ))
}

// ---------------------------------------------------------------------------
// Atomic write
// ---------------------------------------------------------------------------

/// Write `contents` to `path` atomically: serialize into a same-directory
/// temp file, then rename it over the target. A crash mid-write leaves the
/// previous contents intact, and a concurrent reader (another process loading
/// settings) never observes a truncated document. On Unix the target's
/// existing permission bits are carried over to the replacement (a newly
/// created file otherwise gets the process default mode).
pub fn write_text_atomic(path: &Path, contents: &str) -> io::Result<()> {
    write_text_atomic_impl(path, contents, None)
}

/// [`write_text_atomic`] for a file that may contain secrets (`auth.json`):
/// a newly created file is `0o600` on Unix (an existing file keeps its mode).
pub fn write_private_text_atomic(path: &Path, contents: &str) -> io::Result<()> {
    write_text_atomic_impl(path, contents, Some(0o600))
}

fn write_text_atomic_impl(
    path: &Path,
    contents: &str,
    create_mode: Option<u32>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_owned());
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{unique}", std::process::id()));
    let outcome = (|| {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mode = fs::metadata(path)
                .ok()
                .map(|metadata| {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.permissions().mode() & 0o777
                })
                .or(create_mode)
                .unwrap_or(0o666);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&temp_path)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            use std::io::Write;
            let _ = create_mode;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        // Same-directory rename is an atomic replace (POSIX rename; Windows
        // `MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`).
        fs::rename(&temp_path, path)
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    outcome
}

// ---------------------------------------------------------------------------
// Liveness: is the lock's owner gone?
// ---------------------------------------------------------------------------

// One liveness rule for the agent-dir lock files.
//
// Every store publishes a sibling `*.lock` whose body is an owner token and
// reclaims it after a fixed age. The predicates used to call that "its owner
// process died", but only the age was ever consulted: a process that held a
// lock while doing something slow (a large file, a slow disk, a debugger pause)
// had its lock deleted out from under it after the window, and two writers then
// interleaved.
//
// Every one of those tokens already starts with the owner's pid
// (`"{pid}-{seq}"` / `"{pid}-{nanos}"`), so the probe is one parse plus the
// shared [`crate::process_probe`] liveness check. Age stays in the picture as
// the fallback for a body this cannot parse — a lock written by an older build
// carries no readable pid, and refusing to reclaim those would strand them for
// the rest of the installation's life.
//
// Deliberately no `start_token` comparison here: unlike the session writer lock
// (where a reused pid must never be treated as the original owner), these locks
// live for milliseconds and are recreated by the next writer, so a reused pid is
// only ever a transient false "live" — the age fallback still retires it, and a
// false "stale" would be the harmful direction.
//
// ## Taking a lock over is one atomic step
//
// [`lock_is_reclaimable`] is the decision; it is NOT what a caller should use
// before unlinking. Between "the owner is gone" and the `remove_file`, another
// process can reclaim the same lock and publish a fresh one — deleting that
// fresh lock leaves both writers believing they hold it. [`reclaim_if_owner_is_gone`]
// closes that window by re-reading the body and requiring it to be unchanged
// before unlinking, the same read/decide/reread/remove shape as
// `pir-session`'s `reclaim_provably_dead_session_lock` (only the body FORMAT
// differs, which is why the parser is the one part that is not shared).

/// The pid a lock body's owner token names, when it starts with one.
///
/// Tokens are `"{pid}-{suffix}"`. Anything else (an empty body, a bare
/// timestamp from an older build, a partially written token) yields `None`.
pub(crate) fn lock_owner_pid(contents: &str) -> Option<u32> {
    let (pid, suffix) = contents.trim().split_once('-')?;
    // Reject a body whose first field is not purely numeric: `split_once` alone
    // would accept `"abc-123"`.
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // A token is `pid-sequence`; a body without the separator is not ours.
    if suffix.is_empty() {
        return None;
    }
    pid.parse().ok()
}

/// Whether `body` names an owner that is provably gone.
///
/// The body-format-independent half of the rule: `Some(pid)` is judged by the
/// shared process probe, and a body this cannot parse keeps the age-only answer.
/// A body naming THIS process is never reclaimable — a second thread here may
/// hold the lock legitimately.
fn body_names_dead_owner(body: &str) -> bool {
    match lock_owner_pid(body) {
        Some(pid) if pid == std::process::id() => false,
        Some(pid) => !crate::process_probe::process_is_alive(pid),
        // No readable pid (a legacy or partial body): age is all we have.
        None => true,
    }
}

/// Whether the file at `path` is old enough to be a takeover candidate.
fn older_than(path: &Path, stale_after: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map(|modified| modified.elapsed().unwrap_or_default() > stale_after)
        .unwrap_or(false)
}

/// The DECISION half of a takeover: old enough, and its owner is provably gone.
///
/// Do not unlink on this answer alone — see [`reclaim_if_owner_is_gone`].
pub fn lock_is_reclaimable(path: &Path, stale_after: Duration) -> bool {
    if !older_than(path, stale_after) {
        return false;
    }
    match std::fs::read_to_string(path) {
        Ok(contents) => body_names_dead_owner(&contents),
        // Unreadable: keep the age-only answer rather than risk a live writer.
        Err(_) => true,
    }
}

/// Take `path` over when its owner is provably gone, returning whether it was
/// removed (or was already absent).
///
/// This is the form every store must call: it re-reads the body after the
/// decision and only unlinks when the bytes are unchanged, so a lock another
/// process reclaimed and re-published in that window survives. Returns `false`
/// when the lock is live, was replaced underneath us, or could not be removed.
pub fn reclaim_if_owner_is_gone(path: &Path, stale_after: Duration) -> bool {
    reclaim_if_owner_is_gone_then(path, stale_after, || {})
}

/// [`reclaim_if_owner_is_gone`] with a hook that runs between the decision and
/// the re-read — the exact window another process exploits.
///
/// Production passes a no-op; the test seam passes a closure that rewrites the
/// body, which makes the "a peer reclaimed it first" branch assertable.
fn reclaim_if_owner_is_gone_then(
    path: &Path,
    stale_after: Duration,
    between_decision_and_reread: impl FnOnce(),
) -> bool {
    if !older_than(path, stale_after) {
        return false;
    }
    let first_body = match std::fs::read_to_string(path) {
        Ok(body) => body,
        // Present but unreadable: nothing can be attributed, so never unlink it.
        // (The age-only legacy answer is reserved for a body we can read.)
        Err(_) => return false,
    };
    if !body_names_dead_owner(&first_body) {
        return false;
    }
    between_decision_and_reread();
    match std::fs::read_to_string(path) {
        // Unchanged: still the lock we judged, so the unlink is safe.
        Ok(current) if current == first_body => {}
        // Rewritten underneath us: a peer reclaimed it and published its own.
        Ok(_) => return false,
        Err(_) => {
            // Vanished (a peer won the race): nothing left to remove.
            return std::fs::symlink_metadata(path).is_err();
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Test seam: the decision table without touching the filesystem.
///
/// `#[doc(hidden)] pub` rather than `#[cfg(test)]`: `pir-core` has no
/// `test-support` feature, and the one caller is the integration suite
/// (`tests/auth_storage_async.rs`), which links this crate as a dependency and
/// therefore never compiles it with `cfg(test)`. This is the documented
/// in-repo seam convention (cf. `#[doc(hidden)] pub mod session_ctx`); it is
/// not part of the supported embedder API and carries no semver promise. The
/// documented `config::settings` surface re-exports it only under `cfg(test)`.
#[doc(hidden)]
pub fn lock_is_reclaimable_for_test(
    owner_is_self: bool,
    owner_alive: Option<bool>,
    old_enough: bool,
) -> bool {
    if !old_enough {
        return false;
    }
    match (owner_is_self, owner_alive) {
        (true, _) => false,
        (false, Some(alive)) => !alive,
        (false, None) => true,
    }
}

/// Test seam: run the takeover with a hook that fires between the decision and
/// the re-read, and report whether the lock was removed.
///
/// Same rationale as [`lock_is_reclaimable_for_test`]: `#[doc(hidden)] pub`
/// because the caller is a cross-crate integration test, never `cfg(test)`.
#[doc(hidden)]
pub fn reclaim_if_owner_is_gone_with_hook_for_test(
    path: &Path,
    stale_after: Duration,
    between_decision_and_reread: impl FnOnce(),
) -> bool {
    reclaim_if_owner_is_gone_then(path, stale_after, between_decision_and_reread)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-advisory-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    /// The on-disk protocol is the legacy one: a sibling `<file>.lock` whose
    /// body is `"{pid}-{seq}"`; the guard removes exactly that file.
    #[test]
    fn acquire_creates_the_sibling_lock_with_an_owner_token() {
        let dir = temp_dir("acquire");
        let target = dir.join("settings.json");
        let guard = acquire(&target, Duration::from_secs(10)).expect("acquire");
        let lock_path = dir.join("settings.json.lock");
        let body = fs::read_to_string(&lock_path).expect("lock body");
        assert_eq!(lock_owner_pid(&body), Some(std::process::id()), "{body}");
        drop(guard);
        assert!(!lock_path.exists(), "the guard removes its own lock");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A live owner (this process) is never taken over: the second acquire
    /// exhausts the retry window and fails without touching the lock.
    #[test]
    fn a_live_lock_is_not_taken_over() {
        let dir = temp_dir("live");
        let target = dir.join("settings.json");
        let guard = acquire(&target, Duration::from_secs(10)).expect("acquire");
        let second = acquire(&target, Duration::from_secs(10));
        assert!(second.is_err(), "a live lock must not be reclaimed");
        drop(guard);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stale lock whose recorded owner is dead is reclaimed, and the fresh
    /// token is published.
    #[test]
    fn a_stale_lock_with_a_dead_owner_is_reclaimed() {
        let dir = temp_dir("reclaim");
        let target = dir.join("settings.json");
        let lock_path = dir.join("settings.json.lock");
        // A pid past the platform range is provably not alive.
        fs::write(&lock_path, "4000000-0").expect("seed stale lock");
        std::thread::sleep(Duration::from_millis(30));
        let guard = acquire(&target, Duration::from_millis(1)).expect("reclaim");
        let body = fs::read_to_string(&lock_path).expect("lock body");
        assert_eq!(lock_owner_pid(&body), Some(std::process::id()), "{body}");
        assert_ne!(body, "4000000-0");
        drop(guard);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_token_parser_reads_pid_and_suffix() {
        assert_eq!(lock_owner_pid("123-4"), Some(123));
        assert_eq!(lock_owner_pid(" 123-4 \n"), Some(123));
        for body in ["", "123", "abc-1", "123-", "-1", "12x-3"] {
            assert_eq!(lock_owner_pid(body), None, "{body:?}");
        }
    }

    /// The shared atomic writer replaces the file in place and leaves no temp
    /// file behind.
    #[test]
    fn the_atomic_write_replaces_the_file_without_leftovers() {
        let dir = temp_dir("atomic");
        let path = dir.join("store.json");
        fs::write(&path, "old").expect("seed");
        write_text_atomic(&path, "new\n").expect("atomic write");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
