//! Wave B #6: the per-session strict-tool rejection memory.
//!
//! Upstream `api/strict-tool-limits.ts:25-50`: Claude rejects a request whose
//! strict tools exceed its limits (20 strict tools, 16 optional/union params
//! across them), and the REJECTION is remembered per session. Later requests
//! of that session send `strict: "prefer"` tools non-strict right away,
//! because the tool set rarely changes between turns — retrying strict would
//! repeat the rejection, and flipping back to strict later would rewrite every
//! tool definition and miss the prompt cache.
//!
//! pir kept that decision in a single-request variable, so every retry and
//! every later turn in the same session paid the same rejection again.

use pir::ai::api::anthropic::{has_exceeded_strict_tool_limits, mark_strict_tool_limits_exceeded};

/// The memory is keyed by session id: a rejected session stays downgraded, a
/// sibling session is unaffected, and "no session" records nothing.
#[test]
fn the_strict_tool_rejection_is_remembered_per_session() {
    // Unique to this test so a sibling suite in the same merged harness cannot
    // observe them.
    let rejected = "strict-memory-rejected";
    let sibling = "strict-memory-sibling";

    assert!(!has_exceeded_strict_tool_limits(Some(rejected)));
    assert!(!has_exceeded_strict_tool_limits(Some(sibling)));

    mark_strict_tool_limits_exceeded(Some(rejected));
    assert!(
        has_exceeded_strict_tool_limits(Some(rejected)),
        "the session that was rejected is downgraded from now on"
    );
    assert!(
        !has_exceeded_strict_tool_limits(Some(sibling)),
        "the limits are per session, not process-wide"
    );

    // Recording the same session twice is idempotent.
    mark_strict_tool_limits_exceeded(Some(rejected));
    assert!(has_exceeded_strict_tool_limits(Some(rejected)));

    // "No session" never records anything.
    mark_strict_tool_limits_exceeded(None);
    assert!(!has_exceeded_strict_tool_limits(None));
}

/// An empty session id is "no session": the memory must not accumulate under
/// the empty key, which would downgrade every caller that passes one.
#[test]
fn an_empty_session_id_is_treated_as_absent() {
    mark_strict_tool_limits_exceeded(Some(""));
    assert!(
        !has_exceeded_strict_tool_limits(Some("")),
        "an empty id is not a session"
    );
    assert!(!has_exceeded_strict_tool_limits(None));
}
