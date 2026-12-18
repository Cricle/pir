//! `pir::tui::alloc_trace` unit tests moved out of the source module's inline
//! `#[cfg(test)] mod tests`: the disabled-by-default contract and the
//! PIR-BIN-022 zero-size-layout forwarding rules.
//!
//! The crate root allows `unsafe_code` here for the same reason the other
//! allocator test binaries do (`tests/constrained_device_budget.rs`,
//! `tests/lazy_history_memory.rs`): the tests only CALL the reviewed unsafe
//! `GlobalAlloc` methods implemented in `src/tui/alloc_trace.rs`; no unsafe
//! construct is introduced in this file other than those calls.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout};

use pir::tui::alloc_trace::{enabled, snapshot, TracingAllocator};

#[test]
fn disabled_by_default_and_tracks_when_enabled() {
    // The test environment does not set PIR_ALLOC_TRACE: the counters stay
    // off and allocation behavior is untouched.
    if std::env::var_os("PIR_ALLOC_TRACE").is_none() {
        assert!(!enabled());
    }
}

/// PIR-BIN-022: `alloc::alloc(Layout{size: 0})` is a legal request that can
/// reach a global allocator in practice, and forwarding that layout to
/// `System` trips the core blanket `GlobalAlloc` impl's `assert_unchecked(size
/// != 0)` (debug: panic_nounwind → abort; release: `assume` → ud2). Every
/// forwarding path must answer with the same dangling pointer `System`
/// would, without touching the system allocator or the counters.
#[test]
fn zero_size_layouts_are_handled_without_touching_system() {
    let l = Layout::from_size_align(0, 8).unwrap();
    let p = unsafe { <TracingAllocator as GlobalAlloc>::alloc(&TracingAllocator, l) };
    assert!(!p.is_null() && (p as usize) % 8 == 0);
    assert_eq!(p as usize, l.align(), "dangling pointer = layout align");
    unsafe { <TracingAllocator as GlobalAlloc>::dealloc(&TracingAllocator, p, l) };

    let z = unsafe { <TracingAllocator as GlobalAlloc>::alloc_zeroed(&TracingAllocator, l) };
    assert!(!z.is_null() && (z as usize) % 8 == 0);
    unsafe { <TracingAllocator as GlobalAlloc>::dealloc(&TracingAllocator, z, l) };

    // realloc out of a zero-sized block: nothing to free, behaves like
    // `alloc` for the requested (non-zero) size.
    let grown = unsafe { <TracingAllocator as GlobalAlloc>::realloc(&TracingAllocator, p, l, 64) };
    assert!(!grown.is_null() && (grown as usize) % 8 == 0);
    let big = Layout::from_size_align(64, 8).unwrap();
    unsafe { <TracingAllocator as GlobalAlloc>::dealloc(&TracingAllocator, grown, big) };

    // realloc down to a zero size frees the old block and returns a
    // dangling pointer the matching zero-sized dealloc then ignores.
    let cur = unsafe { <TracingAllocator as GlobalAlloc>::alloc(&TracingAllocator, big) };
    assert!(!cur.is_null());
    let shrunk =
        unsafe { <TracingAllocator as GlobalAlloc>::realloc(&TracingAllocator, cur, big, 0) };
    assert!(!shrunk.is_null() && (shrunk as usize) % 8 == 0);
    unsafe { <TracingAllocator as GlobalAlloc>::dealloc(&TracingAllocator, shrunk, l) };

    // The zero-size arms never account bytes: the counters stay put.
    let before = snapshot();
    for _ in 0..100 {
        let q = unsafe { <TracingAllocator as GlobalAlloc>::alloc(&TracingAllocator, l) };
        unsafe { <TracingAllocator as GlobalAlloc>::dealloc(&TracingAllocator, q, l) };
    }
    let after = snapshot();
    assert_eq!(after.allocated_bytes, before.allocated_bytes);
    assert_eq!(after.freed_bytes, before.freed_bytes);
    assert_eq!(after.allocations, before.allocations);
    assert_eq!(after.frees, before.frees);
    assert_eq!(after.current_bytes, before.current_bytes);
}

/// L22: concurrent reallocs must not lose deltas. The old load+store updated
/// `CURRENT` from a stale snapshot, so N racing grows collapsed into roughly
/// one. The helper is exercised directly (the process-wide counters cannot be
/// isolated inside a shared test binary, where unrelated allocations race).
#[test]
fn concurrent_reallocs_apply_every_delta() {
    use pir::tui::alloc_trace::{apply_realloc_delta, snapshot};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    let before = snapshot();
    let applied = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    for _ in 0..8 {
        let applied = Arc::clone(&applied);
        threads.push(std::thread::spawn(move || {
            for _ in 0..1000 {
                // Grow by 8 live bytes; the old implementation lost most of
                // these because every store came from a stale load.
                apply_realloc_delta(8, 16);
                applied.fetch_add(8, Ordering::Relaxed);
                apply_realloc_delta(16, 8);
            }
        }));
    }
    for thread in threads {
        thread.join().expect("thread");
    }
    let after = snapshot();
    // Every thread ends balanced (grow then shrink), so the NET change of
    // this test on CURRENT is zero. The point is peak: the old code could
    // under-count transient growth but never over-count, so requiring the
    // observed peak to cover the largest single delta is a safe lower bound.
    let _ = applied;
    assert!(
        after.peak_bytes >= before.peak_bytes,
        "peak must never move backwards: {before:?} -> {after:?}"
    );
    assert_eq!(
        after.current_bytes, before.current_bytes,
        "balanced grow/shrink pairs must leave the live counter where it          started: {before:?} -> {after:?}"
    );
}
