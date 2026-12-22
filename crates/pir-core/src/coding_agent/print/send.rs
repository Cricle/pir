use super::*;

impl PrintSendMessage {
    pub(crate) fn from_payload(payload: &JsonValue) -> Option<Self> {
        let message = payload.get("message")?;
        let custom_type = message.get("customType").and_then(JsonValue::as_str)?;
        Some(Self {
            custom_type: custom_type.to_owned(),
            content: message
                .get("content")
                .cloned()
                .unwrap_or(JsonValue::Array(Vec::new())),
            display: message
                .get("display")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            details: message.get("details").cloned().filter(|d| !d.is_null()),
        })
    }

    pub(crate) fn user_message(&self) -> Message {
        let mut content = crate::session_manager::projection::content_blocks(&self.content);
        if content.is_empty() {
            content.push(ContentBlock::Text(TextContent {
                text: custom_message_text(&self.content),
                text_signature: None,
            }));
        }
        Message::User(UserMessage {
            role: UserRole::User,
            content,
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp: pir_ai_types::util::now_ms(),
        })
    }
}
