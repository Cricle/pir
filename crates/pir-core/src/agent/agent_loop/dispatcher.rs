#[cfg(feature = "extensions")]
use super::*;

#[cfg(feature = "extensions")]
impl MessageUpdateDispatcher {
    pub(crate) fn new() -> Self {
        Self {
            stream: next_message_update_stream_id(),
            tool_arguments: ToolArgumentBaselines::new(),
            pending: std::collections::VecDeque::new(),
            in_flight: None,
        }
    }

    /// Start the next queued dispatch while the pipeline is idle.
    pub(crate) fn start_next(&mut self, deps: &LoopDeps) {
        if self.in_flight.is_some() {
            return;
        }
        let Some(runtime) = deps.extensions.clone() else {
            return;
        };
        let Some(wire) = self.pending.pop_front() else {
            return;
        };
        self.in_flight = Some(Box::pin(async move {
            // Read-only dispatch: the loop ignores a `message_update`
            // handler's return value (upstream parity gap — `consume_stream`
            // never applies a `message_update` result to the streamed
            // message), so the JS side is not asked to serialize a reply
            // nobody reads.
            if let Err(error) = runtime.emit_stream_update(wire).await {
                crate::ext_diag!("[ext] message_update dispatch failed: {error}");
            }
        }));
    }

    /// Poll the in-flight dispatch once and start the next queued one when it
    /// completed. Never blocks: a still-running JS dispatch stays in flight.
    pub(crate) async fn advance(&mut self, deps: &LoopDeps) {
        if let Some(future) = self.in_flight.as_mut() {
            if futures_util::poll!(future.as_mut()).is_ready() {
                self.in_flight = None;
            }
        }
        self.start_next(deps);
    }

    /// Serialize one event to its per-delta wire. Runs on the provider-stream
    /// thread before the event is dropped, so the `partial` `Arc` is released
    /// right here (see [`MessageUpdateDispatcher`]).
    pub(crate) fn wire_for(&mut self, event: &AssistantMessageEvent) -> String {
        crate::extensions::runtime::message_update_stream_json(
            event,
            self.stream,
            &mut self.tool_arguments,
        )
    }

    /// Queue an already-serialized wire — keeping the pipeline moving without
    /// awaiting the JS round trip. When the JS side is more than the backlog
    /// bound behind, wait for the in-flight dispatch instead of growing memory
    /// without bound.
    pub(crate) async fn enqueue_wire(&mut self, deps: &LoopDeps, wire: String) {
        self.pending.push_back(wire);
        self.advance(deps).await;
        while self.pending.len() + usize::from(self.in_flight.is_some())
            > MESSAGE_UPDATE_BACKLOG_BOUND
        {
            let Some(future) = self.in_flight.take() else {
                break;
            };
            future.await;
            self.advance(deps).await;
        }
    }

    /// Dispatch everything still queued, in order, before any other extension
    /// event is emitted.
    pub(crate) async fn drain(&mut self, deps: &LoopDeps) {
        loop {
            self.advance(deps).await;
            let Some(future) = self.in_flight.take() else {
                break;
            };
            future.await;
        }
    }
}
