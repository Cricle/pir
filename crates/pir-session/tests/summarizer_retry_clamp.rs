//! Pins the three compaction defects fixed by f3-provider:
//!
//! - ACC3-001: a retryable provider error arrives as `Ok(AssistantMessage)`
//!   with `stop_reason == Error`; it must be retried like an `Err`, not end
//!   the compaction on the first 429.
//! - v3 clamp: the summarizer chunk budget must leave a viable output budget
//!   under the provider's `clamp_max_tokens_to_context`; a window that cannot
//!   hold one fails with a clear error instead of asking for 1 token.
//! - ACC3-002: usage burned by a FAILED chunked compaction attempt is still
//!   reported to the host's usage sink.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pir_ai_types::util::AgentRetryPolicy;
use pir_ai_types::{
    AssistantMessage, ContentBlock, Context, Message, Model, StopReason, TextContent, Usage,
};
use pir_session::compaction::{self, CompactionConfig, SummarizationStyle};

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

fn model(window: u64, max_tokens: u64) -> Model {
    serde_json::from_value(serde_json::json!({
        "id": "mock",
        "name": "Mock",
        "api": "openai-completions",
        "provider": "mock",
        "baseUrl": "http://127.0.0.1:1/v1",
        "reasoning": false,
        "input": ["text"],
        "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": window,
        "maxTokens": max_tokens
    }))
    .expect("model")
}

fn error_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        stop_reason: StopReason::Error,
        error_message: Some(text.to_owned()),
        ..AssistantMessage::default()
    }
}

fn ok_message(text: &str, total_tokens: u64) -> AssistantMessage {
    AssistantMessage {
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        stop_reason: StopReason::Stop,
        usage: Usage {
            output: total_tokens,
            total_tokens,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

fn user_message(text: &str, timestamp: u64) -> Message {
    serde_json::from_value(serde_json::json!({
        "role": "user",
        "content": [{"type": "text", "text": text}],
        "timestamp": timestamp
    }))
    .expect("user message")
}

fn retry_policy(max_retries: u32) -> Option<AgentRetryPolicy> {
    Some(AgentRetryPolicy {
        max_retries,
        base_delay_ms: 0,
        max_agent_delay_ms: 0,
    })
}

#[test]
fn retryable_429_message_is_retried_then_succeeds() {
    block_on(async {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let complete: Arc<compaction::CompleteFn> = Arc::new(Box::new(move |_context: Context| {
            let call = counter.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                if call == 1 {
                    // Exactly what the OpenAI adapter yields on HTTP 429.
                    Ok(error_message("HTTP 429: rate_limit_exceeded"))
                } else {
                    Ok(ok_message("summary", 10))
                }
            })
        }));
        let result = compaction::with_summarization_retry_policy(
            Arc::new(|_event| {}),
            retry_policy(2),
            None,
            compaction::complete_summarization_with_retry(&complete, Context::default()),
        )
        .await;
        assert!(
            result.is_ok(),
            "a retryable 429 must be retried, got {:?}",
            result.err()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the 429 must cost exactly one retry"
        );
    });
}

#[test]
fn non_retryable_error_message_is_not_retried() {
    block_on(async {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let complete: Arc<compaction::CompleteFn> = Arc::new(Box::new(move |_context: Context| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(error_message("HTTP 401: Invalid API key"))
            })
        }));
        let result = compaction::with_summarization_retry_policy(
            Arc::new(|_event| {}),
            retry_policy(3),
            None,
            compaction::complete_summarization_with_retry(&complete, Context::default()),
        )
        .await;
        assert!(result.is_err(), "401 must fail compaction");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a non-retryable error must not be retried"
        );
    });
}

#[test]
fn chunk_budget_leaves_a_viable_output_budget_under_the_provider_clamp() {
    // The measured failure config: window 8000, reserve 1200, maxTokens 4096.
    let model = model(8000, 4096);
    let budget = compaction::summarization_chunk_budget(&model, 1200);
    let framing = compaction::SUMMARIZER_FRAMING_ALLOWANCE_TOKENS;
    let input = budget.tokens + framing;
    let margin = 4096u64.max((input as f64 * 0.15).ceil() as u64);
    let room = 8000u64.saturating_sub(input).saturating_sub(margin);
    assert!(
        room >= compaction::MIN_SUMMARY_OUTPUT_TOKENS,
        "chunk budget {} leaves only {} output tokens under the clamp",
        budget.tokens,
        room
    );
    assert!(
        budget.tokens >= compaction::MIN_SUMMARIZER_CHUNK_TOKENS,
        "chunk budget {} is below the minimum viable chunk",
        budget.tokens
    );
}

#[test]
fn a_window_too_small_for_a_summary_fails_with_a_clear_error() {
    let tiny = model(2000, 512);
    let error = compaction::summarizer_window_error(&tiny).expect("2000-token window is too small");
    assert!(
        error.contains("too small to summarize"),
        "unexpected error: {error}"
    );
    assert!(
        compaction::summarizer_window_error(&model(8000, 4096)).is_none(),
        "an 8000-token window must remain summarizable"
    );
}

#[test]
fn failed_chunked_compaction_still_reports_burned_usage() {
    block_on(async {
        // Three ~2k-token user messages: with window 8000/reserve 1200 the
        // fixed budget splits them into multiple chunks.
        let messages: Vec<Message> = (0..3)
            .map(|index| user_message(&"x".repeat(8000), index + 1))
            .collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let complete: Arc<compaction::CompleteFn> = Arc::new(Box::new(move |_context: Context| {
            let call = counter.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                if call == 1 {
                    Ok(ok_message("chunk one summary", 8640))
                } else {
                    Ok(error_message("HTTP 429: rate_limit_exceeded"))
                }
            })
        }));
        let sink = compaction::summarization_usage_sink();
        let config = CompactionConfig {
            enabled: true,
            reserve_tokens: 1200,
            keep_recent_tokens: 800,
        };
        let model = model(8000, 4096);
        let result = compaction::with_summarization_usage_sink(
            Arc::clone(&sink),
            compaction::with_summarization_retry_policy(
                Arc::new(|_event| {}),
                retry_policy(0),
                None,
                compaction::summarize_messages_chunked_span(
                    messages.as_slice(),
                    None,
                    None,
                    SummarizationStyle::History,
                    &model,
                    &config,
                    complete,
                ),
            ),
        )
        .await;
        assert!(result.is_err(), "chunk two's 429 must fail the attempt");
        let burned = compaction::summarization_usage_total(&sink);
        assert_eq!(
            burned.total_tokens, 8640,
            "the successful chunk's billed usage must survive the failure"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "retries disabled: one good chunk, one failing chunk"
        );
    });
}
