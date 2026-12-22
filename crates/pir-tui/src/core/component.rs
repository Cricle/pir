use super::*;

/// FNV-1a mix used by the aggregate content revisions (`Container`,
/// `ReservedScrollbarColumn`). Deterministic and allocation-free.
#[doc(hidden)]
pub(crate) fn mix_content_revision(state: u64, value: u64) -> u64 {
    (state ^ value).wrapping_mul(0x0000_0100_0000_01B3)
}

/// Append one blank row of `width` spaces — the `" ".repeat(width)` row the
/// pre-migration components allocated per frame.
pub(crate) fn push_blank(out: &mut Rows<'_>, width: usize) {
    out.push("");
    let row = out.line_mut();
    row.reserve(width);
    for _ in 0..width {
        row.push(' ');
    }
}

/// `ansi::pad_to_width` / `ansi::apply_background_to_line` in place: pad
/// `row` to `width` visible cells and, when a painter is installed, replace
/// the row with the painted copy. Byte-identical to the allocating helpers
/// (which the `render` methods keep using); only the row buffer is reused.
pub(crate) fn paint_row(
    row: &mut String,
    width: usize,
    bg: Option<&(dyn Fn(&str) -> String + Send + Sync)>,
) {
    let pad = width.saturating_sub(ansi::visible_width(row.as_str()));
    row.reserve(pad);
    for _ in 0..pad {
        row.push(' ');
    }
    if let Some(bg) = bg {
        let painted = bg(row.as_str());
        row.clear();
        row.push_str(&painted);
    }
}

// ---------------------------------------------------------------------------
// W11-C: main-screen mouse regions
// ---------------------------------------------------------------------------
