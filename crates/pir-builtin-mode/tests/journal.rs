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
