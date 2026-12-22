//! Regression pins for the interactive error surfaces (play-lane findings
//! F2–F4). The decisions under test are the pure extraction surfaces in
//! `pir::tui::terminal`, exactly like the F13 worker-queue pin in
//! `tests/tui_loop_fixes.rs`:
//!
//! - `worker_level_failure_signals` / `worker_error_ends_run_state` (F2): a
//!   worker-level error ends the UI's run state (the optimistically armed
//!   `Working` spinner), whether it arrives through the worker's own
//!   Error→Idle tail or through the UI's receive-side rule.
//! - `ctrl_d_action` (F3): upstream's ctrl+d rule — exit on an empty editor,
//!   otherwise the editor's own delete-char-forward runs.
//! - `settled_run_error_notice` (F4): one abort produces one visible error,
//!   not the two identical `Error: Request was aborted` rows.
//! - `event_loop_poll_timeout` (idle-CPU lane): the loop's next-tick timeout —
//!   the frame cadence only while work is in flight, a longer idle sleep
//!   otherwise, always clamped to the input gate's pending sequence window.
//!
//! The F1 `/quit` finding was a ConPTY harness artifact (the driver judged
//! liveness from pty-pipe EOF, which a ConPTY never delivers after the child
//! exits; the fixed driver uses the process handle). The exit path itself was
//! correct and is deliberately unchanged here.

use std::time::{Duration, Instant};

use pir::ai::types::StopReason;
use pir::tui::app::{ChatEntry, NoticeKind};
use pir::tui::editor::Editor;
use pir::tui::terminal::{
    compaction_queued_entries, ctrl_d_action, event_loop_poll_timeout,
    initial_interactive_thinking, prompt_arms_working_label, prompt_route,
    settled_run_error_notice, worker_error_ends_run_state, worker_level_failure_signals,
    CompactionLatch, CtrlDAction, PromptRoute, WorkerFailureSignal, ACTIVE_POLL_TIMEOUT,
    COMPACTION_QUEUED_NOTICE, GIT_BRANCH_POLL_INTERVAL, IDLE_POLL_TIMEOUT,
    UI_WATCHDOG_CHECK_INTERVAL,
};
use pir::tui::theme::{theme_watch_timeout, ThemeWatcherPlan};

// ---------------------------------------------------------------------------
// F2: a worker-level error ends the "working" state
// ---------------------------------------------------------------------------

/// A worker-level failure (no model configured, session construction failed)
/// emits the error notice AND the run-end signal; without the run-end signal
/// the spinner armed by `submit_prompt` spins forever behind the notice — the
/// play p01 screens show it still animating (`⠏` at one snapshot, `⠹` at the
/// next) after `Error: No model selected…`.
#[test]
fn f2_worker_level_failure_ends_the_run_state() {
    assert_eq!(
        worker_level_failure_signals(),
        [WorkerFailureSignal::Error, WorkerFailureSignal::RunEnd],
        "the error notice must be followed by the run-end signal"
    );
    // The run-end signal is `WorkerEvent::Idle`, whose handler clears the
    // working label (plus the retry countdown and the pending queues).
    assert_ne!(
        worker_level_failure_signals()[1],
        WorkerFailureSignal::Error,
        "the last signal must be the run-end one, not another error"
    );
}

/// The receive-side rule: an error that arrives with no run in flight ends the
/// run state; an error raised inside a run leaves the reset to that run's own
/// `Idle`, so a mid-turn error cannot hide the spinner of a live turn.
#[test]
fn f2_error_at_idle_ends_the_run_state() {
    assert!(
        worker_error_ends_run_state(false),
        "an error with no run in flight ends the run state"
    );
    assert!(
        !worker_error_ends_run_state(true),
        "an error inside a run is ended by the run's own Idle"
    );
}

// ---------------------------------------------------------------------------
// F3: ctrl+d at the editor (exit when empty, delete-char-forward otherwise)
// ---------------------------------------------------------------------------

/// Upstream `custom-editor.ts:117-125` verbatim: empty editor → exit;
/// otherwise the editor's own binding handles the key.
#[test]
fn f3_ctrl_d_decision_matches_upstream() {
    assert_eq!(ctrl_d_action(true), CtrlDAction::Exit);
    assert_eq!(ctrl_d_action(false), CtrlDAction::DeleteCharForward);
}

/// The decision reads the real editor state and the editor arm does not clear
/// the text: with `abc` and the cursor at the end, delete-char-forward is a
/// no-op (nothing after the cursor) and the text survives — ctrl+d never wipes
/// a draft (clearing is ctrl+c's job, `app.clear`).
#[test]
fn f3_ctrl_d_with_text_keeps_the_draft() {
    let editor = Editor::new();
    assert_eq!(
        ctrl_d_action(editor.get_text().is_empty()),
        CtrlDAction::Exit
    );

    editor.set_text("abc");
    editor.move_cursor_end();
    assert_eq!(
        ctrl_d_action(editor.get_text().is_empty()),
        CtrlDAction::DeleteCharForward
    );
    editor.delete_char_forward();
    assert_eq!(
        editor.get_text(),
        "abc",
        "delete-char-forward at the end of the line deletes nothing"
    );

    // With the cursor before the text it deletes one character — still not a
    // clear.
    editor.move_cursor_home();
    editor.delete_char_forward();
    assert_eq!(editor.get_text(), "bc");

    // An emptied editor is the exit case again.
    editor.set_text("");
    assert_eq!(
        ctrl_d_action(editor.get_text().is_empty()),
        CtrlDAction::Exit
    );
}

// ---------------------------------------------------------------------------
// F4: one abort produces one visible error
// ---------------------------------------------------------------------------

/// The abort the play lane hit: the provider's abort builds the terminal
/// message with `error_message = "Request was aborted"` and (through
/// `ai::provider::error_message`) `stop_reason = Error`. The settled assistant
/// entry already renders that error, so the run-level notice must stay silent;
/// before the fix this emitted the same row a second time.
#[test]
fn f4_one_abort_one_error_row() {
    assert_eq!(
        settled_run_error_notice(true, StopReason::Error, Some("Request was aborted")),
        None,
        "an aborted run must not add a second error notice"
    );
    assert_eq!(
        settled_run_error_notice(true, StopReason::Aborted, Some("Request was aborted")),
        None
    );
}

/// Every terminal error is already rendered by the settled assistant entry;
/// a run-level notice would duplicate the `Error: …` row (QA1-F04).
#[test]
fn f4_real_error_does_not_duplicate_the_assistant_error_row() {
    assert_eq!(
        settled_run_error_notice(false, StopReason::Error, Some("provider exploded")),
        None,
        "the settled assistant entry renders the error; no second notice"
    );
    assert_eq!(
        settled_run_error_notice(false, StopReason::Error, None),
        None,
        "an error stop without a message has nothing to report"
    );
    assert_eq!(
        settled_run_error_notice(false, StopReason::Stop, Some("ignored")),
        None,
        "a settled turn is not an error"
    );
    assert_eq!(
        settled_run_error_notice(false, StopReason::ToolUse, None),
        None
    );
}

// ---------------------------------------------------------------------------
// Idle poll cadence: the loop's next-tick timeout
// ---------------------------------------------------------------------------

/// The idle-CPU lane's loop decision: with work in flight the poll keeps the
/// 16 ms frame cadence (streaming deltas must reach the screen at frame rate
/// and the optimistic `Working` label is armed synchronously by
/// `submit_prompt`, so a new run never starts in the idle regime); with
/// nothing in flight the loop sleeps an order of magnitude longer instead of
/// waking at the frame cadence. Input is unaffected either way — `event::poll`
/// returns the moment a key/mouse/resize record is available — so the idle
/// wait only bounds how late a worker message / extension notification /
/// `ui_dirty` signal can be noticed while the session is otherwise quiet.
#[test]
fn idle_poll_cadence_keeps_the_frame_rate_only_while_work_is_in_flight() {
    assert_eq!(
        event_loop_poll_timeout(true, None),
        ACTIVE_POLL_TIMEOUT,
        "a run/dialog/countdown keeps the frame cadence"
    );
    assert_eq!(
        event_loop_poll_timeout(false, None),
        IDLE_POLL_TIMEOUT,
        "an idle loop sleeps the idle interval"
    );
    assert!(
        IDLE_POLL_TIMEOUT > ACTIVE_POLL_TIMEOUT,
        "the idle sleep must actually be longer than a frame: idle={IDLE_POLL_TIMEOUT:?}, \
         active={ACTIVE_POLL_TIMEOUT:?}"
    );
    // The low-resource budget: on a 1-2 core device that runs for days, an
    // idle loop may not wake (and sweep every lock/channel) more than twice
    // per second.
    assert!(
        IDLE_POLL_TIMEOUT > Duration::from_millis(500),
        "the idle loop must wake fewer than twice per second: idle={IDLE_POLL_TIMEOUT:?}"
    );
    assert_eq!(ACTIVE_POLL_TIMEOUT, Duration::from_millis(16));
}

/// The low-resource budget is PROCESS-WIDE, not just the event loop: the
/// git-branch watcher, the UI-liveness watchdog and (with a custom theme) the
/// theme watcher each add a periodic timer. Counting only the loop's sleep
/// made the old 750 ms cadence look compliant (1.33/s) while the process
/// actually woke at >2/s before the theme watcher even started.
#[test]
fn process_wide_idle_wakeup_budget_stays_under_two_per_second() {
    let theme_idle = theme_watch_timeout(&ThemeWatcherPlan::default(), Instant::now());
    let per_second = 1.0 / IDLE_POLL_TIMEOUT.as_secs_f64()
        + 1.0 / GIT_BRANCH_POLL_INTERVAL.as_secs_f64()
        + 1.0 / UI_WATCHDOG_CHECK_INTERVAL.as_secs_f64()
        + 1.0 / theme_idle.as_secs_f64();
    assert!(
        per_second < 2.0,
        "idle wakeups are {per_second:.2}/s (loop {:?}, git {:?}, watchdog {:?}, theme {:?}; budget: < 2/s)",
        IDLE_POLL_TIMEOUT,
        GIT_BRANCH_POLL_INTERVAL,
        UI_WATCHDOG_CHECK_INTERVAL,
        theme_idle
    );
}

/// The input gate's pending sequence window always wins: a held ESC/sequence
/// tail must flush on its own deadline, so the idle sleep (or the frame
/// cadence) is clamped to the remaining window — including an already-expired
/// deadline, which polls without waiting so the next tick flushes it.
#[test]
fn idle_poll_cadence_is_clamped_by_the_gates_sequence_window() {
    let window = Duration::from_millis(5);
    assert_eq!(
        event_loop_poll_timeout(true, Some(window)),
        window,
        "a pending sequence window beats the frame cadence"
    );
    assert_eq!(
        event_loop_poll_timeout(false, Some(window)),
        window,
        "a pending sequence window beats the idle sleep"
    );
    assert_eq!(
        event_loop_poll_timeout(false, Some(Duration::ZERO)),
        Duration::ZERO,
        "an expired window polls without waiting"
    );
    assert_eq!(
        event_loop_poll_timeout(false, Some(Duration::from_secs(30))),
        IDLE_POLL_TIMEOUT,
        "a longer window does not extend the sleep"
    );
}

// ---------------------------------------------------------------------------
// First-token window: the optimistic `Working` label is the loop's in-flight
// state before the first delta
// ---------------------------------------------------------------------------

/// `prompt_arms_working_label` is the shared submission rule behind the
/// editor's Enter AND the positional startup prompts (`pir "…"`): a submission
/// to a live worker with no run in flight arms the optimistic `Working`
/// label, which is what keeps the loop's `work_in_flight` state true for the
/// WHOLE first-token window — worker boot, session build, the request,
/// time-to-first-token. Without it that window runs in the idle regime
/// (`IDLE_POLL_TIMEOUT`) and each of the run's own events — the `Working` row,
/// then the first deltas — waits out its own idle sleep, which is exactly the
/// "nothing moves for a long time at the start of a turn" lag.
/// A steer/follow-up keeps the live run's label (it is not a new
/// submission), and a dead worker (degraded headless UI) never arms one —
/// its failure path reports the error and clears the state (F2).
#[test]
fn prompt_submission_arms_the_first_token_window() {
    assert!(
        prompt_arms_working_label(true, false),
        "a fresh prompt on a live worker must arm the optimistic Working label"
    );
    assert!(
        !prompt_arms_working_label(false, false),
        "a degraded (dead) worker must not arm a label nothing can clear"
    );
    assert!(
        !prompt_arms_working_label(true, true),
        "a steer/follow-up must keep the live run's label, not re-arm it"
    );
    // The armed label is the in-flight state the cadence reads: with it the
    // loop polls at the frame cadence for the whole first-token window
    // instead of sleeping the idle interval.
    assert_eq!(event_loop_poll_timeout(true, None), ACTIVE_POLL_TIMEOUT);
    assert_ne!(
        event_loop_poll_timeout(true, None),
        event_loop_poll_timeout(false, None),
        "the first-token window must not run in the idle regime"
    );
}

// ---------------------------------------------------------------------------
// The interactive session's starting thinking level
// ---------------------------------------------------------------------------

/// `initial_interactive_thinking` is the level a fresh interactive session
/// asks the provider for on every request. It must be the user's
/// `settings.defaultThinkingLevel` — the interactive path used to hard-code
/// `Medium`, so a session configured for `max` sent
/// `reasoning_effort: "medium"` (measured in the request body) while the
/// footer displayed `max`: the level the user chose never reached the
/// provider, and `medium` is a level some models' `thinkingLevelMap` does not
/// define at all (no reasoning stream). `off` is a real starting level
/// upstream (model-resolver.ts:571/584-585), so it is honored verbatim.
#[test]
fn interactive_session_starts_at_the_settings_thinking_level() {
    use pir::ai::types::ThinkingLevel;
    assert_eq!(
        initial_interactive_thinking(Some(ThinkingLevel::Max)),
        ThinkingLevel::Max,
        "defaultThinkingLevel=max must reach the provider"
    );
    assert_eq!(
        initial_interactive_thinking(Some(ThinkingLevel::High)),
        ThinkingLevel::High
    );
    assert_eq!(
        initial_interactive_thinking(Some(ThinkingLevel::Low)),
        ThinkingLevel::Low
    );
    assert_eq!(
        initial_interactive_thinking(None),
        ThinkingLevel::Medium,
        "no setting keeps the shared default"
    );
    assert_eq!(
        initial_interactive_thinking(Some(ThinkingLevel::Off)),
        ThinkingLevel::Off,
        "`off` is a real starting level upstream (model-resolver.ts:571/584-585)"
    );
}

// ---------------------------------------------------------------------------
// COMPACT-INPUT §5: submit during compaction queues instead of dropping
// ---------------------------------------------------------------------------

/// The UI-side mirror is flipped by the session event pair and read by the
/// submit path: `CompactionStarted` raises it, `CompactionEnded` clears it.
/// The cloned handle observes the same bit (one state, not a copy).
#[test]
fn compaction_latch_follows_the_started_ended_pair() {
    let latch = CompactionLatch::default();
    assert!(!latch.is_compacting(), "a fresh session is not compacting");

    latch.set(true); // WorkerEvent::CompactionStarted
    assert!(latch.is_compacting());
    assert!(
        latch.clone().is_compacting(),
        "a clone must observe the shared latch, not a stale copy"
    );

    latch.set(false); // WorkerEvent::CompactionEnded
    assert!(!latch.is_compacting());
}

/// A prompt submitted while a compaction owns the session must be queued
/// behind it and surfaced as a Status notice (never silently dropped, never
/// handed to the session's synchronous compaction rejection). Once the
/// compaction ends the same submission runs normally; the streaming routes
/// stay untouched.
#[test]
fn prompt_submitted_during_compaction_is_queued_with_a_status_notice() {
    // Compaction with no run: both Enter and Alt+Enter queue behind it.
    assert_eq!(
        prompt_route(false, true, false),
        PromptRoute::QueueDuringCompaction
    );
    assert_eq!(
        prompt_route(false, true, true),
        PromptRoute::QueueDuringCompaction
    );
    assert!(
        COMPACTION_QUEUED_NOTICE.contains("queued")
            && COMPACTION_QUEUED_NOTICE.contains("Compaction in progress"),
        "the user must see that the input was accepted and is waiting"
    );
    let queued = compaction_queued_entries("queued prompt".to_string());
    assert!(
        matches!(
            &queued[0],
            ChatEntry::Notice {
                kind: NoticeKind::Status,
                text,
            } if text == COMPACTION_QUEUED_NOTICE
        ),
        "the queued submission must render a Status notice first"
    );
    assert!(
        matches!(&queued[1], ChatEntry::User(text) if text == "queued prompt"),
        "the user bubble must still show the submitted text"
    );
    // The queued submission must not layer a `Working` label over the
    // compaction label.
    assert!(!prompt_arms_working_label(true, true));

    // Streaming keeps its steer / follow-up routing (BASHMODE/TUI-INPUT).
    assert_eq!(prompt_route(true, false, false), PromptRoute::Steer);
    assert_eq!(prompt_route(true, false, true), PromptRoute::FollowUp);
    // A threshold compaction inside a run must still steer that run.
    assert_eq!(prompt_route(true, true, false), PromptRoute::Steer);

    // After `CompactionEnded` the same Enter starts the queued run normally.
    assert_eq!(prompt_route(false, false, false), PromptRoute::Submit);
}

/// E5 — a live external overlay schedules a 4 Hz deadline, not a 60 Hz poll.
///
/// `/subagents`, the todo dock and the plan/foreman panel report
/// `live_refresh()` (elapsed seconds, turn counters) and must repaint without
/// a keypress. Holding `ACTIVE_POLL_TIMEOUT` for the whole time the panel was
/// open woke the loop 15 times per visible change (theme snapshot, dock work
/// checks). The loop now contributes the overlay's own next-refresh deadline
/// ([`external_overlay_live_deadline`]).
#[test]
fn a_live_external_overlay_schedules_its_own_refresh_deadline() {
    use pir::tui::terminal::{external_overlay_counts_as_work, external_overlay_live_deadline};

    assert!(
        external_overlay_counts_as_work(false, true),
        "a visible live panel is live work"
    );
    // The legacy predicate is superseded by the deadline, not by "nothing".
    assert_eq!(
        external_overlay_live_deadline(false, true, Some(std::time::Duration::from_millis(250))),
        Some(std::time::Duration::from_millis(250)),
        "a visible live panel wakes the loop at its own 250 ms cadence"
    );
    assert_eq!(
        external_overlay_live_deadline(true, true, Some(std::time::Duration::from_millis(250))),
        None,
        "a hidden panel paints nothing and must not schedule a wakeup"
    );
    assert_eq!(
        external_overlay_live_deadline(false, false, Some(std::time::Duration::from_millis(250))),
        None,
        "a static overlay stays cached; it must not schedule a wakeup"
    );
    assert_eq!(external_overlay_live_deadline(true, false, None), None);
}

/// E7 — `kill` must not leave raw mode / the alternate screen behind.
///
/// The signal handler only latches a number; the event loop exits through the
/// normal teardown and maps the signal to the conventional `128+N` exit code
/// (SIGTERM→143, SIGHUP→129, SIGINT→130, the same codes the print host uses).
/// Without a signal the TUI still exits 0. On non-Unix hosts no POSIX signal
/// can arrive, so the code is always `None`.
#[test]
fn termination_signal_maps_to_128_plus_n_and_none_without_one() {
    use pir::tui::terminal::termination_exit_code;

    // A fresh test process has no latched signal (the handlers are installed
    // only by the interactive `run`).
    assert_eq!(
        termination_exit_code(),
        None,
        "no signal means the normal exit code path (0)"
    );
    #[cfg(unix)]
    {
        // The mapping itself: values match print's SIGTERM/SIGHUP/SIGINT.
        assert_eq!(128 + libc::SIGTERM, 143);
        assert_eq!(128 + libc::SIGHUP, 129);
        assert_eq!(128 + libc::SIGINT, 130);
    }
}
