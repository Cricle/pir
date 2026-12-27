use super::*;

/// The text body of a custom message (string or `{type:"text"}` blocks).
pub(super) fn custom_message_body(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

impl MessageRenderer for GateMessageRenderer {
    fn render(&self, message: &Value, width: usize) -> RendererOutcome {
        let width = width.max(24);
        let body_raw = custom_message_body(message);
        let body_raw = body_raw.trim();
        // A gate message names its own mode by its shout prefix: the built-in
        // reviewer gate says FOREMAN, a mode with its own judge says EVIDENCE.
        // The renderer sees only the message, so the prefix is what it has.
        let title = match message.get("customType").and_then(Value::as_str) {
            Some(GATE_CUSTOM_TYPE) => {
                if body_raw.starts_with("EVIDENCE GATE:") {
                    "Evidence gate · judge required".to_owned()
                } else {
                    "Foreman gate · reviewer required".to_owned()
                }
            }
            Some(VERIFICATION_GATE_CUSTOM_TYPE) => {
                "Execution contract · verification required".to_owned()
            }
            Some(REPORT_CUSTOM_TYPE) => "Foreman delivery report".to_owned(),
            _ => self.fallback_title.to_owned(),
        };
        let mut lines: Vec<String> = Vec::new();
        lines.push(panel::clip(&format!("── {title} ──"), width));
        if !body_raw.is_empty() {
            // Drop the leading shout prefix when the title already says it:
            // `FOREMAN GATE: the latest worker…` reads as the message itself.
            let body = body_raw
                .strip_prefix("FOREMAN GATE: ")
                .or_else(|| body_raw.strip_prefix("EVIDENCE GATE: "))
                .or_else(|| body_raw.strip_prefix("EXECUTION CONTRACT: "))
                .or_else(|| body_raw.strip_prefix("DECLARED CHECK: "))
                .unwrap_or(body_raw);
            lines.push(String::new());
            lines.extend(panel::wrap_display(body, width, 200));
        }
        RendererOutcome {
            lines: Some(lines),
            text: None,
        }
    }
}

/// The dedicated foreman status band: one line under the editor.
///
/// A `WidgetFactory` rather than static text because static lines are padded
/// to the terminal width but never clipped — a long settings row would shove
/// the dock layout on a narrow terminal. A factory receives the real width on
/// every render, so [`panel::status_band`] can clip exactly once.
pub(super) struct ForemanBandWidget {
    /// The latest state, refreshed by the plugin on every status change.
    pub(super) snapshot: Arc<RwLock<panel::ForemanSnapshot>>,
}

impl crate::plugins::services::WidgetFactory for ForemanBandWidget {
    fn render(&self, context: &crate::plugins::services::FactoryRenderContext<'_>) -> Vec<String> {
        let snapshot = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // A normal session renders the lightweight session band; a mode
        // renders the mode band. `normal_band` returns `None` for a normal
        // snapshot with nothing to report, so a stale activation can never
        // paint an empty row.
        let line = if snapshot.mode().is_none() {
            panel::normal_band(&snapshot, context.width)
        } else {
            panel::status_band(&snapshot, context.width)
        };
        line.into_iter().collect()
    }
}
