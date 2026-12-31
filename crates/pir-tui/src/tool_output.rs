//! The tool-output pager (`alt+o`).
//!
//! A collapsed tool block shows the first few and last few lines of its
//! output; Ctrl+O expands every block at once, which is heavy when one command
//! produced hundreds of lines. This overlay is the targeted read: it pages the
//! most recent tool call's full retained output in the editor slot, with the
//! same key language as the plan panel (`↑/↓`, PgUp/PgDn, `g`/`G`, Esc).
//!
//! The body is the block's in-memory output. A spill file
//! (`details.fullOutputPath`) is deliberately NOT re-read here: the transcript
//! already fetched it into the expanded block, the viewer must show exactly
//! what the transcript would, and a huge file must not be materialized by a
//! keypress that looked cheap.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::ansi::wrap_text_with_ansi;
use crate::theme::{with_theme, ThemeColor};

/// What the viewer pages. Everything it needs is captured at open time: the
/// block's output is an immutable `Arc<str>` by then, so a live re-read would
/// buy nothing but a lock per frame.
pub struct ToolOutputSource {
    /// The tool's name, as the call line spells it.
    pub tool_name: String,
    /// `Some(exit)` for a finished call; `None` while it still runs.
    pub exit: Option<i64>,
    /// The full retained output text (may carry ANSI styling).
    pub output: String,
    /// Whether the call failed. Drives the title's tone, not the text.
    pub is_error: bool,
    /// A plugin gate blocked the call (awaiting a decision).
    pub blocked: bool,
    /// The call's argument summary (the same `bash: ls`-style line the block
    /// shows), so the viewer says which invocation it is showing.
    pub call_line: String,
}

struct ToolOutputState {
    /// Hard-wrapped body rows, rebuilt when the width changes.
    rows: Vec<String>,
    /// The width `rows` was wrapped for.
    rows_width: usize,
    /// First visible row.
    offset: usize,
    /// Visible rows in the last render (the paging unit).
    viewport: usize,
    /// Set by `G`: jump to the end on the next render, once `viewport` is
    /// known.
    to_end: bool,
}

/// The `alt+o` tool-output overlay.
pub struct ToolOutputOverlay {
    source: ToolOutputSource,
    /// The row budget the dock last handed in. A cell rather than a render
    /// argument because the overlay is painted through the same
    /// `render_active_overlay` seam every selector uses, which has no height
    /// parameter; the dock stores the budget just before painting.
    height: AtomicUsize,
    state: Mutex<ToolOutputState>,
}

/// What one key did.
pub enum ToolOutputOutcome {
    /// Nothing changed (or the key is not ours).
    None,
    /// Esc / `q`: the caller drops the overlay.
    Close,
}

impl ToolOutputOverlay {
    /// Wrap `source` for `width` and start at the top: the head is what a
    /// user asking "what did it print" wants to see first.
    pub fn new(source: ToolOutputSource, width: usize) -> Self {
        let overlay = Self {
            source,
            height: AtomicUsize::new(0),
            state: Mutex::new(ToolOutputState {
                rows: Vec::new(),
                rows_width: 0,
                offset: 0,
                viewport: 0,
                to_end: false,
            }),
        };
        {
            let mut state = overlay
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.rows = wrap_body(&overlay.source.output, width.max(8));
            state.rows_width = width;
        }
        overlay
    }

    /// The tool name, for the opening notice.
    pub fn tool_name(&self) -> &str {
        &self.source.tool_name
    }

    /// Set the row budget the dock will paint into (0 = unbounded).
    pub fn set_height(&self, rows: usize) {
        self.height.store(rows, Ordering::Relaxed);
    }

    /// The rows for one frame: the title, the body window, and the key hint.
    ///
    /// `height` overrides the dock-set budget; `None` uses it. The caller's
    /// arithmetic stays in one place: this renderer uses the number verbatim,
    /// so a dock that reserves `rows - fixed` gets exactly that many rows.
    pub fn render(&self, width: usize, height: Option<usize>) -> Vec<String> {
        let height = height.or_else(|| {
            let stored = self.height.load(Ordering::Relaxed);
            (stored > 0).then_some(stored)
        });
        let width = width.max(8);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.rows_width != width {
            // A resize re-wraps rather than clipping: a viewer built for a
            // narrow terminal must not crop a wider one.
            state.rows = wrap_body(&self.source.output, width);
            state.rows_width = width;
        }
        let title = self.title_line();
        match height {
            Some(height) => {
                // title + blank + [body] + blank + hint. The two blanks are
                // part of the frame, so the fixed cost is 4 rows, not the 3 a
                // "no trailing blank" layout would spend.
                let fixed = 4usize;
                let viewport = height.saturating_sub(fixed).max(1);
                state.viewport = viewport;
                if state.to_end {
                    state.to_end = false;
                    state.offset = state.rows.len().saturating_sub(viewport);
                }
                let max_offset = state.rows.len().saturating_sub(viewport);
                state.offset = state.offset.min(max_offset);
                let range = if state.rows.len() > viewport {
                    format!(
                        "  [{}-{}/{}]",
                        state.offset + 1,
                        (state.offset + viewport).min(state.rows.len()),
                        state.rows.len()
                    )
                } else {
                    String::new()
                };
                let hint = self.hint_line(&range);
                let mut out = vec![clip(&title, width), String::new()];
                out.extend(state.rows.iter().skip(state.offset).take(viewport).cloned());
                out.push(String::new());
                out.push(clip(&hint, width));
                out
            }
            None => {
                // Unbounded (tests and any caller without a budget): every
                // row, framed the same way.
                let hint = self.hint_line("");
                let mut out = vec![clip(&title, width), String::new()];
                out.extend(state.rows.iter().cloned());
                out.push(String::new());
                out.push(clip(&hint, width));
                out
            }
        }
    }

    /// One key. Raw escape sequences arrive as chunks (the dock hands the
    /// component raw terminal input), so the arrows are matched textually.
    pub fn handle_key(&self, data: &str) -> ToolOutputOutcome {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let viewport = state.viewport.max(1) as isize;
        match data {
            "\u{1b}" | "q" | "Q" => return ToolOutputOutcome::Close,
            "\u{1b}[A" | "k" | "K" => {
                state.offset = state.offset.saturating_sub(1);
            }
            "\u{1b}[B" | "j" | "J" => {
                let max = state.rows.len().saturating_sub(state.viewport.max(1));
                state.offset = (state.offset + 1).min(max);
            }
            // PgUp/PgDn are the numeric `CSI 5~`/`CSI 6~` forms ONLY.
            // `CSI I`/`CSI O` are the xterm FOCUS IN/OUT reports (the exact
            // bytes `terminal_input::event_input_data` emits for
            // `Event::FocusGained`/`FocusLost`), and `ESC O` is also the SS3
            // introducer; neither may page. They, like every unknown chunk,
            // fall through to the no-op arm.
            "\u{1b}[5~" => {
                state.offset = state.offset.saturating_sub(viewport as usize);
            }
            "\u{1b}[6~" => {
                let max = state.rows.len().saturating_sub(state.viewport.max(1));
                state.offset = (state.offset + viewport as usize).min(max);
            }
            "\u{1b}[H" | "\u{1b}[1~" | "g" | "G" => {
                state.offset = 0;
            }
            "\u{1b}[F" | "\u{1b}[4~" => {
                state.to_end = true;
            }
            _ => {}
        }
        ToolOutputOutcome::None
    }

    /// The total wrapped-row count (tests and the range hint).
    pub fn row_count(&self, width: usize) -> usize {
        wrap_body(&self.source.output, width.max(8)).len()
    }

    fn title_line(&self) -> String {
        let status = if self.source.blocked && self.source.exit.is_none() {
            " · blocked".to_owned()
        } else {
            match self.source.exit {
                Some(code) if self.source.is_error || code != 0 => format!(" · exit {code}"),
                Some(_) => " · exit 0".to_owned(),
                // An agent-side tool result carries no exit status at all (the
                // bash tool only puts one in `details` when the output was
                // truncated); a finished call must still read as finished, and
                // "running" would be a lie about the block whose output this is.
                None if self.source.is_error => " · failed".to_owned(),
                None => " · done".to_owned(),
            }
        };
        with_theme(|theme| {
            let tone = if self.source.blocked {
                ThemeColor::Warning
            } else if self.source.is_error {
                ThemeColor::Error
            } else {
                ThemeColor::Accent
            };
            theme.fg(
                tone,
                &format!("Tool output · {}{status}", self.source.tool_name),
            )
        })
    }

    fn hint_line(&self, range: &str) -> String {
        // The keys lead: a narrow terminal must clip the invocation summary,
        // never the `Esc closes` the user needs to get back out. The scroll
        // range sits next to the keys for the same reason; `clip` grows the
        // row from the right, so the call line is what falls off.
        let mut text = "↑/↓ scroll · PgUp/PgDn page · g/G top/bottom · Esc closes".to_owned();
        text.push_str(range);
        let call = &self.source.call_line;
        if !call.trim().is_empty() {
            text.push_str("  ·  ");
            text.push_str(call);
        }
        with_theme(|theme| theme.fg(ThemeColor::Muted, &text))
    }
}

/// Wrap one output body for `width`.
///
/// Only a trailing newline is dropped: a command's output is worth showing
/// verbatim, blank rows included, because those blanks are often structure
/// (a failing test's separator, a diff's hunk gap).
fn wrap_body(output: &str, width: usize) -> Vec<String> {
    let trimmed = output.strip_suffix('\n').unwrap_or(output);
    if trimmed.is_empty() {
        return vec![with_theme(|theme| {
            theme.fg(ThemeColor::Muted, "(no output)")
        })];
    }
    // Trailing whitespace-only lines carry no information and cost a row each.
    let trimmed = trimmed.trim_end_matches(['\n', '\r', ' ']);
    wrap_text_with_ansi(trimmed, width)
}

/// Clip one styled line to `width` visible cells.
fn clip(text: &str, width: usize) -> String {
    crate::ansi::truncate_to_width(text, width, "…")
}

/// A one-line summary of the call that produced the output.
///
/// The transcript's block header builds this from a renderer; the viewer
/// needs only enough to identify the invocation, so it reads the two argument
/// fields almost every tool uses (`command`, then `path`) and falls back to
/// the bare tool name.
fn call_line(tool_name: &str, args: Option<&serde_json::Value>) -> String {
    let pick = |key: &str| {
        args.and_then(|args| args.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if let Some(command) = pick("command") {
        // One line's worth: the full command is already in the block.
        let command: String = command.chars().take(80).collect();
        return format!("$ {command}");
    }
    if let Some(path) = pick("path").or_else(|| pick("file_path")) {
        return format!("{tool_name}: {path}");
    }
    tool_name.to_owned()
}

/// Find the most recent tool block with output, newest first.
///
/// A block still running is skipped: its output is a partial snapshot the user
/// can already see live in the transcript, and paging a half-finished command
/// invites reading a stdout tail that has not been written yet.
pub fn latest_tool_output(entries: &[crate::app::ChatEntry]) -> Option<ToolOutputSource> {
    entries.iter().rev().find_map(|entry| {
        let crate::app::ChatEntry::ToolExecution {
            tool_name,
            output,
            is_error,
            blocked,
            pending,
            details,
            args,
            ..
        } = entry
        else {
            return None;
        };
        if *pending || output.is_empty() {
            return None;
        }
        // `details.exitCode` when the shell recorded its structured result, else
        // `args.exitCode` (a user `!` bash block carries the code there,
        // `terminal.rs`'s `run_user_bash`). An agent-side bash tool result has
        // neither unless its output was truncated; the title then says
        // `done`/`failed` rather than claiming the call still runs.
        let exit = details
            .as_ref()
            .and_then(|details| details.get("exitCode"))
            .and_then(serde_json::Value::as_i64)
            .or_else(|| args.get("exitCode").and_then(serde_json::Value::as_i64));
        let call_line = call_line(tool_name, Some(args.as_ref()));
        Some(ToolOutputSource {
            tool_name: tool_name.clone(),
            exit,
            output: output.to_string(),
            is_error: *is_error,
            blocked: *blocked,
            call_line,
        })
    })
}

#[cfg(test)]
mod pager_key_tests {
    use super::*;

    fn overlay(rows: usize) -> ToolOutputOverlay {
        let output = (0..rows)
            .map(|row| format!("line {row}"))
            .collect::<Vec<_>>()
            .join("\n");
        ToolOutputOverlay::new(
            ToolOutputSource {
                tool_name: "bash".to_owned(),
                exit: Some(0),
                output,
                is_error: false,
                blocked: false,
                call_line: "$ seq 0 40".to_owned(),
            },
            40,
        )
    }

    fn offset(pager: &ToolOutputOverlay) -> usize {
        pager
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .offset
    }

    /// A render with a 10-row dock budget pins `viewport` = 6 (10 - 4 fixed
    /// rows), which is the paging unit these tests move by.
    fn primed(rows: usize) -> ToolOutputOverlay {
        let pager = overlay(rows);
        let _ = pager.render(40, Some(10));
        pager
    }

    /// FIX-F25-2: the pager's key map. PgUp/PgDn are `CSI 5~`/`CSI 6~`; the
    /// focus reports `CSI I`/`CSI O` (what the encoder emits for
    /// `FocusGained`/`FocusLost`) are NOT page keys and must leave the
    /// offset alone, as does every unknown chunk.
    #[test]
    fn pager_key_map_ignores_focus_reports() {
        use crossterm::event::Event;

        let pager = primed(40);
        pager.handle_key("\u{1b}[6~");
        assert_eq!(offset(&pager), 6, "PgDn pages one viewport down");
        pager.handle_key("\u{1b}[5~");
        assert_eq!(offset(&pager), 0, "PgUp pages one viewport up");

        // The exact bytes the terminal-input encoder produces for the two
        // focus events, plus the plausible unknown variants.
        let gained = crate::terminal_input::event_input_data(&Event::FocusGained)
            .expect("focus-in has an input spelling");
        let lost = crate::terminal_input::event_input_data(&Event::FocusLost)
            .expect("focus-out has an input spelling");
        assert_eq!(gained, "\u{1b}[I");
        assert_eq!(lost, "\u{1b}[O");

        pager.handle_key("\u{1b}[6~");
        assert_eq!(offset(&pager), 6);
        for chunk in [
            gained.as_str(),
            lost.as_str(),
            "\u{1b}[1I",
            "\u{1b}[1;2O",
            "\u{1b}[O~",
            "\u{1b}[I~",
        ] {
            assert!(
                matches!(pager.handle_key(chunk), ToolOutputOutcome::None),
                "{chunk:?} must not close the pager"
            );
            assert_eq!(offset(&pager), 6, "{chunk:?} must not page");
        }
        pager.handle_key("\u{1b}[5~");
        assert_eq!(offset(&pager), 0, "PgUp is still the page key");
    }

    /// The rest of the map, so a future edit to the arms is caught here too.
    #[test]
    fn pager_key_map_arrows_top_bottom_and_close() {
        let pager = primed(40);
        assert!(matches!(
            pager.handle_key("\u{1b}[B"),
            ToolOutputOutcome::None
        ));
        assert_eq!(offset(&pager), 1, "Down scrolls one row");
        pager.handle_key("k");
        assert_eq!(offset(&pager), 0, "Up scrolls one row");
        pager.handle_key("\u{1b}[F");
        let _ = pager.render(40, Some(10));
        assert_eq!(offset(&pager), 34, "End jumps to the last page");
        pager.handle_key("g");
        assert_eq!(offset(&pager), 0, "g jumps to the top");
        assert!(matches!(
            pager.handle_key("\u{1b}"),
            ToolOutputOutcome::Close
        ));
        assert!(matches!(pager.handle_key("q"), ToolOutputOutcome::Close));
    }
}
