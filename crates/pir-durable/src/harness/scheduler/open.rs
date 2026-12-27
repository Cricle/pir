use super::*;

// ─── Open and chain loading ─────────────────────────────────────────────────

impl SchedulerInner {
    /// Load live tasks and rewrite surviving `running` tasks (spec §5.4).
    pub(crate) async fn open_commit(self: &Arc<Self>) -> Result<(), StorageError> {
        let inner = self.clone();
        let limit = self.restart_limit();
        let read_only = self.read_only;
        let parked: Arc<Mutex<Vec<TaskRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let parked_out = parked.clone();
        self.commit(move |tx, state| {
            let inner = inner.clone();
            let parked_out = parked_out.clone();
            Box::pin(async move {
                let mut records = Vec::new();
                for status in LIVE_STATUSES {
                    records.extend(
                        scan_all(
                            state,
                            TaskQuery {
                                status: Some(status),
                                ..TaskQuery::default()
                            },
                        )
                        .await?,
                    );
                }
                let mut indexes = inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for record in records {
                    inner.track(&mut indexes, None, Arc::new(record.clone()));
                    indexes.resumed.insert(record.id);
                    // A viewer loads live tasks as committed: a `running` task
                    // stays running in the process that owns it. No restart is
                    // counted, no abandon mark is armed, and no fail-fast check
                    // is scheduled (upstream `if (this.#readOnly) continue`).
                    if read_only {
                        continue;
                    }
                    if record.abandon_on_restart == Some(true) {
                        indexes.abandoned.insert(record.id);
                    }
                    if matches!(record.state, TaskState::Running { .. }) {
                        let restarts = record.restarts.unwrap_or(0) + 1;
                        let mut pending = record.clone();
                        pending.state = TaskState::Pending {
                            checkpoint: checkpoint_of(&record.state).clone(),
                        };
                        pending.restarts = Some(restarts);
                        tx.stage_task(pending, false);
                        if limit.is_some_and(|limit| restarts >= i64::from(limit))
                            && !record.abort_requested
                        {
                            parked_out
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(record.clone());
                        }
                    }
                    if matches!(
                        record.state,
                        TaskState::Waiting {
                            policy: JoinPolicy::FailFast,
                            ..
                        }
                    ) {
                        indexes.fail_fast_checks.insert(record.id);
                    }
                }
                Ok(())
            })
        })
        .await?;
        let parked = parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for record in parked {
            let restarts = record.restarts.unwrap_or(0) + 1;
            self.report(
                format!(
                    "Task {} ({}) was cut off {} times without progress; it is parked until retryTask()",
                    record.id, record.kind, restarts
                ),
                ReportInfo::TaskParked {
                    task: self.about_task(&record),
                    extension: self.installer(&record.kind),
                },
            );
        }
        Ok(())
    }

    /// Load every owner chain this process does not know yet.
    ///
    /// Upstream loads chains on demand and prunes them. The port loads each
    /// unknown chain once, up to an ownerless root, on the line.
    pub(crate) async fn load_scopes(self: &Arc<Self>) -> Result<(), StorageError> {
        let inner = self.clone();
        self.read_on_line(move |state| {
            let inner = inner.clone();
            Box::pin(async move {
                inner.load_scopes_in(state, false).await?;
                Ok(())
            })
        })
        .await
    }

    /// Load every unknown owner chain inside a commit callback.
    pub(crate) async fn load_scopes_in(
        &self,
        state: &SessionState<'_>,
        _queued: bool,
    ) -> Result<(), StorageError> {
        loop {
            let next = self.with_state(|indexes| indexes.unloaded.iter().next().copied());
            let Some(id) = next else {
                return Ok(());
            };
            self.load_chain_in(state, Up::Task(id)).await?;
            // A load that found nothing must not spin: drop the marker.
            self.with_state(|indexes| {
                indexes.unloaded.remove(&id);
            });
        }
    }

    /// Load the owner chain from `start` up to its ownerless root, inside a
    /// commit callback.
    pub(crate) async fn load_chain_in(
        &self,
        state: &SessionState<'_>,
        start: Up,
    ) -> Result<(), StorageError> {
        let mut passed: Vec<TaskId> = Vec::new();
        let mut at = Some(start);
        while let Some(up) = at {
            match up {
                Up::Task(id) => {
                    let (node, loaded) = self.with_state(|indexes| {
                        let node = indexes
                            .live
                            .get(&id)
                            .map(|record| node_of(record))
                            .or_else(|| indexes.settled.get(&id).copied());
                        let loaded = node.is_some() && !indexes.unloaded.contains(&id);
                        (node, loaded)
                    });
                    if loaded {
                        break;
                    }
                    let node = match node {
                        Some(node) => node,
                        None => {
                            let Some(record) = reconcile::read_task_in(state, id).await? else {
                                return Ok(());
                            };
                            let node = node_of(&record);
                            if record.state.is_terminal() {
                                self.with_state(|indexes| {
                                    indexes.settled.insert(id, node);
                                    indexes.unloaded.insert(id);
                                    // Link the freshly known node under its
                                    // parent, so a chain loaded above a live
                                    // task stays connected. `relist` drops the
                                    // entry again if nothing live is below it.
                                    relist(indexes, Node::Task(id));
                                });
                            }
                            node
                        }
                    };
                    passed.push(id);
                    at = Some(parent_of(node));
                }
                Up::Conversation(conversation) => {
                    let edge = self.with_state(|indexes| indexes.edges.get(&conversation).copied());
                    let edge = match edge {
                        Some(edge) => edge,
                        None => {
                            let owner = read_conversation_in(state, conversation)
                                .await?
                                .and_then(|record| record.owner.map(|owner| owner.task_id));
                            self.with_state(|indexes| {
                                indexes.edges.insert(conversation, owner);
                                relist(indexes, Node::Conversation(conversation));
                            });
                            owner
                        }
                    };
                    at = edge.map(Up::Task);
                }
            }
        }
        if !passed.is_empty() {
            self.with_state(|indexes| {
                for id in passed {
                    indexes.unloaded.remove(&id);
                }
            });
        }
        Ok(())
    }
}
