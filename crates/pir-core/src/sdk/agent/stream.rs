use super::*;

/// The typed event stream returned by every [`Agent::prompt_stream`] variant.
///
/// It implements [`futures_util::Stream`], so `.next()` (via `StreamExt`)
/// works exactly as before — but it also carries its own
/// [`recv`](EventStream::recv), so a consumer that only wants the events does
/// not need `futures_util` at all:
///
/// ```no_run
/// # async fn example(agent: pir_core::sdk::Agent) {
/// let mut events = agent.prompt_stream("hello");
/// while let Some(event) = events.recv().await {
///     println!("{}", event.kind());
///     if event.is_terminal() {
///         break;
///     }
/// }
/// # }
/// ```
///
/// The stream is `Unpin`, so holding it across `.await` points needs no
/// pinning.
pub struct EventStream {
    receiver: tokio::sync::mpsc::Receiver<SdkEvent>,
}

impl EventStream {
    pub(crate) fn new(receiver: tokio::sync::mpsc::Receiver<SdkEvent>) -> Self {
        Self { receiver }
    }

    /// Await the next event; `None` once the run finished and the channel
    /// closed (the last delivered event is [`SdkEvent::AgentSettled`]).
    ///
    /// This is the inherent form of [`futures_util::StreamExt::next`], for
    /// consumers that do not depend on `futures_util`.
    pub async fn recv(&mut self) -> Option<SdkEvent> {
        self.receiver.recv().await
    }

    /// Try to take an already-queued event without waiting.
    pub fn try_recv(&mut self) -> Option<SdkEvent> {
        self.receiver.try_recv().ok()
    }

    /// Whether the producer end has closed (no more events will arrive).
    pub fn is_closed(&self) -> bool {
        self.receiver.is_closed()
    }
}

impl Stream for EventStream {
    type Item = SdkEvent;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventStream")
            .field("closed", &self.receiver.is_closed())
            .finish_non_exhaustive()
    }
}

/// Adapt a receiver into the typed [`EventStream`] shared by every
/// `prompt_stream*` return path (including the up-front rejected stream).
pub(super) fn sdk_event_stream(receiver: tokio::sync::mpsc::Receiver<SdkEvent>) -> EventStream {
    EventStream::new(receiver)
}
/// Deliver the documented rejection pair from a PLAIN thread, never from
/// inside an async context (`blocking_send` panics there).
///
/// Used where the streaming machinery itself failed (thread/runtime spawn) or
/// where the constructor runs outside a Tokio runtime. The pair is sent in
/// order with backpressure, so a caller's tiny channel still observes it.
pub(super) fn deliver_rejection_pair_off_thread(
    sender: tokio::sync::mpsc::Sender<SdkEvent>,
    message: impl Into<String>,
) {
    let message = message.into();
    let spawned = std::thread::Builder::new()
        .name("pir-sdk-terminal".to_owned())
        .stack_size(256 * 1024)
        .spawn(move || {
            if sender
                .blocking_send(SdkEvent::PromptRejected { message })
                .is_ok()
            {
                let _ = sender.blocking_send(SdkEvent::AgentSettled { aborted: false });
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "sdk terminal fallback thread failed");
    }
}

/// A stream that never starts a run: it delivers the documented terminal
/// rejection pair (`PromptRejected` + `AgentSettled`) with backpressure, then
/// closes. Used before any sink attachment, so a rejected caller cannot
/// observe (or steal) the in-flight run's events.
///
/// The pair is delivered on a plain thread rather than through
/// `tokio::spawn`/`spawn_agent_task`: the stream constructors are synchronous,
/// and an embedder may call them outside any Tokio runtime (`tokio::spawn`
/// panics there) or with a tiny channel. A dedicated thread can block on the
/// send and keeps the terminal guarantee in both cases.
pub(super) fn rejected_event_stream(
    sender: tokio::sync::mpsc::Sender<SdkEvent>,
    receiver: tokio::sync::mpsc::Receiver<SdkEvent>,
    message: impl Into<String> + Send + 'static,
) -> EventStream {
    deliver_rejection_pair_off_thread(sender, message);
    sdk_event_stream(receiver)
}

/// The streaming run's terminal-delivery witness.
///
/// The documented contract is "a live receiver always observes the terminal
/// pair, and the stream ends with `AgentSettled`". Normal/aborted/error paths
/// send it explicitly; a panic on the streaming task's thread unwinds into
/// [`TerminalPairGuard::drop`], which sends it from a plain thread when the
/// witness is still unsent.
pub(super) struct TerminalWitness {
    pub(super) sender: tokio::sync::mpsc::Sender<SdkEvent>,
    pub(super) sent: AtomicBool,
}

impl TerminalWitness {
    /// Claim the terminal delivery; `false` when another path already did
    /// (or is doing) it.
    pub(super) fn claim(&self) -> bool {
        !self.sent.swap(true, Ordering::SeqCst)
    }
}

pub(super) fn mark_terminal_sent(witness: &TerminalWitness) {
    witness.sent.store(true, Ordering::SeqCst);
}

/// Send `PromptRejected` + `AgentSettled` with backpressure, exactly once for
/// this run.
pub(super) async fn send_terminal_pair(
    witness: &TerminalWitness,
    sender: &tokio::sync::mpsc::Sender<SdkEvent>,
    rejection: SdkEvent,
    aborted: bool,
) {
    if !witness.claim() {
        return;
    }
    let _ = sender.send(rejection).await;
    let _ = sender.send(SdkEvent::AgentSettled { aborted }).await;
}

/// Panic safety net for a streaming run: sends the terminal pair if the run
/// unwound before any terminal event was sent.
pub(super) struct TerminalPairGuard {
    pub(super) terminal: Arc<TerminalWitness>,
}

impl Drop for TerminalPairGuard {
    fn drop(&mut self) {
        if self.terminal.claim() {
            deliver_rejection_pair_off_thread(
                self.terminal.sender.clone(),
                "the SDK streaming run panicked before it settled",
            );
        }
    }
}
