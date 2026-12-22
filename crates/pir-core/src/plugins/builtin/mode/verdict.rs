use super::*;

/// The concatenated text of the last assistant message in a child transcript.
pub(crate) fn final_assistant_text(messages: Option<&Value>) -> Option<String> {
    let messages = messages?.as_array()?;
    let message = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))?;
    Some(text_content(message.get("content")))
}
