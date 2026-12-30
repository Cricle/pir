use super::*;

pub(crate) async fn handle_approvals_command(state: &Arc<ModeState>, args: &str) -> CommandOutcome {
    let args = args.trim();

    // Machine-readable queue for non-TUI clients (the phone's Approvals page).
    // Checked before the empty-queue shortcut so an idle phone gets a stable
    // `{"approvals":[]}` instead of prose.
    if args == "--json" || args == "json" {
        let payload = serde_json::json!({
            "mode": state.mode().label(),
            "approvals": state.pending_approvals(),
        });
        return CommandOutcome {
            ok: true,
            error: Some(payload.to_string()),
        };
    }

    // Non-interactive decisions: the TUI panel owns a/d/r keys, but a phone
    // or a script has only slash commands. Decide + apply exactly like the
    // panel's callback.
    let mut parts = args.split_whitespace();
    let verb = parts.next().unwrap_or("");
    if verb == "approve" || verb == "deny" {
        let approved = verb == "approve";
        let Some(id) = parts.next() else {
            return CommandOutcome {
                ok: false,
                error: Some(
                    "Usage: /approvals approve <id> | /approvals deny <id> | /approvals --json"
                        .to_owned(),
                ),
            };
        };
        let messages = state.context().and_then(|context| context.messages_arc());
        let Some(record) = state.decide_approval(id, approved) else {
            return CommandOutcome {
                ok: false,
                error: Some(format!("No pending approval `{id}`.")),
            };
        };
        super::foreman::apply_decision(state, messages.as_deref(), &record, approved, None, false);
        return CommandOutcome {
            ok: true,
            error: Some(
                serde_json::json!({
                    "id": id,
                    "kind": record.kind.label(),
                    "state": if approved { "approved" } else { "denied" },
                })
                .to_string(),
            ),
        };
    }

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
