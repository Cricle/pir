#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// Whether a MIME type renders as text (upstream `isTextMimeType`).
pub(crate) fn is_text_mime_type(mime_type: Option<&str>) -> bool {
    let Some(mime_type) = mime_type else {
        return false;
    };
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    base.starts_with("text/")
        || base == "application/json"
        || base.ends_with("+json")
        || base.ends_with("+xml")
}
