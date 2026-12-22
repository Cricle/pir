use super::*;

pub(crate) async fn handle_approvals_command(
    state: &Arc<ModeState>,
    _args: &str,
) -> CommandOutcome {
    let pending = state.pending_approvals();
    if pending.is_empty() {
        return CommandOutcome {
            ok: true,
            error: Some("No pending approvals.".to_owned()),
        };
    }
    let Some(context) = state.context() else {
        return CommandOutcome {
            ok: true,
            error: Some(format!(
                "Pending approvals: {}",
                pending
                    .iter()
                    .map(|approval| approval.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    };
    let Some(ui) = context.ui_arc() else {
        return CommandOutcome {
            ok: true,
            error: Some(format!(
                "Pending approvals: {}. No UI is attached; use `pir foreman approve`.",
                pending
                    .iter()
                    .map(|approval| approval.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    };
    let messages = context.messages_arc();
    let message = run_approval_ui(state, ui, messages).await;

    CommandOutcome {
        ok: true,
        error: Some(message),
    }
}
