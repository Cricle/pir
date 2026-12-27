//! RFC 8628 device-code polling shared by the device flows.
//!
//! Rust equivalent of upstream `packages/ai/src/auth/oauth/device-code.ts`:
//! interval handling, `slow_down` adjustment (server-provided interval wins,
//! otherwise +5s per RFC 8628 §3.5), deadline enforcement, and the distinct
//! timeout messages for clock-drift diagnosis.

use std::time::{Duration, Instant};

use pir_ai_types::error::{AiError, AiResult};

const TIMEOUT_MESSAGE: &str = "Device flow timed out";
const SLOW_DOWN_TIMEOUT_MESSAGE: &str = "Device flow timed out after one or more slow_down responses. This is often caused by clock drift in WSL or VM environments. Please sync or restart the VM clock and try again.";
const MINIMUM_INTERVAL_MS: u64 = 1000;
/// RFC 8628 section 3.2: a missing `interval` means the client polls every 5s.
const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 5;
/// RFC 8628 section 3.5: `slow_down` increases the interval by 5 seconds.
const SLOW_DOWN_INTERVAL_INCREMENT_MS: u64 = 5000;
/// RFC 8628 section 3.2 makes `expires_in` RECOMMENDED, not required. A
/// provider that omits it must not turn the login into an unbounded wait;
/// 15 minutes matches the device-flow constants used by the other providers.
pub const DEFAULT_DEVICE_CODE_TIMEOUT_SECONDS: u64 = 900;

/// An incomplete poll outcome (upstream `OAuthDeviceCodeIncompletePollResult`).
pub enum DevicePoll<T> {
    Pending,
    SlowDown { interval_seconds: Option<u64> },
    Failed { message: String },
    Complete(T),
}

impl<T> DevicePoll<T> {
    /// Map a poll result through a function (convenience for adapters).
    pub fn map<U, F: FnOnce(T) -> U>(self, f: F) -> DevicePoll<U> {
        match self {
            DevicePoll::Pending => DevicePoll::Pending,
            DevicePoll::SlowDown { interval_seconds } => DevicePoll::SlowDown { interval_seconds },
            DevicePoll::Failed { message } => DevicePoll::Failed { message },
            DevicePoll::Complete(value) => DevicePoll::Complete(f(value)),
        }
    }
}

fn timeout_error(slow_downs: u32) -> AiError {
    AiError::Authentication(
        if slow_downs > 0 {
            SLOW_DOWN_TIMEOUT_MESSAGE
        } else {
            TIMEOUT_MESSAGE
        }
        .to_string(),
    )
}

/// Poll until completion, failure, or the deadline (upstream
/// `pollOAuthDeviceCodeFlow`). `wait_before_first_poll` mirrors upstream's
/// `waitBeforeFirstPoll` (GitHub/Kimi/xAI set it).
pub async fn poll_device_code_flow<T, F, Fut>(
    interval_seconds: Option<u64>,
    expires_in_seconds: Option<u64>,
    wait_before_first_poll: bool,
    poll: F,
) -> AiResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = AiResult<DevicePoll<T>>>,
{
    poll_device_code_flow_with_default(
        interval_seconds,
        expires_in_seconds,
        wait_before_first_poll,
        DEFAULT_DEVICE_CODE_TIMEOUT_SECONDS,
        poll,
    )
    .await
}

/// The `expires_in` a flow actually runs with: the provider's value when it
/// fits the platform clock, otherwise the bounded default. `Some(0)` stays
/// zero, which means "already expired".
#[doc(hidden)]
pub fn effective_expires_in(expires_in_seconds: Option<u64>, default_seconds: u64) -> u64 {
    let now = Instant::now();
    expires_in_seconds
        .filter(|seconds| now.checked_add(Duration::from_secs(*seconds)).is_some())
        .unwrap_or(default_seconds)
}

/// The effective deadline: a provider's `expires_in` when it fits, otherwise
/// the bounded default. `Some(0)` intentionally means "already expired".
#[doc(hidden)]
pub fn device_deadline(expires_in_seconds: Option<u64>, default_seconds: u64) -> Instant {
    let now = Instant::now();
    now.checked_add(Duration::from_secs(effective_expires_in(
        expires_in_seconds,
        default_seconds,
    )))
    .unwrap_or_else(|| now + Duration::from_secs(default_seconds))
}

/// [`poll_device_code_flow`] with an injectable default, so the
/// missing-`expires_in` timeout is testable without waiting 15 minutes.
#[doc(hidden)]
pub async fn poll_device_code_flow_with_default<T, F, Fut>(
    interval_seconds: Option<u64>,
    expires_in_seconds: Option<u64>,
    wait_before_first_poll: bool,
    default_timeout_seconds: u64,
    mut poll: F,
) -> AiResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = AiResult<DevicePoll<T>>>,
{
    let deadline = device_deadline(expires_in_seconds, default_timeout_seconds);
    let mut interval_ms = interval_seconds
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS)
        .saturating_mul(1000)
        .max(MINIMUM_INTERVAL_MS);
    let mut slow_downs: u32 = 0;

    if wait_before_first_poll {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error(slow_downs));
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(interval_ms))).await;
    }

    loop {
        if Instant::now() >= deadline {
            return Err(timeout_error(slow_downs));
        }
        match poll().await? {
            DevicePoll::Complete(value) => return Ok(value),
            DevicePoll::Failed { message } => {
                return Err(AiError::Authentication(message));
            }
            DevicePoll::SlowDown { interval_seconds } => {
                slow_downs += 1;
                // A server-provided interval is authoritative (GitHub reports
                // the new minimum); otherwise apply RFC 8628 §3.5 (+5s).
                interval_ms = match interval_seconds {
                    Some(seconds) if seconds > 0 => {
                        seconds.saturating_mul(1000).max(MINIMUM_INTERVAL_MS)
                    }
                    _ => (interval_ms + SLOW_DOWN_INTERVAL_INCREMENT_MS).max(MINIMUM_INTERVAL_MS),
                };
            }
            DevicePoll::Pending => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error(slow_downs));
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(interval_ms))).await;
    }
}
