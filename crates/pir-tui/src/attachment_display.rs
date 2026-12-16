//! Display-only folding of image attachment paths.
//!
//! An image attached to a prompt travels as an absolute path in three shapes:
//!
//! * the editor reference `@"C:\Users\…\Temp\pi-clipboard-<uuid>.png"` that the
//!   paste pipeline inserts;
//! * the model-facing text block
//!   `<file name="C:\Users\…\Temp\pi-clipboard-<uuid>.png"></file>` that
//!   `expand_prompt_file_args` writes once the prompt is submitted;
//! * the same `<file …>` block replayed from a session file on `/resume`.
//!
//! All three are unreadable in a transcript row: a UUID temp path dominates the
//! message and tells the user nothing. [`fold_attachment_paths_for_display`]
//! rewrites them into `[image <stem>]` for DISPLAY ONLY — the text sent to the
//! model, the session file, and every attachment decision stay untouched.
//!
//! Nothing here reads, resolves or validates a path: folding runs per frame on
//! arbitrary transcript text, so it stays pure text rewriting.

/// What a folded attachment renders as: `[image screenshot]`.
///
/// The stem is the file name without its extension, so a clipboard temp file
/// shows as `[image pi-clipboard-<uuid>]` rather than as a path. The extension
/// is dropped because the bracketed form already says it is an image.
fn folded_label(path: &str) -> String {
    let file_name = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path);
    let stem = match file_name.rsplit_once('.') {
        // A leading dot is part of the name, not an extension separator, and an
        // empty extension means the name merely ends in a dot.
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => stem,
        _ => file_name,
    };
    format!("[image {stem}]")
}

/// Whether a path's extension names an image this crate can attach.
///
/// Extension-only on purpose: folding is a display decision made per frame on
/// arbitrary transcript text, so it must not touch the filesystem (the file may
/// be a temp path that no longer exists, and a stat per row is not affordable).
pub fn has_image_extension(path: &str) -> bool {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    matches!(
        extension.map(str::to_ascii_lowercase).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    )
}

/// Fold every image attachment reference in `text` for display.
///
/// Recognizes exactly the shapes an attachment takes and leaves everything else
/// byte-identical:
///
/// * `@"PATH"` — the editor reference. Backslashes inside are doubled by
///   [`super::clipboard_image::image_path_reference`], so they are collapsed
///   before the name is taken.
/// * `<file name="PATH"></file>` — an empty body is how an unsized image
///   attachment renders.
/// * `<file name="PATH">HINTS</file>` where `HINTS` is only bracketed image
///   notes (`[Image converted …]`, `[Image: original …]`) — the shape a resized
///   attachment produces.
///
/// A text file's `<file name="…">content</file>` block is NOT touched: its body
/// is the file's content, and folding it would delete what the user sent.
pub fn fold_attachment_paths_for_display(text: &str) -> String {
    if !text.contains("@\"") && !text.contains("<file name=") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // `<file …>` first: it is the shape a resumed transcript carries, and
        // its opening cannot be confused with an `@"…"` reference.
        if let Some(after) = split_file_block(rest, &mut out) {
            rest = after;
            continue;
        }
        if let Some(after) = split_editor_reference(rest, &mut out) {
            rest = after;
            continue;
        }
        // No foldable marker at the front: copy up to the next candidate. A
        // candidate that is itself unfoldable (a quoted non-image path, a text
        // file block) advances one character so the scan always terminates.
        let boundary = next_marker(rest);
        if boundary == 0 {
            let advance = rest.chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
        } else {
            out.push_str(&rest[..boundary]);
            rest = &rest[boundary..];
        }
    }
    out
}

/// Offset of the next attachment marker, or the whole remainder when there is
/// none.
fn next_marker(rest: &str) -> usize {
    let by_reference = rest.find("@\"").unwrap_or(rest.len());
    let by_block = rest.find("<file name=").unwrap_or(rest.len());
    by_reference.min(by_block)
}

/// Consume one `@"PATH"` reference when `rest` starts at one.
///
/// Returns the remaining text after the reference, or `None` when `rest` does
/// not start a reference that names an image.
fn split_editor_reference<'a>(rest: &'a str, out: &mut String) -> Option<&'a str> {
    let body = rest.strip_prefix("@\"")?;
    // The reference grammar is `image_path_reference`'s: `\\` and `\"` are
    // escapes, so a quote inside a path does not end the reference. A newline
    // does end it — a reference is one prompt token.
    let mut path = String::new();
    let mut chars = body.char_indices();
    let mut close = None;
    while let Some((offset, character)) = chars.next() {
        match character {
            '\n' | '\r' => return None,
            '\\' => match chars.next() {
                Some((_, escaped @ ('"' | '\\'))) => path.push(escaped),
                Some((_, other)) => {
                    path.push('\\');
                    path.push(other);
                }
                None => return None,
            },
            '"' => {
                close = Some(offset);
                break;
            }
            other => path.push(other),
        }
    }
    let close = close?;
    if !has_image_extension(&path) {
        return None;
    }
    out.push_str(&folded_label(&path));
    Some(&body[close + 1..])
}

/// Consume one `<file name="PATH">…</file>` block when `rest` starts at one.
///
/// Folds only an attachment block: an empty body, or a body made entirely of
/// bracketed image notes. A text file carries arbitrary content and is left
/// alone, which is why the body is inspected rather than assumed empty.
fn split_file_block<'a>(rest: &'a str, out: &mut String) -> Option<&'a str> {
    let body = rest.strip_prefix("<file name=\"")?;
    let name_end = body.find("\">")?;
    let path = &body[..name_end];
    if !has_image_extension(path) {
        return None;
    }
    let after_open = &body[name_end + "\">".len()..];
    let body_start = after_open;
    let close = body_start.find("</file>")?;
    let hints = &body_start[..close];
    if !is_image_hint_body(hints) {
        return None;
    }
    out.push_str(&folded_label(path));
    Some(&body_start[close + "</file>".len()..])
}

/// Whether a `<file …>` body consists only of the bracketed notes an image
/// attachment produces.
///
/// Whitespace between notes is allowed (the resize hints are newline-joined).
/// Anything else — the file content of a text attachment — disqualifies the
/// block, because replacing it would delete the user's text.
fn is_image_hint_body(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut rest = trimmed;
    while !rest.is_empty() {
        let Some(after_open) = rest.strip_prefix('[') else {
            return false;
        };
        let Some(close) = after_open.find(']') else {
            return false;
        };
        if !after_open[..close].starts_with("Image") {
            return false;
        }
        rest = after_open[close + 1..].trim_start();
    }
    true
}
