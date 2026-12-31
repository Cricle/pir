// Integration tests (kept out of src/) — journal replay.
//
// The journal is the only durable record of an approval decision: the plan
// sidecar keeps the id written at *submission*, so whether anyone decided is
// answered by replaying this file. Replay therefore has to keep the records a
// decision reader needs even when the history is capped.

use std::path::PathBuf;

use pir_builtin_mode::{
    read_state, ApprovalKind, ApprovalState, ForemanJournal, JournalEvent, Phase,
};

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
fn a_capped_history_drops_the_oldest_terminal_records_first() {
    // Replay used to trim to 64 with a victim policy the live plugin never
    // had. The replay now matches the live cap (256) and the live rule: the
    // oldest TERMINAL records go first, so the newest decision (here the
    // plan) is the last thing a resume can lose.
    let session = temp_session("cap");
    let mut journal = ForemanJournal::open(&session).expect("open");

    let mut events = Vec::new();
    for index in 0..300 {
        let id = format!("w{index}");
        events.push(approval(
            &id,
            ApprovalKind::Worker,
            ApprovalState::Requested,
        ));
        events.push(approval(&id, ApprovalKind::Worker, ApprovalState::Approved));
    }
    events.push(approval("p1", ApprovalKind::Plan, ApprovalState::Requested));
    events.push(approval("p1", ApprovalKind::Plan, ApprovalState::Approved));
    append(&mut journal, events);

    let state = read_state(&session).expect("replay");
    assert_eq!(
        state.approvals.len(),
        256,
        "the cap must match the live plugin's MAX_APPROVAL_RECORDS"
    );
    let plan = state
        .approvals
        .iter()
        .find(|record| record.id == "p1")
        .expect("the newest decision must survive the cap");
    assert_eq!(plan.kind, ApprovalKind::Plan);
    assert_eq!(plan.state, ApprovalState::Approved);
    assert!(
        !state.approvals.iter().any(|record| record.id == "w0"),
        "the oldest terminal records are the ones dropped"
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

#[test]
fn a_capped_history_keeps_the_pending_record_visible() {
    // A pending record is the one a user can still act on, so it must not be
    // evicted while terminal history is available to drop. The old replay fell
    // back to removing index 0 when the history had no worker records, which
    // in an all-plan history is the oldest record — here the pending plan.
    let session = temp_session("pending");
    let mut journal = ForemanJournal::open(&session).expect("open");

    let mut events = vec![approval(
        "pending-plan",
        ApprovalKind::Plan,
        ApprovalState::Requested,
    )];
    for index in 0..300 {
        let id = format!("w{index}");
        events.push(approval(
            &id,
            ApprovalKind::Worker,
            ApprovalState::Requested,
        ));
        events.push(approval(&id, ApprovalKind::Worker, ApprovalState::Denied));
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
    assert_eq!(
        state.approvals.len(),
        256,
        "history is capped at the live limit"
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

fn mode_event(mode: &str, judge: Option<&str>) -> JournalEvent {
    JournalEvent::Mode {
        mode: mode.to_owned(),
        settings: Default::default(),
        judge_agent: judge.map(str::to_owned),
    }
}

fn delegation(call: &str, agents: &[&str]) -> JournalEvent {
    JournalEvent::Delegation {
        call: call.to_owned(),
        agents: agents.iter().map(|agent| (*agent).to_owned()).collect(),
        executor: String::new(),
        worktree: false,
    }
}

fn snapshot(phase: &str, generation: u32, review_passed_generation: Option<u32>) -> JournalEvent {
    JournalEvent::Snapshot {
        mode: "foreman".to_owned(),
        phase: phase.to_owned(),
        generation,
        last_worker_call: None,
        reviewer: None,
        nudges: 0,
        review_passed_generation,
        active_contract: None,
        verification_passed_id: None,
        verified_call: None,
        settings: Default::default(),
        approvals: Vec::new(),
        allow_next_worker: false,
        allow_next_worker_id: None,
        allow_next_worker_ids: Vec::new(),
        submitted_plan: None,
        judge_agent: Some("reviewer".to_owned()),
        main_usage: Default::default(),
        last_report: None,
        last_report_generation: None,
    }
}

/// The durable replay must not turn the model's own `submit_evidence` into a
/// verdict. `record_evidence` journals `Review { pass }` at tool-call time,
/// BEFORE the settle gate reads the judge; a FAILED judge leaves exactly this
/// journal behind. Replaying it as VERIFIED (the old `pass => Verified`) armed
/// `judge_pass_replayed`, and a resumed settle with no judge row in its payload
/// then accepted the pass — the run ended VERIFIED over a FAIL.
///
/// Only the gate's own acceptance marker (`Phase { verified }`, written by
/// `mark_verified` after `judge_agent_passed`) may restore a pass.
#[test]
fn a_submitted_pass_does_not_replay_verified_without_the_gate_marker() {
    let session = temp_session("review-submission");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("foreman", Some("reviewer")),
            delegation("worker-1", &["general-purpose"]),
            delegation("judge-1", &["reviewer"]),
            // The model's submission. The judge FAILED, so the gate never
            // wrote the acceptance marker.
            JournalEvent::Review {
                call: "judge-1".to_owned(),
                pass: true,
            },
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(
        state.phase,
        Phase::Review,
        "a bare submission is a pending review, not a verdict"
    );
    assert_eq!(
        state.review_passed_generation, None,
        "a bare submission must not arm the settle gate"
    );
    // The judge delegation itself still replays normally.
    assert_eq!(state.reviewer.as_deref(), Some("judge-1"));
    assert_eq!(state.generation, 1);

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// The accepted shape: `mark_verified` writes `Review { pass }` and then
/// `Phase { verified }`. That marker is the durable proof the gate accepted
/// the pass (the judge's own text is not journaled), so a resume may reuse it.
#[test]
fn an_accepted_pass_replays_verified() {
    let session = temp_session("review-accepted");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("foreman", Some("reviewer")),
            delegation("worker-1", &["general-purpose"]),
            delegation("judge-1", &["reviewer"]),
            JournalEvent::Review {
                call: "judge-1".to_owned(),
                pass: true,
            },
            JournalEvent::Phase {
                phase: Phase::Verified.label().to_owned(),
            },
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(state.phase, Phase::Verified);
    assert_eq!(state.review_passed_generation, Some(1));

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// A pass that names no judge delegation is not a verdict. It is what a
/// generation-0 run (nothing delegated) or a foreign/edited journal leaves
/// behind; `finalize_open_gate` says a run that never delegated is UNVERIFIED.
#[test]
fn a_pass_without_a_recorded_judge_row_never_replays_verified() {
    let session = temp_session("review-no-judge");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("foreman", Some("reviewer")),
            delegation("worker-1", &["general-purpose"]),
            JournalEvent::Review {
                call: "not-a-judge-call".to_owned(),
                pass: true,
            },
            JournalEvent::Phase {
                phase: Phase::Verified.label().to_owned(),
            },
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(
        state.review_passed_generation, None,
        "a pass that names no judge delegation must not replay as accepted"
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// A gate nudge is "the gate asked for another turn": whatever submission
/// preceded it was rejected, so it must not survive a replay as a PASS. The
/// live state keeps `review_passed_generation` set on a rejected submission,
/// which made the resumed settle accept it once the judge row was gone.
#[test]
fn a_gate_nudge_clears_an_unaccepted_pass() {
    let session = temp_session("review-nudge");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("foreman", Some("reviewer")),
            delegation("worker-1", &["general-purpose"]),
            delegation("judge-1", &["reviewer"]),
            JournalEvent::Review {
                call: "judge-1".to_owned(),
                pass: true,
            },
            JournalEvent::Gate {
                generation: 1,
                nudge: 1,
                phase: Phase::Rework.label().to_owned(),
            },
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(state.phase, Phase::Rework);
    assert_eq!(state.review_passed_generation, None);

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// A snapshot written at shutdown after a rejected submission carries
/// `review_passed_generation = Some(generation)` (the live field is set on the
/// submission, not on acceptance) with a non-VERIFIED phase. Replay must not
/// restore that as a pass.
#[test]
fn a_snapshot_of_an_unaccepted_pass_does_not_replay_verified() {
    let session = temp_session("review-snapshot");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![snapshot(Phase::Unverified.label(), 1, Some(1))],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(state.phase, Phase::Unverified);
    assert_eq!(state.review_passed_generation, None);

    // The accepted shape (phase VERIFIED) keeps the pass: legacy text modes
    // never journal a Review event, their only acceptance record is the
    // snapshot.
    let accepted = temp_session("review-snapshot-accepted");
    let mut journal = ForemanJournal::open(&accepted).expect("open");
    append(
        &mut journal,
        vec![snapshot(Phase::Verified.label(), 2, Some(2))],
    );
    let state = read_state(&accepted).expect("replay");
    assert_eq!(state.phase, Phase::Verified);
    assert_eq!(state.review_passed_generation, Some(2));

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
    std::fs::remove_dir_all(accepted.parent().expect("parent")).ok();
}

/// Delegation replay classified agents against `judge_agent.unwrap_or("reviewer")`.
/// A plugin mode whose journal does not record its judge (an older build, a
/// Mode event that predates the field) then replays its judge-only calls as
/// WORKER calls: generation 0 -> 1, phase IDLE -> DELEGATING, a passed review
/// invalidated. With no judge in the config and none named by the event the
/// call is unclassifiable, and replay must leave the gate state alone instead
/// of guessing a worker.
#[test]
fn a_judge_only_delegation_without_a_recorded_judge_is_not_a_worker() {
    let session = temp_session("judge-fallback");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("audit", None),
            delegation("judge-1", &["sec-reviewer"]),
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(state.generation, 0, "a judge-only call must not bump it");
    assert_eq!(state.phase, Phase::Idle, "and must not flip the phase");
    assert_eq!(state.last_worker_call, None);
    assert_eq!(
        state.reviewer, None,
        "without a judge role it cannot be one"
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// Backwards compatibility: journals written before `judge_agent` recorded no
/// roles, and the built-in judge name is the only role they ever carried. An
/// event that names it still replays as a judge call.
#[test]
fn a_legacy_judge_event_is_still_a_judge_call() {
    let session = temp_session("judge-legacy");
    let mut journal = ForemanJournal::open(&session).expect("open");
    append(
        &mut journal,
        vec![
            mode_event("foreman", None),
            delegation("worker-1", &["general-purpose"]),
            delegation("judge-1", &["reviewer"]),
        ],
    );

    let state = read_state(&session).expect("replay");
    assert_eq!(state.reviewer.as_deref(), Some("judge-1"));
    assert_eq!(state.phase, Phase::Review);
    // The generation is not incremented for a judge call. (A legacy worker
    // call without the judge name is unclassified — the documented trade-off.)
    assert_eq!(state.generation, 0);

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}

/// The detached approve must apply the live plan-of-record rule: a plan whose
/// id the sidecar no longer names is superseded and not decidable, and the
/// contract is the plan of record — not the newest record by vector position.
#[test]
fn a_detached_approve_installs_only_the_plan_of_record() {
    let session = temp_session("plan-of-record");
    let mut journal = ForemanJournal::open(&session).expect("open");
    // A live-shaped plan request: `created_at_ms: 0` makes replay stamp "now",
    // so the request is inside the expiry window `decide_approval_for_session`
    // enforces (the fixed 1_000 helper timestamp would be expired/1970).
    let fresh = |id: &str, state: ApprovalState| JournalEvent::Approval {
        id: id.to_owned(),
        call: format!("call-{id}"),
        state: state.label().to_owned(),
        summary: format!("plan {id}"),
        kind: ApprovalKind::Plan,
        plan: Some(format!("plan {id}")),
        verification: None,
        tasks: Vec::new(),
        created_at_ms: 0,
    };
    // p-old was decided, then reopened in place (position 0) by a resubmit;
    // p-new is the revised plan the sidecar names as the plan of record.
    append(
        &mut journal,
        vec![
            fresh("p-old", ApprovalState::Requested),
            fresh("p-old", ApprovalState::Denied),
            fresh("p-old", ApprovalState::Requested),
            fresh("p-new", ApprovalState::Requested),
        ],
    );
    let plan_file_path = pir_builtin_mode::plan_path(&session);
    pir_builtin_mode::PlanFile::submitted(
        "revised plan",
        vec!["cargo test".to_owned()],
        Vec::new(),
        Some("p-new".to_owned()),
    )
    .write(&plan_file_path)
    .expect("plan sidecar");

    let decided = pir_builtin_mode::decide_approval_for_session(&session, None, true)
        .expect("detached approve-all");
    assert_eq!(
        decided
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        vec!["p-new"],
        "only the plan of record may be decided"
    );

    let after = read_state(&session).expect("replay");
    let contract = after.active_contract.expect("contract");
    assert_eq!(contract.approval_id.as_deref(), Some("p-new"));
    assert!(
        after
            .approvals
            .iter()
            .any(|record| record.id == "p-old" && record.is_pending()),
        "the superseded request must stay pending, not be decided"
    );

    // Naming the superseded plan explicitly is refused too, with a reason.
    let error = pir_builtin_mode::decide_approval_for_session(&session, Some("p-old"), true)
        .expect_err("a superseded plan is not decidable");
    assert!(
        error.contains("superseded"),
        "the error must name the reason, got: {error}"
    );

    std::fs::remove_dir_all(session.parent().expect("parent")).ok();
}
