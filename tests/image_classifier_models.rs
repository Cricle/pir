//! Tests for the image / classifier model port (upstream `images.ts`,
//! `images-api-registry.ts`, `ClassifierModelCatalog`, and the codemode
//! `models.generateImages()` / `models.classify()` namespace):
//!
//! 1. catalog: the embedded image/classifier entries deserialize into the
//!    typed models and stay out of the chat catalog;
//! 2. request assembly / response parsing: the pure wire-shape functions
//!    against the upstream shapes (`openrouter-images`, System One,
//!    OpenAI Decisions);
//! 3. HTTP: the adapters end-to-end against a local canned server;
//! 4. codemode: scripts calling `models.*` through the real sandbox
//!    (fixture pattern from tests/suites/codemode_builtin.rs; network-free
//!    deterministic paths — unknown model, missing key, image-input gate).
//!
//! Independent file: the `g_*.rs` / `tests/suites/` files belong to another
//! workstream and are untouched.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value as JsonValue;

use pir::agent::agent_loop::AgentEvent;
use pir::agent::tool_execution::ToolRegistry;
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::classify;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::images;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::providers::catalog;
use pir::ai::types::{
    AssistantMessage, ClassifierAnswer, ClassifierApi, ClassifierBoolCriteria, ClassifierContext,
    ClassifierModel, ClassifierOptions, ClassifierQuestion, ClassifierStopReason, ContentBlock,
    ImageApi, ImageContent, ImageModel, ImagesContent, ImagesContext, ImagesOptions,
    ImagesRequestOptions, ImagesStopReason, InputModality, Model, ModelCost, ModelCostRates,
    OutputModality, StopReason, TerminalReason, TextContent, ThinkingLevel, ToolCall,
};

type Responder = Arc<dyn Fn(usize, &pir::ai::types::Context) -> AssistantMessage + Send + Sync>;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cost(input: f64, output: f64) -> ModelCost {
    ModelCost {
        rates: ModelCostRates {
            input,
            output,
            cache_read: 0.0,
            cache_write: 0.0,
        },
        tiers: Vec::new(),
    }
}

fn image_model(base_url: &str, output: Vec<OutputModality>) -> ImageModel {
    ImageModel {
        id: "test/image-model".into(),
        name: "Test image model".into(),
        api: ImageApi::OpenRouterChatImages,
        provider: "openrouter".into(),
        base_url: base_url.into(),
        input: vec![InputModality::Text, InputModality::Image],
        cost: cost(1.0, 2.0),
        headers: None,
        output,
    }
}

fn classifier_model(base_url: &str, api: ClassifierApi) -> ClassifierModel {
    ClassifierModel {
        id: "test/classifier".into(),
        name: "Test classifier".into(),
        api,
        provider: "typesafe".into(),
        base_url: base_url.into(),
        input: vec![InputModality::Text],
        cost: cost(0.042, 0.0),
        headers: None,
        context_window: 32000,
    }
}

fn bool_question() -> (String, ClassifierQuestion) {
    (
        "approved".to_owned(),
        ClassifierQuestion::Bool {
            instructions: "Does this express approval?".into(),
            criteria: ClassifierBoolCriteria {
                true_meaning: "Approval".into(),
                false_meaning: "No approval".into(),
            },
        },
    )
}

fn context_with(questions: Vec<(String, ClassifierQuestion)>) -> ClassifierContext {
    ClassifierContext {
        state: serde_json::json!({ "text": "yes" }),
        images: Vec::new(),
        questions: questions.into_iter().collect(),
    }
}

/// Spawn a local HTTP server that answers every request with `body` and
/// returns its base URL. Records request bodies for assertions.
async fn spawn_json_server(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("local addr");
    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&requests);
    tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buffer: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read until the end of the headers, then the body per
            // content-length.
            let header_end = loop {
                if let Some(index) = find_subsequence(&buffer, b"\r\n\r\n") {
                    break index + 4;
                }
                match tokio::io::AsyncReadExt::read(&mut socket, &mut chunk).await {
                    Ok(0) | Err(_) => break buffer.len(),
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                }
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while buffer.len() < header_end + content_length {
                match tokio::io::AsyncReadExt::read(&mut socket, &mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                }
            }
            if let Ok(request_body) = std::str::from_utf8(&buffer[header_end..]) {
                sink.lock().expect("requests").push(request_body.to_owned());
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;
        }
    });
    (format!("http://{address}"), requests)
}

/// A tiny image gateway for M78: POST `<base>/v1/images/generations` answers
/// with TWO remote links (both on this server), and `GET /a.png` / `/b.png`
/// answer PNG-shaped byte payloads. Lets the test drive the real
/// `generate_many` download path without any external network.
async fn spawn_two_remote_links_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("local addr");
    let base = format!("http://{address}");
    let body = format!(r#"{{"data":[{{"url":"{base}/a.png"}},{{"url":"{base}/b.png"}}]}}"#);
    tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buffer: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                if let Some(index) = find_subsequence(&buffer, b"\r\n\r\n") {
                    break index + 4;
                }
                match tokio::io::AsyncReadExt::read(&mut socket, &mut chunk).await {
                    Ok(0) | Err(_) => break buffer.len(),
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                }
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("")
                .to_owned();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while buffer.len() < header_end + content_length {
                match tokio::io::AsyncReadExt::read(&mut socket, &mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                }
            }
            let (content_type, payload): (&str, Vec<u8>) = if path.contains("/images/generations") {
                ("application/json", body.clone().into_bytes())
            } else if path.starts_with("/a.png") {
                ("image/png", b"\x89PNG\r\n\x1a\nAAA".to_vec())
            } else {
                ("image/png", b"\x89PNG\r\n\x1a\nBBB".to_vec())
            };
            let response_head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                payload.len()
            );
            let _ =
                tokio::io::AsyncWriteExt::write_all(&mut socket, response_head.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, &payload).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;
        }
    });
    base
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// 1. Catalog entries
// ---------------------------------------------------------------------------

#[test]
fn openrouter_image_entries_deserialize() {
    let flux = catalog::load_image_model("openrouter", "black-forest-labs/flux.2-pro")
        .expect("catalog parse")
        .expect("flux.2-pro entry");
    assert_eq!(flux.api, ImageApi::OpenRouterChatImages);
    assert_eq!(flux.api.wire_name(), "openrouter-chat-images");
    assert_eq!(flux.base_url, "https://openrouter.ai/api/v1");
    assert_eq!(flux.output, vec![OutputModality::Image]);
    assert!(flux.accepts_image_input());

    let gemini = catalog::load_image_model("openrouter", "google/gemini-3-pro-image")
        .expect("catalog parse")
        .expect("gemini image entry");
    assert_eq!(
        gemini.output,
        vec![OutputModality::Text, OutputModality::Image]
    );
}

#[test]
fn classifier_entries_deserialize() {
    let jev = catalog::load_classifier_model("typesafe", "jev-latest")
        .expect("catalog parse")
        .expect("typesafe jev-latest");
    assert_eq!(jev.api, ClassifierApi::TypesafeSystemOne);
    assert_eq!(jev.api.wire_name(), "typesafe-system-one");
    assert_eq!(jev.context_window, 64000);
    assert_eq!(jev.base_url, "https://api.typesafe.ai/v1");

    let vercel_jev = catalog::load_classifier_model("vercel-ai-gateway", "typesafe-ai/jev")
        .expect("catalog parse")
        .expect("vercel jev");
    // Routes to the TypeSafe-compatible System One endpoint (upstream
    // AI_GATEWAY_TYPESAFE_BASE_URL), overriding the provider base URL.
    assert_eq!(
        vercel_jev.base_url,
        "https://ai-gateway.vercel.sh/typesafe/v1"
    );
    assert_eq!(vercel_jev.context_window, 32000);

    for (id, input_cost) in [("jev-1.13", 0.042), ("jev-1.13-free", 0.0)] {
        let model = catalog::load_classifier_model("opencode", id)
            .expect("catalog parse")
            .expect(id);
        assert_eq!(model.base_url, "https://opencode.ai/inference/systemone/v1");
        assert_eq!(model.context_window, 32000);
        assert!((model.cost.rates.input - input_cost).abs() < f64::EPSILON);
    }

    let luna = catalog::load_classifier_model("openai", "gpt-6-luna")
        .expect("catalog parse")
        .expect("gpt-6-luna");
    assert_eq!(luna.api, ClassifierApi::OpenAiDecisions);
    assert!(luna.accepts_image_input());
    assert_eq!(luna.context_window, 922000);

    let openrouter_jev = catalog::load_classifier_model("openrouter", "typesafe/jev-1.13")
        .expect("catalog parse")
        .expect("openrouter jev");
    assert_eq!(openrouter_jev.api, ClassifierApi::TypesafeSystemOne);
    assert_eq!(openrouter_jev.base_url, "https://openrouter.ai/api/v1");

    for id in [
        "@cf/cloudflare/clef",
        "@cf/cloudflare/clef-flash",
        "typesafe/jev",
    ] {
        let model = catalog::load_classifier_model("cloudflare-workers-ai", id)
            .expect("catalog parse")
            .unwrap_or_else(|| panic!("{id}"));
        assert_eq!(model.api, ClassifierApi::CloudflareWorkersAiSystemOne);
        assert!(model.base_url.contains("{CLOUDFLARE_ACCOUNT_ID}"));
    }
}

#[test]
fn non_chat_entries_stay_out_of_the_chat_catalog() {
    let provider = catalog::load_provider("openrouter")
        .expect("catalog parse")
        .expect("openrouter");
    let chat_ids: Vec<&str> = provider
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert!(
        !chat_ids.contains(&"black-forest-labs/flux.2-pro"),
        "image entries must not leak into the chat catalog"
    );
    assert!(
        !chat_ids.contains(&"typesafe/jev-1.13"),
        "classifier entries must not leak into the chat catalog"
    );
    assert!(chat_ids.contains(&"anthropic/claude-opus-5"));
}

#[test]
fn unknown_model_lookups_return_none() {
    assert!(catalog::load_image_model("openrouter", "missing")
        .expect("parse")
        .is_none());
    assert!(catalog::load_classifier_model("typesafe", "missing")
        .expect("parse")
        .is_none());
    assert!(catalog::load_image_model("no-such-provider", "x")
        .expect("parse")
        .is_none());
    // An id that only exists as a chat model is not an image model.
    assert!(
        catalog::load_image_model("openrouter", "anthropic/claude-opus-5")
            .expect("parse")
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// 2. Wire shapes (pure)
// ---------------------------------------------------------------------------

#[test]
fn openrouter_images_request_assembly() {
    let model = image_model("https://openrouter.ai/api/v1/", vec![OutputModality::Image]);
    let context = ImagesContext {
        input: vec![
            ImagesContent::Text {
                text: "a red circle".into(),
            },
            ImagesContent::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
            },
        ],
    };
    let (url, headers, body) =
        images::build_openrouter_images_request(&model, &context, "secret").expect("request");
    assert_eq!(url, "https://openrouter.ai/api/v1/chat/completions");
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer secret")
    );
    // Image-only output requests `modalities: ["image"]`.
    assert_eq!(body["modalities"], serde_json::json!(["image"]));
    assert_eq!(body["model"], "test/image-model");
    assert_eq!(body["stream"], false);
    let content = body["messages"][0]["content"].as_array().expect("content");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "a red circle");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,aGk=");

    // Text-capable output requests both modalities.
    let text_capable = image_model(
        "https://x/v1",
        vec![OutputModality::Text, OutputModality::Image],
    );
    let (_, _, body) =
        images::build_openrouter_images_request(&text_capable, &context, "k").expect("request");
    assert_eq!(body["modalities"], serde_json::json!(["image", "text"]));
}

#[test]
fn openrouter_images_response_parsing() {
    let body: JsonValue = serde_json::json!({
        "id": "resp-1",
        "choices": [{
            "message": {
                "content": "here is your image",
                "images": [
                    { "image_url": { "url": "data:image/png;base64,aGk=" } },
                    { "image_url": "data:image/jpeg;base64,aGkx" },
                    { "image_url": { "url": "https://cdn.example/x.png" } }
                ]
            }
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "prompt_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 1 }
        }
    });
    let (output, response_id, usage) =
        images::parse_openrouter_images_response(&body).expect("parse");
    assert_eq!(response_id.as_deref(), Some("resp-1"));
    assert_eq!(
        output.len(),
        3,
        "text + two data-URL images; remote URLs skipped"
    );
    assert_eq!(
        output[0],
        ImagesContent::Text {
            text: "here is your image".into()
        }
    );
    assert_eq!(
        output[1],
        ImagesContent::Image {
            data: "aGk=".into(),
            mime_type: "image/png".into()
        }
    );
    assert_eq!(
        output[2],
        ImagesContent::Image {
            data: "aGkx".into(),
            mime_type: "image/jpeg".into()
        }
    );
    // Usage (upstream parseUsage, openrouter-images.ts:176-187):
    // cache_read = max(0, cached - cache_write) = 3;
    // input = max(0, prompt - cache_read - cache_write) = 10 - 3 - 1 = 6
    // (and total 11 = 6 + 2 + 3, as asserted below).
    let usage = usage.expect("usage");
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (6, 2, 3, 1)
    );
    // total = input + output + cache_read + cache_write (upstream
    // openrouter-images.ts:187) = 6 + 2 + 3 + 1.
    assert_eq!(usage.total_tokens, 12);
}

// ---------------------------------------------------------------------------
// OpenRouter POST /images (v1.8.0 split: upstream `api/openrouter-images.ts`)
// ---------------------------------------------------------------------------

#[test]
fn openrouter_images_endpoint_request_uses_the_post_images_shape() {
    let mut model = image_model("https://openrouter.ai/api/v1/", vec![OutputModality::Image]);
    model.api = ImageApi::OpenRouterImages;
    let context = ImagesContext {
        input: vec![
            ImagesContent::Text {
                text: "a red circle".into(),
            },
            ImagesContent::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
            },
        ],
    };
    let (url, headers, body) =
        images::build_openrouter_images_endpoint_request(&model, &context, "secret")
            .expect("request");
    // The split's whole point: the OTHER endpoint, not chat/completions.
    assert_eq!(url, "https://openrouter.ai/api/v1/images");
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer secret")
    );
    assert_eq!(body["model"], "test/image-model");
    // A single prompt string, base64 response format, no chat `messages`.
    assert_eq!(body["prompt"], "a red circle");
    assert_eq!(body["response_format"], "b64_json");
    assert!(
        body.get("messages").is_none(),
        "the /images body is not the chat shape"
    );
    // Input images ride `input_references`, not message content blocks.
    let references = body["input_references"]
        .as_array()
        .expect("input_references");
    assert_eq!(references.len(), 1);
    assert_eq!(references[0]["type"], "image_url");
    assert_eq!(
        references[0]["image_url"]["url"],
        "data:image/png;base64,aGk="
    );

    // Text-only input omits the references array entirely.
    let text_only = ImagesContext {
        input: vec![ImagesContent::Text {
            text: "just words".into(),
        }],
    };
    let (_, _, body) =
        images::build_openrouter_images_endpoint_request(&model, &text_only, "k").expect("request");
    assert!(body.get("input_references").is_none());
}

#[test]
fn openrouter_images_endpoint_requires_a_text_prompt() {
    let mut model = image_model("https://openrouter.ai/api/v1", vec![OutputModality::Image]);
    model.api = ImageApi::OpenRouterImages;
    // An image-only context has no prompt the provider could read.
    let context = ImagesContext {
        input: vec![ImagesContent::Image {
            data: "aGk=".into(),
            mime_type: "image/png".into(),
        }],
    };
    let error = images::build_openrouter_images_endpoint_request(&model, &context, "k")
        .expect_err("image-only input must be refused");
    assert!(
        error.user_message().contains("text prompt"),
        "got {}",
        error.user_message()
    );
}

#[test]
fn openrouter_images_endpoint_response_parsing() {
    // `data[i].b64_json`, with a `data:` URL form and a bare payload whose
    // `media_type` the entry supplies itself.
    let body: JsonValue = serde_json::json!({
        "id": "resp-2",
        "data": [
            { "b64_json": "data:image/png;base64,aGk=" },
            { "b64_json": "aGkx", "media_type": "image/jpeg" },
            { "b64_json": "" },
            { "not_b64": "ignored" }
        ],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "prompt_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 1 },
            "cost": 0.25
        }
    });
    let (output, response_id, usage) =
        images::parse_openrouter_images_endpoint_response(&body).expect("parse");
    assert_eq!(response_id.as_deref(), Some("resp-2"));
    assert_eq!(
        output,
        vec![
            ImagesContent::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into()
            },
            ImagesContent::Image {
                data: "aGkx".into(),
                mime_type: "image/jpeg".into()
            },
        ],
        "empty and non-b64 entries are skipped, not fabricated"
    );
    let usage = usage.expect("usage");
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (6, 2, 3, 1)
    );
}

#[test]
fn openrouter_images_endpoint_reports_provider_errors_and_empty_data() {
    // A bare payload with no media type cannot be labelled, so it fails the
    // whole request instead of guessing a MIME (upstream's explicit guard).
    let body: JsonValue = serde_json::json!({ "data": [{ "b64_json": "aGk=" }] });
    assert!(images::parse_openrouter_images_endpoint_response(&body).is_err());

    // Provider-supplied errors surface their message.
    let body: JsonValue = serde_json::json!({ "error": { "message": "quota exceeded" } });
    let error =
        images::parse_openrouter_images_endpoint_response(&body).expect_err("provider error");
    assert!(
        error.user_message().ends_with("quota exceeded"),
        "the provider's own message must survive; got {}",
        error.user_message()
    );

    // Code-only errors keep the code in the wording.
    let body: JsonValue = serde_json::json!({ "error": { "code": 429 } });
    let error =
        images::parse_openrouter_images_endpoint_response(&body).expect_err("provider error");
    assert!(
        error.user_message().ends_with("Provider error (429)"),
        "the code-only wording must survive; got {}",
        error.user_message()
    );

    // A response with no usable image is an error, never silent empty output.
    let body: JsonValue = serde_json::json!({ "data": [] });
    let error = images::parse_openrouter_images_endpoint_response(&body).expect_err("empty data");
    assert!(error.user_message().contains("no inline image data"));
}

#[test]
fn the_image_api_wire_names_follow_the_v1_8_split() {
    // The two faces of the same provider: the chat adapter and the dedicated
    // `/images` endpoint. A regression that collapses them would send one
    // family of models to the other's URL.
    assert_eq!(
        ImageApi::OpenRouterChatImages.wire_name(),
        "openrouter-chat-images"
    );
    assert_eq!(ImageApi::OpenRouterImages.wire_name(), "openrouter-images");
    assert_eq!(
        serde_json::to_value(ImageApi::OpenRouterChatImages).expect("serialize"),
        serde_json::json!("openrouter-chat-images")
    );
    assert_eq!(
        serde_json::from_value::<ImageApi>(serde_json::json!("openrouter-images"))
            .expect("deserialize"),
        ImageApi::OpenRouterImages
    );
}

// ---------------------------------------------------------------------------
// Saved-catalog migration (upstream `migrateOpenRouterChatImageApi`)
// ---------------------------------------------------------------------------

#[test]
fn an_old_openrouter_image_catalog_is_rewritten_to_chat_images() {
    // A list written before v1.8.0: chat-only image models under the old name
    // and no renamed entry anywhere -> the whole list is pre-rename.
    let mut models = vec![
        serde_json::json!({ "id": "a", "api": "openrouter-images" }),
        serde_json::json!({ "id": "b", "api": "openrouter-images" }),
        serde_json::json!({ "id": "c", "api": "openai-completions" }),
    ];
    assert!(pir::ai::providers::migrate_openrouter_chat_image_api(
        &mut models,
        "openrouter"
    ));
    assert_eq!(models[0]["api"], "openrouter-chat-images");
    assert_eq!(models[1]["api"], "openrouter-chat-images");
    assert_eq!(
        models[2]["api"], "openai-completions",
        "non-image entries are untouched"
    );
}

#[test]
fn a_mixed_or_already_renamed_catalog_is_left_alone() {
    // A post-rename list always holds at least one renamed entry; rewriting it
    // would clobber models that legitimately use the new /images endpoint.
    let mut models = vec![
        serde_json::json!({ "id": "a", "api": "openrouter-images" }),
        serde_json::json!({ "id": "b", "api": "openrouter-chat-images" }),
    ];
    let before = models.clone();
    assert!(!pir::ai::providers::migrate_openrouter_chat_image_api(
        &mut models,
        "openrouter"
    ));
    assert_eq!(models, before);

    // Other providers never carry OpenRouter's wire names.
    let mut models = vec![serde_json::json!({ "id": "a", "api": "openrouter-images" })];
    let before = models.clone();
    assert!(!pir::ai::providers::migrate_openrouter_chat_image_api(
        &mut models,
        "openai"
    ));
    assert_eq!(models, before);
}

#[test]
fn system_one_wire_request_maps_bool_to_noul() {
    let (id, question) = bool_question();
    let context = context_with(vec![
        (
            "sentiment".into(),
            ClassifierQuestion::Choice {
                instructions: "pick one".into(),
                criteria: BTreeMap::from([("yes".to_owned(), "affirmative".to_owned())]),
            },
        ),
        (id, question),
    ]);
    let wire = classify::system_one_wire_request(&context);
    assert_eq!(wire["state"], context.state);
    assert_eq!(wire["questions"]["approved"]["type"], "noul");
    assert_eq!(
        wire["questions"]["sentiment"]["type"], "choice",
        "only bool maps to noul"
    );
}

#[test]
fn system_one_answers_parse() {
    let (id, question) = bool_question();
    let context = context_with(vec![(id, question)]);
    let answers: JsonValue = serde_json::json!({
        "approved": { "type": "noul", "noul": 0.8 }
    });
    let parsed =
        classify::parse_system_one_answers("System One API", &answers, &context).expect("parse");
    assert_eq!(
        parsed.get("approved"),
        Some(&ClassifierAnswer::Bool { probability: 0.8 })
    );

    // Missing answer is a typed error (upstream "did not return an answer").
    let missing =
        classify::parse_system_one_answers("System One API", &serde_json::json!({}), &context);
    assert!(missing.is_err());

    // A wrong wire type is a typed error too.
    let wrong: JsonValue = serde_json::json!({ "approved": { "type": "choice", "choice": "x" } });
    assert!(classify::parse_system_one_answers("System One API", &wrong, &context).is_err());
}

#[test]
fn decisions_wire_shapes() {
    let (_, bool_q) = bool_question();
    let predicate = classify::decisions_wire_question("approved", &bool_q);
    // Predicates carry no criteria; the meanings append to the instructions.
    assert_eq!(predicate["type"], "predicate");
    assert!(predicate["instructions"]
        .as_str()
        .unwrap()
        .contains("True means: Approval"));
    assert!(predicate["instructions"]
        .as_str()
        .unwrap()
        .contains("False means: No approval"));

    let context = ClassifierContext {
        state: serde_json::json!({ "text": "yes" }),
        images: vec![pir::ai::types::ImageContent {
            data: "aW1hZ2U=".into(),
            mime_type: "image/png".into(),
        }],
        questions: [bool_question()].into_iter().collect(),
    };
    let input = classify::decisions_wire_input(&context).expect("input");
    let content = input[0]["content"].as_array().expect("content");
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["image_url"], "data:image/png;base64,aW1hZ2U=");

    // Text-only state stays a plain JSON string (upstream).
    let text_only =
        classify::decisions_wire_input(&context_with(vec![bool_question()])).expect("input");
    assert!(text_only.is_string());

    let answers: JsonValue = serde_json::json!([
        { "type": "predicate", "name": "approved", "probability": 0.8 }
    ]);
    let parsed = classify::parse_decisions_answers(&answers, &context).expect("parse");
    assert_eq!(
        parsed.get("approved"),
        Some(&ClassifierAnswer::Bool { probability: 0.8 })
    );
}

// ---------------------------------------------------------------------------
// 3. HTTP end-to-end against a local canned server
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openrouter_images_http_round_trip() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"id":"resp-9","choices":[{"message":{"content":"done","images":[{"image_url":{"url":"data:image/png;base64,aGk="}}]}}],"usage":{"prompt_tokens":100,"completion_tokens":0}}"#,
    )
    .await;
    let model = image_model(&base_url, vec![OutputModality::Text, OutputModality::Image]);
    let result = images::generate_images(
        &model,
        &ImagesContext::from_prompt("a red circle"),
        &ImagesOptions {
            api_key: Some("test-key".into()),
            headers: BTreeMap::new(),
            ..Default::default()
        },
        None,
    )
    .await;
    assert_eq!(result.stop_reason, ImagesStopReason::Stop);
    assert_eq!(result.response_id.as_deref(), Some("resp-9"));
    assert_eq!(result.output.len(), 2);
    assert_eq!(
        result.output[1],
        ImagesContent::Image {
            data: "aGk=".into(),
            mime_type: "image/png".into()
        }
    );
    // Usage priced from the model's catalog rates (1.0 / 1e6 * 100).
    let usage = result.usage.expect("usage");
    assert_eq!(usage.input, 100);
    assert!((usage.cost.input - 0.0001).abs() < 1e-12);
}

#[tokio::test]
async fn system_one_http_round_trip() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"answers":{"approved":{"type":"noul","noul":0.8}},"usage":{"input_tokens":5,"output_tokens":2}}"#,
    )
    .await;
    let model = classifier_model(&base_url, ClassifierApi::TypesafeSystemOne);
    let result = classify::classify(
        &model,
        &context_with(vec![bool_question()]),
        // Upstream requires an API key before the request
        // (classifier-shared.ts:68), so the round trip carries a test key.
        &ClassifierOptions {
            api_key: Some("test-key".into()),
            ..ClassifierOptions::default()
        },
        None,
    )
    .await;
    assert_eq!(
        result.stop_reason,
        ClassifierStopReason::Stop,
        "system_one round trip: {:?}",
        result.error_message
    );
    assert_eq!(
        result.answers.get("approved"),
        Some(&ClassifierAnswer::Bool { probability: 0.8 })
    );
    let usage = result.usage.expect("usage");
    assert_eq!((usage.input, usage.output), (5, 2));
    assert!((usage.cost.input - 0.042 / 1_000_000.0 * 5.0).abs() < 1e-12);
}

#[tokio::test]
async fn cloudflare_envelope_round_trip() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"success":true,"result":{"state":"Completed","result":{"answers":{"approved":{"type":"noul","noul":0.55}}}}}"#,
    )
    .await;
    let model = classifier_model(&base_url, ClassifierApi::CloudflareWorkersAiSystemOne);
    let result = classify::classify(
        &model,
        &context_with(vec![bool_question()]),
        &ClassifierOptions {
            api_key: Some("test-key".into()),
            ..ClassifierOptions::default()
        },
        None,
    )
    .await;
    assert_eq!(
        result.stop_reason,
        ClassifierStopReason::Stop,
        "{:?}",
        result.error_message
    );
    assert_eq!(
        result.answers.get("approved"),
        Some(&ClassifierAnswer::Bool { probability: 0.55 })
    );
}

#[tokio::test]
async fn decisions_http_round_trip() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"answers":[{"type":"predicate","name":"approved","probability":0.8}]}"#,
    )
    .await;
    let model = classifier_model(&base_url, ClassifierApi::OpenAiDecisions);
    let result = classify::classify(
        &model,
        &context_with(vec![bool_question()]),
        &ClassifierOptions {
            api_key: Some("test-key".into()),
            ..ClassifierOptions::default()
        },
        None,
    )
    .await;
    assert_eq!(
        result.stop_reason,
        ClassifierStopReason::Stop,
        "{:?}",
        result.error_message
    );
    assert_eq!(
        result.answers.get("approved"),
        Some(&ClassifierAnswer::Bool { probability: 0.8 })
    );
}

#[tokio::test]
async fn classifier_rejects_image_input_for_text_only_models() {
    // No server, no key: the input gate fires before any request.
    let model = classifier_model("https://127.0.0.1:1", ClassifierApi::TypesafeSystemOne);
    let context = ClassifierContext {
        state: serde_json::json!({}),
        images: vec![ImageContent {
            data: "aW1hZ2U=".into(),
            mime_type: "image/png".into(),
        }],
        questions: [bool_question()].into_iter().collect(),
    };
    let result = classify::classify(&model, &context, &ClassifierOptions::default(), None).await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("Model typesafe/test/classifier does not accept image input")
    );
}

// ---------------------------------------------------------------------------
// 4. codemode `models` namespace end-to-end (fixture from
//    tests/suites/codemode_builtin.rs)
// ---------------------------------------------------------------------------

fn fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: cost(0.0, 0.0),
        context_window: 4096,
        max_tokens: 256,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: None,
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: text.into(),
        text_signature: None,
    })
}

fn assistant(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        api: "fake".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        content,
        stop_reason,
        timestamp: 1,
        ..Default::default()
    }
}

fn tool_call(id: &str, arguments: BTreeMap<String, JsonValue>) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall {
        id: id.into(),
        name: "codemode".into(),
        arguments,
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    })
}

struct FakeProvider {
    calls: AtomicUsize,
    respond: Responder,
}

impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new("fake key", vec!["FAKE_TEST_KEY".into()])]
    }
    fn stream(
        &self,
        _model: &Model,
        context: pir::ai::types::Context,
        _options: pir::ai::types::StreamOptions,
    ) -> AssistantMessageEventStream {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let message = (self.respond)(index, &context);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

/// Per-test temp dir (session storage + cwd).
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-image-classifier-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Activates `codemode` through the session's live `setActiveTools` cell: the
/// tool is upstream `model-only` + `defaultActive: false`, and the models
/// bridges keep their codemode exposure (callable from the script without
/// being declared).
struct ActivateCodemode;

impl pir::plugins::AgentPlugin for ActivateCodemode {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::inline("activate-codemode"))
    }

    fn on_context(&self, ctx: &pir::plugins::plugin::PluginContext) {
        if let Some(session) = ctx.session() {
            session.set_active_tools(&[Arc::from("codemode")]);
        }
    }
}

/// Run one prompt whose first provider response calls `codemode` with the
/// given script, returning the codemode tool result message.
async fn run_codemode_script(code: &str) -> pir::ai::types::ToolResultMessage {
    let temp = TempDir::new("script");
    let mut arguments = BTreeMap::new();
    arguments.insert(
        "code".to_owned(),
        serde_json::Value::String(code.to_owned()),
    );
    let mut registry = Arc::new(ProviderRegistry::default());
    let registry_ref = Arc::get_mut(&mut registry).expect("fresh registry");
    registry_ref.set_provider(Arc::new(FakeProvider {
        calls: AtomicUsize::new(0),
        respond: Arc::new(move |index, _context| {
            if index == 0 {
                assistant(
                    vec![tool_call("call-1", arguments.clone())],
                    StopReason::ToolUse,
                )
            } else {
                assistant(vec![text("done")], StopReason::Stop)
            }
        }),
    }));
    let tools = ToolRegistry::new();
    let agent = Arc::new(AgentSession::new_with_plugins(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools,
            session: None,
            compaction: None,
            max_turns: 4,
            system_prompt: Some("test system prompt".into()),
            cwd: Some(temp.0.clone()),
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        vec![
            pir::plugins::codemode::new_codemode_plugin(),
            // `codemode` is upstream `model-only` + `defaultActive: false`;
            // the session's live override activates it before the first
            // loadout. The models bridges keep their codemode exposure and
            // stay callable from the script.
            Arc::new(ActivateCodemode),
        ],
    ));
    let log: Arc<Mutex<Vec<Arc<pir::agent::agent_loop::LoopResult>>>> = Arc::default();
    let sink = Arc::clone(&log);
    agent
        .prompt(
            "compose",
            Arc::new(move |event: AgentEvent| {
                if let AgentEvent::AgentEnd { result } = event {
                    sink.lock().expect("log").push(result);
                }
            }),
        )
        .await
        .expect("prompt");
    let result = log.lock().expect("log").pop().expect("agent end");
    Arc::unwrap_or_clone(result)
        .tool_results
        .into_iter()
        .find(|message| message.tool_name == "codemode")
        .expect("codemode tool result message")
}

fn text_of(message: &pir::ai::types::ToolResultMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn script_generate_images_unknown_model_fails_the_script() {
    let result = run_codemode_script(
        "return await models.generateImages('a red circle', { provider: 'openrouter', model: 'openai/nope' });",
    )
    .await;
    let content = text_of(&result);
    assert!(result.is_error, "content: {content}");
    assert!(
        content.contains("Unknown image model \"openrouter/openai/nope\""),
        "content: {content}"
    );
}

#[tokio::test]
async fn script_generate_images_missing_key_returns_error_result() {
    // An empty apiKey is treated as missing (upstream `if (!apiKey)`), so the
    // call returns the upstream error-result shape instead of a rejection.
    let result = run_codemode_script(
        "const r = await models.generateImages('a red circle', { provider: 'openrouter', model: 'black-forest-labs/flux.2-pro', apiKey: '' });\ntext(JSON.stringify(r));\nreturn r;",
    )
    .await;
    let content = text_of(&result);
    assert!(
        content.starts_with("Script completed"),
        "content: {content}"
    );
    assert!(
        content.contains("\"stopReason\":\"error\""),
        "content: {content}"
    );
    assert!(
        content.contains("No API key for provider: openrouter"),
        "content: {content}"
    );
    // The call surfaced as a nested row named like upstream.
    let nested = result.nested_calls.as_deref().expect("nested calls");
    assert!(
        nested
            .calls
            .iter()
            .any(|call| call.name == "models.generateImages"),
        "nested rows: {:?}",
        nested
            .calls
            .iter()
            .map(|call| &call.name)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn script_classify_missing_key_returns_error_result() {
    let result = run_codemode_script(
        "const r = await models.classify({ state: { text: 'yes' }, questions: { approved: { type: 'bool', instructions: 'Approval?', criteria: { true: 'Approval', false: 'No approval' } } } }, { provider: 'typesafe', model: 'jev-latest', apiKey: '' });\nreturn r;",
    )
    .await;
    let content = text_of(&result);
    assert!(
        content.starts_with("Script completed"),
        "content: {content}"
    );
    assert!(
        content.contains("\"stopReason\":\"error\""),
        "content: {content}"
    );
    assert!(
        content.contains("No API key for provider: typesafe"),
        "content: {content}"
    );
}

#[tokio::test]
async fn script_classify_rejects_images_for_text_only_model() {
    let result = run_codemode_script(
        "const r = await models.classify({ state: {}, images: [{ type: 'image', data: 'aW1hZ2U=', mimeType: 'image/png' }], questions: { approved: { type: 'bool', instructions: 'Approval?', criteria: { true: 'Approval', false: 'No approval' } } } }, { provider: 'typesafe', model: 'jev-latest', apiKey: '' });\nreturn r.errorMessage;",
    )
    .await;
    let content = text_of(&result);
    assert!(
        content.starts_with("Script completed"),
        "content: {content}"
    );
    assert!(
        content.contains("does not accept image input"),
        "content: {content}"
    );
}

#[tokio::test]
async fn script_generate_images_rejects_malformed_context() {
    let result = run_codemode_script(
        "try { await models.generateImages({ prompt: 'a red circle' }, { provider: 'openrouter', model: 'black-forest-labs/flux.2-pro' }); return 'no error'; } catch (error) { return error.message; }",
    )
    .await;
    let content = text_of(&result);
    assert!(
        content.starts_with("Script completed"),
        "content: {content}"
    );
    assert!(
        content.contains("models.generateImages() expects a prompt string, a blocks array"),
        "content: {content}"
    );
}

// ---------------------------------------------------------------------------
// OpenAI Images + Google Imagen (pir-native surfaces)
// ---------------------------------------------------------------------------

/// A minimal image model for the new apis, so the tests assert wire shapes
/// without depending on a catalog entry that may change upstream.
fn openai_image_model(base_url: &str) -> ImageModel {
    ImageModel {
        id: "gpt-image-1".to_owned(),
        name: "GPT Image 1".to_owned(),
        api: ImageApi::OpenAiImages,
        provider: "openai".to_owned(),
        base_url: base_url.to_owned(),
        input: vec![InputModality::Text, InputModality::Image],
        cost: pir::ai::types::ModelCost {
            rates: pir::ai::types::ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        headers: None,
        output: vec![OutputModality::Image],
    }
}

fn imagen_model(base_url: &str, id: &str) -> ImageModel {
    ImageModel {
        api: ImageApi::GoogleImagen,
        provider: "google".to_owned(),
        base_url: base_url.to_owned(),
        ..openai_image_model(base_url)
    }
    .with_id(id)
}

/// `ImageModel` has no `with_id`, so the helper above needs one small extension.
trait WithId {
    fn with_id(self, id: &str) -> Self;
}

impl WithId for ImageModel {
    fn with_id(mut self, id: &str) -> Self {
        self.id = id.to_owned();
        self.name = id.to_owned();
        self
    }
}

#[test]
fn openai_generations_body_carries_size_and_knobs() {
    let model = openai_image_model("https://api.openai.com/v1");
    let context = ImagesContext::from_prompt("a red circle");
    let options = ImagesRequestOptions {
        width: Some(1024),
        height: Some(1024),
        n: Some(2),
        quality: Some("high".to_owned()),
        background: Some("transparent".to_owned()),
        output_format: Some("png".to_owned()),
        ..Default::default()
    };
    let body = pir::ai::images::openai_images::build_openai_generations_body(
        &model, &context, &options, false,
    )
    .expect("body");
    assert_eq!(body["model"], "gpt-image-1");
    assert_eq!(body["prompt"], "a red circle");
    assert_eq!(body["size"], "1024x1024");
    assert_eq!(body["n"], 2);
    assert_eq!(body["quality"], "high");
    assert_eq!(body["background"], "transparent");
    assert_eq!(body["output_format"], "png");
    // A synchronous submit must not carry the async-only fields.
    assert!(body.get("async").is_none());
    assert!(body.get("response_format").is_none());
}

#[test]
fn openai_native_size_wins_over_width_height() {
    let model = openai_image_model("https://api.openai.com/v1");
    let options = ImagesRequestOptions {
        width: Some(512),
        height: Some(512),
        size: Some("1536x1024".to_owned()),
        ..Default::default()
    };
    let body = pir::ai::images::openai_images::build_openai_generations_body(
        &model,
        &ImagesContext::from_prompt("x"),
        &options,
        false,
    )
    .expect("body");
    assert_eq!(body["size"], "1536x1024");
}

#[test]
fn openai_async_body_uses_url_response_format() {
    let model = openai_image_model("http://gw.test/v1");
    let options = ImagesRequestOptions::default();
    let body = pir::ai::images::openai_images::build_openai_generations_body(
        &model,
        &ImagesContext::from_prompt("x"),
        &options,
        true,
    )
    .expect("body");
    // These gateways reject any response_format other than `url` together with
    // `async`, so the pair is asserted together.
    assert_eq!(body["async"], true);
    assert_eq!(body["response_format"], "url");
}

#[test]
fn openai_negative_prompt_is_appended_to_the_prompt() {
    let options = ImagesRequestOptions {
        negative_prompt: Some("no watermark, no text".to_owned()),
        ..Default::default()
    };
    let prompt = pir::ai::images::openai_images::openai_images_prompt(
        &ImagesContext::from_prompt("a knight"),
        &options,
    );
    assert!(prompt.starts_with("a knight"));
    assert!(prompt.contains("Avoid: no watermark, no text"));
}

#[test]
fn openai_response_parses_b64_and_url_shapes() {
    let b64 = pir::ai::images::openai_images::parse_openai_images_response(&serde_json::json!({
        "created": 123,
        "data": [{ "b64_json": "aGVsbG8=" }]
    }))
    .expect("b64 response");
    assert_eq!(b64.0.len(), 1);
    match &b64.0[0] {
        ImagesContent::Image { data, mime_type } => {
            assert_eq!(data, "aGVsbG8=");
            // A bare b64_json carries no type; PNG is the API's default.
            assert_eq!(mime_type, "image/png");
        }
        other => panic!("expected image block, got {other:?}"),
    }

    let url = pir::ai::images::openai_images::parse_openai_images_response(&serde_json::json!({
        "data": [{ "url": "data:image/webp;base64,aGVsbG8=" }]
    }))
    .expect("data-url response");
    match &url.0[0] {
        ImagesContent::Image { mime_type, .. } => assert_eq!(mime_type, "image/webp"),
        other => panic!("expected image block, got {other:?}"),
    }
}

#[test]
fn openai_response_surfaces_provider_errors() {
    let error = pir::ai::images::openai_images::parse_openai_images_response(&serde_json::json!({
        "error": { "message": "content policy violation" }
    }))
    .expect_err("provider error must fail");
    assert!(error.user_message().contains("content policy violation"));
}

#[test]
fn openai_response_keeps_a_remote_link_as_text_for_the_sdk_to_fetch() {
    // A completed async task (and several gateways) answer with a media URL. The
    // adapter cannot inline it — it returns a text block carrying the link, and
    // `sdk::generate_image` downloads it. This pins that contract: dropping the
    // URL here would leave the SDK with nothing to fetch.
    let (output, _, _) =
        pir::ai::images::openai_images::parse_openai_images_response(&serde_json::json!({
            "data": [{ "url": "https://img.example.com/media/abc" }]
        }))
        .expect("remote link response parses");
    match output.first().expect("one block") {
        pir::ai::types::ImagesContent::Text { text } => {
            assert_eq!(text, "https://img.example.com/media/abc");
        }
        other => panic!("expected the link as text, got {other:?}"),
    }
}

#[test]
fn async_rejection_detection_matches_the_gateway_message() {
    // The exact wording e6t returns; matching it is what makes the adapter
    // switch to task submission instead of failing the sprite.
    assert!(pir::ai::images::openai_images::wants_async_submission(
        500,
        "当前图片模型需要异步提交，请刷新页面后重试"
    ));
    assert!(pir::ai::images::openai_images::wants_async_submission(
        400,
        "This model requires async submission"
    ));
    // A successful body is never reinterpreted, and an unrelated error is left
    // to the caller unchanged.
    assert!(!pir::ai::images::openai_images::wants_async_submission(
        200,
        "async submission"
    ));
    assert!(!pir::ai::images::openai_images::wants_async_submission(
        400,
        "invalid prompt"
    ));
}

#[test]
fn openai_edits_builds_a_multipart_body() {
    let model = openai_image_model("https://api.openai.com/v1");
    let context = ImagesContext {
        input: vec![
            ImagesContent::Text {
                text: "add a hat".to_owned(),
            },
            ImagesContent::Image {
                data: "aGVsbG8=".to_owned(),
                mime_type: "image/png".to_owned(),
            },
        ],
    };
    let options = ImagesRequestOptions {
        width: Some(512),
        height: Some(512),
        ..Default::default()
    };
    let (body, parts) = pir::ai::images::openai_images::build_openai_edits_multipart(
        &model, &context, &options, "BOUNDARY",
    )
    .expect("multipart");
    let text = String::from_utf8_lossy(&body);
    assert!(text.starts_with("--BOUNDARY\r\n"), "body: {text}");
    assert!(text.contains("name=\"image[]\"; filename=\"image_0.png\""));
    assert!(text.contains("Content-Type: image/png"));
    assert!(text.contains("name=\"model\""));
    assert!(text.contains("name=\"prompt\""));
    assert!(text.contains("add a hat"));
    assert!(text.contains("name=\"size\""));
    assert!(
        text.ends_with("--BOUNDARY--\r\n"),
        "body must be terminated: {text}"
    );
    // The image bytes survive the round trip.
    assert!(body.windows(5).any(|window| window == b"hello"));
    assert!(parts.len() >= 4);
}

#[test]
fn openai_edits_requires_an_input_image() {
    let model = openai_image_model("https://api.openai.com/v1");
    let error = pir::ai::images::openai_images::build_openai_edits_multipart(
        &model,
        &ImagesContext::from_prompt("a hat"),
        &ImagesRequestOptions::default(),
        "B",
    )
    .expect_err("no image must fail");
    assert!(error.user_message().contains("at least one input image"));
}

#[test]
fn imagen_maps_pixel_sizes_onto_supported_ratios() {
    use pir::ai::images::google_imagen::nearest_aspect_ratio;
    assert_eq!(nearest_aspect_ratio(Some(1024), Some(1024)), "1:1");
    assert_eq!(nearest_aspect_ratio(Some(1920), Some(1080)), "16:9");
    assert_eq!(nearest_aspect_ratio(Some(1080), Some(1920)), "9:16");
    assert_eq!(nearest_aspect_ratio(Some(1600), Some(1200)), "4:3");
    assert_eq!(nearest_aspect_ratio(Some(1200), Some(1600)), "3:4");
    // No size at all is the API's default ratio rather than an error.
    assert_eq!(nearest_aspect_ratio(None, None), "1:1");
}

#[test]
fn imagen_predict_request_uses_the_header_key_and_instance_shape() {
    let model = imagen_model(
        "https://generativelanguage.googleapis.com/v1beta",
        "imagen-4.0-generate-001",
    );
    let mut options = ImagesRequestOptions {
        width: Some(1024),
        height: Some(1024),
        n: Some(2),
        negative_prompt: Some("blurry".to_owned()),
        seed: Some(7),
        ..Default::default()
    };
    options
        .headers
        .insert("x-goog-api-key".to_owned(), "secret".to_owned());
    let (url, headers, body) = pir::ai::images::google_imagen::build_imagen_predict_request(
        &model,
        &ImagesContext::from_prompt("a koi pond"),
        &options,
    )
    .expect("request");
    assert_eq!(
        url,
        "https://generativelanguage.googleapis.com/v1beta/models/imagen-4.0-generate-001:predict"
    );
    // The key rides a header: a query string lands in logs and proxy history.
    assert_eq!(
        headers.get("x-goog-api-key").map(String::as_str),
        Some("secret")
    );
    assert!(!url.contains("key="), "key must not be in the URL: {url}");
    assert_eq!(body["instances"][0]["prompt"], "a koi pond");
    assert_eq!(body["instances"][0]["negativePrompt"], "blurry");
    assert_eq!(body["parameters"]["aspectRatio"], "1:1");
    assert_eq!(body["parameters"]["sampleCount"], 2);
    assert_eq!(body["parameters"]["seed"], 7);
}

#[test]
fn imagen_parses_predictions_and_surfaces_filters() {
    let ok = pir::ai::images::google_imagen::parse_imagen_predict_response(&serde_json::json!({
        "predictions": [{
            "bytesBase64Encoded": "aGVsbG8=",
            "mimeType": "image/jpeg"
        }]
    }))
    .expect("predictions");
    match &ok.0[0] {
        ImagesContent::Image { mime_type, .. } => assert_eq!(mime_type, "image/jpeg"),
        other => panic!("expected image block, got {other:?}"),
    }

    // Imagen reports safety filtering in the payload, not as an HTTP error: an
    // empty success would hide a filtered sprite.
    let filtered =
        pir::ai::images::google_imagen::parse_imagen_predict_response(&serde_json::json!({
            "predictions": [{ "raiFilteredReason": "Person generation not allowed" }]
        }))
        .expect_err("filtered generation must fail");
    assert!(filtered
        .user_message()
        .contains("Person generation not allowed"));

    // The nested image shape is also accepted.
    let nested =
        pir::ai::images::google_imagen::parse_imagen_predict_response(&serde_json::json!({
            "predictions": [{ "image": { "bytesBase64Encoded": "aGVsbG8=" } }]
        }))
        .expect("nested predictions");
    assert_eq!(nested.0.len(), 1);
}

#[test]
fn imagen_long_running_is_detected_from_the_model_id() {
    use pir::ai::images::google_imagen::uses_long_running;
    let veo = imagen_model("https://x.test/v1beta", "veo-3.0-generate-001");
    assert!(uses_long_running(&veo, &ImagesRequestOptions::default()));
    let imagen = imagen_model("https://x.test/v1beta", "imagen-4.0-generate-001");
    assert!(!uses_long_running(
        &imagen,
        &ImagesRequestOptions::default()
    ));
    // An explicit opt-in header works for any model.
    let mut options = ImagesRequestOptions::default();
    options
        .headers
        .insert("x-pir-long-running".to_owned(), "1".to_owned());
    assert!(uses_long_running(&imagen, &options));
}

#[test]
fn image_api_wire_names_and_size_support() {
    assert_eq!(ImageApi::OpenAiImages.wire_name(), "openai-images");
    assert_eq!(ImageApi::GoogleImagen.wire_name(), "google-imagen");
    // Only the new surfaces honour an explicit size; the OpenRouter chat
    // surface infers it from the model, so a caller must not be misled.
    assert!(ImageApi::OpenAiImages.honors_explicit_size());
    assert!(ImageApi::GoogleImagen.honors_explicit_size());
    assert!(!ImageApi::OpenRouterChatImages.honors_explicit_size());
}

#[test]
fn catalog_exposes_openai_and_google_image_models() {
    let gpt = catalog::load_image_model("openai", "gpt-image-1")
        .expect("catalog parse")
        .expect("gpt-image-1 entry");
    assert_eq!(gpt.api, ImageApi::OpenAiImages);
    assert_eq!(gpt.base_url, "https://api.openai.com/v1");

    let imagen = catalog::load_image_model("google", "imagen-4.0-generate-001")
        .expect("catalog parse")
        .expect("imagen entry");
    assert_eq!(imagen.api, ImageApi::GoogleImagen);
    assert_eq!(
        imagen.base_url,
        "https://generativelanguage.googleapis.com/v1beta"
    );
}

#[test]
fn image_endpoint_is_zero_configuration() {
    // The whole point of the SDK surface: a caller with no agent directory, no
    // models.json and no auth.json can describe an endpoint inline.
    let endpoint = pir::sdk::ImageEndpoint::new(
        "https://api.e6t.cn/v1",
        ImageApi::OpenAiImages,
        "GPT-Image-2.6-Sunburst-Web",
    )
    .with_api_key("sk-test")
    .with_size(1024, 1024)
    .with_background("transparent");
    let model = endpoint.to_image_model().expect("model");
    assert_eq!(model.id, "GPT-Image-2.6-Sunburst-Web");
    assert_eq!(model.api, ImageApi::OpenAiImages);
    assert_eq!(model.base_url, "https://api.e6t.cn/v1");
    let options = endpoint.to_options();
    assert_eq!(options.width, Some(1024));
    assert_eq!(options.height, Some(1024));
    assert_eq!(options.api_key.as_deref(), Some("sk-test"));
    assert_eq!(options.background.as_deref(), Some("transparent"));
    // The key never appears in the debug form.
    let debug = format!("{endpoint:?}");
    assert!(!debug.contains("sk-test"), "debug leaked the key: {debug}");
}

#[test]
fn image_endpoint_rejects_a_missing_base_url_or_model() {
    let no_base = pir::sdk::ImageEndpoint::new("", ImageApi::OpenAiImages, "m");
    assert!(no_base.to_image_model().is_err());
    let no_model = pir::sdk::ImageEndpoint::new("https://x.test/v1", ImageApi::OpenAiImages, "");
    assert!(no_model.to_image_model().is_err());
}
#[test]
fn openai_multipart_field_order_puts_the_image_before_the_prompt() {
    // The API tolerates any order, but a stable order makes the encoded body
    // diffable and keeps the file part first (some proxies buffer the first
    // part to sniff the upload).
    let model = openai_image_model("https://x.test/v1");
    let context = pir::ai::types::ImagesContext {
        input: vec![
            ImagesContent::Text {
                text: "recolour this sprite".to_owned(),
            },
            ImagesContent::Image {
                data: {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n")
                },
                mime_type: "image/png".to_owned(),
            },
        ],
        ..Default::default()
    };
    let (_body, parts) = pir::ai::images::openai_images::build_openai_edits_multipart(
        &model,
        &context,
        &ImagesRequestOptions::default(),
        "boundary123",
    )
    .expect("multipart builds");
    let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
    assert_eq!(
        names.first(),
        Some(&"image[]"),
        "file part first: {names:?}"
    );
    assert!(names.contains(&"model"));
    assert!(names.contains(&"prompt"));
}

#[test]
fn openai_async_detection_never_fires_on_a_success() {
    // Any 2xx is a result, never a request to resubmit — even if the body
    // happens to contain the word. Resubmitting a successful generation would
    // bill the caller twice.
    for status in [200u16, 201, 202, 204, 299] {
        assert!(
            !pir::ai::images::openai_images::wants_async_submission(status, "async submission"),
            "status {status} must not trigger a resubmit"
        );
    }
    // And a non-2xx with no async wording is surfaced verbatim instead.
    assert!(!pir::ai::images::openai_images::wants_async_submission(
        400,
        "invalid size"
    ));
    assert!(!pir::ai::images::openai_images::wants_async_submission(
        429,
        "rate limited"
    ));
}

// ---------------------------------------------------------------------------
// 8. SDK plural/multi-image surface, provider identity, abort fidelity
// ---------------------------------------------------------------------------

/// The `n > 1` entry point must return EVERY image the provider sent.
///
/// The singular path used to `find_map` the first block and drop the rest after
/// the provider had already billed for them. The local server here answers one
/// response with two image blocks, which is the shape an `n=2` request takes.
#[tokio::test]
async fn generate_many_returns_every_image_block() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"id":"resp-2","choices":[{"message":{"content":"","images":[{"image_url":{"url":"data:image/png;base64,aGk="}},{"image_url":{"url":"data:image/png;base64,dHdv"}}]}}]}"#,
    )
    .await;
    let endpoint =
        pir::sdk::ImageEndpoint::new(base_url, ImageApi::OpenRouterChatImages, "image-model")
            .with_api_key("test-key");
    let images = pir::sdk::generate_many(&endpoint, "two circles", 2)
        .await
        .expect("two images");
    assert_eq!(images.len(), 2, "both billed images must come back");
    assert_eq!(images[0].bytes, b"hi");
    assert_eq!(images[1].bytes, b"two");
    // Each carries the provider/model that served the request.
    for image in &images {
        assert_eq!(image.provider, "openrouter");
        assert_eq!(image.model, "image-model");
    }
}

/// The singular entry point must REFUSE a multi-image result rather than
/// silently keep the first one.
#[tokio::test]
async fn generate_image_rejects_a_multi_image_result() {
    let (base_url, _requests) = spawn_json_server(
        r#"{"id":"resp-2","choices":[{"message":{"content":"","images":[{"image_url":{"url":"data:image/png;base64,aGk="}},{"image_url":{"url":"data:image/png;base64,dHdv"}}]}}]}"#,
    )
    .await;
    let endpoint =
        pir::sdk::ImageEndpoint::new(base_url, ImageApi::OpenRouterChatImages, "image-model")
            .with_api_key("test-key");
    let error = pir::sdk::generate_image(&endpoint, "two circles")
        .await
        .expect_err("two images is a caller mistake");
    let message = format!("{error:?}");
    assert!(
        message.contains("generate_many"),
        "the error must name the entry point that returns all of them: {message}"
    );
}

/// An OpenRouter endpoint without an explicit key must resolve the OpenRouter
/// credential, not OpenAI's.
///
/// `ImageEndpoint::new` mapped every OpenAI-shaped API onto the `openai`
/// provider, so an OpenRouter endpoint read `OPENAI_API_KEY` and silently
/// ignored `OPENROUTER_API_KEY`.
#[test]
fn image_endpoint_provider_follows_the_wire_api() {
    for (api, provider) in [
        (ImageApi::OpenAiImages, "openai"),
        (ImageApi::GoogleImagen, "google"),
        (ImageApi::OpenRouterChatImages, "openrouter"),
        (ImageApi::OpenRouterImages, "openrouter"),
    ] {
        let endpoint = pir::sdk::ImageEndpoint::new("https://x.test/v1", api, "m");
        assert_eq!(
            endpoint.provider,
            provider,
            "{} must resolve the {provider} credential",
            api.wire_name()
        );
        assert_eq!(endpoint.to_image_model().expect("model").provider, provider);
    }
}

/// The shipped presets carry the documented provider/model/base URL.
#[test]
fn image_endpoint_presets_are_the_documented_defaults() {
    let openai = pir::sdk::ImageEndpoint::openai();
    assert_eq!(openai.base_url, pir::sdk::OPENAI_IMAGE_BASE_URL);
    assert_eq!(openai.model_id, pir::sdk::OPENAI_IMAGE_MODEL);
    assert_eq!(openai.api, ImageApi::OpenAiImages);
    assert_eq!(openai.provider, "openai");

    let google = pir::sdk::ImageEndpoint::google();
    assert_eq!(google.base_url, pir::sdk::GOOGLE_IMAGE_BASE_URL);
    assert_eq!(google.model_id, pir::sdk::GOOGLE_IMAGE_MODEL);
    assert_eq!(google.api, ImageApi::GoogleImagen);
    assert_eq!(google.provider, "google");
}

/// The output extension follows the returned MIME type.
///
/// The example used to hard-code `.png`, which wrote a JPEG payload into a file
/// named `.png`.
#[test]
fn generated_image_extension_follows_the_mime_type() {
    for (mime, extension) in [
        ("image/png", "png"),
        ("image/jpeg", "jpg"),
        ("image/jpeg; charset=binary", "jpg"),
        ("IMAGE/WEBP", "webp"),
        ("image/gif", "gif"),
        // Unknown and non-image types still yield a usable name.
        ("application/octet-stream", "png"),
        ("", "png"),
    ] {
        assert_eq!(
            pir::sdk::extension_for_generated_image(mime),
            extension,
            "mime {mime:?}"
        );
    }
}

/// M78: a provider that returns SEVERAL remote links must yield every image.
///
/// `generate_images_collect` used `find_map` (one URL) and wrapped it in a
/// single-element vec, so a batch response with two links returned exactly one
/// downloaded image — the plural entry point silently dropped the rest.
#[tokio::test]
async fn generate_many_downloads_every_remote_link() {
    let base = spawn_two_remote_links_server().await;
    let endpoint = pir::sdk::ImageEndpoint::new(
        format!("{base}/v1"),
        pir::sdk::ImageApi::OpenAiImages,
        "image-model",
    )
    .with_api_key("test-key");
    let images = pir::sdk::generate_many(&endpoint, "two links", 2)
        .await
        .expect("both links download");
    assert_eq!(images.len(), 2, "every remote link must become an image");
    assert_eq!(images[0].bytes, b"\x89PNG\r\n\x1a\nAAA");
    assert_eq!(images[1].bytes, b"\x89PNG\r\n\x1a\nBBB");
    assert_eq!(images[0].mime_type, "image/png");
    assert_eq!(images[1].mime_type, "image/png");
}

/// An absurd caller-supplied `timeout_ms` (an SDK endpoint can carry any
/// `u64`) must surface as a validation error before any request is attempted.
///
/// The bound lives in `request_client` — the single choke point every image
/// and classifier call passes through — so an oversized timeout never even
/// reaches `poll_image_task`. (The poll deadline's own `checked_add` remains a
/// platform-side backstop; `Duration::from_millis` saturates rather than
/// failing, which is exactly why the bound cannot rely on it.)
#[test]
fn an_overflowing_image_poll_timeout_is_a_validation_error() {
    for timeout_ms in [u64::MAX, u64::MAX / 2, 24 * 60 * 60 * 1_000 + 1] {
        let error = match pir::ai::images::request_client(Some(timeout_ms), None, None) {
            Ok(_) => panic!("timeout {timeout_ms} must be rejected"),
            Err(error) => error,
        };
        let message = error.user_message();
        assert!(
            message.contains("exceeds the") && message.contains("ms limit"),
            "the oversized timeout names its bound: {message}"
        );
    }
}

/// The bound is enforced at the shared `request_client` choke point, so every
/// image/classifier entry (generation, polling, media download, `classify`)
/// rejects an absurd timeout before it builds any deadline.
#[tokio::test]
async fn request_client_rejects_a_timeout_above_the_bound() {
    use pir::ai::images::{request_client, MAX_IMAGE_TIMEOUT_MS};
    // At the bound: accepted.
    assert!(request_client(Some(MAX_IMAGE_TIMEOUT_MS), None, None).is_ok());
    // Above it: a validation error, not a saturated Duration.
    let error = match request_client(Some(MAX_IMAGE_TIMEOUT_MS + 1), None, None) {
        Ok(_) => panic!("above the bound must be rejected"),
        Err(error) => error,
    };
    assert!(error.user_message().contains("exceeds the"), "{error}");
    assert!(
        request_client(Some(u64::MAX), None, None).is_err(),
        "u64::MAX must not become an effectively infinite deadline"
    );
    // No timeout is still fine (the transport default applies).
    assert!(request_client(None, None, None).is_ok());
}

/// Image and classifier requests are billable/creating POSTs, so the DEFAULT
/// retry count must be zero.
///
/// `ProviderRequestConfig::default()` carries the provider client's
/// `DEFAULT_PROVIDER_MAX_RETRIES = 2`, and the image call sites pass
/// `options.max_retries == None` unless the caller overrides it. Inheriting
/// that default resubmitted a generation up to three times after a 503 or a
/// dropped connection — the exact opposite of the "no automatic retries"
/// contract documented at the generation call site.
#[test]
fn image_requests_default_to_no_automatic_retries() {
    use pir::ai::images::{request_config, IMAGE_DEFAULT_MAX_RETRIES};

    assert_eq!(IMAGE_DEFAULT_MAX_RETRIES, 0);
    // No caller preference: zero retries, not the provider client's two.
    assert_eq!(request_config(None, None, None).max_retries, 0);
    // An explicit preference still wins in both directions.
    assert_eq!(request_config(None, Some(3), None).max_retries, 3);
    assert_eq!(request_config(Some(1_000), Some(0), None).max_retries, 0);
    // The timeout override keeps its own meaning alongside the retry default.
    assert_eq!(
        request_config(Some(1_234), None, None).timeout,
        std::time::Duration::from_millis(1_234)
    );
}

/// The bound itself is a shared, testable contract.
#[test]
fn the_image_timeout_bound_rejects_only_values_above_one_day() {
    use pir::ai::images::{validate_image_timeout, MAX_IMAGE_TIMEOUT_MS};
    assert_eq!(
        validate_image_timeout(MAX_IMAGE_TIMEOUT_MS),
        Ok(MAX_IMAGE_TIMEOUT_MS)
    );
    assert_eq!(validate_image_timeout(0), Ok(0));
    let error = validate_image_timeout(MAX_IMAGE_TIMEOUT_MS + 1).expect_err("above the bound");
    assert!(error.contains("exceeds the"), "{error}");
    assert!(
        validate_image_timeout(u64::MAX).is_err(),
        "u64::MAX is rejected"
    );
}

/// The image/classifier credential path and the provider registry must read
/// ONE table: `google-vertex` resolves `GOOGLE_CLOUD_API_KEY` (not the Gemini
/// keys), and every provider `all()` lists answers `for_provider`.
#[test]
fn the_image_credential_table_matches_the_provider_registry() {
    assert_eq!(
        pir::ai::auth::env_api_keys::for_provider("google-vertex"),
        &["GOOGLE_CLOUD_API_KEY"],
        "google-vertex must not fall back to the Gemini keys"
    );
    for (provider, keys) in pir::ai::auth::env_api_keys::all() {
        assert_eq!(
            pir::ai::auth::env_api_keys::for_provider(provider),
            keys,
            "for_provider({provider}) must agree with all()"
        );
    }
    assert!(
        pir::ai::auth::env_api_keys::for_provider("not-a-provider").is_empty(),
        "an unknown provider has no env keys"
    );
}

/// An OAuth-only credential must resolve for image models.
///
/// `resolve_image_api_key` read only the API-key shape through
/// `resolve_provider_auth`, which maps a non-`ApiKey` credential to `None`. So a
/// provider whose `auth.json` entry is an OAuth token (exactly what
/// `pir auth login openrouter` writes) resolved to no credential at all and every
/// image request failed with "No API key for provider" — while `docs/providers.md`
/// promises "stored OAuth before a stored API key" for every request and the
/// function's own doc comment says "API key or OAuth token".
#[tokio::test]
async fn an_oauth_only_credential_authenticates_an_image_request() {
    use pir::ai::auth::{FileAuthStorage, OAuthCredential, StoredCredential};

    let agent_dir = std::env::temp_dir().join(format!(
        "pir-image-oauth-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let storage = std::sync::Arc::new(FileAuthStorage::in_agent_dir(&agent_dir));

    // A far-future expiry keeps the refresh path out of the test: the credential
    // is already valid, so `resolve_oauth_credential` returns it untouched.
    let expires = 4_000_000_000_000i64;
    storage
        .store(
            "openrouter",
            StoredCredential::OAuth(OAuthCredential::new(
                "oauth-access-token",
                "refresh",
                expires,
            )),
        )
        .expect("store oauth credential");

    let model = image_model("http://127.0.0.1:1", vec![OutputModality::Image]);
    let resolved = images::resolve_image_api_key_for_test(
        &model,
        &pir::ai::types::ImagesRequestOptions::default(),
        storage.clone(),
    )
    .await;

    assert_eq!(
        resolved.as_deref(),
        Some("oauth-access-token"),
        "the stored OAuth access token must be the resolved image credential"
    );

    let _ = std::fs::remove_dir_all(&agent_dir);
}

/// The request's `agent_dir` selects the credential store for both image and
/// classifier requests. The classifier previously resolved env only, so a
/// stored (or OAuth) credential was invisible; the image path always read the
/// process default store.
#[tokio::test]
async fn request_agent_dir_supplies_image_and_classifier_credentials() {
    use pir::ai::auth::{FileAuthStorage, StoredCredential};
    use pir::ai::types::{ApiKeyCredential, ClassifierRequestOptions};

    let agent_dir = std::env::temp_dir().join(format!(
        "pir-agent-dir-auth-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let storage = FileAuthStorage::in_agent_dir(&agent_dir);
    storage
        .store(
            "openrouter",
            StoredCredential::ApiKey(ApiKeyCredential::new(Some("image-agent-key".into()))),
        )
        .expect("store image credential");
    storage
        .store(
            "agent-dir-scope",
            StoredCredential::ApiKey(ApiKeyCredential::new(Some("classifier-agent-key".into()))),
        )
        .expect("store classifier credential");

    // Image: the request options carry the directory and no explicit key.
    let image = image_model("https://127.0.0.1:1", vec![OutputModality::Image]);
    let image_options = ImagesRequestOptions {
        agent_dir: Some(agent_dir.clone()),
        ..Default::default()
    };
    assert_eq!(
        images::resolve_image_api_key(&image, &image_options)
            .await
            .as_deref(),
        Some("image-agent-key"),
        "the image request reads the agent dir's auth.json"
    );

    // Classifier: the same directory authenticates a real request. The model
    // advertises a provider id with no env key, so only the stored credential
    // can produce a key; the local canned server proves the request was sent
    // instead of the old env-only lookup's "No API key for provider".
    let (base_url, requests) =
        spawn_json_server(r#"{"answers":{"approved":{"type":"noul","noul":0.7}}}"#).await;
    let mut model = classifier_model(&base_url, ClassifierApi::TypesafeSystemOne);
    model.provider = "agent-dir-scope".into();
    let result = classify::classify_with(
        &model,
        &context_with(vec![bool_question()]),
        &ClassifierRequestOptions {
            agent_dir: Some(agent_dir.clone()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        result.stop_reason,
        ClassifierStopReason::Stop,
        "classifier error: {:?}",
        result.error_message
    );
    assert!(
        !requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty(),
        "the stored classifier credential must authorize the request"
    );

    let _ = std::fs::remove_dir_all(&agent_dir);
}
