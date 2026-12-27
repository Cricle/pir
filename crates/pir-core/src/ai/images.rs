//! Image-generation APIs and their registry (upstream
//! `packages/ai/src/images.ts` + `images-api-registry.ts` + the
//! `api/openrouter-images.ts` adapter).
//!
//! Upstream keeps a runtime `Map<ImageApi, provider>` and dispatches on the
//! `model.api` string. pir's catalog entries carry the typed
//! [`ImageApi`] enum, so the "registry" is a plain `match` — exhaustive,
//! string-free, and compile-checked: adding an [`ImageApi`] variant without
//! an adapter fails to compile here.
//!
//! Result semantics mirror upstream: failures come back as
//! [`AssistantImages`] with `stop_reason: Error|Aborted` and
//! `error_message`, not as `Err` — but every fallible internal step (request
//! assembly, response parsing) is a typed `AiResult`, so the error text is
//! produced from real errors instead of stringly plumbing.

use std::collections::BTreeMap;

pub mod google_imagen;
pub mod openai_images;

use serde_json::Value as JsonValue;

use crate::ai::transport::{ProviderRequestClient, ProviderRequestConfig};
use pir_ai_types::error::{AiError, AiResult};
use pir_ai_types::{
    AssistantImages, ImageApi, ImageModel, ImagesContent, ImagesContext, ImagesOptions,
    ImagesRequestOptions, ImagesStopReason, OutputModality, ProviderEnv, Usage,
};

/// Default ceiling for one asynchronous image task, in milliseconds. Premium
/// models take 20-60s; the ceiling is generous but bounded so one stuck task
/// cannot stall a pipeline run.
pub const OPENAI_POLL_TIMEOUT_MS: u64 = 180_000;
/// Default gap between two polls of an asynchronous image task.
pub const OPENAI_POLL_INTERVAL_MS: u64 = 3_000;

/// Largest accepted caller-supplied image timeout, in milliseconds (one day).
///
/// `timeout_ms` is unclamped (`Option<u64>` from an SDK request), and a poll
/// deadline is `Instant::now() + Duration`. On a platform whose `Instant` uses
/// a saturating representation the addition does not panic but silently
/// collapses to "forever", which leaves a stuck task polling for the process
/// lifetime. Rejecting an absurd value up front makes the contract uniform:
/// every adapter validates the same bound before it builds a deadline.
pub const MAX_IMAGE_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;

/// The validation error for a `timeout_ms` above [`MAX_IMAGE_TIMEOUT_MS`].
pub fn image_timeout_validation_error(timeout_ms: u64) -> String {
    format!("image timeout of {timeout_ms} ms exceeds the {MAX_IMAGE_TIMEOUT_MS} ms limit")
}

/// Validate one caller-supplied image timeout, returning the accepted value.
pub fn validate_image_timeout(timeout_ms: u64) -> Result<u64, String> {
    if timeout_ms > MAX_IMAGE_TIMEOUT_MS {
        return Err(image_timeout_validation_error(timeout_ms));
    }
    Ok(timeout_ms)
}

/// Dispatch one image generation on the model's typed `api` (upstream
/// `resolveImagesApiProvider` + the images-api registry). With a single known
/// image API the match arms document the registry shape; unknown-by-construction
/// variants cannot reach here.
pub async fn generate_images(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesOptions,
    signal: Option<&pir_ai_types::AbortSignal>,
) -> AssistantImages {
    let mut extended = ImagesRequestOptions::from(options);
    extended.signal = signal.cloned();
    generate_images_with(model, context, &extended).await
}

/// [`generate_images`] with the extended request surface (upstream
/// `ImagesOptions` extending `ProviderRequestOptions`): cancellation,
/// provider-scoped env overrides, metadata, and the timeout/retry budget ride
/// on the options instead of separate arguments.
pub async fn generate_images_with(
    model: &ImageModel,
    context: &ImagesContext,
    options: &ImagesRequestOptions,
) -> AssistantImages {
    let signal = options.signal.as_ref();
    match model.api {
        ImageApi::OpenRouterChatImages => {
            generate_openrouter_images(model, context, options, signal).await
        }
        ImageApi::OpenRouterImages => {
            generate_openrouter_images_endpoint(model, context, options, signal).await
        }
        ImageApi::OpenAiImages => {
            openai_images::generate_openai_images(model, context, options, signal).await
        }
        ImageApi::GoogleImagen => {
            google_imagen::generate_google_imagen(model, context, options, signal).await
        }
    }
}

/// The api keys each provider falls back to.
///
/// Single source of truth: `crate::ai::auth::env_api_keys`, the same table the
/// provider registry authenticates against. The image/classifier path resolves
/// auth outside the registry, and a private copy here had already drifted
/// (mapping `google-vertex` to the Gemini keys instead of
/// `GOOGLE_CLOUD_API_KEY`).
fn provider_env_keys(provider: &str) -> &'static [&'static str] {
    crate::ai::auth::env_api_keys::for_provider(provider)
}

/// Resolve the request API key: the explicit option wins, then the provider's
/// env key (upstream `models.generateImages` merges provider-resolved auth
/// with explicit options; explicit wins).
pub fn resolve_api_key(provider: &str, options: &ImagesOptions) -> Option<String> {
    resolve_api_key_with_env(provider, options.api_key.as_deref(), None)
}

/// [`resolve_api_key`] with a provider-scoped env map: an explicit key wins,
/// then the provider's env var names in `env`, then the process environment
/// (upstream `getProviderEnvValue`: request env before process env).
pub fn resolve_api_key_with_env(
    provider: &str,
    api_key: Option<&str>,
    env: Option<&ProviderEnv>,
) -> Option<String> {
    api_key
        .map(str::to_string)
        .or_else(|| {
            env.and_then(|env| {
                provider_env_keys(provider)
                    .iter()
                    .find_map(|name| env.get(*name).cloned().filter(|value| !value.is_empty()))
            })
        })
        .or_else(|| {
            provider_env_keys(provider)
                .iter()
                .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        })
}

/// Automatic retries for one image/classifier request when the caller states
/// no preference.
///
/// Every image request is a POST that bills and/or creates a resource, so a
/// transport-level retry can pay twice for one intent. The adapters have
/// always DOCUMENTED "no automatic retries by default" (see the generation
/// call site), but leaving `max_retries` at `None` inherited the provider
/// client's `DEFAULT_PROVIDER_MAX_RETRIES = 2` instead, so a 503 or a dropped
/// connection after the endpoint accepted the request resubmitted it up to two
/// more times. Defaulting to zero here makes the documented behavior real; a
/// caller that wants retries still passes `max_retries`.
pub const IMAGE_DEFAULT_MAX_RETRIES: u32 = 0;

/// The transport config for one image/classifier request: the image-safe retry
/// default plus the request-scoped timeout/retry overrides.
pub fn request_config(
    timeout_ms: Option<u64>,
    max_retries: Option<u32>,
    max_retry_delay_ms: Option<u64>,
) -> ProviderRequestConfig {
    // Start from the image-safe retry count, never the provider client's
    // `DEFAULT_PROVIDER_MAX_RETRIES`: these are billable/creating POSTs.
    let mut config = ProviderRequestConfig {
        max_retries: IMAGE_DEFAULT_MAX_RETRIES,
        ..ProviderRequestConfig::default()
    };
    if let Some(timeout_ms) = timeout_ms {
        config.timeout = std::time::Duration::from_millis(timeout_ms.max(1));
    }
    if let Some(max_retries) = max_retries {
        config.max_retries = max_retries;
    }
    if let Some(max_retry_delay_ms) = max_retry_delay_ms {
        config.max_retry_delay = std::time::Duration::from_millis(max_retry_delay_ms);
    }
    config
}

/// Build the request client shared by the image and classifier dispatchers.
///
/// `config.timeout` keeps its pre-seam meaning — the reqwest CONNECT timeout —
/// while `timeout_ms` additionally becomes the per-attempt TOTAL deadline
/// (upstream `ProviderRequestOptions.timeoutMs`, applied per request/attempt in
/// `classifier-shared.ts`). Without it a server that accepts the connection
/// but never answers would only be bounded by the 5-minute HTTP idle timeout.
///
/// This is the single choke point every image/classifier request passes
/// through (generation, polling, the media download and `classify`), so the
/// [`MAX_IMAGE_TIMEOUT_MS`] bound lives here as well: `Duration::from_millis`
/// saturates rather than fails, so an unvalidated `u64::MAX` would become an
/// effectively infinite connect AND per-attempt deadline instead of an error.
/// Public for tests/.
pub fn request_client(
    timeout_ms: Option<u64>,
    max_retries: Option<u32>,
    max_retry_delay_ms: Option<u64>,
) -> AiResult<ProviderRequestClient> {
    if let Some(timeout_ms) = timeout_ms {
        validate_image_timeout(timeout_ms).map_err(AiError::NonRetryable)?;
    }
    let mut client =
        ProviderRequestClient::new(request_config(timeout_ms, max_retries, max_retry_delay_ms))?;
    client.set_request_timeout(
        timeout_ms.map(|timeout_ms| std::time::Duration::from_millis(timeout_ms.max(1))),
    );
    Ok(client)
}

/// Classifier-request variant of [`resolve_api_key`] (same env map).
pub fn resolve_api_key_for_classifier(
    provider: &str,
    options: &pir_ai_types::ClassifierOptions,
) -> Option<String> {
    resolve_api_key_with_env(provider, options.api_key.as_deref(), None)
}

/// [`resolve_api_key_for_classifier`] with a provider-scoped env map.
pub fn resolve_classifier_api_key_with_env(
    provider: &str,
    api_key: Option<&str>,
    env: Option<&ProviderEnv>,
) -> Option<String> {
    resolve_api_key_with_env(provider, api_key, env)
}

// ---------------------------------------------------------------------------
// OpenRouter chat-completions images (upstream `api/openrouter-chat-images.ts`,
// renamed from `openrouter-images` in v1.8.0)
// ---------------------------------------------------------------------------

/// Build the OpenRouter chat-completions request for one image generation
/// (upstream `buildChatParams`). Pure: URL + headers + body, so tests assert
/// the wire shape without a network. Public for tests/.
pub fn build_openrouter_images_request(
    model: &ImageModel,
    context: &ImagesContext,
    api_key: &str,
) -> AiResult<(String, BTreeMap<String, String>, JsonValue)> {
    if model.base_url.is_empty() {
        return Err(AiError::UnknownProvider(format!(
            "image model {}/{model_id} has no base URL",
            model.provider,
            model_id = model.id
        )));
    }
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    for (name, value) in &model.headers.clone().unwrap_or_default() {
        headers.insert(name.clone(), value.clone());
    }
    // Caller headers override model defaults (upstream merges options.headers
    // last); carried via `ImagesOptions` at the call site, not here, to keep
    // this builder a pure function of (model, context, key).
    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let content: Vec<JsonValue> = context
        .input
        .iter()
        .map(|block| match block {
            ImagesContent::Text { text } => serde_json::json!({
                "type": "text",
                "text": sanitize_surrogates(text),
            }),
            ImagesContent::Image { data, mime_type } => serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime_type};base64,{data}") },
            }),
        })
        .collect();
    let modalities: Vec<&str> = if model.output.contains(&OutputModality::Text) {
        vec!["image", "text"]
    } else {
        vec!["image"]
    };
    let body = serde_json::json!({
        "model": model.id,
        "messages": [{ "role": "user", "content": content }],
        "stream": false,
        "modalities": modalities,
    });
    Ok((url, headers, body))
}

/// Upstream `sanitizeSurrogates`: drop unpaired UTF-16 surrogates that would
/// make the JSON body invalid. pir's strings are UTF-8 and serde never emits
/// lone surrogates, so this is the identity — kept as the documented seam.
fn sanitize_surrogates(text: &str) -> String {
    text.to_owned()
}

/// Parse the OpenRouter image-generation response (upstream's response
/// handling): text content first, then `message.images` data URLs. Public
/// for tests/.
pub fn parse_openrouter_images_response(
    body: &JsonValue,
) -> AiResult<(Vec<ImagesContent>, Option<String>, Option<Usage>)> {
    let response_id = body
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let usage = body.get("usage").and_then(parse_openrouter_usage);
    let mut output = Vec::new();
    let Some(choice) = body.pointer("/choices/0") else {
        return Ok((output, response_id, usage));
    };
    if let Some(JsonValue::String(text)) = choice.pointer("/message/content") {
        if !text.is_empty() {
            output.push(ImagesContent::Text { text: text.clone() });
        }
    }
    if let Some(images) = choice
        .pointer("/message/images")
        .and_then(JsonValue::as_array)
    {
        for image in images {
            let url = match image.get("image_url") {
                Some(JsonValue::String(url)) => Some(url.clone()),
                Some(value) => value
                    .get("url")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned),
                None => None,
            };
            // Two ways an entry can be unusable, and both used to vanish
            // silently (`continue` with no trace): a non-`data:` URL (a
            // provider returning a remote link this parser cannot fetch), and
            // a `data:` URL whose framing is malformed. [`ImagesContent`] has
            // only Text and Image arms, so there is nowhere to carry the
            // failure on the wire and the response stays `Ok` — but dropping
            // an image must at least be diagnosable, because the caller
            // otherwise sees an empty or text-only result with no clue why
            // (P3-8).
            let Some(url) = url else {
                tracing::warn!(
                    target: "pir::ai::images",
                    "OpenRouter images: an entry in `message.images` carries no URL; dropping it"
                );
                continue;
            };
            if !url.starts_with("data:") {
                // Log the scheme, never the URL: a remote link can be long and
                // may carry a signed token.
                let scheme = url.split(':').next().unwrap_or_default();
                tracing::warn!(
                    target: "pir::ai::images",
                    scheme,
                    "OpenRouter images: only inline `data:` URLs are supported; dropping an image reference"
                );
                continue;
            }
            let Some((mime_type, data)) = parse_data_url(&url) else {
                tracing::warn!(
                    target: "pir::ai::images",
                    "OpenRouter images: malformed `data:` URL (expected `<mime>;base64,<payload>`); dropping the image"
                );
                continue;
            };
            output.push(ImagesContent::Image { data, mime_type });
        }
    }
    Ok((output, response_id, usage))
}

/// Split a `data:<mime>;base64,<data>` URL (upstream's inline regex).
///
/// The metadata segment must be a real MIME type: a `type/subtype` shape, not
/// merely non-empty. A bare `data:;base64,…` or `data:whatever;base64,…`
/// would otherwise reach [`ImagesContent::Image`] as an image record whose
/// `mime_type` the caller cannot act on (P3-8: "MIME is not validated").
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    if data.is_empty() || !is_media_type(meta) {
        return None;
    }
    Some((meta.to_owned(), data.to_owned()))
}

/// Whether `meta` looks like a media type: a non-empty `type/subtype` whose
/// two halves are RFC 6838 tokens. Parameters after the essence are accepted
/// and left unvalidated — `image/png;charset=utf-8` is a legitimate data URL
/// and the essence is what callers act on. This rejects the malformed shapes a
/// broken provider actually produces (`;base64` with no type, `whatever`,
/// `image/`) without re-implementing the full grammar.
fn is_media_type(meta: &str) -> bool {
    let essence = meta.split(';').next().unwrap_or_default().trim();
    let Some((top, sub)) = essence.split_once('/') else {
        return false;
    };
    let is_token = |text: &str| {
        !text.is_empty()
            && text.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '!' | '#' | '$' | '&' | '^' | '_' | '.' | '+' | '-')
            })
    };
    is_token(top) && is_token(sub)
}

// OpenRouter `POST /images` (upstream `api/openrouter-images.ts`, v1.8.0)
// ---------------------------------------------------------------------------

/// Build the OpenRouter `POST <baseUrl>/images` request for one image
/// generation (upstream `buildParams` in `api/openrouter-images.ts`). Pure:
/// URL + headers + body, so tests assert the wire shape without a network.
///
/// The body is NOT the chat shape: the prompt is a single string, the input
/// images ride `input_references`, the response format is requested as
/// `b64_json`, and the size knobs are top-level `aspect_ratio` / `resolution`
/// (upstream sends `image_config.{aspect_ratio,image_size}` on the chat path
/// instead). Public for tests/.
pub fn build_openrouter_images_endpoint_request(
    model: &ImageModel,
    context: &ImagesContext,
    api_key: &str,
) -> AiResult<(String, BTreeMap<String, String>, JsonValue)> {
    if model.base_url.is_empty() {
        return Err(AiError::UnknownProvider(format!(
            "image model {}/{model_id} has no base URL",
            model.provider,
            model_id = model.id
        )));
    }
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    for (name, value) in &model.headers.clone().unwrap_or_default() {
        headers.insert(name.clone(), value.clone());
    }
    let url = format!("{}/images", model.base_url.trim_end_matches('/'));
    // Upstream joins the text parts with a blank line and trims; a prompt with
    // no text at all is a request error (not a body the provider could read).
    let prompt = context
        .input
        .iter()
        .filter_map(|block| match block {
            ImagesContent::Text { text } => Some(sanitize_surrogates(text)),
            ImagesContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(AiError::NonRetryable(
            "Image generation request requires a text prompt".to_owned(),
        ));
    }
    let input_references: Vec<JsonValue> = context
        .input
        .iter()
        .filter_map(|block| match block {
            ImagesContent::Text { .. } => None,
            ImagesContent::Image { data, mime_type } => Some(serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime_type};base64,{data}") },
            })),
        })
        .collect();
    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), JsonValue::String(model.id.clone()));
    body.insert("prompt".to_owned(), JsonValue::String(prompt.to_owned()));
    body.insert(
        "response_format".to_owned(),
        JsonValue::String("b64_json".to_owned()),
    );
    if !input_references.is_empty() {
        body.insert(
            "input_references".to_owned(),
            JsonValue::Array(input_references),
        );
    }
    Ok((url, headers, JsonValue::Object(body)))
}

/// Parse the OpenRouter `POST /images` response (upstream `parseResponse` in
/// `api/openrouter-images.ts`). Public for tests/.
pub fn parse_openrouter_images_endpoint_response(
    body: &JsonValue,
) -> AiResult<(Vec<ImagesContent>, Option<String>, Option<Usage>)> {
    if !body.is_object() {
        return Err(AiError::NonRetryable(
            "Provider returned an unexpected response".to_owned(),
        ));
    }
    let usage = body.get("usage").and_then(parse_openrouter_usage);
    if let Some(error) = parse_openrouter_error(body.get("error")) {
        return Err(AiError::NonRetryable(error));
    }
    let response_id = body
        .get("id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    // Every usable image lives in `data[i].b64_json`. An entry without one is
    // skipped (upstream `continue`), and a response that yields nothing is an
    // error rather than silently empty output.
    let mut output = Vec::new();
    if let Some(items) = body.get("data").and_then(JsonValue::as_array) {
        for item in items {
            let Some(raw) = item.get("b64_json").and_then(JsonValue::as_str) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            // A `data:` URL carries its own type; otherwise the entry's
            // `media_type` is authoritative and must be present — guessing one
            // would mislabel the image (upstream's explicit guard).
            if let Some((mime_type, data)) = parse_data_url(raw) {
                output.push(ImagesContent::Image { data, mime_type });
                continue;
            }
            let mime_type = item
                .get("media_type")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if mime_type.is_empty() {
                return Err(AiError::NonRetryable(
                    "Provider returned an image without a media type".to_owned(),
                ));
            }
            output.push(ImagesContent::Image {
                data: raw.to_owned(),
                mime_type: mime_type.to_owned(),
            });
        }
    }
    if output.is_empty() {
        return Err(AiError::NonRetryable(
            "Provider returned no inline image data".to_owned(),
        ));
    }
    Ok((output, response_id, usage))
}

/// Upstream `parseOpenRouterError`: a provider-supplied error object becomes
/// the failure message (`message`, else `Provider error (<code>)`).
fn parse_openrouter_error(raw: Option<&JsonValue>) -> Option<String> {
    let raw = raw?;
    if !raw.is_object() {
        return None;
    }
    if let Some(message) = raw.get("message").and_then(JsonValue::as_str) {
        let message = message.trim();
        if !message.is_empty() {
            return Some(message.to_owned());
        }
    }
    let code = match raw.get("code")? {
        JsonValue::String(code) => code.trim().to_owned(),
        JsonValue::Number(code) => code.to_string(),
        _ => return None,
    };
    (!code.is_empty()).then(|| format!("Provider error ({code})"))
}

/// Usage from OpenRouter's chat-completions shape (upstream `parseUsage`).
/// Cost fields are left zero; the call site prices from the catalog model.
fn parse_openrouter_usage(raw: &JsonValue) -> Option<Usage> {
    if !raw.is_object() {
        return None;
    }
    let prompt_tokens = raw
        .get("prompt_tokens")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let details = raw.get("prompt_tokens_details");
    let reported_cached = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let cache_write = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let cache_read = if cache_write > 0 {
        reported_cached.saturating_sub(cache_write)
    } else {
        reported_cached
    };
    let input = prompt_tokens
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let output = raw
        .get("completion_tokens")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: None,
        total_tokens: input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write),
        cost: Default::default(),
    };
    Some(usage)
}

/// One OpenRouter image generation over the chat-completions endpoint
/// (upstream `generateImages`).
async fn generate_openrouter_images(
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
    // Same credential chain as the OpenAI/Google adapters: explicit key, then
    // stored credentials/OAuth, then the provider env map and process env.
    // The env-only resolver here made `pir auth login` invisible to OpenRouter
    // image models.
    let Some(api_key) = resolve_image_api_key(model, options)
        .await
        .filter(|key| !key.is_empty())
    else {
        // Upstream treats an empty key as missing (`if (!apiKey)`), so a
        // script passing `apiKey: ""` fails here instead of on the wire.
        return error_result(
            &mut result,
            options_aborted(signal),
            format!("No API key for provider: {}", model.provider),
        );
    };
    let (url, mut headers, body) = match build_openrouter_images_request(model, context, &api_key) {
        Ok(request) => request,
        Err(error) => {
            return error_result(&mut result, options_aborted(signal), error.user_message());
        }
    };
    // Caller headers override model defaults (upstream merges
    // options.headers last).
    for (name, value) in &options.headers {
        headers.insert(name.clone(), value.clone());
    }

    let client = match request_client(
        options.timeout_ms,
        options.max_retries,
        options.max_retry_delay_ms,
    ) {
        Ok(client) => client,
        Err(error) => {
            return error_result(&mut result, options_aborted(signal), error.user_message());
        }
    };
    let mut received = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        received.extend_from_slice(chunk);
        Ok(())
    };
    // Utility HTTP (not an AI provider request): no transport hooks.
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let send = client.post_json_streaming(&url, &headers, &body, signal, &no_hooks, &mut on_chunk);
    match send.await {
        Ok((status, _headers)) => {
            // post_json_streaming only returns Ok for 2xx; a non-2xx arrives
            // as a NonRetryable error below. Defensive status check anyway.
            if !(200..300).contains(&status) {
                return error_result(
                    &mut result,
                    options_aborted(signal),
                    format!("OpenRouter images returned HTTP {status}"),
                );
            }
        }
        Err(error) => {
            let aborted = matches!(error, AiError::Aborted);
            return error_result(
                &mut result,
                aborted || options_aborted(signal),
                error.user_message(),
            );
        }
    }
    let parsed: JsonValue = match serde_json::from_slice(&received) {
        Ok(parsed) => parsed,
        Err(error) => {
            return error_result(
                &mut result,
                options_aborted(signal),
                format!("OpenRouter images returned an unreadable response: {error}"),
            );
        }
    };
    match parse_openrouter_images_response(&parsed) {
        Ok((output, response_id, mut usage)) => {
            result.output = output;
            result.response_id = response_id;
            if let Some(usage) = usage.as_mut() {
                price_usage(usage, model.cost.rates.input, model.cost.rates.output);
            }
            result.usage = usage;
            result
        }
        Err(error) => error_result(&mut result, options_aborted(signal), error.user_message()),
    }
}

/// Price a parsed usage record from the model's catalog rates (upstream
/// `parseUsage` cost block; per-million rates).
pub fn price_usage(usage: &mut Usage, input_rate: f64, output_rate: f64) {
    usage.cost.input = input_rate / 1_000_000.0 * usage.input as f64;
    usage.cost.output = output_rate / 1_000_000.0 * usage.output as f64;
    usage.cost.total = usage.cost.input + usage.cost.output;
    // Catalog-derived, never provider-billed (upstream openrouter-images
    // reports `totalFromProvider: false`).
    usage.cost.total_from_provider = Some(false);
}

fn options_aborted(signal: Option<&pir_ai_types::AbortSignal>) -> bool {
    signal.is_some_and(|signal| signal.is_aborted())
}

/// Whether a transport error should be reported as an abort: the signal may
/// have flipped after the request already failed, and the adapter may flatten
/// the error before the signal is observed. Every image adapter uses this one
/// predicate so the two halves cannot drift.
fn error_is_abort(error: &AiError, signal: Option<&pir_ai_types::AbortSignal>) -> bool {
    matches!(error, AiError::Aborted) || options_aborted(signal)
}

/// Resolve the API key for an image request through pir's full credential
/// chain, so an image model authenticates exactly like a chat model does:
///
/// 1. an explicit `options.api_key` (the caller's own override);
/// 2. the stored credential for the model's provider in `auth.json` (API key or
///    OAuth token), resolved through the provider's own auth specification;
/// 3. the provider-scoped `options.env` map;
/// 4. the process environment (`GEMINI_API_KEY`, `OPENAI_API_KEY`, ...).
///
/// Step 2 is why this is async and lives here rather than in each adapter: the
/// OpenRouter path predates it and only consulted env vars, which made a
/// `pir auth login openai` credential invisible to image models.
pub async fn resolve_image_api_key(
    model: &ImageModel,
    options: &ImagesRequestOptions,
) -> Option<String> {
    resolve_provider_api_key(
        &model.provider,
        options.api_key.as_deref(),
        options.env.as_ref(),
        credential_storage(options.agent_dir.as_deref()),
    )
    .await
}

/// [`resolve_image_api_key`] against an explicit credential storage.
///
/// Split out so a test can point at a temporary agent directory instead of
/// mutating the process-wide `PIR_AGENT_DIR` (which other tests in the same
/// binary read concurrently). Production callers use [`resolve_image_api_key`];
/// this is the test seam.
#[doc(hidden)]
pub async fn resolve_image_api_key_for_test(
    model: &ImageModel,
    options: &ImagesRequestOptions,
    storage: std::sync::Arc<crate::ai::auth::FileAuthStorage>,
) -> Option<String> {
    resolve_provider_api_key(
        &model.provider,
        options.api_key.as_deref(),
        options.env.as_ref(),
        storage,
    )
    .await
}

/// The credential storage a request reads: an explicit agent directory's
/// `auth.json`, else the process-wide default.
pub(crate) fn credential_storage(
    agent_dir: Option<&std::path::Path>,
) -> std::sync::Arc<crate::ai::auth::FileAuthStorage> {
    std::sync::Arc::new(match agent_dir {
        Some(agent_dir) => crate::ai::auth::FileAuthStorage::in_agent_dir(agent_dir),
        None => crate::ai::auth::FileAuthStorage::default_storage(),
    })
}

/// The provider-level credential chain shared by image and classifier
/// requests: an explicit key, the stored credential (OAuth token first, then
/// API key), the request-scoped env map, then the process environment.
pub(crate) async fn resolve_provider_api_key(
    provider_id: &str,
    explicit: Option<&str>,
    env: Option<&ProviderEnv>,
    storage: std::sync::Arc<crate::ai::auth::FileAuthStorage>,
) -> Option<String> {
    if let Some(key) = explicit.map(str::trim).filter(|key| !key.is_empty()) {
        return Some(key.to_owned());
    }
    // Stored credentials / OAuth: build a throwaway provider that advertises the
    // provider's env-key names, then reuse the standard auth resolution.
    let auth = crate::ai::auth::ApiKeyAuth::new(
        provider_id.to_owned(),
        provider_env_keys(provider_id)
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    );
    let provider = StoredAuthKeyProvider {
        id: provider_id.to_owned(),
        auth,
    };
    // A stored OAuth entry must be honoured here exactly as `pir auth login`
    // promises: the text path (`ProviderRegistry::resolve_auth_for`) derives the
    // request auth from the provider's OAuth flow BEFORE falling back to a
    // stored API key, and `docs/providers.md` states that precedence for every
    // request. Reading only the API-key shape (`resolve_provider_auth`) silently
    // dropped an OAuth-only provider, so `pir auth login openai` produced "No
    // API key for provider" for every image model.
    use crate::ai::provider::Provider as _;
    if let Ok(Some(crate::ai::auth::StoredCredential::OAuth(credential))) =
        storage.read_stored(provider_id)
    {
        // Same shape as the text path: no OAuth handler means unconfigured
        // (no env fallback), and a refresh failure is a real auth error.
        if let Some(flow) = provider.oauth_flow() {
            match crate::ai::auth::resolve::resolve_oauth_credential(
                storage.clone(),
                provider_id,
                flow.clone(),
                credential,
            )
            .await
            {
                Ok(credential) => {
                    if let Ok(auth) = flow.to_auth(&credential) {
                        if let Some(key) = auth.api_key.filter(|key| !key.trim().is_empty()) {
                            return Some(key);
                        }
                    }
                }
                // A credential that cannot be refreshed yields no key; the
                // caller then reports "No API key for provider" instead of
                // this path inventing a different failure shape.
                Err(_) => return None,
            }
        }
        return None;
    }
    // `read` belongs to the `CredentialStore` trait, so bring it into scope.
    use crate::ai::auth::CredentialStore as _;
    let credential = storage.read(provider_id).ok().flatten();
    let ctx = <crate::ai::auth::EnvAuthContext as Default>::default();
    if let Ok(Some(resolved)) =
        crate::ai::auth::resolve_provider_auth(&provider, credential.as_ref(), &ctx).await
    {
        if let Some(key) = resolved.auth.api_key.filter(|key| !key.trim().is_empty()) {
            return Some(key);
        }
    }
    // Provider-scoped env overrides, then the process environment.
    resolve_api_key_with_env(provider_id, None, env)
}

/// A minimal [`Provider`] whose only job is to carry the provider's env-key
/// names into [`crate::ai::auth::resolve_provider_auth`]. The registry types are
/// chat-shaped, so the image path needs this shim to reuse the same credential
/// resolution instead of duplicating it.
struct StoredAuthKeyProvider {
    id: String,
    auth: crate::ai::auth::ApiKeyAuth,
}

impl crate::ai::provider::Provider for StoredAuthKeyProvider {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.id
    }
    /// The provider's OAuth login flow, so [`resolve_image_api_key`] can derive
    /// a request credential from a stored OAuth entry the same way the text path
    /// does. `oauth_flow_for` is the registry's own lookup (a builtin provider
    /// maps to its flow by id), so this stays one shared table instead of a
    /// second list of image-capable OAuth providers.
    fn oauth_flow(&self) -> Option<crate::ai::auth::OAuthFlowBox> {
        crate::ai::auth::oauth_flow_for(&self.id, None)
    }
    fn get_models(&self) -> Vec<pir_ai_types::Model> {
        Vec::new()
    }
    fn stream(
        &self,
        _model: &pir_ai_types::Model,
        _context: pir_ai_types::Context,
        _options: pir_ai_types::StreamOptions,
    ) -> pir_ai_types::event_stream::AssistantMessageEventStream {
        // Never reached: image requests only consume `api_key_auth`, so this
        // provider exists purely to carry env-key names into auth resolution.
        pir_ai_types::event_stream::AssistantMessageEventStream::new()
    }
    fn api_key_auth(&self) -> Vec<crate::ai::auth::ApiKeyAuth> {
        // `ApiKeyAuth` is not `Clone`; rebuild the one entry we need.
        vec![crate::ai::auth::ApiKeyAuth::new(
            self.auth.name.clone(),
            self.auth.env_vars.clone(),
        )]
    }
    fn filter_models(
        &self,
        models: Vec<pir_ai_types::Model>,
        _cred: Option<&crate::ai::auth::StoredCredential>,
    ) -> Vec<pir_ai_types::Model> {
        models
    }
}

/// Fill `result` as a failure (upstream's catch block) and return it.
fn error_result(result: &mut AssistantImages, aborted: bool, message: String) -> AssistantImages {
    result.stop_reason = if aborted {
        ImagesStopReason::Aborted
    } else {
        ImagesStopReason::Error
    };
    result.error_message = Some(message);
    result.clone()
}

/// Unix timestamp in milliseconds (`Date.now()`).
pub fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// One OpenRouter image generation over the `POST <baseUrl>/images` endpoint
/// (upstream `generateImages` in `api/openrouter-images.ts`, v1.8.0). Shares
/// the chat adapter's auth/transport/error handling; only the URL, the body
/// shape and the response parser differ.
async fn generate_openrouter_images_endpoint(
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
    // Text-only upstream shape; the credential chain matches every other
    // image adapter (explicit, stored/OAuth, env).
    let Some(api_key) = resolve_image_api_key(model, options)
        .await
        .filter(|key| !key.is_empty())
    else {
        return error_result(
            &mut result,
            options_aborted(signal),
            format!("No API key for provider: {}", model.provider),
        );
    };
    let (url, mut headers, body) =
        match build_openrouter_images_endpoint_request(model, context, &api_key) {
            Ok(request) => request,
            Err(error) => {
                return error_result(&mut result, options_aborted(signal), error.user_message());
            }
        };
    for (name, value) in &options.headers {
        headers.insert(name.clone(), value.clone());
    }
    // Image generation is billed per completed image, so the upstream adapter
    // defaults to no automatic retries; the caller may still override.
    let client = match request_client(
        options.timeout_ms,
        options.max_retries,
        options.max_retry_delay_ms,
    ) {
        Ok(client) => client,
        Err(error) => {
            return error_result(&mut result, options_aborted(signal), error.user_message());
        }
    };
    let mut received = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        received.extend_from_slice(chunk);
        Ok(())
    };
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let send = client.post_json_streaming(&url, &headers, &body, signal, &no_hooks, &mut on_chunk);
    match send.await {
        Ok((status, _headers)) => {
            if !(200..300).contains(&status) {
                return error_result(
                    &mut result,
                    options_aborted(signal),
                    format!("OpenRouter images returned HTTP {status}"),
                );
            }
        }
        Err(error) => {
            let aborted = matches!(error, AiError::Aborted);
            return error_result(
                &mut result,
                aborted || options_aborted(signal),
                error.user_message(),
            );
        }
    }
    let parsed: JsonValue = match serde_json::from_slice(&received) {
        Ok(parsed) => parsed,
        Err(error) => {
            return error_result(
                &mut result,
                options_aborted(signal),
                format!("OpenRouter images returned an unreadable response: {error}"),
            );
        }
    };
    match parse_openrouter_images_endpoint_response(&parsed) {
        Ok((output, response_id, mut usage)) => {
            result.output = output;
            result.response_id = response_id;
            if let Some(usage) = usage.as_mut() {
                price_usage(usage, model.cost.rates.input, model.cost.rates.output);
                // `POST /api/v1/images` may report `usage.cost` directly
                // without `is_byok` (upstream `allowDirectCostWithoutByok`):
                // that provider-billed total wins over the catalog estimate.
                if let Some(cost) = parsed.get("usage").and_then(|usage| usage.get("cost")) {
                    if let Some(cost) = cost.as_f64().filter(|cost| *cost >= 0.0) {
                        usage.cost.total = cost;
                        usage.cost.total_from_provider = Some(true);
                    }
                }
            }
            result.usage = usage;
            result
        }
        Err(error) => error_result(&mut result, options_aborted(signal), error.user_message()),
    }
}
