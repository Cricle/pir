//! Tests for the codemode worker-parent's in-flight tool-task cancellation
//! (P1-4) and the protocol frame-size cap (security review follow-up).
//!
//! The full `run_in_worker_process` parent loop needs a real worker child
//! process (`current_exe() __codemode-worker`), so these tests drive the
//! extracted pieces directly:
//!
//! - [`settle_tool_tasks`]: the collection/cancellation helper every parent
//!   teardown path calls after killing the worker — spawned tokio tasks
//!   standing in for executor calls (they mostly await, like the real
//!   subprocess waits).
//! - [`read_event_line`]: the parent's bounded frame reader (8 MiB cap).
//!
//! The sandbox-thread lifecycle test (E-2/E11) additionally drives
//! `pir::plugins::codemode::run_sandbox_for_tests` — the in-process thread
//! sandbox with no tools — to prove that dropping a run future aborts the JS
//! job and releases the thread instead of leaving it to run out its deadline.
//!
//! New file owned by the P1-4 fix; the `g_*.rs` / `suites/` files belong to
//! another workstream and are untouched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use pir::plugins::codemode::worker::{
    read_event_line, read_event_line_bounded, settle_tool_tasks, BoundedLines, ToolTaskSet,
    MAX_FRAME_LINE_BYTES,
};

/// A stand-in long-running tool task: sleeps far past the drain budget.
/// `done` is only set if the task is allowed to run to completion.
fn spawn_stuck_task(done: Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        done.store(true, Ordering::Release);
    })
}

fn push_task(tasks: &ToolTaskSet, handle: tokio::task::JoinHandle<()>) {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(handle);
}

#[tokio::test]
async fn cancel_mode_aborts_in_flight_tasks() {
    let tasks: ToolTaskSet = Arc::default();
    let done = Arc::new(AtomicBool::new(false));
    push_task(&tasks, spawn_stuck_task(Arc::clone(&done)));

    let started = std::time::Instant::now();
    settle_tool_tasks(&tasks, false).await;

    // The stuck task must not run to its 60s sleep: the up-front cancel
    // ends it at its next await point, so the drain returns almost
    // immediately and the task never completes.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "drain took {elapsed:?}");
    assert!(
        !done.load(Ordering::Acquire),
        "cancelled task ran to completion"
    );
}

#[tokio::test]
async fn graceful_mode_waits_for_tasks_to_finish() {
    let tasks: ToolTaskSet = Arc::default();
    let done = Arc::new(AtomicBool::new(false));
    let done_for_task = Arc::clone(&done);
    push_task(
        &tasks,
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            done_for_task.store(true, Ordering::Release);
        }),
    );

    let started = std::time::Instant::now();
    settle_tool_tasks(&tasks, true).await;

    assert!(
        done.load(Ordering::Acquire),
        "graceful drain did not wait for the task to finish"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "graceful drain returned before the task finished"
    );
}

#[tokio::test]
async fn graceful_mode_gives_up_and_aborts_past_the_drain_budget() {
    let tasks: ToolTaskSet = Arc::default();
    let done = Arc::new(AtomicBool::new(false));
    push_task(&tasks, spawn_stuck_task(Arc::clone(&done)));

    let started = std::time::Instant::now();
    settle_tool_tasks(&tasks, true).await;
    let elapsed = started.elapsed();

    // Bounded: the drain gives up after its (2s) budget instead of waiting
    // out the task's 60s sleep, and the straggler is cancelled so it cannot
    // keep running in the background.
    assert!(elapsed < Duration::from_secs(10), "drain took {elapsed:?}");
    assert!(
        !done.load(Ordering::Acquire),
        "abandoned straggler ran to completion"
    );
}

#[tokio::test]
async fn empty_task_set_returns_immediately() {
    let tasks: ToolTaskSet = Arc::default();
    let started = std::time::Instant::now();
    settle_tool_tasks(&tasks, false).await;
    settle_tool_tasks(&tasks, true).await;
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "draining an empty set must be a no-op"
    );
}

#[tokio::test]
async fn read_event_line_accepts_normal_frames() {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let reader = tokio::io::BufReader::new(server);
    let mut lines = reader.lines();
    client
        .write_all(b"{\"type\":\"ready\",\"v\":1}\n")
        .await
        .unwrap();
    client.shutdown().await.unwrap();

    let line = read_event_line(&mut lines).await.unwrap();
    assert_eq!(
        line.as_deref(),
        Some("{\"type\":\"ready\",\"v\":1}"),
        "the frame line passes through (next_line strips the newline; decode_event trims)"
    );
    // EOF afterwards.
    let eof = read_event_line(&mut lines).await.unwrap();
    assert!(eof.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_event_line_rejects_oversized_frames() {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let reader = tokio::io::BufReader::new(server);
    let mut lines = reader.lines();
    // Exactly one byte past the cap, no newline: the reader must return a
    // protocol-read failure (at EOF the buffered line completes and the cap
    // verdict lands), not truncate silently.
    let oversized = vec![b'x'; MAX_FRAME_LINE_BYTES + 1];
    let writer = tokio::spawn(async move {
        client.write_all(&oversized).await.unwrap();
        client.shutdown().await.ok();
    });

    let result = read_event_line(&mut lines).await;
    assert!(result.is_err(), "an over-cap frame line must be an error");
    writer.await.unwrap();
}

/// The production reader refuses the half-line as soon as `cap + 1` bytes
/// arrive, without waiting for a newline/EOF (the `Lines` adapter above only
/// reaches its verdict when the line completes, so a foreign child could grow
/// the parent's buffer without bound in the meantime).
#[tokio::test]
async fn bounded_reader_rejects_an_over_cap_half_line_before_eof() {
    let oversized = vec![b'x'; MAX_FRAME_LINE_BYTES + 1];
    let mut lines = BoundedLines::new(oversized.as_slice(), MAX_FRAME_LINE_BYTES);
    let result = read_event_line_bounded(&mut lines).await;
    assert!(
        result.is_err(),
        "an over-cap half line must be refused before a newline arrives"
    );
}

// ---------------------------------------------------------------------------
// Sandbox thread lifecycle (E-2/E11)
// ---------------------------------------------------------------------------

/// `sandbox_threads_alive` is a process-wide gauge, so every test that starts
/// an extension/sandbox run must serialize with the count-based lifecycle
/// test below — otherwise the concurrent run's thread is counted in its
/// baseline and the equality assertion fails under `cargo test`'s default
/// parallelism.
fn sandbox_lifecycle_guard() -> std::sync::MutexGuard<'static, ()> {
    static GUARD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    GUARD
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_sandbox_run_does_not_keep_its_thread_alive() {
    use pir::plugins::codemode::{run_sandbox_for_tests, sandbox_threads_alive};

    let _serial = sandbox_lifecycle_guard();
    let baseline = sandbox_threads_alive();
    // An infinite script with a 120 s deadline: only cancellation can stop it.
    let mut run = Box::pin(run_sandbox_for_tests("while (true) {}", 120_000));

    // Drive the run future until its sandbox thread reports itself alive.
    let started = async {
        let deadline = Instant::now() + Duration::from_secs(30);
        while sandbox_threads_alive() <= baseline {
            assert!(
                Instant::now() < deadline,
                "the sandbox thread never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = &mut run => panic!("the infinite script finished before cancellation"),
        _ = started => {}
    }
    assert_eq!(
        sandbox_threads_alive(),
        baseline + 1,
        "the sandbox thread must be alive before the cancellation"
    );

    // Dropping the future is the cancellation: the caller is gone (a task
    // abort / a dropped tool call). The thread must abort its JS job and exit
    // instead of running to its own 120 s deadline.
    drop(run);

    let deadline = Instant::now() + Duration::from_secs(10);
    while sandbox_threads_alive() > baseline {
        assert!(
            Instant::now() < deadline,
            "a cancelled sandbox run kept its thread alive instead of \
             releasing it well before the 120 s script deadline"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// L18: `Notify::notify_one` wakes exactly one waiter. Two concurrent
/// `next_extension_event` calls used to park both on the same notification,
/// leaving the second asleep forever (its event was consumed by the first).
/// The second poll now fails loudly instead of hanging.
#[tokio::test(flavor = "current_thread")]
async fn a_second_concurrent_poll_is_refused_instead_of_parking() {
    use pir::plugins::codemode::{
        detach_extension_run, next_extension_event, sandbox_threads_alive, start_extension_run,
    };

    let _serial = sandbox_lifecycle_guard();
    let baseline = sandbox_threads_alive();
    // An infinite loop keeps the run alive (no `started` event exists for a
    // non-deterministic run, and `done` only arrives when the script ends).
    let start = start_extension_run(r#"{"code":"while (true) {}","timeoutMs":60000}"#, None);
    let started: serde_json::Value = serde_json::from_str(&start).expect("start json");
    let run_id = started["id"].as_u64().unwrap_or_else(|| {
        panic!("codemode run id in {start}");
    });

    // Park the first poll.
    let first = tokio::spawn(next_extension_event(run_id));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!first.is_finished(), "the first poll must still be parked");

    let second = tokio::time::timeout(Duration::from_secs(2), next_extension_event(run_id))
        .await
        .expect("a second concurrent poll must be answered, not parked");
    assert!(
        second.contains("already has a poll in flight"),
        "the refusal names the single-consumer rule: {second}"
    );

    first.abort();
    let _ = detach_extension_run(run_id);
    // Leave the process-wide gauge where the next lifecycle test expects it:
    // the detached run's sandbox thread must be gone before the guard drops.
    let deadline = Instant::now() + Duration::from_secs(10);
    while sandbox_threads_alive() > baseline {
        assert!(
            Instant::now() < deadline,
            "a detached codemode run kept its sandbox thread alive"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Delivery and acknowledgement are separate ordinals: a burst of results
/// can be delivered before the VM applies them, so acknowledging one result
/// must not claim every delivered result. `onIdle`/`during` read these counts.
#[test]
fn acknowledging_one_result_does_not_claim_later_deliveries() {
    let probe = pir::plugins::codemode::progress_ordering_probe_for_tests;
    assert_eq!(probe(3, 0), (3, 0));
    assert_eq!(probe(3, 1), (3, 1), "one ack consumes exactly one result");
    assert_eq!(probe(3, 2), (3, 2));
    assert_eq!(
        probe(3, 5),
        (3, 3),
        "duplicate acks can never exceed the delivered count"
    );
    assert_eq!(probe(0, 2), (0, 0));
}
