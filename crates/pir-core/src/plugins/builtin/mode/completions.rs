//! `/mode` argument completion.
//!
//! The mode label space is plugin-defined, so a fixed TUI list would
//! advertise modes a host does not have and miss a plugin's. The provider
//! reads the live registry on every request (`ModeState::mode_labels`), which
//! is also why it is registered in `on_context` rather than `register`.

use std::sync::Arc;

use super::*;
use crate::plugins::services::{ArgumentCompletions, AutocompleteItem, ServiceFuture};

/// Argument completion for `/mode`.
pub(super) struct ModeArgumentCompletions {
    state: Arc<ModeState>,
}

impl ModeArgumentCompletions {
    pub(super) fn new(state: Arc<ModeState>) -> Self {
        Self { state }
    }
}

impl ArgumentCompletions for ModeArgumentCompletions {
    fn complete(&self, prefix: &str) -> ServiceFuture<'static, Vec<AutocompleteItem>> {
        let mut labels = self.state.mode_labels();
        // The baseline and the two pseudo-arguments are not definitions, but
        // they are valid `/mode` input.
        let mut values: Vec<String> = vec!["normal".to_owned(), "auto".to_owned()];
        values.append(&mut labels);
        values.push("--json".to_owned());
        let prefix = prefix.to_ascii_lowercase();
        Box::pin(async move {
            let mut items: Vec<AutocompleteItem> = values
                .into_iter()
                .filter(|value| value.to_ascii_lowercase().starts_with(&prefix))
                .map(|value| AutocompleteItem::new(value.clone(), value))
                .collect();
            items.sort_by(|left, right| left.value.cmp(&right.value));
            items.dedup_by(|left, right| left.value == right.value);
            items
        })
    }
}
