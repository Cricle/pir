use super::*;

/// The typed rejection for a failed `SESSION_IDLE` run claim (a second
/// concurrent prompt, or a prompt submitted while a compaction owns the
/// session).
///
/// The upstream message rides inside; the SDK classifies on this type (a
/// run-path precondition, not a session-storage failure) instead of matching
/// message text, so a future wording change cannot silently reclassify it.
#[derive(Debug)]
pub struct SessionBusyError {
    message: &'static str,
}

impl SessionBusyError {
    fn new(message: &'static str) -> Self {
        Self { message }
    }
}

impl std::fmt::Display for SessionBusyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for SessionBusyError {}

/// The rejection for a failed `SESSION_IDLE` run claim (the two session
/// owners have distinct upstream messages).
pub(super) fn run_claim_error(owner: u8) -> anyhow::Error {
    let message = if owner == SESSION_COMPACTING {
        "Cannot submit a prompt while compaction is in progress. \
         Wait for compaction to finish and retry."
    } else {
        "agent session is already streaming; queue with steer() instead"
    };
    anyhow::Error::new(SessionBusyError::new(message))
}

/// One prompt run's admission ([`AgentSession::try_claim_run`]): the session
/// claim is already taken ([`SESSION_RUNNING`]) while this guard exists.
///
/// Hosts that acknowledge a prompt before the run can start (the RPC host)
/// take the claim first and answer from its result, so a manual compaction
/// that wins the session in between becomes a synchronous busy error instead
/// of an acknowledged `started` prompt the spawned run later rejects.
///
/// Pass the guard to [`AgentSession::prompt_with_prepared_input_admitted`] /
/// [`AgentSession::run_custom_turn_admitted`] to start the admitted run. If
/// the run never starts, dropping the guard releases the claim and wakes
/// `compact()` / `wait_until_idle()` waiters.
///
/// RAII counter for a prompt that is admitted but has not claimed a run yet
/// (upstream `_promptPreflightCount++` / `--`, agent-session.ts:2226-2238).
///
/// Dropping it decrements, so an abandoned prompt (an `input` handler that
/// returned `handled`, a rejected auth check, an error in the hook) cannot
/// leave the session looking mid-preflight forever.
#[derive(Debug)]
pub struct PromptPreflight {
    pub(crate) count: Arc<AtomicUsize>,
}

impl Drop for PromptPreflight {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The outcome of [`AgentSession::try_claim_run`].
#[derive(Debug)]
pub struct RunAdmission {
    pub(super) session_state: Arc<AtomicU8>,
    pub(super) run_abort_requested: Arc<AtomicBool>,
    pub(super) idle_notify: Arc<Notify>,
    pub(super) armed: bool,
}

impl RunAdmission {
    /// Hand the claim to the run's [`SessionStreamingGuard`] instead of
    /// releasing it on drop.
    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for RunAdmission {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // One canonical release shared with `SessionStreamingGuard::drop`
        // (rv-core-a P3): clear the run-scoped abort flag while the claim is
        // still held, CAS the claim free (never clobbering a newer owner),
        // then wake only when the release actually happened.
        release_run_claim(
            &self.session_state,
            &self.run_abort_requested,
            &self.idle_notify,
        );
    }
}

/// Canonical release of a [`SESSION_RUNNING`] claim, used by BOTH drop guards
/// ([`RunAdmission`] and [`SessionStreamingGuard`]).
///
/// Order (both callers rely on it): clear the run-scoped abort flag while the
/// claim is still held, `compare_exchange(RUNNING, IDLE)` so a state that
/// already moved on (a newer owner) is never clobbered, and
/// `notify_waiters()` only after a successful release so no waiter is woken
/// into a still-claimed session.
pub(super) fn release_run_claim(
    session_state: &std::sync::atomic::AtomicU8,
    run_abort_requested: &std::sync::atomic::AtomicBool,
    idle_notify: &tokio::sync::Notify,
) {
    run_abort_requested.store(false, Ordering::SeqCst);
    if session_state
        .compare_exchange(
            SESSION_RUNNING,
            SESSION_IDLE,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_ok()
    {
        idle_notify.notify_waiters();
    }
}

/// Reset-on-drop guard for one `prompt()` run's session claim.
///
/// Owns the run's claim on the session ([`SESSION_RUNNING`]), its
/// abort/settling flags, and the extension runtime's live `ctx.waitForIdle()`
/// cell, and clears them on EVERY exit path: normal return, an error bubbling
/// out of `run_prompt`, a panic unwinding through `prompt`, or the caller's
/// future being dropped mid-await (a host's `prompt_task.abort()` never runs
/// post-await cleanup, but it does drop every local of the aborted future,
/// including this guard). Releasing the claim wakes every `compact()` waiter
/// (upstream `waitForIdle`); without the guard those exits leave the session
/// permanently claimed — "already streaming" rejections forever and the
/// extension idle cell stuck.
pub(super) struct SessionStreamingGuard {
    pub(super) state: Arc<AtomicU8>,
    pub(super) run_abort_requested: Arc<AtomicBool>,
    pub(super) run_settling: Arc<AtomicBool>,
    pub(super) run_end_seen: Arc<AtomicBool>,
    /// The session's background registry: `mark_settling` closes its
    /// follow-up enqueue gate BEFORE the settle path drains the inbox.
    pub(super) background: Arc<background::BackgroundRegistry>,
    /// Whether queued completion frames have a durable copy (store-backed):
    /// only then does settling close the gate and drain. A store-less run
    /// keeps frames queued (they are its only delivery surface).
    pub(super) background_queue_gated: bool,
    pub(super) idle_notify: Arc<Notify>,
    pub(super) js: Option<crate::extensions::ExtensionHandle>,
}

impl SessionStreamingGuard {
    /// Mark the run's agent loop as finished (only post-run work remains), so
    /// a manual `compact()` arriving while the run winds down waits for the
    /// claim instead of rejecting as if the agent were still streaming.
    ///
    /// Store-backed sessions close the background follow-up enqueue gate
    /// here, in the same step as the flag: the settle path drains the inbox
    /// right after this, and the gate makes the close + drain a single-owner
    /// transition with respect to a completion's enqueue (see
    /// [`background::FollowUpQueueState`]).
    pub(super) fn mark_settling(&self) {
        self.run_settling.store(true, Ordering::SeqCst);
        if self.background_queue_gated {
            self.background.close_follow_up_queue();
        }
    }
}

impl Drop for SessionStreamingGuard {
    fn drop(&mut self) {
        // Ordered teardown, claim LAST:
        // 1. the extension idle cell first — a new run that claims the session
        //    (which can only happen after step 3) must never have its
        //    `set_session_streaming(true)` clobbered by this run's reset;
        // 2. the run-scoped flags while the claim is still held, so a
        //    `compact()` observer can never see RUNNING with the settling flag
        //    already cleared (it would reject as "streaming" instead of
        //    waiting for the release that is one store away);
        // 3. the claim release;
        // 4. the wake-up after the release, so every waiter re-reads IDLE.
        if let Some(js) = &self.js {
            js.set_session_streaming(false);
        }
        self.run_settling.store(false, Ordering::SeqCst);
        self.run_end_seen.store(false, Ordering::SeqCst);
        // Steps 3-4 through the ONE canonical release: clear the abort flag
        // while the claim is still held, CAS the claim free (a newer owner's
        // state is never clobbered), wake only after a real release
        // (rv-core-a P3).
        release_run_claim(&self.state, &self.run_abort_requested, &self.idle_notify);
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    /// rv-core-a P3: both guards release through the same CAS discipline.
    /// A release whose claim already moved on (a newer owner) must not
    /// clobber the state; a real release flips RUNNING -> IDLE.
    #[test]
    fn release_uses_the_same_cas_for_both_guards() {
        let state = std::sync::atomic::AtomicU8::new(SESSION_RUNNING);
        let requested = std::sync::atomic::AtomicBool::new(true);
        let notify = tokio::sync::Notify::new();
        release_run_claim(&state, &requested, &notify);
        assert_eq!(state.load(Ordering::SeqCst), SESSION_IDLE);
        assert!(!requested.load(Ordering::SeqCst));

        // A newer owner's claim survives a stale release: the old blind
        // `store(SESSION_IDLE)` would have freed a session still in use.
        let state = std::sync::atomic::AtomicU8::new(SESSION_COMPACTING);
        let requested = std::sync::atomic::AtomicBool::new(false);
        let notify = tokio::sync::Notify::new();
        release_run_claim(&state, &requested, &notify);
        assert_eq!(
            state.load(Ordering::SeqCst),
            SESSION_COMPACTING,
            "a newer claim must never be clobbered by a stale guard"
        );
    }
}
