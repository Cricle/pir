//! Partial tool-render throttling (W5-AB follow-up).
//!
//! With a registered JS tool renderer, every partial `ToolUpdate` stream
//! snapshot used to run the renderer bridge (`invoke_renderer_sync`: a
//! mailbox spin plus up to the 2 s callback deadline) synchronously on the TUI
//! thread. `ToolRenderThrottle` is the per-call state machine the event loop
//! now feeds: the first snapshot, error/blocked phases and any moved render
//! inputs render immediately; the rest replace ONE parked payload that the
//! loop flushes on its own deadline (150 ms window). Final updates are never
//! throttled (`remove` + immediate install).
//!
//! Every test injects its own `Instant`s: no sleep and no wall clock.

use std::time::{Duration, Instant};

use pir::tui::terminal::ToolRenderThrottle;

/// The production window (`TOOL_PARTIAL_RENDER_WINDOW`).
const WINDOW: Duration = Duration::from_millis(150);

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Feed one snapshot and record the payload whenever the state machine says
/// "render now" (the caller's install + note-rendered tail).
fn stream(
    throttle: &mut ToolRenderThrottle<String>,
    rendered: &mut Vec<String>,
    call_id: &str,
    payload: String,
    now: Instant,
) {
    if let Some(payload) = throttle.submit(call_id, payload, now, false) {
        rendered.push(payload);
        throttle.note_rendered(call_id, now);
    }
}

// ---------------------------------------------------------------------------
// 1. A 100-snapshot stream renders at the window cadence
// ---------------------------------------------------------------------------

#[test]
fn streamed_partials_render_at_the_window_cadence_not_per_snapshot() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    // 100 partial snapshots, one every 10 ms (a 1 s live tool stream).
    for index in 0..100u64 {
        stream(
            &mut throttle,
            &mut rendered,
            "call-1",
            format!("snapshot {index}"),
            base + ms(10 * index),
        );
    }

    // The first snapshot paints, then one per 150 ms window: t = 0, 150,
    // 300, …, 900 — 7 renderer runs for 100 updates (vs. 100 before).
    let expected: Vec<String> = [0u64, 15, 30, 45, 60, 75, 90]
        .iter()
        .map(|index| format!("snapshot {index}"))
        .collect();
    assert_eq!(
        rendered, expected,
        "one render per window, never per snapshot"
    );
    assert!(
        rendered.len() <= 8,
        "100 partials must coalesce to about 7 renders, got {}",
        rendered.len()
    );
    assert_ne!(
        rendered.last().map(String::as_str),
        Some("snapshot 99"),
        "the newest snapshot is still parked here"
    );

    // The flush installs the NEWEST snapshot, never an intermediate one.
    let due = throttle.take_due(base + ms(1_500));
    assert_eq!(due.len(), 1, "only one payload is ever parked per call");
    assert_eq!(due[0].0, "call-1");
    assert_eq!(due[0].1, "snapshot 99");
}

#[test]
fn flush_waits_for_the_window_and_reports_the_deadline() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    stream(&mut throttle, &mut rendered, "call-1", "first".into(), base);
    stream(
        &mut throttle,
        &mut rendered,
        "call-1",
        "second".into(),
        base + ms(40),
    );
    assert_eq!(rendered, vec!["first".to_string()]);

    // Nothing is due before the window closes; the loop's poll deadline is
    // the remaining time, not a frame tick.
    assert!(throttle.take_due(base + ms(149)).is_empty());
    assert_eq!(throttle.next_due_in(base + ms(40)), Some(ms(110)));
    assert_eq!(throttle.next_due_in(base + ms(149)), Some(ms(1)));

    let due = throttle.take_due(base + ms(150));
    assert_eq!(due, vec![("call-1".to_string(), "second".to_string())]);
    assert_eq!(throttle.next_due_in(base + ms(150)), None);
}

// ---------------------------------------------------------------------------
// 2. Forced renders: first / error / blocked / moved inputs
// ---------------------------------------------------------------------------

#[test]
fn forced_updates_render_immediately_and_drop_the_parked_payload() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    // The first partial is never parked.
    stream(&mut throttle, &mut rendered, "call-1", "first".into(), base);
    // Inside the window a plain snapshot only parks.
    stream(
        &mut throttle,
        &mut rendered,
        "call-1",
        "parked".into(),
        base + ms(10),
    );
    assert_eq!(rendered, vec!["first".to_string()]);
    assert_eq!(throttle.next_due_in(base + ms(10)), Some(ms(140)));

    // An error/blocked phase (the event loop's `force`) renders at once.
    let forced = throttle
        .submit("call-1", "error".into(), base + ms(20), true)
        .expect("a forced update renders immediately");
    assert_eq!(forced, "error");
    throttle.note_rendered("call-1", base + ms(20));
    // The forced payload is newer than the parked one: it is dropped, never
    // installed after the error text.
    assert!(throttle.take_due(base + ms(10_000)).is_empty());

    // The window reopens from the forced render's completion.
    stream(
        &mut throttle,
        &mut rendered,
        "call-1",
        "after-window".into(),
        base + ms(170),
    );
    assert_eq!(rendered.last().map(String::as_str), Some("after-window"));
}

// ---------------------------------------------------------------------------
// 3. Final updates: remove clears the parked snapshot
// ---------------------------------------------------------------------------

#[test]
fn final_update_removes_the_parked_partial() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    stream(&mut throttle, &mut rendered, "call-1", "first".into(), base);
    stream(
        &mut throttle,
        &mut rendered,
        "call-1",
        "parked".into(),
        base + ms(10),
    );
    assert_eq!(throttle.next_due_in(base + ms(10)), Some(ms(140)));

    // The event loop's final (`partial: false`) path: drop the parked payload
    // first, then render the final content immediately.
    throttle.remove("call-1");
    assert_eq!(throttle.next_due_in(base + ms(10)), None);
    assert!(throttle.take_due(base + ms(10_000)).is_empty());

    let final_render = throttle
        .submit("call-1", "final".into(), base + ms(20), false)
        .expect("the first update after remove renders immediately");
    assert_eq!(final_render, "final");
    throttle.note_rendered("call-1", base + ms(20));
}

// ---------------------------------------------------------------------------
// 4. Abort / transcript reset: clear drops every parked payload
// ---------------------------------------------------------------------------

#[test]
fn clear_discards_every_parked_payload() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    for call_id in ["call-a", "call-b"] {
        stream(&mut throttle, &mut rendered, call_id, "first".into(), base);
        stream(
            &mut throttle,
            &mut rendered,
            call_id,
            "parked".into(),
            base + ms(10),
        );
    }
    assert_eq!(rendered.len(), 2, "each call's first snapshot renders");
    assert_eq!(throttle.next_due_in(base + ms(10)), Some(ms(140)));

    // `ToolCallsAborted` / the transcript reset.
    throttle.clear();
    assert_eq!(throttle.next_due_in(base + ms(10)), None);
    assert!(throttle.take_due(base + ms(10_000)).is_empty());
}

// ---------------------------------------------------------------------------
// 5. Calls are throttled independently
// ---------------------------------------------------------------------------

#[test]
fn calls_are_throttled_independently() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    stream(&mut throttle, &mut rendered, "call-a", "a1".into(), base);
    stream(
        &mut throttle,
        &mut rendered,
        "call-b",
        "b1".into(),
        base + ms(10),
    );
    stream(
        &mut throttle,
        &mut rendered,
        "call-a",
        "a2".into(),
        base + ms(20),
    );
    stream(
        &mut throttle,
        &mut rendered,
        "call-b",
        "b2".into(),
        base + ms(20),
    );
    assert_eq!(rendered, vec!["a1".to_string(), "b1".to_string()]);

    // call-a's window opened at t=0, call-b's at t=10: they close one tick
    // apart, and each flush carries that call's own newest snapshot.
    let due = throttle.take_due(base + ms(150));
    assert_eq!(due, vec![("call-a".to_string(), "a2".to_string())]);
    let due = throttle.take_due(base + ms(160));
    assert_eq!(due, vec![("call-b".to_string(), "b2".to_string())]);
}

// ---------------------------------------------------------------------------
// 6. The flush budget bounds ONE install batch and resumes the rest at once
// ---------------------------------------------------------------------------

#[test]
fn flush_budget_installs_at_most_max_and_resumes_the_rest() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    // Three concurrent calls (a wide partial-render burst): each first
    // snapshot renders immediately, each second one parks and closes its
    // window at t = 150.
    for call_id in ["call-a", "call-b", "call-c"] {
        stream(
            &mut throttle,
            &mut rendered,
            call_id,
            format!("{call_id}-first"),
            base,
        );
        stream(
            &mut throttle,
            &mut rendered,
            call_id,
            format!("{call_id}-parked"),
            base + ms(10),
        );
    }
    assert_eq!(rendered.len(), 3, "each call's first snapshot renders");

    // One budget slot: a single call installs, the other two stay parked AND
    // due — each renderer run can cost the 2 s callback deadline, so a wide
    // burst must not be installed in one batch.
    let due = throttle.take_due_limited(base + ms(160), 1);
    assert_eq!(due.len(), 1, "budget 1 installs exactly one call per flush");
    assert!(due[0].1.ends_with("-parked"));
    throttle.note_rendered(&due[0].0, base + ms(160));
    // The leftovers keep their old window: the loop's next wait is ZERO, so
    // the next flush runs immediately instead of sleeping on a stale
    // deadline.
    assert_eq!(
        throttle.next_due_in(base + ms(160)),
        Some(Duration::ZERO),
        "a still-due payload must wake the loop at once"
    );

    // The second slice (production budget) drains the remaining two: the
    // budget bounds ONE batch, it never strands a due call.
    let due = throttle.take_due_limited(base + ms(161), 2);
    assert_eq!(
        due.len(),
        2,
        "the rest of the burst drains on the next slice"
    );
    let mut ids: Vec<&str> = due.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    assert_ne!(ids[0], ids[1], "one payload per call, never two of one");
    for (call_id, payload) in &due {
        assert!(payload.ends_with("-parked"), "newest snapshot per call");
        assert!(
            payload.starts_with(call_id.as_str()),
            "a flush never swaps payloads between calls"
        );
        throttle.note_rendered(call_id, base + ms(161));
    }
    assert_eq!(
        throttle.next_due_in(base + ms(161)),
        None,
        "nothing is parked once the batch drained"
    );
    assert!(throttle.take_due(base + ms(10_000)).is_empty());
}

#[test]
fn flush_budget_only_counts_due_payloads() {
    let mut throttle = ToolRenderThrottle::new(WINDOW);
    let base = Instant::now();
    let mut rendered: Vec<String> = Vec::new();

    // call-a's window closed long ago; call-b parked only 10 ms ago and is
    // not due yet.
    stream(&mut throttle, &mut rendered, "call-a", "a1".into(), base);
    stream(
        &mut throttle,
        &mut rendered,
        "call-a",
        "a2".into(),
        base + ms(10),
    );
    stream(
        &mut throttle,
        &mut rendered,
        "call-b",
        "b1".into(),
        base + ms(140),
    );
    stream(
        &mut throttle,
        &mut rendered,
        "call-b",
        "b2".into(),
        base + ms(150),
    );

    // A budget of 1 still installs call-a; the not-yet-due call-b neither
    // consumes the slot nor leaks into the batch.
    let due = throttle.take_due_limited(base + ms(160), 1);
    assert_eq!(due, vec![("call-a".to_string(), "a2".to_string())]);
    // The remaining parked payload (window opened at call-b's t = 140
    // render) has 130 ms to go: the loop sleeps until its own deadline, not
    // a zero-wake spin.
    assert_eq!(throttle.next_due_in(base + ms(160)), Some(ms(130)));
    let due = throttle.take_due_limited(base + ms(300), 1);
    assert_eq!(due, vec![("call-b".to_string(), "b2".to_string())]);
}
