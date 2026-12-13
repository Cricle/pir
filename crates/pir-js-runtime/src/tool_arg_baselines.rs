//! The per-stream tool-argument baseline the `toolcall_delta` wire diffs on.
//!
//! Moved out of `pir-core`'s agent loop because the only consumer is the
//! extension runtime's message-update dispatcher. The type carries no agent
//! state: it stores the previous value of every tool-call argument map by
//! content index and answers "what changed" as a [`ToolArgumentDiff`].

#[derive(Debug, Default)]
pub struct ToolArgumentBaselines {
    /// Indexed by content index. A `Vec` instead of a `HashMap`: content
    /// indices are small dense integers, so the lookup is one bounds check and
    /// the table itself allocates once per stream, not once per tool call.
    arguments: Vec<Option<std::collections::BTreeMap<String, serde_json::Value>>>,
}

impl ToolArgumentBaselines {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every baseline (a stream's `start` re-anchors the JS accumulator).
    pub fn clear(&mut self) {
        self.arguments.clear();
    }

    /// The tri-state change between the stored baseline and `current`. The
    /// returned patch borrows `current` only, so the caller can serialize the
    /// wire and then apply the matching baseline update. A missing baseline is
    /// `Full` (the JS side has no previous block to patch against).
    pub fn diff<'a>(
        &self,
        index: usize,
        current: &'a std::collections::BTreeMap<String, serde_json::Value>,
    ) -> crate::runtime::ToolArgumentDiff<'a> {
        let Some(previous) = self.arguments.get(index).and_then(Option::as_ref) else {
            return crate::runtime::ToolArgumentDiff::Full;
        };
        crate::runtime::tool_argument_diff(previous, current)
    }

    /// Refresh the baseline after a shipped `Patch`: append only the suffix to
    /// the existing string value. No whole-map clone and no whole-string copy.
    pub fn commit_patch(
        &mut self,
        index: usize,
        current: &std::collections::BTreeMap<String, serde_json::Value>,
        patch: crate::runtime::ToolArgumentPatch<'_>,
    ) {
        let Some(previous) = self.arguments.get_mut(index).and_then(Option::as_mut) else {
            self.put(index, current.clone());
            return;
        };
        if let (
            Some(serde_json::Value::String(value)),
            Some(serde_json::Value::String(current_value)),
        ) = (previous.get_mut(patch.key), current.get(patch.key))
        {
            if current_value.starts_with(value.as_str()) {
                value.push_str(patch.tail);
            } else {
                // Defensive: the diff said suffix-only, but never leave a
                // stale baseline if a caller reused a mutated map.
                value.clone_from(current_value);
            }
        }
    }

    /// Refresh the baseline after a shipped full block: the map changed in a
    /// way the patch cannot express, so replace it wholesale.
    pub fn commit_replace(
        &mut self,
        index: usize,
        current: &std::collections::BTreeMap<String, serde_json::Value>,
    ) {
        if let Some(previous) = self.arguments.get_mut(index).and_then(Option::as_mut) {
            if previous != current {
                previous.clone_from(current);
            }
        } else {
            self.put(index, current.clone());
        }
    }

    pub fn put(
        &mut self,
        index: usize,
        arguments: std::collections::BTreeMap<String, serde_json::Value>,
    ) {
        if self.arguments.len() <= index {
            self.arguments.resize_with(index + 1, || None);
        }
        self.arguments[index] = Some(arguments);
    }

    pub fn forget(&mut self, index: usize) {
        if let Some(slot) = self.arguments.get_mut(index) {
            *slot = None;
        }
    }
}
