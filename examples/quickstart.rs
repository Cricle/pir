//! The smallest useful pir SDK program: one prompt, one text answer.
//!
//! No network, no API key, no `provider-*` cargo feature, no `mod common`, no
//! big-stack wrapper. The scripted provider is the crate's own test double
//! (`pir::sdk::testing`); replace it with your backend and the rest is
//! unchanged.
//!
//! ```text
//! cargo run --example quickstart --no-default-features \
//!   --features "sdk,sdk-testkit"
//! ```

use pir::sdk::testing::{text_message, ScriptedProvider};
use pir::sdk::{AgentBuilder, SdkError};

#[tokio::main]
async fn main() -> Result<(), SdkError> {
    // One scripted reply. `with_registry` dispatches straight to this
    // provider: no models.json, no catalog, no auth.
    let (registry, model) =
        ScriptedProvider::registry(vec![text_message("Hello from the pir SDK.")]);

    // `hermetic()` = no session file + no compaction + thinking off, i.e. one
    // request and one answer. `ask()` returns the answer text directly.
    let agent = AgentBuilder::new()
        .with_registry(registry, model)
        .system_prompt("You are a tiny offline example agent.")
        .hermetic()
        .build()
        .await?;

    let answer = agent.ask("Say hello.").await?;
    println!("assistant: {answer}");

    agent.shutdown().await?;
    Ok(())
}
