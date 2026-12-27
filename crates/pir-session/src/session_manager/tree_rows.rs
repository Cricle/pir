use super::*;

/// The one DFS behind [`SessionManager::for_each_tree_row`], over `(id, raw
/// parent id)` occurrences in FILE order — the shared walk both managers' scans
/// run, so their rows and stats cannot drift apart.
///
/// Parent resolution, sibling order, the duplicate-id rule and the cycle-
/// skipping visited set mirror [`SessionManager::tree`]; `facts_of` supplies
/// the last occurrence's row facts for an id, `timestamp_of` the sibling sort
/// key.
pub(crate) fn walk_tree_rows<I, FT, FF, FV>(
    occurrences: &[(I, Option<I>)],
    timestamp_of: FT,
    mut facts_of: FF,
    mut visit: FV,
) -> TreeScanStats
where
    I: AsRef<str> + std::ops::Deref<Target = str>,
    FT: Fn(&str) -> u64,
    FF: FnMut(&str) -> Option<TreeRowFacts>,
    FV: FnMut(&TreeRowMeta),
{
    let mut stats = TreeScanStats {
        entries: occurrences.len(),
        ..TreeScanStats::default()
    };
    let mut known: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for (id, _) in occurrences {
        known.insert(id.as_ref());
    }
    // Parent/children resolution mirrors `tree()`: a parent that is the id
    // itself or names no known entry makes the entry a root. Each occurrence
    // contributes its OWN raw parent, so a duplicate id can hang under two
    // parents (the first visit position wins the row, the last wins the facts).
    let mut children_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for (id, parent) in occurrences {
        let id = id.as_ref();
        let parent = parent
            .as_deref()
            .filter(|parent| *parent != id && known.contains(*parent));
        match parent {
            Some(parent) => children_of.entry(parent).or_default().push(id),
            None => roots.push(id),
        }
    }
    // Children oldest-first (a stable sort keeps file order for equal
    // timestamps), the `tree()` ordering.
    for children in children_of.values_mut() {
        children.sort_by_key(|id| timestamp_of(id));
    }
    // DFS pre-order with an explicit worklist; `depth` rides the frame.
    // `known` doubles as the visited set after resolution: a DUPLICATE entry
    // id (invalid data) would otherwise be reported once per entry, while
    // `tree()`'s id-keyed node map visits it once.
    let mut stack: Vec<(&str, usize, Option<&str>)> =
        roots.iter().rev().map(|id| (*id, 0_usize, None)).collect();
    while let Some((id, depth, parent)) = stack.pop() {
        if !known.remove(id) {
            continue;
        }
        let Some(row_facts) = facts_of(id) else {
            continue;
        };
        let row = TreeRowMeta {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            depth,
            timestamp_ms: row_facts.timestamp_ms,
            label: row_facts.label,
            label_timestamp: row_facts.label_timestamp,
            kind_hint: row_facts.kind_hint,
            preview: row_facts.preview,
            tool_name: row_facts.tool_name,
        };
        visit(&row);
        stats.rows += 1;
        stats.max_depth = stats.max_depth.max(depth);
        if depth == 0 {
            stats.roots += 1;
        }
        if let Some(children) = children_of.get(id) {
            for child in children.iter().rev() {
                stack.push((child, depth + 1, Some(id)));
            }
        }
    }
    stats
}

/// A node in the session entry forest (upstream `SessionTreeNode`,
/// session-manager.ts:199-207): the entry itself, the child nodes, and the
/// resolved label for the entry plus the timestamp of its latest label
/// change. `entry` serializes exactly like one `get_entries` entry (the same
/// `FileEntry` wire shape); `id` and `label` are kept from the previous flat
/// shape for compatibility.
///
/// The DERIVED `Serialize` recurses one level per nested entry (a long linear
/// session is a chain one node per entry), so in-tree callers serialize
/// through [`TreeNode::to_value_iterative`] /
/// [`TreeNode::forest_to_json_iterative`], which emit the identical wire
/// shape without the recursion.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeNode {
    /// The entry at this node (its `id` is the node id).
    pub entry: FileEntry,
    /// Child nodes, ordered oldest-first by entry timestamp.
    pub children: TreeChildren,
    /// Resolved label for this entry, if any.
    pub label: Option<String>,
    /// Timestamp of the latest label change for this entry, if any
    /// (`None` is omitted on the wire, upstream `labelTimestamp?: string`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_timestamp: Option<String>,
    /// The entry id (compatibility alias of `entry.id`).
    pub id: String,
}

/// The children of one [`TreeNode`], torn down ITERATIVELY.
///
/// A bare `Vec<TreeNode>` gets the compiler's recursive drop glue: dropping a
/// linear session's forest then walks one stack frame per entry, which
/// overran a 2 MiB thread at ~1400 entries. Dismantling here — every node's
/// children are moved onto an explicit worklist before the node itself is
/// dropped — keeps the teardown at constant stack depth no matter how long
/// the session is.
///
/// It derefs to `Vec<TreeNode>` (and iterates like one), so the tree builders
/// and consumers keep their `Vec` spelling; `#[serde(transparent)]` keeps the
/// `TreeNode` JSON byte-identical to the former `Vec` field.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct TreeChildren(Vec<TreeNode>);

impl TreeChildren {
    /// The children as a slice.
    pub fn as_slice(&self) -> &[TreeNode] {
        &self.0
    }

    /// Number of children.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether this node has no children.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<TreeNode>> for TreeChildren {
    fn from(children: Vec<TreeNode>) -> Self {
        Self(children)
    }
}

impl std::ops::Deref for TreeChildren {
    type Target = Vec<TreeNode>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for TreeChildren {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IntoIterator for TreeChildren {
    type Item = TreeNode;
    type IntoIter = std::vec::IntoIter<TreeNode>;

    fn into_iter(mut self) -> Self::IntoIter {
        // The inner vector moves out; `self` then drops with an empty list
        // (see the `Drop` impl below for why the teardown is explicit).
        std::mem::take(&mut self.0).into_iter()
    }
}

impl<'a> IntoIterator for &'a TreeChildren {
    type Item = &'a TreeNode;
    type IntoIter = std::slice::Iter<'a, TreeNode>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Drop for TreeChildren {
    fn drop(&mut self) {
        // See the type docs: an explicit worklist replaces the recursive drop
        // glue. Each `node` is dropped with EMPTY children, so the drop that
        // follows never descends another level.
        let mut pending: Vec<TreeNode> = std::mem::take(&mut self.0);
        while let Some(mut node) = pending.pop() {
            pending.extend(std::mem::take(&mut node.children.0));
        }
    }
}

impl TreeNode {
    /// Serialize a whole forest to a [`serde_json::Value`], iteratively.
    ///
    /// The result is exactly `serde_json::to_value(forest)`: same keys, same
    /// insertion order (`entry`, `children`, `label` — always present, `null`
    /// when unset — `labelTimestamp` only when set, then `id`), same child
    /// order. The forest is dismantled as it converts, so neither the
    /// conversion nor the teardown of the consumed forest recurses over the
    /// nesting.
    ///
    /// TEARDOWN CONTRACT: the returned value is a chain nested one level per
    /// entry, and `serde_json::Value` has no iterative drop. Whoever ends up
    /// owning it must move it (never `clone()` / `==` / `to_value` /
    /// `to_string` it, all of which recurse per level) and tear it down with
    /// [`crate::session_manager::json_depth::drop_value_iteratively`] rather
    /// than letting the drop glue walk the chain. Callers that only need the
    /// JSON text should use [`Self::forest_to_json_iterative`] and never build
    /// the nested value at all.
    pub fn to_value_iterative(forest: Vec<TreeNode>) -> JsonValue {
        // `Finish` carries the node's own value with its `children` key still
        // holding the empty placeholder; it is replaced in place (retaining
        // its position) once the children are collected.
        enum Work {
            Node(Box<TreeNode>),
            Finish { node: JsonValue, children: usize },
        }
        let mut work: Vec<Work> = forest
            .into_iter()
            .rev()
            .map(|node| Work::Node(Box::new(node)))
            .collect();
        let mut done: Vec<JsonValue> = Vec::new();
        while let Some(item) = work.pop() {
            match item {
                Work::Node(node) => {
                    let mut node = *node;
                    let children = std::mem::take(&mut node.children);
                    let value = node_value_without_children(&node);
                    if children.is_empty() {
                        done.push(value);
                    } else {
                        work.push(Work::Finish {
                            node: value,
                            children: children.len(),
                        });
                        // Reversed so the first child is finished first.
                        for child in children.into_iter().rev() {
                            work.push(Work::Node(Box::new(child)));
                        }
                    }
                }
                Work::Finish { mut node, children } => {
                    let split = done.len().saturating_sub(children);
                    let kids = done.split_off(split);
                    if let Some(object) = node.as_object_mut() {
                        object.insert(String::from("children"), JsonValue::Array(kids));
                    }
                    done.push(node);
                }
            }
        }
        JsonValue::Array(done)
    }

    /// The JSON TEXT of a whole forest, produced iteratively.
    ///
    /// Exactly the bytes `serde_json::to_string(&serde_json::to_value(forest))`
    /// produces (compact form, the same key order). Used by hosts that must
    /// return the tree inside a JSON string (the SDK session bridge): the
    /// `Value` route recurses one serializer frame per nesting level, so a
    /// long linear session overruns the calling thread's stack.
    pub fn forest_to_json_iterative(forest: Vec<TreeNode>) -> String {
        enum Item {
            Node(TreeNode),
            /// The node's `entry` and opening of `children` are written; close
            /// the array, write the remaining fields, close the object.
            Tail(TreeNode),
        }
        // One "have we written a value into this array yet" flag per OPEN
        // array, so commas never need lookahead.
        let mut open_arrays: Vec<bool> = vec![true];
        let mut stack: Vec<Item> = forest.into_iter().rev().map(Item::Node).collect();
        let mut out = String::new();
        out.push('[');
        while let Some(item) = stack.pop() {
            match item {
                Item::Node(mut node) => {
                    if let Some(first) = open_arrays.last_mut() {
                        if *first {
                            *first = false;
                        } else {
                            out.push(',');
                        }
                    }
                    out.push_str("{\"entry\":");
                    out.push_str(&json_text_of(&node.entry));
                    out.push_str(",\"children\":[");
                    open_arrays.push(true);
                    let children = std::mem::take(&mut node.children);
                    stack.push(Item::Tail(node));
                    for child in children.into_iter().rev() {
                        stack.push(Item::Node(child));
                    }
                }
                Item::Tail(node) => {
                    open_arrays.pop();
                    out.push(']');
                    out.push_str(",\"label\":");
                    out.push_str(&json_text_of(&node.label));
                    if let Some(timestamp) = &node.label_timestamp {
                        out.push_str(",\"labelTimestamp\":");
                        out.push_str(&json_text_of(timestamp));
                    }
                    out.push_str(",\"id\":");
                    out.push_str(&json_text_of(&node.id));
                    out.push('}');
                }
            }
        }
        out.push(']');
        out
    }
}

/// One node's value WITHOUT its children: the keys are inserted in the
/// derived serialization order (`entry`, `children` placeholder, `label`,
/// optional `labelTimestamp`, `id`) so replacing the placeholder keeps the
/// insertion order — and therefore the bytes — of `serde_json::to_value`.
pub(crate) fn node_value_without_children(node: &TreeNode) -> JsonValue {
    let mut object = serde_json::Map::new();
    object.insert(String::from("entry"), json_value_of(&node.entry));
    object.insert(String::from("children"), JsonValue::Array(Vec::new()));
    object.insert(String::from("label"), json_value_of(&node.label));
    if let Some(timestamp) = &node.label_timestamp {
        object.insert(String::from("labelTimestamp"), json_value_of(timestamp));
    }
    object.insert(String::from("id"), json_value_of(&node.id));
    JsonValue::Object(object)
}

/// `serde_json` value of one leaf, `null` when it cannot be encoded (the same
/// fallback the tree call sites apply to a failed `to_value`).
pub(crate) fn json_value_of<T: serde::Serialize + ?Sized>(value: &T) -> JsonValue {
    match serde_json::to_value(value) {
        Ok(value) => value,
        Err(_) => JsonValue::Null,
    }
}

/// `serde_json` text of one leaf, `null` when it cannot be encoded (the same
/// fallback [`json_value_of`] applies).
pub(crate) fn json_text_of<T: serde::Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(_) => String::from("null"),
    }
}

/// One flat row of [`SessionManager::for_each_tree_row`]: the entry identity
/// and the two facts a listing needs (where it sits, how deep), plus the
/// resolved label and the display facts (a bounded text preview, and the tool
/// name of a result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRowMeta {
    /// The entry id.
    pub id: String,
    /// The RESOLVED parent (`None` for a root: no parent, a self-parent, or a
    /// parent id that names no entry) — the same resolution `tree()` nests.
    pub parent_id: Option<String>,
    /// Depth from the root (0 for a root).
    pub depth: usize,
    /// Entry timestamp in epoch milliseconds (`0` when unparsable).
    pub timestamp_ms: u64,
    /// Resolved label for this entry, if any.
    pub label: Option<String>,
    /// Timestamp of the latest label change for this entry, if any.
    pub label_timestamp: Option<String>,
    /// The entry kind, refined for messages by their role: `user_message`,
    /// `assistant_message`, `tool_result`, `system_message`,
    /// `developer_message`, `custom`, `custom_message`, `compaction`,
    /// `branch_summary`, `usage`, `label`, `thinking_level_change`,
    /// `model_change`, `session_info`, or `context_edit`.
    pub kind_hint: &'static str,
    /// Flattened text preview: the entry's text blocks CONCATENATED in order
    /// (the flattening the `/tree` picker shows for a message row),
    /// whitespace-normalized and capped at [`TREE_ROW_PREVIEW_CHARS`]
    /// characters; empty when the entry carries no previewable text.
    ///
    /// This is the display text for the text kinds; a `tool_result` row
    /// displays as `[tool_name]` and a compaction/custom row has no text of
    /// its own (the picker falls back to a short id label).
    pub preview: String,
    /// The tool a `tool_result` entry records (`Some("")` for an empty name),
    /// `None` for every other kind — the fact behind the picker's
    /// `[tool_name]` row, which `preview` (the result's text) cannot express.
    pub tool_name: Option<String>,
}

/// The entry set of a [`SessionManager::for_each_tree_row`] scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeScanStats {
    /// Non-header entries in the SCANNED SET: the manager's own entries for a
    /// non-paged session, and for a PAGED one the resident window PLUS the
    /// skipped prefix's non-header entries streamed from disk — i.e. the same
    /// count a full open reports, never a silently resident-only count. On a
    /// paged manager `resident_entries()` is `[prepended header] + window`, so
    /// the comparison uses the resident NON-HEADER count:
    /// `entries > resident_entries().len() - 1` whenever the skipped prefix
    /// holds any non-header entry (the header is not counted here), so the
    /// counter shows the prefix was streamed rather than materialized.
    pub entries: usize,
    /// Rows the DFS visited (entries reachable from a root).
    pub rows: usize,
    /// Roots the DFS started from.
    pub roots: usize,
    /// Deepest visited depth (0 for a flat forest; also 0 when nothing was
    /// visited).
    pub max_depth: usize,
}

/// Preview cap for [`TreeRowMeta::preview`] (the `/tree` row convention).
pub const TREE_ROW_PREVIEW_CHARS: usize = 120;

/// [`TreeRowMeta::kind_hint`] for one entry.
pub(crate) fn tree_row_kind(entry: &FileEntry) -> &'static str {
    match entry {
        FileEntry::Session(_) => "session",
        FileEntry::Message(message) => match &message.message {
            StoredMessage::User(user) => match user.role {
                pir_ai_types::UserRole::User => "user_message",
                pir_ai_types::UserRole::System => "system_message",
                pir_ai_types::UserRole::Developer => "developer_message",
            },
            StoredMessage::Assistant(_) => "assistant_message",
            StoredMessage::ToolResult(_) => "tool_result",
            StoredMessage::System(_) => "system_message",
            StoredMessage::BashExecution(_) => "bash_execution",
            StoredMessage::Custom(_) => "custom",
        },
        FileEntry::ThinkingLevelChange(_) => "thinking_level_change",
        FileEntry::ModelChange(_) => "model_change",
        FileEntry::Usage(_) => "usage",
        FileEntry::Compaction(_) => "compaction",
        FileEntry::BranchSummary(_) => "branch_summary",
        FileEntry::Custom(_) => "custom",
        FileEntry::CustomMessage(_) => "custom_message",
        FileEntry::ContextEdit(_) => "context_edit",
        FileEntry::Label(_) => "label",
        FileEntry::SessionInfo(_) => "session_info",
    }
}

/// [`TreeRowMeta::preview`] for one entry (bounded, allocation-light). Text
/// blocks are CONCATENATED (no separator), the flattening the `/tree` picker
/// has always applied to a message row, so a row's `preview` reproduces that
/// display byte for byte.
pub(crate) fn tree_row_preview(entry: &FileEntry) -> String {
    use pir_ai_types::ContentBlock;
    let text_of = |content: &[ContentBlock]| -> String {
        content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    // Content-block arrays of custom messages/custom entries carry the text
    // under a `text` key (the same reduction the context conversion uses).
    let text_of_value = |content: &JsonValue| -> String {
        match content {
            JsonValue::String(text) => text.clone(),
            JsonValue::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(JsonValue::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        }
    };
    let raw = match entry {
        FileEntry::Message(message) => match &message.message {
            StoredMessage::User(user) => text_of(&user.content),
            StoredMessage::Assistant(assistant) => text_of(&assistant.content),
            StoredMessage::ToolResult(result) => text_of(&result.content),
            StoredMessage::System(system) => system.content.clone(),
            StoredMessage::BashExecution(bash) => bash.output.clone(),
            StoredMessage::Custom(custom) => text_of_value(&custom.content),
        },
        FileEntry::Compaction(compaction) => compaction.summary.clone(),
        FileEntry::BranchSummary(summary) => summary.summary.clone(),
        FileEntry::CustomMessage(custom) => text_of_value(&custom.content),
        _ => String::new(),
    };
    let normalized: String = raw
        .chars()
        .map(|character| match character {
            '\n' | '\t' => ' ',
            other => other,
        })
        .collect();
    normalized
        .trim()
        .chars()
        .take(TREE_ROW_PREVIEW_CHARS)
        .collect()
}

/// [`TreeRowMeta::tool_name`] for one entry: the tool a result came from
/// (`None` for every non-result entry).
pub(crate) fn tree_row_tool_name(entry: &FileEntry) -> Option<String> {
    match entry {
        FileEntry::Message(message) => match &message.message {
            StoredMessage::ToolResult(result) => Some(result.tool_name.clone()),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn set_parent_id(entry: &mut FileEntry, parent_id: Option<String>) {
    match entry {
        FileEntry::Message(inner) => inner.parent_id = parent_id,
        FileEntry::ThinkingLevelChange(inner) => inner.parent_id = parent_id,
        FileEntry::ModelChange(inner) => inner.parent_id = parent_id,
        FileEntry::Usage(inner) => inner.parent_id = parent_id,
        FileEntry::BranchSummary(inner) => inner.parent_id = parent_id,
        FileEntry::Custom(inner) => inner.parent_id = parent_id,
        FileEntry::CustomMessage(inner) => inner.parent_id = parent_id,
        FileEntry::ContextEdit(inner) => inner.parent_id = parent_id,
        FileEntry::Label(inner) => inner.parent_id = parent_id,
        FileEntry::SessionInfo(inner) => inner.parent_id = parent_id,
        FileEntry::Session(_) | FileEntry::Compaction(_) => {}
    }
}
