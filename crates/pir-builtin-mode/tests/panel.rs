//! The foreman/plan band and panel are pure text shapes: pinned here so a
//! change to the segment order or the width budget is visible in a diff, not at
//! a user's terminal.
//!
//! The band speaks the dock's language (`Foreman · delegating · ctrl+shift+m`,
//! like `Todos · 1/2 completed · ctrl+shift+t`), not the footer's: `MODE:` and
//! `PHASE:` stay in the footer cells the host already publishes, and repeating
//! them one row above is what made the band look bolted on. These tests pin
//! that split as much as the wording.
//!
//! The tests live in `tests/` rather than an inline module because the
//! `source_hygiene` gate forbids `#[cfg(test)]` under `src/`.

use pir_builtin_mode::panel::{
    clip, panel_lines, status_band, ForemanSnapshot, LaneLine, PlanTaskLine, PlanView,
};
use pir_builtin_mode::{
    ApprovalMode, ApprovalRecord, ModeId, ModeSettings, Phase, PlanTaskStatus, RouterMode,
};

fn snapshot() -> ForemanSnapshot {
    ForemanSnapshot {
        mode: Some(ModeId::new("foreman")),
        phase: Some(Phase::Delegating),
        settings: ModeSettings::default(),
        pending: Vec::new(),
        lane: None,
        checks: Vec::new(),
        check_source: None,
        worker_generation: 0,
        review_passed: false,
        accepts_plans: false,
        plan: None,
    }
}

#[test]
fn a_normal_snapshot_has_no_band() {
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::normal());
    assert_eq!(status_band(&snapshot, 120), None);
    assert!(!snapshot.is_active());
}

#[test]
fn the_band_names_the_mode_and_its_activity() {
    let band = status_band(&snapshot(), 200).unwrap_or_default();
    assert!(band.starts_with("Foreman · delegating"), "{band}");
    // The footer cells already carry `MODE:`/`PHASE:`; the band must not.
    assert!(!band.contains("MODE:"), "{band}");
    assert!(!band.contains("PHASE:"), "{band}");
    assert!(band.contains("ctrl+shift+m"), "{band}");
}

#[test]
fn the_default_settings_stay_out_of_the_band() {
    // A row that recites `worktree=off router=inline approvals=auto` spends
    // its one line on a configuration the user already chose.
    let band = status_band(&snapshot(), 200).unwrap_or_default();
    assert!(!band.contains("worktree"), "{band}");
    assert!(!band.contains("router="), "{band}");
    assert!(!band.contains("approvals="), "{band}");
}

#[test]
fn the_band_names_the_action_not_the_count() {
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "abc".to_owned(),
        "call-1".to_owned(),
        "delegate a worker".to_owned(),
    ));
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("/approvals"), "{band}");
    // The number lives in the footer's `APPROVALS:` cell.
    assert!(!band.contains("1 pending"), "{band}");
}

#[test]
fn the_band_names_the_reviewer_gate_once_a_worker_ran() {
    let mut snapshot = snapshot();
    snapshot.worker_generation = 2;
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("review pending"), "{band}");

    snapshot.review_passed = true;
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("review passed"), "{band}");
}

#[test]
fn the_panel_lists_workers_and_plans_separately() {
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call-1".to_owned(),
        "delegate a worker".to_owned(),
    ));
    snapshot.pending.push(ApprovalRecord::plan(
        "p1".to_owned(),
        "call-2".to_owned(),
        "submit a plan".to_owned(),
        "the plan body".to_owned(),
    ));
    let lines = panel_lines(&snapshot, 400);
    let joined = lines.join("\n");
    assert!(joined.contains("2 pending (1 worker, 1 plan)"), "{joined}");
    assert!(joined.contains("◆ worker w1"), "{joined}");
    assert!(joined.contains("◆ plan p1"), "{joined}");
}

#[test]
fn the_panel_says_so_when_the_queue_is_empty() {
    let lines = panel_lines(&snapshot(), 200);
    assert!(lines.iter().any(|line| line.contains("none pending")));
}

#[test]
fn the_panel_opens_with_what_is_happening() {
    // The header names the surface like `Todos · …` does, and the `Now:` row
    // answers the question the user opened the panel with. Settings are the
    // reference section at the bottom, not the headline.
    let lines = panel_lines(&snapshot(), 200);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("Mode panel · Foreman · delegating")
    );
    let joined = lines.join("\n");
    assert!(joined.contains("Now: delegating to workers"), "{joined}");
    let now = lines.iter().position(|line| line.starts_with("Now:"));
    let settings = lines.iter().position(|line| line.starts_with("Settings:"));
    assert!(now < settings, "Now must come before Settings: {lines:?}");
}

#[test]
fn an_inactive_panel_points_at_the_mode_command() {
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::normal());
    let lines = panel_lines(&snapshot, 200);
    // It must name `/mode`, but no concrete label: which modes exist is
    // whatever the loaded plugins define, so a fixed list would be wrong on a
    // host that loaded only one (or a third-party mode).
    assert!(
        lines.iter().any(|line| line.contains("/mode <label>")),
        "{lines:?}"
    );
    for label in ["foreman", "plan"] {
        assert!(
            !lines.iter().any(|line| line.contains(label)),
            "the inactive panel must not name `{label}`: {lines:?}"
        );
    }
}

#[test]
fn clip_counts_display_columns_not_bytes() {
    // Four full-width characters are eight columns: a width-6 clip must
    // cut before them rather than emit a half character.
    let clipped = clip("中文任务列表", 6);
    assert!(clipped.ends_with('…'), "{clipped}");
    assert!(clipped.chars().count() <= 3, "{clipped}");
}

#[test]
fn clip_leaves_a_short_line_untouched() {
    assert_eq!(clip("Foreman · delegating", 40), "Foreman · delegating");
}

#[test]
fn clip_does_not_cut_a_line_that_fits_exactly() {
    // Reserving the ellipsis column unconditionally made `abcde` render as
    // `abcd…` at width 5, so every full-width row lost its last column.
    assert_eq!(clip("abcde", 5), "abcde");
    // One column too narrow is still cut, with the ellipsis.
    assert_eq!(clip("abcdef", 5), "abcd…");
}

#[test]
fn a_narrow_band_still_names_the_mode_and_stays_inside_the_width() {
    let band = status_band(&snapshot(), 40).unwrap_or_default();
    assert!(band.starts_with("Foreman"), "{band}");
    assert!(
        band.chars().count() <= 40,
        "the band must fit the terminal: {band:?}"
    );
}

#[test]
fn a_medium_width_band_drops_the_settings_before_the_mode() {
    // 30 columns fits `Foreman · delegating` but not the non-default settings;
    // the mode must survive and the settings may go.
    let mut snapshot = snapshot();
    snapshot.settings.router = RouterMode::Process;
    let band = status_band(&snapshot, 30).unwrap_or_default();
    assert!(band.starts_with("Foreman"), "{band}");
    assert!(!band.contains("router="), "{band}");
}

#[test]
fn a_narrow_band_keeps_the_mode_and_the_key_hint() {
    // At 24 columns the hint cannot fit beside the activity, but the mode is
    // the first segment and survives the final clip.
    let band = status_band(&snapshot(), 24).unwrap_or_default();
    assert!(band.starts_with("Foreman"), "{band}");
    assert!(band.chars().count() <= 24, "{band}");
    // The name promises the hint survives, and `clip` truncates from the tail:
    // a row that only fits because the hint was cut is not a row that kept it.
    assert!(band.contains("ctrl+shift"), "{band}");
}

#[test]
fn a_band_never_overflows_because_the_hint_was_left_out_of_the_fit_check() {
    // The fit loop measured the optional segments without the hint that is
    // appended afterwards, so a row that "fit" was really 12 columns over and
    // `clip` cut the tail — the hint and, at narrow widths, the activity.
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call-1".to_owned(),
        "delegate a worker".to_owned(),
    ));
    for width in 24..=200 {
        let Some(band) = status_band(&snapshot, width) else {
            panic!("a foreman snapshot must always render a band");
        };
        let rendered = band.chars().count();
        assert!(
            rendered <= width,
            "width {width}: band is {rendered} columns: {band:?}"
        );
        assert!(band.starts_with("Foreman"), "width {width}: {band:?}");
        assert!(
            band.contains("ctrl+shift"),
            "width {width}: the hint was dropped: {band:?}"
        );
    }
}

#[test]
fn a_wide_band_keeps_every_segment() {
    let mut snapshot = snapshot();
    snapshot.settings.worktree = true;
    snapshot.settings.router = RouterMode::Process;
    snapshot.settings.approvals = ApprovalMode::Manual;
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("worktree"), "{band}");
    assert!(band.contains("router=process"), "{band}");
    assert!(band.contains("approvals=manual"), "{band}");
    assert!(band.contains("ctrl+shift+m"), "{band}");
}

#[test]
fn every_panel_row_fits_a_narrow_terminal() {
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "a-very-long-approval-id".to_owned(),
        "call".to_owned(),
        "a worker task with a long summary that would overflow a narrow panel".to_owned(),
    ));
    for line in panel_lines(&snapshot, 40) {
        assert!(
            line.chars().count() <= 40,
            "row overflows the width: {line:?}"
        );
    }
}

fn plan_snapshot() -> ForemanSnapshot {
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::new("plan"));
    snapshot.phase = Some(Phase::Planning);
    snapshot.accepts_plans = true;
    snapshot.plan = Some(PlanView {
        path: "/tmp/session.jsonl.plan.json".to_owned(),
        tasks: vec![
            PlanTaskLine {
                id: 1,
                subject: "split the mode plugin".to_owned(),
                status: PlanTaskStatus::Done.label().to_owned(),
            },
            PlanTaskLine {
                id: 2,
                subject: "give plan its own panel".to_owned(),
                status: PlanTaskStatus::Pending.label().to_owned(),
            },
        ],
        submitted: true,
        approval: None,
        // `awaiting` and `decision` are the journal's answers, which the host
        // passes in. The sidecar's approval id is written at submission and
        // cannot say whether anyone decided.
        awaiting: true,
        decision: None,
        verification: vec!["cargo test".to_owned()],
    });
    // The queue record is what a user decides; the host derives `awaiting`
    // from exactly this.
    snapshot.pending.push(ApprovalRecord::plan(
        "p1".to_owned(),
        "call-2".to_owned(),
        "submit a plan".to_owned(),
        "the plan body".to_owned(),
    ));
    snapshot
}

#[test]
fn the_plan_band_counts_steps_and_checks() {
    let band = status_band(&plan_snapshot(), 300).unwrap_or_default();
    assert!(band.starts_with("Plan · planning"), "{band}");
    assert!(band.contains("1/2 steps"), "{band}");
    assert!(band.contains("awaiting approval"), "{band}");
    // A plan's acceptance commands and the declared checks are one source of
    // truth, so they share one segment instead of two counts.
    assert!(band.contains("1 check (plan)"), "{band}");
    assert!(!band.contains("verification="), "{band}");
}

#[test]
fn the_plan_band_points_at_its_own_panel() {
    // The band advertised the foreman panel in plan mode, which opens the
    // wrong surface.
    let band = status_band(&plan_snapshot(), 300).unwrap_or_default();
    assert!(band.contains("ctrl+shift+n"), "{band}");
    assert!(!band.contains("ctrl+shift+m"), "{band}");
}

#[test]
fn the_plan_band_does_not_repeat_an_approval_it_already_named() {
    // `awaiting approval` and `/approvals` name the same decision; a band that
    // says both spends its row saying one thing twice. `plan_snapshot` already
    // queues that decision.
    let band = status_band(&plan_snapshot(), 300).unwrap_or_default();
    assert!(band.contains("awaiting approval"), "{band}");
    assert!(!band.contains("/approvals"), "{band}");
}

#[test]
fn a_second_decision_still_gets_its_action() {
    // With a plan *and* a worker queued, `awaiting approval` describes the
    // plan only; suppressing `/approvals` on that basis hid the worker
    // decision entirely.
    let mut snapshot = plan_snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call-3".to_owned(),
        "delegate a worker".to_owned(),
    ));
    let band = status_band(&snapshot, 300).unwrap_or_default();
    assert!(band.contains("awaiting approval"), "{band}");
    assert!(band.contains("/approvals"), "{band}");
}

#[test]
fn a_decided_plan_stops_awaiting_and_names_no_action() {
    // The sidecar keeps the approval *id* after the decision, so a band that
    // keyed `awaiting approval` off `approval.is_none()` kept saying it after
    // the user decided. `awaiting` is the host's journal-derived answer, so
    // clearing it is what a decision looks like here.
    let mut snapshot = plan_snapshot();
    snapshot.pending.clear();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.awaiting = false;
        plan.approval = Some("p1".to_owned());
    }
    let band = status_band(&snapshot, 300).unwrap_or_default();
    assert!(!band.contains("awaiting approval"), "{band}");
    assert!(!band.contains("/approvals"), "{band}");
    assert!(band.contains("1/2 steps"), "{band}");
}

#[test]
fn the_plan_panel_names_an_approval_as_approved() {
    // An approval has to be *reported as approved*; the sidecar's id alone is
    // not evidence, so `decision` carries the journal's verdict.
    let mut snapshot = plan_snapshot();
    snapshot.pending.clear();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.awaiting = false;
        plan.approval = Some("p1".to_owned());
        plan.decision = Some("approved".to_owned());
    }
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(!joined.contains("awaiting approval"), "{joined}");
    assert!(
        joined.contains("Plan · 1/2 steps · approved p1"),
        "{joined}"
    );
}

#[test]
fn a_denied_plan_is_never_reported_as_approved() {
    // `write_plan_file` records the id at *submission* and a deny only clears
    // the in-memory submission, so the sidecar keeps `approval: p1` after a
    // rejection. Reading "id present, nothing queued" as approval printed
    // `approval p1` for a plan the user denied.
    let mut snapshot = plan_snapshot();
    snapshot.pending.clear();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.awaiting = false;
        plan.approval = Some("p1".to_owned());
        plan.decision = Some("denied".to_owned());
    }
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(!joined.contains("awaiting approval"), "{joined}");
    assert!(joined.contains("Plan · 1/2 steps · denied p1"), "{joined}");
    // The exact shape the bug produced must not appear.
    assert!(!joined.contains("approval p1"), "{joined}");
}

#[test]
fn an_idle_panel_keeps_the_mode_setup_it_was_configured_with() {
    // A finished turn drops the foreman phase to `Idle`. The lane/workers/
    // checks rows describe the mode's setup, not the phase, and the band still
    // prints them; gating them on the phase sentence made the two surfaces
    // disagree and printed two blank rows in a row.
    let mut snapshot = snapshot();
    snapshot.phase = Some(Phase::Idle);
    snapshot.lane = Some(LaneLine {
        size: "large".to_owned(),
        reason: "two failing checks".to_owned(),
    });
    snapshot.worker_generation = 2;
    snapshot.checks = vec!["cargo test".to_owned()];
    snapshot.check_source = Some("flag".to_owned());
    let lines = panel_lines(&snapshot, 100);
    let joined = lines.join("\n");
    assert!(!joined.contains("Now:"), "idle has no sentence: {joined}");
    assert!(joined.contains("lane: large"), "{joined}");
    assert!(joined.contains("round 2"), "{joined}");
    // The panel prints the checks' count and source; the commands themselves
    // are the plan section's job.
    assert!(joined.contains("checks: 1 (flag)"), "{joined}");
    // And the band still shows the same facts.
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("lane large"), "{band}");
    assert!(band.contains("1 check (flag)"), "{band}");
    // An unrecognized source falls back to the same word on both surfaces.
    // The old panel row said `1 declared (none)` — it contradicted itself,
    // because the checks are present and only their producer is unknown.
    snapshot.check_source = Some("something-from-a-newer-build".to_owned());
    let joined = panel_lines(&snapshot, 100).join("\n");
    assert!(joined.contains("checks: 1 (declared)"), "{joined}");
    assert!(!joined.contains("(none)"), "{joined}");
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("1 check (declared)"), "{band}");
    // No two consecutive blank rows anywhere.
    assert!(
        !lines
            .windows(2)
            .any(|pair| pair[0].is_empty() && pair[1].is_empty()),
        "double blank row: {lines:?}"
    );
}

#[test]
fn an_approval_that_passed_reports_the_review_once() {
    // `verified` is the activity *and* the verdict; adding `review passed`
    // beside it said the same thing twice on one row.
    let mut snapshot = snapshot();
    snapshot.phase = Some(Phase::Verified);
    snapshot.worker_generation = 1;
    snapshot.review_passed = true;
    let band = status_band(&snapshot, 300).unwrap_or_default();
    assert!(band.contains("verified"), "{band}");
    assert!(!band.contains("review passed"), "{band}");
}

#[test]
fn the_plan_panel_lists_steps_and_the_sidecar_path() {
    let joined = panel_lines(&plan_snapshot(), 400).join("\n");
    assert!(joined.contains("Mode panel · Plan · planning"), "{joined}");
    assert!(
        joined.contains("Plan · 1/2 steps · awaiting approval"),
        "{joined}"
    );
    assert!(
        joined.contains("file: /tmp/session.jsonl.plan.json"),
        "{joined}"
    );
    assert!(joined.contains("✓ 1. split the mode plugin"), "{joined}");
    assert!(joined.contains("○ 2. give plan its own panel"), "{joined}");
    assert!(joined.contains("$ cargo test"), "{joined}");
}

#[test]
fn a_plan_without_a_submission_says_how_to_make_one() {
    let mut snapshot = plan_snapshot();
    snapshot.plan = Some(PlanView {
        path: "/tmp/x.plan.json".to_owned(),
        submitted: false,
        ..PlanView::default()
    });
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(joined.contains("none submitted"), "{joined}");
    assert!(joined.contains("submit_plan"), "{joined}");
}

#[test]
fn a_foreman_snapshot_has_no_plan_section() {
    let joined = panel_lines(&snapshot(), 400).join("\n");
    assert!(!joined.contains("steps"), "{joined}");
    assert!(!joined.contains("acceptance:"), "{joined}");
}

#[test]
fn a_plugin_defined_mode_gets_a_capitalised_name() {
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::new("audit"));
    let band = status_band(&snapshot, 200).unwrap_or_default();
    assert!(band.starts_with("Audit"), "{band}");
    // The footer keeps the shouting, upper-cased form.
    assert_eq!(snapshot.mode_label().as_deref(), Some("AUDIT"));
    assert_eq!(snapshot.display_name().as_deref(), Some("Audit"));
}

#[test]
fn an_acronym_label_is_not_shouted_by_the_dock() {
    // The dock capitalises the first character only; turning `ci` into `CI`
    // is the footer's job.
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::new("ci"));
    assert_eq!(snapshot.display_name().as_deref(), Some("Ci"));
    assert_eq!(snapshot.mode_label().as_deref(), Some("CI"));
}

#[test]
fn every_plan_row_fits_a_narrow_terminal() {
    let mut snapshot = plan_snapshot();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.tasks[0].subject =
            "a step description long enough to overflow a narrow panel row".to_owned();
    }
    for line in panel_lines(&snapshot, 40) {
        assert!(
            line.chars().count() <= 40,
            "row overflows the width: {line:?}"
        );
    }
}
