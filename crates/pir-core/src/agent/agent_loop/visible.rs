use super::*;

/// Borrowed, system-filtered view of a transcript for the `context` event
/// payload.
///
/// Serializes as the same JSON array a `Vec<Message>` of the visible messages
/// would, but without deep-cloning every message (tool-result file contents
/// included) into a temporary first. [`apply_extension_context`] keeps the
/// same view for its unchanged-transcript check, so the clone served no other
/// purpose.
pub(crate) struct VisibleTranscript<'a>(pub(crate) &'a [Message]);
