use super::*;

impl Spacer {
    pub fn new(rows: usize) -> Self {
        Self { rows }
    }
}

impl Component for Spacer {
    fn render(&self, width: usize) -> Vec<String> {
        vec![" ".repeat(width); self.rows]
    }

    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        for _ in 0..self.rows {
            push_blank(out, width);
        }
    }
}
