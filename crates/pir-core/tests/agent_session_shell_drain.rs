//! Out-of-loop shell bounded-teardown regressions, moved out of
//! `agent_session/bash.rs` (source-hygiene gate: inline test modules are
//! forbidden in `src/`).
//!
//! The production drain policy is 500 ms quiet grace / 5 s absolute cap; the
//! bounded-teardown semantics do not depend on their magnitude, so every case
//! here installs a shrunken test-only policy (~50 ms / 1 s) through the
//! crate's `#[doc(hidden)] pub` seam and asserts the same contract: the call
//! returns instead of waiting for a descendant, the shell's own exit code
//! survives, the abort unwedges the call, and the captured tail is kept.

use std::time::{Duration, Instant};

use pir_core::agent_session::{
    back_to_utf8_boundary_for_tests, run_shell_command_for_tests,
    set_shell_exit_drain_windows_for_tests,
};
use pir_core::ai::types::AbortSignal;

/// See the module docs: production values stay 500 ms / 5 s; only this test
/// binary installs the shrunken windows. 200 ms (not 20 ms) leaves a 4x margin
/// over the 50 ms tick cadence a chatty descendant writes at, so a quiet-window
/// cut cannot race the abort these tests are about.
fn install_test_drain_windows() {
    set_shell_exit_drain_windows_for_tests(Duration::from_millis(200), Duration::from_secs(1));
}

/// Scratch dir doubling as the command cwd and the session agent dir
/// (settings resolution reads the agent dir, so an isolated empty dir
/// keeps a test from picking up the real user's shell settings).
fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-out-of-loop-bash-{}-{tag}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The UTF-8 boundary back-off must not decrement past 0: a tail window
/// whose cut lands on continuation bytes at offset 0 (or within the first
/// three bytes) used to underflow `usize` — a debug panic and, in release,
/// a `tail[..usize::MAX]` slice panic.
#[test]
fn utf8_boundary_backoff_never_underflows() {
    // Offset 0 with continuation bytes: already a boundary, stays 0.
    assert_eq!(back_to_utf8_boundary_for_tests(&[0x80, 0x80, 0x80], 0), 0);
    // Walk back stops at 0 instead of underflowing.
    assert_eq!(
        back_to_utf8_boundary_for_tests(&[0x80, 0x80, 0x80, 0x80], 2),
        0
    );
    // A normal cut walks back over at most three continuation bytes.
    assert_eq!(
        back_to_utf8_boundary_for_tests(&[b'A', 0x80, 0x80, 0x80, 0x80], 4),
        1
    );
    // A cut already on a character boundary is unchanged.
    assert_eq!(back_to_utf8_boundary_for_tests(b"hello", 3), 3);
}

/// Regression (rv-bash-maincli P2): the out-of-loop shell must not wait
/// for a background descendant that inherited the stdout/stderr write ends.
/// The shell exits (`echo done`) while the background `sleep` keeps the
/// pipes open; the call must still return within the bounded drain window,
/// carrying the captured output and the shell's own exit code.
#[tokio::test]
async fn returns_after_the_drain_window_when_a_background_descendant_holds_the_pipes() {
    install_test_drain_windows();
    let cwd = scratch_dir("drain");
    let agent_dir = cwd.clone();
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        run_shell_command_for_tests("sleep 1 & echo done", &cwd, &agent_dir, None, None),
    )
    .await
    .expect("the out-of-loop shell hung while a background descendant held the pipes");
    let elapsed = started.elapsed();
    eprintln!("drain-window call returned in {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(4),
        "the call took {elapsed:?}; it must return within the bounded drain window"
    );
    assert!(
        result.output.contains("done"),
        "captured output: {:?}",
        result.output
    );
    assert!(!result.cancelled);
    assert_eq!(
        result.exit_code,
        Some(0),
        "the shell's own exit code must survive the descendant outliving it"
    );
    assert!(result.full_output_error.is_none());
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Regression: `abort_bash` must unblock an in-flight out-of-loop shell
/// even when no pipe read can observe the kill. The command closes both
/// inherited pipes itself (`exec 1>&- 2>&-`) and then sleeps, so the read
/// loop reaches EOF and the call is inside the child reap when the abort
/// lands.
#[tokio::test]
async fn abort_unblocks_a_shell_that_closed_its_pipes_and_keeps_running() {
    install_test_drain_windows();
    let cwd = scratch_dir("abort-closed");
    let agent_dir = cwd.clone();
    let signal = AbortSignal::new();
    let task = {
        let cwd = cwd.clone();
        let agent_dir = agent_dir.clone();
        let signal = signal.clone();
        tokio::spawn(async move {
            run_shell_command_for_tests(
                "exec 1>&- 2>&-; sleep 5",
                &cwd,
                &agent_dir,
                Some(signal),
                None,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    let aborted_at = Instant::now();
    signal.abort();
    let result = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("abort_bash did not unblock the in-flight out-of-loop shell")
        .expect("join");
    let elapsed = aborted_at.elapsed();
    eprintln!("abort (pipes closed) returned {elapsed:?} after the signal");
    // Generous: the abort path runs the synchronous tree-kill sweep
    // (MSYS walk + taskkill + job), measured at 150-300 ms idle but
    // seconds under load. The pre-fix call never returned at all (the
    // command's own `sleep 20` outlived the 15 s bound).
    assert!(
        elapsed < Duration::from_secs(10),
        "the call took {elapsed:?} to return after the abort"
    );
    assert!(result.cancelled);
    assert_eq!(result.exit_code, None);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Regression: abort must unblock even when a background descendant still
/// holds the pipe write ends after the tree kill (an MSYS forked `sleep`
/// has been measured to escape both the MSYS sweep and the job object).
///
/// Deterministic racing: the abort is fired from the reader's own chunk
/// callback on the descendant's first `tick`, not after a wall-clock sleep.
/// That proves the descendant is already holding the write ends, and it
/// re-arms the quiet window in the same instant the abort is recorded — so a
/// loaded machine cannot let the bounded drain end the call normally
/// (`cancelled == false`) before the abort lands. Production 500 ms / 5 s are
/// untouched; the injected 200 ms / 1 s still exercise every branch.
#[tokio::test]
async fn abort_unblocks_when_a_background_descendant_holds_the_pipes() {
    // A loaded machine can take >200 ms to start the background loop (the
    // whole-suite run made the descendant miss the quiet window), so this case
    // gives the descendant 1 s to write its first tick; the 5 s cap still cuts
    // an escaped writer and stays far below the production 500 ms / 5 s pair.
    set_shell_exit_drain_windows_for_tests(Duration::from_secs(1), Duration::from_secs(5));
    let cwd = scratch_dir("abort-descendant");
    let agent_dir = cwd.clone();
    let signal = AbortSignal::new();
    // The callback records WHEN it fired the abort, so the "unblocked
    // promptly" assertion is measured from the abort itself.
    let (aborted_tx, aborted_rx) = tokio::sync::oneshot::channel();
    let task = {
        let cwd = cwd.clone();
        let agent_dir = agent_dir.clone();
        let signal = signal.clone();
        tokio::spawn(async move {
            let abort_from_tick = signal.clone();
            let aborted_tx = std::sync::Mutex::new(Some(aborted_tx));
            // First `tick` => the descendant wrote through the pipe; abort
            // right here, synchronously, while it still holds the write ends.
            let on_tick = move |chunk: &str| {
                if !chunk.contains("tick") {
                    return;
                }
                let Some(aborted_tx) = aborted_tx.lock().expect("tick signal").take() else {
                    return;
                };
                let at = Instant::now();
                abort_from_tick.abort();
                let _ = aborted_tx.send(at);
            };
            let on_tick: &(dyn Fn(&str) + Send + Sync) = &on_tick;
            // The tick cadence stays well under the injected quiet grace
            // (200 ms), so the drain cannot expire between ticks; the loop is
            // bounded so an escaped writer cannot outlive the test binary.
            run_shell_command_for_tests(
                "for i in {1..60}; do echo tick; sleep 0.05; done & echo started",
                &cwd,
                &agent_dir,
                Some(signal),
                Some(on_tick),
            )
            .await
        })
    };
    let aborted_at = tokio::time::timeout(Duration::from_secs(10), aborted_rx)
        .await
        .expect("the descendant never wrote its first tick")
        .expect("tick signal");
    let result = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("abort_bash did not unblock a shell whose descendant holds the pipes")
        .expect("join");
    let elapsed = aborted_at.elapsed();
    eprintln!("abort (descendant holds pipes) returned {elapsed:?} after the signal");
    // Generous for the same reason as the test above.
    assert!(
        elapsed < Duration::from_secs(10),
        "the call took {elapsed:?} to return after the abort"
    );
    assert!(result.cancelled);
    assert_eq!(result.exit_code, None);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Regression for the drain cap + honest note: a descendant that keeps
/// writing output re-arms the quiet window, so the call must still return
/// within the absolute cap (never wait out the ~20 s writer); when the cap
/// cuts it, the tool path's "background processes it started kept writing
/// output" note is appended — and either way the shell's own `0` exit
/// survives, i.e. the run is NOT turned into a failure.
///
/// The writer is the repo's proven live-writer shape
/// (`tests/shell_command_timeout.rs::late-writer`): the shell publishes a
/// marker from the writer and exits only after it exists, because on a
/// loaded MSYS host a writer that starts after the shell's exit can lose
/// the race against the quiet grace.
#[tokio::test]
async fn chatty_descendant_is_bounded_and_keeps_the_shells_exit_code() {
    install_test_drain_windows();
    let cwd = scratch_dir("drain-cap");
    let agent_dir = cwd.clone();
    let started_file = cwd.join("writer-started");
    let command = format!(
        "(echo tick; : > '{started}'; for i in $(seq 1 400); do echo tick; sleep 0.05; done) & \
         i=0; while [ ! -f '{started}' ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; echo done",
        started = started_file.to_string_lossy().replace('\\', "/")
    );
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(25),
        run_shell_command_for_tests(&command, &cwd, &agent_dir, None, None),
    )
    .await
    .expect("the out-of-loop shell never hit the absolute drain cap");
    let elapsed = started.elapsed();
    eprintln!(
        "absolute-cap call returned in {elapsed:?}: exit={:?} cancelled={} output={:?}",
        result.exit_code, result.cancelled, result.output
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "the call took {elapsed:?}; it must never wait for the ~20 s writer"
    );
    assert!(!result.cancelled);
    assert_eq!(
        result.exit_code,
        Some(0),
        "a descendant outliving the shell must not turn the run into a failure"
    );
    if result.output.contains("kept writing output") {
        // The cap cut a writer that was still going: the tail is the
        // captured output plus the tool path's note.
        assert!(
            result
                .output
                .contains("the captured output stops after 5 seconds"),
            "captured output: {:?}",
            result.output
        );
    }
    // No note is also correct when the drain ended on the quiet window:
    // a loaded machine can starve the reader past the grace while ticks sit
    // in the pipe, and the tool-path policy ends the call there.
    let _ = std::fs::remove_dir_all(&cwd);
}
