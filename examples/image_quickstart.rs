//! One line to an image: the shortest SDK path.
//!
//! `pir::sdk::generate` picks the model for you — `PIR_IMAGE_MODEL`
//! (`provider/id` from the catalog) when set, else the first shipped default
//! whose credential resolves (`openai`, then `google`). The key comes from the
//! normal chain (`auth.json`, then `OPENAI_API_KEY` / `GEMINI_API_KEY` /
//! `GOOGLE_API_KEY`).
//!
//! ```text
//! OPENAI_API_KEY=sk-... cargo run --example image_quickstart --features sdk
//! ```
//!
//! The result is bytes plus the MIME type they are in. This example writes one
//! file because that is what a person running it expects; a library that wants
//! the bytes in memory (to upload them, hash them, or hand them to a game
//! engine) does nothing with the return value but `.bytes`.

use pir::sdk::{extension_for_generated_image, generate};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "a single koi fish, side view, flat vector style, centered".to_owned());

    // The whole API: one prompt in, one image out.
    let image = generate(&prompt).await?;

    let path = format!("image.{}", extension_for_generated_image(&image.mime_type));
    std::fs::write(&path, image.bytes())?;
    println!(
        "wrote {path} ({} bytes, {}, {}/{})",
        image.bytes.len(),
        image.mime_type,
        image.provider,
        image.model
    );
    Ok(())
}
