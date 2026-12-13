//! Shared helpers for the SDK examples.
//!
//! This is a plain module, not an example target. Most of it now lives in the
//! crate itself, behind the `sdk-testkit` feature, so an embedder writing a
//! test does not copy it:
//!
//! - [`pir::sdk::testing`] — the scripted [`Provider`], the abortable
//!   gate, scripted assistant replies, and the mock model;
//! - this module re-exports those through their historical `common::` names,
//!   so the examples read as teaching material;
//! - what stays here is example-specific: [`EchoTool`] (a typed tool that
//!   demonstrates a live `ToolExecutionUpdate`), the tiny printing helpers,
//!   and [`run_big_stack`].
//!
//! Everything is offline and deterministic: no network, no API key, no
//! `~/.pi` state.

#![allow(dead_code)]

use serde_json::{json, Value};

use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, BoxFuture, ToolContext};

// The test doubles used to be implemented here; they now live in the crate
// (`sdk-testkit`). Re-exported so every example keeps its `common::` spelling;
// each example uses a different subset, hence the module-level allow.
#[allow(unused_imports)]
pub use pir::sdk::testing::{
    model, text_message, tool_calls_message, user_texts, AbortableProvider, ScriptedProvider,
};

// ---------------------------------------------------------------------------
// A typed tool with a live update
// ---------------------------------------------------------------------------

/// Echo a `text` argument. Sends one partial result through
/// [`ToolContext::update_channel`] before returning, which the SDK surfaces as
/// `SdkEvent::ToolExecutionUpdate`.
pub struct EchoTool;

impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the provided text back to the model"
    }

    fn parameters(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Text to echo" }
            },
            "required": ["text"]
        }))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let text = args["text"].as_str().unwrap_or_default().to_owned();
        let update = ctx.update_channel();

        Box::pin(async move {
            if let Some(update) = update {
                update(json!({
                    "content": [{ "type": "text", "text": format!("echoing: {text}") }],
                    "isError": false
                }));
            }
            // A real tool would await I/O here; the sleep keeps the update and
            // the end event visibly separate for the streaming example.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            ToolResult::ok(format!("echoed: {text}"))
        })
    }
}

// ---------------------------------------------------------------------------
// Small printing helpers
// ---------------------------------------------------------------------------

/// Run one prompt and return its [`AgentOutcome`](pir::sdk::AgentOutcome).
///
/// A thin convenience for the examples: `Agent::prompt` already runs on the
/// SDK's dedicated worker thread, so no caller-side stack setup is involved.
pub async fn prompt_outcome(
    agent: &pir::sdk::Agent,
    text: impl Into<String>,
) -> Result<pir::sdk::AgentOutcome, pir::sdk::SdkError> {
    agent.prompt(text).await
}

pub fn print_usage(agent: &pir::sdk::Agent) {
    let usage = agent.usage_totals();
    println!(
        "[usage] turns={} total_tokens={}",
        usage.turns, usage.total_tokens
    );
}

// ---------------------------------------------------------------------------
// Example entry point
// ---------------------------------------------------------------------------

/// Run one example's async body on a thread with a 64 MiB stack.
///
/// Kept for the examples that still use it, but **no longer required**: since
/// `Agent::prompt` runs the session on the SDK's own 16 MiB worker thread and
/// `prompt_stream` always did, a plain `#[tokio::main]` is enough. The newer
/// examples (`quickstart`, `tools`, `streaming`, `control`) use the default
/// runtime to show that.
pub fn run_big_stack<F>(future: F) -> std::process::ExitCode
where
    F: std::future::Future<Output = std::process::ExitCode> + Send + 'static,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build the example tokio runtime");
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || runtime.block_on(future))
        .expect("spawn the example big-stack thread")
        .join()
        .expect("the example thread panicked")
}
