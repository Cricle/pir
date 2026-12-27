use super::*;

impl AgentSession {
    /// Record the VIRTUAL selection on the session branch when the branch does
    /// not already imply it (upstream `_recordSelection`,
    /// `agent-session.ts:625-638`).
    ///
    /// A routed run's responses name the PHYSICAL model (P10), so the virtual
    /// selection exists only here; without this entry a resume restores the
    /// physical model and the next request goes to it directly instead of
    /// through the router.
    ///
    /// The comparison is pir's restore rule rather than upstream's
    /// `getBranchSelection`: [`crate::session_manager::projection::
    /// get_session_context_settings`] resolves a branch tail-last-wins, so a
    /// physical response appended after the entry would hide the virtual
    /// selection from a resume. The entry is therefore re-appended after every
    /// routed turn (one small entry, not the transcript) — the steady state
    /// upstream reaches by preferring a virtual `model_change` over later
    /// responses, which pir's shared projection does not do.
    pub(in crate::agent_session) async fn record_virtual_selection(
        &self,
        provider: &str,
        model_id: &str,
        expected_session_id: Option<&str>,
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let mut session = session.lock().await;
        if let Some(expected_session_id) = expected_session_id {
            if session.id() != expected_session_id {
                tracing::debug!(
                    expected_session_id,
                    "dropped the virtual selection after the session storage was swapped"
                );
                return;
            }
        }
        let path = session.projected_branch_path(session.leaf_id());
        let recorded = path.iter().rev().find_map(|entry| match entry {
            FileEntry::ModelChange(change) => {
                Some((change.provider.clone(), change.model_id.clone()))
            }
            FileEntry::Message(message) => match &message.message {
                crate::session_manager::StoredMessage::Assistant(assistant) => {
                    Some((assistant.provider.clone(), assistant.model.clone()))
                }
                _ => None,
            },
            _ => None,
        });
        if recorded.as_ref().map(|(p, m)| (p.as_str(), m.as_str())) == Some((provider, model_id)) {
            return;
        }
        if let Err(error) = session.append_model_change(provider, model_id) {
            crate::ext_diag!("[session] failed to record the virtual model selection: {error}");
        }
    }
}
