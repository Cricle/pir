use super::*;

impl SessionManager {
    /// Walk the current projection's entries without materializing the
    /// aggregate `Vec<Message>` (the settle boundary's `contextEntries`).
    pub fn for_each_projection_entry(
        &self,
        visit: &mut impl FnMut(&FileEntry, projection::EntryMessages<'_>),
    ) {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        projection::for_each_projection_entry(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
            visit,
        );
    }

    /// The per-entry serialized-message FRAGMENTS of this session's current
    /// projection (PIR-SDK-027 round 2): index-aligned with
    /// [`Self::build_session_projection`]'s `entries`, so the snapshot push
    /// can extend a cached fragment vec by the appended entries instead of
    /// re-serializing every retained message on each push. Same paged-contract
    /// as [`Self::build_session_projection`].
    pub fn build_projection_entry_fragments(
        &self,
    ) -> crate::Result<projection::ProjectionEntryFragments> {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        // Callers of this seam are JS-facing (the full `{entries, messages}`
        // text contract); the prompt snapshot picks `js_face` per host instead.
        Ok(projection::build_projection_entry_fragments(
            &projection::build_session_projection_indexed(
                &self.file_entries,
                self.leaf_id.as_deref(),
                !self.is_paged(),
                Some(&self.entry_positions),
            ),
            true,
        ))
    }

    /// How many full projections this manager has built (test/profiling
    /// probe). A prompt that runs without compaction builds exactly one:
    /// the pre-compaction projection is reused as the run context instead of
    /// being built a second time.
    #[doc(hidden)]
    pub fn projection_build_count(&self) -> u64 {
        self.projection_builds.load(Ordering::Relaxed)
    }

    /// How many entries this manager has streamed out of a paged session's
    /// skipped prefix (test/profiling probe): a cumulative count over
    /// `for_each_prefix_entry` / `find_prefix_entry`. The tab title's
    /// first-user read must stop at the first user entry; a named session
    /// must not scan the prefix at all.
    #[doc(hidden)]
    pub fn prefix_entries_visited(&self) -> u64 {
        self.prefix_entries_visited.load(Ordering::Relaxed)
    }

    // ------------------------------------------------------------------
    // Tree
    // ------------------------------------------------------------------

    /// Build the session entry forest (upstream `getTree`): each node carries
    /// its own entry (a defensive copy — the same JSON shape `getEntries`
    /// serializes), the recursively nested child nodes, and the resolved
    /// label plus label-change timestamp. Orphaned entries are returned as
    /// roots; children are ordered oldest-first by entry timestamp.
    ///
    /// PAGED managers ([`Self::open_paged`]): the forest is built from
    /// [`Self::entries`], i.e. the RESIDENT TAIL WINDOW only — a node whose
    /// parent lies in the skipped prefix becomes a ROOT here, because parent
    /// resolution cannot see the prefix. Whole-session tree consumers must
    /// [`Self::widen_to_full`] first, or use [`Self::for_each_tree_row`],
    /// which streams the prefix into rows without widening. The extension
    /// `ctx.sessionManager` snapshot (`agent_session/session_ctx.rs`) and the
    /// SDK session snapshot (`agent_session/ext_session_ops.rs`, used by
    /// `agent_session/session_store.rs`) build their forest here, so on a
    /// paged manager they carry the window.
    ///
    /// DEEP SESSIONS: a linear session's forest is a chain nested one node per
    /// entry, so the RECURSIVE operations over it (`serde_json::to_value` /
    /// `to_vec` of the forest, `serde_json::Value` equality, and the plain
    /// container drop glue) grow with the session length — a ~1400-entry
    /// session overran a 2 MiB thread stack. The forest itself is built
    /// iteratively, its teardown is iterative ([`TreeChildren`]), and every
    /// in-tree consumer serializes through [`TreeNode::to_value_iterative`] /
    /// [`TreeNode::forest_to_json_iterative`]; a consumer that only needs the
    /// entries should prefer [`Self::for_each_tree_row`], which never builds
    /// the nested chain at all.
    pub fn tree(&self) -> Vec<TreeNode> {
        // Build straight off the live shared list: the old shape first called
        // `entries()` (one deep clone of every entry) and then cloned each
        // entry AGAIN into its `TreeNode`, so one `/tree` paid two full
        // transcript copies. A node must own its entry, so exactly one deep
        // clone per node remains (the `Arc` clone that could avoid it would
        // change the public `TreeNode` shape).
        let mut nodes: BTreeMap<String, TreeNode> = BTreeMap::new();
        let mut file_order: Vec<String> = Vec::with_capacity(self.file_entries.len());
        for entry in self.file_entries.iter().filter(|entry| !entry.is_header()) {
            let id = entry.entry_id().to_owned();
            nodes.insert(
                id.clone(),
                TreeNode {
                    id: id.clone(),
                    entry: entry.as_ref().clone(),
                    label: self.labels_by_id.get(entry.entry_id()).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(entry.entry_id()).cloned(),
                    children: TreeChildren::default(),
                },
            );
            file_order.push(id);
        }
        // Parent resolution (upstream): `parentId === null` or
        // `parentId === id` is a root; a parent that is not a known entry
        // (orphan) is also a root.
        let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in self.file_entries.iter().filter(|entry| !entry.is_header()) {
            let id = entry.entry_id().to_owned();
            let parent = entry
                .parent_id()
                .map(str::to_owned)
                .filter(|parent| *parent != id && nodes.contains_key(parent));
            if let Some(parent) = &parent {
                children_of
                    .entry(parent.clone())
                    .or_default()
                    .push(id.clone());
            }
            parent_of.insert(id, parent);
        }
        // Depth per node via a BFS from the roots. Parent cycles (unreachable
        // from any root) keep no depth and are dropped below, exactly like
        // the previous root-collection behavior.
        let mut depth: BTreeMap<String, usize> = BTreeMap::new();
        let mut frontier: Vec<String> = Vec::new();
        for id in &file_order {
            if parent_of[id.as_str()].is_none() {
                frontier.push(id.clone());
            }
        }
        let mut level = 0_usize;
        while !frontier.is_empty() {
            let mut next: Vec<String> = Vec::new();
            for id in &frontier {
                depth.insert(id.clone(), level);
                if let Some(children) = children_of.get(id) {
                    next.extend(children.iter().cloned());
                }
            }
            frontier = next;
            level += 1;
        }
        let timestamp_of = |id: &str| -> u64 {
            self.by_id
                .get(id)
                .map(|entry| ms_from_iso(entry.timestamp()).unwrap_or(0))
                .unwrap_or(0)
        };
        // Deepest-first extraction builds the nesting iteratively (no
        // recursion; upstream's stack-based sort exists for the same reason):
        // when a node is extracted, every descendant has already pushed
        // itself into it, so its child list is complete and can be ordered
        // (oldest first, newest at bottom — a stable sort keeps file order
        // for equal timestamps).
        let mut ids: Vec<String> = file_order;
        ids.sort_by_key(|id| usize::MAX - depth.get(id).copied().unwrap_or(0));
        let mut roots: Vec<TreeNode> = Vec::new();
        for id in ids {
            let Some(mut node) = nodes.remove(&id) else {
                continue;
            };
            node.children.sort_by_key(|child| timestamp_of(&child.id));
            match parent_of.get(&id).and_then(|parent| parent.clone()) {
                Some(parent) => {
                    // The parent is still in the map for every reachable node
                    // (its depth is smaller, so it extracts later); an already
                    // extracted parent means a cycle no root can reach — the
                    // node is dropped with it.
                    if let Some(parent_node) = nodes.get_mut(&parent) {
                        parent_node.children.push(node);
                    }
                }
                None => roots.push(node),
            }
        }
        roots
    }

    /// Visit every entry of the session tree in the DFS pre-order
    /// [`Self::tree`] nests it, WITHOUT building the nested forest and WITHOUT
    /// materializing a paged session's skipped prefix.
    ///
    /// COMPLETENESS (the contract): the scan covers the WHOLE session for both
    /// managers, so a caller can never mistake a paged window for the tree.
    ///
    /// - A non-paged manager ([`Self::open`]) walks its entries.
    /// - A PAGED manager ([`Self::open_paged`]) holds only its tail window in
    ///   `file_entries`, so the scan first STREAMS the skipped prefix from
    ///   disk one entry at a time ([`Self::for_each_prefix_entry`]) and keeps
    ///   only row metadata per entry — id and its parent occurrence, timestamp,
    ///   kind, display text, tool name, and the label changes in file order. No
    ///   transcript entry is retained, the manager stays paged, and the same
    ///   DFS then runs over prefix plus resident window. The rows and the
    ///   [`TreeScanStats`] are therefore identical to the same session opened
    ///   fully, while [`Self::entries`] / [`Self::resident_entries`] keep
    ///   holding the window: [`TreeScanStats::entries`] counts the streamed
    ///   prefix too, so `stats.entries > self.entries().len()` whenever the
    ///   skipped prefix holds any non-header entry — the counter showing the
    ///   prefix was streamed, not materialized.
    ///
    /// Rows come out exactly as an iterative DFS over `tree()` would visit its
    /// nodes: roots in file order, and each node's children ordered
    /// oldest-first by entry timestamp (stable — equal timestamps keep file
    /// order). `parent_id` is the RESOLVED parent (`None` for a root: no
    /// parent, a self-parent, or a parent id that names no entry), matching
    /// `tree()`; entries unreachable from any root (a parent cycle) are never
    /// visited, again like `tree()`. An id that occurs more than once (invalid
    /// data) is visited once, and its row facts come from the LAST occurrence,
    /// like `by_id` / `tree()`.
    ///
    /// This is the deep-session-safe read face: it holds no node chain and
    /// recurses nowhere, so a 100 MB session's tree can be listed without the
    /// per-entry nesting `tree()` materializes. Callers that need the nested
    /// wire shape use [`TreeNode::to_value_iterative`] /
    /// [`TreeNode::forest_to_json_iterative`] instead.
    pub fn for_each_tree_row<F>(&self, mut visit: F) -> crate::Result<TreeScanStats>
    where
        F: FnMut(&TreeRowMeta),
    {
        if self.paged.is_some() {
            return self.for_each_tree_row_paged(&mut visit);
        }
        let occurrences: Vec<(&str, Option<&str>)> = self
            .file_entries
            .iter()
            .filter(|entry| !entry.is_header())
            .map(|entry| (entry.entry_id(), entry.parent_id()))
            .collect();
        let stats = walk_tree_rows(
            &occurrences,
            |id| {
                self.by_id
                    .get(id)
                    .map(|entry| ms_from_iso(entry.timestamp()).unwrap_or(0))
                    .unwrap_or(0)
            },
            |id| {
                self.by_id.get(id).map(|entry| TreeRowFacts {
                    timestamp_ms: ms_from_iso(entry.timestamp()).unwrap_or(0),
                    label: self.labels_by_id.get(id).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(id).cloned(),
                    kind_hint: tree_row_kind(entry),
                    preview: tree_row_preview(entry),
                    tool_name: tree_row_tool_name(entry),
                })
            },
            &mut visit,
        );
        Ok(stats)
    }

    /// [`Self::for_each_tree_row`] over a PAGED manager (see that method's docs
    /// for the completeness contract and [`TreeScanStats::entries`] for the
    /// counter proving the prefix was streamed): collect row metadata from the
    /// skipped prefix and the resident window in FILE order, then run the
    /// shared DFS — the same walk a non-paged manager runs, over the whole
    /// entry set.
    pub(crate) fn for_each_tree_row_paged<F>(&self, visit: &mut F) -> crate::Result<TreeScanStats>
    where
        F: FnMut(&TreeRowMeta),
    {
        let mut occurrences: Vec<(String, Option<String>)> = Vec::new();
        // Row facts of the LAST occurrence per id win, exactly like `by_id`
        // (and `tree()`'s id-keyed node map).
        let mut facts: HashMap<String, TreeRowFacts> = HashMap::new();
        // Latest label change per target, applied in FILE order exactly like
        // `build_index` (an empty label clears).
        let mut labels: HashMap<String, (String, String)> = HashMap::new();
        {
            let mut collect = |entry: &FileEntry| {
                if entry.is_header() {
                    return;
                }
                if let FileEntry::Label(label) = entry {
                    let target = label.target_id.clone();
                    match label.label.as_deref().filter(|text| !text.is_empty()) {
                        Some(text) => {
                            labels.insert(target, (text.to_owned(), label.timestamp.clone()));
                        }
                        None => {
                            labels.remove(&target);
                        }
                    }
                }
                let id = entry.entry_id().to_owned();
                facts.insert(
                    id.clone(),
                    TreeRowFacts {
                        timestamp_ms: ms_from_iso(entry.timestamp()).unwrap_or(0),
                        // Labels are resolved below, once the whole scan's
                        // label changes are known.
                        label: None,
                        label_timestamp: None,
                        kind_hint: tree_row_kind(entry),
                        preview: tree_row_preview(entry),
                        tool_name: tree_row_tool_name(entry),
                    },
                );
                occurrences.push((id, entry.parent_id().map(str::to_owned)));
            };
            self.for_each_prefix_entry(|entry| collect(&entry))?;
            for entry in &self.file_entries {
                collect(entry.as_ref());
            }
        }
        for (id, row_facts) in facts.iter_mut() {
            if let Some((text, timestamp)) = labels.get(id) {
                row_facts.label = Some(text.clone());
                row_facts.label_timestamp = Some(timestamp.clone());
            }
        }
        Ok(walk_tree_rows(
            &occurrences,
            |id| facts.get(id).map_or(0, |facts| facts.timestamp_ms),
            |id| facts.get(id).cloned(),
            visit,
        ))
    }
}
