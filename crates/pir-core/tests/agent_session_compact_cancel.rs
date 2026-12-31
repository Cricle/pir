//! Manual-compaction cancel-window regressions, moved out of
//! `agent_session/compact.rs` (source-hygiene gate: inline test modules are
//! forbidden in `src/`). Both helpers are private to the module, so the tests
//! reach them through the crate's `#[doc(hidden)] pub` test seams.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use pir_core::agent_session::{
    install_compaction_signal_for_tests, record_compaction_cancel_for_tests,
};
use pir_core::ai::types::AbortSignal;

/// rv-core-a P3: a cancel that lands BETWEEN the manual claim's CAS and
/// the fresh signal install must stop the compaction. `abort_compaction`'s
/// SESSION_COMPACTING branch records the request (and fires the current
/// signal); the install's re-check aborts the fresh signal the summarizer
/// pipeline is about to await.
#[test]
fn cancel_between_claim_and_install_reaches_the_fresh_signal() {
    let signal = Mutex::new(AbortSignal::new());
    let requested = AtomicBool::new(false);
    // The window: the claim is held (state SESSION_COMPACTING), no fresh
    // signal installed yet. This is exactly what `abort_compaction` runs.
    record_compaction_cancel_for_tests(&requested, &signal);
    assert!(signal.lock().expect("signal").is_aborted());
    // `compact()` now installs the fresh signal: the recorded cancel must
    // abort it, or the summarizer would run to completion.
    let fresh = install_compaction_signal_for_tests(&signal, &requested);
    assert!(
        fresh.is_aborted(),
        "the cancel recorded in the claim→install window must stop the compaction"
    );
    assert!(!requested.load(Ordering::SeqCst), "the request is consumed");
    assert!(
        signal.lock().expect("signal").is_aborted(),
        "the session's installed signal is the cancelled one"
    );
}

/// Without a recorded cancel the fresh signal stays live (no spurious
/// abort), and the request flag is consumed.
#[test]
fn install_without_a_recorded_cancel_keeps_the_signal_live() {
    let signal = Mutex::new(AbortSignal::new());
    let requested = AtomicBool::new(false);
    let fresh = install_compaction_signal_for_tests(&signal, &requested);
    assert!(!fresh.is_aborted());
    assert!(!requested.load(Ordering::SeqCst));
}
