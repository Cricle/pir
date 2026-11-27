//! B2 go/no-go: can one budget span several phases without reaching into
//! `agent_loop`'s internals?
//!
//! The 0.3.4 plan makes this the gate for the whole milestone: if a two-phase
//! task cannot share one budget through public API, the "second harness"
//! warning in `docs/durable-spec.md:18` is real and the task has to move
//! *inside* the loop instead. So this measures the seam rather than the
//! feature — it drives the loop exactly the way a durable phase handler would
//! and reads only what the loop already returns.
//!
//! The seam is two public facts:
//!
//! 1. [`LoopDeps::max_turns`] and [`LoopDeps::max_total_tokens`] are inputs, so a
//!    caller can hand a phase *what is left* of a task-wide budget.
//! 2. [`LoopResult`] reports `turns` and `usage_total` for the run, so the
//!    caller can subtract a finished phase's spend from the budget it passed
//!    in.
//!
//! Together those make the budget arithmetic a caller-side subtraction. No
//! loop field is consulted, no `usage_total` accumulator is read mid-run, and
//! `agent_loop.rs` is untouched by this test.
//!
//! What the test pins:
//!
//! * phase 2 is handed exactly `budget - phase 1 spend` (not the full budget);
//! * a task-wide `max_total_tokens` stops the *task*, even though each phase
//!   on its own would have stayed under it;
//! * `max_turns` is per run, so a task's turn budget has to be enforced the
//!   same way — this is the one place the seam constrains the design.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pir::agent::agent_loop::{run, LoopDeps, LoopResult, StreamFn};
use pir::agent::tool_execution::ToolRegistry;
use pir::ai::types::{AssistantMessage, ContentBlock, Context, StopReason, TextContent, Usage};

fn assistant(content: Vec<ContentBlock>, stop_reason: StopReason, tokens: u64) -> AssistantMessage {
    AssistantMessage {
        api: "fake-api".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        content,
        stop_reason,
        timestamp: 1,
        usage: Usage {
            input: tokens / 2,
            output: tokens - tokens / 2,
            total_tokens: tokens,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

fn text(content: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: content.into(),
        text_signature: None,
    })
}

/// A stream that answers once and stops, spending `per_turn` tokens. Built
/// per run because `StreamFn` is a boxed closure and is not cloneable; each
/// phase gets its own loop anyway, so a fresh stream is the honest shape.
fn one_turn_stream(per_turn: u64) -> StreamFn {
    Box::new(move |_request| {
        let message = assistant(vec![text("phase done")], StopReason::Stop, per_turn);
        Box::pin(async move { message })
    })
}

/// One phase of a task: everything the durable side would hand the loop.
struct Phase {
    /// The remaining budget *before* this phase runs.
    budget: TaskBudget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TaskBudget {
    max_turns: u64,
    max_tokens: u64,
}

/// What a phase produced, in the shape a task record would commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhaseOutcome {
    turns: u64,
    tokens: u64,
}

/// A tool that answers with a fixed text, so a phase can take a second turn.
struct EchoTool;

impl pir::agent::tool_execution::AgentTool for EchoTool {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn description(&self) -> &'static str {
        "answers with a fixed text"
    }

    fn run(
        &self,
        _args: &serde_json::Value,
        _ctx: &pir::agent::tool_execution::ToolContext,
    ) -> pir::agent::tool_execution::BoxFuture<'static, pir::agent::tool_batch::ToolResult> {
        Box::pin(async { pir::agent::tool_batch::ToolResult::ok("echoed") })
    }
}

/// Run one phase with only the budget it is handed — the whole of the durable
/// side's engine call.
async fn run_phase(phase: &Phase, per_turn: u64) -> (LoopResult, PhaseOutcome) {
    run_with_stream(phase, one_turn_stream(per_turn)).await
}

/// The same call, but with a stream whose first turn asks for a tool, so the
/// loop takes a second turn. Two turns are what makes the loop's
/// *between-turns* token check observable at all: a single-turn phase ends
/// before the next iteration reads `token_budget_hit`.
async fn run_multi_turn_phase(phase: &Phase, per_turn: u64) -> (LoopResult, PhaseOutcome) {
    let turns = Arc::new(AtomicUsize::new(0));
    let stream: StreamFn = Box::new(move |_request| {
        let index = turns.fetch_add(1, Ordering::SeqCst);
        let message = if index == 0 {
            assistant(
                vec![ContentBlock::ToolCall(pir::ai::types::ToolCall {
                    id: "call-1".into(),
                    name: "echo".into(),
                    arguments: std::collections::BTreeMap::new(),
                    thought_signature: None,
                    namespace: None,
                    arguments_error: None,
                })],
                StopReason::ToolUse,
                per_turn,
            )
        } else {
            assistant(vec![text("done")], StopReason::Stop, per_turn)
        };
        Box::pin(async move { message })
    });
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EchoTool));
    run_with_stream_and_tools(phase, stream, Arc::new(tools)).await
}

/// The one place a phase's budget becomes loop inputs.
async fn run_with_stream(phase: &Phase, stream: StreamFn) -> (LoopResult, PhaseOutcome) {
    run_with_stream_and_tools(phase, stream, Arc::new(ToolRegistry::new())).await
}

async fn run_with_stream_and_tools(
    phase: &Phase,
    stream: StreamFn,
    tools: Arc<ToolRegistry>,
) -> (LoopResult, PhaseOutcome) {
    let result = run(
        LoopDeps {
            stream,
            tools,
            max_turns: phase.budget.max_turns.max(1) as usize,
            max_total_tokens: phase.budget.max_tokens,
            ..LoopDeps::default()
        },
        Context::default(),
        None,
    )
    .await;
    let outcome = PhaseOutcome {
        turns: result.turns as u64,
        tokens: result.usage_total,
    };
    (result, outcome)
}

/// Subtract a finished phase's spend: the task-wide budget arithmetic, done
/// entirely from what the loop returned.
fn debit(budget: TaskBudget, spent: PhaseOutcome) -> TaskBudget {
    TaskBudget {
        max_turns: budget.max_turns.saturating_sub(spent.turns),
        max_tokens: budget.max_tokens.saturating_sub(spent.tokens),
    }
}

/// The go/no-go: two phases, one budget, phase 2 sees what phase 1 left.
#[tokio::test(flavor = "current_thread")]
async fn two_phases_share_one_budget_and_phase_two_sees_what_is_left() {
    let total = TaskBudget {
        max_turns: 10,
        max_tokens: 1_000,
    };
    let per_turn = 300;

    let (first_result, first_spent) = run_phase(&Phase { budget: total }, per_turn).await;
    assert_eq!(
        first_spent.tokens, per_turn,
        "phase 1 must report the tokens it actually spent (LoopResult.usage_total): {first_result:?}"
    );
    assert_eq!(first_spent.turns, 1, "phase 1 ran one turn");

    let remaining = debit(total, first_spent);
    assert_eq!(
        remaining,
        TaskBudget {
            max_turns: 9,
            max_tokens: 700
        },
        "the debit is plain subtraction over the loop's own report"
    );

    let (_second_result, second_spent) = run_phase(&Phase { budget: remaining }, per_turn).await;
    assert_eq!(
        second_spent.tokens, per_turn,
        "phase 2 was under the remaining 700, so it ran a full turn"
    );

    // Across both phases the task spent 600 of its 1,000 — under budget, and
    // observable without ever reading an accumulator inside the loop.
    let after = debit(remaining, second_spent);
    assert_eq!(
        after,
        TaskBudget {
            max_turns: 8,
            max_tokens: 400
        }
    );
    assert!(
        after.max_tokens < total.max_tokens,
        "the task-wide budget must be smaller after two phases; a per-phase \
         budget that reset would leave it at {}",
        total.max_tokens
    );
}

/// A task-wide token budget is checked **between turns**, so a phase that
/// would overspend the remainder is stopped by the caller, not by the loop.
///
/// This is the one honest constraint of the seam, and the reason the 0.3.4
/// plan wants it measured: `token_budget_hit` is evaluated at the top of the
/// loop (`agent_loop.rs:1933`), so a single-turn phase that spends 300 against
/// a 200 remaining ends with a clean `Stop` — the overspend is only visible in
/// `usage_total`. A two-turn phase *is* stopped by the loop. So a durable phase
/// handler must debit first and refuse the next phase when the remainder is
/// gone; it may not expect the loop to police the task ceiling.
#[tokio::test(flavor = "current_thread")]
async fn a_debited_budget_is_the_callers_ceiling_not_the_loops() {
    // 500 tokens for the whole task, phases of 300 each: each phase alone is
    // under 500, so only a debited budget can stop the second one.
    let total = TaskBudget {
        max_turns: 10,
        max_tokens: 500,
    };
    let per_turn = 300;

    let (_r1, spent) = run_phase(&Phase { budget: total }, per_turn).await;
    assert_eq!(spent.tokens, per_turn);

    let remaining = debit(total, spent);
    assert_eq!(
        remaining.max_tokens, 200,
        "phase 2 must be capped at what is left, not the task total"
    );

    // A multi-turn phase IS stopped by the loop once its spend crosses the
    // cap, which is what makes the debited budget enforce anything at all.
    let (multi, multi_spent) = run_multi_turn_phase(&Phase { budget: remaining }, per_turn).await;
    assert_eq!(
        multi.terminal.stop_reason,
        StopReason::Error,
        "a phase whose first turn already spends 300 against a 200 cap must stop \
         as an error, not report a clean completion: {:?}",
        multi.terminal
    );
    let error_text = multi.terminal.error_message.as_deref().unwrap_or("");
    assert!(
        error_text.contains("cumulative token budget reached"),
        "the terminal must name the budget so a phase can classify the stop: {error_text:?}"
    );
    assert_eq!(
        multi_spent.turns, 1,
        "the loop stopped before issuing a second model request, so only one \
         turn was spent: {:?}",
        multi_spent
    );
    assert_eq!(
        multi_spent.tokens, per_turn,
        "usage_total counts the turns that actually ran, not the ones the cap \
         prevented: {:?}",
        multi_spent
    );

    // A single-turn phase is NOT stopped: the cap is read between turns. The
    // caller therefore has to treat `spent.tokens >= budget.max_tokens` as
    // exhausted itself — that check is the contract this test pins.
    let (_single, single_spent) = run_phase(&Phase { budget: remaining }, per_turn).await;
    assert_eq!(
        single_spent.tokens, per_turn,
        "a one-turn phase runs regardless of the cap; the overspend is reported, \
         not prevented"
    );
    assert!(
        single_spent.tokens >= remaining.max_tokens,
        "the caller-side check (`spent >= remaining`) is what detects the \
         exhausted task budget"
    );
}

/// `max_turns` is per run, so the turn half of a task budget is also the
/// caller's subtraction — but it cannot *interrupt* a phase mid-run. This is
/// the constraint the seam imposes, recorded as a test rather than a comment
/// so the design decision is visible.
#[tokio::test(flavor = "current_thread")]
async fn the_turn_budget_is_carried_forward_but_only_checked_per_phase() {
    let total = TaskBudget {
        max_turns: 2,
        max_tokens: 10_000,
    };

    let (_r1, spent1) = run_phase(&Phase { budget: total }, 10).await;
    assert_eq!(spent1.turns, 1);

    let remaining = debit(total, spent1);
    assert_eq!(
        remaining.max_turns, 1,
        "the turn budget is carried forward by subtraction"
    );

    // Each phase gets its own `max_turns`; the loop enforces the number it was
    // handed, so a task whose phases each run one turn stays inside a
    // two-turn task budget. What it cannot do on its own is stop a *single*
    // long phase — that is what B3's checkpoint and B4's continuation are for.
    let (_r2, spent2) = run_phase(&Phase { budget: remaining }, 10).await;
    assert_eq!(spent2.turns, 1, "phase 2 got the remaining one turn");

    let after = debit(remaining, spent2);
    assert_eq!(
        after.max_turns, 0,
        "a two-turn task is out of turns after two phases"
    );
}

/// The seam must not require sharing mutable state across phases: each call
/// gets its own loop and its own accumulator, and the *only* thing carried
/// between them is the budget the caller computes.
#[tokio::test(flavor = "current_thread")]
async fn phases_share_no_mutable_state_only_the_debited_budget() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen: Arc<Mutex<Vec<TaskBudget>>> = Arc::default();

    let total = TaskBudget {
        max_turns: 5,
        max_tokens: 1_000,
    };
    let mut budget = total;
    for _phase in 0..3 {
        seen.lock().unwrap().push(budget);
        let stream: StreamFn = {
            let calls = Arc::clone(&calls);
            Box::new(move |_request| {
                calls.fetch_add(1, Ordering::SeqCst);
                let message = assistant(vec![text("ok")], StopReason::Stop, 100);
                Box::pin(async move { message })
            })
        };
        let result = run(
            LoopDeps {
                stream,
                tools: Arc::new(ToolRegistry::new()),
                max_turns: budget.max_turns.max(1) as usize,
                max_total_tokens: budget.max_tokens,
                ..LoopDeps::default()
            },
            Context::default(),
            None,
        )
        .await;
        budget = debit(
            budget,
            PhaseOutcome {
                turns: result.turns as u64,
                tokens: result.usage_total,
            },
        );
    }

    assert_eq!(calls.load(Ordering::SeqCst), 3, "three phases, three runs");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            TaskBudget {
                max_turns: 5,
                max_tokens: 1_000
            },
            TaskBudget {
                max_turns: 4,
                max_tokens: 900
            },
            TaskBudget {
                max_turns: 3,
                max_tokens: 800
            },
        ],
        "each phase must be handed a strictly smaller budget"
    );
    assert_eq!(
        budget,
        TaskBudget {
            max_turns: 2,
            max_tokens: 700
        },
        "no budget is lost or reset between phases"
    );
}
