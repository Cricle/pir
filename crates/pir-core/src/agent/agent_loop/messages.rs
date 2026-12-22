use super::*;

impl PromptMessage {
    /// A plain user text message (the historical `Vec<String>` provider
    /// shape).
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            message: Message::User(pir_ai_types::UserMessage {
                role: pir_ai_types::UserRole::User,
                content: vec![pir_ai_types::ContentBlock::Text(
                    pir_ai_types::TextContent {
                        text: text.into(),
                        text_signature: None,
                    },
                )],
                tools_added: None,
                tools_removed: None,
                sections: None,
                timestamp: pir_ai_types::util::now_ms(),
            }),
            wire: None,
            persist: None,
        }
    }

    /// A caller-built model-facing message (text and/or image content).
    pub fn message(message: Message) -> Self {
        Self {
            message,
            wire: None,
            persist: None,
        }
    }

    /// A custom (`role: "custom"`) message: the user-shaped projection the
    /// model receives, the custom wire shape for the message lifecycle, and
    /// the storage sink that appends the custom entry.
    pub fn custom(message: Message, wire: JsonValue, persist: PreamblePersistFn) -> Self {
        Self {
            message,
            wire: Some(wire),
            persist: Some(persist),
        }
    }

    /// The message's model-visible text (text blocks joined with newlines;
    /// empty for an image-only message). Used by the session's queue mirror
    /// and `queue_update` wire, which stay text.
    pub fn text_content(&self) -> String {
        let content = match &self.message {
            Message::User(user) | Message::System(user) | Message::Developer(user) => &user.content,
            _ => return String::new(),
        };
        content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
