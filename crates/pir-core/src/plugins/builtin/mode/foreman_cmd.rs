use super::*;

/// Open the full-screen foreman panel.
///
/// The panel rides `UiService::custom`, the same admission path `/todos` and
/// `/subagents` use: one visible overlay, a bounded queue, Esc closes, and a
/// session switch dismisses it. A host without a UI reports that the mode
/// works but the panel needs an interactive session.
pub(crate) async fn open_foreman_panel(state: &Arc<ModeState>) -> CommandOutcome {
    let Some(context) = state.context() else {
        return command_error("Session changed; run /foreman again.");
    };
    let Some(ui) = context.ui_arc() else {
        return command_error(
            "The foreman panel needs interactive mode; use `/foreman status` for the same state as text.",
        );
    };
    let source_state = Arc::clone(state);
    // The panel's a/d/r keys report a decision; this host applies it. The
    // decision belongs here because the queue, the journal, the worker
    // allowance and the follow-up message are all this plugin's state — the
    // panel is a view over it.
    //
    // `r` (request changes) collects the feedback through the editor first: a
    // bare denial tells the model nothing about what to change, and the plan
    // loop's whole point is that the user can steer the next revision.
    let decide_state = Arc::clone(state);
    let decision_ui = Arc::clone(&ui);
    let decide: overlay::DecisionSink = Arc::new(move |decision: overlay::PanelDecision<'_>| {
        let state = Arc::clone(&decide_state);
        let ui = Arc::clone(&decision_ui);
        let id = decision.id.to_owned();
        let approved = decision.approved;
        let request_changes = decision.request_changes;
        // The overlay's input callback is synchronous; the editor and the
        // follow-up are async. Spawn so the panel's own key handling never
        // blocks the render loop on a dialog.
        tokio::spawn(async move {
            let feedback = if request_changes {
                let label = state
                    .pending_approvals()
                    .iter()
                    .find(|record| record.id == id)
                    .map(|record| record.kind.label())
                    .unwrap_or("plan");
                match ui
                    .editor(
                        &format!("Deny {label} {id} with feedback"),
                        Some(""),
                        DialogOptions::default(),
                    )
                    .await
                {
                    Ok(text) => text
                        .map(|text| text.trim().to_owned())
                        .filter(|text| !text.is_empty()),
                    // A cancelled editor is a cancelled request: do not deny
                    // behind the user's back.
                    Err(_) => return,
                }
            } else {
                None
            };
            if request_changes && feedback.is_none() {
                return;
            }
            let messages = state.context().and_then(|context| context.messages_arc());
            if let Some(record) = state.decide_approval(&id, approved) {
                apply_decision(
                    &state,
                    messages.as_deref(),
                    &record,
                    approved,
                    feedback.as_deref(),
                    false,
                );
            }
        });
    });
    let factory = Arc::new(overlay::ForemanPanelFactory {
        source: Arc::new(move || source_state.foreman_snapshot()),
        decide: Some(decide),
    });
    match ui.custom(factory, overlay::panel_options()).await {
        Ok(_) => CommandOutcome {
            ok: true,
            error: None,
        },
        Err(error) => command_error(&format!("Foreman panel: {error}")),
    }
}
