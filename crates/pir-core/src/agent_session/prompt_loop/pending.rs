use super::*;

/// What starts a run (upstream `BeforeAgentStartTrigger`): a submitted prompt
/// (or `pi.sendUserMessage()`), or an idle custom message sent with
/// `pi.sendMessage(..., { triggerTurn: true })`.
#[derive(Debug, Clone)]
pub(super) enum RunTrigger {
    /// A user prompt, already through the extension `input` event and command
    /// expansion (upstream `prompt()`). `images` carries the phone/RPC image
    /// attachments into the same transform/user-message path (empty for a
    /// text-only prompt).
    User {
        text: String,
        images: Vec<ContentBlock>,
    },
    /// The custom message that starts the run; it becomes the run's starting
    /// message and `before_agent_start` carries it instead of a `prompt`.
    Custom(CustomRunMessage),
}

/// Reserved `CustomRunMessage` type used to carry an idle
/// `pi.sendUserMessage(...)` through the existing host pump for
/// `take_pending_custom_run` (the TUI starts a run for every entry; SDK/RPC
/// hosts that drain the queue get the same behavior). Upstream starts the run
/// immediately inside `prompt()`; pir's notification drain cannot block the
/// host, so the run starts when the host next pumps pending runs — the same
/// contract `pi.sendMessage(..., {triggerTurn: true})` already has.
///
/// The message's `details` carry `{text, images}`; `run_custom_turn` converts
/// it back into a user run, so image blocks survive instead of being flattened
/// into text.
pub(crate) const PENDING_USER_RUN_TYPE: &str = "__pir_user_message";

/// Build the reserved pending-run record for an idle user message.
pub(crate) fn pending_user_run_message(
    text: String,
    images: Vec<ContentBlock>,
) -> CustomRunMessage {
    let details = serde_json::json!({
        "text": text,
        "images": images,
    });
    CustomRunMessage {
        custom_type: PENDING_USER_RUN_TYPE.to_owned(),
        content: JsonValue::Array(Vec::new()),
        display: false,
        details: Some(details),
    }
}

/// Decode a [`PENDING_USER_RUN_TYPE`] record; `None` for an ordinary custom
/// message or a malformed payload.
pub(super) fn pending_user_run_parts(
    message: &CustomRunMessage,
) -> Option<(String, Vec<ContentBlock>)> {
    if message.custom_type != PENDING_USER_RUN_TYPE {
        return None;
    }
    let details = message.details.as_ref()?;
    let text = details
        .get("text")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let images = details
        .get("images")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                // Text blocks cannot occur here (the text rides separately);
                // keep the filter so a hand-written details payload cannot
                // inject a second, empty text block.
                .filter(|item| item.get("type").and_then(JsonValue::as_str) == Some("image"))
                .filter_map(|item| <ContentBlock as serde::Deserialize>::deserialize(item).ok())
                .collect()
        })
        .unwrap_or_default();
    Some((text, images))
}
