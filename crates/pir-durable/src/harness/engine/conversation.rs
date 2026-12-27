use super::*;

// ─── Conversation handle ────────────────────────────────────────────────────

/// One conversation of a harness.
///
/// A thin handle: every operation composes a module that already owns the
/// behaviour. It exposes upstream's `agent`, `configure`, `submit`, `reset`,
/// `compact`, `commit`, `context`, `entries`, `fork`, `abort`, `waitForIdle`
/// and `watch`; the view mount behind `watch` is
/// [`view::ConversationViews`](crate::harness::view::ConversationViews).
#[derive(Clone)]
pub struct Conversation {
    pub(crate) harness: Harness,
    pub(crate) id: ConversationId,
}

impl std::fmt::Debug for Conversation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conversation")
            .field("id", &self.id)
            .finish()
    }
}

impl Conversation {
    /// The conversation identifier.
    #[must_use]
    pub fn id(&self) -> ConversationId {
        self.id
    }

    /// The harness this conversation belongs to.
    #[must_use]
    pub fn harness(&self) -> &Harness {
        &self.harness
    }

    /// Fork this conversation at `at` (spec §3.7).
    ///
    /// A fork copies every `asOf`/`current` document and starts `initial` ones
    /// empty, then gets its own built-in documents.
    pub async fn fork(
        &self,
        at: EntryId,
        ownership: ConversationOwnership,
        context: Context,
    ) -> Result<Conversation, HarnessError> {
        self.harness.fork(self.id, at, ownership, context).await
    }

    /// Mark every live non-background task reachable from this conversation
    /// (spec §5.4) and wait for it to be idle.
    pub async fn abort(&self, background: bool) -> Result<(), HarnessError> {
        self.harness.abort_conversation(self.id, background).await
    }

    /// Resolve when this conversation's ordinary ownership scope is idle.
    pub async fn wait_for_idle(&self) -> Result<(), HarnessError> {
        // Upstream `Conversation.waitForIdle` resumes first; otherwise a
        // pending task behind a paused scheduler would never reach idle.
        self.harness.inner.scheduler.try_resume()?;
        self.harness
            .scheduler()
            .wait_for_idle(Some(self.id))
            .await?;
        Ok(())
    }

    /// The conversation's committed `pi.agent` resolved against `snapshot`, or
    /// the current registry when `snapshot` is absent.
    pub async fn agent(
        &self,
        snapshot: Option<&RegistrySnapshot>,
        context: &Context,
    ) -> Result<Agent, HarnessError> {
        self.harness.agent(self.id, snapshot, context).await
    }

    /// Admit one submission (upstream `Conversation.submit`).
    pub async fn submit(
        &self,
        draft: SubmissionDraft,
        context: Context,
    ) -> Result<SubmissionRecord, HarnessError> {
        self.harness.submit(self.id, draft, context).await
    }

    /// Admit one submission and return its handle (upstream
    /// `Conversation.submit` returns a `Submission`).
    ///
    /// [`Conversation::submit`] keeps returning the committed record for
    /// compatibility; this is the awaitable/abortable form.
    pub async fn submit_handle(
        &self,
        draft: SubmissionDraft,
        context: Context,
    ) -> Result<Submission, HarnessError> {
        self.harness.submit_handle(self.id, draft, context).await
    }

    /// Admit a `pi.reset` entry, carrying `handoff` as a user message when
    /// given (upstream `Conversation.reset`).
    ///
    /// The write is admitted like any other submission: placed at once when
    /// idle, otherwise queued and placed at the next boundary. The reset's
    /// `head: "self"` starts a new context at its own entry, so entries before
    /// it leave the active range.
    pub async fn reset(
        &self,
        handoff: Option<String>,
        context: Context,
    ) -> Result<SubmissionRecord, HarnessError> {
        self.harness.reset(self.id, handoff, context).await
    }

    /// Committed raw active transcript and model context, or the context as of
    /// `at` (upstream `Conversation.context`).
    ///
    /// With `at`, the view is the one `fork(at)` would start from, without
    /// creating a conversation. An `at` that is not visible from this
    /// conversation is an error, exactly as upstream's bounds capture rejects
    /// it.
    pub async fn context(
        &self,
        context: Context,
        at: Option<EntryId>,
    ) -> Result<ContextView, HarnessError> {
        self.harness.read_context(self.id, at, &context).await
    }

    /// One page of this conversation's fork-aware entry history (upstream
    /// `Conversation.entries`).
    ///
    /// `query.conversation_id` is overwritten with this handle's id, so the
    /// caller supplies only the bounds and order.
    pub async fn entries(
        &self,
        mut query: EntryQuery,
        limit: usize,
        cursor: Option<Cursor>,
        context: &Context,
    ) -> Result<Page<EntryRecord>, HarnessError> {
        self.harness.assert_usable()?;
        query.conversation_id = self.id;
        Ok(self
            .harness
            .inner
            .session
            .scan_entries(query, limit, cursor, context)
            .await?)
    }

    /// One commit whose `tx.create_task()` defaults to this conversation
    /// (upstream `Conversation.commit`).
    pub async fn commit<T, F>(&self, context: Context, run: F) -> Result<T, HarnessError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Transaction, &'a SessionState<'_>) -> CommitFuture<'a>
            + Send
            + 'static,
    {
        self.harness.assert_usable()?;
        let scope = TransactionScope {
            conversation_id: Some(self.id),
            ..TransactionScope::default()
        };
        Ok(self
            .harness
            .inner
            .session
            .commit_scoped(scope, context, run)
            .await?)
    }

    /// The structural conversation view as a serialized exact-frame watch
    /// (upstream `Conversation.watch`).
    ///
    /// The initial revision is delivered on [`ConversationWatch::start`] and
    /// later commits arrive in commit order; returning `false` from the
    /// listener ends the watch. The acquisition context's cancellation stops
    /// the watch when a Tokio runtime is available.
    pub async fn watch(&self, context: &Context) -> Result<ConversationWatch, HarnessError> {
        self.harness.assert_usable()?;
        let attached = self
            .harness
            .inner
            .views
            .attach(self.id, ConversationWatchObserver::new, context)
            .await?;
        ConversationWatch::new(attached, context)
    }

    /// Request a manual compaction (upstream `Conversation.compact`).
    pub async fn compact(
        &self,
        instructions: Option<String>,
        context: Context,
    ) -> Result<TaskId, HarnessError> {
        self.harness.compact(self.id, instructions, context).await
    }

    /// Apply one `pi.agent` change in its own commit.
    pub async fn configure(
        &self,
        change: &AgentChange,
        context: Context,
    ) -> Result<(), HarnessError> {
        let change = change.clone();
        self.harness
            .inner
            .session
            .doc(
                agent_address(self.id),
                agent_definition(),
                context,
                move |value| {
                    let state: AgentState = decode_agent(value);
                    *value = encode_agent(&configure(&state, &change));
                },
            )
            .await?;
        Ok(())
    }
}
