use super::*;

impl DynamicBorder {
    pub fn new() -> Self {
        Self
    }
}

impl Default for DynamicBorder {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for DynamicBorder {
    fn render(&self, width: usize) -> Vec<String> {
        let border = "─".repeat(width.max(1));
        vec![crate::with_theme(|t| {
            t.fg(crate::ThemeColor::Border, &border)
        })]
    }
}
