use super::*;

// ─── Conversation creation hook ─────────────────────────────────────────────

/// Stage a new conversation's built-in documents inside its creating commit.
///
/// Port of upstream `HarnessImpl.conversationCreated`
/// (`harness/harness.ts:410-418`): every commit that creates or forks a
/// conversation also writes `pi.live`, `pi.inbox`, `pi.usage`, `pi.provider`
/// and (for a fresh conversation) `pi.agent`. Running inside the creating
/// transaction is what closes the crash window: a conversation without its
/// documents can never be committed.
///
/// A fork already copied `pi.agent` (`fork: asOf`); staging a second
/// incarnation at that address would leave two live documents there, so the
/// agent is skipped when `record.parent` is set. The other four are
/// `fork: initial`, which is exactly why they are created fresh here.
///
/// A **task-owned** conversation copies the committed `pi.agent` of the
/// owner task's conversation into its own fresh agent draft, so a subagent
/// inherits the parent's model, thinking level, extensions, tool filters,
/// instructions and working directory (upstream `createAgent`,
/// `harness/agent.ts:172-182`). The copy happens in the same creating commit,
/// so a crash can never leave the child with an empty agent.
pub(crate) fn stage_builtin_conversation_documents<'a>(
    tx: &'a mut Transaction,
    record: &'a ConversationRecord,
) -> ConversationCreatedFuture<'a> {
    Box::pin(async move {
        for (kind, definition) in conversation_definitions() {
            if record.parent.is_some() && kind == AGENT_KIND {
                continue;
            }
            let address = DocumentAddress {
                kind: kind.to_owned(),
                scope: DocumentScope::Conversation {
                    conversation_id: record.id,
                },
                key: None,
            };
            let id = address_id(&address);
            // Only `pi.agent` has an inherited seed; the other built-in
            // documents start from their definition's initial value.
            let value = if kind == AGENT_KIND {
                match agent_seed_for(tx, record).await? {
                    Some(seed) => seed,
                    None => definition.initial_value(),
                }
            } else {
                definition.initial_value()
            };
            tx.stage_document(StagedDocument {
                address,
                address_id: id,
                definition: Some(DocDefinition {
                    kind: definition.common.kind.clone(),
                    version: definition.common.version,
                    semantics: definition.common.semantics,
                }),
                family: None,
                value,
                created: true,
                loaded: None,
                retire: false,
            });
        }
        Ok(())
    })
}

/// The `pi.agent` value a new task-owned conversation inherits, or `None` when
/// the conversation has no owner (a root or independent conversation).
///
/// Read-your-writes first: an owner agent staged earlier in this same commit
/// wins; otherwise the owner conversation's committed value is read through
/// [`Transaction::committed_document`]. An owner without a live agent document
/// yields `None`, so the child starts from the definition's initial `{}`
/// instead of failing the creation.
pub(crate) async fn agent_seed_for(
    tx: &mut Transaction,
    record: &ConversationRecord,
) -> Result<Option<JsonObject>, StorageError> {
    let Some(owner) = &record.owner else {
        return Ok(None);
    };
    let address = agent_address(owner.conversation_id);
    if let Some(staged) = tx
        .latest_document(&address.id)
        .filter(|document| !document.retire)
    {
        return Ok(Some(staged.value.clone()));
    }
    tx.committed_document(address.address).await
}

// ─── Behaviour wiring ───────────────────────────────────────────────────────

/// The checkpoint predicates of the built-in conversation documents.
///
/// [`StagedDocument`] carries only the identity form of a definition, so
/// assembly resolves `checkpointWhen` through this trait. Every built-in
/// definition already declares its predicate; this maps a kind to it.
pub(crate) struct BuiltinBehaviours;

impl DocBehaviours for BuiltinBehaviours {
    fn checkpoint_when(&self, _address_id: &str, kind: &str) -> Option<DocCheckpointWhen> {
        match kind {
            AGENT_KIND => Some(agent_definition().checkpoint_when),
            LIVE_KIND => Some(crate::harness::live::LIVE_DEFINITION.checkpoint_when),
            INBOX_KIND => Some(crate::harness::inbox::INBOX_DEFINITION.checkpoint_when),
            PROVIDER_KIND => Some(crate::harness::documents::provider_definition().checkpoint_when),
            USAGE_KIND => Some(crate::harness::usage::USAGE_DEFINITION.checkpoint_when),
            _ => None,
        }
    }
}

// ─── Addresses and codecs ───────────────────────────────────────────────────

/// The `pi.agent` address of one conversation.
#[must_use]
pub fn agent_address(conversation: ConversationId) -> ResolvedAddress {
    conversation_address(AGENT_KIND, conversation)
}

/// The `pi.usage` address of one conversation.
#[must_use]
pub fn usage_address(conversation: ConversationId) -> ResolvedAddress {
    conversation_address(USAGE_KIND, conversation)
}

/// A conversation-owned, latest-only document address of `kind`.
///
/// The owner is always supplied here, so the address cannot be rejected for
/// its scope; the expect below names that invariant.
pub(crate) fn conversation_address(kind: &str, conversation: ConversationId) -> ResolvedAddress {
    ResolvedAddress::new(
        kind,
        DocumentSemantics::ConversationLatest {
            fork: DocumentFork::Initial,
        },
        Some(crate::documents::DocOwner::Conversation(conversation)),
        None,
    )
    .unwrap_or_else(|error| {
        panic!("conversation document {kind} needs a conversation owner: {error:?}")
    })
}

pub(crate) fn decode_agent(value: &JsonObject) -> AgentState {
    serde_json::from_value(Value::Object(value.clone())).unwrap_or_default()
}

pub(crate) fn encode_agent(state: &AgentState) -> JsonObject {
    match serde_json::to_value(state) {
        Ok(Value::Object(object)) => object,
        _ => JsonObject::new(),
    }
}

/// The telemetry description of a report: its fixed type, reason, extension
/// and task id.
///
/// The type and reason strings are the wire values declared by
/// [`REPORT_TYPES`](crate::harness::telemetry::REPORT_TYPES) and
/// [`REPORT_REASONS`](crate::harness::telemetry::REPORT_REASONS); matching here keeps the
/// no-sink path free of serialization and allocation.
pub(in crate::harness) fn report_telemetry(
    info: &ReportInfo,
) -> (
    &'static str,
    Option<&'static str>,
    Option<&str>,
    Option<i64>,
) {
    match info {
        ReportInfo::SessionFailed => ("session_failed", None, None, None),
        ReportInfo::TaskFaulted {
            task,
            extension,
            reason,
        } => (
            "task_faulted",
            Some(match reason {
                TaskFaultReason::Threw => "threw",
                TaskFaultReason::RestartLimit => "restart_limit",
            }),
            extension.as_deref(),
            Some(task.id.as_i64()),
        ),
        ReportInfo::TaskParked { task, extension } => (
            "task_parked",
            None,
            extension.as_deref(),
            Some(task.id.as_i64()),
        ),
        ReportInfo::MigrationFailed { task, extension } => (
            "migration_failed",
            None,
            extension.as_deref(),
            Some(task.id.as_i64()),
        ),
        ReportInfo::TaskOutdated {
            task,
            extension,
            reason,
        } => (
            "task_outdated",
            Some(match reason {
                TaskOutdatedReason::MissingTask => "missing_task",
                TaskOutdatedReason::IncompatibleTask => "incompatible_task",
            }),
            extension.as_deref(),
            Some(task.id.as_i64()),
        ),
        ReportInfo::TaskError { task, extension } => (
            "task_error",
            None,
            extension.as_deref(),
            Some(task.id.as_i64()),
        ),
        ReportInfo::ExtensionError {
            extension, task, ..
        } => (
            "extension_error",
            None,
            extension.as_deref(),
            task.as_ref().map(|task| task.id.as_i64()),
        ),
        ReportInfo::HostError { task, .. } => (
            "host_error",
            None,
            None,
            task.as_ref().map(|task| task.id.as_i64()),
        ),
        ReportInfo::ListenerError => ("listener_error", None, None, None),
    }
}

/// Feed one committed publication into a document watch.
///
/// Runs on the session's mutation line, so it must stay cheap: it appends the
/// matching frames to the watch core and wakes the delivery loop. The listener
/// itself runs on that loop, never here.
pub(in crate::harness::engine) fn advance_watch(
    delivery: &WatchDelivery,
    publication: &CommitPublication,
    incarnation: crate::ids::DocumentId,
    context: &Context,
) {
    let mut queued = false;
    for change in &publication.changes {
        let crate::session::publication::CommitChange::Document(
            crate::types::DocumentCommitChange::Document {
                record,
                version,
                value,
                ops,
                ..
            },
        ) = change
        else {
            continue;
        };
        if record.id != incarnation {
            continue;
        }
        delivery
            .watch
            .core()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .advance(
                value.clone(),
                ops.clone(),
                version.unwrap_or(0),
                context.clone(),
            );
        queued = true;
    }
    if queued {
        delivery.wake();
    }
}

/// The system clock in epoch milliseconds.
pub(crate) fn system_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Start `pi.durable.submit` for one admission and overlay its carrier on the
/// admission context.
///
/// Upstream's shape: an **input** starts a root trace and links to its caller;
/// a **write** is the caller's child. Both relations are empty when the caller
/// carries no extractable context, and every step is a no-op without a sink.
///
/// The rewritten context is what makes the carrier durable: the admission
/// commit writes `tx.context().trace_carrier()` onto every submission record it
/// creates, and the generation task started from those submission ids inherits
/// the first one as its [`TaskRecord::trace`], so its phase spans parent to
/// this admission.
pub(crate) fn submit_span(
    telemetry: &HarnessTelemetry,
    context: Context,
    draft: &SubmissionDraft,
    conversation: ConversationId,
) -> (SpanHandle, Context) {
    if !telemetry.enabled() {
        return (SpanHandle::NONE, context);
    }
    let caller = telemetry.extract(context.trace_carrier());
    let type_name = match draft.submission_type() {
        SubmissionType::Input => "input",
        SubmissionType::Write => "write",
    };
    let (parent, links) = match draft.submission_type() {
        SubmissionType::Input => {
            let links: Vec<SpanLink<'_>> = caller.map(SpanLink::new).into_iter().collect();
            (None, links)
        }
        SubmissionType::Write => (caller, Vec::new()),
    };
    let span = telemetry.start_submit_span(type_name, conversation.as_i64(), parent, &links);
    let context = match telemetry.inject(span) {
        Some(carrier) => context.with_trace_carrier(carrier).with_span_handle(span),
        None => context,
    };
    (span, context)
}
