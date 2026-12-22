/// Default `codemode.inlineBudget` (upstream `SETTINGS_DEFAULTS`).
pub const DEFAULT_INLINE_BUDGET: u32 = 3000;

/// How much output one script may produce across BOTH kinds — `text()` and
/// `console.*` — before the script FAILS (upstream prelude-source.ts
/// `MAX_OUTPUT_CHARS = 16 * 1024 * 1024`). The host keeps all output until
/// the script ends, so without a limit a script that prints in a loop grows
/// the host's memory until it crashes.
///
/// The measure is the ONE the worker protocol frames: the JSON-escaped UTF-8
/// byte length the item contributes to its frame (the prelude counts
/// `JSON.stringify(item)`'s bytes minus the two quote bytes, mirroring
/// serde_json's escaping; the thread sandbox's host function receives the
/// decoded string, which the frame accounts as a superset). For plain ASCII
/// text this equals the plain byte count, and for escaped/multibyte text it
/// is an upper bound of the decoded size — so a payload admitted by this
/// budget always fits one worker frame ([`FRAME_ENVELOPE_MARGIN`]).
pub const MAX_OUTPUT_CHARS: usize = 16 * 1024 * 1024;

/// The envelope margin a protocol frame reserves beyond the output budget:
/// the JSON keys, frame kind, tool name, quote bytes and the trailing
/// newline of one frame line. Together with [`MAX_OUTPUT_CHARS`] it forms
/// the single frame-size definition ([`frame_line_cap`]).
pub const FRAME_ENVELOPE_MARGIN: usize = 4096;

/// The single frame-size definition: a worker protocol frame line may be at
/// most this many bytes (serialized JSON, escaping included, trailing
/// newline included). It is derived from the effective output budget
/// (`output_caps` — including the `PIR_CODEMODE_MAX_OUTPUT_CHARS` override),
/// so "a payload the output accounting admitted" and "a frame that fits" are
/// the same statement:
///
/// - the prelude admits an item only while its escaped size stays within the
///   budget, so the item's frame is `budget + envelope <= cap`;
/// - a 16 MiB payload (the default budget, the documented contract) is
///   therefore always transmittable as one frame, in both directions, for
///   both the worker process and (vacuously — no frames) the thread sandbox.
///
/// Both sides of the protocol evaluate this function against the same
/// inherited environment, so parent and child agree on the cap (the worker
/// module's `MAX_FRAME_LINE_BYTES` const is its default/no-override value).
pub fn frame_line_cap() -> usize {
    output_caps().0.saturating_add(FRAME_ENVELOPE_MARGIN)
}

/// How many output items (text + console calls) one script may produce
/// before the script FAILS (upstream prelude-source.ts
/// `MAX_OUTPUT_ITEMS = 100_000`); covers loops that print empty strings.
pub const MAX_OUTPUT_ITEMS: usize = 100_000;

/// `PIR_CODEMODE_MAX_OUTPUT_CHARS` / `PIR_CODEMODE_MAX_OUTPUT_ITEMS`
/// overrides (embedder/test seam), else the upstream defaults. Computed once
/// per script execution; a non-positive or unparseable value falls back.
pub(crate) fn output_caps() -> (usize, usize) {
    let chars = std::env::var("PIR_CODEMODE_MAX_OUTPUT_CHARS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(MAX_OUTPUT_CHARS);
    let items = std::env::var("PIR_CODEMODE_MAX_OUTPUT_ITEMS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(MAX_OUTPUT_ITEMS);
    (chars, items)
}

/// The failure a script that crossed the output caps gets (upstream's
/// `done()` error path: past the limits the script fails, so catching the
/// throw does not resume output).
pub(crate) fn output_limit_error(max_chars: usize, max_items: usize) -> String {
    format!(
        "script output exceeded the limit of {max_chars} characters or {max_items} text(), image(), and console calls. Print a summary instead, or write large data to a file with a tool."
    )
}
// ---------------------------------------------------------------------------
// Output accounting (upstream's output items, Rust side)
// ---------------------------------------------------------------------------

/// One script output item (upstream output protocol, text + console kinds).
#[derive(Debug, Clone)]
/// One buffered output item. Public for tests/ (the output-rendering
/// property test renders items directly, like upstream's codemode suite).
pub struct OutputItem {
    /// `text` or `console` (upstream `CodemodeOutputItem.type`).
    pub kind: &'static str,
    /// The item's text as the script produced it.
    pub text: String,
}

/// Shared output buffer: `text()`/`console.*` feed it through the host fn.
/// Total chars + items are tracked across BOTH kinds and capped (upstream
/// `MAX_OUTPUT_CHARS` / `MAX_OUTPUT_ITEMS`): past a cap further items are
/// refused (bounded memory) and the script is failed with the cap error
/// (upstream's `done()` error path). The prelude counts the items' ESCAPED
/// frame size (see [`MAX_OUTPUT_CHARS`]); this buffer counts the decoded
/// bytes it receives, which is a lower bound of that total — so for a
/// well-behaved prelude this defense layer can never trip before the
/// prelude's accounting, and it bounds the host memory even when a tampered
/// prelude bypasses the accounting.
pub(crate) struct OutputBuffer {
    items: Vec<OutputItem>,
    max_chars: usize,
    max_items: usize,
    total_chars: usize,
    total_items: usize,
    over_limit: bool,
}

impl OutputBuffer {
    pub(crate) fn new(max_chars: usize, max_items: usize) -> Self {
        Self {
            items: Vec::new(),
            max_chars,
            max_items,
            total_chars: 0,
            total_items: 0,
            over_limit: false,
        }
    }

    pub(crate) fn push(&mut self, kind: &'static str, text: String) {
        self.total_items = self.total_items.saturating_add(1);
        self.total_chars = self.total_chars.saturating_add(text.len());
        if self.total_chars > self.max_chars || self.total_items > self.max_items {
            // Refuse the item so the buffer stays bounded; the sandbox outcome
            // is failed with the cap error.
            self.over_limit = true;
            return;
        }
        self.items.push(OutputItem { kind, text });
    }

    /// Drain the buffered items plus whether a cap was exceeded.
    pub(crate) fn take(&mut self) -> (Vec<OutputItem>, bool) {
        (
            std::mem::take(&mut self.items),
            std::mem::take(&mut self.over_limit),
        )
    }
}

/// Render the buffered items into the model-visible output (upstream's
/// `==> text N/M <==` blocks and one `<console_output>` block).
///
/// The join is linear (upstream #10678 — `f11e50f72`): every part is appended
/// in place into one pre-sized buffer (no per-item re-concatenation of a
/// growing string, and no per-item temporary allocation), so a script with
/// tens of thousands of `text()` calls renders in one pass. Public for tests/.
pub fn render_output(items: &[OutputItem]) -> String {
    use std::fmt::Write as _;

    let text_items: Vec<&OutputItem> = items.iter().filter(|item| item.kind == "text").collect();
    let console_items: Vec<&OutputItem> =
        items.iter().filter(|item| item.kind == "console").collect();
    let total = text_items.len();
    let numbered = total > 1;
    // One allocation for the whole rendered output: the payload plus the
    // per-item block header / newline overhead.
    let mut out =
        String::with_capacity(items.iter().map(|item| item.text.len() + 32).sum::<usize>() + 32);
    for (index, item) in text_items.iter().enumerate() {
        if numbered {
            let _ = writeln!(out, "==> text {}/{} <==", index + 1, total);
        }
        out.push_str(&item.text);
        out.push('\n');
    }
    if !console_items.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("<console_output>\n");
        for item in console_items {
            out.push_str(&item.text);
            out.push('\n');
        }
        out.push_str("</console_output>");
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}
