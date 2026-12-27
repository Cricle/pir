use super::*;

// ─── Tree index helpers ─────────────────────────────────────────────────────

/// Whether the chain above `node` is loaded, without walking.
pub(crate) fn known(state: &Indexes, node: Node) -> bool {
    match node {
        Node::Task(id) => {
            (state.live.contains_key(&id) || state.settled.contains_key(&id))
                && !state.unloaded.contains(&id)
        }
        Node::Conversation(conversation) => match state.edges.get(&conversation) {
            None => false,
            Some(None) => true,
            Some(Some(owner)) => known(state, Node::Task(*owner)),
        },
    }
}

/// Drop the `settled` entry of a terminal task no live work depends on.
///
/// [`relist`] calls this when a task node is neither live nor listed in
/// [`Indexes::below`]. At that point no live descendant can reach it, so no
/// owner-chain walk will ever ask for its ownership fields again; keeping the
/// entry would only grow with the number of ended tasks. Removing the
/// `unloaded` marker too keeps the two "known node" indexes consistent.
pub(crate) fn forget_settled(state: &mut Indexes, node: Node) {
    if let Node::Task(id) = node {
        if !state.live.contains_key(&id) {
            state.settled.remove(&id);
            state.unloaded.remove(&id);
        }
    }
}

/// List `start` under its parent while it is live or has nodes below it, and
/// unlist it otherwise; then its parent, as far up as that changes
/// (upstream `#relist`). A loop, as chains can be deeper than the call stack.
///
/// This is also the pruning point of [`Indexes::settled`]: a terminal task
/// that is unlisted (no live descendant, hence no `below` entry) is dropped
/// here, and the walk stops as soon as a parent keeps other children. The work
/// is proportional to the entries actually removed, never to the size of the
/// map.
pub(crate) fn relist(state: &mut Indexes, start: Node) {
    let mut node = start;
    loop {
        let needed = match node {
            Node::Task(id) => state.live.contains_key(&id) || state.below.contains_key(&node),
            Node::Conversation(_) => state.below.contains_key(&node),
        };
        let parent: Node = match node {
            Node::Conversation(conversation) => match state.edges.get(&conversation) {
                None => return,
                Some(None) => {
                    if needed {
                        state.roots.insert(conversation);
                    } else {
                        state.roots.remove(&conversation);
                    }
                    return;
                }
                Some(Some(owner)) => Node::Task(*owner),
            },
            Node::Task(id) => {
                let node = state
                    .live
                    .get(&id)
                    .map(|record| node_of(record))
                    .or_else(|| state.settled.get(&id).copied());
                let Some(node) = node else {
                    return;
                };
                parent_node(node)
            }
        };
        if state
            .below
            .get(&parent)
            .is_some_and(|children| children.contains(&node))
            == needed
        {
            if !needed {
                forget_settled(state, node);
            }
            return;
        }
        if needed {
            let first = !state.below.contains_key(&parent);
            state.below.entry(parent).or_default().insert(node);
            if !first {
                return;
            }
        } else {
            let empty = state.below.get_mut(&parent).is_some_and(|children| {
                children.remove(&node);
                children.is_empty()
            });
            if empty {
                state.below.remove(&parent);
            }
            forget_settled(state, node);
            if state.below.contains_key(&parent) {
                return;
            }
        }
        node = parent;
    }
}

/// One overlay record: a transaction-staged record (borrowed) or a record the
/// scheduler produced during this commit (shared, one allocation no matter how
/// many walks read it).
#[derive(Clone, Debug)]
pub(crate) enum OverlayRecord<'a> {
    Borrowed(&'a TaskRecord),
    Shared(Arc<TaskRecord>),
}

impl OverlayRecord<'_> {
    pub(crate) fn as_ref(&self) -> &TaskRecord {
        match self {
            Self::Borrowed(record) => record,
            Self::Shared(record) => record,
        }
    }
}

impl<'a> From<&'a TaskRecord> for OverlayRecord<'a> {
    fn from(record: &'a TaskRecord) -> Self {
        Self::Borrowed(record)
    }
}

/// The commit's candidate records, which override committed records in walks.
///
/// Staged records are borrowed from the transaction; only records the caller
/// adds itself (a finalization result) are shared. This keeps a commit's
/// 8 KiB input/checkpoint payloads out of every overlay build.
#[derive(Clone, Debug, Default)]
pub(crate) struct Overlay<'a> {
    pub tasks: HashMap<TaskId, OverlayRecord<'a>>,
    pub edges: HashMap<ConversationId, Option<TaskId>>,
}

impl<'a> Overlay<'a> {
    /// Build the overlay from a transaction's staged writes.
    pub(crate) fn of(tx: &'a Transaction) -> Self {
        let mut tasks = HashMap::new();
        for record in tx.staged_tasks() {
            tasks.insert(record.id, OverlayRecord::Borrowed(record));
        }
        let mut edges = HashMap::new();
        for write in tx.writes() {
            if let StorageWrite::Conversation { value } = write {
                edges.insert(value.id, value.owner.as_ref().map(|owner| owner.task_id));
            }
        }
        Self { tasks, edges }
    }
}

/// One item of a walk down the ownership tree.
#[derive(Clone, Debug)]
pub struct WalkDownItem {
    /// The task reached.
    pub id: TaskId,
    /// Its ownership fields.
    pub node: TaskNode,
    /// Its committed (or staged) record, when it is not terminal.
    pub live: Option<TaskRecord>,
}

/// The tasks below `start` that a walk down reaches (upstream `#walkDown`).
///
/// Background tasks are reached but not entered unless `cross_background`, and
/// neither are the tasks `enter` rejects.
pub(crate) fn walk_down(
    state: &Indexes,
    start: Node,
    overlay: Option<&Overlay<'_>>,
    cross_background: bool,
    enter: Option<&dyn Fn(TaskId) -> bool>,
) -> Vec<WalkDownItem> {
    let mut out = Vec::new();
    walk_down_visit(
        state,
        start,
        overlay,
        cross_background,
        enter,
        |id, node, live| {
            out.push(WalkDownItem {
                id,
                node,
                live: live.cloned(),
            });
            true
        },
    );
    out
}

/// [`walk_down`] without materializing records: the visitor sees a borrowed
/// record and returns `false` to stop the walk.
pub(crate) fn walk_down_visit(
    state: &Indexes,
    start: Node,
    overlay: Option<&Overlay<'_>>,
    cross_background: bool,
    enter: Option<&dyn Fn(TaskId) -> bool>,
    mut visit: impl FnMut(TaskId, TaskNode, Option<&TaskRecord>) -> bool,
) {
    let mut pending: Vec<Node> = vec![start];
    let mut seen: BTreeSet<Node> = BTreeSet::new();
    while let Some(at) = pending.pop() {
        let mut children: BTreeSet<Node> = state.below.get(&at).cloned().unwrap_or_default();
        if let Some(overlay) = overlay {
            for (id, record) in &overlay.tasks {
                if state.live.contains_key(id) || state.settled.contains_key(id) {
                    continue;
                }
                if parent_node(node_of(record.as_ref())) == at {
                    children.insert(Node::Task(*id));
                }
            }
            if let Node::Task(owner) = at {
                for (conversation, edge) in &overlay.edges {
                    if *edge == Some(owner) && !state.edges.contains_key(conversation) {
                        children.insert(Node::Conversation(*conversation));
                    }
                }
            }
        }
        for child in children {
            match child {
                Node::Conversation(conversation) => {
                    if seen.insert(Node::Conversation(conversation)) {
                        pending.push(Node::Conversation(conversation));
                    }
                }
                Node::Task(id) => {
                    let record: Option<&TaskRecord> = overlay
                        .and_then(|overlay| overlay.tasks.get(&id))
                        .map(|record| record.as_ref())
                        .or_else(|| state.live.get(&id).map(|record| record.as_ref()));
                    let node = record
                        .map(node_of)
                        .or_else(|| state.settled.get(&id).copied());
                    let Some(node) = node else {
                        continue;
                    };
                    let live = record.filter(|record| !record.state.is_terminal());
                    if !visit(id, node, live) {
                        return;
                    }
                    let entered = cross_background || !node.background;
                    if entered && enter.is_none_or(|enter| enter(id)) && seen.insert(Node::Task(id))
                    {
                        pending.push(Node::Task(id));
                    }
                }
            }
        }
    }
}

/// The live ordinary owned work of `owner` (spec §5.5).
pub(crate) fn owned_live(
    state: &Indexes,
    owner: TaskId,
    overlay: Option<&Overlay<'_>>,
    first: bool,
    done: Option<&BTreeSet<TaskId>>,
) -> Vec<TaskId> {
    let enter = done.map(|done| {
        let done = done.clone();
        move |id: TaskId| !done.contains(&id)
    });
    let enter_ref: Option<&dyn Fn(TaskId) -> bool> = enter
        .as_ref()
        .map(|closure| closure as &dyn Fn(TaskId) -> bool);
    let mut found = Vec::new();
    walk_down_visit(
        state,
        Node::Task(owner),
        overlay,
        false,
        enter_ref,
        |id, node, live| {
            if live.is_some() && !node.background {
                found.push(id);
                if first {
                    return false;
                }
            }
            true
        },
    );
    found
}

/// Whether `owner` has live ordinary owned work.
pub(crate) fn has_owned_live(
    state: &Indexes,
    owner: TaskId,
    overlay: Option<&Overlay<'_>>,
    done: Option<&BTreeSet<TaskId>>,
) -> bool {
    !owned_live(state, owner, overlay, true, done).is_empty()
}

/// The nearest live task above ended ordinary work, with the only state bit
/// the callers need; returning the record itself would copy its payloads.
pub(crate) struct NearestLive {
    /// The live task's id.
    pub id: TaskId,
    /// Whether it is held as `completing`.
    pub completing: bool,
    /// Whether it carries a durable abort mark.
    pub abort_requested: bool,
}

/// The nearest live task above ended ordinary work (upstream
/// `#nearestLiveAbove`). Work at or below a background task holds nothing above
/// it.
pub(crate) fn nearest_live_above(
    state: &Indexes,
    node: TaskNode,
    overlay: Option<&Overlay<'_>>,
) -> Option<NearestLive> {
    let mut current = node;
    while !current.background {
        let owner = match current.owner {
            Some(owner) => owner,
            None => match overlay {
                Some(overlay) if overlay.edges.contains_key(&current.conversation_id) => overlay
                    .edges
                    .get(&current.conversation_id)
                    .copied()
                    .flatten()?,
                _ => state
                    .edges
                    .get(&current.conversation_id)
                    .copied()
                    .flatten()?,
            },
        };
        let record: Option<&TaskRecord> = overlay
            .and_then(|overlay| overlay.tasks.get(&owner))
            .map(|record| record.as_ref())
            .or_else(|| state.live.get(&owner).map(|record| record.as_ref()));
        match record {
            Some(record) if !record.state.is_terminal() => {
                return Some(NearestLive {
                    id: record.id,
                    completing: matches!(record.state, TaskState::Completing { .. }),
                    abort_requested: record.abort_requested,
                });
            }
            Some(record) => current = node_of(record),
            None => {
                let above = state.settled.get(&owner).copied()?;
                current = above;
            }
        }
    }
    None
}
