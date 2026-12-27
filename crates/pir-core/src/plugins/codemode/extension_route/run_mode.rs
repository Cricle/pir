#[allow(unused_imports)] // the module defines its own types only
use super::*;

/// Which upstream face started a run: `execute()` (the sandbox's own tools,
/// with its default deadline) or `start()` (declared-only, caller-answered,
/// no deadline, deterministic clock/randomness).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxRunMode {
    Execute,
    Deterministic,
}

impl SandboxRunMode {
    pub(in crate::plugins::codemode) fn parse(mode: &str) -> Option<Self> {
        match mode {
            "execute" => Some(SandboxRunMode::Execute),
            "start" => Some(SandboxRunMode::Deterministic),
            _ => None,
        }
    }
}

/// Progress of one extension-run sandbox: `start()`'s `during` face and the
/// `onIdle` ordinals.
#[derive(Debug, Default)]
pub struct RunProgress {
    /// Results the JS side delivered, in delivery order (1-based).
    pub(in crate::plugins::codemode) delivered: std::sync::atomic::AtomicU64,
    /// The ordinal of the last delivered result the VM was seen to consume
    /// (`__pir_ack` runs right after a call's result is applied); 0 before.
    pub(in crate::plugins::codemode) consumed: std::sync::atomic::AtomicU64,
    /// Calls the VM issued (tools + globals).
    pub(in crate::plugins::codemode) issued: std::sync::atomic::AtomicU64,
}

impl RunProgress {
    pub(in crate::plugins::codemode) fn mark_delivered(&self) -> u64 {
        self.delivered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    pub(in crate::plugins::codemode) fn mark_consumed(&self) {
        // One acknowledgement consumes exactly ONE delivered result. Jumping
        // to the current `delivered` count would let a burst of deliveries
        // (two calls resolved in the same tick) claim results the VM has not
        // applied yet, so `onIdle`/`during` could report progress ahead of
        // the script. CAS keeps the count monotonic and never above
        // `delivered`, even for a duplicate ack.
        let delivered = self.delivered.load(std::sync::atomic::Ordering::SeqCst);
        let mut consumed = self.consumed.load(std::sync::atomic::Ordering::SeqCst);
        loop {
            if consumed >= delivered {
                return;
            }
            match self.consumed.compare_exchange(
                consumed,
                consumed + 1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => consumed = actual,
            }
        }
    }

    pub(in crate::plugins::codemode) fn issued(&self) -> u64 {
        self.issued.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(in crate::plugins::codemode) fn consumed(&self) -> u64 {
        self.consumed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Test probe: deliver `delivered` results, then acknowledge `acks` of them.
/// Returns `(delivered, consumed)`.
#[doc(hidden)]
pub fn progress_ordering_probe_for_tests(delivered: u64, acks: u64) -> (u64, u64) {
    let progress = RunProgress::default();
    for _ in 0..delivered {
        progress.mark_delivered();
    }
    for _ in 0..acks {
        progress.mark_consumed();
    }
    (
        progress.delivered.load(std::sync::atomic::Ordering::SeqCst),
        progress.consumed(),
    )
}
