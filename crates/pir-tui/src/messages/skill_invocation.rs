use super::*;

impl SkillInvocationComponent {
    pub fn new(
        block: &ParsedSkillBlock,
        output_pad: usize,
        tools_expanded: Arc<AtomicBool>,
    ) -> Self {
        let background =
            |text: &str| with_theme(|theme| theme.bg(ThemeColor::CustomMessageBg, text));
        // Skill blocks are parsed out of user messages (also replayed).
        let name = sanitize_terminal_text(&block.name);
        let content = sanitize_terminal_text(&block.content);
        // Collapsed: the single `[skill] name (ctrl+o to expand)` line.
        let mut collapsed = BoxContainer::new(output_pad, 1, background);
        collapsed.add_child(Text::with_padding(
            with_theme(|theme| {
                format!(
                    "{}{}{}",
                    theme.fg(
                        ThemeColor::CustomMessageLabel,
                        "\u{1b}[1m[skill]\u{1b}[22m "
                    ),
                    theme.fg(ThemeColor::CustomMessageText, name.as_ref()),
                    theme.fg(ThemeColor::Dim, " (ctrl+o to expand)"),
                )
            }),
            0,
            0,
        ));
        // Expanded: the label, then `**name**` + the body as markdown.
        let mut expanded = BoxContainer::new(output_pad, 1, background);
        expanded.add_child(Text::with_padding(
            with_theme(|theme| {
                theme.fg(ThemeColor::CustomMessageLabel, "\u{1b}[1m[skill]\u{1b}[22m")
            }),
            0,
            0,
        ));
        expanded.add_child(Markdown::with_options(
            format!("**{}**\n\n{}", name.as_ref(), content.as_ref()),
            0,
            0,
            MarkdownTheme::default(),
            MarkdownOptions::default(),
        ));
        Self {
            tools_expanded,
            collapsed,
            expanded,
        }
    }
}

impl Component for SkillInvocationComponent {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// The expansion posture is read live from the shared `app.tools.expand`
    /// cell, exactly like [`ToolExecutionComponent`], so a Ctrl+O toggle
    /// restyles the card on the current frame without a transcript rebuild.
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        if self.tools_expanded.load(Ordering::SeqCst) {
            self.expanded.render_into(width, out);
        } else {
            self.collapsed.render_into(width, out);
        }
    }

    fn invalidate(&self) {
        self.collapsed.invalidate();
        self.expanded.invalidate();
    }
}
