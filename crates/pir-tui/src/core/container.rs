use super::*;

impl Container {
    pub fn new() -> Self {
        Self::default()
    }

    fn invalidate_block_layout(&self) {
        *self
            .block_layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn add_child(&mut self, component: impl Component + 'static) {
        self.children.push(Box::new(component));
        self.invalidate_block_layout();
    }

    pub fn remove_child(&mut self, index: usize) {
        if index < self.children.len() {
            self.children.remove(index);
            self.invalidate_block_layout();
        }
    }

    /// Number of children currently held (the transcript diff indexes into
    /// this; see `ChatContainer::set_entries`).
    pub fn child_count(&self) -> usize {
        self.children.len()
    }

    /// Insert one child at `index` (clamped to the end). The transcript diff
    /// rebuilds a middle band while keeping the children after it, so the
    /// new block has to land *before* the retained tail instead of appending.
    pub fn insert_child(&mut self, index: usize, component: impl Component + 'static) {
        let index = index.min(self.children.len());
        self.children.insert(index, Box::new(component));
        self.invalidate_block_layout();
    }

    /// Replace `remove` children starting at `index` with `insert`, in one
    /// splice (the transcript diff's only structural operation: the changed
    /// entries' children are rebuilt, every retained child keeps its
    /// position and its render caches).
    pub fn splice_children(
        &mut self,
        index: usize,
        remove: usize,
        insert: Vec<Box<dyn Component>>,
    ) {
        let index = index.min(self.children.len());
        let end = (index + remove).min(self.children.len());
        self.children.splice(index..end, insert);
        self.invalidate_block_layout();
    }

    pub fn clear(&mut self) {
        self.children.clear();
        self.invalidate_block_layout();
    }

    /// Release the child-vector allocation after the children were dropped.
    ///
    /// Invariant: the vector is only a list of handles; the memory that
    /// matters is behind the children, which `remove_child`/`clear` already
    /// drop. `shrink_children` exists for the transcript-reset path
    /// (`/clear`, `/new`, `/resume`, fork), where the container held one child
    /// per transcript entry for a whole session — `clear` kept the slot array
    /// sized for the outgoing session. Only call it on an empty container:
    /// clearing the slots of live children would not free them anyway.
    pub fn shrink_children(&mut self) {
        self.children.shrink_to_fit();
    }

    /// Capacity of the child-vector slots (0 on a fresh container). Test seam
    /// for the transcript-reset release above; the slot array is what the
    /// release can measure without touching the boxed components.
    #[doc(hidden)]
    pub fn children_capacity(&self) -> usize {
        self.children.capacity()
    }
}

/// Block revisions of a child that only exposes a whole-component revision:
/// a single block keyed by that revision. `None` keeps the parent on the
/// whole-component cache path.
pub(crate) fn child_block_revisions(component: &dyn Component) -> Option<std::sync::Arc<[u64]>> {
    if let Some(blocks) = component.content_blocks() {
        return Some(blocks);
    }
    component.content_revision().map(|revision| {
        std::sync::Arc::from([mix_content_revision(revision, 0x9e37_79b9_7f4a_7c15)])
    })
}

impl Component for Container {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for child in &self.children {
            lines.extend(child.render(width));
        }
        lines
    }

    /// Direct-write path: the children append their rows straight into the
    /// canvas, in the same order the `render` path concatenates them. Row for
    /// row byte-identical to [`Component::render`]: a non-migrated child
    /// bridges its `render` lines through the default `render_into`, and a
    /// migrated child (e.g. [`Text`], [`BoxContainer`]) already produces the
    /// same rows.
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        for child in &self.children {
            child.render_into(width, out);
        }
    }

    /// The container is clean exactly when every child is clean: the
    /// transcript wrapper (header + `SharedChat`) reports `Some`, while a
    /// container holding an unversioned component stays uncached (`None`).
    fn content_revision(&self) -> Option<u64> {
        let mut state = 0xcbf2_9ce4_8422_2325u64;
        for child in &self.children {
            state = mix_content_revision(state, child.content_revision()?);
        }
        Some(state)
    }

    /// Flatten the children's blocks: a child with its own decomposition
    /// contributes its block revisions, a child with only a whole-component
    /// revision contributes one block, and an unversioned child disables the
    /// block cache for the whole container (the safe fallback).
    ///
    /// The per-child cumulative offsets are cached for
    /// [`Component::render_block_into`]: the frame renderer calls this once
    /// per frame and then renders every block, so re-expanding each child's
    /// block list per block would be O(blocks × entries) metadata work on a
    /// cold 512-block band.
    fn content_blocks(&self) -> Option<std::sync::Arc<[u64]>> {
        let mut blocks = Vec::new();
        let mut ends = Vec::with_capacity(self.children.len());
        for child in &self.children {
            let Some(revisions) = super::child_block_revisions(child.as_ref()) else {
                self.invalidate_block_layout();
                return None;
            };
            blocks.extend(revisions.iter().copied());
            ends.push(blocks.len());
        }
        *self
            .block_layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(BlockLayout {
            child_count: self.children.len(),
            ends,
        });
        Some(blocks.into())
    }

    fn render_block_into(&self, index: usize, width: usize, out: &mut Rows<'_>) {
        // Fast path: the frame renderer already flattened the block list (and
        // recorded the child offsets) before rendering blocks. Locate the
        // owning child with a binary search over the cumulative ends.
        let target = {
            let layout = self
                .block_layout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            layout.as_ref().and_then(|layout| {
                if layout.child_count != self.children.len() {
                    return None;
                }
                let child = layout.ends.partition_point(|&end| end <= index);
                if child >= self.children.len() {
                    return None;
                }
                let start = child.checked_sub(1).map_or(0, |prev| layout.ends[prev]);
                Some((child, index - start))
            })
        };
        if let Some((child, local_index)) = target {
            // `render_block_into`'s default implementation falls back to a
            // whole-component render, which is exactly the single synthesized
            // block of a child that only exposes `content_revision`.
            self.children[child].render_block_into(local_index, width, out);
            return;
        }
        // Direct caller without a preceding `content_blocks` (or a stale
        // layout): expand the child block lists once for this call.
        let mut local_index = index;
        for child in &self.children {
            let Some(revisions) = super::child_block_revisions(child.as_ref()) else {
                return;
            };
            if local_index < revisions.len() {
                child.render_block_into(local_index, width, out);
                return;
            }
            local_index -= revisions.len();
        }
    }

    fn invalidate(&self) {
        for child in &self.children {
            child.invalidate();
        }
    }
}
