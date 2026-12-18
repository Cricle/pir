//! SDK image-generation surface: one endpoint in, one image out.
//!
//! The engine has three ways to reach an image model, and this module is the
//! one that needs **no configuration at all**:
//!
//! 1. a catalog entry (`catalog::load_image_model`) — needs the built-in catalog;
//! 2. a `models.json` provider entry — needs an agent directory;
//! 3. [`ImageEndpoint`] — needs only what the caller passes in.
//!
//! Path 3 is what an embedder wants: a game generator, a batch tool, a test.
//! Nothing is read from disk, so a process with no agent directory, no
//! `models.json` and no `auth.json` still generates images. Paths 1 and 2 remain
//! the ambient default for the CLI and for callers that prefer configuration
//! files; an `ImageEndpoint` simply overrides them.
//!
//! ```no_run
//! use pir_core::sdk::{generate_image, ImageApi, ImageEndpoint};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let endpoint = ImageEndpoint::new(
//!     "https://api.openai.com/v1",
//!     ImageApi::OpenAiImages,
//!     "gpt-image-1",
//! )
//! .with_api_key(std::env::var("OPENAI_API_KEY")?)
//! .with_size(1024, 1024);
//! let image = generate_image(&endpoint, "a serene koi pond at ukiyo-e sunset").await?;
//! std::fs::write("out.png", image.bytes())?;
//! # Ok(())
//! # }
//! ```

use pir_ai_types::error::{AiError, AiResult};
use pir_ai_types::{
    ImageApi, ImageModel, ImagesContent, ImagesContext, ImagesOptions, ImagesRequestOptions,
    InputModality, ModelCost, ModelCostRates, OutputModality, ProviderId,
};

/// Base URL of OpenAI's Images API (`gpt-image-*`).
pub const OPENAI_IMAGE_BASE_URL: &str = "https://api.openai.com/v1";

/// Base URL of Google's Generative Language API (`imagen-*`).
pub const GOOGLE_IMAGE_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// The model [`ImageEndpoint::openai`] selects.
pub const OPENAI_IMAGE_MODEL: &str = "gpt-image-1";

/// The model [`ImageEndpoint::google`] selects.
pub const GOOGLE_IMAGE_MODEL: &str = "imagen-4.0-generate-001";

/// A caller-supplied image endpoint: the zero-configuration path.
///
/// Every field is public so an embedder can construct one from its own settings
/// without a builder chain; the `with_*` helpers are the common shorthand.
#[derive(Clone)]
pub struct ImageEndpoint {
    /// Base URL of the API, e.g. `https://api.openai.com/v1` or an
    /// OpenAI-compatible gateway such as `https://api.example.com/v1`.
    pub base_url: String,
    /// Wire protocol of the endpoint.
    pub api: ImageApi,
    /// Model id sent on every request.
    pub model_id: String,
    /// API key; `None` falls through to the provider's credential chain
    /// (`auth.json`, then environment).
    pub api_key: Option<String>,
    /// Provider id used for credential lookup when `api_key` is `None`.
    pub provider: ProviderId,
    /// Requested width in pixels.
    pub width: Option<u32>,
    /// Requested height in pixels.
    pub height: Option<u32>,
    /// Native size string (`"1024x1024"`), sent verbatim when set.
    pub size: Option<String>,
    /// Number of images to generate.
    pub n: Option<u32>,
    /// Provider quality tier (`"low"` / `"medium"` / `"high"` / `"auto"`).
    pub quality: Option<String>,
    /// Background treatment (`"transparent"` / `"opaque"` / `"auto"`).
    pub background: Option<String>,
    /// Output encoding (`"png"` / `"jpeg"` / `"webp"`).
    pub output_format: Option<String>,
    /// What to avoid drawing.
    pub negative_prompt: Option<String>,
    /// Deterministic sampling seed, where supported.
    pub seed: Option<u64>,
    /// Extra request headers.
    pub headers: std::collections::BTreeMap<String, String>,
    /// Per-request timeout in milliseconds (async polling also uses it).
    pub timeout_ms: Option<u64>,
}

impl std::fmt::Debug for ImageEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImageEndpoint")
            .field("base_url", &self.base_url)
            .field("api", &self.api)
            .field("model_id", &self.model_id)
            .field("provider", &self.provider)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("size", &self.describe_size())
            .field("quality", &self.quality)
            .field("background", &self.background)
            .field("output_format", &self.output_format)
            .finish()
    }
}

impl ImageEndpoint {
    /// The OpenAI default endpoint: `https://api.openai.com/v1` + `gpt-image-1`.
    ///
    /// The zero-argument constructor for the common case. It still leaves the
    /// key unset, so the normal credential chain resolves it (`auth.json` entry
    /// for `openai`, then `OPENAI_API_KEY`).
    pub fn openai() -> Self {
        Self::new(
            OPENAI_IMAGE_BASE_URL,
            ImageApi::OpenAiImages,
            OPENAI_IMAGE_MODEL,
        )
    }

    /// The Google default endpoint: the Generative Language API +
    /// `imagen-4.0-generate-001`.
    ///
    /// Key resolution is the same chain as [`Self::openai`], ending at
    /// `GEMINI_API_KEY` / `GOOGLE_API_KEY`.
    pub fn google() -> Self {
        Self::new(
            GOOGLE_IMAGE_BASE_URL,
            ImageApi::GoogleImagen,
            GOOGLE_IMAGE_MODEL,
        )
    }

    /// An endpoint with no key, no size and no optional knobs.
    pub fn new(base_url: impl Into<String>, api: ImageApi, model_id: impl Into<String>) -> Self {
        // The provider id picks the credential chain (`auth.json` entry and
        // env var name), so it must follow the WIRE protocol, not the shape of
        // the request. Mapping the two OpenRouter protocols onto `openai` made
        // an OpenRouter endpoint read `OPENAI_API_KEY` and silently ignore an
        // `OPENROUTER_API_KEY` the user had set.
        let provider = match api {
            ImageApi::OpenAiImages => "openai".to_owned(),
            ImageApi::OpenRouterChatImages | ImageApi::OpenRouterImages => "openrouter".to_owned(),
            ImageApi::GoogleImagen => "google".to_owned(),
        };
        Self {
            base_url: base_url.into(),
            api,
            model_id: model_id.into(),
            api_key: None,
            provider,
            width: None,
            height: None,
            size: None,
            n: None,
            quality: None,
            background: None,
            output_format: None,
            negative_prompt: None,
            seed: None,
            headers: Default::default(),
            timeout_ms: None,
        }
    }

    /// Attach an explicit API key.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Set the provider id used for credential lookup when no explicit key is
    /// given (`openai`, `google`, or a gateway id with its own env var).
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// Request a pixel size (translated to an aspect ratio by APIs that only
    /// accept one, such as Imagen).
    pub fn with_size(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }

    /// Request a native size string, sent verbatim.
    pub fn with_native_size(mut self, size: impl Into<String>) -> Self {
        self.size = Some(size.into());
        self
    }

    /// Request a specific number of images.
    pub fn with_n(mut self, n: u32) -> Self {
        self.n = Some(n);
        self
    }

    /// Request a provider quality tier.
    pub fn with_quality(mut self, quality: impl Into<String>) -> Self {
        self.quality = Some(quality.into());
        self
    }

    /// Request a background treatment (`"transparent"` is what a sprite
    /// pipeline wants).
    pub fn with_background(mut self, background: impl Into<String>) -> Self {
        self.background = Some(background.into());
        self
    }

    /// Request an output encoding.
    pub fn with_output_format(mut self, format: impl Into<String>) -> Self {
        self.output_format = Some(format.into());
        self
    }

    /// State what to avoid.
    pub fn with_negative_prompt(mut self, negative: impl Into<String>) -> Self {
        self.negative_prompt = Some(negative.into());
        self
    }

    /// Set a deterministic seed.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Add one request header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Set the per-request timeout (async polling uses the same value).
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// A printable size: the native string, else `WxH`, else `None`.
    fn describe_size(&self) -> Option<String> {
        if let Some(size) = self.size.clone() {
            return Some(size);
        }
        match (self.width, self.height) {
            (Some(width), Some(height)) => Some(format!("{width}x{height}")),
            _ => None,
        }
    }

    /// The `ImageModel` this endpoint describes. Cost is zero: an endpoint
    /// carries no catalog pricing, and billing is the embedder's concern.
    pub fn to_image_model(&self) -> AiResult<ImageModel> {
        if self.base_url.trim().is_empty() {
            return Err(AiError::NonRetryable(
                "image endpoint has no base URL".to_owned(),
            ));
        }
        if self.model_id.trim().is_empty() {
            return Err(AiError::NonRetryable(
                "image endpoint has no model id".to_owned(),
            ));
        }
        let mut output = vec![OutputModality::Image];
        // Gemini and the GPT-Image family can also return text; declaring it
        // keeps a provider that sends a caption from being treated as an error.
        if matches!(self.api, ImageApi::OpenAiImages | ImageApi::GoogleImagen) {
            output.insert(0, OutputModality::Text);
        }
        Ok(ImageModel {
            id: self.model_id.clone(),
            name: self.model_id.clone(),
            api: self.api,
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            input: vec![InputModality::Text],
            // An endpoint carries no catalog pricing; see the module doc.
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: Vec::new(),
            },
            headers: if self.headers.is_empty() {
                None
            } else {
                Some(self.headers.clone())
            },
            output,
        })
    }

    /// The options these endpoint fields describe.
    pub fn to_options(&self) -> ImagesOptions {
        ImagesOptions {
            api_key: self.api_key.clone(),
            headers: self.headers.clone(),
            width: self.width,
            height: self.height,
            size: self.size.clone(),
            n: self.n,
            quality: self.quality.clone(),
            background: self.background.clone(),
            output_format: self.output_format.clone(),
            negative_prompt: self.negative_prompt.clone(),
            seed: self.seed,
        }
    }

    /// The extended request options, including the timeout.
    pub fn to_request_options(&self) -> ImagesRequestOptions {
        let mut options = ImagesRequestOptions::from(&self.to_options());
        options.timeout_ms = self.timeout_ms;
        options
    }
}

/// One generated image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedImage {
    /// Decoded image bytes.
    pub bytes: Vec<u8>,
    /// Media type of `bytes` (`image/png`, `video/mp4`, ...).
    pub mime_type: String,
    /// Provider id that served the request.
    pub provider: String,
    /// Model id that served the request.
    pub model: String,
}

impl GeneratedImage {
    /// The image bytes (the field is public; this is the borrowed form).
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Generate one image from a prompt through an explicit endpoint.
///
/// This is the zero-configuration entry point: it reads no agent directory, no
/// `models.json` and no `auth.json` unless the endpoint leaves its key unset, in
/// which case the normal credential chain applies (stored credential, then the
/// provider's environment variable).
pub async fn generate_image(
    endpoint: &ImageEndpoint,
    prompt: impl Into<String>,
) -> AiResult<GeneratedImage> {
    generate_image_with(endpoint, &ImagesContext::from_prompt(prompt)).await
}

/// [`generate_image`] with a full context, for image-to-image / inpaint inputs.
pub async fn generate_image_with(
    endpoint: &ImageEndpoint,
    context: &ImagesContext,
) -> AiResult<GeneratedImage> {
    let mut images = generate_images_collect(endpoint, context).await?;
    match images.len() {
        // The endpoint asked for `n > 1`: returning the first and dropping the
        // rest would discard images the provider already billed. The singular
        // entry point is for exactly one image, so a multi-image request is a
        // caller mistake worth naming rather than a silent truncation.
        0 => Err(AiError::NonRetryable(
            "provider returned no image".to_owned(),
        )),
        1 => Ok(images.remove(0)),
        count => Err(AiError::NonRetryable(format!(
            "endpoint requested {count} images; use `generate_many` (or leave `n` unset) \
             to receive all of them"
        ))),
    }
}

/// [`generate_image`] for `n > 1`: every image the provider returned.
///
/// The endpoint's own `n` is overridden, so the argument always wins. An empty
/// vector is not returned: a request that produced no image is an error, the
/// same as the singular entry point.
pub async fn generate_many(
    endpoint: &ImageEndpoint,
    prompt: impl Into<String>,
    n: u32,
) -> AiResult<Vec<GeneratedImage>> {
    let mut endpoint = endpoint.clone();
    endpoint.n = Some(n.max(1));
    let images = generate_images_collect(&endpoint, &ImagesContext::from_prompt(prompt)).await?;
    if images.is_empty() {
        return Err(AiError::NonRetryable(
            "provider returned no image".to_owned(),
        ));
    }
    Ok(images)
}

/// Generate one image through [`ImageEndpoint::openai`], with no configuration.
///
/// The one-line entry point: the provider, base URL and model are the OpenAI
/// defaults, and the key comes from the normal credential chain (`auth.json`,
/// then `OPENAI_API_KEY`). Nothing is written to disk — the caller decides
/// whether `GeneratedImage::bytes` becomes a file, an upload or a memory-only
/// buffer.
///
/// A missing key is reported with the variable to set, not a bare "no API key".
///
/// # Errors
///
/// Returns [`AiError::Authentication`] when no credential can be resolved, and
/// the provider's own error (as [`AiError::NonRetryable`] or
/// [`AiError::Retryable`]) when the request is rejected. [`AiError::Aborted`]
/// survives as itself so an abort is distinguishable from a failure.
pub async fn generate(prompt: impl Into<String>) -> AiResult<GeneratedImage> {
    let endpoint = resolve_default_endpoint().await?;
    generate_image(&endpoint, prompt).await
}

/// The default endpoint [`generate`] would use.
///
/// Same resolution order as [`generate`], including `PIR_IMAGE_MODEL`. Exposed
/// so a front end can show or pre-validate the choice without sending a request
/// (the `pir image` command's `--dry-run`) instead of re-implementing the
/// provider order: adding a default provider stays one edit here.
pub async fn default_endpoint() -> AiResult<ImageEndpoint> {
    resolve_default_endpoint().await
}

/// Pick the endpoint [`generate`] uses.
///
/// Order, with no silent guessing past the first match:
///
/// 1. `PIR_IMAGE_MODEL=provider/id` names a catalog entry explicitly. This is
///    the only way to reach a non-default provider (OpenRouter, a gateway).
/// 2. Otherwise the first of `openai`, `google` whose credential resolves —
///    through the full chain, so a stored `auth.json` credential counts.
/// 3. Otherwise an authentication error naming the variables to set.
async fn resolve_default_endpoint() -> AiResult<ImageEndpoint> {
    if let Some(spec) = std::env::var("PIR_IMAGE_MODEL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        let (provider, model) = spec.split_once('/').ok_or_else(|| {
            AiError::NonRetryable(format!(
                "PIR_IMAGE_MODEL must be `provider/model` (got `{spec}`)"
            ))
        })?;
        let model = crate::ai::providers::catalog::load_image_model(provider, model)?;
        let Some(model) = model else {
            return Err(AiError::NonRetryable(format!(
                "PIR_IMAGE_MODEL names `{spec}`, which is not an image model in the catalog"
            )));
        };
        return Ok(ImageEndpoint {
            base_url: model.base_url.clone(),
            api: model.api,
            model_id: model.id.clone(),
            api_key: None,
            provider: model.provider.clone(),
            width: None,
            height: None,
            size: None,
            n: None,
            quality: None,
            background: None,
            output_format: None,
            negative_prompt: None,
            seed: None,
            headers: model.headers.clone().unwrap_or_default(),
            timeout_ms: None,
        });
    }
    for endpoint in [ImageEndpoint::openai(), ImageEndpoint::google()] {
        let model = endpoint.to_image_model()?;
        let options = endpoint.to_request_options();
        // The same chain the request will use (explicit → `auth.json` → env),
        // so a credential that resolves later cannot make the choice wrong.
        if crate::ai::images::resolve_image_api_key(&model, &options)
            .await
            .is_some()
        {
            return Ok(endpoint);
        }
    }
    Err(AiError::Authentication(
        "no image credential: set OPENAI_API_KEY (or GEMINI_API_KEY / GOOGLE_API_KEY), \
         or name a catalog model with PIR_IMAGE_MODEL=provider/id"
            .to_owned(),
    ))
}

/// The shared body of every singular/plural entry point: all decoded images.
async fn generate_images_collect(
    endpoint: &ImageEndpoint,
    context: &ImagesContext,
) -> AiResult<Vec<GeneratedImage>> {
    let model = endpoint.to_image_model()?;
    let options = endpoint.to_request_options();
    let result = crate::ai::images::generate_images_with(&model, context, &options).await;
    // An abort is not a provider failure: the caller cancelled, so it must not
    // be reported as a non-retryable error the caller then retries.
    if result.stop_reason == pir_ai_types::ImagesStopReason::Aborted {
        return Err(AiError::Aborted);
    }
    let inline: Vec<(String, String)> = result
        .output
        .iter()
        .filter_map(|block| match block {
            ImagesContent::Image { data, mime_type } => Some((data.clone(), mime_type.clone())),
            ImagesContent::Text { .. } => None,
        })
        .collect();
    if inline.is_empty() {
        // M78: a batch of remote links must ALL be fetched, not just the first.
        // `find_map` returned one URL and `vec![...]` collapsed the answer to a
        // single image, so a provider that returns several links (the plural
        // `generate_images` entry point) lost every image but the first.
        // Collect every link and download each one; a failed download fails
        // the batch (a partial image set would misreport the request).
        let remotes: Vec<String> = result
            .output
            .iter()
            .filter_map(|block| match block {
                ImagesContent::Text { text } if text.starts_with("http") => Some(text.clone()),
                _ => None,
            })
            .collect();
        if !remotes.is_empty() {
            let mut images = Vec::with_capacity(remotes.len());
            for url in remotes {
                let bytes = fetch_remote_image(&url, endpoint.timeout_ms).await?;
                let mime_type = sniff_mime(&url, &bytes);
                images.push(GeneratedImage {
                    bytes,
                    mime_type,
                    provider: result.provider.clone(),
                    model: result.model.clone(),
                });
            }
            return Ok(images);
        }
        return Err(match result.error_message {
            Some(message) => AiError::NonRetryable(message),
            None => AiError::NonRetryable("provider returned no image".to_owned()),
        });
    }
    let mut images = Vec::with_capacity(inline.len());
    for (data, mime_type) in inline {
        let bytes =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data.as_bytes())
                .map_err(|error| {
                    AiError::NonRetryable(format!("provider image is not valid base64: {error}"))
                })?;
        images.push(GeneratedImage {
            bytes,
            mime_type,
            provider: result.provider.clone(),
            model: result.model.clone(),
        });
    }
    Ok(images)
}

/// Download a provider-hosted image.
///
/// Bounded like any other provider call: a media link that never answers must
/// fail the generation rather than hang the caller, and a non-2xx response is
/// reported with the status so a retry decision stays possible.
///
/// The download goes through the shared provider transport rather than a fresh
/// `reqwest::Client`: the transport is where the agent's `httpProxy` setting and
/// `NO_PROXY` handling are applied, so a fresh client would silently ignore an
/// operator's proxy configuration and fail on a network that can only reach the
/// media host through it. `endpoint_timeout_ms` carries the caller's request
/// timeout; without one, the transport default applies.
async fn fetch_remote_image(url: &str, endpoint_timeout_ms: Option<u64>) -> AiResult<Vec<u8>> {
    let client = crate::ai::images::request_client(endpoint_timeout_ms, None, None)?;
    let no_hooks = pir_ai_types::ProviderStreamHooks::default();
    let headers = std::collections::BTreeMap::new();
    let mut received = Vec::new();
    let mut on_chunk = |chunk: &[u8]| {
        received.extend_from_slice(chunk);
        Ok(())
    };
    let request = crate::ai::transport::StreamingRequest::new(
        reqwest::Method::GET,
        url,
        &headers,
        None,
        &no_hooks,
    );
    match client
        .request_streaming(request, Vec::new(), &mut on_chunk)
        .await
    {
        Ok((status, _)) if (200..300).contains(&status) => {}
        Ok((status, _)) => {
            return Err(AiError::Retryable(format!(
                "image download returned HTTP {status}"
            )));
        }
        Err(error) => {
            return Err(match error {
                // A cancelled generation stays cancelled.
                AiError::Aborted => AiError::Aborted,
                other => {
                    AiError::Retryable(format!("image download failed: {}", other.user_message()))
                }
            });
        }
    }
    if received.is_empty() {
        return Err(AiError::Retryable(
            "image download returned no bytes".to_owned(),
        ));
    }
    Ok(received)
}

/// Media type for a downloaded image.
///
/// The bytes are the authority: a magic-byte sniff decides when it recognizes
/// the format. Only when it does not (an exotic or truncated body) does the
/// URL's *path* extension get a vote — and only the path, so a query string
/// like `?sig=.png` or an opaque media id cannot mislabel the result.
fn sniff_mime(url: &str, bytes: &[u8]) -> String {
    if bytes.starts_with(b"\x89PNG") {
        return "image/png".to_owned();
    }
    if bytes.starts_with(b"\xff\xd8") {
        return "image/jpeg".to_owned();
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_owned();
    }
    if bytes.starts_with(b"GIF8") {
        return "image/gif".to_owned();
    }
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    for (suffix, mime) in [
        (".png", "image/png"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".webp", "image/webp"),
        (".gif", "image/gif"),
    ] {
        if path.ends_with(suffix) {
            return mime.to_owned();
        }
    }
    // Unknown but non-empty: PNG is the format these APIs are asked for, and the
    // caller decodes by content anyway (a wrong label only affects diagnostics).
    "image/png".to_owned()
}

/// File extension for a generated image's media type.
///
/// Used wherever generated bytes become a file name: writing
/// `image-endpoint.png` for a JPEG response is the bug this avoids. A
/// parameterized type (`image/png; charset=…`) is accepted. Unknown or
/// non-image media types fall back to `png`, matching [`sniff_mime`]'s
/// default, so a caller always gets a usable name.
pub fn extension_for_generated_image(mime_type: &str) -> &'static str {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        _ => "png",
    }
}
