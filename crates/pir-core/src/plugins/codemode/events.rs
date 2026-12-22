/// Wire test for an `idle` event without parsing the line.
pub(crate) fn is_idle_event(line: &str) -> bool {
    line.starts_with(r#"{"type":"idle""#)
}

/// Wire test for a lifecycle event (`started` / `done`), which bypasses the
/// queue bound (see [`MAX_SANDBOX_EVENTS`]).
pub(crate) fn is_lifecycle_event(line: &str) -> bool {
    line.starts_with(r#"{"type":"started""#) || line.starts_with(r#"{"type":"done""#)
}

/// Wire test for a request the JS side AWAITS (`call` / `session`): dropping
/// it leaves the script parked on a promise that can never settle, so a full
/// queue must fail the waiting host call instead of losing the request (M29).
pub(crate) fn is_awaited_request(line: &str) -> bool {
    line.starts_with(r#"{"type":"call""#) || line.starts_with(r#"{"type":"session""#)
}

/// Wire test for the terminal `done` event. Popping it is what retires a run
/// (see [`next_extension_event`]).
pub(crate) fn is_done_event(line: &str) -> bool {
    line.starts_with(r#"{"type":"done""#)
}
