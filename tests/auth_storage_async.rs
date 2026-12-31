//! L9: the `/logout` and API-key dialog writes must not block the TUI on the
//! auth file lock (the bounded acquire retries for up to 30 s).
//!
//! The TUI now runs those writes off the render thread through the async lock
//! path (`FileAuthStorage::{store_async,delete_async}`). This test holds the
//! lock file and proves the async path yields (a timeout fires promptly while
//! the retry delay sleeps on the runtime), then releases the lock and checks
//! the on-disk result — the same semantics as the sync methods.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pir::ai::auth::{FileAuthStorage, StoredCredential};
use pir::ai::types::ApiKeyCredential;

fn temp_storage() -> (PathBuf, FileAuthStorage) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("pir-auth-async-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("auth.json");
    (dir, FileAuthStorage::new(path))
}

fn api_key(value: &str) -> StoredCredential {
    StoredCredential::ApiKey(ApiKeyCredential::new(Some(value.to_string())))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_async_waits_on_the_lock_without_blocking_and_completes_after_release() {
    let (dir, storage) = temp_storage();
    let lock_path = PathBuf::from(format!("{}.lock", storage.path().display()));

    storage
        .store_async("provider", api_key("first"))
        .await
        .expect("initial store");
    assert!(storage.read_stored("provider").expect("read").is_some());

    // Hold the cross-process lock as another writer would.
    std::fs::write(&lock_path, b"held").expect("lock file");

    // The async acquire sleeps between retries: a bounded wait must elapse
    // promptly instead of the call blocking the runtime for the 30 s acquire
    // window. (The sync `delete` would block this worker thread outright.)
    let started = std::time::Instant::now();
    let timed_out =
        tokio::time::timeout(Duration::from_millis(250), storage.delete_async("provider")).await;
    assert!(
        timed_out.is_err(),
        "delete_async must still be waiting while the lock is held"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the bounded wait returned promptly"
    );

    // Release the lock: the same call now succeeds and removes the entry.
    std::fs::remove_file(&lock_path).expect("release lock");
    storage
        .delete_async("provider")
        .await
        .expect("delete after release");
    assert!(
        storage.read_stored("provider").expect("read").is_none(),
        "the credential is removed"
    );

    // Store has the same async shape (the API-key dialog path).
    storage
        .store_async("provider-2", api_key("second"))
        .await
        .expect("store_async");
    assert!(matches!(
        storage.read_stored("provider-2").expect("read"),
        Some(StoredCredential::ApiKey(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A lock whose owner is still running must NOT be reclaimed, however old it is.
///
/// All three agent-dir locks (auth, trust, settings/models) reclaimed on age
/// alone while their doc comments said "its owner process died". A process that
/// held a lock while doing something slow — a large auth file, a slow disk, a
/// paused debugger — had its lock deleted after the window and two writers then
/// interleaved. The token in the body already starts with the owner's pid, so
/// the predicate now requires that pid to be gone as well.
#[test]
fn a_live_owners_lock_is_not_reclaimed_even_when_old() {
    use pir::config::advisory_lock::lock_is_reclaimable_for_test;

    // Old + owner alive → keep the lock.
    assert!(!lock_is_reclaimable_for_test(false, Some(true), true));
    // Old + owner gone → reclaim.
    assert!(lock_is_reclaimable_for_test(false, Some(false), true));
    // Old + no readable pid (legacy body) → age-only answer.
    assert!(lock_is_reclaimable_for_test(false, None, true));
    // Our own pid is never reclaimed: a second thread in this process may hold
    // it legitimately.
    assert!(!lock_is_reclaimable_for_test(true, Some(false), true));
    assert!(!lock_is_reclaimable_for_test(true, Some(true), true));
    // Young locks are never reclaimed, whatever the owner state.
    assert!(!lock_is_reclaimable_for_test(false, Some(false), false));
    assert!(!lock_is_reclaimable_for_test(false, None, false));
}

/// The predicate reads the pid out of the on-disk token.
#[test]
fn a_lock_body_naming_a_dead_pid_is_reclaimable_and_a_live_one_is_not() {
    use pir::config::settings::lock_is_reclaimable;

    let dir = std::env::temp_dir().join(format!(
        "pir-lock-liveness-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let lock = dir.join("thing.json.lock");
    let window = Duration::from_millis(0);

    // The current process is alive, so its own lock must survive.
    std::fs::write(&lock, format!("{}-1", std::process::id())).expect("write lock");
    assert!(
        !lock_is_reclaimable(&lock, window),
        "a lock naming this live process must never be reclaimed"
    );

    // A pid no process can hold (u32::MAX is not a valid running pid on any
    // supported platform) must be reclaimed.
    std::fs::write(&lock, format!("{}-1", u32::MAX)).expect("write lock");
    assert!(
        lock_is_reclaimable(&lock, window),
        "a lock naming an impossible pid must be reclaimed"
    );

    // An unparseable body keeps the age-only answer, which a zero window makes
    // "old enough": the legacy-format escape hatch.
    std::fs::write(&lock, "not-a-pid-token").expect("write lock");
    assert!(
        lock_is_reclaimable(&lock, window),
        "an unparseable legacy body falls back to age"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A takeover must not delete a lock that was re-published underneath it.
///
/// The three agent-dir stores used to `decide stale` and then `remove_file`
/// with nothing in between. Another process reclaiming the same lock in that
/// window would have its fresh lock deleted, leaving both writers believing
/// they held it. The reclaim now re-reads the body and requires it to be
/// unchanged before unlinking; the hook fires exactly in the exploitable
/// window.
#[test]
fn a_takeover_does_not_delete_a_lock_republished_underneath_it() {
    use pir::config::advisory_lock::reclaim_if_owner_is_gone_with_hook_for_test;

    let dir = std::env::temp_dir().join(format!(
        "pir-lock-reclaim-race-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let lock = dir.join("thing.json.lock");
    // Zero window so the age check passes immediately; the decision is then
    // entirely about the recorded owner.
    let window = Duration::from_millis(0);

    // A dead owner: this lock IS reclaimable.
    std::fs::write(&lock, format!("{}-1", u32::MAX)).expect("write lock");

    // Between the decision and the re-read, a peer reclaims it and publishes
    // its own (this process, alive).
    let replaced = std::cell::Cell::new(false);
    let reclaimed = reclaim_if_owner_is_gone_with_hook_for_test(&lock, window, || {
        std::fs::write(&lock, format!("{}-2", std::process::id())).expect("replace lock");
        replaced.set(true);
    });

    assert!(replaced.get(), "the hook must have run");
    assert!(
        !reclaimed,
        "the takeover must abort when the body changed underneath it"
    );
    assert!(lock.exists(), "the peer's fresh lock must survive");

    // With no interference the same lock IS reclaimed, proving the guard is
    // what stopped it above and not an unrelated early return.
    std::fs::write(&lock, format!("{}-3", u32::MAX)).expect("write lock");
    assert!(
        reclaim_if_owner_is_gone_with_hook_for_test(&lock, window, || {}),
        "an unchanged dead-owner lock must be reclaimed"
    );
    assert!(!lock.exists(), "the stale lock is gone");

    let _ = std::fs::remove_dir_all(&dir);
}
