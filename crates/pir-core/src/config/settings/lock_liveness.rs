//! One liveness rule for the agent-dir lock files.
//!
//! The auth store, the trust store and the settings/models store each publish a
//! sibling `*.lock` whose body is an owner token, and each reclaims it after a
//! fixed age (30 s, 10 s, 10 s). The predicates used to call that "its owner
//! process died", but only the age was ever consulted: a process that held a
//! lock while doing something slow (a large file, a slow disk, a debugger pause)
//! had its lock deleted out from under it after the window, and two writers then
//! interleaved.
//!
//! Every one of those tokens already starts with the owner's pid
//! (`"{pid}-{seq}"` / `"{pid}-{nanos}"`), so the probe is one parse plus the
//! shared [`crate::process_probe`] liveness check. Age stays in the picture as
//! the fallback for a body this cannot parse — a lock written by an older build
//! carries no readable pid, and refusing to reclaim those would strand them for
//! the rest of the installation's life.
//!
//! Deliberately no `start_token` comparison here: unlike the session writer lock
//! (where a reused pid must never be treated as the original owner), these locks
//! live for milliseconds and are recreated by the next writer, so a reused pid is
//! only ever a transient false "live" — the age fallback still retires it, and a
//! false "stale" would be the harmful direction.
//!
//! ## Taking a lock over is one atomic step
//!
//! [`lock_is_reclaimable`] is the decision; it is NOT what a caller should use
//! before unlinking. Between "the owner is gone" and the `remove_file`, another
//! process can reclaim the same lock and publish a fresh one — deleting that
//! fresh lock leaves both writers believing they hold it. [`reclaim_if_owner_is_gone`]
//! closes that window by re-reading the body and requiring it to be unchanged
//! before unlinking, the same read/decide/reread/remove shape as
//! `pir-session`'s `reclaim_provably_dead_session_lock` (only the body FORMAT
//! differs, which is why the parser is the one part that is not shared).

use std::path::Path;
use std::time::Duration;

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
#[doc(hidden)]
pub fn reclaim_if_owner_is_gone_with_hook_for_test(
    path: &Path,
    stale_after: Duration,
    between_decision_and_reread: impl FnOnce(),
) -> bool {
    reclaim_if_owner_is_gone_then(path, stale_after, between_decision_and_reread)
}
