//! Process-wide one-shot handoff of the CLI's `PIR_CHECK` value.
//!
//! `--check` reaches the plugin host through the process environment because
//! the CLI and the session share one process (the same channel `--perf-profile`
//! uses). The value must be consumed by exactly ONE session: a foreman worker
//! is a child session in the same process and must not inherit the parent's
//! gate.
//!
//! Consuming used to mean `std::env::remove_var`, which is unsound while other
//! threads read the environment. This module leaves the variable alone and
//! remembers the last value it handed out instead; a second session observing
//! the same value gets nothing. Child PROCESSES clear the variable themselves
//! (`env_remove("PIR_CHECK")`), so a spawned worker never sees it at all.

use std::sync::{Mutex, PoisonError};

/// The last raw `PIR_CHECK` value handed to a session.
static HANDED_OUT: Mutex<Option<String>> = Mutex::new(None);

/// Take the CLI's `PIR_CHECK` handoff once for this process/value.
///
/// Returns the raw (trimmed, non-empty) value the first time a session asks
/// for it, and `None` for every later session while the environment still
/// carries the same value. A NEW flag value (a later invocation reusing the
/// process, or a test pinning a different value) is delivered again.
pub fn take_check_handoff() -> Option<String> {
    let raw = std::env::var("PIR_CHECK").ok()?;
    let raw = raw.trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    let mut handed_out = HANDED_OUT.lock().unwrap_or_else(PoisonError::into_inner);
    if handed_out.as_deref() == Some(raw.as_str()) {
        return None;
    }
    *handed_out = Some(raw.clone());
    Some(raw)
}

/// Whether a `PIR_CHECK` handoff is still waiting to be consumed.
///
/// The print host uses this as its backstop: a non-empty value that no session
/// took means the `mode` builtin never ran, so the declared check would be
/// silently ignored.
pub fn check_handoff_pending() -> bool {
    let Ok(raw) = std::env::var("PIR_CHECK") else {
        return false;
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return false;
    }
    HANDED_OUT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_deref()
        != Some(raw)
}
