// Integration tests (kept out of src/) — journal replay.
//
// The journal is the only durable record of an approval decision: the plan
// sidecar keeps the id written at *submission*, so whether anyone decided is
// answered by replaying this file. Replay therefore has to keep the records a
// decision reader needs even when the history is capped.

use std::path::PathBuf;

use pir_builtin_mode::{read_state, ApprovalKind, ApprovalState, ForemanJournal, JournalEvent};

fn temp_session(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-journal-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("session.jsonl")
}

fn approval(id: &str, kind: ApprovalKind, state: ApprovalState) -> JournalEvent {
    JournalEvent::Approval {
        id: id.to_owned(),
        call: format!("call-{id}"),
        state: state.label().to_owned(),
        summary: format!("summary {id}"),
        kind,
        plan: (kind == ApprovalKind::Plan).then(|| format!("plan {id}")),
        verification: None,
        tasks: Vec::new(),
        created_at_ms: 1_000,
    }
}

fn append(journal: &mut ForemanJournal, events: Vec<JournalEvent>) {
    for event in events {
        journal.append(event, false).expect("append");
    }
}

#[test]
fn a_capped_history_keeps_the_decided_plan_record() {
    // 80 decided worker approvals force the 64-record cap to evict. A plain
    // `drain(0..excess)` took the oldest records, which is where the decided
    // plan record lives — so `plan_decision` then answered `None` and the
    // panel reported a plan the user had approved as `not decided`.
    //
    // Every approval is recorded as a REQUEST first: replay only creates a
    // record for a `Requested` event (a decision event updates the record the
    // request created), so a test that journals only decisions never grows the
    // history and never exercises the cap.
    let session = temp_session("cap");
    let mut journal = ForemanJournal::open(&session).expect("open");

    let mut events = vec![
        approval("p1", ApprovalKind::Plan, ApprovalState::Requested),
        approval("p1", ApprovalKind::Plan, ApprovalState::Approved),
    ];
    for index in 0..80 {
        events.push(approval(
            &format!("w{index}"),
            ApprovalKind::Worker,
            ApprovalState::Requested,
        ));
        events.push(approval(
            &format!("w{index}"),
            ApprovalKind::Worker,
            ApprovalState::Approved,
        ));
    }
    append(&mut journal, events);

    let state = read_state(&session).expect("replay");
    assert!(
        state.approvals.len() <= 64,
        "the cap must hold, got {}",
        state.approvals.len()
    );
    let plan = state
        .approvals
        .iter()
        .find(|record| record.id == "p1")
        .expect("the decided plan record must survive the cap");
    assert_eq!(plan.kind, ApprovalKind::Plan);
    assert_eq!(plan.state, ApprovalState::Approved);

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

#[test]
fn a_capped_history_keeps_the_pending_record_visible() {
    // A pending record is the one a user can still act on, so it must not be
    // evicted while decided worker history is available to drop.
    let session = temp_session("pending");
    let mut journal = ForemanJournal::open(&session).expect("open");

    let mut events = vec![approval(
        "pending-plan",
        ApprovalKind::Plan,
        ApprovalState::Requested,
    )];
    for index in 0..80 {
        events.push(approval(
            &format!("w{index}"),
            ApprovalKind::Worker,
            ApprovalState::Requested,
        ));
        events.push(approval(
            &format!("w{index}"),
            ApprovalKind::Worker,
            ApprovalState::Denied,
        ));
    }
    append(&mut journal, events);

    let state = read_state(&session).expect("replay");
    assert!(
        state
            .approvals
            .iter()
            .any(|record| record.id == "pending-plan" && record.is_pending()),
        "the still-undecided plan must stay in the replay"
    );
    // The cap still holds, so the journal does not grow without bound.
    assert!(
        state.approvals.len() <= 64,
        "history is capped, got {}",
        state.approvals.len()
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

#[test]
fn a_cli_deny_revokes_only_the_id_it_names() {
    // The live plugin's `decide_approval` removes and re-inserts the decided
    // record's id alone, and its comment says other ids already approved stay
    // valid. The CLI path cleared the whole allowance, so denying one stale
    // request un-approved an unrelated worker and re-queued it at the run's
    // next tool call.
    let session = temp_session("deny-one");
    let mut journal = ForemanJournal::open(&session).expect("open");
    // A snapshot establishes the starting state: w-a approved with its
    // allowance, w-b still pending. A snapshot is the shape the live plugin
    // writes, and it is the only event that carries `allow_next_worker_ids`.
    append(
        &mut journal,
        vec![JournalEvent::Snapshot {
            mode: "foreman".to_owned(),
            phase: "delegating".to_owned(),
            generation: 1,
            last_worker_call: None,
            reviewer: None,
            nudges: 0,
            review_passed_generation: None,
            active_contract: None,
            verification_passed_id: None,
            verified_call: None,
            settings: Default::default(),
            approvals: vec![
                decided_record("w-a", ApprovalState::Approved),
                pending_record("w-b"),
            ],
            allow_next_worker: true,
            allow_next_worker_id: Some("w-a".to_owned()),
            allow_next_worker_ids: vec!["w-a".to_owned()],
            submitted_plan: None,
            judge_agent: None,
            main_usage: Default::default(),
            last_report: None,
            last_report_generation: None,
        }],
    );

    let decided =
        pir_builtin_mode::decide_approval_for_session(&session, Some("w-b"), false).expect("deny");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0].id, "w-b");

    let after = read_state(&session).expect("replay");
    assert!(
        after.allow_next_worker_ids.iter().any(|id| id == "w-a"),
        "denying w-b must not revoke w-a's allowance: {:?}",
        after.allow_next_worker_ids
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

#[test]
fn a_cli_deny_all_still_clears_the_decided_workers_allowances() {
    // The other direction: a deny-all must revoke the allowance of every
    // worker it decided, or a refused worker would still be admitted once.
    let session = temp_session("deny-all");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![JournalEvent::Snapshot {
            mode: "foreman".to_owned(),
            phase: "delegating".to_owned(),
            generation: 2,
            last_worker_call: None,
            reviewer: None,
            nudges: 0,
            review_passed_generation: None,
            active_contract: None,
            verification_passed_id: None,
            verified_call: None,
            settings: Default::default(),
            approvals: vec![
                decided_record("w-a", ApprovalState::Approved),
                decided_record("w-b", ApprovalState::Approved),
            ],
            allow_next_worker: true,
            allow_next_worker_id: Some("w-b".to_owned()),
            allow_next_worker_ids: vec!["w-a".to_owned(), "w-b".to_owned()],
            submitted_plan: None,
            judge_agent: None,
            main_usage: Default::default(),
            last_report: None,
            last_report_generation: None,
        }],
    );

    // Neither record is pending, so a deny-all has nothing to decide; the test
    // is about the allowance, so make both pending in the same state first.
    let mut state = read_state(&session).expect("replay");
    for record in &mut state.approvals {
        record.state = ApprovalState::Requested;
    }
    journal.write_snapshot(&state, true).expect("snapshot");

    pir_builtin_mode::decide_approval_for_session(&session, None, false).expect("deny all");
    let after = read_state(&session).expect("replay");
    assert!(
        after.allow_next_worker_ids.is_empty(),
        "deny-all must revoke every decided worker: {:?}",
        after.allow_next_worker_ids
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

fn pending_record(id: &str) -> pir_builtin_mode::ApprovalRecord {
    pir_builtin_mode::ApprovalRecord::requested(
        id.to_owned(),
        format!("call-{id}"),
        format!("summary {id}"),
    )
}

fn decided_record(id: &str, state: ApprovalState) -> pir_builtin_mode::ApprovalRecord {
    let mut record = pending_record(id);
    record.state = state;
    record
}

/// Atomic journal/plan writes must not collide on their temp file name when
/// two writers land in the same millisecond (the pre-fix name was
/// `.tmp-{pid}-{now_ms}`, so the second `create_new` failed and the write was
/// silently lost). A process-wide sequence makes every attempt distinct.
#[test]
fn same_millisecond_atomic_writes_do_not_collide() {
    let path = temp_session("atomic-collision");
    std::fs::write(&path, b"{\"seed\":true}\n").expect("seed");

    // Many threads writing the SAME target in the same millisecond window is
    // the shape the sequence number exists for: each attempt must succeed.
    let mut handles = Vec::new();
    for index in 0..16u32 {
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            pir_builtin_mode::write_atomic_json(&path, &serde_json::json!({ "writer": index }))
                .expect("atomic write");
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread");
    }

    // The target is a single well-formed JSON document (one writer won; no
    // torn or partially-overwritten content).
    let text = std::fs::read_to_string(&path).expect("read");
    let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
    assert!(value.get("writer").is_some(), "the last complete write won");

    // No temp file survived the race.
    let dir = path.parent().expect("parent");
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );

    std::fs::remove_dir_all(dir).ok();
}

/// A concurrent writer must not lose the seed content of a read-modify-write:
/// two atomic writes of DIFFERENT targets in the same directory also share the
/// temp-name namespace, which the sequence distinguishes.
#[test]
fn concurrent_writes_to_distinct_targets_in_one_directory_all_succeed() {
    let path = temp_session("atomic-distinct");
    let dir = path.parent().expect("parent").to_path_buf();

    let mut handles = Vec::new();
    for index in 0..16u32 {
        let dir = dir.clone();
        handles.push(std::thread::spawn(move || {
            let target = dir.join(format!("record-{index}.json"));
            pir_builtin_mode::write_atomic_json(&target, &serde_json::json!({ "n": index }))
                .expect("atomic write");
            let text = std::fs::read_to_string(&target).expect("read back");
            let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
            assert_eq!(value["n"], index as u64);
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread");
    }
    std::fs::remove_dir_all(dir).ok();
}
