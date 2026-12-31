use super::*;

/// [`json_payload_bytes`] for an object map (also the shape a tool call's
/// arguments are stored in, so the call path does not build a `Value`).
pub(crate) fn json_map_payload_bytes(map: &serde_json::Map<String, serde_json::Value>) -> usize {
    2 + map
        .iter()
        .map(|(key, item)| key.len() + 3 + json_payload_bytes(item))
        .sum::<usize>()
}

/// Payload bytes of one entry (see the module note above): the cheap size
/// proxy the window budget sums. Every payload the entry keeps resident is
/// counted — tool-call arguments and result `details` included, since a
/// `write`/`edit` call holds its whole file body there and a preview/result
/// clone can hold another copy. Images count their base64 data: the block
/// owns it, so a flat per-image estimate would let one large attachment
/// bypass the window budget.
pub fn entry_payload_bytes(entry: &ChatEntry) -> usize {
    use pir_core::ai::types::ContentBlock;
    match entry {
        ChatEntry::User(text) => text.len(),
        ChatEntry::Assistant(message) => message
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.text.len(),
                ContentBlock::Thinking(thinking) => thinking.thinking.len(),
                ContentBlock::ToolCall(call) => {
                    call.id.len()
                        + call.name.len()
                        + 2
                        + call
                            .arguments
                            .iter()
                            .map(|(key, value)| key.len() + 3 + json_payload_bytes(value))
                            .sum::<usize>()
                        + call.thought_signature.as_ref().map_or(0, String::len)
                        + call.namespace.as_ref().map_or(0, String::len)
                        + call.arguments_error.as_ref().map_or(0, String::len)
                        + 32
                }
                ContentBlock::Image(image) => image.data.len() + image.mime_type.len(),
            })
            .sum(),
        ChatEntry::ToolExecution {
            call_id,
            tool_name,
            args,
            output,
            details,
            preview,
            images,
            ..
        } => {
            output.len()
                + tool_name.len()
                + call_id.as_ref().map_or(0, String::len)
                + json_payload_bytes(args)
                + details.as_deref().map_or(0, json_payload_bytes)
                + preview.as_ref().map_or(0, |preview| {
                    preview.args_key.len()
                        + preview.diff.as_ref().map_or(0, String::len)
                        + preview.error.as_ref().map_or(0, String::len)
                })
                + images
                    .iter()
                    .map(|image| image.data.len() + image.mime_type.len())
                    .sum::<usize>()
                + 64
        }
        ChatEntry::Notice { text, .. } => text.len(),
        ChatEntry::Raw { lines, .. } => lines.iter().map(String::len).sum(),
        ChatEntry::Streaming { thinking, text, .. } => thinking.len() + text.len(),
    }
}

/// Payload bytes of the entry window `[start, end)`.
pub fn window_payload_bytes(entries: &[ChatEntry], start: usize, end: usize) -> usize {
    entries[start.min(end)..end]
        .iter()
        .map(entry_payload_bytes)
        .sum()
}

/// Inline capacity of [`EntryDelta::changed_ranges`] (P2-2). Deliberately
/// small: one drained batch names a handful of entries (a background tool
/// settling plus the live tail); a pathological fan-out falls back to the
/// bounding box, i.e. the old behavior.
pub(crate) const ENTRY_DELTA_RANGE_CAP: usize = 4;

impl EntryDelta {
    pub fn is_empty(&self) -> bool {
        self.changed.is_none() && self.appended_from.is_none()
    }

    /// Exact mutated ranges (sorted, disjoint, non-adjacent). Empty when the
    /// delta was built as a literal with only [`Self::changed`] set; callers
    /// then refresh that bounding box instead.
    #[doc(hidden)]
    pub fn changed_ranges(&self) -> &[(usize, usize)] {
        &self.changed_ranges[..usize::from(self.changed_range_count)]
    }

    pub fn note_changed(&mut self, index: usize) {
        self.note_range(index, index.saturating_add(1));
    }

    pub fn note_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.changed = Some(match self.changed {
            Some((old_start, old_end)) => (old_start.min(start), old_end.max(end)),
            None => (start, end),
        });
        self.insert_changed_range(start, end);
    }

    /// Insert `[start, end)` into the sorted range set, coalescing every
    /// overlapping or ADJACENT range so a run of per-entry notes stays one
    /// range. A set that would exceed [`ENTRY_DELTA_RANGE_CAP`] distinct
    /// ranges collapses to its bounding box (a superset: still correct, just
    /// coarser).
    fn insert_changed_range(&mut self, start: usize, end: usize) {
        let mut merged = (start, end);
        // One slot of slack so the overflow case can be detected before it
        // would write past the inline array.
        let mut out = [(0usize, 0usize); ENTRY_DELTA_RANGE_CAP + 1];
        let mut len = 0;
        let mut placed = false;
        for &(range_start, range_end) in self.changed_ranges() {
            if range_end < merged.0 {
                out[len] = (range_start, range_end);
                len += 1;
            } else if range_start > merged.1 {
                if !placed {
                    out[len] = merged;
                    len += 1;
                    placed = true;
                }
                out[len] = (range_start, range_end);
                len += 1;
            } else {
                merged = (merged.0.min(range_start), merged.1.max(range_end));
            }
        }
        if !placed {
            out[len] = merged;
            len += 1;
        }
        if len > ENTRY_DELTA_RANGE_CAP {
            let bounds = self.changed.unwrap_or(merged);
            self.changed_ranges[0] = bounds;
            for slot in &mut self.changed_ranges[1..] {
                *slot = (0, 0);
            }
            self.changed_range_count = 1;
            return;
        }
        self.changed_ranges[..len].copy_from_slice(&out[..len]);
        for slot in &mut self.changed_ranges[len..] {
            *slot = (0, 0);
        }
        self.changed_range_count = len as u8;
    }

    pub fn note_appended(&mut self, from: usize) {
        self.appended_from = Some(match self.appended_from {
            Some(old) => old.min(from),
            None => from,
        });
    }
}

/// The cheap per-entry identity [`PayloadCache`] keys on: the fields that
/// [`entry_payload_bytes`] actually sums, without traversing any JSON string
/// bodies. String payloads contribute their length; structured payloads
/// contribute their cached allocation identity (an update replaces the
/// `Arc`), so an unchanged entry costs a handful of pointer/length reads.
pub(crate) fn entry_payload_revision(entry: &ChatEntry) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut hash = FNV_OFFSET;
    let mut mix = |value: u64| {
        hash = (hash ^ value).wrapping_mul(FNV_PRIME);
    };
    match entry {
        ChatEntry::User(text) => {
            mix(1);
            mix(text.as_ptr() as usize as u64);
            mix(text.len() as u64);
        }
        ChatEntry::Assistant(message) => {
            mix(2);
            mix(Arc::as_ptr(message) as usize as u64);
            // `ContentBlock` text/thinking lengths are part of the byte
            // budget; a same-Arc mutation is impossible (the payload is
            // immutable behind the Arc), but include block count so a
            // rebuilt message with a recycled pointer still misses.
            mix(message.content.len() as u64);
        }
        ChatEntry::ToolExecution {
            call_id,
            tool_name,
            args,
            output,
            details,
            preview,
            images,
            ..
        } => {
            mix(3);
            mix(call_id.as_ref().map_or(0, |id| id.len() as u64));
            mix(tool_name.len() as u64);
            mix(Arc::as_ptr(args) as usize as u64);
            mix(output.as_ptr() as usize as u64);
            mix(output.len() as u64);
            mix(details
                .as_ref()
                .map_or(0, |value| Arc::as_ptr(value) as usize as u64));
            if let Some(preview) = preview {
                mix(preview.args_key.as_ptr() as usize as u64);
                mix(preview.args_key.len() as u64);
                mix(preview.diff.as_ref().map_or(0, |diff| {
                    (diff.as_ptr() as usize as u64) ^ (diff.len() as u64)
                }));
                mix(preview.error.as_ref().map_or(0, |error| {
                    (error.as_ptr() as usize as u64) ^ (error.len() as u64)
                }));
            }
            mix(Arc::as_ptr(images) as usize as u64);
            mix(images.len() as u64);
        }
        ChatEntry::Notice { text, .. } => {
            mix(4);
            mix(text.as_ptr() as usize as u64);
            mix(text.len() as u64);
        }
        ChatEntry::Raw { lines, .. } => {
            mix(5);
            mix(lines.as_ptr() as usize as u64);
            mix(lines.len() as u64);
            mix(lines.iter().map(String::len).sum::<usize>() as u64);
        }
        ChatEntry::Streaming { thinking, text, .. } => {
            mix(6);
            mix(thinking.as_ptr() as usize as u64);
            mix(thinking.len() as u64);
            mix(text.as_ptr() as usize as u64);
            mix(text.len() as u64);
        }
    }
    hash
}

/// Render identity of one entry: the fields [`ChatContainer::set_entries`]
/// compares through its private `EntryTag` / `ToolTag` / `RawRender::tag`
/// (owned text by buffer, shared payloads by `Arc` pointer, and the scalars
/// `is_error`, `duration_ms`, `pending`, `started_at`, `live`), folded into one
/// hash. Unlike [`entry_payload_revision`], this is NOT a byte-budget identity:
/// a pending→settled tool flip or an elapsed-duration update moves it even
/// when every payload pointer and length stays put. The transcript window's
/// installed-slice key uses it so an in-place render-state change reinstalls
/// the container instead of leaving the old pending/settled paint on screen.
///
/// [`ChatContainer::set_entries`]: crate::app::ChatContainer::set_entries
#[doc(hidden)]
pub fn entry_render_revision(entry: &ChatEntry) -> u64 {
    use std::hash::{Hash, Hasher};

    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

    fn mix_text(mix: &mut impl FnMut(u64), text: &str) {
        mix(text.as_ptr() as usize as u64);
        mix(text.len() as u64);
    }
    fn mix_optional_string(mix: &mut impl FnMut(u64), text: Option<&String>) {
        match text {
            Some(text) => {
                mix(1);
                mix(text.as_ptr() as usize as u64);
                mix(text.len() as u64);
                mix(text.capacity() as u64);
            }
            None => mix(0),
        }
    }
    fn mix_optional_arc(mix: &mut impl FnMut(u64), value: Option<&serde_json::Value>) {
        match value {
            Some(value) => {
                mix(1);
                mix(value as *const serde_json::Value as usize as u64);
            }
            None => mix(0),
        }
    }
    fn mix_instant(mix: &mut impl FnMut(u64), instant: Option<std::time::Instant>) {
        match instant {
            Some(instant) => {
                // `Instant` is opaque; its `Hash` impl is stable across calls
                // for the same instant, which is exactly the identity the
                // retained-child diff compares.
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                instant.hash(&mut hasher);
                mix(1);
                mix(hasher.finish());
            }
            None => mix(0),
        }
    }

    let mut hash = FNV_OFFSET;
    let mut mix = |value: u64| {
        hash = (hash ^ value).wrapping_mul(FNV_PRIME);
    };
    match entry {
        ChatEntry::User(text) => {
            mix(1);
            mix(text.as_ptr() as usize as u64);
            mix(text.len() as u64);
            mix(text.capacity() as u64);
        }
        ChatEntry::Assistant(message) => {
            mix(2);
            mix(Arc::as_ptr(message) as usize as u64);
            mix(message.content.len() as u64);
        }
        ChatEntry::ToolExecution {
            call_id,
            tool_name,
            args,
            output,
            is_error,
            blocked,
            duration_ms,
            pending,
            details,
            started_at,
            preview,
            images,
        } => {
            mix(3);
            mix(*blocked as u64);
            mix_optional_string(&mut mix, call_id.as_ref());
            mix_text(&mut mix, tool_name);
            mix(tool_name.capacity() as u64);
            mix(Arc::as_ptr(args) as usize as u64);
            mix(output.as_ptr() as usize as u64);
            mix(output.len() as u64);
            mix(u64::from(*is_error));
            match duration_ms {
                Some(duration) => {
                    mix(1);
                    mix(*duration);
                }
                None => mix(0),
            }
            mix(u64::from(*pending));
            mix_optional_arc(&mut mix, details.as_deref());
            mix_instant(&mut mix, *started_at);
            match preview {
                Some(preview) => {
                    mix(1);
                    mix_text(&mut mix, &preview.args_key);
                    mix(preview.args_key.capacity() as u64);
                    match &preview.diff {
                        Some(diff) => {
                            mix(1);
                            mix_text(&mut mix, diff);
                        }
                        None => mix(0),
                    }
                    match preview.first_changed_line {
                        Some(line) => {
                            mix(1);
                            mix(line as u64);
                        }
                        None => mix(0),
                    }
                    match &preview.error {
                        Some(error) => {
                            mix(1);
                            mix_text(&mut mix, error);
                        }
                        None => mix(0),
                    }
                }
                None => mix(0),
            }
            mix(Arc::as_ptr(images) as usize as u64);
            mix(images.len() as u64);
        }
        ChatEntry::Notice { kind, text } => {
            mix(4);
            mix(*kind as u64);
            mix(text.as_ptr() as usize as u64);
            mix(text.len() as u64);
            mix(text.capacity() as u64);
        }
        ChatEntry::Raw { lines, render, .. } => {
            mix(5);
            mix(lines.as_ptr() as usize as u64);
            mix(lines.len() as u64);
            match render {
                Some(render) => {
                    mix(1);
                    let (call_id, expanded, width, theme, pending, default_shell) = render.tag();
                    mix(call_id as u64);
                    mix(u64::from(expanded));
                    mix(width as u64);
                    mix(theme);
                    mix(u64::from(pending));
                    mix(u64::from(default_shell));
                    // `RawRender::tag` predates the error background as a
                    // retained-child input: a Raw default-shell block can flip
                    // `is_error` in place after it already settled (same
                    // lines/pending/shell). Fold it in here so the installed
                    // slice identity cannot skip that repaint. (`Raw` blocks
                    // are rebuilt from the entry when their block identity
                    // moves; see `ChatBlockCache`.)
                    if let crate::app::RawRender::Tool(tool) = render {
                        mix(u64::from(tool.is_error));
                    } else {
                        mix(0);
                    }
                }
                None => mix(0),
            }
        }
        ChatEntry::Streaming {
            live,
            thinking,
            text,
        } => {
            mix(6);
            mix(u64::from(*live));
            mix_text(&mut mix, thinking);
            mix(thinking.capacity() as u64);
            mix_text(&mut mix, text);
            mix(text.capacity() as u64);
        }
    }
    hash
}
