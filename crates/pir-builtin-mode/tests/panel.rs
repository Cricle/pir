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
    clip, normal_band, panel_lines, status_band, ForemanSnapshot, LaneLine, PlanTaskLine, PlanView,
    TodoLine,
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
        todo: None,
        running_tool: None,
        lane: None,
        checks: Vec::new(),
        check_source: None,
        worker_generation: 0,
        review_passed: false,
        accepts_plans: false,
        contract: false,
        plan: None,
        workers: Vec::new(),
        usage: Default::default(),
        report: None,
        delegates: true,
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
            pir_builtin_mode::panel::clip_width(&line) <= 40,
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
        body: "Add the panel and keep the sidecar in sync.".to_owned(),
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
fn a_mode_band_carries_the_todo_counts() {
    // The band is the one surface that stays put across `/mode` switches. A
    // foreman that recorded its checklist must keep `todos x/y` visible while
    // it delegates, not just after returning to normal.
    let mut snapshot = plan_snapshot();
    snapshot.todo = Some(TodoLine {
        done: 1,
        total: 3,
        in_progress: 1,
    });
    let band = status_band(&snapshot, 300).unwrap_or_default();
    assert!(band.contains("todos 1/3"), "{band}");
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
            pir_builtin_mode::panel::clip_width(&line) <= 40,
            "row overflows the width: {line:?}"
        );
    }
}

#[test]
fn the_plan_panel_shows_the_plan_prose_before_the_checklist() {
    // The steps are the index; the prose says *how* and *why*. A reviewer who
    // cannot see it is approving a summary, so the body is rendered and it
    // comes before the steps.
    let joined = panel_lines(&plan_snapshot(), 400).join("\n");
    assert!(
        joined.contains("Add the panel and keep the sidecar in sync."),
        "{joined}"
    );
    let body_at = joined.find("Add the panel").expect("body row");
    let steps_at = joined.find("1. split the mode plugin").expect("step row");
    assert!(
        body_at < steps_at,
        "body must precede the checklist: {joined}"
    );
}

#[test]
fn an_in_progress_step_gets_its_own_glyph() {
    let mut snapshot = plan_snapshot();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.tasks[1].status = PlanTaskStatus::InProgress.label().to_owned();
    }
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(joined.contains("◐ 2. give plan its own panel"), "{joined}");
}

#[test]
fn a_plan_with_no_steps_says_it_is_incomplete() {
    let mut snapshot = plan_snapshot();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.tasks.clear();
    }
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(joined.contains("the plan is incomplete"), "{joined}");
}

#[test]
fn a_long_plan_body_is_capped_with_an_ellipsis() {
    // One runaway plan must not push the checklist and acceptance rows out of
    // the panel; the cap's last row says the body was truncated.
    let mut snapshot = plan_snapshot();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.body = (0..200)
            .map(|index| format!("line {index} of a very long plan"))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let lines = panel_lines(&snapshot, 80);
    let joined = lines.join("\n");
    assert!(joined.contains('…'), "a truncated body says so: {joined}");
    assert!(joined.contains("1. split the mode plugin"), "{joined}");
}

#[test]
fn an_approved_plan_keeps_its_band_while_it_executes() {
    // Approval leaves plan mode, so `mode` is normal. The checklist is the
    // running work and must stay visible; the band names the surface `Plan`
    // without claiming the session is in plan mode.
    let mut snapshot = plan_snapshot();
    snapshot.mode = Some(ModeId::normal());
    snapshot.phase = Some(Phase::Idle);
    snapshot.contract = true;
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.awaiting = false;
        plan.approval = Some("p1".to_owned());
        plan.decision = Some("approved".to_owned());
    }
    assert!(
        snapshot.is_active(),
        "an armed contract is an active surface"
    );
    let band = status_band(&snapshot, 300).unwrap_or_default();
    assert!(band.starts_with("Plan"), "{band}");
    assert!(band.contains("1/2 steps"), "{band}");
    assert!(band.contains("ctrl+shift+n"), "{band}");
    // Not `planning`: the plan mode itself is over.
    assert!(!band.contains("planning"), "{band}");
}

#[test]
fn a_declared_check_contract_shows_no_plan_surface() {
    // `--check` arms an ExecutionContract with an empty plan. That is not a
    // plan run: no Plan band, no plan section.
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::normal());
    snapshot.contract = false;
    snapshot.accepts_plans = false;
    assert!(!snapshot.is_active());
    assert_eq!(status_band(&snapshot, 300), None);
}

#[test]
fn a_completed_plan_says_so_instead_of_approved() {
    // `approved` describes a decision, not an outcome. Once verification has
    // passed and the contract retired, the plan's own status row must say so;
    // otherwise a finished plan was indistinguishable from one still running.
    let mut snapshot = plan_snapshot();
    snapshot.pending.clear();
    if let Some(plan) = snapshot.plan.as_mut() {
        plan.awaiting = false;
        plan.approval = Some("p1".to_owned());
        plan.decision = Some("completed".to_owned());
    }
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(
        joined.contains("Plan · 1/2 steps · completed (verified) p1"),
        "{joined}"
    );
    assert!(!joined.contains("approved p1"), "{joined}");
}

// ---------------------------------------------------------------------------
// Normal session band + session panel
// ---------------------------------------------------------------------------

fn normal_snapshot() -> ForemanSnapshot {
    let mut snapshot = snapshot();
    snapshot.mode = Some(ModeId::normal());
    snapshot.phase = None;
    snapshot.delegates = false;
    snapshot
}

#[test]
fn a_plain_normal_session_grows_no_band() {
    // The baseline must stay one row shorter: an idle normal session has
    // nothing the band could say, so it paints nothing at all.
    let snapshot = normal_snapshot();
    assert!(!snapshot.normal_has_content());
    assert_eq!(normal_band(&snapshot, 120), None);
}

#[test]
fn declared_checks_put_a_segment_in_the_normal_band() {
    let mut snapshot = normal_snapshot();
    snapshot.checks = vec!["test -f gate.txt".to_owned()];
    snapshot.check_source = Some("flag".to_owned());
    assert!(snapshot.normal_has_content());
    let band = normal_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("1 check (flag)"), "{band}");
    assert!(band.ends_with("ctrl+shift+m"), "{band}");
    assert!(!band.contains("Foreman"), "{band}");
    assert!(!band.contains("MODE:"), "{band}");
}

#[test]
fn plan_progress_outranks_the_other_normal_segments() {
    // An approved plan executing in normal mode is the running work; the band
    // leads with its step count and still names the todo progress below it.
    let mut snapshot = normal_snapshot();
    snapshot.contract = true;
    snapshot.plan = Some(PlanView {
        path: String::new(),
        body: String::new(),
        tasks: vec![
            PlanTaskLine {
                id: 1,
                subject: "one".to_owned(),
                status: PlanTaskStatus::Done.label().to_owned(),
            },
            PlanTaskLine {
                id: 2,
                subject: "two".to_owned(),
                status: PlanTaskStatus::Pending.label().to_owned(),
            },
        ],
        submitted: true,
        approval: Some("p1".to_owned()),
        awaiting: false,
        decision: Some("approved".to_owned()),
        verification: Vec::new(),
    });
    snapshot.todo = Some(TodoLine {
        done: 1,
        total: 3,
        in_progress: 1,
    });
    snapshot.running_tool = Some("bash".to_owned());
    let band = normal_band(&snapshot, 300).unwrap_or_default();
    assert!(band.starts_with("1/2 steps"), "{band}");
    assert!(band.contains("todos 1/3"), "{band}");
    assert!(band.contains("running bash"), "{band}");
    // An executing plan surface keeps the plan panel's chord: the checklist
    // the user wants to reread is there, not in the session panel.
    assert!(band.ends_with("ctrl+shift+n"), "{band}");
}

#[test]
fn an_executing_plan_merges_its_checks_into_one_segment() {
    // After approval the session runs in Normal under the contract, so
    // `normal_band` (not `status_band`) paints the row. The plan's own
    // acceptance commands must keep their one `(plan)` segment and share it
    // with the `x/y steps` progress; a declared `--check` never adds a second
    // count beside it.
    let mut snapshot = normal_snapshot();
    snapshot.checks = vec!["test -f flag.txt".to_owned()];
    snapshot.check_source = Some("flag".to_owned());
    snapshot.plan = Some(PlanView {
        path: String::new(),
        body: String::new(),
        tasks: vec![PlanTaskLine {
            id: 1,
            subject: "one".to_owned(),
            status: PlanTaskStatus::Pending.label().to_owned(),
        }],
        submitted: true,
        approval: Some("p1".to_owned()),
        awaiting: false,
        decision: Some("approved".to_owned()),
        verification: vec!["test -f combo.txt".to_owned()],
    });
    let band = normal_band(&snapshot, 300).unwrap_or_default();
    assert!(band.contains("0/1 steps"), "{band}");
    assert!(band.contains("1 check (plan)"), "{band}");
    assert!(!band.contains("1 check (flag)"), "{band}");
    assert_eq!(band.matches("check").count(), 1, "{band}");
}

#[test]
fn a_narrow_normal_band_drops_segments_but_keeps_the_hint() {
    // A narrow terminal must not clip the row mid-segment: low-priority
    // segments drop out and the key hint survives.
    let mut snapshot = normal_snapshot();
    snapshot.checks = vec!["cargo test --all".to_owned()];
    snapshot.todo = Some(TodoLine {
        done: 1,
        total: 4,
        in_progress: 0,
    });
    snapshot.running_tool = Some("bash".to_owned());
    let band = normal_band(&snapshot, 34).unwrap_or_default();
    assert!(band.ends_with("ctrl+shift+m"), "{band}");
    assert!(!band.contains("todos"), "{band}");
    assert!(!band.contains("running"), "{band}");
}

#[test]
fn a_small_lane_stays_out_of_the_normal_band() {
    // Every auto-sized session lands in `small`; reciting that would be pure
    // noise. A medium/large lane is a real statement and does show.
    let mut snapshot = normal_snapshot();
    snapshot.lane = Some(LaneLine {
        size: "small".to_owned(),
        reason: "single file".to_owned(),
    });
    assert!(!snapshot.normal_has_content());
    assert_eq!(normal_band(&snapshot, 200), None);
    snapshot.lane = Some(LaneLine {
        size: "large".to_owned(),
        reason: "cross-cutting".to_owned(),
    });
    let band = normal_band(&snapshot, 200).unwrap_or_default();
    assert!(band.contains("lane large"), "{band}");
}

#[test]
fn the_normal_session_panel_reports_the_hidden_facts() {
    let mut snapshot = normal_snapshot();
    snapshot.checks = vec!["test -f gate.txt".to_owned()];
    snapshot.check_source = Some("flag".to_owned());
    snapshot.todo = Some(TodoLine {
        done: 1,
        total: 2,
        in_progress: 1,
    });
    let joined = panel_lines(&snapshot, 200).join("\n");
    assert!(joined.contains("Session · normal mode"), "{joined}");
    assert!(joined.contains("checks: 1 (flag)"), "{joined}");
    assert!(joined.contains("$ test -f gate.txt"), "{joined}");
    assert!(
        joined.contains("todos: 1/2 done · 1 in progress"),
        "{joined}"
    );
    assert!(joined.contains("Approvals: none pending."), "{joined}");
    assert!(joined.contains("/mode"), "{joined}");
}

/// An armed contract whose sidecar disappeared still executes, and the band's
/// hint must still name the PLAN panel (`ctrl+shift+n`). `plan.submitted`
/// alone left `plan` as `None` in that state and sent the chord to the session
/// panel — a surface that does not show what was approved.
#[test]
fn a_contract_without_a_sidecar_still_points_at_the_plan_panel() {
    let mut snapshot = normal_snapshot();
    snapshot.contract = true;
    snapshot.plan = None;
    snapshot.checks = vec!["cargo test".to_owned()];
    snapshot.check_source = Some("plan".to_owned());
    let line = normal_band(&snapshot, 160).expect("a contract grows the band");
    assert!(line.ends_with("ctrl+shift+n"), "{line}");
    assert!(!line.contains("ctrl+shift+m"), "{line}");
}

// ---------------------------------------------------------------------------
// Live worker rows, usage, action banner and last delivery
// ---------------------------------------------------------------------------

fn worker_line(agent: &str, state: &str, tokens: u64) -> pir_builtin_mode::panel::WorkerLine {
    pir_builtin_mode::panel::WorkerLine {
        agent: agent.to_owned(),
        task: "write the file".to_owned(),
        state: state.to_owned(),
        elapsed_ms: 12_300,
        turns: 3,
        tokens,
        input: tokens / 2,
        output: tokens / 4,
        cache_read: tokens / 4,
        cost: 0.02,
        last: "edited src/a.rs".to_owned(),
        ..Default::default()
    }
}

#[test]
fn the_panel_lists_workers_with_what_they_are_doing() {
    let mut snapshot = snapshot();
    snapshot.workers = vec![
        worker_line("worker", "running", 4_200),
        worker_line("reviewer", "done", 1_800),
    ];
    snapshot.usage.worker_tokens = 6_000;
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(
        joined.contains("Workers: 2 total (1 running · 1 done)"),
        "{joined}"
    );
    assert!(
        joined.contains(
            "◐ worker · write the file · running · 12.3s · 3 turns · 4.2k tok · edited src/a.rs"
        ),
        "{joined}"
    );
    assert!(
        joined.contains("✓ reviewer · write the file · done · 12.3s · 3 turns · 1.8k tok"),
        "{joined}"
    );
    // The band carries the same pulse in its compressed vocabulary.
    let band = status_band(&snapshot, 400).unwrap_or_default();
    assert!(band.contains("workers 1 running · 1 done"), "{band}");
    assert!(band.contains("6.0k tok"), "{band}");
}

#[test]
fn the_worker_list_is_capped_to_the_newest_rows() {
    let mut snapshot = snapshot();
    // Distinguishable tasks: with 11 runs the cap must keep the NEWEST eight
    // (the activity board appends), not the oldest.
    snapshot.workers = (0..11)
        .map(|index| {
            let mut worker = worker_line("worker", "done", 100 * (index + 1));
            worker.task = format!("task {index}");
            worker
        })
        .collect();
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(joined.contains("… +3 more"), "{joined}");
    assert_eq!(joined.matches("✓ worker").count(), 8, "{joined}");
    assert!(joined.contains("task 10"), "{joined}");
    assert!(!joined.contains("task 0 ·"), "{joined}");
}

#[test]
fn the_usage_line_splits_main_and_workers_and_shows_cache_context() {
    use pir_builtin_mode::panel::UsageLine;
    let mut snapshot = snapshot();
    snapshot.usage = UsageLine {
        main_tokens: 42_000,
        worker_tokens: 86_000,
        input: 60_000,
        output: 12_000,
        cache_read: 56_000,
        // Large enough that including cache_write in the denominator changes
        // the rounded answer (46% vs 48%): pins the denominator definition.
        cache_write: 5_000,
        cost: 0.42,
        turns: 7,
        context_tokens: Some(34_000),
        context_window: Some(100_000),
    };
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(
        joined.contains(
            "Usage: 128k tok (main 42k · workers 86k · cache 46% · 7 turns · $0.42) · context 34%"
        ),
        "{joined}"
    );
    let band = status_band(&snapshot, 400).unwrap_or_default();
    assert!(band.contains("128k tok"), "{band}");
}

#[test]
fn a_pending_approval_keeps_its_band_segment_before_token_stats() {
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call".to_owned(),
        "delegate a worker".to_owned(),
    ));
    snapshot.workers = vec![worker_line("worker", "running", 123_456)];
    snapshot.usage = pir_builtin_mode::panel::UsageLine {
        main_tokens: 64_000,
        worker_tokens: 64_000,
        ..Default::default()
    };
    // A mid-width row fits mode + workers + `/approvals` but not the token
    // stat: the action must survive, the number may fall off.
    let band = status_band(&snapshot, 72).unwrap_or_default();
    assert!(band.contains("/approvals"), "{band}");
    assert!(!band.contains("128k tok"), "{band}");
}

#[test]
fn the_action_banner_names_the_next_step_for_each_state() {
    // A pending approval leads: approve/deny/feedback.
    let mut pending = snapshot();
    pending.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call".to_owned(),
        "delegate a worker".to_owned(),
    ));
    let joined = panel_lines(&pending, 400).join("\n");
    assert!(
        joined.contains("Action needed: 1 approval waiting — decide with /approvals"),
        "{joined}"
    );

    // Interactive panel: same banner, with the keys.
    let interactive =
        pir_builtin_mode::panel::panel_lines_with_selection(&pending, 400, Some(0)).join("\n");
    assert!(
        interactive.contains(
            "Action needed: 1 approval waiting — a approve · d deny · r deny with feedback"
        ),
        "{interactive}"
    );

    // Verified WITH a report: done, report ready.
    let mut verified = snapshot();
    verified.phase = Some(Phase::Verified);
    verified.report = Some(pir_builtin_mode::panel::ReportLine {
        verdict: "verified".to_owned(),
        changed_files: vec!["src/a.rs".to_owned()],
        reason: None,
    });
    let joined = panel_lines(&verified, 400).join("\n");
    assert!(
        joined.contains("Done — delivery report ready (/foreman report)"),
        "{joined}"
    );

    // Verified without one (an approved plan's contract completes in Normal
    // mode): do not promise `/foreman report` has something.
    let mut verified_plan = normal_snapshot();
    verified_plan.phase = Some(Phase::Verified);
    verified_plan.contract = true;
    let joined = panel_lines(&verified_plan, 400).join("\n");
    assert!(joined.contains("Done — verified"), "{joined}");
    assert!(!joined.contains("delivery report ready"), "{joined}");

    // Unverified with a report: point at it for the reason.
    let mut unverified = snapshot();
    unverified.phase = Some(Phase::Unverified);
    unverified.report = Some(pir_builtin_mode::panel::ReportLine {
        verdict: "unverified".to_owned(),
        changed_files: Vec::new(),
        reason: Some("no reviewer PASS".to_owned()),
    });
    let joined = panel_lines(&unverified, 400).join("\n");
    assert!(
        joined.contains("Action needed: result UNVERIFIED"),
        "{joined}"
    );
    assert!(joined.contains("/foreman report shows why"), "{joined}");

    // Unverified without one (a Normal contract): no dangling report pointer.
    let mut unverified_contract = normal_snapshot();
    unverified_contract.phase = Some(Phase::Unverified);
    unverified_contract.contract = true;
    let joined = panel_lines(&unverified_contract, 400).join("\n");
    assert!(
        joined.contains("Action needed: result UNVERIFIED — send a new task or /mode normal"),
        "{joined}"
    );
    assert!(!joined.contains("/foreman report shows why"), "{joined}");

    // Working: no action needed.
    let joined = panel_lines(&snapshot(), 400).join("\n");
    assert!(
        joined.contains("No action needed — foreman is working"),
        "{joined}"
    );

    // Idle foreman: ready for a task.
    let mut idle = snapshot();
    idle.phase = Some(Phase::Idle);
    let joined = panel_lines(&idle, 400).join("\n");
    assert!(
        joined.contains("Ready — type a task to delegate"),
        "{joined}"
    );

    // Idle non-delegating mode: the prompt is capability-driven, not a
    // hardcoded label match.
    let mut idle_other = snapshot();
    idle_other.mode = Some(ModeId::new("audit"));
    idle_other.phase = Some(Phase::Idle);
    idle_other.delegates = false;
    let joined = panel_lines(&idle_other, 400).join("\n");
    assert!(joined.contains("Ready — type a task to start"), "{joined}");
    assert!(!joined.contains("to delegate"), "{joined}");
}

#[test]
fn the_panel_points_at_the_last_delivery_report() {
    use pir_builtin_mode::panel::ReportLine;
    let mut snapshot = snapshot();
    snapshot.report = Some(ReportLine {
        verdict: "verified".to_owned(),
        changed_files: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
        reason: None,
    });
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(
        joined.contains("Last delivery: VERIFIED · 2 files · /foreman report"),
        "{joined}"
    );
    // An unverified report's reason is shown on the row, not dead data.
    snapshot.report = Some(ReportLine {
        verdict: "unverified".to_owned(),
        changed_files: Vec::new(),
        reason: Some("reviewer FAIL — missing test\nsecond line".to_owned()),
    });
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(
        joined
            .contains("Last delivery: UNVERIFIED · reviewer FAIL — missing test · /foreman report"),
        "{joined}"
    );
    // An empty verdict still renders a sane row.
    let empty = ReportLine::default().summary();
    assert_eq!(empty, "Last delivery: UNKNOWN · /foreman report");
}

#[test]
fn every_worker_and_usage_row_fits_a_narrow_terminal() {
    let mut snapshot = snapshot();
    snapshot.workers = vec![worker_line("worker", "running", 123_456)];
    snapshot.usage = pir_builtin_mode::panel::UsageLine {
        main_tokens: 42_000,
        worker_tokens: 86_000,
        context_tokens: Some(34_000),
        context_window: Some(100_000),
        ..Default::default()
    };
    snapshot.report = Some(pir_builtin_mode::panel::ReportLine {
        verdict: "unverified".to_owned(),
        changed_files: vec!["a/very/long/path.rs".to_owned()],
        reason: Some("no reviewer PASS".to_owned()),
    });
    // A CJK task is double-width: a row that passes a char count would still
    // overflow the terminal, so the fixture exercises display columns.
    snapshot.workers[0].task = "写一个很长的中文任务描述用来测试窄终端的折行与裁剪行为".to_owned();
    snapshot.workers[0].last = "编辑了 src/很长的文件路径.rs".to_owned();
    for line in panel_lines(&snapshot, 40) {
        assert!(
            pir_builtin_mode::panel::clip_width(&line) <= 40,
            "row overflows the width: {line:?}"
        );
    }
}

#[test]
fn a_dropped_higher_priority_band_segment_is_not_replaced_by_a_lower_one() {
    // `/approvals` outranks the token stat: at a width where the action does
    // not fit, the shorter `128k tok` must not take its place.
    let mut snapshot = snapshot();
    snapshot.pending.push(ApprovalRecord::requested(
        "w1".to_owned(),
        "call".to_owned(),
        "delegate a worker".to_owned(),
    ));
    snapshot.usage = pir_builtin_mode::panel::UsageLine {
        main_tokens: 64_000,
        worker_tokens: 64_000,
        ..Default::default()
    };
    for width in 24..=90 {
        let band = status_band(&snapshot, width).unwrap_or_default();
        if band.contains("tok") && !band.contains("/approvals") {
            panic!("width {width}: token stat replaced the approval action: {band:?}");
        }
    }
}

#[test]
fn formatting_boundaries_roll_into_the_next_unit() {
    use pir_builtin_mode::panel::{format_elapsed_ms, format_percent, format_tokens};
    assert_eq!(format_elapsed_ms(59_949), "59.9s");
    assert_eq!(format_elapsed_ms(59_950), "1m00s");
    assert_eq!(format_tokens(9_999_999), "10M");
    assert_eq!(format_tokens(9_949_999), "9.9M");
    assert_eq!(format_percent(9.99), "10%");
    assert_eq!(format_percent(5.4), "5.4%");
    assert_eq!(format_percent(0.4), "0.4%");
}

#[test]
fn the_context_only_usage_line_uses_the_shared_percent_precision() {
    let mut snapshot = snapshot();
    snapshot.usage = pir_builtin_mode::panel::UsageLine {
        context_tokens: Some(5_400),
        context_window: Some(100_000),
        ..Default::default()
    };
    let joined = panel_lines(&snapshot, 400).join("\n");
    assert!(joined.contains("Usage: context 5.4%"), "{joined}");
}
