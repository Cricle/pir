//! Cache-waste accounting guards, moved out of
//! `agent_session/stats.rs` (source-hygiene gate: inline test modules are
//! forbidden in `src/`). The counter-ceiling arithmetic is reached through the
//! crate's `#[doc(hidden)] pub` test seam because the helper itself is private.

use pir_core::agent_session::prompt_tokens_saturating_for_tests;
use pir_core::ai::types::Usage;

/// A usage row at the counter ceiling: the pre-fix `input + cache_read +
/// cache_write` panicked here (`attempt to add with overflow`, debug) and
/// wrapped (release). It must clamp instead.
#[test]
fn prompt_tokens_saturates_at_u64_max() {
    let usage = Usage {
        input: u64::MAX,
        cache_read: u64::MAX,
        cache_write: u64::MAX,
        ..Default::default()
    };
    assert_eq!(prompt_tokens_saturating_for_tests(&usage), u64::MAX);
}

#[test]
fn prompt_tokens_sums_normal_rows() {
    let usage = Usage {
        input: 10,
        cache_read: 20,
        cache_write: 30,
        output: 40,
        ..Default::default()
    };
    assert_eq!(prompt_tokens_saturating_for_tests(&usage), 60);
}
