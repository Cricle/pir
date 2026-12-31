//! The delivery report's pure text shape: pinned so the wording and the
//! numbers stay honest (evidence, cache hit, worktree outcome, next step).

use pir_builtin_mode::panel::{UsageLine, WorkerLine};
use pir_builtin_mode::report::{CheckLine, DeliveryReport, ReviewerLine, Verdict, WorktreeLine};

fn worker(agent: &str, tokens: u64, turns: u64) -> WorkerLine {
    WorkerLine {
        agent: agent.to_owned(),
        task: "write the file".to_owned(),
        state: "done".to_owned(),
        turns,
        tokens,
        input: tokens / 2,
        output: tokens / 4,
        cache_read: tokens / 4,
        cache_write: 1_000,
        cost: 0.06,
        ..WorkerLine::default()
    }
}

#[test]
fn a_verified_report_names_changes_evidence_worktree_and_usage() {
    let report = DeliveryReport {
        verdict: Verdict::Verified,
        changed_files: vec![
            "src/a.rs".to_owned(),
            "src/b.rs".to_owned(),
            "tests/x.rs".to_owned(),
        ],
        reported_files: Vec::new(),
        reviewer: Some(ReviewerLine {
            pass: true,
            evidence: "cargo test passed, the panel renders".to_owned(),
            visual: "verified".to_owned(),
        }),
        checks: vec![CheckLine {
            command: "cargo test".to_owned(),
            result: "passed".to_owned(),
        }],
        worktrees: vec![WorktreeLine {
            branch: "foreman/worker-1".to_owned(),
            path: "/tmp/wt".to_owned(),
            base: "abc123".to_owned(),
            merged: true,
            cleaned: true,
            error: None,
        }],
        workers: vec![worker("worker", 84_000, 2), worker("worker", 0, 0)],
        usage: UsageLine {
            main_tokens: 18_000,
            worker_tokens: 84_000,
            // Session aggregate = main + workers, consistent with the Workers
            // row (42k in / 21k out / 21k cache / 200 write) plus main spend.
            input: 60_000,
            output: 21_000,
            cache_read: 21_000,
            cache_write: 2_000,
            cost: 0.15,
            turns: 5,
            context_tokens: Some(34_000),
            context_window: Some(100_000),
        },
        reason: None,
        next_step: String::new(),
    };
    let text = report.render();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "FOREMAN REPORT · VERIFIED");
    assert!(
        text.contains("Changed: 3 files — src/a.rs, src/b.rs, tests/x.rs"),
        "{text}"
    );
    assert!(
        text.contains(
            "Verification: reviewer PASS — \"cargo test passed, the panel renders\" (visual: verified)"
        ),
        "{text}"
    );
    assert!(text.contains("Checks: cargo test — passed"), "{text}");
    assert!(
        text.contains("Worktree: branch foreman/worker-1 merged, worktree cleaned"),
        "{text}"
    );
    assert!(
        text.contains("Workers: 2 workers · 2 turns · 84k tok"),
        "{text}"
    );
    assert!(
        text.contains("in 42k / out 21k / cache 21k / write 2.0k / $0.12"),
        "{text}"
    );
    assert!(text.contains("Main: 3 turns · 18k tok · $0.03"), "{text}");
    assert!(
        text.contains("Total: 102k tok · cache 25% · $0.15 · context 34%"),
        "{text}"
    );
    assert!(
        text.contains("Next: review the diff and continue with a new task, or /mode normal."),
        "{text}"
    );
    assert!(!text.contains("Reason:"), "{text}");
}

#[test]
fn an_unverified_report_explains_why_and_what_to_do() {
    let report = DeliveryReport {
        verdict: Verdict::Unverified,
        reason: Some("reviewer FAIL — missing regression test".to_owned()),
        reviewer: Some(ReviewerLine {
            pass: false,
            evidence: "missing regression test".to_owned(),
            visual: String::new(),
        }),
        ..DeliveryReport::default()
    };
    let text = report.render();
    assert!(text.starts_with("FOREMAN REPORT · UNVERIFIED"), "{text}");
    assert!(
        text.contains("Reason: reviewer FAIL — missing regression test"),
        "{text}"
    );
    assert!(
        text.contains(
            "Verification: reviewer FAIL — \"missing regression test\" (visual: not_checked)"
        ),
        "{text}"
    );
    assert!(text.contains("Next: fix the reason above"), "{text}");
}

#[test]
fn an_unverified_report_without_reviewer_says_not_verified() {
    let report = DeliveryReport {
        verdict: Verdict::Unverified,
        reason: Some("no independent reviewer PASS after 3 nudges".to_owned()),
        ..DeliveryReport::default()
    };
    let text = report.render();
    assert!(
        text.contains("Reason: no independent reviewer PASS after 3 nudges"),
        "{text}"
    );
    assert!(text.contains("Verification: not verified"), "{text}");
    assert!(!text.contains("Verification: reviewer"), "{text}");
}

#[test]
fn changed_files_are_capped_with_a_count_of_the_rest() {
    let files: Vec<String> = (0..9).map(|index| format!("src/f{index}.rs")).collect();
    let report = DeliveryReport {
        verdict: Verdict::Verified,
        changed_files: files,
        reported_files: Vec::new(),
        ..DeliveryReport::default()
    };
    let text = report.render();
    assert!(text.contains("Changed: 9 files — "), "{text}");
    assert!(text.contains("… +3 more"), "{text}");
    assert!(
        !text.contains("src/f8.rs"),
        "only six names are printed: {text}"
    );
}

#[test]
fn worktree_outcomes_say_where_the_branch_went() {
    let merged = WorktreeLine {
        branch: "foreman/w-1".to_owned(),
        path: "/tmp/wt".to_owned(),
        merged: true,
        cleaned: true,
        ..WorktreeLine::default()
    };
    assert_eq!(merged.outcome(), "merged, worktree cleaned");
    let kept = WorktreeLine {
        path: "/tmp/wt".to_owned(),
        ..WorktreeLine::default()
    };
    assert_eq!(kept.outcome(), "not merged, kept at /tmp/wt");
    let failed = WorktreeLine {
        error: Some("conflict".to_owned()),
        ..WorktreeLine::default()
    };
    assert_eq!(failed.outcome(), "merge failed: conflict");
}

#[test]
fn report_lines_are_clipped_to_the_width() {
    let report = DeliveryReport {
        verdict: Verdict::Verified,
        changed_files: vec!["a/very/long/path/that/overflows/a/narrow/panel.rs".to_owned()],
        reported_files: Vec::new(),
        reviewer: Some(ReviewerLine {
            pass: true,
            evidence: "x".repeat(200),
            visual: "verified".to_owned(),
        }),
        ..DeliveryReport::default()
    };
    for line in report.lines(40) {
        assert!(
            pir_builtin_mode::panel::clip_width(&line) <= 40,
            "row overflows: {line:?}"
        );
    }
}

#[test]
fn a_report_line_summarizes_the_verdict_and_file_count() {
    let line = pir_builtin_mode::report::report_line(&DeliveryReport {
        verdict: Verdict::Unverified,
        changed_files: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
        reported_files: Vec::new(),
        reason: Some("no reviewer PASS".to_owned()),
        ..DeliveryReport::default()
    });
    assert_eq!(line.verdict, "unverified");
    assert_eq!(
        line.summary(),
        "Last delivery: UNVERIFIED · 2 files · no reviewer PASS · /foreman report"
    );
}

#[test]
fn aggregate_only_worker_usage_does_not_charge_main_for_worker_turns_or_cost() {
    // No worker rows survived (a process worker exited before the board
    // reported), only the aggregate. `Main:` must not absorb the workers'
    // turns and cost by subtracting zero.
    let report = DeliveryReport {
        verdict: Verdict::Verified,
        workers: Vec::new(),
        usage: UsageLine {
            main_tokens: 1_000,
            worker_tokens: 5_000,
            turns: 3,
            cost: 0.10,
            ..UsageLine::default()
        },
        ..DeliveryReport::default()
    };
    let text = report.render();
    assert!(text.contains("Workers: 5.0k tok"), "{text}");
    let main_line = text
        .lines()
        .find(|line| line.starts_with("Main: "))
        .expect("Main line");
    assert_eq!(main_line, "Main: 1.0k tok", "{text}");
}
