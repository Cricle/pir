//! Test doubles for embedding the SDK offline: a scripted [`Provider`], a
//! gated abortable [`Provider`], scripted assistant replies, and a minimal
//! [`Model`].
//!
//! Gated behind the `sdk-testkit` cargo feature. Nothing here talks to the
//! network, reads `~/.pi`, or needs an API key: a test builds
//! `(registry, model)` from a list of scripted replies and hands it to
//! [`AgentBuilder::with_registry`](crate::sdk::AgentBuilder::with_registry) (or
//! [`AgentBuilder::provider`](crate::sdk::AgentBuilder::provider)).
//!
//! Before this module existed the same ~500 lines lived only in
//! `examples/common/mod.rs`, and every embedder writing a test copied them by
//! hand.
//!
//! ```no_run
//! # async fn example() -> Result<(), pir_core::sdk::SdkError> {
//! use pir_core::sdk::testing::{text_message, ScriptedProvider};
//! use pir_core::sdk::AgentBuilder;
//!
//! let (registry, model) = ScriptedProvider::registry(vec![text_message("hi!")]);
//! let agent = AgentBuilder::new()
//!     .with_registry(registry, model)
//!     .hermetic()
//!     .build()
//!     .await?;
//! assert_eq!(agent.ask("hello").await?, "hi!");
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::ai::auth::ApiKeyAuth;
use crate::ai::event_stream::AssistantMessageEventStream;
use crate::ai::provider::{Provider, ProviderRegistry};
use crate::ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, ErrorReason, Message,
    StopReason, StreamOptions, TerminalReason, TextContent, ToolCall, Usage,
};

/// A minimal chat model for a keyless mock provider.
///
/// Every field is explicit because [`Model`](crate::ai::types::Model) has no
/// `Default`; the two limits are non-zero so
/// [`AgentBuilder::with_registry`](crate::sdk::AgentBuilder::with_registry)
/// accepts it.
pub fn model() -> crate::ai::types::Model {
    crate::ai::providers::construction::model(crate::ai::providers::construction::ModelSpec {
        provider: "mock",
        id: "mock-model",
        name: "Mock model",
        api: "mock-api",
        base_url: "http://127.0.0.1:1",
        context_window: 32_768,
        max_tokens: 4_096,
        input: vec!["text"],
    })
}

/// A terminal text reply with plausible token counts.
pub fn text_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        api: "mock-api".into(),
        provider: "mock".into(),
        model: "mock-model".into(),
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        stop_reason: StopReason::Stop,
        usage: Usage {
            input: 12,
            output: 8,
            total_tokens: 20,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

/// A reply that asks the agent to execute one or more tools in a single batch.
pub fn tool_calls_message(calls: &[(&str, Value)]) -> AssistantMessage {
    let content = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            let arguments: BTreeMap<String, Value> = arguments
                .as_object()
                .map(|object| {
                    object
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            ContentBlock::ToolCall(ToolCall {
                id: format!("call-{index}"),
                name: (*name).to_owned(),
                arguments,
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            })
        })
        .collect();

    AssistantMessage {
        api: "mock-api".into(),
        provider: "mock".into(),
        model: "mock-model".into(),
        content,
        stop_reason: StopReason::ToolUse,
        usage: Usage {
            input: 16,
            output: 4,
            total_tokens: 20,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

/// The text of every user message in `context`, in order.
///
/// Steering and follow-up messages arrive as user messages, so this is the
/// simplest way for a test to assert what a recorded request carried.
/// Image-only user messages are skipped.
pub fn user_texts(context: &Context) -> Vec<String> {
    context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => {
                let text = user
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect()
}

/// A [`Provider`] that returns pre-scripted replies in order.
///
/// Deliberately small: one `Mutex<VecDeque<_>>`, no network, no auth. It shows
/// the whole provider contract the SDK needs (`get_models`, `api_key_auth`,
/// `stream`), and [`ScriptedProvider::registry_recording`] records every
/// request so a test can assert on what the model was sent.
///
/// Running out of replies yields an error terminal message (a test that
/// under-scripts its replies sees the failure in the outcome, not a hang).
pub struct ScriptedProvider {
    replies: Mutex<VecDeque<AssistantMessage>>,
    requests: Arc<Mutex<Vec<Context>>>,
}

impl ScriptedProvider {
    pub fn new(replies: Vec<AssistantMessage>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Build the `(registry, model)` pair
    /// [`AgentBuilder::with_registry`](crate::sdk::AgentBuilder::with_registry)
    /// expects.
    pub fn registry(
        replies: Vec<AssistantMessage>,
    ) -> (Arc<ProviderRegistry>, crate::ai::types::Model) {
        let (registry, model, _requests) = Self::registry_recording(replies);
        (registry, model)
    }

    /// [`ScriptedProvider::registry`] plus the request log: one [`Context`] per
    /// model request, in order. The log is shared with the provider, so read it
    /// after a run (for example with [`user_texts`]).
    pub fn registry_recording(
        replies: Vec<AssistantMessage>,
    ) -> (
        Arc<ProviderRegistry>,
        crate::ai::types::Model,
        Arc<Mutex<Vec<Context>>>,
    ) {
        let provider = Self::new(replies);
        let requests = Arc::clone(&provider.requests);
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(provider));
        (Arc::new(registry), model(), requests)
    }
}

impl Provider for ScriptedProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn name(&self) -> &str {
        "scripted mock provider"
    }

    fn get_models(&self) -> Vec<crate::ai::types::Model> {
        vec![model()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        // Keyless: `with_registry` dispatches straight to `stream`, so no
        // credential resolution and no environment read happens.
        Vec::new()
    }

    fn stream(
        &self,
        _model: &crate::ai::types::Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context);
        let stream = AssistantMessageEventStream::new();
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();

        let Some(reply) = reply else {
            let mut error = text_message("scripted provider ran out of replies");
            error.stop_reason = StopReason::Error;
            error.error_message = Some("scripted provider ran out of replies".to_owned());
            stream.push(AssistantMessageEventStream::error_event(
                ErrorReason::Error,
                error,
            ));
            return stream;
        };

        let reason = match reply.stop_reason {
            StopReason::ToolUse => TerminalReason::ToolUse,
            StopReason::Length => TerminalReason::Length,
            _ => TerminalReason::Stop,
        };

        // Stream text in small chunks so `prompt_stream` shows
        // `MessageUpdate { delta, .. }` events. Tool-call replies carry no
        // text: the loop reads their blocks from the terminal `Done` message.
        let text = text_of(&reply);
        if !text.is_empty() {
            let chars: Vec<char> = text.chars().collect();
            let mut accumulated = String::new();
            for chunk in chars.chunks(24) {
                accumulated.extend(chunk);
                let delta: String = chunk.iter().collect();
                stream.push(AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta,
                    partial: Arc::new(text_message(&accumulated)),
                });
            }
        }

        stream.push(AssistantMessageEventStream::done_event(reason, reply));
        stream
    }
}

/// A [`Provider`] whose one request never answers until the run is aborted.
///
/// `stream` signals the returned [`Notify`](tokio::sync::Notify) and then
/// waits on the request's abort signal. `Agent::abort` cancels that signal and
/// the provider emits an aborted terminal event. The handshake makes abort
/// tests deterministic: await `started.notified()` before calling `abort`, so
/// there is no sleep and no timing race.
pub struct AbortableProvider {
    started: Arc<tokio::sync::Notify>,
}

impl AbortableProvider {
    pub fn new() -> Self {
        Self {
            started: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Build the `(registry, model, started)` triple. Await
    /// `started.notified()` once the run is in flight, then call
    /// [`Agent::abort`](crate::sdk::Agent::abort).
    pub fn registry() -> (
        Arc<ProviderRegistry>,
        crate::ai::types::Model,
        Arc<tokio::sync::Notify>,
    ) {
        let provider = Self::new();
        let started = Arc::clone(&provider.started);
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(provider));
        (Arc::new(registry), model(), started)
    }
}

impl Default for AbortableProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Provider for AbortableProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn name(&self) -> &str {
        "abortable mock provider"
    }

    fn get_models(&self) -> Vec<crate::ai::types::Model> {
        vec![model()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &crate::ai::types::Model,
        _context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let stream = AssistantMessageEventStream::new();
        // A producer handle does not keep the stream open for a consumer.
        let producer = stream.producer();
        let started = Arc::clone(&self.started);
        tokio::spawn(async move {
            started.notify_one();
            let Some(signal) = options.signal else {
                producer.end(None);
                return;
            };
            signal.cancelled().await;
            let mut message = text_message("the run was aborted before a reply was produced");
            message.stop_reason = StopReason::Aborted;
            message.error_message = Some("aborted by the caller".to_owned());
            producer.push(AssistantMessageEventStream::error_event(
                ErrorReason::Aborted,
                message,
            ));
        });
        stream
    }
}

/// Concatenated text blocks of a message (empty for tool-only messages).
fn text_of(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// A one-tool schema helper for tests: `{"text": string}`.
pub fn echo_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "description": "Text to echo" }
        },
        "required": ["text"]
    })
}
