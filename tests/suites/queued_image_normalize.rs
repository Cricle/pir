//! Queued steer/follow-up image normalization at DELIVERY time (upstream
//! `_normalizeQueuedMessageImages`, agent-session.ts:2481-2494, run from the
//! `message_start` hook at :1229, issue `#11738`).
//!
//! A queued message carrying images used to reach the provider verbatim, so a
//! multi-megabyte pasted screenshot travelled raw even though an idle prompt
//! with the same image was resized. The queues now normalize at delivery, with
//! the model CURRENT AT DELIVERY, and append the processing hints to the
//! message text exactly like the idle path.

use std::sync::{Arc, Mutex};

use pir::agent_session::{AgentSession, AgentSessionConfig, Disposition};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::*;
use pir::session_manager::SessionManager;

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-queued-image-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A model that accepts images, with an explicit `resize` profile (32px) far
/// below a pasted screenshot so the delivery normalization MUST shrink it.
fn strict_model(id: &str) -> Model {
    Model {
        id: id.into(),
        name: "Queued image model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into(), "image".into()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        context_window: 100_000,
        max_tokens: 512,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: Some(serde_json::json!({
            "images": { "resize": { "maxWidth": 32, "maxHeight": 32 } }
        })),
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

/// Deterministic noise: PNG barely compresses it, so a resize is observable.
fn noise_png(width: u32, height: u32) -> Vec<u8> {
    let mut state = 0x243f_6a88_85a3_08d3_u64;
    let mut raw = Vec::with_capacity((width * height * 3) as usize);
    for _ in 0..width * height {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        raw.push((state >> 33) as u8);
        raw.push((state >> 41) as u8);
        raw.push((state >> 49) as u8);
    }
    let source = ::image::RgbImage::from_raw(width, height, raw).expect("raw image");
    let mut png = Vec::new();
    ::image::DynamicImage::ImageRgb8(source)
        .write_to(
            &mut std::io::Cursor::new(&mut png),
            ::image::ImageFormat::Png,
        )
        .expect("png encode");
    png
}

fn image_message(text_value: &str, data: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![
            ContentBlock::Text(TextContent {
                text: text_value.to_owned(),
                text_signature: None,
            }),
            ContentBlock::Image(ImageContent {
                data: data.to_owned(),
                mime_type: "image/png".to_owned(),
            }),
        ],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: 1,
    })
}

/// One-turn provider: streams a plain assistant stop so the run delivers the
/// queued message and finishes.
struct OneTurnProvider {
    model: Model,
    requests: Arc<Mutex<Vec<Context>>>,
}

impl Provider for OneTurnProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Queued image fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new(
            "fake key",
            vec!["FAKE_QUEUED_IMAGE_KEY".into()],
        )]
    }
    fn stream(
        &self,
        model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context);
        let mut message = AssistantMessage {
            api: "fake-api".into(),
            provider: "fake".into(),
            model: model.id.clone(),
            content: Vec::new(),
            stop_reason: StopReason::Stop,
            timestamp: 1,
            ..Default::default()
        };
        message.content = vec![ContentBlock::Text(TextContent {
            text: "seen".to_owned(),
            text_signature: None,
        })];
        message.stop_reason = StopReason::Stop;
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

fn registry_for(model: Model) -> (Arc<ProviderRegistry>, Arc<Mutex<Vec<Context>>>) {
    let requests: Arc<Mutex<Vec<Context>>> = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(OneTurnProvider {
        model,
        requests: Arc::clone(&requests),
    }));
    (Arc::new(registry), requests)
}

fn session_config(
    temp: &TempDir,
    session: SessionManager,
    model: Model,
) -> (AgentSessionConfig, Arc<Mutex<Vec<Context>>>) {
    let (registry, requests) = registry_for(model.clone());
    (
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model,
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: pir::agent::tool_execution::ToolRegistry::new(),
            session: Some(session),
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: Some(temp.0.clone()),
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        requests,
    )
}

fn image_block(message: &Message) -> Option<&ImageContent> {
    match message {
        Message::User(user) => user.content.iter().find_map(|block| match block {
            ContentBlock::Image(image) => Some(image),
            _ => None,
        }),
        _ => None,
    }
}

fn text_of(message: &Message) -> String {
    match message {
        Message::User(user) => user
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn decoded_size(data: &str) -> (u32, u32) {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("base64");
    let image = ::image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .expect("reader")
        .decode()
        .expect("decode");
    (image.width(), image.height())
}

#[tokio::test]
async fn a_queued_steering_image_is_normalized_at_delivery() {
    use base64::Engine as _;
    let png = noise_png(256, 256);
    let queued = base64::engine::general_purpose::STANDARD.encode(&png);

    let temp = TempDir::new("steer");
    let session = SessionManager::create(".", &temp.0).expect("session");
    let model = strict_model("strict-model");
    let (config, _requests) = session_config(&temp, session, model);
    let agent = Arc::new(AgentSession::new(config));

    assert_eq!(
        agent.steer_message(image_message("look here", &queued)),
        Disposition::Handled,
        "an idle queue accepts the message immediately"
    );

    agent
        .prompt("start", Arc::new(|_| {}))
        .await
        .expect("prompt");

    let transcript = agent.transcript().await;
    let delivered = transcript
        .iter()
        .find(|message| text_of(message).starts_with("look here"))
        .expect("the steering message is in the transcript");
    let image = image_block(delivered).expect("the image survived delivery");
    let (width, height) = decoded_size(&image.data);
    assert!(
        width <= 32 && height <= 32,
        "the delivery must resize to the model limits, got {width}x{height}"
    );
    let text = text_of(delivered);
    assert!(
        text.contains("[Image: original 256x256, displayed at 32x32."),
        "the resize hint is appended to the first text block: {text}"
    );
}

#[tokio::test]
async fn the_delivery_resize_uses_the_model_current_at_delivery() {
    // Queued while the session is on a model with NO image limits, then the
    // model switches before delivery: the resize must follow the DELIVERY
    // model (upstream `_limitsModel()` read at `message_start`), not the
    // enqueue-time one.
    use base64::Engine as _;
    let png = noise_png(256, 256);
    let queued = base64::engine::general_purpose::STANDARD.encode(&png);

    let temp = TempDir::new("switch");
    let session = SessionManager::create(".", &temp.0).expect("session");
    let mut generous = strict_model("generous-model");
    generous.input_limits = None;
    let (config, _requests) = session_config(&temp, session, generous.clone());
    let agent = Arc::new(AgentSession::new(config));

    agent.steer_message(image_message("look here", &queued));

    // The registry serves whatever model the session names; switching the
    // session's model before the run is what the delivery path reads.
    agent
        .set_model(strict_model("strict-model"))
        .await
        .expect("switch to the strict model");

    agent
        .prompt("start", Arc::new(|_| {}))
        .await
        .expect("prompt");

    let transcript = agent.transcript().await;
    let delivered = transcript
        .iter()
        .find(|message| text_of(message).starts_with("look here"))
        .expect("delivered");
    let image = image_block(delivered).expect("image");
    let (width, height) = decoded_size(&image.data);
    assert!(
        width <= 32 && height <= 32,
        "the delivery model's limits apply, got {width}x{height}"
    );
}

#[tokio::test]
async fn a_queued_follow_up_image_is_normalized_at_delivery() {
    // The follow-up queue drains through its own closure
    // (`follow_up_fn`), so its delivery normalization is pinned separately.
    use base64::Engine as _;
    let png = noise_png(256, 256);
    let queued = base64::engine::general_purpose::STANDARD.encode(&png);

    let temp = TempDir::new("follow-up");
    let session = SessionManager::create(".", &temp.0).expect("session");
    let model = strict_model("strict-model");
    let (config, _requests) = session_config(&temp, session, model);
    let agent = Arc::new(AgentSession::new(config));

    assert_eq!(
        agent.follow_up_message(image_message("see later", &queued)),
        Disposition::Handled,
        "an idle follow-up queue accepts the message immediately"
    );

    agent
        .prompt("start", Arc::new(|_| {}))
        .await
        .expect("prompt");

    let transcript = agent.transcript().await;
    let delivered = transcript
        .iter()
        .find(|message| text_of(message).starts_with("see later"))
        .expect("the follow-up message reached the transcript");
    let image = image_block(delivered).expect("image");
    let (width, height) = decoded_size(&image.data);
    assert!(
        width <= 32 && height <= 32,
        "the follow-up queue normalizes at delivery too, got {width}x{height}"
    );
}

#[test]
fn auto_resize_off_leaves_a_queued_image_verbatim() {
    // Upstream passes `autoResizeImages: settings` into `processImage`, so the
    // `images.autoResize: false` setting keeps a queued image byte-identical.
    use base64::Engine as _;
    let png = noise_png(256, 256);
    let queued = base64::engine::general_purpose::STANDARD.encode(&png);
    let prompt =
        pir::agent::agent_loop::PromptMessage::message(image_message("look here", &queued));
    let normalized = pir::agent_session::QueuedImageDelivery::normalize_for_tests(
        false,
        Some((32, 32, 4_500_000, 80)),
        prompt,
    );
    let image = image_block(&normalized.message).expect("image");
    assert!(
        image.data == queued,
        "autoResize false keeps the queued payload byte-identical"
    );
    assert_eq!(
        text_of(&normalized.message),
        "look here",
        "no hint is appended"
    );
}

#[test]
fn the_normalizer_skips_an_image_first_or_textless_message() {
    // Upstream early-returns unless the FIRST content block is text.
    use base64::Engine as _;
    let png = noise_png(64, 64);
    let queued = base64::engine::general_purpose::STANDARD.encode(&png);
    let image_first = Message::User(UserMessage {
        role: UserRole::User,
        content: vec![
            ContentBlock::Image(ImageContent {
                data: queued.clone(),
                mime_type: "image/png".to_owned(),
            }),
            ContentBlock::Text(TextContent {
                text: "later".to_owned(),
                text_signature: None,
            }),
        ],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: 1,
    });
    let normalized = pir::agent_session::QueuedImageDelivery::normalize_for_tests(
        true,
        Some((32, 32, 4_500_000, 80)),
        pir::agent::agent_loop::PromptMessage::message(image_first),
    );
    let image = image_block(&normalized.message).expect("image");
    assert!(
        image.data == queued,
        "an image-first message is left verbatim"
    );
}

#[tokio::test]
async fn a_queued_message_without_images_is_left_verbatim() {
    let temp = TempDir::new("text-only");
    let session = SessionManager::create(".", &temp.0).expect("session");
    let model = strict_model("strict-model");
    let (config, _requests) = session_config(&temp, session, model);
    let agent = Arc::new(AgentSession::new(config));

    agent.steer_message(Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: "plain steer".to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: 1,
    }));
    agent
        .prompt("start", Arc::new(|_| {}))
        .await
        .expect("prompt");

    let transcript = agent.transcript().await;
    let delivered = transcript
        .iter()
        .find(|message| text_of(message) == "plain steer")
        .expect("the text-only steer is untouched");
    assert!(image_block(delivered).is_none());
}
