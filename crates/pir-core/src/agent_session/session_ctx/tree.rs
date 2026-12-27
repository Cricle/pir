use super::*;

// ---------------------------------------------------------------------------
// Incremental tree text (PIR-SDK-027)
// ---------------------------------------------------------------------------

/// Render the cached arena back into the exact forest text.
///
/// Byte-identical to [`crate::session_manager::TreeNode::forest_to_json_iterative`]
/// over the same forest (unit-tested): `[` + head/children/tail splice per
/// node + `]`. The walk is iterative over the sibling/child links, so a
/// linear session's nesting cannot recurse.
#[doc(hidden)]
pub fn render_cached_forest(tree: &CachedTree) -> String {
    enum Task {
        /// Emit one node (its head, then children, then tail).
        Node(u32),
        /// Close one children array (the `tail` after the last child).
        Tail(u32),
    }
    let mut out = String::with_capacity(tree.text.len().max(64));
    out.push('[');
    // One "has this array emitted a value yet" flag per OPEN array, so
    // commas never need lookahead (the same scheme the stock renderer
    // uses).
    let mut open_arrays: Vec<bool> = vec![true];
    let mut stack: Vec<Task> = tree
        .roots
        .iter()
        .rev()
        .map(|root| Task::Node(*root))
        .collect();
    while let Some(task) = stack.pop() {
        match task {
            Task::Node(index) => {
                let node = &tree.arena[index as usize];
                if let Some(first) = open_arrays.last_mut() {
                    if *first {
                        *first = false;
                    } else {
                        out.push(',');
                    }
                }
                out.push_str(&node.head);
                open_arrays.push(true);
                if node.first_child != super::cache::tree_cache::NONE {
                    stack.push(Task::Tail(index));
                    // Push children reversed so `pop` emits the first first.
                    let mut children = Vec::new();
                    let mut child = Some(node.first_child);
                    while let Some(current) = child {
                        children.push(current);
                        child = match tree.arena[current as usize].next_sibling {
                            super::cache::tree_cache::NONE => None,
                            next => Some(next),
                        };
                    }
                    for child in children.into_iter().rev() {
                        stack.push(Task::Node(child));
                    }
                } else {
                    // Empty children array: close it immediately (the
                    // tail carries the label/id fields after the `]`).
                    open_arrays.pop();
                    out.push_str(&node.tail);
                }
            }
            Task::Tail(index) => {
                open_arrays.pop();
                out.push_str(&tree.arena[index as usize].tail);
            }
        }
    }
    out.push(']');
    out
}

/// Append one arena node (its text built from `entry` and the RESOLVED
/// label facts — the same source `tree()` reads: the manager's
/// `labels_by_id` / `label_timestamps_by_id` maps) and return its index.
/// Borrowed serialization: no `FileEntry` clone, no intermediate `Value`.
#[doc(hidden)]
pub fn push_cached_node(
    tree: &mut CachedTree,
    entry: &crate::session_manager::FileEntry,
    label: Option<&str>,
    label_timestamp: Option<&str>,
) -> u32 {
    let mut head = String::with_capacity(96);
    head.push_str("{\"entry\":");
    head.push_str(&json_text_or_null(entry));
    head.push_str(",\"children\":[");
    let mut tail = String::with_capacity(64 + label.map_or(0, str::len));
    tail.push_str("],\"label\":");
    tail.push_str(&json_text_or_null(&label));
    if let Some(timestamp) = label_timestamp {
        tail.push_str(",\"labelTimestamp\":");
        tail.push_str(&json_text_or_null(&timestamp));
    }
    let id = entry.entry_id().to_owned();
    tail.push_str(",\"id\":");
    tail.push_str(&json_text_or_null(&id));
    tail.push('}');
    // A session tree cannot reach 4.29e9 nodes (each carries a rendered
    // transcript excerpt), but this is a library entry point, so the conversion
    // saturates instead of panicking. `NONE` is `u32::MAX`, which the index must
    // never collide with, hence one below. Everything past the cap shares that
    // slot: the tree renders as a truncated one rather than aborting the host.
    let index = u32::try_from(tree.arena.len()).unwrap_or(u32::MAX - 1);
    tree.arena.push(CachedTreeNode {
        head,
        tail,
        first_child: super::cache::tree_cache::NONE,
        last_child: super::cache::tree_cache::NONE,
        next_sibling: super::cache::tree_cache::NONE,
    });
    tree.by_id.insert(id, index);
    index
}

/// Attach `child` as the LAST child of `parent` (or a forest root).
/// Appends keep file order, which equals the timestamp order `tree()`
/// sorts by for fresh entries (their timestamps are newer than every
/// existing child's; the sort is stable), so O(1) tail-linking reproduces
/// the full render's position.
#[doc(hidden)]
pub fn attach_cached_node(tree: &mut CachedTree, parent: Option<u32>, child: u32) {
    match parent {
        Some(parent) => {
            let previous_last = tree.arena[parent as usize].last_child;
            match previous_last {
                super::cache::tree_cache::NONE => tree.arena[parent as usize].first_child = child,
                last => tree.arena[last as usize].next_sibling = child,
            }
            tree.arena[parent as usize].last_child = child;
        }
        None => {
            // Root level: link against the last root, then append.
            if let Some(last) = tree.roots.last().copied() {
                tree.arena[last as usize].next_sibling = child;
            }
            tree.roots.push(child);
        }
    }
}

/// Resolves `(label, label timestamp)` for one entry id while a cached tree is
/// extended; the rendered tree only keeps the two optional strings.
#[doc(hidden)]
pub type ResolveLabelFn<'a> = dyn Fn(&str) -> (Option<String>, Option<String>) + 'a;

/// Extend the cached tree by the APPENDED entries only.
///
/// `new_entries` (file order) are the entries added since the cached
/// render; their parents resolve against the cache's `by_id` map, the new
/// set, or (unknown parent / no parent) become roots — the same resolution
/// `tree()` applies (`parentId === null || parentId === id` and unknown
/// parents root the child).
///
/// Returns `None` when the batch cannot be expressed against the cache
/// (duplicate ids in one batch); the caller falls back to a full render.
#[doc(hidden)]
pub fn extend_cached_forest(
    tree: &mut CachedTree,
    new_entries: &[&crate::session_manager::FileEntry],
    resolve_label: &ResolveLabelFn<'_>,
) -> Option<()> {
    // Build every node first (a node's parent may itself be a new node
    // later in the batch), then attach parent-first over (cache ∪ new).
    let mut new_ids: Vec<&str> = Vec::with_capacity(new_entries.len());
    let mut new_slots: Vec<Option<u32>> = Vec::with_capacity(new_entries.len());
    let mut index_of_new: HashMap<&str, u32> = HashMap::with_capacity(new_entries.len());
    for entry in new_entries {
        let id = entry.entry_id();
        // A duplicate id inside one batch (invalid data) falls back.
        if index_of_new.insert(id, u32::MAX).is_some() {
            return None;
        }
        let (label, timestamp) = resolve_label(id);
        let slot = push_cached_node(tree, entry, label.as_deref(), timestamp.as_deref());
        index_of_new.insert(id, slot);
        new_ids.push(id);
        new_slots.push(Some(slot));
    }
    for (position, entry) in new_entries.iter().enumerate() {
        let own = new_slots[position]?;
        let parent_slot = match entry.parent_id() {
            // `tree()` filters `parentId === id` to a root.
            Some(parent) if parent != entry.entry_id() => match index_of_new.get(parent) {
                Some(slot) => Some(*slot),
                None => tree.by_id.get(parent).copied(),
                // An unknown parent is an ORPHAN: `tree()` roots the
                // child — the same treatment here (None below).
            },
            _ => None,
        };
        attach_cached_node(tree, parent_slot, own);
    }
    Some(())
}

/// Full tree render into the split cache: the nested `tree()` forest is
/// converted one node at a time (borrowed serialization per node — no
/// intermediate `Value`) into the flat arena. The per-node fragments are
/// the exact bytes `forest_to_json_iterative` writes, so the result — and
/// every future incremental splice — is byte-identical. The conversion is
/// a preorder walk with an explicit worklist (no recursion: a linear
/// session nests one node per entry).
pub(in crate::agent_session) fn full_render_tree(
    key: TreeCacheKey,
    session: &crate::session_manager::SessionManager,
) -> (Arc<str>, Option<Arc<CachedTree>>) {
    let forest = session.tree();
    let mut tree = CachedTree {
        key,
        text: Arc::<str>::from(""),
        arena: Vec::new(),
        roots: Vec::new(),
        by_id: HashMap::new(),
        last_node_id: String::new(),
        node_count: 0,
        incremental_ok: true,
    };
    // (node, parent arena slot); `None` parent = forest root. Preorder:
    // a parent's slot always exists by the time its children attach.
    let mut pending: Vec<(crate::session_manager::TreeNode, Option<u32>)> =
        forest.into_iter().rev().map(|node| (node, None)).collect();
    while let Some((node, parent)) = pending.pop() {
        let crate::session_manager::TreeNode {
            entry,
            children,
            label,
            label_timestamp,
            id: _,
        } = node;
        let index = push_cached_node(
            &mut tree,
            &entry,
            label.as_deref(),
            label_timestamp.as_deref(),
        );
        attach_cached_node(&mut tree, parent, index);
        tree.node_count += 1;
        for child in children.into_iter().rev() {
            pending.push((child, Some(index)));
        }
    }
    let text: Arc<str> = render_cached_forest(&tree).into();
    tree.last_node_id = session
        .resident_entries()
        .iter()
        .rev()
        .find(|entry| !entry.is_header())
        .map(|entry| entry.entry_id().to_owned())
        .unwrap_or_default();
    tree.text = Arc::clone(&text);
    (text, Some(Arc::new(tree)))
}
