use super::*;

/// The nearest live owner above `start` whose cancellation intent reaches it.
pub(crate) fn cancelling_owner(state: &Indexes, start: Up) -> Option<TaskId> {
    if state.intent.is_empty() {
        return None;
    }
    let mut at = Some(start);
    while let Some(up) = at {
        match up {
            Up::Conversation(conversation) => {
                at = state
                    .edges
                    .get(&conversation)
                    .copied()
                    .flatten()
                    .map(Up::Task);
            }
            Up::Task(id) => {
                let node = state
                    .live
                    .get(&id)
                    .map(|record| node_of(record))
                    .or_else(|| state.settled.get(&id).copied())?;
                if state
                    .live
                    .get(&id)
                    .is_some_and(|record| cancellation_intent(record))
                {
                    return Some(id);
                }
                if node.background {
                    return None;
                }
                at = Some(parent_of(node));
            }
        }
    }
    None
}

/// Whether a live owner's cancellation intent reaches `start`.
pub(crate) fn below_cancelled(state: &Indexes, start: Up) -> bool {
    cancelling_owner(state, start).is_some()
}

/// Whether ordinary traversal from `scope` reaches `start` (upstream `#inScope`).
///
/// `None` while an edge is not loaded.
pub(crate) fn in_scope(state: &Indexes, start: Up, scope: Option<ConversationId>) -> Option<bool> {
    let mut at = Some(start);
    while let Some(up) = at {
        match up {
            Up::Conversation(conversation) => {
                if scope == Some(conversation) {
                    return Some(true);
                }
                match state.edges.get(&conversation) {
                    None => return None,
                    Some(None) => return Some(scope.is_none()),
                    Some(Some(owner)) => at = Some(Up::Task(*owner)),
                }
            }
            Up::Task(id) => {
                let node = state
                    .live
                    .get(&id)
                    .map(|record| node_of(record))
                    .or_else(|| state.settled.get(&id).copied())?;
                if node.background {
                    return Some(false);
                }
                at = Some(parent_of(node));
            }
        }
    }
    Some(scope.is_none())
}

/// Whether ended work frees the nearest live task above it (upstream
/// `#release`).
pub(crate) fn release(state: &mut Indexes, node: TaskNode) {
    if let Some(above) = nearest_live_above(state, node, None) {
        if above.completing {
            state.finalize_checks.insert(above.id);
        } else if above.abort_requested {
            state.runnable.insert(above.id);
        }
    }
}

/// A sleep whose `until` the clock has not reached; an abort mark ends a sleep.
pub(crate) fn not_due(record: &TaskRecord, now: i64) -> bool {
    matches!(&record.state, TaskState::Sleeping { until, .. } if !record.abort_requested && *until > now)
}

pub(crate) fn add_to(map: &mut HashMap<TaskId, BTreeSet<TaskId>>, key: TaskId, value: TaskId) {
    map.entry(key).or_default().insert(value);
}

pub(crate) fn remove_from(map: &mut HashMap<TaskId, BTreeSet<TaskId>>, key: TaskId, value: TaskId) {
    if let Some(values) = map.get_mut(&key) {
        values.remove(&value);
        if values.is_empty() {
            map.remove(&key);
        }
    }
}
