//! Define your own evidence-driven agent.
//!
//! An *evidence-driven* mode cannot report done on the model's word alone: the
//! model must delegate the work, have an independent judge look at the result,
//! and submit a verdict that the settle gate checks. `foreman` is one such
//! mode; this example defines another from scratch — a mode plugin, a `worker`
//! agent and an `auditor` judge, none of them built in — and runs it through
//! the real SDK loop with the real `subagent` tool.
//!
//! The mode opts into the shared procedure with `evidence_with_procedure`, so
//! its prompt is left empty: the delegate → judge → submit contract is written
//! for this mode's own judge and tool. A `prompt` would be appended after it,
//! for whatever is specific to the mode.
//!
//! ```text
//! cargo run --example evidence_mode --no-default-features \
//!   --features "sdk,sdk-testkit,subagent"
//! ```
//!
//! A scripted provider stands in for the model. It reads its own transcript and
//! plays the part a real model would: delegate, wait for the gate, call the
//! judge, submit, finish. The judge is a real subagent child, so the run is
//! offline and deterministic but exercises the whole gate.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::ThinkingLevel;
use pir::ai::types::{
    AssistantMessage, ContentBlock, Context, Message, Model, StopReason, StreamOptions,
    TerminalReason, TextContent, ToolCall, Usage,
};
use pir::plugins::mode_registry::{EvidenceSpec, ModeDefinition};
use pir::plugins::{AgentPlugin, EventInterest, PluginInfo, RegistrationContext};
use pir::sdk::{Agent, AgentBuilder, SdkError, SessionMode};

// ---------------------------------------------------------------------------
// The mode
// ---------------------------------------------------------------------------

/// The mode's prompt section key. Two modes must not share one.
const AUDIT_SECTION: &str = "audit_mode";

/// A third-party evidence mode: read-only at the top, delegating every change
/// to a worker, and judged by `auditor`.
struct AuditModePlugin;

impl AgentPlugin for AuditModePlugin {
    fn info(&self) -> &PluginInfo {
        static INFO: std::sync::OnceLock<PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| PluginInfo::inline("audit-evidence-mode"))
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_mode(
            ModeDefinition::new("audit", AUDIT_SECTION, |_| String::new())
                // `subagent` is listed because this mode delegates; the
                // evidence tool is admitted by the evidence spec itself.
                .read_only(&["read", "grep", "find", "ls", "subagent"])
                // Children are this mode's workers.
                .delegates()
                // The gate, plus the shared procedure written for this mode's
                // own judge and tool. Use `.evidence(spec)` instead to word
                // the whole contract yourself.
                .evidence_with_procedure(EvidenceSpec {
                    tool: "submit_evidence",
                    judge_agent: "auditor",
                })
                .switch_message("Audit mode enabled."),
        );
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::None
    }
}

// ---------------------------------------------------------------------------
// A scripted model that plays the parent's part
// ---------------------------------------------------------------------------

/// A marker only the judge's child session carries, so the provider can tell a
/// judge request from a parent request.
const AUDITOR_MARKER: &str = "YOU-ARE-THE-AUDITOR";

/// What the judge replies. It reaches the parent as the `subagent` result.
const AUDITOR_REPLY: &str = "PASS — the delivered file satisfies the checklist.";

/// Plays the parent by reading its own transcript, the way a real model does.
/// `subagent` runs in the background, so a delegation ends the turn at once and
/// the settle gate answers; the next step follows from what already happened.
struct EvidenceProvider {
    parent_turns: Arc<AtomicUsize>,
    judge_calls: Arc<AtomicUsize>,
}

impl Provider for EvidenceProvider {
    fn id(&self) -> &str {
        // The registry routes a request by the model's provider id, so this
        // must equal the model's `provider` below.
        "scripted"
    }

    fn name(&self) -> &str {
        "Scripted evidence provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![scripted_model()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let is_judge = context
            .system_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.contains(AUDITOR_MARKER))
            || context.messages.iter().any(|message| {
                matches!(message, Message::User(user) if user.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text(text) if text.text.contains(AUDITOR_MARKER))
                }))
            });
        let message = if is_judge {
            self.judge_calls.fetch_add(1, Ordering::SeqCst);
            reply(vec![text(AUDITOR_REPLY)], StopReason::Stop)
        } else {
            self.parent_turns.fetch_add(1, Ordering::SeqCst);
            parent_reply(&context)
        };
        let stream = AssistantMessageEventStream::new();
        let producer = stream.clone();
        tokio::spawn(async move {
            producer.push(AssistantMessageEventStream::done_event(
                TerminalReason::Stop,
                message,
            ));
        });
        stream
    }
}

/// The parent's next move, decided from its transcript.
fn parent_reply(context: &Context) -> AssistantMessage {
    let mut worker_ran = false;
    let mut gate_asked = false;
    let mut judge_ran = false;
    let mut submitted = false;
    for message in &context.messages {
        let texts: Vec<String> = match message {
            Message::User(user) => user
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect(),
            // The judge's reply is the tool result's own text, so reading the
            // result body is how the parent knows the judge has run.
            Message::ToolResult(result) => {
                worker_ran |= result.tool_name == "subagent";
                submitted |= result.tool_name == "submit_evidence";
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let joined = texts.join("\n");
        gate_asked |= joined.contains("EVIDENCE GATE") || joined.contains("FOREMAN GATE");
        judge_ran |= joined.contains(AUDITOR_REPLY);
    }

    if !worker_ran {
        call(
            "worker",
            "subagent",
            &[("agent", "worker"), ("task", "write the file")],
        )
    } else if !gate_asked || submitted {
        // The worker's turn just ended (the gate answers next), or the verdict
        // is in: end the turn and let the settle gate decide.
        reply(vec![text("accepted")], StopReason::Stop)
    } else if judge_ran {
        call(
            "evidence",
            "submit_evidence",
            &[
                ("verdict", "pass"),
                ("summary", "the auditor accepted the delivered file"),
            ],
        )
    } else {
        call(
            "auditor",
            "subagent",
            &[("agent", "auditor"), ("task", "audit the file")],
        )
    }
}

fn text(value: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: value.to_owned(),
        text_signature: None,
    })
}

/// A reply that asks for one tool call with string arguments.
fn call(id: &str, tool: &str, arguments: &[(&str, &str)]) -> AssistantMessage {
    let arguments: BTreeMap<String, serde_json::Value> = arguments
        .iter()
        .map(|(key, value)| ((*key).to_owned(), serde_json::Value::from(*value)))
        .collect();
    reply(
        vec![ContentBlock::ToolCall(ToolCall {
            id: id.to_owned(),
            name: tool.to_owned(),
            arguments,
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        })],
        StopReason::ToolUse,
    )
}

fn reply(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        api: "scripted".into(),
        provider: "scripted".into(),
        model: "scripted-model".into(),
        content,
        stop_reason,
        usage: Usage {
            input: 10,
            output: 2,
            total_tokens: 12,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

fn scripted_model() -> Model {
    // The public constructor fills in the cost, window and limit fields a
    // hand-written `Model { .. }` would have to list.
    pir::ai::providers::construction::model(pir::ai::providers::construction::ModelSpec {
        provider: "scripted",
        id: "scripted-model",
        name: "Scripted model",
        api: "scripted",
        base_url: "http://127.0.0.1:1",
        context_window: 8_192,
        max_tokens: 512,
        input: vec!["text"],
    })
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

fn main() -> std::process::ExitCode {
    common::run_big_stack(async {
        if let Err(error) = run().await {
            eprintln!("error: {error:?}");
            return std::process::ExitCode::FAILURE;
        }
        std::process::ExitCode::SUCCESS
    })
}

async fn run() -> Result<(), SdkError> {
    // Everything lives in one disposable directory: the agents, the session,
    // and the workspace the worker writes into. The name carries the process
    // id AND the time, so two runs never share a session directory — the mode
    // is persisted with the session, and a reused one would start already in
    // `audit`.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir: PathBuf =
        std::env::temp_dir().join(format!("pir-sdk-evidence-{}-{stamp}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let agents_dir = dir.join("agent").join("agents");
    std::fs::create_dir_all(&agents_dir)?;
    // A user agents directory REPLACES the built-in set (scout, planner,
    // reviewer, worker), so the worker has to be defined here as well. That is
    // also what makes this a genuinely third-party setup: neither the worker
    // nor the judge is a built-in agent.
    std::fs::write(
        agents_dir.join("auditor.md"),
        format!(
            "---\nname: auditor\ndescription: Audits delivered work\n---\n{AUDITOR_MARKER}\nReply \
             PASS on the first line when the work is acceptable, then the evidence you checked.\n"
        ),
    )?;
    std::fs::write(
        agents_dir.join("worker.md"),
        "---\nname: worker\ndescription: Does the work\ntools: write, read, bash\n---\nDo the task \
         and reply done.\n",
    )?;

    let parent_turns = Arc::new(AtomicUsize::new(0));
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(EvidenceProvider {
        parent_turns: Arc::clone(&parent_turns),
        judge_calls: Arc::clone(&judge_calls),
    }));
    let model = scripted_model();

    let agent: Agent = AgentBuilder::new()
        .with_registry(Arc::new(registry), model)
        .agent_dir(dir.join("agent"))
        .cwd(dir.clone())
        .session(SessionMode::Dir(dir.join("sessions")))
        .system_prompt("You are a tiny offline example agent.")
        .with_plugin(Arc::new(AuditModePlugin))
        // The mode host (the `/mode` command, the gate, the journal) and the
        // delegation tool the mode is built on.
        .builtin("mode")
        .builtin("subagent")
        // Not `.hermetic()`: that also calls `no_session()`, and the gate's
        // continuation needs a session to resume into. Keep the session and
        // take only the two offline determinism settings.
        .no_compaction()
        .thinking_level(ThinkingLevel::Off)
        .build()
        .await?;

    println!(
        "mode at start: {}",
        agent.current_mode().as_deref().unwrap_or("none")
    );
    agent.set_mode(Some("audit")).await?;
    println!(
        "mode after set:  {}",
        agent.current_mode().as_deref().unwrap_or("none")
    );

    // The evidence tool is offered to the model only because this mode names
    // it; delegation stays available.
    let mut tools: Vec<String> = agent.tools().into_iter().map(|tool| tool.name).collect();
    tools.sort();
    println!("tools the model can see: {}", tools.join(", "));
    println!();

    println!("running the task (delegate -> judge -> submit)...");
    let outcome = agent
        .prompt("Deliver the file and have it audited.")
        .await?;
    println!("assistant: {}", outcome.message_text().unwrap_or_default());
    println!();

    // The gate held the run until the judge had passed and a verdict was in:
    // the submission executed as a real tool call, and the model then reached
    // its final turn instead of being sent back by the gate.
    let mut ran: Vec<&str> = outcome
        .tool_results
        .iter()
        .map(|result| result.tool_name.as_str())
        .collect();
    ran.sort();
    println!("tools that ran: {}", ran.join(", "));
    println!(
        "model requests: {} parent, {} judge",
        parent_turns.load(Ordering::SeqCst),
        judge_calls.load(Ordering::SeqCst)
    );

    // The whole contract, checked: the judge really ran as a subagent child,
    // the verdict was submitted as a tool call, and the model then reached its
    // final turn instead of being sent back by the gate.
    let verified = ran.contains(&"submit_evidence")
        && judge_calls.load(Ordering::SeqCst) == 1
        && outcome.message_text().as_deref() == Some("accepted");
    println!();
    println!("verified: {verified}");
    if !verified {
        return Err(SdkError::Session(
            "the run did not pass the evidence gate".to_owned(),
        ));
    }
    agent.shutdown().await?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
