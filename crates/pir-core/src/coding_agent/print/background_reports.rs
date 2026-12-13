//! Text-mode background-call report helpers for the print host.
//!
//! Split out of `print.rs`: these four functions only shape
//! `SessionEvent`/`BackgroundCallStatus` values into stdout/stderr payloads.
//! Re-exported at `coding_agent::print::*` so every historical path stays.

use crate::agent_session::background::background_result_frame;
use crate::agent_session::{BackgroundCallStatus, SessionEvent};

/// The completion frame of one delivered `SessionEvent::BackgroundToolEnd`:
/// the exact bytes [`crate::agent_session::background`]'s
/// `background_result_frame` stored in the `backgroundToolResult` entry, so
/// the text surface and the transcript agree verbatim. `None` for any other
/// event.
pub fn background_frame_of(event: &SessionEvent) -> Option<String> {
    match event {
        SessionEvent::BackgroundToolEnd {
            call_id,
            tool_name,
            is_error,
            duration_ms,
            output,
            ..
        } => Some(background_result_frame(
            call_id,
            tool_name,
            *is_error,
            *duration_ms,
            output,
        )),
        _ => None,
    }
}

/// The text-mode stdout payload: the run's final assistant text followed by
/// one framed block per background completion the host observed (the
/// `backgroundToolResult` frames, in settle order), separated by one blank
/// line. The upstream text contract ("the final response only") stays the
/// FIRST block; the completion frames are appended so an out-of-run result is
/// visible on stdout instead of silently vanishing — upstream has no
/// counterpart to mirror here, and stderr would make the result invisible to
/// the piping consumer that asked for the run's output.
pub fn text_with_background_reports(text: &str, reports: &[SessionEvent]) -> String {
    let frames: Vec<String> = reports.iter().filter_map(background_frame_of).collect();
    if frames.is_empty() {
        return text.to_owned();
    }
    let joined = frames.join("\n\n");
    if text.trim().is_empty() {
        joined
    } else {
        format!("{text}\n\n{joined}")
    }
}

/// The exit-time abort diagnostic for one call, in the same
/// `BackgroundToolEnd` event shape every completion uses: `isError: true` (no
/// result was produced), the `reason` in both the output sentence and the
/// `details.aborted` marker, so a json consumer can tell an aborted call from
/// a failed one. There is no pir precedent for aborting a background call
/// mid-flight (the session's abort delivers nothing at all), but print is
/// EXITING — silence would be the only alternative to this frame.
pub fn background_abort_event(status: &BackgroundCallStatus, reason: &str) -> SessionEvent {
    SessionEvent::BackgroundToolEnd {
        call_id: status.call_id.clone(),
        tool_name: status.tool_name.clone(),
        // Keep the adoption-time attribution: an aborted nested detach still
        // belongs to its requesting call.
        parent_call_id: status.parent_call_id.clone(),
        is_error: true,
        duration_ms: None,
        output: format!(
            "Background tool call '{}' was aborted at print exit ({reason}); its result was not delivered.",
            status.tool_name
        ),
        // No result was produced, so there are no image/structured surfaces.
        images: Vec::new(),
        details: Some(serde_json::json!({
            "aborted": true,
            "reason": reason,
        })),
        structured_content: None,
        // No result was produced, so there is no handler-reported usage.
        usage: None,
    }
}

/// The stderr line for one call the print host aborted at exit (written in
/// both output modes: text mode has no frame stream, and json consumers
/// still deserve the human-readable trace).
pub fn background_abort_diagnostic(status: &BackgroundCallStatus, reason: &str) -> String {
    format!(
        "pir: background tool call '{}' ({}) aborted: {reason}",
        status.tool_name, status.call_id
    )
}

