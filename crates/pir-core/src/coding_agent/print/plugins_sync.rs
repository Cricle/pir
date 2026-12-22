use super::*;

/// The session/model snapshot the print host pushes to its plugin host — the
/// print twin of `agent_session::session_ctx`'s `push_session_context`.
///
/// Besides the serialized `Model` object (which
/// `ToolRepairPlugin::on_session_context` resolves to its
/// `before_provider_request` gate), this carries the session transcript as
/// the snapshot's `entries` aggregate (the serialized `Vec<Message>` the
/// projection exposes). `AgentPlugin::on_session_context` implementations
/// replay persisted session state from it — the `todo` builtin rebuilds its
/// task slot from the last `todo` toolResult — so print must push it before
/// every prompt and after every run, exactly like the interactive host.
/// Without `entries` the documented "model-only host" branch keeps live
/// state empty, which made `pir print --continue` forget todos.
///
/// `project_trusted` mirrors the run's resolved project-trust decision in the
/// extension runtime snapshot. It is recomputed from the print cwd rather than
/// granting an unconditional trust override to child agents.
pub(crate) async fn print_session_snapshot(
    model: &pir_ai_types::Model,
    session: &SharedSession,
    ephemeral_history: Option<&[pir_ai_types::Message]>,
) -> SessionContextSnapshot {
    let (entries, session_id, session_path, session_dir, cwd, session_persisted) = {
        let guard = session.lock().await;
        match guard.as_ref() {
            Some(session) => {
                // Same aggregate the interactive host serializes: the
                // projection's model-visible messages (the `entries` field
                // plugin replay filters). A paged print session contributes
                // its resident tail window, the same documented projection
                // boundary `build_session_projection` has.
                let entries = match session.build_session_projection() {
                    Ok(projection) => serde_json::to_value(&projection.messages)
                        .unwrap_or(serde_json::Value::Null),
                    Err(_) => serde_json::Value::Null,
                };
                let session_file = session.session_file();
                (
                    entries,
                    Some(session.id().to_owned()),
                    session_file.map(|path| path.to_string_lossy().into_owned()),
                    // Upstream `ReadonlySessionManager.getSessionDir()`.
                    Some(session.session_dir().to_string_lossy().into_owned()),
                    Some(session.cwd().to_owned()),
                    // Upstream `SessionManager.isPersisted()`
                    // (session-manager.ts:1136-1138): the record-time
                    // `commandAction` guard refuses an entry fork on a
                    // non-file-backed session the way upstream's
                    // `runtimeHost.fork` does inside the call
                    // (agent-session-runtime.ts:274-276, PIR-BIN-107).
                    Some(session_file.is_some()),
                )
            }
            // Storage-less (`--no-session`): no manager at all — reported as
            // not persisted, so a recorded `ctx.fork(entryId)` is rejected at
            // record time instead of false-succeeding and warning on stderr.
            //
            // Once a positional prompt has run, however, the host DOES hold
            // the conversation in memory (`ephemeral_history`; PIR-BIN-116).
            // Publishing `null` after every turn claimed "no history", which
            // is wrong twice: plugins that replay the transcript (`todo`) lost
            // state between prompts, and the `mode` gate's
            // `shell_call_baseline` — "everything already in the transcript
            // cannot be evidence for the NEXT task" — saw an empty set and let
            // the previous prompt's successful `--check` satisfy a fresh
            // contract (PIR-BIN-124). The upstream in-memory `SessionManager`
            // exposes those messages through `getEntries()` too, so this is the
            // same contract, not a pir extension.
            None => {
                let entries = match ephemeral_history.filter(|messages| !messages.is_empty()) {
                    Some(messages) => {
                        serde_json::to_value(messages).unwrap_or(serde_json::Value::Null)
                    }
                    None => serde_json::Value::Null,
                };
                (entries, None, None, None, None, Some(false))
            }
        }
    };
    SessionContextSnapshot {
        model: serde_json::to_value(model).unwrap_or(serde_json::Value::Null),
        entries: std::sync::Arc::new(entries),
        session_id,
        session_path,
        session_dir,
        cwd: cwd.clone(),
        session_persisted,
        project_trusted: cwd.as_deref().is_some_and(|cwd| {
            crate::extensions::project_trust::resolve_project_trust(
                std::path::Path::new(cwd),
                &crate::coding_agent::context::agent_dir(),
            )
        }),
        ..SessionContextSnapshot::default()
    }
}
