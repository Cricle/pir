use super::*;

/// Builds the prompt-start projection in ONE blocking task: widen a paged
/// session, then build the projection and branch snapshot.
///
/// The starting messages are NOT appended here: the loop owns their
/// lifecycle (extension `message_start`/`message_end` with the handler
/// replacement applied) and persists them at their `message_end` through
/// [`AgentSession::preamble_persist_fn`]. The projection therefore covers the
/// prior transcript only; the loop appends the starting messages on top.
///
/// The widen + projection used to run on the async task while it held the
/// session lock; both are blocking work over a transcript-sized file, so the
/// blocking pool now runs the identical sequence under one `blocking_lock`,
/// preserving the lock order (widen → projection → branch) and error
/// propagation.
pub(crate) async fn project_session_off_thread(
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
) -> crate::Result<(
    crate::session_manager::SessionProjection,
    Vec<crate::compaction::PathEntryMeta>,
)> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(
        move || -> crate::Result<(
            crate::session_manager::SessionProjection,
            Vec<crate::compaction::PathEntryMeta>,
        )> {
            let mut session = session.blocking_lock();
            // A session opened PAGED (`SessionManager::open_paged`) holds a
            // tail window only. The AgentSession facade runs the resident
            // compaction pipeline, so it widens to the complete transcript
            // here — never a silently truncated context. A LIVE-TRIMMED
            // session (PIR-SDK-018) is the deliberate exception: its whole
            // transcript stays on disk and its prompt context is the tail
            // window (plus the newest compaction checkpoint, when present).
            if session.is_paged() && !session.is_live_trimmed() {
                session.widen_to_full()?;
            }
            let projection = session.build_session_projection()?;
            let branch = session.branch_path_meta(None);
            Ok((projection, branch))
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("session startup blocking task failed: {error}"))?
}

/// Build only the session projection's message list on the blocking pool
/// (widen included).
///
/// Continuations and the overflow retry rebuild need the whole projected
/// conversation; building it is transcript-sized blocking work, so it runs on
/// the blocking pool under `blocking_lock` (D6) instead of parking a runtime
/// worker on the async session lock. The widen is the same no-op/full parse as
/// [`project_session_off_thread`]'s first step.
pub(super) async fn project_session_messages_off_thread(
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
) -> crate::Result<Vec<Message>> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || -> crate::Result<Vec<Message>> {
        let mut session = session.blocking_lock();
        if session.is_paged() && !session.is_live_trimmed() {
            session.widen_to_full()?;
        }
        Ok(session.build_session_messages())
    })
    .await
    .map_err(|error| anyhow::anyhow!("session projection blocking task failed: {error}"))?
}

/// [`project_session_messages_off_thread`] over the print host's shared
/// `Option<SessionManager>` slot.
///
/// Print drives the loop without an `AgentSession`, but an `agent_before_settle`
/// continuation must observe the session transcript exactly like the
/// AgentSession settle loop does (custom_message drafts project as user
/// messages, context_edit replaces/removes the edited target, compaction
/// drafts cut the retained range). `None` means the `--no-session` run keeps
/// the settled context unchanged.
#[cfg(feature = "print")]
pub async fn project_optional_session_messages_off_thread(
    session: &Arc<tokio::sync::Mutex<Option<SessionManager>>>,
) -> crate::Result<Option<Vec<Message>>> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || -> crate::Result<Option<Vec<Message>>> {
        let mut session = session.blocking_lock();
        let Some(session) = session.as_mut() else {
            return Ok(None);
        };
        if session.is_paged() && !session.is_live_trimmed() {
            session.widen_to_full()?;
        }
        Ok(Some(session.build_session_messages()))
    })
    .await
    .map_err(|error| anyhow::anyhow!("session projection blocking task failed: {error}"))?
}

/// Widen a PAGED session to the full transcript on the blocking pool.
///
/// The run needs the whole transcript before it pushes the extension session
/// snapshot and builds its projection. The widen is a full file parse, so it
/// must not run on a runtime worker while holding the async session lock
/// (D6): the blocking task takes the lock with `blocking_lock` and widens
/// there, exactly like [`project_session_off_thread`]'s widen step.
///
/// PIR-SDK-018 R46: a LIVE-TRIMMED session is left on its tail window — that
/// is the point of the bound. The snapshot/prompt then observe the tail, and
/// whole-history readers (`Agent::transcript`, `transcript_json`,
/// `older_transcript_messages`) widen explicitly.
pub(super) async fn widen_session_off_thread(
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
) -> crate::Result<()> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || -> crate::Result<()> {
        let mut session = session.blocking_lock();
        if session.is_paged() && !session.is_live_trimmed() {
            session.widen_to_full()?;
        }
        Ok(())
    })
    .await
    .map_err(|error| anyhow::anyhow!("session widen blocking task failed: {error}"))?
}

/// Storage shape of one starting message the loop persists at its
/// `message_end` ([`AgentSession::preamble_persist_fn`]): a regular message
/// entry, or the custom-message entry a run started by a custom message (and
/// each pending `deliverAs: "nextTurn"` message) keeps in storage.
#[derive(Clone)]
pub(super) struct PreambleAppend {
    /// `Some` for a custom-message entry; `None` for a regular message entry.
    pub(super) custom: Option<CustomRunMessage>,
    /// Wire shape for `entry_appended` (a custom entry keeps its
    /// `role: "custom"` shape; a regular entry uses the finalized message).
    pub(super) wire: JsonValue,
}

/// The three payload parts of a run's leading system declaration (upstream
/// `_prepareRun`'s `SystemMessage`: `content: ""` plus whichever of these are
/// present).
pub(super) struct InitialSystemDeclaration {
    /// The section patch the transcript does not carry yet (`None` when every
    /// rendered section is already replayed).
    pub(super) sections: Option<std::collections::BTreeMap<String, Option<String>>>,
    /// Tool definitions this request adds (new or redefined).
    pub(super) tools_added: Option<Vec<pir_ai_types::Tool>>,
    /// Declared tools that stop being available.
    pub(super) tools_removed: Option<Vec<pir_ai_types::ToolReference>>,
}

/// [`InitialSystemDeclaration::sections`]'s plain map from a section diff.
pub(super) fn section_patch_map(
    changes: &crate::system_prompt::SectionChanges,
) -> std::collections::BTreeMap<String, Option<String>> {
    let mut patch = std::collections::BTreeMap::new();
    for (section, text) in &changes.changed {
        patch.insert(section.tag(), Some(text.clone()));
    }
    for section in &changes.removed {
        patch.insert(section.tag(), None);
    }
    patch
}

/// Whether two tool definitions declare the same interface to the model
/// (upstream `declarationsEqual`, transcript.ts:140-142): name, description,
/// parameters and the constrained-sampling hint. A redefinition must be
/// re-sent, so every field participates.
pub(super) fn declarations_equal(left: &pir_ai_types::Tool, right: &pir_ai_types::Tool) -> bool {
    left.name == right.name
        && left.description == right.description
        && left.parameters == right.parameters
        && left.constrained_sampling == right.constrained_sampling
}
