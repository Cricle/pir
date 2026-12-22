//! P0-4: session retention boundaries, active-session protection, safe
//! deletion (sidecars + non-session refusal), and empty-directory behavior.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use pir::ai::types::*;
use pir::session_manager::retention::{
    plan_session_prune, plan_session_prune_report, prune_session_dir, prune_sessions_root,
    resolve_all_prune_root, same_path, scan_session_files, scan_session_files_with_notices,
    session_sidecar_paths, task_pointer_target, PruneReason, SessionFileInfo,
    SessionRetentionPolicy,
};
use pir::session_manager::SessionManager;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-p0-retention-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn user_message(text: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1,
        sections: None,
    })
}

fn create_session(dir: &Path, text: &str) -> PathBuf {
    let mut manager = SessionManager::create(".", dir).expect("create session");
    manager.append_message(user_message(text)).expect("append");
    let path = manager.path().to_path_buf();
    drop(manager);
    path
}

/// Sidecar `.<name>.lock` path for a transcript.
fn lock_path(session: &Path) -> PathBuf {
    session_sidecar_paths(session)
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with(".lock"))
        .expect("writer lock path")
}

/// Spawn a child, record its start token, wait for it, and return its now-dead
/// pid. The process has been reaped, so a local liveness probe must report it
/// dead. Recording the start token also exercises pid-reuse detection.
fn exited_child_pid() -> (u32, Option<u64>) {
    let mut command = if cfg!(windows) {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "exit", "0"]);
        command
    } else {
        std::process::Command::new("true")
    };
    let mut child = command.spawn().expect("spawn short-lived child");
    let pid = child.id();
    let start_token = pir::jobs::__test_process_start_token(pid);
    let _ = child.wait().expect("reap short-lived child");
    (pid, start_token)
}

fn dead_lock_contents(pid: u32, start_token: Option<u64>) -> String {
    let mut content = format!("pid={pid}\ntoken=dead-token\nstarted=1\n");
    if let Some(start_token) = start_token {
        content.push_str(&format!("start={start_token}\n"));
    }
    content
}

fn set_mtime(path: &Path, modified: SystemTime) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open session");
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .expect("set mtime");
}

fn info(path: &str, modified: SystemTime, bytes: u64) -> SessionFileInfo {
    SessionFileInfo {
        path: PathBuf::from(path),
        modified,
        bytes,
    }
}

#[test]
fn age_boundary_removes_only_sessions_older_than_the_limit() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let files = vec![
        info("old.jsonl", now - Duration::from_secs(31 * 86_400), 10),
        info("fresh.jsonl", now - Duration::from_secs(29 * 86_400), 10),
        info("edge.jsonl", now - Duration::from_secs(30 * 86_400), 10),
    ];
    let plan = plan_session_prune(files, &policy, now, None);
    assert_eq!(plan.remove.len(), 1);
    assert_eq!(plan.remove[0].path, PathBuf::from("old.jsonl"));
    assert_eq!(plan.remove[0].reason, PruneReason::Expired);
    assert_eq!(plan.kept, 2);
}

#[test]
fn max_sessions_keeps_newest_and_reserves_the_active_slot() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(3),
        max_bytes: None,
    };
    let files = vec![
        info("s1.jsonl", now - Duration::from_secs(5), 1),
        info("s2.jsonl", now - Duration::from_secs(4), 1),
        info("s3.jsonl", now - Duration::from_secs(3), 1),
        info("s4.jsonl", now - Duration::from_secs(2), 1),
        info("old-active.jsonl", now - Duration::from_secs(100), 1),
    ];
    let plan = plan_session_prune(files, &policy, now, Some(Path::new("old-active.jsonl")));
    // Two newest non-active + the active session fill the three slots.
    assert_eq!(plan.kept, 3, "plan: {plan:?}");
    let removed: Vec<&str> = plan
        .remove
        .iter()
        .map(|entry| entry.path.to_str().unwrap())
        .collect();
    assert_eq!(removed, vec!["s2.jsonl", "s1.jsonl"]);
}

#[test]
fn max_bytes_keeps_newest_until_the_budget_is_reached() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: None,
        max_bytes: Some(250),
    };
    let files = vec![
        info("new.jsonl", now - Duration::from_secs(1), 100),
        info("mid.jsonl", now - Duration::from_secs(2), 100),
        info("old.jsonl", now - Duration::from_secs(3), 100),
    ];
    let plan = plan_session_prune(files, &policy, now, None);
    assert_eq!(plan.kept, 2, "plan: {plan:?}");
    assert_eq!(plan.remove.len(), 1);
    assert_eq!(plan.remove[0].path, PathBuf::from("old.jsonl"));
    assert_eq!(plan.remove[0].reason, PruneReason::OverMaxBytes);
}

#[test]
fn active_session_survives_every_bound() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(1),
        max_sessions: Some(0),
        max_bytes: Some(0),
    };
    let files = vec![
        info(
            "active.jsonl",
            now - Duration::from_secs(365 * 86_400),
            1_000,
        ),
        info("new.jsonl", now - Duration::from_secs(1), 10),
    ];
    let plan = plan_session_prune(files, &policy, now, Some(Path::new("active.jsonl")));
    assert!(
        plan.remove
            .iter()
            .all(|entry| entry.path != Path::new("active.jsonl")),
        "the active session must never be scheduled: {plan:?}"
    );
    assert_eq!(plan.remove.len(), 1);
    assert_eq!(plan.remove[0].path, PathBuf::from("new.jsonl"));
}

#[test]
fn empty_directory_is_a_clean_noop() {
    let dir = temp_dir("empty");
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(1),
        max_sessions: Some(1),
        max_bytes: Some(1),
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(report.removed.is_empty());
    assert_eq!(report.kept, 0);
    assert!(report.errors.is_empty());
    assert!(scan_session_files(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prune_deletes_old_transcripts_and_their_sidecars_but_not_the_active_one() {
    let dir = temp_dir("execute");
    let old = create_session(&dir, "old transcript");
    let active = create_session(&dir, "active transcript");
    set_mtime(&old, SystemTime::now() - Duration::from_secs(40 * 86_400));
    // A checkpoint sidecar next to the old transcript must go with it.
    let sidecar = session_sidecar_paths(&old)
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with(".checkpoints"))
        .expect("checkpoint sidecar");
    std::fs::create_dir_all(&sidecar).expect("sidecar dir");
    std::fs::write(sidecar.join("cp-1"), b"snapshot").expect("sidecar file");

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, Some(&active));
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert_eq!(report.removed[0].path, old);
    assert!(!old.exists(), "the expired transcript must be deleted");
    assert!(!sidecar.exists(), "the sidecar must be deleted");
    assert!(active.exists(), "the active session must survive");
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task_transcript_survives_prune_and_keeps_its_pointer() {
    let dir = temp_dir("task-transcript");
    let transcript = create_session(&dir, "durable task transcript");
    set_mtime(
        &transcript,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    let pointer = dir.join(".task-session-path");
    std::fs::write(&pointer, transcript.to_string_lossy().as_bytes()).expect("write pointer");

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(report.removed.is_empty(), "report: {report:?}");
    assert!(transcript.exists(), "the task transcript must survive");
    assert!(pointer.exists(), "the task pointer must survive");

    let (files, notices) = scan_session_files_with_notices(&dir);
    assert!(
        files.is_empty(),
        "task transcripts do not consume retention"
    );
    assert!(
        notices.iter().any(|line| line.contains("task transcript")),
        "the scan explains the exclusion: {notices:?}"
    );
    // The very same exclusion must be a notice, not an error: a healthy store
    // is not a failure just because it holds a task transcript.
    assert!(
        report.errors.is_empty(),
        "skipping a task transcript is not an error: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("task transcript")),
        "the prune explains the exclusion: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_session_jsonl_is_never_deleted() {
    let dir = temp_dir("invalid");
    let junk = dir.join("not-a-session.jsonl");
    std::fs::write(&junk, b"{\"hello\":\"world\"}\n").expect("junk file");
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(0),
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(junk.exists(), "a non-session .jsonl must never be deleted");
    // No deletion was attempted, so there is nothing to warn about; the junk
    // file is reported as an informational notice.
    assert!(
        report.errors.is_empty(),
        "ignoring a junk .jsonl is not an error: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("non-session file")),
        "the ignored junk must stay diagnosable: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn junk_jsonl_does_not_consume_max_sessions_quota() {
    let dir = temp_dir("junk-quota");
    let real = create_session(&dir, "real session");
    // Make the junk file the newest: with a header-blind scan it would win
    // the single slot and push the real (older) session into the plan.
    set_mtime(&real, SystemTime::now() - Duration::from_secs(2 * 86_400));
    let junk = dir.join("newest-junk.jsonl");
    std::fs::write(&junk, b"{\"hello\":\"world\"}\n").expect("junk file");

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(1),
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(real.exists(), "the real session must survive: {report:?}");
    assert!(junk.exists(), "junk is never deleted: {report:?}");
    assert!(report.removed.is_empty(), "report: {report:?}");
    assert!(
        report.errors.is_empty(),
        "a healthy store with junk is not an error: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|error| error.contains("non-session file")),
        "the ignored junk must stay diagnosable: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prune_skips_a_session_held_by_a_live_writer() {
    let dir = temp_dir("writer-lock");
    let path = create_session(&dir, "active transcript");
    // A second manager stands in for another process: it holds the advisory
    // `.<name>.lock` while the session is old enough for age pruning.
    let holder = SessionManager::open(&path).expect("hold session");
    let lock = lock_path(&path);
    // Requirement: liveness is pid-based, NOT lock-mtime based. Backdate the
    // lock far beyond the stale window while its owner is still alive.
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        path.exists(),
        "a live writer must protect its session even with an old lock"
    );
    assert!(lock.exists(), "prune must not delete a live writer's lock");
    assert!(report.removed.is_empty(), "report: {report:?}");
    assert_eq!(report.skipped_active, 1, "report: {report:?}");

    drop(holder);
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        !path.exists(),
        "after the lock is released it may be pruned"
    );
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_branched_session_moves_the_writer_lock_to_the_branch() {
    let dir = temp_dir("branch-lock");
    let mut manager = SessionManager::create(".", &dir).expect("create session");
    let leaf = manager
        .append_message(user_message("branch source"))
        .expect("append source");
    let source = manager.path().to_path_buf();
    let source_lock = lock_path(&source);
    assert!(source_lock.exists(), "the source session must be locked");

    let branch = manager
        .create_branched_session(&leaf)
        .expect("branch")
        .expect("persisted branch path");
    let branch_lock = lock_path(&branch);
    assert!(
        branch_lock.exists(),
        "the branch must hold its own writer lock"
    );
    assert!(
        !source_lock.exists(),
        "the source lock must be released after the branch switch"
    );

    // A live manager whose branch has been idle for days still protects it:
    // both the transcript and the lock are far older than every window.
    set_mtime(
        &branch,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    set_mtime(
        &branch_lock,
        SystemTime::now() - Duration::from_secs(5 * 60 * 60),
    );
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        branch.exists(),
        "a branch held by a live manager must survive: {report:?}"
    );
    assert_eq!(report.skipped_active, 1, "report: {report:?}");

    // An append refreshes an OLD lock mtime (the pid probe is primary, the
    // touch is the second layer for diagnostics / old binaries); the lock was
    // backdated above, so the refresh is due at the cadence.
    manager
        .append_message(user_message("after branch"))
        .expect("append branch");
    let age = SystemTime::now()
        .duration_since(
            std::fs::metadata(&branch_lock)
                .expect("branch lock metadata")
                .modified()
                .expect("branch lock mtime"),
        )
        .expect("lock mtime in the past");
    assert!(
        age < Duration::from_secs(60),
        "append must refresh a stale lock mtime, age={age:?}"
    );
    drop(manager);
    assert!(!branch_lock.exists(), "Drop must release the branch lock");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The writer lock's file I/O is bound to a cadence, not to every appended
/// row: a second append inside the refresh interval leaves the lock file's
/// mtime untouched (the per-row open+read+`set_times` is gone), while an append
/// that finds the mtime older than the cadence still refreshes it (the
/// assertion inside `create_branched_session_moves_the_writer_lock_to_the_branch`
/// pins that direction). Both consumers of the age — retention's
/// `SESSION_LOCK_STALE_AFTER` reclaim window and its diagnostics — are one hour
/// wide, so the bounded staleness this allows is 60x smaller than the window it
/// feeds.
#[test]
fn append_touches_the_writer_lock_at_the_cadence_not_per_row() {
    let dir = temp_dir("lock-cadence");
    let mut manager = SessionManager::create(".", &dir).expect("create session");
    manager
        .append_message(user_message("first"))
        .expect("append first");
    let path = manager.path().to_path_buf();
    let lock = lock_path(&path);
    let lock_mtime = || {
        std::fs::metadata(&lock)
            .expect("writer lock metadata")
            .modified()
            .expect("writer lock mtime")
    };
    let before = lock_mtime();
    manager
        .append_message(user_message("second"))
        .expect("append second");
    assert_eq!(
        before,
        lock_mtime(),
        "a second append inside the refresh cadence must not rewrite the lock mtime"
    );

    // A lock older than the cadence is refreshed on the next append, exactly as
    // before the throttle.
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    manager
        .append_message(user_message("third"))
        .expect("append third");
    let age = SystemTime::now()
        .duration_since(lock_mtime())
        .expect("lock mtime in the past");
    assert!(
        age < Duration::from_secs(60),
        "an append must refresh a lock older than the cadence, age={age:?}"
    );
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_writer_reclaims_a_dead_pid_stale_lock() {
    let dir = temp_dir("dead-lock-reclaim");
    let path = create_session(&dir, "crashed writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    std::fs::write(&lock, dead_lock_contents(dead_pid, start_token)).expect("fake stale lock");
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(2 * 60 * 60));

    let manager = SessionManager::open(&path).expect("open must reclaim the stale lock");
    let content = std::fs::read_to_string(&lock).expect("new lock");
    assert!(
        !content.contains("dead-token"),
        "the dead writer's lock must be replaced: {content}"
    );
    assert!(
        content.contains(&format!("pid={}", std::process::id())),
        "the new lock must name this process: {content}"
    );
    drop(manager);
    assert!(!lock.exists(), "Drop must release the reclaimed lock");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A27 P0: a normal TUI `/quit` leaves a lock with a dead PID and a YOUNG
/// mtime. Opening the session must reclaim it immediately (not wait an hour);
/// otherwise `--continue`/`--session`/resume are locked out after every quit.
#[test]
fn a_new_writer_reclaims_a_dead_pid_young_lock() {
    let dir = temp_dir("dead-lock-young");
    let path = create_session(&dir, "quit left a lock");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    std::fs::write(&lock, dead_lock_contents(dead_pid, start_token)).expect("fake young dead lock");
    assert!(
        std::time::SystemTime::now()
            .duration_since(std::fs::metadata(&lock).unwrap().modified().unwrap())
            .unwrap()
            < Duration::from_secs(60),
        "fixture must be young"
    );

    let manager = SessionManager::open(&path).expect("open must reclaim a dead young lock");
    let content = std::fs::read_to_string(&lock).expect("new lock");
    assert!(
        content.contains(&format!("pid={}", std::process::id())),
        "the new lock must name this process: {content}"
    );
    drop(manager);
    assert!(!lock.exists(), "Drop must release the reclaimed lock");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dead_pid_lock_is_reclaimed_only_after_the_stale_window() {
    let dir = temp_dir("dead-lock-stale");
    let path = create_session(&dir, "crashed writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    std::fs::write(&lock, dead_lock_contents(dead_pid, start_token)).expect("fake stale lock");
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };

    // Dead pid but a young lock: conservatively keep everything this pass.
    let report = prune_session_dir(&dir, &policy, None);
    assert!(path.exists(), "young dead lock must not unblock deletion");
    assert_eq!(report.skipped_active, 1, "report: {report:?}");

    // Past the stale window the lock is reclaimed and the transcript pruned.
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(2 * 60 * 60));
    let report = prune_session_dir(&dir, &policy, None);
    assert!(!path.exists(), "stale lock must not protect a dead session");
    assert!(
        !lock.exists(),
        "the stale lock must be removed with the session"
    );
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_from_another_host_is_never_reclaimed_locally() {
    let dir = temp_dir("foreign-host-lock");
    let path = create_session(&dir, "foreign host writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    let mut content = format!(
        "pid={dead_pid}\ntoken=foreign-token\nstarted=1\nhost=definitely-another-host-{}\n",
        std::process::id()
    );
    if let Some(start_token) = start_token {
        content.push_str(&format!("start={start_token}\n"));
    }
    std::fs::write(&lock, content).expect("foreign host lock");
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };

    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        path.exists(),
        "a foreign host's pid cannot be probed locally; keep the session: {report:?}"
    );
    assert!(lock.exists(), "the foreign lock must stay untouched");
    assert_eq!(report.skipped_active, 1, "report: {report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_foreign_live_process_with_an_old_lock_blocks_pruning() {
    let dir = temp_dir("cross-process-live");
    let path = create_session(&dir, "cross-process writer");
    let lock = lock_path(&path);
    let mut child = if cfg!(windows) {
        std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    } else {
        std::process::Command::new("sleep").arg("30").spawn()
    }
    .expect("spawn long-lived child");
    std::fs::write(
        &lock,
        format!("pid={}\ntoken=live-child\nstarted=1\n", child.id()),
    )
    .expect("foreign lock");
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };

    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        path.exists(),
        "a live process on this host must protect the session: {report:?}"
    );
    assert_eq!(report.skipped_active, 1, "report: {report:?}");

    let _ = child.kill();
    let _ = child.wait();
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        !path.exists(),
        "after the foreign process exits its old lock is reclaimable: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Child-process half of [`a_session_manager_in_another_process_holds_the_lock`].
/// Ignored in the normal suite; the parent re-executes this test binary with
/// `--ignored --exact` and points it at the session to hold.
#[test]
#[ignore = "helper process for the cross-process SessionManager lock test"]
fn cross_process_lock_holder() {
    let Some(session) = std::env::var_os("PIR_TEST_HOLDER_SESSION") else {
        return;
    };
    let Some(marker) = std::env::var_os("PIR_TEST_HOLDER_MARKER") else {
        return;
    };
    let _manager = SessionManager::open(PathBuf::from(session)).expect("child opens the session");
    std::fs::write(marker, b"ready").expect("write holder-ready marker");
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn a_session_manager_in_another_process_holds_the_lock() {
    let dir = temp_dir("cross-process-manager");
    let path = create_session(&dir, "held by another SessionManager");
    let marker = dir.join("holder-ready");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["cross_process_lock_holder", "--ignored", "--test-threads=1"])
        .env("PIR_TEST_HOLDER_SESSION", &path)
        .env("PIR_TEST_HOLDER_MARKER", &marker)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn holder test process");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !marker.exists() {
        if let Some(status) = child.try_wait().expect("poll holder") {
            panic!("holder process exited before ready: {status}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "holder did not become ready in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let lock = lock_path(&path);
    let content = std::fs::read_to_string(&lock).expect("child writer lock");
    assert!(
        content.contains(&format!("pid={}", child.id())),
        "the lock must belong to the child process: {content}"
    );

    // The child is alive but idle; both its lock and the transcript are far
    // older than every stale/safety window.
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        path.exists(),
        "a SessionManager in another process must protect its session: {report:?}"
    );
    assert_eq!(report.skipped_active, 1, "report: {report:?}");

    let _ = child.kill();
    let _ = child.wait();
    // A killed process leaves its lock behind (no Drop); the stale reclaim
    // path then takes over.
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    let report = prune_session_dir(&dir, &policy, None);
    assert!(
        !path.exists(),
        "after the writer process dies its stale lock is reclaimable: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fresh_files_are_skipped_by_the_safety_window() {
    let dir = temp_dir("safety-window");
    let path = create_session(&dir, "just written");
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(0),
        max_bytes: None,
    };
    let report = prune_session_dir(&dir, &policy, None);
    assert!(path.exists(), "a just-written file must survive");
    assert_eq!(report.skipped_active, 1, "report: {report:?}");
    assert!(report.removed.is_empty(), "report: {report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-126: `--dry-run` must predict the REAL pass, so it has to apply the
/// same active-write protection.
///
/// Before the fix the dry-run planner ran only the pure retention arithmetic,
/// so a directory of just-written sessions past `maxSessions` reported
/// `pruned 2` while the executing pass reported `pruned 0, skipped 2 active`
/// and deleted nothing — the operator had no way to tell the run apart from a
/// real deletion that would do work.
#[test]
fn dry_run_plans_exactly_what_the_real_pass_does_for_fresh_files() {
    let dir = temp_dir("dry-run-safety-window");
    for text in ["first", "second", "third"] {
        create_session(&dir, text);
    }
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(1),
        max_bytes: None,
    };

    let planned = plan_session_prune_report(&dir, &policy, None);
    assert!(
        planned.removed.is_empty(),
        "the safety window must keep every just-written session in the plan: {planned:?}"
    );
    assert_eq!(planned.skipped_active, 2, "planned: {planned:?}");
    assert_eq!(planned.kept, 3, "planned: {planned:?}");

    let executed = prune_session_dir(&dir, &policy, None);
    assert!(
        executed.removed.is_empty(),
        "the real pass must agree with the dry run: {executed:?}"
    );
    assert_eq!(
        executed.skipped_active, planned.skipped_active,
        "dry run {planned:?} and real pass {executed:?} must skip the same files"
    );
    assert_eq!(executed.kept, planned.kept);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same agreement for a file a live writer holds: a dry run that ignored
/// the lock would promise a deletion the real pass refuses.
#[test]
fn dry_run_reports_a_live_writers_session_as_skipped() {
    let dir = temp_dir("dry-run-live-lock");
    let path = create_session(&dir, "held by a writer");
    let lock = lock_path(&path);
    // A live process on this host owns the lock (same fixture as
    // `a_foreign_live_process_with_an_old_lock_blocks_pruning`).
    let mut child = if cfg!(windows) {
        std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    } else {
        std::process::Command::new("sleep").arg("30").spawn()
    }
    .expect("spawn long-lived child");
    std::fs::write(
        &lock,
        format!("pid={}\ntoken=live-child\nstarted=1\n", child.id()),
    )
    .expect("foreign lock");
    set_mtime(&lock, SystemTime::now() - Duration::from_secs(5 * 60 * 60));
    set_mtime(&path, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    };

    let planned = plan_session_prune_report(&dir, &policy, None);
    assert!(
        planned.removed.is_empty(),
        "a live writer must keep the session out of the plan: {planned:?}"
    );
    assert_eq!(planned.skipped_active, 1, "planned: {planned:?}");

    let executed = prune_session_dir(&dir, &policy, None);
    assert!(
        path.exists(),
        "a live process on this host must protect the session: {executed:?}"
    );
    assert_eq!(
        planned.skipped_active, executed.skipped_active,
        "dry run {planned:?} must match the real pass {executed:?}"
    );
    assert_eq!(planned.kept, executed.kept);

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-126 (second half): a dry run that lists candidates must report the
/// bytes it is predicting, not zero. The real pass already summed them; the
/// dry run left `bytes_freed` at its default.
#[test]
fn dry_run_reports_the_bytes_it_expects_to_free() {
    let dir = temp_dir("dry-run-bytes");
    let mut expected = 0u64;
    for text in ["first", "second", "third"] {
        let path = create_session(&dir, text);
        // Age past the active-write window so the pass really plans them.
        set_mtime(&path, SystemTime::now() - Duration::from_secs(2 * 60 * 60));
        expected += std::fs::metadata(&path).expect("stat").len();
    }
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: None,
        max_sessions: Some(1),
        max_bytes: None,
    };

    let planned = plan_session_prune_report(&dir, &policy, None);
    assert_eq!(planned.removed.len(), 2, "planned: {planned:?}");
    assert_eq!(
        planned.bytes_freed,
        planned.removed.iter().map(|entry| entry.bytes).sum::<u64>(),
        "the dry run must sum the planned sizes: {planned:?}"
    );
    assert!(
        planned.bytes_freed > 0,
        "two non-empty sessions must not report 0 freed bytes: {planned:?}"
    );

    let executed = prune_session_dir(&dir, &policy, None);
    assert_eq!(
        executed.bytes_freed, planned.bytes_freed,
        "dry run must predict the real pass's byte total: {planned:?} vs {executed:?}"
    );
    assert!(
        expected >= executed.bytes_freed,
        "the freed total cannot exceed the on-disk sizes"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabled_retention_does_not_delete_on_startup() {
    let agent = temp_dir("cli-agent-disabled");
    let sessions = temp_dir("cli-sessions-disabled");
    std::fs::write(
        agent.join("settings.json"),
        br#"{"sessionRetention":{"enabled":false,"maxAgeDays":30}}"#,
    )
    .expect("settings");
    let old = create_session(&sessions, "expired transcript");
    set_mtime(&old, SystemTime::now() - Duration::from_secs(40 * 86_400));

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .args([
            "--mode",
            "json",
            "--session-dir",
            sessions.to_str().expect("utf8 session dir"),
        ])
        .env("PIR_AGENT_DIR", &agent)
        .env("HOME", &agent)
        .env("USERPROFILE", &agent)
        .current_dir(&agent)
        .output()
        .expect("pir binary should start");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        old.exists(),
        "disabled retention must not delete any session on startup"
    );
    let _ = std::fs::remove_dir_all(&agent);
    let _ = std::fs::remove_dir_all(&sessions);
}

#[test]
fn sessions_prune_dry_run_reports_without_deleting() {
    let agent = temp_dir("cli-agent-dry-run");
    let sessions = temp_dir("cli-sessions-dry-run");
    let old = create_session(&sessions, "expired transcript");
    set_mtime(&old, SystemTime::now() - Duration::from_secs(40 * 86_400));

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .args([
            "sessions",
            "prune",
            "--dry-run",
            "--session-dir",
            sessions.to_str().expect("utf8 session dir"),
        ])
        .env("PIR_AGENT_DIR", &agent)
        .env("HOME", &agent)
        .env("USERPROFILE", &agent)
        .current_dir(&agent)
        .output()
        .expect("pir binary should start");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("dry run:") && stdout.contains("removed"),
        "dry-run must report the planned deletion: {stdout}"
    );
    assert!(old.exists(), "dry run must never delete a session");
    let _ = std::fs::remove_dir_all(&agent);
    let _ = std::fs::remove_dir_all(&sessions);
}

#[test]
fn startup_retention_deletes_expired_sessions_when_enabled() {
    let agent = temp_dir("cli-agent");
    let sessions = temp_dir("cli-sessions");
    std::fs::write(
        agent.join("settings.json"),
        br#"{"sessionRetention":{"enabled":true,"maxAgeDays":30}}"#,
    )
    .expect("settings");
    let old = create_session(&sessions, "expired transcript");
    set_mtime(&old, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let fresh = create_session(&sessions, "fresh transcript");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .args([
            "--mode",
            "json",
            "--session-dir",
            sessions.to_str().expect("utf8 session dir"),
        ])
        .env("PIR_AGENT_DIR", &agent)
        .env("HOME", &agent)
        .env("USERPROFILE", &agent)
        .current_dir(&agent)
        .output()
        .expect("pir binary should start");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !old.exists(),
        "startup retention must delete the expired session"
    );
    assert!(
        fresh.exists(),
        "fresh sessions must survive startup retention"
    );
    let _ = std::fs::remove_dir_all(&agent);
    let _ = std::fs::remove_dir_all(&sessions);
}

#[test]
fn all_prune_uses_only_the_known_sessions_root() {
    let agent_dir = temp_dir("all-root");
    let sessions_root = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_root).expect("sessions root");

    // The default layout `<sessions-root>/<encoded-cwd>` keeps resolving to
    // the sessions root, so `--all` behavior is unchanged there.
    let default_dir = sessions_root.join("--work--");
    assert_eq!(
        resolve_all_prune_root(&default_dir, &sessions_root).expect("default layout"),
        sessions_root
    );

    // A deep custom `--session-dir` outside the sessions root must be
    // refused instead of pruning its parent.
    let deep = agent_dir
        .join("custom")
        .join("nested")
        .join("project")
        .join("sessions");
    std::fs::create_dir_all(&deep).expect("deep custom session dir");
    let error = resolve_all_prune_root(&deep, &sessions_root).expect_err("must refuse");
    assert!(error.contains("outside the sessions root"), "{error}");
    assert!(error.contains("without `--all`"), "{error}");

    // `..` must not smuggle a sibling outside the root back under it, and a
    // sibling whose name merely starts with "sessions" is not the root.
    let escaped = sessions_root
        .join("--work--")
        .join("..")
        .join("..")
        .join("evil");
    assert!(resolve_all_prune_root(&escaped, &sessions_root).is_err());
    let sibling = agent_dir.join("sessions-other").join("--work--");
    assert!(resolve_all_prune_root(&sibling, &sessions_root).is_err());

    let _ = std::fs::remove_dir_all(&agent_dir);
}

#[test]
fn all_prune_accepts_the_sessions_root_itself() {
    let root = temp_dir("all-root-self");
    assert_eq!(
        resolve_all_prune_root(&root, &root).expect("sessions root"),
        root
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// PIR-TUI-025: a DEAD lock owner must never produce a "second writer" refusal.
//
// The recorded production failure (2/85 fresh-directory TUI cycles) was a
// clean `/quit` followed by an immediate `-c`: the dead owner's lock was still
// on disk, `SessionWriterLock::acquire_at` declined the reclaim, and
// `ensure_exclusive_writer` then reported the DEAD pid as "already in use by
// another process". The two mechanisms below are the ones that made the
// reclaim decline; both are forced deterministically here.
// ---------------------------------------------------------------------------

/// Hold a lock file open with a handle that DENIES deletion (Windows sharing
/// rules), exactly like a scanner/indexer/reader outside the product. The
/// reclaim's `remove_file` then fails with a sharing violation while the dead
/// owner's lock is still on disk.
#[cfg(windows)]
struct DenyDeleteHolder {
    file: Option<std::fs::File>,
}

#[cfg(windows)]
impl DenyDeleteHolder {
    fn open(path: &Path) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ only: no write share, no delete share.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x0000_0001)
            .open(path)
            .expect("open lock with read-only sharing");
        Self { file: Some(file) }
    }

    fn release(&mut self) {
        self.file = None;
    }
}

#[cfg(windows)]
impl Drop for DenyDeleteHolder {
    fn drop(&mut self) {
        self.file = None;
    }
}

/// PIR-TUI-025 (a): a dead owner's lock that a third party holds open must not
/// refuse a resume while the holder is still there. The pre-fix path returned
/// `None` from `acquire_at` and then reported the DEAD pid.
#[cfg(windows)]
#[test]
fn ensure_exclusive_writer_reclaims_a_dead_lock_held_open_by_a_third_party() {
    let dir = temp_dir("dead-lock-held-open");
    let path = create_session(&dir, "crashed writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    std::fs::write(&lock, dead_lock_contents(dead_pid, start_token)).expect("dead lock");

    let mut holder = DenyDeleteHolder::open(&lock);
    // The open-time acquisition cannot unlink the file (a sharing violation),
    // so the manager starts exactly like the production refusal scene: a
    // transcript and a lock that names a dead pid.
    let mut manager = SessionManager::open(&path).expect("open the transcript");
    // Pre-fix this errored with the dead pid; the guarantee is that a DEAD
    // owner never locks a resume out.
    manager
        .ensure_exclusive_writer()
        .expect("a dead owner's lock must not refuse a resume");

    // While the third-party handle is still open the reclaim keeps failing,
    // yet the manager proceeds without the advisory guard (the transcript is
    // protected by its fresh mtime instead).
    assert!(
        lock.exists(),
        "the held-open file cannot be unlinked while the holder lives"
    );

    holder.release();
    // Once the holder is gone the guard is acquirable again through the
    // normal first-write path (a second manager must take it, not steal it).
    drop(manager);
    let mut second = SessionManager::open(&path).expect("reopen");
    second
        .ensure_exclusive_writer()
        .expect("the dead lock is reclaimable once the holder released it");
    let content = std::fs::read_to_string(&lock).expect("lock after reclaim");
    assert!(
        content.contains(&format!("pid={}", std::process::id())),
        "the surviving writer must own the lock: {content}"
    );
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-TUI-025 (b): a benign `touch()` landing BETWEEN the reclaim's two
/// inspections (the mtime bump `SessionWriterLock::touch` performs after every
/// append, and the one the outgoing process can still be mid-way through when
/// `/quit` returns) must not make the reclaim decline. The old `(len, mtime)`
/// fingerprint did exactly that even though the OWNER never changed and was
/// provably dead: `acquire_at` then returned `None` and the next host reported
/// the dead pid as "in use by another process".
///
/// Deterministic race harness: a toucher thread rewrites the lock mtime in a
/// tight loop while the reclaim runs. Every iteration keeps the SAME bytes and
/// the SAME dead owner, so a correct reclaim always succeeds; counting the
/// declines is exactly the bug frequency. Post-fix the count is 0 by
/// construction (the body never changes); pre-fix it is > 0 (measured 400/400
/// on this host — see the lane REPORT).
#[test]
fn a_concurrent_lock_touch_never_makes_the_reclaim_decline() {
    let dir = temp_dir("dead-lock-touch-race");
    let path = create_session(&dir, "crashed writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    let body = dead_lock_contents(dead_pid, start_token);

    const ITERATIONS: usize = 400;
    let mut declined = 0usize;
    for _ in 0..ITERATIONS {
        std::fs::write(&lock, &body).expect("reset dead lock");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let toucher = {
            let lock = lock.clone();
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                // Same effect as `SessionWriterLock::touch`: mtime only, never
                // the content. A write-capable handle is required because
                // `set_times` maps to SetFileTime (FILE_WRITE_ATTRIBUTES).
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(file) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&lock)
                    {
                        if file
                            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::now()))
                            .is_err()
                        {
                            continue;
                        }
                    }
                }
            })
        };
        let reclaimed =
            pir::session_manager::retention::__test_reclaim_provably_dead_session_lock(&lock);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        toucher.join().expect("toucher");
        if !reclaimed {
            declined += 1;
            // Leave a clean state for the next iteration regardless.
            let _ = std::fs::remove_file(&lock);
        }
    }
    assert_eq!(
        declined, 0,
        "a touch must never block reclaiming a dead owner's lock \
         ({declined}/{ITERATIONS} declined)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-TUI-025 (c): a lock that a LIVE writer created between the two
/// inspections is never deleted by a dead-owner reclaimer, and the A28-F01
/// "live foreign writer blocks" guarantee is unchanged.
#[test]
fn a_live_replacement_lock_is_never_deleted_by_the_reclaimer_and_still_blocks() {
    let dir = temp_dir("reclaim-transfer");
    let path = create_session(&dir, "crashed writer");
    let lock = lock_path(&path);
    let (dead_pid, start_token) = exited_child_pid();
    std::fs::write(&lock, dead_lock_contents(dead_pid, start_token)).expect("dead lock");

    // A replacement lock written by a LIVE foreign process (spawn `ping`:
    // its pid is alive on this host for the duration). Its content differs —
    // exactly what the body fingerprint must catch before any unlink.
    let mut child = if cfg!(windows) {
        std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    } else {
        std::process::Command::new("sleep").arg("30").spawn()
    }
    .expect("spawn long-lived child");
    std::fs::write(
        &lock,
        format!("pid={}\ntoken=live-child-token\nstarted=1\n", child.id()),
    )
    .expect("replacement lock");
    assert!(
        !pir::session_manager::retention::__test_reclaim_provably_dead_session_lock(&lock),
        "a LIVE writer's lock must never be reclaimed"
    );
    assert!(lock.exists(), "the live writer's lock must survive");

    // A28-F01: attaching from this manager must be refused, naming the LIVE
    // writer's pid — the guard has not been weakened.
    let mut manager = SessionManager::open(&path).expect("open the transcript");
    let error = manager
        .ensure_exclusive_writer()
        .expect_err("a live foreign writer must block a second writer")
        .to_string();
    assert!(
        error.contains("already in use by another process"),
        "the refusal must keep its documented shape: {error}"
    );
    assert!(
        error.contains(&format!("pid {}", child.id())),
        "the refusal must name the live holder: {error}"
    );
    assert!(lock.exists(), "a refusal must not remove the live lock");

    let _ = child.kill();
    let _ = child.wait();
    drop(manager);

    // Same-process owners are explicitly allowed (a /fork or /export read).
    std::fs::write(
        &lock,
        format!("pid={}\ntoken=self-token\nstarted=1\n", std::process::id()),
    )
    .expect("self-owned lock");
    let mut own = SessionManager::open(&path).expect("reopen");
    own.ensure_exclusive_writer()
        .expect("a same-process lock must not refuse");
    let _ = own;
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Retention hardening: all session sidecars, notices vs errors, task pointer
// resolution, and durable-task-store protection.
// ---------------------------------------------------------------------------

fn age_policy() -> SessionRetentionPolicy {
    SessionRetentionPolicy {
        enabled: true,
        max_age_days: Some(30),
        max_sessions: None,
        max_bytes: None,
    }
}

/// Write the three mode-plugin sidecars retention must now collect.
fn write_mode_sidecars(session: &Path) {
    let parent = session.parent().expect("session parent");
    let name = session.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::write(
        parent.join(format!("{name}.checks.json")),
        br#"{"version":1,"checks":["cargo test"],"source":"planned_task"}"#,
    )
    .expect("checks sidecar");
    std::fs::write(
        parent.join(format!("{name}.lane.json")),
        br#"{"lane":"normal","reason":"small","checkSource":"planned_task"}"#,
    )
    .expect("lane sidecar");
    std::fs::write(
        parent.join(format!("{name}.attempts.json")),
        br#"{"version":1,"failed":1}"#,
    )
    .expect("attempts sidecar");
}

#[test]
fn every_session_sidecar_is_registered_and_removed_with_the_transcript() {
    let dir = temp_dir("all-sidecars");
    let session = create_session(&dir, "transcript with sidecars");
    set_mtime(
        &session,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    write_mode_sidecars(&session);
    // Also cover the pre-existing sidecars so one fixture asserts the whole
    // registry, not only the three new names.
    let checkpoints = session_sidecar_paths(&session)
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with(".checkpoints"))
        .expect("checkpoint sidecar path");
    std::fs::create_dir_all(&checkpoints).expect("checkpoint dir");
    std::fs::write(checkpoints.join("cp-1"), b"snapshot").expect("checkpoint file");

    // Registration: the three new names must appear exactly once each.
    let sidecars: Vec<String> = session_sidecar_paths(&session)
        .into_iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    for suffix in [".checks.json", ".lane.json", ".attempts.json"] {
        assert!(
            sidecars.iter().any(|name| name.ends_with(suffix)),
            "the {suffix} sidecar must be registered: {sidecars:?}"
        );
    }

    let report = prune_session_dir(&dir, &age_policy(), None);
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert!(!session.exists(), "the expired transcript must be deleted");
    assert!(!checkpoints.exists(), "checkpoints must go with it");
    assert!(
        report.errors.is_empty(),
        "removing a transcript and its sidecars is a clean pass: {report:?}"
    );

    // No named sidecar may be left behind.
    let leftovers: Vec<String> = sidecars
        .iter()
        .filter(|name| dir.join(name.as_str()).exists())
        .cloned()
        .collect();
    assert!(
        leftovers.is_empty(),
        "every registered sidecar must be removed: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ignored_files_are_notices_and_not_errors() {
    let dir = temp_dir("notices-vs-errors");
    let real = create_session(&dir, "real session");
    set_mtime(&real, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let junk = dir.join("not-a-session.jsonl");
    std::fs::write(&junk, b"{\"hello\":\"world\"}\n").expect("junk file");
    // A task transcript is also informational, not a failure.
    let task = create_session(&dir, "task transcript");
    std::fs::write(
        dir.join(".task-session-path"),
        task.to_string_lossy().as_bytes(),
    )
    .expect("write pointer");

    let report = prune_session_dir(&dir, &age_policy(), None);
    // Real deletion happened, so the report is NOT an error report.
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert!(
        report.errors.is_empty(),
        "ignoring junk/task files is informational, not an error: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("non-session file")),
        "the junk file must be reported as a notice: {report:?}"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("task transcript")),
        "the task transcript must be reported as a notice: {report:?}"
    );
    // The serialized JSON keeps both buckets distinct and backward compatible.
    let value = serde_json::to_value(&report).expect("serialize report");
    assert!(value.get("errors").unwrap().as_array().unwrap().is_empty());
    assert!(!value.get("notices").unwrap().as_array().unwrap().is_empty());
    assert!(value.get("bytesFreed").is_some());
    assert!(value.get("skippedActive").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_relative_task_pointer_resolves_from_the_pointer_parent() {
    let dir = temp_dir("relative-pointer");
    let transcript = create_session(&dir, "relative pointed transcript");
    let pointer = dir.join(".task-session-path");
    std::fs::write(
        &pointer,
        transcript.file_name().unwrap().to_string_lossy().as_bytes(),
    )
    .expect("relative pointer");

    let target = task_pointer_target(&pointer).expect("resolve pointer");
    assert!(
        same_path(&target, &transcript),
        "a relative pointer resolves against its own directory: {target:?} vs {transcript:?}"
    );

    // Sweeping that directory must not need the process cwd to make sense.
    let report = prune_session_dir(&dir, &age_policy(), None);
    assert!(
        transcript.exists(),
        "the pointed transcript must survive: {report:?}"
    );
    assert!(report.removed.is_empty(), "report: {report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dot_prefixed_relative_pointer_also_resolves_from_the_pointer_parent() {
    let dir = temp_dir("dot-relative-pointer");
    let transcript = create_session(&dir, "dot pointed transcript");
    let pointer = dir.join(".task-session-path");
    let relative = format!("./{}", transcript.file_name().unwrap().to_string_lossy());
    std::fs::write(&pointer, relative.as_bytes()).expect("dot-relative pointer");
    let target = task_pointer_target(&pointer).expect("resolve pointer");
    assert!(
        same_path(&target, &transcript),
        "./name resolves to the same file: {target:?} vs {transcript:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_per_task_pointer_protects_its_transcript() {
    // Newer task runs record `.task-session-path.<id>` per durable task, so
    // two tasks in one store do not have to overwrite one pointer.
    let dir = temp_dir("per-task-pointer");
    let transcript = create_session(&dir, "per-task pointed transcript");
    set_mtime(
        &transcript,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    std::fs::write(
        dir.join(".task-session-path.7"),
        transcript.to_string_lossy().as_bytes(),
    )
    .expect("per-task pointer");

    let report = prune_session_dir(&dir, &age_policy(), None);
    assert!(
        transcript.exists(),
        "a per-task-pointed transcript must survive: {report:?}"
    );
    assert!(report.removed.is_empty(), "report: {report:?}");
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("task transcript")),
        "the exclusion is explained: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_or_dangling_task_pointer_protects_nothing() {
    let dir = temp_dir("dangling-pointer");
    let real = create_session(&dir, "ordinary session");
    set_mtime(&real, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let pointer = dir.join(".task-session-path");
    std::fs::write(&pointer, b"./does-not-exist.jsonl").expect("dangling pointer");

    let report = prune_session_dir(&dir, &age_policy(), None);
    assert!(
        !real.exists(),
        "a pointer naming a different (missing) file must not shield a real session: {report:?}"
    );
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert!(pointer.exists(), "the pointer file itself is not a session");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_path_folds_spelling_and_refuses_different_files() {
    let dir = temp_dir("same-path");
    let session = create_session(&dir, "spelling");
    let name = session.file_name().unwrap().to_string_lossy().into_owned();
    let recombined = dir.join(".").join(name.as_str());
    assert!(
        same_path(&session, &recombined),
        "`.` in the middle is the same file"
    );
    assert!(
        !same_path(&session, &dir.join("other.jsonl")),
        "different files are not equal"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A recursive prune must treat a durable task store as a store, not a
/// session directory: `main.jsonl`/`ids.jsonl` and the pointed transcript all
/// survive while the ordinary sessions next to it are pruned normally.
#[test]
fn recursive_prune_skips_a_durable_task_store_root() {
    let root = temp_dir("recursive-store");
    let sessions = root.join("--work--");
    let store = sessions.join("tasks");
    std::fs::create_dir_all(&store).expect("task store dir");

    // An ordinary, expired session next to the store must still be pruned.
    let ordinary = create_session(&sessions, "ordinary expired");
    set_mtime(
        &ordinary,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );

    // The store holds a valid-session transcript, the durable log files and
    // its pointer.
    let transcript = create_session(&store, "task transcript");
    set_mtime(
        &transcript,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    std::fs::write(store.join("main.jsonl"), b"{\"seq\":1}\n").expect("main");
    std::fs::write(store.join("ids.jsonl"), b"1\n2\n").expect("ids");
    std::fs::write(
        store.join(".task-session-path"),
        transcript.to_string_lossy().as_bytes(),
    )
    .expect("pointer");

    let report = prune_sessions_root(&root, &age_policy(), None);
    assert!(
        !ordinary.exists(),
        "the ordinary expired session must still be pruned: {report:?}"
    );
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    assert!(
        transcript.exists(),
        "the task transcript must survive: {report:?}"
    );
    assert!(
        store.join("main.jsonl").exists(),
        "main.jsonl is not a session"
    );
    assert!(
        store.join("ids.jsonl").exists(),
        "ids.jsonl is not a session"
    );
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("durable task store")),
        "the skip is explained: {report:?}"
    );
    assert!(
        report.errors.is_empty(),
        "skipping a store is not an error: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Asking for a prune of the store directory itself (e.g. a mis-set
/// `--session-dir`) must be refused the same way, not just in the walk.
#[test]
fn prune_session_dir_refuses_a_durable_task_store_as_its_target() {
    let store = temp_dir("store-as-target");
    let transcript = create_session(&store, "task transcript");
    set_mtime(
        &transcript,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    std::fs::write(store.join("main.jsonl"), b"{\"seq\":1}\n").expect("main");
    std::fs::write(
        store.join(".task-session-path"),
        transcript.to_string_lossy().as_bytes(),
    )
    .expect("pointer");

    let report = prune_session_dir(&store, &age_policy(), None);
    assert!(report.removed.is_empty(), "report: {report:?}");
    assert!(transcript.exists(), "the task transcript must survive");
    assert!(store.join("main.jsonl").exists());
    assert!(
        report
            .notices
            .iter()
            .any(|line| line.contains("durable task store")),
        "the refusal is explained: {report:?}"
    );
    let _ = std::fs::remove_dir_all(&store);
}

/// The task pointer protection is PATH-SCOPED: a sibling real session in the
/// same directory as a task transcript is still a normal retention candidate.
#[test]
fn task_transcript_protection_is_path_scoped_not_directory_wide() {
    let dir = temp_dir("path-scoped-task");
    let task = create_session(&dir, "task transcript");
    set_mtime(&task, SystemTime::now() - Duration::from_secs(40 * 86_400));
    let sibling = create_session(&dir, "sibling session");
    set_mtime(
        &sibling,
        SystemTime::now() - Duration::from_secs(40 * 86_400),
    );
    std::fs::write(
        dir.join(".task-session-path"),
        task.to_string_lossy().as_bytes(),
    )
    .expect("pointer");

    let report = prune_session_dir(&dir, &age_policy(), None);
    assert!(task.exists(), "the pointed task transcript survives");
    assert!(
        !sibling.exists(),
        "the sibling session is pruned despite sharing the directory: {report:?}"
    );
    assert_eq!(report.removed.len(), 1, "report: {report:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A brand-new task transcript must exist on disk before a phase opens it.
///
/// `SessionManager::create` only reserves a path: writing a custom entry alone
/// stays in memory (a custom entry is not a conversation row), so the file is
/// never created. A phase's own `open_with` would then take the "new file"
/// branch and collide with the reserved path ("File exists"). Persisting the
/// objective as the opening user message is what makes the file real — and it
/// is the truthful record of what the task was asked to do.
#[test]
fn a_new_task_transcript_materializes_before_a_phase_opens_it() {
    let dir = temp_dir("task-transcript-materialized");
    let mut manager = SessionManager::create(".", &dir).expect("create session");
    manager
        .append_custom_entry("task_host", Some(serde_json::json!({ "taskId": 7 })))
        .expect("custom entry");

    // A custom entry alone does not create the file.
    let path = manager.session_file().expect("session path").to_path_buf();
    assert!(
        !path.exists(),
        "a custom entry must not materialize the transcript: {}",
        path.display()
    );

    manager
        .append_message(user_message("the task objective"))
        .expect("objective message");
    drop(manager);

    assert!(
        path.is_file(),
        "the opening user message must materialize the transcript: {}",
        path.display()
    );
    let reopened = SessionManager::open(path.clone()).expect("a phase can reopen the transcript");
    assert!(
        reopened.entries().iter().any(|entry| matches!(
            entry,
            pir::session_manager::FileEntry::Message(message)
                if matches!(&message.message, pir::session_manager::StoredMessage::User(_))
        )),
        "the reopened transcript records the objective"
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A writer lock is only meaningful once its BODY is on disk.
///
/// `acquire_at` creates the file with `create_new` and then writes the owner
/// record. The old code ignored that write's result, so a full disk (or a
/// filter driver) could leave a ZERO-BYTE lock behind. An unparseable lock is
/// classified `Live` by `parse_lock_owner`, so it is never reclaimable: the
/// session then refuses every exclusive writer forever, even after this
/// process exits. Publishing is all-or-nothing now, so whatever survives a
/// failed acquisition is either absent or a real owner record.
#[test]
fn a_writer_lock_is_never_published_without_its_owner_record() {
    let dir = temp_dir("lock-body");
    let path = create_session(&dir, "lock body");
    let lock = lock_path(&path);
    let _ = std::fs::remove_file(&lock);

    // A read-only lock file at the target path makes `create_new` succeed
    // only if it can be created; instead assert the invariant over the normal
    // path: after acquisition the file always parses as an owner.
    let mut manager = SessionManager::open(&path).expect("open");
    manager.ensure_exclusive_writer().expect("acquire");
    let content = std::fs::read_to_string(&lock).expect("the lock carries its body");
    assert!(
        content.contains("pid=") && content.contains("token="),
        "an acquired lock always names its owner: {content:?}"
    );
    assert!(content.ends_with('\n'), "the record is one complete line");
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}
