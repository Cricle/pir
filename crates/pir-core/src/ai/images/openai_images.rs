//! OpenAI Images API adapter (upstream has no equivalent — pir adds the
//! native endpoint beside the two OpenRouter surfaces).
//!
//! Two request shapes share one response parser:
//!
//! - `POST {baseUrl}/images/generations` — text-to-image, JSON body.
//! - `POST {baseUrl}/images/edits` — image-to-image / inpainting, multipart so
//!   the reference bytes and optional mask travel as file parts.
//!
//! **Async adaptation.** OpenAI itself answers synchronously, but a large class
//! of OpenAI-shaped gateways (third-party resellers of the GPT-Image models)
//! rejects a synchronous submit with "this model requires async submission" and
//! expects `{"async": true, "response_format": "url"}` followed by polling
//! `GET {baseUrl}/images/generations/{task_id}`. Rather than require a separate
//! plan for those gateways, the adapter submits synchronously first and only
//! re-submits asynchronously when the gateway's own error says so. The retry is
//! safe because such a rejection means the request was never accepted — a
//! *successful* submit is never repeated, so a sprite is billed once.

use std::collections::BTreeMap;

use serde_json::{json, Value as JsonValue};

use crate::ai::transport::{ProviderRequestClient, StreamingRequest};
use pir_ai_types::error::{AiError, AiResult};
use pir_ai_types::{
    ImageModel, ImagesContent, ImagesContext, ImagesRequestOptions, ImagesStopReason, Usage,
};

use super::{error_result, price_usage, unix_millis, AssistantImages};

/// Which surface of the Images API a request targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiImagesSurface {
    /// `POST /images/generations`: text prompt only.
    Generations,
    /// `POST /images/edits`: prompt plus at least one input image.
    Edits,
}

impl OpenAiImagesSurface {
    /// Pick the surface from the context: an input image means an edit.
    ///
    /// An edit request without a reference image is a request the API cannot
    /// serve, so the caller gets a generation instead — the alternative would
    /// be a guaranteed provider error.
    pub fn for_context(context: &ImagesContext) -> Self {
        if context
            .input
            .iter()
            .any(|block| matches!(block, ImagesContent::Image { .. }))
        {
            Self::Edits
        } else {
            Self::Generations
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Generations => "images/generations",
            Self::Edits => "images/edits",
        }
    }
}

/// The prompt an Images request sends: every text block joined by a blank line.
///
/// A `negative_prompt` option has no dedicated field on this API, so it is
/// appended as an explicit instruction — dropping it silently would make the
/// option a lie.
pub fn openai_images_prompt(context: &ImagesContext, options: &ImagesRequestOptions) -> String {
    let mut prompt = context
        .input
        .iter()
        .filter_map(|block| match block {
            ImagesContent::Text { text } => Some(text.trim()),
            ImagesContent::Image { .. } => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if let Some(negative) = options
        .negative_prompt
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str("Avoid: ");
        prompt.push_str(negative);
    }
    prompt
}

/// The size string for a request: an explicit `size` wins, else
/// `width`x`height`, else `None` (the provider's default).
pub fn openai_images_size(options: &ImagesRequestOptions) -> Option<String> {
    if let Some(size) = options
        .size
        .as_deref()
        .map(str::trim)
        .filter(|size| !size.is_empty())
    {
        return Some(size.to_owned());
    }
    match (options.width, options.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some(format!("{width}x{height}")),
        _ => None,
    }
}

/// Build the JSON body of a `images/generations` request. Pure, so tests assert
/// the wire shape without a network.
///
/// `asynchronous` switches the body to the gateway's task-submission shape.
pub fn build_openai_generations_body(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    asynchronous: bool,
) -> AiResult<JsonValue> {
    let prompt = openai_images_prompt(context, options);
    if prompt.is_empty() {
        return Err(AiError::NonRetryable(
            "Image generation request requires a text prompt".to_owned(),
        ));
    }
    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), JsonValue::String(model.id.clone()));
    body.insert("prompt".to_owned(), JsonValue::String(prompt));
    body.insert("n".to_owned(), json!(options.n.unwrap_or(1).max(1)));
    if let Some(size) = openai_images_size(options) {
        body.insert("size".to_owned(), JsonValue::String(size));
    }
    if let Some(quality) = options.quality.as_deref().filter(|q| !q.is_empty()) {
        body.insert("quality".to_owned(), JsonValue::String(quality.to_owned()));
    }
    if let Some(background) = options.background.as_deref().filter(|b| !b.is_empty()) {
        body.insert(
            "background".to_owned(),
            JsonValue::String(background.to_owned()),
        );
    }
    if let Some(format) = options.output_format.as_deref().filter(|f| !f.is_empty()) {
        body.insert(
            "output_format".to_owned(),
            JsonValue::String(format.to_owned()),
        );
    }
    if asynchronous {
        // These gateways accept only `url` together with `async`; asking for
        // base64 makes them reject the submit outright.
        body.insert("async".to_owned(), JsonValue::Bool(true));
        body.insert(
            "response_format".to_owned(),
            JsonValue::String("url".to_owned()),
        );
    }
    Ok(JsonValue::Object(body))
}

/// One multipart form part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartPart {
    pub name: String,
    /// `Some(filename)` marks a file part; `None` a plain field.
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

/// Build the `images/edits` multipart body plus its `Content-Type` header value.
///
/// Hand-rolled rather than `reqwest::multipart` because the transport takes raw
/// bytes: assembling the body here keeps the retry/cancellation semantics of
/// `ProviderRequestClient` identical to the JSON path, instead of adding a
/// second transport shape for one endpoint.
pub fn build_openai_edits_multipart(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    boundary: &str,
) -> AiResult<(Vec<u8>, Vec<MultipartPart>)> {
    let prompt = openai_images_prompt(context, options);
    if prompt.is_empty() {
        return Err(AiError::NonRetryable(
            "Image edit request requires a text prompt".to_owned(),
        ));
    }
    let images: Vec<&ImagesContent> = context
        .input
        .iter()
        .filter(|block| matches!(block, ImagesContent::Image { .. }))
        .collect();
    if images.is_empty() {
        return Err(AiError::NonRetryable(
            "Image edit request requires at least one input image".to_owned(),
        ));
    }
    let mut parts = Vec::new();
    for (index, block) in images.iter().enumerate() {
        let ImagesContent::Image { data, mime_type } = block else {
            continue;
        };
        let bytes =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data.as_bytes())
                .map_err(|error| {
                    AiError::NonRetryable(format!(
                        "input image {index} is not valid base64: {error}"
                    ))
                })?;
        parts.push(MultipartPart {
            name: "image[]".to_owned(),
            filename: Some(format!("image_{index}.{}", extension_for_mime(mime_type))),
            content_type: Some(mime_type.clone()),
            data: bytes,
        });
    }
    parts.push(MultipartPart {
        name: "model".to_owned(),
        filename: None,
        content_type: None,
        data: model.id.clone().into_bytes(),
    });
    parts.push(MultipartPart {
        name: "prompt".to_owned(),
        filename: None,
        content_type: None,
        data: prompt.into_bytes(),
    });
    parts.push(MultipartPart {
        name: "n".to_owned(),
        filename: None,
        content_type: None,
        data: options.n.unwrap_or(1).max(1).to_string().into_bytes(),
    });
    if let Some(size) = openai_images_size(options) {
        parts.push(MultipartPart {
            name: "size".to_owned(),
            filename: None,
            content_type: None,
            data: size.into_bytes(),
        });
    }
    let body = encode_multipart(&parts, boundary);
    Ok((body, parts))
}

/// Serialize parts into an RFC 7578 multipart body.
pub fn encode_multipart(parts: &[MultipartPart], boundary: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"");
        body.extend_from_slice(part.name.as_bytes());
        body.extend_from_slice(b"\"");
        if let Some(filename) = &part.filename {
            body.extend_from_slice(b"; filename=\"");
            body.extend_from_slice(filename.as_bytes());
            body.extend_from_slice(b"\"");
        }
        body.extend_from_slice(b"\r\n");
        if let Some(content_type) = &part.content_type {
            body.extend_from_slice(b"Content-Type: ");
            body.extend_from_slice(content_type.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&part.data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    body
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// A URL with its query string removed, for error messages.
///
/// The adapter itself never puts the key in a URL, but the base URL comes from
/// the caller and a gateway may be configured as `…?key=…`. An error message is
/// the one place that text is copied into logs and bug reports, so the query is
/// dropped rather than trusted to be harmless.
fn redact_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Parse an Images API response into content blocks.
///
/// Accepts the synchronous shape (`data[i].b64_json` or `data[i].url`) and the
/// completed-task shape (identical `data`, wrapped in a task envelope the
/// caller has already unwrapped).
pub fn parse_openai_images_response(
    body: &JsonValue,
) -> AiResult<(Vec<ImagesContent>, Option<String>, Option<Usage>)> {
    if let Some(error) = body.get("error") {
        if !error.is_null() {
            let message = error
                .get("message")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Provider error: {error}"));
            return Err(AiError::NonRetryable(message));
        }
    }
    let response_id =
        body.get("id")
            .or_else(|| body.get("created"))
            .and_then(|value| match value {
                JsonValue::String(text) => Some(text.clone()),
                JsonValue::Number(number) => Some(number.to_string()),
                _ => None,
            });
    let usage = body.get("usage").and_then(parse_openai_usage);
    let mut output = Vec::new();
    if let Some(items) = body.get("data").and_then(JsonValue::as_array) {
        for item in items {
            let mime_type = item
                .get("mime_type")
                .or_else(|| item.get("media_type"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            // `url` first: that is what the async gateways return, and a `url`
            // item has no inline bytes to fall back on.
            if let Some(url) = item.get("url").and_then(JsonValue::as_str) {
                if let Some((inline_mime, data)) = parse_data_url(url) {
                    output.push(ImagesContent::Image {
                        data,
                        mime_type: inline_mime,
                    });
                    continue;
                }
                if url.starts_with("http://") || url.starts_with("https://") {
                    output.push(ImagesContent::Text {
                        // A remote link cannot be represented as inline bytes;
                        // carry it as text so the caller can fetch it rather
                        // than losing the image silently.
                        text: url.to_owned(),
                    });
                    continue;
                }
            }
            if let Some(raw) = item.get("b64_json").and_then(JsonValue::as_str) {
                if raw.is_empty() {
                    continue;
                }
                if let Some((inline_mime, data)) = parse_data_url(raw) {
                    output.push(ImagesContent::Image {
                        data,
                        mime_type: inline_mime,
                    });
                    continue;
                }
                let mime = mime_type.unwrap_or_else(|| "image/png".to_owned());
                output.push(ImagesContent::Image {
                    data: raw.to_owned(),
                    mime_type: mime,
                });
            }
        }
    }
    // A rewritten prompt is useful diagnostics for prompt engineering; keep it
    // as a text block only when no image came back, so the common path stays a
    // pure image list.
    if output.is_empty() {
        if let Some(revised) = body
            .get("data")
            .and_then(JsonValue::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("revised_prompt"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Err(AiError::NonRetryable(format!(
                "Provider returned no image (revised prompt only): {revised}"
            )));
        }
        return Err(AiError::NonRetryable(
            "Provider returned no inline image data".to_owned(),
        ));
    }
    Ok((output, response_id, usage))
}

fn parse_openai_usage(raw: &JsonValue) -> Option<Usage> {
    if !raw.is_object() {
        return None;
    }
    let input = raw
        .get("input_tokens")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let output = raw
        .get("output_tokens")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let total = raw
        .get("total_tokens")
        .and_then(JsonValue::as_u64)
        .unwrap_or(input.saturating_add(output));
    Some(Usage {
        input,
        output,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: None,
        reasoning: None,
        total_tokens: total,
        cost: Default::default(),
    })
}

/// Split a `data:<mime>;base64,<data>` URL.
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    if data.is_empty() || meta.is_empty() {
        return None;
    }
    Some((meta.to_owned(), data.to_owned()))
}

/// Whether a gateway error means "resubmit as an asynchronous task".
///
/// The check is textual because these gateways surface it as a 4xx/5xx message
/// rather than a machine-readable code. Both the English and the Chinese
/// phrasings in the wild are matched; a miss simply means the original error is
/// returned unchanged, so this can only ever under-adapt.
pub fn wants_async_submission(status: u16, body: &str) -> bool {
    let lowered = body.to_ascii_lowercase();
    let says_async = lowered.contains("asynchronous")
        || lowered.contains("async submission")
        || lowered.contains("requires async")
        || body.contains("异步");
    if !says_async {
        return false;
    }
    // A 5xx or 4xx transport rejection. A 2xx body is never reinterpreted.
    !(200..300).contains(&status)
}

/// Poll an asynchronous image task until it settles.
///
/// `status` values in the wild are `processing` / `pending` / `running` while
/// in flight and `completed` / `succeeded` / `failed` / `error` when settled;
/// an unknown status is treated as "still working" so a gateway with extra
/// states cannot make the poll return a half-finished task.
pub async fn poll_image_task(
    client: &ProviderRequestClient,
    base_url: &str,
    task_id: &str,
    api_key: &str,
    timeout_ms: u64,
    interval_ms: u64,
) -> AiResult<JsonValue> {
    let url = format!(
        "{}/images/generations/{task_id}",
        base_url.trim_end_matches('/')
    );
    let mut headers = BTreeMap::new();
    pir_ai_types::insert_header(&mut headers, "authorization", format!("Bearer {api_key}"));
    // The caller-supplied `timeout_ms` is already bounded by
    // `request_client` (the single choke point every image request passes
    // through); `checked_add` is the platform-side backstop for an `Instant`
    // whose addition itself overflows.
    let Some(deadline) =
        std::time::Instant::now().checked_add(std::time::Duration::from_millis(timeout_ms))
    else {
        return Err(AiError::NonRetryable(
            super::image_timeout_validation_error(timeout_ms),
        ));
    };
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let mut last_status = String::new();
    loop {
        let mut received = Vec::new();
        let mut on_chunk = |chunk: &[u8]| {
            received.extend_from_slice(chunk);
            Ok(())
        };
        let request = StreamingRequest::new(reqwest::Method::GET, &url, &headers, None, &no_hooks);
        match client
            .request_streaming(request, Vec::new(), &mut on_chunk)
            .await
        {
            Ok((status, _)) => {
                if (200..300).contains(&status) {
                    let value: JsonValue = serde_json::from_slice(&received).map_err(|error| {
                        AiError::Retryable(format!(
                            "image task {task_id} returned unreadable JSON: {error}"
                        ))
                    })?;
                    match value.get("status").and_then(JsonValue::as_str) {
                        Some("completed") | Some("succeeded") => return Ok(value),
                        Some("failed") | Some("error") => {
                            let detail = value
                                .get("error")
                                .and_then(|error| error.get("message").or(Some(error)))
                                .and_then(JsonValue::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| value.to_string().chars().take(240).collect());
                            return Err(AiError::NonRetryable(format!(
                                "image task {task_id} failed: {detail}"
                            )));
                        }
                        Some(other) => last_status = other.to_owned(),
                        None => last_status = "unknown".to_owned(),
                    }
                }
            }
            Err(error) => {
                if matches!(error, AiError::Aborted) {
                    return Err(error);
                }
                last_status = error.user_message();
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(AiError::Retryable(format!(
                "image task {task_id} did not finish within {}s (last status: {last_status})",
                timeout_ms / 1000
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(interval_ms.max(250))).await;
    }
}

/// Submit one OpenAI Images request, adapting to an async-only gateway.
///
/// Returns the payload that carries the images: the synchronous response body
/// when the gateway answered directly, or the completed task envelope when it
/// required asynchronous submission.
async fn submit_openai_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> AiResult<JsonValue> {
    let base = model.base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(AiError::UnknownProvider(format!(
            "image model {}/{model_id} has no base URL",
            model.provider,
            model_id = model.id
        )));
    }
    let surface = OpenAiImagesSurface::for_context(context);
    let url = format!("{base}/{}", surface.path());
    let mut headers = BTreeMap::new();
    pir_ai_types::insert_header(&mut headers, "content-type", "application/json".to_owned());
    for (name, value) in model.headers.clone().unwrap_or_default() {
        pir_ai_types::insert_header(&mut headers, &name, value);
    }
    for (name, value) in &options.headers {
        pir_ai_types::insert_header(&mut headers, name, value.clone());
    }
    let client = super::request_client(
        options.timeout_ms,
        options.max_retries,
        options.max_retry_delay_ms,
    )?;
    let timeout = options.timeout_ms.unwrap_or(super::OPENAI_POLL_TIMEOUT_MS);

    // Synchronous attempt first: correct for OpenAI itself and for every
    // gateway that serves these models inline.
    if surface == OpenAiImagesSurface::Generations {
        let body = build_openai_generations_body(model, context, options, false)?;
        let attempt = post_json(&client, &url, &headers, &body, signal).await;
        match attempt {
            Ok(payload) => return Ok(payload),
            Err(SubmitFailure { status, body }) if wants_async_submission(status, &body) => {
                // The gateway refused to accept a synchronous submit; retry as a
                // task. Nothing was billed, so this cannot double-charge.
                return submit_as_task(model, context, options, base, &client, timeout, signal)
                    .await;
            }
            Err(SubmitFailure { body, .. }) => return Err(AiError::NonRetryable(body)),
        }
    }

    // Edits are multipart and are never async on the gateways that support them.
    match post_multipart(&client, &url, &headers, model, context, options, signal).await {
        Ok(payload) => Ok(payload),
        Err(body) => Err(AiError::NonRetryable(body)),
    }
}

/// Re-submit as an asynchronous generation task and wait for its result.
///
/// The prompt and every generation knob come from the same context and options
/// as the rejected synchronous attempt, so the retried request draws exactly
/// what was asked for.
async fn submit_as_task(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    base: &str,
    client: &ProviderRequestClient,
    timeout_ms: u64,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> AiResult<JsonValue> {
    let url = format!("{}/images/generations", base.trim_end_matches('/'));
    let body = build_openai_generations_body(model, context, options, true)?;
    let mut headers = BTreeMap::new();
    pir_ai_types::insert_header(&mut headers, "content-type", "application/json".to_owned());
    for (name, value) in model.headers.clone().unwrap_or_default() {
        pir_ai_types::insert_header(&mut headers, &name, value);
    }
    for (name, value) in &options.headers {
        pir_ai_types::insert_header(&mut headers, name, value.clone());
    }
    let submitted = post_json(client, &url, &headers, &body, signal).await;
    let task_id = match submitted {
        // An async-shaped request answered inline: the gateway ignored `async`
        // and returned the image; nothing left to poll.
        Ok(payload) => return Ok(payload),
        Err(SubmitFailure { status, body }) => {
            if let Some(task_id) = body.strip_prefix("task:") {
                task_id.to_owned()
            } else {
                return Err(AiError::NonRetryable(format!(
                    "async submit to {} failed (HTTP {status}): {body}",
                    redact_query(&url)
                )));
            }
        }
    };
    let api_key = options
        .headers
        .iter()
        // Header names are case-insensitive, and a caller (or a catalog header
        // block) may spell it `Authorization`. A case-sensitive lookup here would
        // find no key and poll without one, turning a completed task into a 401.
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .trim()
        .to_owned();
    poll_image_task(
        client,
        base,
        &task_id,
        &api_key,
        timeout_ms,
        super::OPENAI_POLL_INTERVAL_MS,
    )
    .await
}

struct SubmitFailure {
    status: u16,
    body: String,
}

async fn post_json(
    client: &ProviderRequestClient,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &JsonValue,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> Result<JsonValue, SubmitFailure> {
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let mut received = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        received.extend_from_slice(chunk);
        Ok(())
    };
    let request = StreamingRequest::new(reqwest::Method::POST, url, headers, signal, &no_hooks);
    match client
        .request_streaming(
            request,
            serde_json::to_vec(body).unwrap_or_default(),
            &mut on_chunk,
        )
        .await
    {
        Ok((status, _)) => parse_submit_body(status, &received),
        Err(error) => Err(SubmitFailure {
            status: 0,
            body: error.user_message(),
        }),
    }
}

async fn post_multipart(
    client: &ProviderRequestClient,
    url: &str,
    headers: &BTreeMap<String, String>,
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> Result<JsonValue, String> {
    let boundary = format!("----piragent{}", unix_millis());
    let (body, _parts) = build_openai_edits_multipart(model, context, options, &boundary)
        .map_err(|error| error.user_message())?;
    let mut headers = headers.clone();
    headers.remove("content-type");
    headers.insert(
        "content-type".to_owned(),
        format!("multipart/form-data; boundary={boundary}"),
    );
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let mut received = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        received.extend_from_slice(chunk);
        Ok(())
    };
    let request = StreamingRequest::new(reqwest::Method::POST, url, &headers, signal, &no_hooks);
    match client.request_streaming(request, body, &mut on_chunk).await {
        Ok((status, _)) => parse_submit_body(status, &received).map_err(|failure| failure.body),
        Err(error) => Err(error.user_message()),
    }
}

fn parse_submit_body(status: u16, received: &[u8]) -> Result<JsonValue, SubmitFailure> {
    let text = String::from_utf8_lossy(received).to_string();
    if !(200..300).contains(&status) {
        return Err(SubmitFailure { status, body: text });
    }
    let value: JsonValue = serde_json::from_slice(received).map_err(|error| SubmitFailure {
        status,
        body: format!(
            "unreadable response: {error}: {}",
            text.chars().take(200).collect::<String>()
        ),
    })?;
    // An accepted task answers with `task_id` / `id` and no `data`.
    if value.get("data").is_none() {
        if let Some(task_id) = value
            .get("task_id")
            .or_else(|| value.get("id"))
            .and_then(JsonValue::as_str)
        {
            return Err(SubmitFailure {
                status,
                body: format!("task:{task_id}"),
            });
        }
    }
    Ok(value)
}

/// One OpenAI Images generation, end to end.
pub async fn generate_openai_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> AssistantImages {
    let mut result = AssistantImages {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: ImagesStopReason::Stop,
        error_message: None,
        timestamp: unix_millis(),
    };
    let Some(api_key) = super::resolve_image_api_key(model, options).await else {
        return error_result(
            &mut result,
            super::options_aborted(signal),
            format!("No API key for provider: {}", model.provider),
        );
    };
    // Key resolution lives in the shared helper; the request builders take the
    // key through headers so both surfaces stay pure.
    let mut options = options.clone();
    options.headers.insert(
        "authorization".to_owned(),
        format!("Bearer {}", api_key.trim()),
    );
    match submit_openai_images(model, context, &options, signal).await {
        Ok(payload) => match parse_openai_images_response(&payload) {
            Ok((output, response_id, mut usage)) => {
                result.output = output;
                result.response_id = response_id;
                if let Some(usage) = usage.as_mut() {
                    price_usage(usage, model.cost.rates.input, model.cost.rates.output);
                }
                result.usage = usage;
                result
            }
            Err(error) => error_result(
                &mut result,
                super::error_is_abort(&error, signal),
                error.user_message(),
            ),
        },
        Err(error) => error_result(
            &mut result,
            super::error_is_abort(&error, signal),
            error.user_message(),
        ),
    }
}
