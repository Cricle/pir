use super::*;

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

thread_local! {
    /// `context_usage()` walks paid for by `push_session_context` on this
    /// thread. The P3-01 cache-hit short circuit is otherwise invisible to
    /// tests (the rebuilt payload is identical); this counter makes a
    /// regression that moves `context_usage()` back before the fingerprint
    /// check observable without timing a 10k-entry fixture.
    static CONTEXT_USAGE_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// R56 fragment-cache diagnostics: full fragment-set builds
    /// (structure change / first push) versus incremental extends paid by
    /// `serialize_projection_snapshot` on this thread. A steady append-only
    /// session must extend every push after the first.
    static FRAGMENT_FULL_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FRAGMENT_EXTENDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FRAGMENT_EXTENDS_CLONED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// R7 branch-text diagnostics: full branch renders versus append-extends
    /// paid by `push_session_context` on this thread. A steady append-only
    /// session must extend every push after the first.
    static BRANCH_TEXT_FULL_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static BRANCH_TEXT_EXTENDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// The session the counters above describe on this thread (rv-core-a P3).
    /// A snapshot push from a DIFFERENT session starts a fresh epoch, so the
    /// counters measure THIS session's snapshot work instead of accumulating
    /// across sequential sessions (the prior shape let a test observe whatever
    /// an earlier session on the same worker thread left behind).
    static METRICS_EPOCH: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Start a fresh per-session metrics epoch on this thread when `session` is
/// not the one the counters currently describe. `push_session_context*` calls
/// this on entry: the first push of a session resets every counter, later
/// pushes of the SAME session keep counting.
pub(in crate::agent_session) fn begin_session_metrics_epoch(session: String) {
    METRICS_EPOCH.with(|current| {
        let mut current = current.borrow_mut();
        if current.as_deref() != Some(session.as_str()) {
            *current = Some(session);
            reset_session_ctx_metrics();
        }
    });
}

/// Zero every per-session snapshot counter on this thread. The canonical
/// reset behind [`begin_session_metrics_epoch`]; the `*_for_test` seams keep
/// their own narrower resets.
pub(in crate::agent_session) fn reset_session_ctx_metrics() {
    CONTEXT_USAGE_CALLS.with(|calls| calls.set(0));
    FRAGMENT_FULL_BUILDS.with(|calls| calls.set(0));
    FRAGMENT_EXTENDS.with(|calls| calls.set(0));
    FRAGMENT_EXTENDS_CLONED.with(|calls| calls.set(0));
    BRANCH_TEXT_FULL_BUILDS.with(|calls| calls.set(0));
    BRANCH_TEXT_EXTENDS.with(|calls| calls.set(0));
}

/// One `share_metadata` result: the resolved system prompt plus the declared
/// tool entries (name, description, JSON schema) for the TUI `/share` and
/// `/bug` export payloads.
mod cache;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use cache::*;
mod tree;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tree::*;
mod branch_text;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use branch_text::*;
mod session_impl_a;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use session_impl_a::*;
mod session_impl_b;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use session_impl_b::*;
mod credentials;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use credentials::*;

#[cfg(test)]
mod metrics_epoch_tests {
    use super::*;

    /// rv-core-a P3: two sequential sessions get independent counters — the
    /// first push of a new session starts from zero, the same session keeps
    /// counting, and returning to an earlier session is a NEW epoch.
    #[test]
    fn sequential_sessions_get_independent_counters() {
        begin_session_metrics_epoch("session-a".to_owned());
        CONTEXT_USAGE_CALLS.with(|calls| calls.set(5));
        FRAGMENT_FULL_BUILDS.with(|calls| calls.set(3));

        begin_session_metrics_epoch("session-b".to_owned());
        assert_eq!(CONTEXT_USAGE_CALLS.with(|calls| calls.get()), 0);
        assert_eq!(FRAGMENT_FULL_BUILDS.with(|calls| calls.get()), 0);

        CONTEXT_USAGE_CALLS.with(|calls| calls.set(2));
        begin_session_metrics_epoch("session-b".to_owned());
        assert_eq!(
            CONTEXT_USAGE_CALLS.with(|calls| calls.get()),
            2,
            "the same session keeps counting"
        );

        begin_session_metrics_epoch("session-a".to_owned());
        assert_eq!(
            CONTEXT_USAGE_CALLS.with(|calls| calls.get()),
            0,
            "switching back is a fresh epoch, not the old session's totals"
        );
    }
}
