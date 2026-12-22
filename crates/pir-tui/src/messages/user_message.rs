use super::*;

impl PlainUserText {
    fn new(text: String) -> Self {
        let char_count = text.chars().count();
        if char_count <= USER_MESSAGE_DISPLAY_MAX_CHARS {
            return Self { text };
        }
        let mut shown = String::with_capacity(USER_MESSAGE_DISPLAY_MAX_CHARS * 4 + 64);
        shown.extend(text.chars().take(USER_MESSAGE_DISPLAY_MAX_CHARS));
        shown.push_str(&format!(
            "\n… [{} characters omitted from the display; the full message was sent]",
            char_count - USER_MESSAGE_DISPLAY_MAX_CHARS
        ));
        Self { text: shown }
    }
}

impl Component for PlainUserText {
    fn render(&self, width: usize) -> Vec<String> {
        wrap_text_with_ansi(&self.text, width)
    }
}

impl UserMessageComponent {
    pub fn new(text: &str, output_pad: usize) -> Self {
        let theme = MarkdownTheme::default();
        let options = MarkdownOptions {
            preserve_ordered_list_markers: true,
            preserve_backslash_escapes: true,
            ..MarkdownOptions::default()
        };
        let mut boxed = BoxContainer::new(output_pad, 1, move |s: &str| {
            with_theme(|theme| theme.bg(ThemeColor::UserMessageBg, s))
        });
        // User text is replayed from the session file too (a poisoned session
        // must not re-inject on resume): sanitize before markdown parses it.
        let text = sanitize_terminal_text(text);
        if text.len() > USER_MESSAGE_PLAIN_RENDER_BYTES
            || (!text.contains('\n') && text.chars().count() > 4096)
        {
            boxed.add_child(PlainUserText::new(text.into_owned()));
        } else {
            boxed.add_child(Markdown::with_options(text.as_ref(), 0, 0, theme, options));
        }
        Self {
            boxed,
            cache: Mutex::new(None),
        }
    }
}

impl Component for UserMessageComponent {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Direct-write path: a steady frame re-pushes the memoized painted rows
    /// into the frame's recycled row buffers — no re-wrap, no repaint, no
    /// per-row allocation. A width or palette move rebuilds them through the
    /// box (byte-identical to the pre-memo rows).
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let generation = Theme::generation();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit = cache
            .as_ref()
            .is_some_and(|entry| entry.width == width && entry.theme_generation == generation);
        if !hit {
            // The rebuilt frame pool reuses the previous cache rows' buffers
            // (the miss is rare: width / palette only).
            let mut rows = match cache.take() {
                Some(entry) => entry.rows,
                None => Vec::new(),
            };
            {
                let mut canvas = Rows::new(&mut rows);
                canvas.rewind();
                self.boxed.render_into(width, &mut canvas);
                canvas.trim();
            }
            *cache = Some(UserMessageRowsCache {
                width,
                theme_generation: generation,
                rows,
            });
        }
        if let Some(entry) = &*cache {
            for row in &entry.rows {
                out.push(row);
            }
        }
    }

    fn invalidate(&self) {
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.boxed.invalidate();
    }
}

/// Parse a skill block from message text (upstream `parseSkillBlock`,
/// agent-session.ts:177-186).
///
/// The block must span the WHOLE message: the opening tag on the first line,
/// the closing tag on its own line, and an optional `\n\n`-separated user
/// message after it. Anything else stays a normal user message.
pub fn parse_skill_block(text: &str) -> Option<ParsedSkillBlock> {
    static PATTERN: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        // `^<skill name="…" location="…">\n<body>\n</skill>(?:\n\n<user>)?$`
        // — the exact upstream pattern, `[\s\S]` included so the body may
        // contain newlines. A pattern the engine refuses degrades to "no
        // block" (the message renders as plain user text) instead of
        // panicking the render path.
        regex::Regex::new(
            r#"^<skill name="([^"]+)" location="([^"]+)">\n([\s\S]*?)\n</skill>(?:\n\n([\s\S]+))?$"#,
        )
        .ok()
    });
    let captures = pattern.as_ref()?.captures(text)?;
    let user_message = captures
        .get(4)
        .map(|matched| matched.as_str().trim())
        .filter(|message| !message.is_empty())
        .map(str::to_owned);
    Some(ParsedSkillBlock {
        name: captures.get(1)?.as_str().to_owned(),
        location: captures.get(2)?.as_str().to_owned(),
        content: captures.get(3)?.as_str().to_owned(),
        user_message,
    })
}
