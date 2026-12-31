use super::*;

/// Owned form of [`sanitize_terminal_text`], `None` when the text is clean.
/// Used at ingestion points where the sanitized value must be retained (a
/// component field, an `Arc<str>` output, a cloned JSON value).
pub(crate) fn sanitize_owned(text: &str) -> Option<String> {
    match sanitize_terminal_text(text) {
        Cow::Borrowed(_) => None,
        Cow::Owned(sanitized) => Some(sanitized),
    }
}

/// Sanitize every string in a JSON value (tool args, result details). These
/// are rendered directly by the tool-call/result formatters, so a model- or
/// repo-controlled `ESC ] 0 ; … BEL` inside e.g. an edit's file content must
/// not reach the terminal. Only allocates the tree when something changed.
///
/// Depth-limited by [`MAX_JSON_RENDER_DEPTH`] so a deeply nested MCP result
/// cannot overflow the render thread's stack.
pub(crate) fn sanitize_json_value(value: &serde_json::Value) -> Option<serde_json::Value> {
    sanitize_json_value_at(value, 0)
}

/// Dismantle a JSON tree explicitly instead of letting `serde_json::Value`'s
/// recursive `Drop` walk it. A programmatically built value can be tens of
/// thousands of levels deep (wire deserialization caps at 128, but builtin
/// tools/tests/extensions can build arbitrary trees); dropping the original
/// on the render thread would otherwise overflow the stack AFTER rendering
/// has safely elided the deep part.
fn drop_json_value_iterative(root: serde_json::Value) {
    let mut stack = vec![root];
    while let Some(mut value) = stack.pop() {
        match &mut value {
            serde_json::Value::Array(items) => stack.extend(std::mem::take(items)),
            serde_json::Value::Object(map) => {
                stack.extend(std::mem::take(map).into_iter().map(|(_, value)| value));
            }
            _ => {}
        }
        // `value` no longer owns children, so this drop is shallow.
        drop(value);
    }
}

/// Release one owner of a possibly deep JSON value. If this `Arc` is the last
/// owner, dismantle the tree iteratively; otherwise another owner remains and
/// dropping this handle is already shallow.
pub(crate) fn drop_json_arc(value: Arc<serde_json::Value>) {
    if let Ok(value) = Arc::try_unwrap(value) {
        drop_json_value_iterative(value);
    }
}

fn sanitize_json_value_at(value: &serde_json::Value, depth: usize) -> Option<serde_json::Value> {
    if depth >= MAX_JSON_RENDER_DEPTH {
        return Some(serde_json::Value::String(JSON_DEPTH_ELISION.to_owned()));
    }
    match value {
        serde_json::Value::String(text) => {
            super::sanitize_owned(text).map(serde_json::Value::String)
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            let mut sanitized = Vec::with_capacity(items.len());
            for item in items {
                match sanitize_json_value_at(item, depth + 1) {
                    Some(item) => {
                        changed = true;
                        sanitized.push(item);
                    }
                    None => sanitized.push(item.clone()),
                }
            }
            changed.then_some(serde_json::Value::Array(sanitized))
        }
        serde_json::Value::Object(object) => {
            let mut changed = false;
            let mut sanitized = serde_json::Map::new();
            for (key, item) in object {
                let key = match super::sanitize_owned(key) {
                    Some(key) => {
                        changed = true;
                        key
                    }
                    None => key.clone(),
                };
                let item = match sanitize_json_value_at(item, depth + 1) {
                    Some(item) => {
                        changed = true;
                        item
                    }
                    None => item.clone(),
                };
                sanitized.insert(key, item);
            }
            changed.then_some(serde_json::Value::Object(sanitized))
        }
        _ => None,
    }
}

/// Settled-assistant variant of the sanitizer: the component owns an immutable
/// `Arc<AssistantMessage>`, so clone it once when any rendered text block,
/// thinking block or error message carries control bytes. Live messages and
/// `-c`/resume replays both come through `new_from`, so one pass covers both.
///
/// The scan runs before the clone: the common clean message (including large
/// `write`/`edit` tool-call arguments) is returned as `None` without copying
/// it. A message with control bytes pays one extra scan so the rewrite can
/// stay in place on the clone.
pub(crate) fn sanitize_assistant_message(message: &AssistantMessage) -> Option<AssistantMessage> {
    let needs_sanitizing = message.content.iter().any(|block| match block {
        ContentBlock::Text(text) => super::sanitize_owned(&text.text).is_some(),
        ContentBlock::Thinking(thinking) => super::sanitize_owned(&thinking.thinking).is_some(),
        _ => false,
    }) || message
        .error_message
        .as_deref()
        .is_some_and(|error| super::sanitize_owned(error).is_some());
    if !needs_sanitizing {
        return None;
    }
    let mut changed = false;
    let mut sanitized = message.clone();
    for block in &mut sanitized.content {
        match block {
            ContentBlock::Text(text) => {
                if let Some(clean) = super::sanitize_owned(&text.text) {
                    text.text = clean;
                    changed = true;
                }
            }
            ContentBlock::Thinking(thinking) => {
                if let Some(clean) = super::sanitize_owned(&thinking.thinking) {
                    thinking.thinking = clean;
                    changed = true;
                }
            }
            _ => {}
        }
    }
    if let Some(error) = sanitized.error_message.as_mut() {
        if let Some(clean) = super::sanitize_owned(error) {
            *error = clean;
            changed = true;
        }
    }
    changed.then_some(sanitized)
}

#[cfg(test)]
mod tests {
    use pir_core::ai::types::{AssistantMessage, ContentBlock, TextContent, ThinkingContent};

    use super::sanitize_assistant_message;

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })
    }

    fn thinking(thinking: &str) -> ContentBlock {
        ContentBlock::Thinking(ThinkingContent {
            thinking: thinking.to_owned(),
            thinking_signature: None,
            redacted: false,
        })
    }

    #[test]
    fn clean_message_returns_none_without_cloning() {
        let message = AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent {
                    text: "All good.\nSecond line\twith tab".to_owned(),
                    text_signature: Some("sig".to_owned()),
                }),
                thinking("Weighing the options"),
            ],
            error_message: Some("nothing went wrong".to_owned()),
            ..Default::default()
        };
        assert!(sanitize_assistant_message(&message).is_none());
    }

    #[test]
    fn text_with_escape_sequences_is_sanitized() {
        let message = AssistantMessage {
            // OSC 0 (title) and a CSI erase-display: both must go, and the
            // printable text around them must stay.
            content: vec![text("before\x1b]0;pwned\x07mid\x1b[2Jafter")],
            ..Default::default()
        };
        let sanitized = sanitize_assistant_message(&message).expect("dirty text must be rewritten");
        match &sanitized.content[0] {
            ContentBlock::Text(content) => assert_eq!(content.text, "beforemidafter"),
            other => panic!("expected a text block, got {other:?}"),
        }
    }

    #[test]
    fn thinking_with_control_bytes_is_sanitized() {
        let message = AssistantMessage {
            content: vec![ContentBlock::Thinking(ThinkingContent {
                // BS between the halves of "reasoning", then a CSI erase-line.
                thinking: "reason\x08ing\x1b[2K done".to_owned(),
                thinking_signature: Some("sig".to_owned()),
                redacted: false,
            })],
            ..Default::default()
        };
        let sanitized =
            sanitize_assistant_message(&message).expect("dirty thinking must be rewritten");
        match &sanitized.content[0] {
            ContentBlock::Thinking(content) => {
                assert_eq!(content.thinking, "reasoning done");
                // Fields the sanitizer does not touch survive the clone.
                assert_eq!(content.thinking_signature.as_deref(), Some("sig"));
                assert!(!content.redacted);
            }
            other => panic!("expected a thinking block, got {other:?}"),
        }
    }

    #[test]
    fn error_message_with_control_bytes_is_sanitized() {
        let message = AssistantMessage {
            // OSC 52 (clipboard write): a provider error captured verbatim
            // must not be able to set the user's clipboard.
            error_message: Some("boom\x1b]52;c;Y2xpcGJvYXJk\x07!".to_owned()),
            ..Default::default()
        };
        let sanitized =
            sanitize_assistant_message(&message).expect("dirty error must be rewritten");
        assert!(sanitized.content.is_empty());
        assert_eq!(sanitized.error_message.as_deref(), Some("boom!"));
    }

    #[test]
    fn only_the_dirty_text_block_changes() {
        let message = AssistantMessage {
            content: vec![
                text("first block, untouched"),
                text("second block, untouched"),
                text("dirty\x1b[2Jblock"),
                text("fourth block, untouched"),
            ],
            ..Default::default()
        };
        let sanitized =
            sanitize_assistant_message(&message).expect("one dirty block must trigger the rewrite");
        let texts: Vec<&str> = sanitized
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(content) => content.text.as_str(),
                other => panic!("expected only text blocks, got {other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                "first block, untouched",
                "second block, untouched",
                "dirtyblock",
                "fourth block, untouched",
            ]
        );
    }

    #[test]
    fn message_without_content_or_error_returns_none() {
        assert!(sanitize_assistant_message(&AssistantMessage::default()).is_none());
    }
}
