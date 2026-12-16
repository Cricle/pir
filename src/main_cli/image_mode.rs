//! `pir image`: generate an image from a prompt, or list the image models.
//!
//! The subcommand is the CLI face of the SDK's zero-configuration image path
//! (`sdk::generate_image` / `ImageEndpoint`). It shares that path's credential
//! chain and catalog lookups rather than re-resolving either:
//!
//! * a `--model provider/id` (or `PIR_IMAGE_MODEL`) resolves through
//!   `catalog::load_image_model`;
//! * without one, the endpoint is the first default the credential chain can
//!   actually authenticate, which is what `sdk::generate` does internally.
//!
//! Only the CLI decides *where bytes go* (`--out`, or a generated file name),
//! which is exactly the decision the SDK leaves to its caller.

use super::*;

use pir::coding_agent::cli::ImageCommand;

/// `pir image <subcommand>`, or the bare `pir image` help.
pub(super) async fn run_image_command(subcommand: &ImageCommand) -> Result<()> {
    match subcommand {
        ImageCommand::Models => print_models(),
        ImageCommand::Generate {
            prompt,
            out,
            model,
            size,
            n,
            quality,
            background,
            negative,
            seed,
            dry_run,
        } => {
            generate(GenerateRequest {
                prompt: prompt.clone(),
                out: out.clone(),
                model: model.clone(),
                size: size.clone(),
                n: *n,
                quality: quality.clone(),
                background: background.clone(),
                negative: negative.clone(),
                seed: *seed,
                dry_run: *dry_run,
            })
            .await
        }
    }
}

/// One `pir image generate` invocation, assembled so the endpoint can be built
/// (and a dry run printed) without sending a request.
struct GenerateRequest {
    prompt: Option<String>,
    out: Option<std::path::PathBuf>,
    model: Option<String>,
    size: Option<String>,
    n: Option<u32>,
    quality: Option<String>,
    background: Option<String>,
    negative: Option<String>,
    seed: Option<u64>,
    dry_run: bool,
}

/// Parse `WIDTHxHEIGHT` (also accepts `WIDTH×HEIGHT` and `WIDTH*HEIGHT`).
///
/// Neither dimension may be zero: a provider treats 0 as "unset", so a typo
/// would silently fall back to the model's default size instead of failing.
fn parse_size(size: &str) -> Result<(u32, u32)> {
    let separator = size
        .find(['x', 'X', '×', '*'])
        .ok_or_else(|| anyhow::anyhow!("`--size` must be WIDTHxHEIGHT (got `{size}`)"))?;
    let width: u32 = size[..separator]
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("`--size` width is not a number (got `{size}`)"))?;
    let rest = size[separator..].trim_start_matches(['x', 'X', '×', '*']);
    let height: u32 = rest
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("`--size` height is not a number (got `{size}`)"))?;
    if width == 0 || height == 0 {
        return Err(anyhow::anyhow!(
            "`--size` needs both dimensions above zero (got `{size}`)"
        ));
    }
    Ok((width, height))
}

/// Build the endpoint a `generate` run uses.
///
/// `--model` wins over `PIR_IMAGE_MODEL` (an explicit flag beats ambient
/// configuration). A named model must exist in the catalog: a typo should say so
/// rather than silently fall back to a default the user did not ask for.
async fn resolve_endpoint(
    model: Option<&str>,
    request: &GenerateRequest,
) -> Result<pir::sdk::ImageEndpoint> {
    let mut endpoint = match model {
        Some(spec) => endpoint_for_model(spec)?,
        None => match std::env::var("PIR_IMAGE_MODEL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            Some(spec) => endpoint_for_model(&spec)?,
            // No explicit choice: reuse the SDK's own resolution so the CLI and
            // `sdk::generate` never disagree about which provider is default.
            None => default_endpoint().await?,
        },
    };
    if let Some(size) = request.size.as_deref() {
        let (width, height) = parse_size(size)?;
        endpoint = endpoint.with_size(width, height);
    }
    if let Some(n) = request.n {
        endpoint = endpoint.with_n(n.max(1));
    }
    if let Some(quality) = request.quality.as_deref() {
        endpoint = endpoint.with_quality(quality);
    }
    if let Some(background) = request.background.as_deref() {
        endpoint = endpoint.with_background(background);
    }
    if let Some(negative) = request.negative.as_deref() {
        endpoint = endpoint.with_negative_prompt(negative);
    }
    if let Some(seed) = request.seed {
        endpoint = endpoint.with_seed(seed);
    }
    Ok(endpoint)
}

/// The endpoint for one `provider/id` catalog entry.
fn endpoint_for_model(spec: &str) -> Result<pir::sdk::ImageEndpoint> {
    let (provider, model_id) = spec
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("`--model` must be `provider/model` (got `{spec}`)"))?;
    let model = pir::ai::providers::catalog::load_image_model(provider, model_id)
        .map_err(|error| anyhow::anyhow!("catalog lookup for `{spec}` failed: {error}"))?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "`{spec}` is not an image model in the catalog; run `pir image models` to list them"
            )
        })?;
    let mut endpoint = pir::sdk::ImageEndpoint::new(model.base_url, model.api, model.id);
    endpoint.provider = model.provider;
    if let Some(headers) = model.headers {
        endpoint.headers = headers;
    }
    Ok(endpoint)
}

/// The default endpoint: whichever of the shipped defaults the credential chain
/// can authenticate.
///
/// Calls the SDK resolver rather than repeating its order here, so adding a
/// default provider is one edit in `sdk::image`.
async fn default_endpoint() -> Result<pir::sdk::ImageEndpoint> {
    pir::sdk::default_endpoint()
        .await
        .map_err(|error| anyhow::anyhow!(error.user_message().to_owned()))
}

/// `pir image models`: every catalog image model with its credential status.
fn print_models() -> Result<()> {
    let mut found = 0usize;
    for provider in pir::ai::providers::catalog::catalog_provider_ids() {
        let models = pir::ai::providers::catalog::image_models_for_provider(&provider)
            .map_err(|error| anyhow::anyhow!("catalog parse for `{provider}` failed: {error}"))?;
        if models.is_empty() {
            continue;
        }
        for model in models {
            found += 1;
            let key = pir::ai::images::resolve_api_key_with_env(&model.provider, None, None);
            let status = match key {
                Some(_) => "key: yes",
                None => "key: no",
            };
            println!(
                "{}/{}  ({}, {})",
                model.provider,
                model.id,
                model.api.wire_name(),
                status
            );
        }
    }
    if found == 0 {
        // The `catalog` feature is implied by `sdk`; an empty list means the
        // build or the embedded resources are off, not that the user did
        // something wrong.
        println!("No image models in the catalog for this build.");
    } else {
        println!(
            "\nKey sources: OPENAI_API_KEY, GEMINI_API_KEY / GOOGLE_API_KEY, OPENROUTER_API_KEY."
        );
        println!("`pir auth login <provider>` stores a credential instead of an env var.");
    }
    Ok(())
}

/// The output path for image `index` (0-based) of `total`.
///
/// `--out` with one image is the exact path. With several it becomes a stem
/// (`out-1.png`, `out-2.png`), so a multi-image run never overwrites the same
/// file. Without `--out` the name is `image-<unix-millis>` plus the extension
/// the returned MIME type implies.
fn output_path(
    out: Option<&std::path::Path>,
    index: usize,
    total: usize,
    mime_type: &str,
) -> std::path::PathBuf {
    let extension = pir::sdk::extension_for_generated_image(mime_type);
    match out {
        Some(path) if total <= 1 => path.to_path_buf(),
        Some(path) => {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".to_owned());
            let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
            parent.join(format!("{stem}-{}.{extension}", index + 1))
        }
        None => {
            let millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0);
            std::path::PathBuf::from(format!("image-{millis}.{extension}"))
        }
    }
}

/// `pir image generate`.
async fn generate(request: GenerateRequest) -> Result<()> {
    let Some(prompt) = request
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
    else {
        return Err(anyhow::anyhow!(
            "`pir image generate` needs `--prompt <TEXT>` (what to draw)"
        ));
    };
    let endpoint = resolve_endpoint(request.model.as_deref(), &request).await?;
    if request.dry_run {
        // Offline: print what would be sent and stop. This is the seam the
        // tests drive, so a configuration can be checked with no network and
        // no credential.
        println!("provider: {}", endpoint.provider);
        println!("api:      {}", endpoint.api.wire_name());
        println!("model:    {}", endpoint.model_id);
        println!("base url: {}", endpoint.base_url);
        match (endpoint.width, endpoint.height) {
            (Some(width), Some(height)) => println!("size:     {width}x{height}"),
            _ => println!("size:     (provider default)"),
        }
        if let Some(n) = endpoint.n {
            println!("n:        {n}");
        }
        if let Some(quality) = endpoint.quality.as_deref() {
            println!("quality:  {quality}");
        }
        if let Some(background) = endpoint.background.as_deref() {
            println!("background: {background}");
        }
        if let Some(seed) = endpoint.seed {
            println!("seed:     {seed}");
        }
        println!("prompt:   {prompt}");
        return Ok(());
    }
    let count = endpoint.n.unwrap_or(1).max(1);
    // Progress goes to stderr so stdout stays a clean, parseable result line.
    eprintln!(
        "generating {count} image(s) via {} ({})…",
        endpoint.provider, endpoint.model_id
    );
    // One code path whether the run asked for one image or several: the
    // plural wrapper overrides `n` from its argument, and this command always
    // knows the count.
    let images = pir::sdk::generate_many(&endpoint, prompt, count)
        .await
        .map_err(|error| anyhow::anyhow!(error.user_message().to_owned()))?;
    let total = images.len();
    for (index, image) in images.iter().enumerate() {
        let path = output_path(request.out.as_deref(), index, total, &image.mime_type);
        // The parent may not exist; creating it is friendlier than a bare
        // `No such file or directory` for a nested `--out`.
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| anyhow::anyhow!("cannot create {}: {error}", parent.display()))?;
        }
        std::fs::write(&path, &image.bytes)
            .map_err(|error| anyhow::anyhow!("cannot write {}: {error}", path.display()))?;
        println!(
            "{} ({} bytes, {}, {}/{})",
            path.display(),
            image.bytes.len(),
            image.mime_type,
            image.provider,
            image.model
        );
    }
    Ok(())
}
