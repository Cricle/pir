use super::*;

impl Text {
    pub fn new(text: impl Into<String>) -> Self {
        Self::with_padding(text, 1, 0)
    }

    pub fn with_padding(text: impl Into<String>, padding_x: usize, padding_y: usize) -> Self {
        Self {
            text: Mutex::new(text.into()),
            padding_x,
            padding_y,
            bg: Mutex::new(None),
            rows: Mutex::new(None),
        }
    }

    pub fn set_text(&self, text: impl Into<String>) {
        *self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = text.into();
    }

    pub fn get_text(&self) -> String {
        self.text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_bg(&self, bg: Option<BgPainter>) {
        *self
            .bg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = bg;
    }

    fn bg_fn(&self) -> Option<BgPainter> {
        self.bg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// The uncached row builder behind [`TextRowsCache`]: the same rows the
/// painted path writes into the canvas, materialized as owned lines for the
/// memo slot.
fn text_rows_uncached(text: &str, width: usize, padding_x: usize, padding_y: usize) -> Vec<String> {
    let padding_x = padding_x.min(width.saturating_sub(1) / 2);
    let content_width = width.saturating_sub(padding_x * 2).max(1);
    let normalized: std::borrow::Cow<'_, str> = if text.contains('\t') {
        std::borrow::Cow::Owned(text.replace('\t', "   "))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let wrapped = ansi::wrap_text_with_ansi(&normalized, content_width);
    let left = " ".repeat(padding_x);
    let right = " ".repeat(padding_x);
    let mut lines = Vec::with_capacity(padding_y * 2 + wrapped.len());
    for _ in 0..padding_y {
        lines.push(" ".repeat(width));
    }
    for wrapped_line in wrapped {
        let mut row = String::with_capacity(width);
        row.push_str(&left);
        row.push_str(&wrapped_line);
        row.push_str(&right);
        super::paint_row(&mut row, width, None);
        lines.push(row);
    }
    for _ in 0..padding_y {
        lines.push(" ".repeat(width));
    }
    lines
}

impl Component for Text {
    /// The trait's owned-line form: the same rows, built through
    /// [`Component::render_into`] in a fresh pool (the canvas path is the
    /// component's only row builder, so the two forms cannot drift).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Direct-write path: same rows as [`Component::render`], each one built
    /// in a pooled row buffer instead of a fresh `String` (and no `Vec` for
    /// the frame). An UNPAINTED component answers from the rows memo
    /// ([`TextRowsCache`]): a steady frame copies the stored rows into the
    /// canvas without re-wrapping the text at all. A painter is an arbitrary
    /// closure with no cheap key, so the painted posture renders fresh exactly
    /// as before.
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let padding_x = self.padding_x.min(width.saturating_sub(1) / 2);
        let content_width = width.saturating_sub(padding_x * 2).max(1);
        // Read the painter (and release its guard) before the text lock: no
        // lock is held across a (possibly extension-supplied) bg closure.
        let bg = self.bg_fn();
        // Borrow the stored text for the wrap instead of `get_text()`'s
        // clone.
        let text = self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if text.trim().is_empty() {
            return;
        }
        if bg.is_none() {
            let mut rows = self
                .rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let hit = rows.as_ref().is_some_and(|cache| {
                cache.width == width
                    && cache.padding_x == self.padding_x
                    && cache.padding_y == self.padding_y
                    && cache.text == *text
            });
            if !hit {
                *rows = Some(TextRowsCache {
                    text: text.clone(),
                    width,
                    padding_x: self.padding_x,
                    padding_y: self.padding_y,
                    rows: text_rows_uncached(&text, width, self.padding_x, self.padding_y),
                });
            }
            if let Some(cache) = rows.as_ref() {
                for row in &cache.rows {
                    out.push(row);
                }
            }
            return;
        }
        // Painted posture (memo never serves a painter): the pre-memo
        // direct-write row loop, byte for byte.
        // Only a text that really contains a tab pays for the three-space
        // expansion; the common case borrows the stored buffer.
        let wrapped = {
            let normalized: std::borrow::Cow<'_, str> = if text.contains('\t') {
                std::borrow::Cow::Owned(text.replace('\t', "   "))
            } else {
                std::borrow::Cow::Borrowed(text.as_str())
            };
            ansi::wrap_text_with_ansi(&normalized, content_width)
        };
        // The wrap is owned; release the text lock before the (possibly
        // extension-supplied) painter runs.
        drop(text);
        let left = " ".repeat(padding_x);
        let right = " ".repeat(padding_x);
        let bg = bg.as_deref();
        for _ in 0..self.padding_y {
            push_blank(out, width);
        }
        for wrapped_line in wrapped {
            out.push("");
            let row = out.line_mut();
            row.push_str(&left);
            row.push_str(&wrapped_line);
            row.push_str(&right);
            super::paint_row(row, width, bg);
        }
        for _ in 0..self.padding_y {
            push_blank(out, width);
        }
    }
}
