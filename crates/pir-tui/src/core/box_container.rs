use super::*;

impl BoxContainer {
    pub fn new(
        padding_x: usize,
        padding_y: usize,
        bg: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            children: Vec::new(),
            padding_x,
            padding_y,
            bg: Arc::new(bg),
        }
    }

    pub fn add_child(&mut self, component: impl Component + 'static) {
        self.children.push(Box::new(component));
    }
}

impl Component for BoxContainer {
    fn render(&self, width: usize) -> Vec<String> {
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let left = " ".repeat(self.padding_x);
        let right = " ".repeat(self.padding_x);
        let mut lines = Vec::new();
        for _ in 0..self.padding_y {
            lines.push(ansi::apply_background_to_line("", width, self.bg.as_ref()));
        }
        for child in &self.children {
            for line in child.render(content_width) {
                let with_margins = format!("{left}{line}{right}");
                lines.push(ansi::apply_background_to_line(
                    &with_margins,
                    width,
                    self.bg.as_ref(),
                ));
            }
        }
        for _ in 0..self.padding_y {
            lines.push(ansi::apply_background_to_line("", width, self.bg.as_ref()));
        }
        lines
    }

    /// Direct-write path: children write their rows straight into the canvas
    /// (migrated ones without any intermediate line buffer) and this
    /// container then margins + paints each of those rows in place. Row for
    /// row byte-identical to [`Component::render`].
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let left = " ".repeat(self.padding_x);
        let right = " ".repeat(self.padding_x);
        let bg = Some(self.bg.as_ref());
        for _ in 0..self.padding_y {
            out.push("");
            super::paint_row(out.line_mut(), width, bg);
        }
        for child in &self.children {
            let start = out.len();
            child.render_into(content_width, out);
            let end = out.len();
            for index in start..end {
                let row = out.line_at(index);
                row.insert_str(0, &left);
                row.push_str(&right);
                super::paint_row(row, width, bg);
            }
        }
        for _ in 0..self.padding_y {
            out.push("");
            super::paint_row(out.line_mut(), width, bg);
        }
    }

    fn invalidate(&self) {
        for child in &self.children {
            child.invalidate();
        }
    }
}

// ---------------------------------------------------------------------------
// Asynchronous terminal output (W10-I)
// ---------------------------------------------------------------------------
//
// W9-A: `Terminal::write` used to do `stdout.write_all` + `flush` while the
// caller (the UI thread, from `app.core.render()`) held the output mutex. A
// console in QuickEdit/selection, or a blocked ConPTY pipe, blocks the write
// syscall forever and freezes the whole event loop with it. Output now goes
// through a dedicated `pir-tui-writer` thread and a bounded frame queue:
// `write` only enqueues owned bytes (never performs I/O), so a stalled sink
// can no longer stall rendering. When the queue is full the OLDEST pending
// frame is dropped — the newest frame is what the user needs to see.
// Setup/teardown sequences use [`Terminal::write_sync`], which bypasses the
// queue, so a congested writer can never swallow a terminal restore.
