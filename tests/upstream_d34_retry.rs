//! D34 — gateway upstream-failure wording is retryable (upstream #10920).
//!
//! The gateway relays some upstream failures as OpenAI Responses
//! `response.failed` codes with no HTTP status; the message then carries the
//! code (or prose) rather than a 5xx. Before this drift item the classifier
//! failed them fast, so a transient gateway hiccup ended the session.
//!
//! Source commits: `7efebff18` ("Unable to forward upstream stream") and
//! `698a2d23b` (`upstream_error`, `upstream_stream_read_error`,
//! `stream was interrupted`, HTTP/2 stream failure).

use pir::ai::types::{AssistantMessage, StopReason};
use pir::ai::util::is_retryable_assistant_error;

fn error_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        api: "openai-responses".into(),
        provider: "gateway".into(),
        model: "test-model".into(),
        stop_reason: StopReason::Error,
        error_message: Some(text.to_owned()),
        timestamp: 1,
        ..Default::default()
    }
}

#[test]
fn d34_gateway_upstream_failures_are_retryable() {
    for text in [
        // #10920: relayed as a `response.failed` event without an error code.
        "unknown: Unable to forward upstream stream",
        // The error-code shapes the gateway emits for the same condition.
        "upstream_error: Upstream request failed",
        "upstream_stream_read_error: Upstream response stream was interrupted",
        // Prose forms (capitalization varies with the upstream SDK).
        "Upstream HTTP/2 stream failed",
        "Stream was interrupted",
        // D37 (#10996): node-fetch system errors, e.g. the Google ADC OAuth
        // token refresh used by google-vertex. The reason is often empty.
        "request to https://oauth2.googleapis.com/token failed, reason:",
        "request to https://oauth2.googleapis.com/token failed, reason: getaddrinfo ENOTFOUND",
    ] {
        assert!(
            is_retryable_assistant_error(&error_message(text)),
            "expected retryable: {text}"
        );
    }
}

#[test]
fn d34_billing_limits_still_win_over_the_new_wording() {
    // The non-retryable limit pattern is consulted first: a gateway wording
    // next to an exhaustion code must stay fail-fast.
    for text in [
        "upstream_stream_read_error: insufficient_quota",
        "Unable to forward upstream stream: quota exceeded",
    ] {
        assert!(
            !is_retryable_assistant_error(&error_message(text)),
            "expected fail-fast: {text}"
        );
    }
}

#[test]
fn d34_stop_reasons_are_unaffected() {
    // The classifier only fires for `stopReason: "error"`; a completed turn
    // whose text happens to mention the wording is never retried.
    let mut message = error_message("Unable to forward upstream stream");
    message.stop_reason = StopReason::Stop;
    assert!(!is_retryable_assistant_error(&message));
}

/// v1.5.2..v1.8.0 retry-taxonomy additions. Each string is a provider message
/// that ended the turn before the pattern existed; every one must now be
/// retryable, and each non-retryable neighbour must stay fail-fast.
#[test]
fn v18_retry_taxonomy_additions() {
    for text in [
        // sference queue admission ceiling; recursive "repeat the request later".
        "waited 73.4s in queue, reaching this model's admission ceiling of 60s",
        "Unable to process request. Repeat the request later.",
        // Anthropic api_error (also copied by gateways for upstream failures).
        r#"{"type":"error","error":{"type":"api_error","message":"Unable to complete this request right now."}}"#,
        // Gateway: provider temporarily unavailable (requires "temporarily").
        "The provider is temporarily unavailable. Retry shortly.",
        // Bedrock ThrottlingException prefix.
        "Throttling error: Too many tokens, please wait before trying again.",
        // OpenAI 429 slow_down / Alibaba Qwen throttle wording.
        "Request rate increased too quickly",
        // Mid-stream `finish_reason` failures from OpenAI-compatible and Mistral.
        "Provider finish_reason: error",
        "Provider stopped with: error",
        // Gemini transient MALFORMED_RESPONSE.
        "Provider stopped with: malformed_response",
        // OpenRouter empty/partial response wording.
        "Provider returned an empty response",
        "The model stopped before completing the response.",
        // Gateway SSE error frames without a status.
        "The provider ended the response before it was complete.",
        "The connection to the provider was reset. Retry shortly.",
        "The provider reported a failure while generating the response.",
        // "Connection closed." (#12064).
        "Connection closed.",
        // Bare Node socket codes with the identifier boundary rule.
        "read ECONNRESET",
        "write EPIPE",
        "connect ETIMEDOUT 1.2.3.4:443",
        "connection reset by peer",
        // Codex 60-minute websocket limit.
        "Responses websocket connection limit reached",
        // "upstream_error: upstream SSE stream failed" (#12605).
        "upstream_error: upstream SSE stream failed",
    ] {
        assert!(
            is_retryable_assistant_error(&error_message(text)),
            "expected retryable: {text}"
        );
    }

    // The identifier boundary keeps a code embedded in a longer token out.
    assert!(!is_retryable_assistant_error(&error_message(
        "invalid_request in field XECONNRESETING"
    )));
    // A plain "provider unavailable" (no "temporarily") is a lasting routing
    // error and stays non-retryable.
    assert!(!is_retryable_assistant_error(&error_message(
        "Provider unavailable in this region"
    )));
}

/// Cloudflare 525 joins the retryable status set (520/524 were already there).
#[test]
fn v18_cloudflare_525_is_retryable() {
    for text in [
        "API error (525): SSL handshake failed",
        "525",
        "gateway returned 525",
    ] {
        assert!(
            is_retryable_assistant_error(&error_message(text)),
            "expected retryable: {text}"
        );
    }
    // A status embedded in a longer number is not a status.
    assert!(!is_retryable_assistant_error(&error_message(
        "used 525123 bytes"
    )));
}
