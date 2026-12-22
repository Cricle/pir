//! Google Imagen adapter (`POST /models/{model}:predict` and the
//! long-running `:predictLongRunning` + `:fetchPredictOperation` pair).
//!
//! Imagen is not OpenAI-shaped: the prompt and the negative prompt are
//! `instances[]` entries, the size knobs are an `aspectRatio` enum (there is no
//! arbitrary width/height), and the key rides `x-goog-api-key` rather than an
//! `Authorization` header.
//!
//! Two surfaces exist and both are implemented:
//!
//! - **`:predict`** — synchronous, used by the Imagen image models.
//! - **`:predictLongRunning`** — returns an operation name that is polled on
//!   `:fetchPredictOperation` until `done`, used by the video / batch models.
//!
//! The adapter picks `:predict` unless the model asks for the long-running form
//! (a `-long-running` id convention or an explicit `long_running` header), so a
//! caller never has to know which surface its model uses.

use std::collections::BTreeMap;

use serde_json::{json, Value as JsonValue};

use crate::ai::transport::{ProviderRequestClient, StreamingRequest};
use pir_ai_types::error::{AiError, AiResult};
use pir_ai_types::{
    ImageModel, ImagesContent, ImagesContext, ImagesRequestOptions, ImagesStopReason, Usage,
};

use super::{error_result, price_usage, unix_millis, AssistantImages};

/// Aspect ratios Imagen accepts, with their width/height value.
const ASPECT_RATIOS: &[(&str, f64)] = &[
    ("1:1", 1.0),
    ("4:3", 4.0 / 3.0),
    ("3:4", 3.0 / 4.0),
    ("16:9", 16.0 / 9.0),
    ("9:16", 9.0 / 16.0),
];

/// Map a pixel size onto the nearest ratio Imagen supports.
///
/// Imagen cannot honour an arbitrary width/height, so a caller asking for
/// 1024x1024 gets `1:1` and the provider decides the exact pixels. Returning the
/// nearest ratio (instead of rejecting) keeps one code path working across
/// providers whose only difference is how size is expressed.
pub fn nearest_aspect_ratio(width: Option<u32>, height: Option<u32>) -> &'static str {
    let (Some(width), Some(height)) = (width, height) else {
        return "1:1";
    };
    if width == 0 || height == 0 {
        return "1:1";
    }
    let target = width as f64 / height as f64;
    ASPECT_RATIOS
        .iter()
        .min_by(|(_, a), (_, b)| {
            let da = (a - target).abs();
            let db = (b - target).abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(label, _)| *label)
        .unwrap_or("1:1")
}

/// An explicit `size` (`"1024x1024"`) maps to a ratio too; anything else falls
/// back to `width`/`height`, then `1:1`.
fn aspect_ratio_for(options: &ImagesRequestOptions) -> &'static str {
    if let Some(size) = options
        .size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((width, height)) = size.split_once('x') {
            if let (Ok(width), Ok(height)) =
                (width.trim().parse::<u32>(), height.trim().parse::<u32>())
            {
                return nearest_aspect_ratio(Some(width), Some(height));
            }
        }
    }
    nearest_aspect_ratio(options.width, options.height)
}

/// Whether this model needs the long-running surface.
///
/// Imagen's image models answer `:predict`; the video / batch models answer
/// `:predictLongRunning`. The id convention is the only signal a catalog entry
/// carries, so a model whose id says so (or a caller that sets the
/// `long-running` header) gets the operation path.
pub fn uses_long_running(model: &ImageModel, options: &ImagesRequestOptions) -> bool {
    if options
        .headers
        .get("x-pir-long-running")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    let id = model.id.to_ascii_lowercase();
    id.contains("veo") || id.contains("long-running") || id.contains("video")
}

/// Build the `:predict` request. Pure, so tests assert the wire shape offline.
pub fn build_imagen_predict_request(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
) -> AiResult<(String, BTreeMap<String, String>, JsonValue)> {
    let base = imagen_base(model)?;
    let url = format!("{base}/models/{}:predict", model.id.trim());
    let mut headers = imagen_headers(model, options);
    pir_ai_types::insert_header(&mut headers, "content-type", "application/json".to_owned());

    let prompt = imagen_prompt(context)?;
    let mut instance = serde_json::Map::new();
    instance.insert("prompt".to_owned(), JsonValue::String(prompt));
    if let Some(negative) = options
        .negative_prompt
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        instance.insert(
            "negativePrompt".to_owned(),
            JsonValue::String(negative.to_owned()),
        );
    }
    let mut parameters = serde_json::Map::new();
    parameters.insert(
        "sampleCount".to_owned(),
        json!(options.n.unwrap_or(1).max(1)),
    );
    parameters.insert(
        "aspectRatio".to_owned(),
        JsonValue::String(aspect_ratio_for(options).to_owned()),
    );
    if let Some(seed) = options.seed {
        parameters.insert("seed".to_owned(), json!(seed));
    }
    let body = json!({
        "instances": [JsonValue::Object(instance)],
        "parameters": JsonValue::Object(parameters),
    });
    Ok((url, headers, body))
}

/// Build the `:predictLongRunning` submission. Pure.
pub fn build_imagen_long_running_request(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
) -> AiResult<(String, BTreeMap<String, String>, JsonValue)> {
    let base = imagen_base(model)?;
    let url = format!("{base}/models/{}:predictLongRunning", model.id.trim());
    let mut headers = imagen_headers(model, options);
    pir_ai_types::insert_header(&mut headers, "content-type", "application/json".to_owned());

    let prompt = imagen_prompt(context)?;
    let mut instance = serde_json::Map::new();
    instance.insert("prompt".to_owned(), JsonValue::String(prompt));
    if let Some(negative) = options
        .negative_prompt
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        instance.insert(
            "negativePrompt".to_owned(),
            JsonValue::String(negative.to_owned()),
        );
    }
    let mut parameters = serde_json::Map::new();
    parameters.insert(
        "aspectRatio".to_owned(),
        JsonValue::String(aspect_ratio_for(options).to_owned()),
    );
    if let Some(seed) = options.seed {
        parameters.insert("seed".to_owned(), json!(seed));
    }
    let body = json!({
        "instances": [JsonValue::Object(instance)],
        "parameters": JsonValue::Object(parameters),
    });
    Ok((url, headers, body))
}

/// Parse a `:predict` response into content blocks.
///
/// Imagen reports safety filtering in `predictions[].raiFilteredReason` rather
/// than an HTTP error, so a filtered generation is surfaced as a failure with
/// that reason instead of an empty success.
pub fn parse_imagen_predict_response(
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
                .unwrap_or_else(|| error.to_string().chars().take(240).collect());
            return Err(AiError::NonRetryable(message));
        }
    }
    let mut output = Vec::new();
    let mut filtered: Vec<String> = Vec::new();
    if let Some(predictions) = body.get("predictions").and_then(JsonValue::as_array) {
        for prediction in predictions {
            if let Some(reason) = prediction
                .get("raiFilteredReason")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                filtered.push(reason.to_owned());
                continue;
            }
            if let Some(data) = prediction
                .get("bytesBase64Encoded")
                .or_else(|| prediction.pointer("/image/bytesBase64Encoded"))
                .and_then(JsonValue::as_str)
                .filter(|data| !data.is_empty())
            {
                let mime = prediction
                    .get("mimeType")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("image/png")
                    .to_owned();
                output.push(ImagesContent::Image {
                    data: data.to_owned(),
                    mime_type: mime,
                });
            }
        }
    }
    // Video / long-running responses nest the payload under `generatedVideos`.
    if let Some(videos) = body
        .pointer("/response/generatedVideos")
        .and_then(JsonValue::as_array)
        .or_else(|| body.get("generatedVideos").and_then(JsonValue::as_array))
    {
        for video in videos {
            if let Some(data) = video
                .pointer("/video/bytesBase64Encoded")
                .or_else(|| video.get("bytesBase64Encoded"))
                .and_then(JsonValue::as_str)
                .filter(|data| !data.is_empty())
            {
                let mime = video
                    .pointer("/video/mimeType")
                    .or_else(|| video.get("mimeType"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("video/mp4")
                    .to_owned();
                output.push(ImagesContent::Image {
                    data: data.to_owned(),
                    mime_type: mime,
                });
            }
        }
    }
    if output.is_empty() {
        if !filtered.is_empty() {
            return Err(AiError::NonRetryable(format!(
                "Imagen filtered the request: {}",
                filtered.join("; ")
            )));
        }
        return Err(AiError::NonRetryable(
            "Imagen returned no image data".to_owned(),
        ));
    }
    Ok((output, None, None))
}

fn imagen_base(model: &ImageModel) -> AiResult<String> {
    let base = model.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(AiError::UnknownProvider(format!(
            "image model {}/{model_id} has no base URL",
            model.provider,
            model_id = model.id
        )));
    }
    Ok(base.to_owned())
}

/// Imagen authenticates with `x-goog-api-key`. The key is never put in the query
/// string: a URL lands in logs and proxy history far more often than a header.
fn imagen_headers(model: &ImageModel, options: &ImagesRequestOptions) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(key) = options
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-goog-api-key"))
        .map(|(_, value)| value.clone())
        .filter(|key| !key.is_empty())
    {
        pir_ai_types::insert_header(&mut headers, "x-goog-api-key", key);
    }
    for (name, value) in model.headers.clone().unwrap_or_default() {
        pir_ai_types::insert_header(&mut headers, &name, value);
    }
    for (name, value) in &options.headers {
        if name.eq_ignore_ascii_case("x-pir-long-running") {
            continue;
        }
        pir_ai_types::insert_header(&mut headers, name, value.clone());
    }
    headers
}

fn imagen_prompt(context: &ImagesContext) -> AiResult<String> {
    let prompt = context
        .input
        .iter()
        .filter_map(|block| match block {
            ImagesContent::Text { text } => Some(text.trim()),
            ImagesContent::Image { .. } => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if prompt.is_empty() {
        return Err(AiError::NonRetryable(
            "Image generation request requires a text prompt".to_owned(),
        ));
    }
    Ok(prompt)
}

/// One Imagen generation, end to end (both surfaces).
pub async fn generate_google_imagen(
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
    let mut options = options.clone();
    options
        .headers
        .insert("x-goog-api-key".to_owned(), api_key.trim().to_owned());

    let long_running = uses_long_running(model, &options);
    let _ = long_running; // the response shape decides below
    let request = if long_running {
        build_imagen_long_running_request(model, context, &options)
    } else {
        build_imagen_predict_request(model, context, &options)
    };
    let (url, headers, body) = match request {
        Ok(request) => request,
        Err(error) => {
            return error_result(
                &mut result,
                super::options_aborted(signal),
                error.user_message(),
            )
        }
    };
    let client = match super::request_client(
        options.timeout_ms,
        options.max_retries,
        options.max_retry_delay_ms,
    ) {
        Ok(client) => client,
        Err(error) => {
            return error_result(
                &mut result,
                super::options_aborted(signal),
                error.user_message(),
            )
        }
    };
    let timeout = options.timeout_ms.unwrap_or(super::OPENAI_POLL_TIMEOUT_MS);

    let payload = match post_json(&client, &url, &headers, &body, signal).await {
        Ok(payload) => payload,
        Err(error) => {
            // `post_json` flattens the transport error to its message; keep
            // the abort verdict the signal carries.
            return error_result(&mut result, super::options_aborted(signal), error);
        }
    };
    // Two shapes are possible here, decided by what the endpoint answered:
    //
    // - a synchronous `:predict` body with `predictions[]` → parse it directly;
    // - an operation envelope with `name` → poll it, then parse the finished
    //   operation's `response`.
    //
    // Detecting from the response rather than from `long_running` alone keeps a
    // model that silently switched surfaces working.
    let body = if payload.get("name").is_some_and(JsonValue::is_string) {
        let operation = payload
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let base = model.base_url.trim().trim_end_matches('/');
        match poll_operation(
            &client, base, &model.id, &operation, &headers, timeout, signal,
        )
        .await
        {
            // The finished operation nests the payload under `response`; a video
            // model keeps `generatedVideos` there, an image model keeps
            // `predictions`.
            Ok(done) => done.get("response").cloned().unwrap_or(done),
            Err(error) => {
                return error_result(&mut result, super::options_aborted(signal), error);
            }
        }
    } else {
        payload
    };
    match parse_imagen_predict_response(&body) {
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
            super::options_aborted(signal),
            error.user_message(),
        ),
    }
}

/// Poll one long-running Imagen operation until it reports `done`.
async fn poll_operation(
    client: &ProviderRequestClient,
    base: &str,
    model_id: &str,
    operation: &str,
    headers: &BTreeMap<String, String>,
    timeout_ms: u64,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> Result<JsonValue, String> {
    let url = format!("{base}/models/{model_id}:fetchPredictOperation");
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    // `request_client` bounds the caller-supplied timeout; `checked_add` is the
    // platform-side backstop against an overflowing `Instant` addition.
    let Some(deadline) =
        std::time::Instant::now().checked_add(std::time::Duration::from_millis(timeout_ms))
    else {
        return Err(super::image_timeout_validation_error(timeout_ms));
    };
    let body = json!({ "operationName": operation });
    loop {
        // A cancelled generation must stop polling immediately: without the
        // signal a user who aborts would still keep a long-running operation
        // alive until the timeout.
        if signal.is_some_and(|signal| signal.is_aborted()) {
            return Err("operation aborted".to_owned());
        }
        let mut received = Vec::new();
        let mut on_chunk = |chunk: &[u8]| {
            received.extend_from_slice(chunk);
            Ok(())
        };
        let request =
            StreamingRequest::new(reqwest::Method::POST, &url, headers, signal, &no_hooks);
        let encoded = serde_json::to_vec(&body).unwrap_or_default();
        match client
            .request_streaming(request, encoded, &mut on_chunk)
            .await
        {
            Ok((status, _)) if (200..300).contains(&status) => {
                let value: JsonValue = serde_json::from_slice(&received)
                    .map_err(|error| format!("unreadable operation response: {error}"))?;
                if value
                    .get("done")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false)
                {
                    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                        return Err(format!("Imagen operation failed: {error}"));
                    }
                    return Ok(value);
                }
            }
            Ok((status, _)) => return Err(format!("fetchPredictOperation returned HTTP {status}")),
            Err(error) => {
                if matches!(error, AiError::Aborted) {
                    return Err("operation aborted".to_owned());
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "Imagen operation did not finish within {}s",
                timeout_ms / 1000
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(
            super::OPENAI_POLL_INTERVAL_MS,
        ))
        .await;
    }
}

async fn post_json(
    client: &ProviderRequestClient,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &JsonValue,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> Result<JsonValue, String> {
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
        Ok((status, _)) if (200..300).contains(&status) => serde_json::from_slice(&received)
            .map_err(|error| {
                format!(
                    "unreadable response: {error}: {}",
                    String::from_utf8_lossy(&received)
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            }),
        Ok((status, _)) => Err(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&received)
                .chars()
                .take(300)
                .collect::<String>()
        )),
        Err(error) => Err(error.user_message()),
    }
}
