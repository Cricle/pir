//! The plan of record: `<session>.plan.json`.
//!
//! The file is the durable answer to "what did we agree to do", so the tests
//! pin the three things a resume depends on: the shape round-trips, a newer
//! version is refused rather than guessed at, and step order is preserved.

use std::path::{Path, PathBuf};

use pir_builtin_mode::plan_file::{plan_path, PlanFile, PlanTask, PlanTaskStatus, PLAN_VERSION};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-plan-file-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample() -> PlanFile {
    PlanFile::submitted(
        "1. split the plugin\n2. give plan a panel",
        vec!["cargo test".to_owned(), "cargo clippy".to_owned()],
        vec![
            PlanTask::new(1, "split the plugin"),
            PlanTask::new(2, "give plan a panel"),
            PlanTask::new(3, "update the docs"),
        ],
        None,
    )
}

#[test]
fn a_plan_round_trips_through_its_sidecar() {
    let dir = temp_dir("round-trip");
    let session = dir.join("session.jsonl");
    let path = plan_path(&session);
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("session.jsonl.plan.json")
    );

    let plan = sample();
    plan.write(&path).expect("write");
    let read = PlanFile::read(&path).expect("read").expect("present");
    assert_eq!(read, plan);
    assert_eq!(read.version, PLAN_VERSION);
    assert_eq!(read.verification.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn step_order_and_status_survive() {
    let dir = temp_dir("order");
    let path = plan_path(&dir.join("session.jsonl"));
    let mut plan = sample();
    plan.tasks[1].status = PlanTaskStatus::Done;
    plan.write(&path).expect("write");

    let read = PlanFile::read(&path).expect("read").expect("present");
    let subjects: Vec<&str> = read
        .tasks
        .iter()
        .map(|task| task.subject.as_str())
        .collect();
    assert_eq!(
        subjects,
        vec!["split the plugin", "give plan a panel", "update the docs"]
    );
    assert!(!read.tasks[0].status.is_done());
    assert!(read.tasks[1].status.is_done());
    assert_eq!(read.progress(), (1, 3));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_plan_is_absent_not_an_error() {
    let dir = temp_dir("absent");
    let path: &Path = &plan_path(&dir.join("nope.jsonl"));
    assert!(PlanFile::read(path).expect("read").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_newer_version_is_refused() {
    let dir = temp_dir("newer");
    let path = plan_path(&dir.join("session.jsonl"));
    std::fs::write(
        &path,
        r#"{"version":99,"plan":"from the future","verification":[],"tasks":[]}"#,
    )
    .expect("write");
    let error = PlanFile::read(&path).expect_err("a newer version must be refused");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error.to_string().contains("newer"),
        "the error names the cause: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_plan_from_before_tasks_existed_still_loads() {
    // Every journal and sidecar written before this field must stay readable:
    // no tasks is a valid plan, not a corrupt one.
    let dir = temp_dir("legacy");
    let path = plan_path(&dir.join("session.jsonl"));
    std::fs::write(
        &path,
        r#"{"version":1,"plan":"do the thing","verification":["cargo test"]}"#,
    )
    .expect("write");
    let read = PlanFile::read(&path).expect("read").expect("present");
    assert_eq!(read.plan, "do the thing");
    assert!(read.tasks.is_empty());
    assert_eq!(read.approval, None);
    assert_eq!(read.progress(), (0, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn step_status_updates_advance_only_the_named_ids() {
    let mut plan = sample();
    let changed = plan.apply_statuses([(2, PlanTaskStatus::Done), (99, PlanTaskStatus::Done)]);
    assert!(changed);
    assert!(!plan.tasks[0].status.is_done());
    assert!(plan.tasks[1].status.is_done());
    assert!(!plan.tasks[2].status.is_done());
    assert_eq!(plan.progress(), (1, 3));

    // Re-applying the same status changes nothing, so the caller can skip a
    // redundant rewrite.
    assert!(!plan.apply_statuses([(2, PlanTaskStatus::Done)]));
}

#[test]
fn an_unknown_status_reads_as_pending() {
    // Failing open toward "still to do": a garbled status must never report
    // work as finished. Clear spellings of the three real states are accepted
    // case-insensitively so a hand-edited file behaves as written.
    assert_eq!(PlanTaskStatus::from_label("done"), PlanTaskStatus::Done);
    assert_eq!(PlanTaskStatus::from_label("DONE"), PlanTaskStatus::Done);
    assert_eq!(
        PlanTaskStatus::from_label("in_progress"),
        PlanTaskStatus::InProgress
    );
    assert_eq!(PlanTaskStatus::from_label("weird"), PlanTaskStatus::Pending);
    assert_eq!(PlanTaskStatus::from_label(""), PlanTaskStatus::Pending);
}

#[test]
fn an_empty_plan_file_is_recognizable() {
    assert!(PlanFile::default().is_empty());
    assert!(!sample().is_empty());
}

#[test]
fn a_file_with_an_unreadable_status_still_loads() {
    // The on-disk reader must not fail the whole plan over one bad status: a
    // file written by a later version (or hand-edited) still has steps the
    // session can act on, and every unknown value fails open to `pending`.
    // Without lenient deserialization serde rejects the file outright, which
    // is what made a real `pir` read fail before this test existed.
    let dir = temp_dir("lenient-status");
    let path = plan_path(&dir.join("session.jsonl"));
    std::fs::write(
        &path,
        r#"{"version":1,"plan":"do it","tasks":[
             {"id":1,"subject":"a","status":"DONE"},
             {"id":2,"subject":"b","status":"weird"},
             {"id":3,"subject":"c","status":7}
           ]}"#,
    )
    .expect("write");

    let plan = PlanFile::read(&path).expect("read").expect("present");
    assert_eq!(plan.tasks.len(), 3);
    // `DONE` is a real spelling and reads as done; the two genuinely unknown
    // values (`weird`, a number) fail open to pending and never claim work.
    assert_eq!(plan.progress(), (1, 3), "only a real status claims done");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_step_status_serializes_with_the_schema_spelling() {
    // The tool schema and `label()` say `in_progress`; serde's `lowercase`
    // rename produced `inprogress` on disk, so the panel's glyph lookup (which
    // reads `label()`) never saw its own writes. Pin the wire spelling both
    // ways so the file, the tool and the panel stay one vocabulary.
    let dir = temp_dir("status-spelling");
    let path = plan_path(&dir.join("session.jsonl"));
    let mut plan = sample();
    plan.apply_statuses([(1, PlanTaskStatus::InProgress)]);
    plan.write(&path).expect("write");

    let text = std::fs::read_to_string(&path).expect("read");
    assert!(
        text.contains("\"status\":\"in_progress\""),
        "the sidecar must carry the schema spelling: {text}"
    );
    assert!(
        !text.contains("\"inprogress\""),
        "the folded spelling must never reach disk: {text}"
    );

    let read = PlanFile::read(&path).expect("read").expect("present");
    assert_eq!(read.tasks[0].status.label(), "in_progress");
}
