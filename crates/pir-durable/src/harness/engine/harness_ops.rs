use super::*;

impl Harness {
    // ─── Lifecycle ──────────────────────────────────────────────────────────

    /// Whether close began or the session failed.
    ///
    /// Upstream `closed` is a future settling with the session's end; see the
    /// module docs (deviation 3).
    #[must_use]
    pub fn closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
            || self.inner.session.is_failed()
            || self.inner.session.handle().is_closing()
    }

    /// Enable task scheduling (spec §5.6). Idempotent; a no-op after close.
    ///
    /// A read-only Harness refuses the call with
    /// [`ReadOnlySession`](crate::errors::ReadOnlySession), upstream's
    /// `Harness.resume()` contract.
    pub fn resume(&self) -> Result<(), HarnessError> {
        if self.closed() {
            return Ok(());
        }
        self.inner
            .scheduler
            .try_resume()
            .map_err(HarnessError::from)
    }

    /// When this session next needs a running process.
    ///
    /// Answers while scheduling is paused; a host arms its own wakeup from it
    /// and calls [`Harness::resume`] when it fires (upstream `onWake`).
    #[must_use]
    pub fn wake(&self) -> Wake {
        self.inner.scheduler.wake()
    }

    /// Signal and join task invocations, then close storage.
    ///
    /// Idempotent: a second close joins the first through the session.
    pub async fn close(&self) -> Result<(), HarnessError> {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.scheduler.close().await?;
        Ok(())
    }

    // ─── Conversations ──────────────────────────────────────────────────────

    /// The reserved root conversation, created when absent (upstream
    /// `Harness.root`).
    ///
    /// The root always uses [`ROOT_CONVERSATION_ID`]; a storage that already
    /// has that conversation (for example an imported session) returns
    /// exactly that one.
    pub async fn root(&self, context: Context) -> Result<Conversation, HarnessError> {
        self.assert_usable()?;
        // One root per harness: the check and the creation share the lock, so
        // concurrent callers still create exactly one conversation. The
        // session's own commit rechecks committed state, so two harnesses over
        // one storage also agree.
        let mut root = self.inner.root.lock().await;
        if let Some(id) = *root {
            return Ok(self.conversation(id));
        }
        let record = self.inner.session.create_root_conversation(context).await?;
        debug_assert_eq!(
            record.id, ROOT_CONVERSATION_ID,
            "the root conversation uses the reserved id"
        );
        *root = Some(record.id);
        Ok(self.conversation(record.id))
    }

    /// Create an independent conversation (upstream `createConversation`).
    ///
    /// The conversation record and its five built-in documents are one commit:
    /// the session's conversation-created hook stages them before the
    /// creating transaction settles.
    pub async fn create_conversation(
        &self,
        ownership: ConversationOwnership,
        context: Context,
    ) -> Result<Conversation, HarnessError> {
        self.assert_usable()?;
        let record = self
            .inner
            .session
            .create_conversation(ownership, None, context)
            .await?;
        Ok(self.conversation(record.id))
    }

    /// Fork `parent` at `at` (upstream `Conversation.fork`).
    ///
    /// A fork copies every `asOf`/`current` document and starts `initial`
    /// ones empty in the creating commit; the conversation-created hook stages
    /// the child's own built-in documents in that same commit.
    pub async fn fork(
        &self,
        parent: ConversationId,
        at: EntryId,
        ownership: ConversationOwnership,
        context: Context,
    ) -> Result<Conversation, HarnessError> {
        self.assert_usable()?;
        let record = self
            .inner
            .session
            .create_conversation(ownership, Some((parent, at)), context)
            .await?;
        Ok(self.conversation(record.id))
    }

    /// A handle for an existing conversation.
    #[must_use]
    pub fn conversation(&self, id: ConversationId) -> Conversation {
        Conversation {
            harness: self.clone(),
            id,
        }
    }

    /// The conversation record, when it exists.
    pub async fn conversation_record(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> Result<Option<ConversationRecord>, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.session.conversation(id, context).await?)
    }

    /// Resolve one conversation's agent (upstream `resolveAgent`).
    pub async fn agent(
        &self,
        id: ConversationId,
        snapshot: Option<&RegistrySnapshot>,
        context: &Context,
    ) -> Result<Agent, HarnessError> {
        self.assert_usable()?;
        let registry = snapshot
            .cloned()
            .unwrap_or_else(|| self.inner.registry.snapshot());
        let state = self
            .inner
            .session
            .snapshot(&agent_address(id), context)
            .await?
            .map(|value| decode_agent(&value))
            .unwrap_or_default();
        let settings = self.settings();
        Ok(resolve_agent(&registry, &settings, &state))
    }

    // ─── Submissions ────────────────────────────────────────────────────────

    /// Admit one submission (upstream `admitSubmission`).
    ///
    /// One commit appends the entry, mutates `pi.inbox`, creates the
    /// submission and starts the run when the conversation is idle. A known
    /// `requestId` returns the existing submission without writing; a
    /// `whenBusy: "reject"` input returns [`HarnessError::Invalid`] with the
    /// upstream busy message. The returned value is the committed record;
    /// [`Harness::submit_handle`] returns the awaitable/abortable handle.
    ///
    /// When telemetry is installed, the admission commit runs inside the
    /// `pi.durable.submit` span. A terminal submission's
    /// `pi.durable.submission` event is emitted once by the session's commit
    /// publication.
    pub async fn submit(
        &self,
        conversation: ConversationId,
        draft: SubmissionDraft,
        context: Context,
    ) -> Result<SubmissionRecord, HarnessError> {
        let (record, _) = self.submit_admitted(conversation, draft, context).await?;
        Ok(record)
    }

    /// Admit one submission and return its handle (upstream
    /// `Submissions.submit`).
    ///
    /// The same admission as [`Harness::submit`]; the handle adds
    /// [`Submission::wait`] and [`Submission::abort`].
    pub async fn submit_handle(
        &self,
        conversation: ConversationId,
        draft: SubmissionDraft,
        context: Context,
    ) -> Result<Submission, HarnessError> {
        let (record, _) = self.submit_admitted(conversation, draft, context).await?;
        Ok(Submission::new(self.clone(), record.id))
    }

    /// The admission body shared by [`Harness::submit`] and
    /// [`Harness::submit_handle`].
    pub(crate) async fn submit_admitted(
        &self,
        conversation: ConversationId,
        draft: SubmissionDraft,
        context: Context,
    ) -> Result<(SubmissionRecord, Admission), HarnessError> {
        self.assert_usable()?;
        // Upstream `Submissions.submit` resumes before admitting: a submission
        // that starts a run must not sit behind a paused scheduler.
        self.inner.scheduler.try_resume()?;
        let telemetry = &self.inner.telemetry;
        let (span, context) = submit_span(telemetry, context, &draft, conversation);
        let now = self.now();
        let queue_modes = QueueModes::from_settings(&self.settings());
        let mut slot = Some(draft);
        let admission_telemetry = telemetry.clone();
        let admission_span = span;
        let scope = TransactionScope {
            conversation_id: Some(conversation),
            ..TransactionScope::default()
        };
        let admitted: Admitted = match self
            .inner
            .session
            .commit_scoped(scope, context.clone(), move |tx, state| {
                Box::pin(async move {
                    let draft = slot.take().ok_or_else(|| {
                        StorageError::invalid("the submission draft was consumed")
                    })?;
                    let admitted = admit_submission_in(
                        state,
                        tx,
                        conversation,
                        draft,
                        now,
                        queue_modes,
                        SubmitSpan {
                            telemetry: &admission_telemetry,
                            handle: admission_span,
                        },
                    )
                    .await?;
                    Ok(Box::new(admitted) as JobValue)
                })
            })
            .await
        {
            Ok(admitted) => admitted,
            Err(error) => {
                telemetry.end_submit_span(span, None, None, SpanStatus::error_only());
                return Err(HarnessError::Storage(error));
            }
        };
        let Some(id) = admitted.id else {
            telemetry.end_submit_span(span, None, None, SpanStatus::error_only());
            let Admission::Rejected(busy) = admitted.admission else {
                return Err(HarnessError::Invalid(
                    "the submission was rejected without a reason".to_owned(),
                ));
            };
            return Err(HarnessError::Invalid(busy.to_string()));
        };
        let record = match self.inner.session.submission(id, &context).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                telemetry.end_submit_span(span, Some(id.as_i64()), None, SpanStatus::error_only());
                return Err(HarnessError::Invalid(format!(
                    "Submission {id} was not committed"
                )));
            }
            Err(error) => {
                telemetry.end_submit_span(span, Some(id.as_i64()), None, SpanStatus::error_only());
                return Err(HarnessError::Storage(error));
            }
        };
        let result = admitted.admission.status().map(|status| match status {
            AdmissionStatus::Queued => "queued",
            AdmissionStatus::Placed => "placed",
            AdmissionStatus::Done => "done",
        });
        telemetry.end_submit_span(span, Some(id.as_i64()), result, SpanStatus::Ok);
        Ok((record, admitted.admission))
    }

    /// One committed submission record (upstream `submission`).
    ///
    /// [`Harness::submission_handle`] is the awaitable/abortable form; this
    /// record-returning method stays for compatibility.
    pub async fn submission(
        &self,
        id: SubmissionId,
        context: &Context,
    ) -> Result<Option<SubmissionRecord>, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.session.submission(id, context).await?)
    }

    /// A handle for an existing submission (upstream `Submissions.get`).
    pub async fn submission_handle(
        &self,
        id: SubmissionId,
        context: &Context,
    ) -> Result<Option<Submission>, HarnessError> {
        self.assert_usable()?;
        match self.inner.session.submission(id, context).await? {
            Some(_) => Ok(Some(Submission::new(self.clone(), id))),
            None => Ok(None),
        }
    }

    /// Withdraw a queued submission (upstream `abortSubmission`).
    ///
    /// Returns `None` when the submission does not exist, or when
    /// `conversation` is supplied and the submission belongs to another
    /// conversation (upstream's `not_found`). A queued submission is settled
    /// `unanswered` with reason `aborted` and its inbox item is removed in the
    /// same commit; placed and terminal submissions are reported unchanged.
    pub async fn abort_submission(
        &self,
        id: SubmissionId,
        context: Context,
        conversation: Option<ConversationId>,
    ) -> Result<Option<SubmissionAbortResult>, HarnessError> {
        self.assert_usable()?;
        let result: Option<SubmissionAbortResult> = self
            .inner
            .session
            .commit(context, move |tx, state| {
                Box::pin(async move {
                    let context = tx.context().clone();
                    let storage = state.storage.storage();
                    let Some(record) = state.storage.read(&context, storage.submission(id)).await?
                    else {
                        let value: JobValue = Box::new(None::<SubmissionAbortResult>);
                        return Ok(value);
                    };
                    if conversation.is_some_and(|owner| owner != record.conversation_id) {
                        let value: JobValue = Box::new(None::<SubmissionAbortResult>);
                        return Ok(value);
                    }
                    let result = match record.status {
                        SubmissionStatus::Queued => {
                            let (inbox_value, committed) = read_conversation_document_state(
                                state,
                                tx,
                                &context,
                                &INBOX_DEFINITION,
                                record.conversation_id,
                            )
                            .await?;
                            let mut inbox: InboxState =
                                serde_json::from_value(Value::Object(inbox_value))
                                    .unwrap_or_default();
                            inbox.items.retain(|item| item.id() != id);
                            let value = match serde_json::to_value(&inbox) {
                                Ok(Value::Object(object)) => object,
                                _ => JsonObject::new(),
                            };
                            stage_conversation_document_state(
                                tx,
                                record.conversation_id,
                                &INBOX_DEFINITION,
                                value,
                                committed,
                            );
                            tx.stage_submission_change(
                                id,
                                SubmissionChange::Unanswered {
                                    reason: "aborted".to_owned(),
                                    detail: None,
                                },
                            );
                            SubmissionAbortResult::Aborted
                        }
                        SubmissionStatus::Placed => SubmissionAbortResult::AlreadyPlaced,
                        SubmissionStatus::Done | SubmissionStatus::Unanswered => {
                            SubmissionAbortResult::Settled
                        }
                    };
                    let value: JobValue = Box::new(Some(result));
                    Ok(value)
                })
            })
            .await?;
        Ok(result)
    }

    /// Request a manual compaction of `conversation` (upstream
    /// `Conversation.compact`).
    ///
    /// The task and its `pi.live` status are staged in **one** commit
    /// ([`create_compaction_in_state`]), so a crash cannot leave a runnable
    /// task without its presentation. Like upstream, the call resumes the
    /// task registry first: a manual compaction is a host request, not a
    /// scheduler decision.
    pub async fn compact(
        &self,
        conversation: ConversationId,
        instructions: Option<String>,
        context: Context,
    ) -> Result<TaskId, HarnessError> {
        self.assert_usable()?;
        self.inner.scheduler.try_resume()?;
        let input = CompactionInput {
            reason: CompactionReason::Manual,
            instructions,
        };
        let mut slot = Some(input);
        let scope = TransactionScope {
            conversation_id: Some(conversation),
            ..TransactionScope::default()
        };
        let id = self
            .inner
            .session
            .commit_scoped(scope, context, move |tx, state| {
                Box::pin(async move {
                    let input = slot.take().ok_or_else(|| {
                        StorageError::invalid("the compaction input was consumed")
                    })?;
                    let id = create_compaction_in_state(state, tx, conversation, input, None)
                        .await
                        .map_err(StorageError::invalid)?;
                    Ok(Box::new(id) as JobValue)
                })
            })
            .await?;
        Ok(id)
    }

    /// Mark every live non-background task reachable from `conversation`
    /// (spec §5.4) and wait until it is idle.
    pub async fn abort_conversation(
        &self,
        conversation: ConversationId,
        background: bool,
    ) -> Result<(), HarnessError> {
        self.assert_usable()?;
        // Upstream `Conversation.abort` resumes before marking, so the abort
        // handlers can actually run when the scheduler was paused.
        self.inner.scheduler.try_resume()?;
        self.inner
            .scheduler
            .abort_conversation(conversation, background)
            .await?;
        Ok(())
    }

    /// Mark one task for abort (upstream `abortTask`).
    pub async fn abort_task(&self, id: TaskId) -> Result<AbortResult, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.scheduler.abort(id).await?)
    }

    /// Run a task parked by the restart limit again.
    pub async fn retry_task(&self, id: TaskId) -> Result<(), HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.scheduler.retry_task(id).await?)
    }

    // ─── Inspection ─────────────────────────────────────────────────────────

    /// Live tasks and unsettled submissions. Writes nothing and runs no task
    /// code.
    pub async fn inspect(&self, context: &Context) -> Result<HarnessInspection, HarnessError> {
        self.assert_usable()?;
        let Inspection {
            scheduling, tasks, ..
        } = self.inner.scheduler.inspect().await?;
        let mut submissions = Vec::new();
        for status in [SubmissionStatus::Queued, SubmissionStatus::Placed] {
            let query = SubmissionQuery {
                status: Some(status),
                ..SubmissionQuery::default()
            };
            submissions.extend(self.scan_submissions(query, context).await?);
        }
        submissions.sort_by_key(|record| record.id.as_i64());
        Ok(HarnessInspection {
            scheduling,
            tasks,
            submissions,
        })
    }

    /// Every live task with its owner edge and owned conversations (spec §9.5).
    pub async fn task_graph(
        &self,
        context: &Context,
    ) -> Result<crate::harness::task_graph::TaskGraphStateHandle, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.task_graph.state(context).await?)
    }

    /// The task graph as a serialized exact-frame watch.
    pub async fn watch_task_graph(
        &self,
        context: &Context,
    ) -> Result<crate::harness::task_graph::TaskGraphWatch, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.task_graph.watch(context).await?)
    }

    /// Session total: every conversation's committed `pi.usage` summed.
    ///
    /// Each document is read at its own point; totals only grow.
    pub async fn usage(&self, context: &Context) -> Result<UsageState, HarnessError> {
        self.assert_usable()?;
        let conversations = self
            .scan_conversations(ConversationQuery::default(), context)
            .await?;
        let mut total = UsageState::default();
        for record in conversations {
            let resolved = usage_address(record.id);
            if let Some(value) = self.inner.session.snapshot(&resolved, context).await? {
                let state: UsageState =
                    serde_json::from_value(Value::Object(value)).unwrap_or_default();
                add_usage_state(&mut total, &state);
            }
        }
        Ok(total)
    }

    // ─── Documents ──────────────────────────────────────────────────────────

    /// The committed value at `resolved`, if the document is live.
    pub async fn snapshot(
        &self,
        resolved: &ResolvedAddress,
        context: &Context,
    ) -> Result<Option<JsonObject>, HarnessError> {
        self.assert_usable()?;
        Ok(self.inner.session.snapshot(resolved, context).await?)
    }

    /// Load, create, edit and stage a document in one commit.
    pub async fn doc<F>(
        &self,
        resolved: ResolvedAddress,
        definition: AnyDocDefinition,
        context: Context,
        edit: F,
    ) -> Result<(), HarnessError>
    where
        F: FnOnce(&mut JsonObject) + Send + 'static,
    {
        self.assert_usable()?;
        self.inner
            .session
            .doc(resolved, definition, context, edit)
            .await?;
        Ok(())
    }

    /// Attach a committed-state observer to one incarnation (spec §9).
    ///
    /// The observer is bound to exactly one incarnation: a retirement is
    /// terminal and a replacement at the same address is a different observer.
    /// Release it with [`Harness::detach`].
    ///
    /// Returns `None` when no incarnation is live at the address.
    pub async fn document_state(
        &self,
        resolved: &ResolvedAddress,
        definition: &AnyDocDefinition,
        context: &Context,
    ) -> Result<Option<Attached>, HarnessError> {
        self.assert_usable()?;
        let Some(loaded) = self.load_document(resolved, definition, context).await? else {
            return Ok(None);
        };
        let address_id = resolved.id.clone();
        let slot = Arc::new(std::sync::Mutex::new(None));
        let write = slot.clone();
        let loaded_for_line = loaded.clone();
        self.inner
            .session
            .handle()
            .maintain(move |inner| {
                let now = inner.now();
                inner.documents.insert(loaded_for_line.clone(), now);
                let attached = attach_state(inner, address_id, &loaded_for_line);
                *write
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attached);
            })
            .await?;
        let attached = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Ok(attached)
    }

    /// Release a [`Harness::document_state`] observer and its pin.
    pub async fn detach(&self, attached: &Attached) -> Result<(), HarnessError> {
        let attached = attached.clone();
        self.inner
            .session
            .handle()
            .maintain(move |inner| detach(inner, &attached))
            .await?;
        Ok(())
    }

    /// Watch one document incarnation (spec §9).
    ///
    /// `listener` is invoked serially for the current revision and every later
    /// committed revision of this incarnation (and its retirement); returning
    /// `false` ends the watch. The current revision is delivered before this
    /// call returns. Later frames are only queued on the commit line and are
    /// drained by a delivery task off the line, in commit order, so a slow
    /// listener never stalls a commit. Delivery is buffered, so a listener that
    /// runs long sees the frame queue collapse past
    /// [`MAX_PENDING_WATCH_FRAMES`](crate::session::observation::MAX_PENDING_WATCH_FRAMES)
    /// frames instead of growing without bound. The acquisition context's
    /// cancellation stops the watch when a Tokio runtime is available; outside
    /// one, callers must stop it explicitly.
    pub async fn watch_doc(
        &self,
        resolved: &ResolvedAddress,
        definition: &AnyDocDefinition,
        context: &Context,
        listener: impl Fn(&JsonObject) -> bool + Send + Sync + 'static,
    ) -> Result<Option<DocumentWatch>, HarnessError> {
        self.assert_usable()?;
        // Attach to committed state, so a deferred commit is stored first.
        self.inner.session.flush_deferred(context).await?;
        let address = resolved.address.clone();
        let definition = definition.clone();
        // Capture the cancellation signal before the context moves into the
        // line job. Upstream's `CommittedWatch.observeCancellation` stops a
        // watch when its acquisition context aborts.
        let cancellation = context.signal().cloned();
        let context = context.clone();
        let session = self.inner.session.clone();
        let owner = Arc::downgrade(&self.inner);
        let liveness = self.inner.watch_liveness.subscribe();
        // The delivery task outlives any one call, so it holds `Inner` weakly:
        // a strong handle here would form a cycle through the session's commit
        // subscribers. A listener panic is still reported while the harness is
        // alive.
        let watch_report: Report = {
            let inner = Arc::downgrade(&self.inner);
            Arc::new(move |message: &str| {
                if let Some(inner) = inner.upgrade() {
                    Harness { inner }.report(message, ReportInfo::ListenerError);
                }
            })
        };
        // One line job reads the current committed revision and registers the
        // commit subscription at the same point on the line. The line runs
        // jobs one at a time, so no commit can land between the read and the
        // registration: a commit published before this job is already in the
        // value read here, and every commit published after it reaches the
        // listener.
        let watch: Option<(CommittedWatch, u64, Arc<WatchDelivery>)> = self
            .inner
            .session
            .handle()
            .read_on_line(move |state| {
                Box::pin(async move {
                    let storage = state.storage.storage();
                    let record = state
                        .storage
                        .read(
                            &context,
                            storage.find_document(address, crate::types::DocumentPoint::Current),
                        )
                        .await?;
                    let Some(record) = record else {
                        let value: JobValue =
                            Box::new(None::<(CommittedWatch, u64, Arc<WatchDelivery>)>);
                        return Ok(value);
                    };
                    let Some(stored) = state
                        .storage
                        .read(
                            &context,
                            storage.document(record.id, crate::types::DocumentPoint::Current),
                        )
                        .await?
                    else {
                        return Err(StorageError::invalid(format!(
                            "Document {} cannot be read",
                            record.id
                        )));
                    };
                    let value =
                        definition.materialize_value(&record, stored.version, stored.value)?;
                    let initial = Some(value);
                    let version = definition.common.version;
                    let watch = CommittedWatch::new(initial.clone(), version);
                    // A watch starts with the revision it was built from:
                    // queue it as the first frame, versioned like the value it
                    // carries, so `start` delivers the current revision before
                    // any later commit.
                    watch
                        .core()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .advance(initial, Vec::new(), version, context.clone());
                    let incarnation = record.id;
                    // The commit listener only queues frames and wakes the
                    // delivery loop; it never invokes host code on the line.
                    let delivery = Arc::new(WatchDelivery::new(
                        watch.clone(),
                        watch_report,
                        owner,
                        liveness,
                    ));
                    let advance = delivery.clone();
                    let subscription =
                        session.subscribe_commits(Arc::new(move |publication, context| {
                            advance_watch(&advance, publication, incarnation, context);
                        }))?;
                    let value: JobValue = Box::new(Some((watch, subscription, delivery)));
                    Ok(value)
                })
            })
            .await?;
        let Some((watch, subscription, delivery)) = watch else {
            return Ok(None);
        };
        watch.start(move |frame| match &frame.value {
            Some(value) => listener(value),
            None => false,
        });
        let close_listener = next_owned_close_id();
        let stop = Arc::new(WatchStop {
            stopped: AtomicBool::new(false),
            session: self.inner.session.clone(),
            subscription,
            close_listener,
            watch: watch.clone(),
            delivery: delivery.clone(),
            cancel: std::sync::Mutex::new(None),
        });
        // A close ends the watch; a failure ends it with the same reason every
        // other observer uses. The id-keyed registration lets `stop()` remove
        // it again instead of retaining this watch's state until close.
        let closing_stop = stop.clone();
        let session = self.inner.session.clone();
        if let Err(error) = self
            .inner
            .session
            .handle()
            .maintain(move |inner| {
                register_owned_close_listener(
                    inner,
                    close_listener,
                    Arc::new(move || {
                        closing_stop.stop_with(match session.failure() {
                            Some(error) => WatchEnd::SessionFailed(error),
                            None => WatchEnd::SessionClosed,
                        });
                    }),
                );
            })
            .await
        {
            // The close listener could not be installed (the session is
            // already closing); no watcher would ever stop this watch, so
            // release it here instead of leaking the subscription.
            stop.stop_with(match self.inner.session.failure() {
                Some(error) => WatchEnd::SessionFailed(error),
                None => WatchEnd::SessionClosed,
            });
            return Err(error.into());
        }
        // The listener is installed and `start` drained the initial prefix;
        // only now may the delivery task run, so it can never overlap that
        // synchronous drain.
        delivery.start();
        let handle = DocumentWatch {
            watch,
            delivery,
            stop,
            handles: Arc::new(AtomicUsize::new(1)),
        };
        // `Context` exposes its cancellation signal; install the same stop
        // upstream's `observeCancellation` performs. Without a Tokio runtime
        // there is no task to await the signal, so the caller must stop the
        // watch explicitly.
        if let Some(signal) = cancellation {
            if signal.is_aborted() {
                handle.stop.stop_with(WatchEnd::Cancelled);
            } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let stop = Arc::downgrade(&handle.stop);
                let task = runtime.spawn(async move {
                    signal.cancelled().await;
                    if let Some(stop) = stop.upgrade() {
                        stop.stop_with(WatchEnd::Cancelled);
                    }
                });
                *handle
                    .stop
                    .cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
            }
        }
        Ok(Some(handle))
    }

    /// The provider session id of `conversation`, minting one when absent.
    ///
    /// Upstream `ensureProviderSessionId`; see
    /// [`ensure_provider_session_id`](crate::harness::provider::ensure_provider_session_id).
    pub async fn provider_session_id(
        &self,
        conversation: ConversationId,
        context: Context,
    ) -> Result<String, HarnessError> {
        self.assert_usable()?;
        Ok(
            ensure_provider_session_id(&self.inner.session, conversation, self.now(), context)
                .await?,
        )
    }
}
