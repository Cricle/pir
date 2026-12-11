//! Shared truncation utilities for tool outputs.
//!
//! Rust port of upstream `core/tools/truncate.ts`: two independent limits —
//! whichever is hit first wins (lines, default 2000; bytes, default 50 KB).
//! Head truncation suits file reads; tail truncation suits shell output.
//! Never returns partial lines, except the tail-truncation edge case where
//! the FIRST retained line alone exceeds the byte limit.

pub use crate::text::{
    format_size, tool_output_limits, tool_output_max_bytes, tool_output_max_lines, TruncatedBy,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

/// The result of a truncation pass (mirrors upstream `TruncationResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// Tail truncation only: the first retained line was cut mid-line.
    pub last_line_partial: bool,
    /// Tail truncation only: byte size of the original final line (footer).
    pub last_line_bytes: usize,
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl TruncationResult {
    /// The tool-details JSON (upstream `TruncationResult` interface,
    /// camelCase keys): `details.truncation` on read/bash/grep/find/ls.
    /// `firstLineExceedsLimit` mirrors upstream's head-truncation edge case
    /// (nothing was kept because the first line alone exceeded the byte
    /// limit); `truncatedBy` is `null` when not truncated.
    ///
    /// SIZE NOTE: `content` makes `details.truncation` a second on-disk copy
    /// of the retained tail (`content` on the message is the first, plus the
    /// `[Showing lines …]` footer). Upstream persists the whole
    /// `TruncationResult` the same way
    /// (`packages/coding-agent/src/core/tools/bash.ts:338-356`), so the
    /// duplicate is pi-session parity and is kept. No TUI path reads it —
    /// [`crate::tui::messages`] reads only the counters (`truncated`,
    /// `truncatedBy`, `outputLines`, `totalLines`, `maxBytes`,
    /// `firstLineExceedsLimit`) — but offline readers of a pi session file
    /// (and upstream's own exports) get the tail from here.
    pub fn to_details_json(&self) -> serde_json::Value {
        serde_json::json!({
            "content": self.content,
            "truncated": self.truncated,
            "truncatedBy": self.truncated_by.map(|by| match by {
                TruncatedBy::Lines => "lines",
                TruncatedBy::Bytes => "bytes",
            }),
            "totalLines": self.total_lines,
            "totalBytes": self.total_bytes,
            "outputLines": self.output_lines,
            "outputBytes": self.output_bytes,
            "lastLinePartial": self.last_line_partial,
            "firstLineExceedsLimit": self.truncated && self.output_lines == 0,
            "maxLines": self.max_lines,
            "maxBytes": self.max_bytes,
        })
    }
}

/// Keep the FIRST max_lines lines within max_bytes.
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let core = crate::text::truncate_head_core(
        content,
        crate::text::split_truncate_lines(content).len(),
        content.len(),
        max_lines,
        max_bytes,
    );
    TruncationResult {
        content: core.content,
        truncated: core.truncated,
        truncated_by: core.truncated_by,
        total_lines: core.total_lines,
        total_bytes: core.total_bytes,
        output_lines: core.output_lines,
        output_bytes: core.output_bytes,
        last_line_partial: false,
        last_line_bytes: 0,
        max_lines: core.max_lines,
        max_bytes: core.max_bytes,
    }
}

/// Whitespace-only line (upstream `isBlankLine`: `line.trim().length === 0`).
fn is_blank_line(line: &str) -> bool {
    line.trim().is_empty()
}

/// Keep the LAST max_lines lines within max_bytes (shell output: errors and
/// final results live at the end). May return a partial first retained line
/// when that line alone exceeds the byte limit.
pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let total_bytes = content.len();
    let lines = crate::text::split_truncate_lines(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncationResult {
            content: content.to_owned(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
            last_line_bytes: 0,
            max_lines,
            max_bytes,
        };
    }

    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;

    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let line_bytes = line.len() + if kept.is_empty() { 0 } else { 1 };
        if used + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            // Edge case (upstream truncate.ts:201-218): the line does not fit,
            // but when only BLANK lines were retained after it, dropping it
            // would leave the output as nothing but whitespace. Keep the end
            // of the oversized line instead. `remaining` accounts for the
            // newline this line would add when something precedes it.
            let remaining = max_bytes.saturating_sub(used + if kept.is_empty() { 0 } else { 1 });
            if kept.is_empty()
                || (!is_blank_line(line)
                    && kept.iter().all(|kept| is_blank_line(kept))
                    && remaining > 0)
            {
                // Longest char-boundary suffix within `remaining` bytes
                // (upstream `truncateStringToBytesFromEnd`; empty when the
                // trailing character alone exceeds it).
                let start = line
                    .char_indices()
                    .map(|(i, _)| i)
                    .find(|i| line.len() - *i <= remaining)
                    .unwrap_or(line.len());
                kept.push(&line[start..]);
                last_line_partial = true;
            }
            break;
        }
        used += line_bytes;
        kept.push(line);
    }
    // Collected back-to-front to keep the reverse scan cheap: `insert(0, ..)`
    // was quadratic in the retained line count.
    kept.reverse();

    let output = kept.join("\n");
    TruncationResult {
        output_bytes: output.len(),
        content: output,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: kept.len(),
        last_line_partial,
        last_line_bytes: lines.last().map(|l| l.len()).unwrap_or(0),
        max_lines,
        max_bytes,
    }
}

/// Bash result assembly, mirroring upstream `formatOutput`: the tail view plus
/// a footer pointing at the full-output temp file — or, when that file could
/// not be written, saying why (`BashResult.fullOutputError`).
pub fn format_shell_output(
    truncation: &TruncationResult,
    full_output_path: Option<&str>,
    full_output_error: Option<&str>,
    empty_text: &str,
) -> String {
    let mut text = if truncation.content.is_empty() {
        empty_text.to_owned()
    } else {
        truncation.content.clone()
    };
    if !truncation.truncated {
        return text;
    }
    let start_line = truncation.total_lines - truncation.output_lines + 1;
    let end_line = truncation.total_lines;
    // Upstream `formatOutput` renders `[Showing lines a-b of N. Full output:
    // <path>]` — exactly ONE space after the sentence period — and swaps the
    // whole clause for `Could not save the full output: <error>` when the file
    // was truncated but could not be written (`core/tools/bash.ts:377-392`).
    // `full` keeps its own leading space so the no-file case (a degraded
    // capture that recorded neither) still ends at `.` with no stray space.
    let full = match (full_output_path, full_output_error) {
        (Some(path), _) => format!(" Full output: {path}"),
        (None, Some(error)) => format!(" Could not save the full output: {error}"),
        (None, None) => String::new(),
    };
    if truncation.last_line_partial {
        text.push_str(&format!(
            "\n\n[Showing last {} of line {end_line} (line is {}).{full}]",
            format_size(truncation.output_bytes),
            format_size(truncation.last_line_bytes),
        ));
    } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}.{full}]",
            truncation.total_lines,
        ));
    } else {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit).{full}]",
            truncation.total_lines,
            format_size(truncation.max_bytes),
        ));
    }
    text
}
