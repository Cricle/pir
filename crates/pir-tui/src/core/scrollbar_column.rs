use super::*;

impl ReservedScrollbarColumn {
    pub fn new(child: impl Component + 'static, reserve: bool) -> Self {
        Self {
            child: Box::new(child),
            reserve,
            live_reserve: None,
        }
    }

    /// [`ReservedScrollbarColumn::new`] with a live reserve flag
    /// (`fullscreen && fullscreenScrollbar == always`), toggled by a runtime
    /// TUI-mode switch.
    pub fn with_live_flag(
        child: impl Component + 'static,
        reserve: bool,
        live: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            child: Box::new(child),
            reserve,
            live_reserve: Some(live),
        }
    }

    fn reserves(&self) -> bool {
        match &self.live_reserve {
            Some(flag) => flag.load(Ordering::SeqCst),
            None => self.reserve,
        }
    }
}

impl Component for ReservedScrollbarColumn {
    fn render(&self, width: usize) -> Vec<String> {
        let content_width = if self.reserves() && width > 1 {
            width - 1
        } else {
            width
        };
        let lines = self.child.render(content_width);
        if content_width == width {
            return lines;
        }
        lines.into_iter().map(|line| format!("{line} ")).collect()
    }

    /// Direct-write path: the child renders straight into the canvas at the
    /// reserved content width and every row it wrote gains the one trailing
    /// space the `render` path appends (`format!("{line} ")`) — appended in
    /// place, so the wrapper allocates no line buffer of its own. Row for row
    /// byte-identical to [`Component::render`]: the same `content_width`
    /// guard, and a non-reserving wrapper (`content_width == width`) leaves
    /// the child's rows untouched exactly like the early return above.
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let content_width = if self.reserves() && width > 1 {
            width - 1
        } else {
            width
        };
        let start = out.len();
        self.child.render_into(content_width, out);
        if content_width == width {
            return;
        }
        for index in start..out.len() {
            out.line_at(index).push(' ');
        }
    }

    /// The wrapper adds only the reserve column / trailing space on top of the
    /// child rows, so its revision is the child's plus the live reserve flag.
    fn content_revision(&self) -> Option<u64> {
        let child = self.child.content_revision()?;
        Some(mix_content_revision(child, u64::from(self.reserves())))
    }

    /// Propagate the child's block decomposition with the reserve flag folded
    /// into every block revision; the padding is applied per block in
    /// [`Self::render_block_into`].
    fn content_blocks(&self) -> Option<std::sync::Arc<[u64]>> {
        let reserve = u64::from(self.reserves());
        let blocks: Vec<u64> = super::child_block_revisions(self.child.as_ref())?
            .iter()
            .copied()
            .map(|revision| mix_content_revision(revision, reserve))
            .collect();
        Some(blocks.into())
    }

    fn render_block_into(&self, index: usize, width: usize, out: &mut Rows<'_>) {
        let content_width = if self.reserves() && width > 1 {
            width - 1
        } else {
            width
        };
        let start = out.len();
        // Always delegate to the child's block renderer: a child that only
        // exposes a whole-component revision uses the trait's default
        // `render_block_into` (a whole render, exactly its single synthesized
        // block), so no per-block `content_blocks()` expansion is needed.
        self.child.render_block_into(index, content_width, out);
        if content_width != width {
            for row in start..out.len() {
                out.line_at(row).push(' ');
            }
        }
    }

    fn invalidate(&self) {
        self.child.invalidate();
    }
}
