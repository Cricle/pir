//! Generate one image through an explicit endpoint — no configuration at all.
//!
//! This program touches neither the agent directory (`~/.pi/agent`) nor
//! `models.json` nor `auth.json`: everything the request needs is the
//! `ImageEndpoint` below. That is the point of the SDK surface — an embedder
//! (a game generator, a batch job, a test) should not have to set up a pi
//! environment before it can draw a picture.
//!
//! Run it against any OpenAI-shaped endpoint:
//!
//! ```text
//! OPENAI_API_KEY=sk-... cargo run --example image_endpoint --features sdk
//! ```
//!
//! Or point it at an OpenAI-compatible gateway by overriding both values:
//!
//! ```text
//! IMAGE_BASE_URL=https://api.example.com/v1 \
//! IMAGE_MODEL=some-image-model \
//! IMAGE_API_KEY=sk-... \
//! cargo run --example image_endpoint --features sdk
//! ```
//!
//! For Imagen, set `IMAGE_API=google-imagen`, a Google base URL and an Imagen
//! model id; the key then comes from `GEMINI_API_KEY` / `GOOGLE_API_KEY` unless
//! `IMAGE_API_KEY` is set.
//!
//! The shortest form of the same thing is `pir::sdk::generate(prompt)` (see the
//! `image_quickstart` example): one call, the shipped default, no endpoint to
//! assemble. This example stays at the endpoint level because it shows the
//! knobs (size, background, provider override) the one-liner hides.

use pir::sdk::{extension_for_generated_image, generate_image, ImageApi, ImageEndpoint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api = match std::env::var("IMAGE_API")
        .unwrap_or_else(|_| "openai-images".to_owned())
        .as_str()
    {
        "google-imagen" => ImageApi::GoogleImagen,
        "openai-images" => ImageApi::OpenAiImages,
        other => return Err(format!("unknown IMAGE_API `{other}`").into()),
    };
    let base_url = std::env::var("IMAGE_BASE_URL").unwrap_or_else(|_| match api {
        ImageApi::GoogleImagen => pir::sdk::GOOGLE_IMAGE_BASE_URL.to_owned(),
        _ => pir::sdk::OPENAI_IMAGE_BASE_URL.to_owned(),
    });
    let model_id = std::env::var("IMAGE_MODEL").unwrap_or_else(|_| match api {
        ImageApi::GoogleImagen => pir::sdk::GOOGLE_IMAGE_MODEL.to_owned(),
        _ => pir::sdk::OPENAI_IMAGE_MODEL.to_owned(),
    });

    let mut endpoint = ImageEndpoint::new(base_url, api, model_id)
        .with_size(1024, 1024)
        // A sprite pipeline wants a transparent background where the provider
        // supports one; a plain illustration is opaque.
        .with_background("transparent");
    if let Ok(key) = std::env::var("IMAGE_API_KEY") {
        endpoint = endpoint.with_api_key(key);
    }

    let prompt = std::env::var("IMAGE_PROMPT").unwrap_or_else(|_| {
        "a single koi fish sprite, side view, flat vector style, centered, \
         isolated on a plain background"
            .to_owned()
    });

    println!(
        "generating via {} ({}) …",
        endpoint.base_url, endpoint.model_id
    );
    let image = generate_image(&endpoint, prompt).await?;
    // The extension follows the returned MIME type: hard-coding `.png` here
    // would write a JPEG payload into a file named `.png`.
    let path = std::env::var("IMAGE_OUT").unwrap_or_else(|_| {
        format!(
            "image-endpoint.{}",
            extension_for_generated_image(&image.mime_type)
        )
    });
    std::fs::write(&path, &image.bytes)?;
    println!(
        "wrote {path} ({} bytes, {}, {}/{})",
        image.bytes.len(),
        image.mime_type,
        image.provider,
        image.model
    );
    Ok(())
}
