use super::*;

impl NativeMessageUpdateDispatcher {
    pub(crate) fn new(full_content: bool) -> Self {
        Self {
            pending: std::collections::VecDeque::new(),
            in_flight: None,
            full_content,
        }
    }

    /// Start the next queued dispatch while the pipeline is idle.
    pub(crate) fn start_next(&mut self, deps: &LoopDeps) {
        if self.in_flight.is_some() {
            return;
        }
        let Some(host) = deps.plugin_events.clone() else {
            return;
        };
        let Some(mut payload) = self.pending.pop_front() else {
            return;
        };
        self.in_flight = Some(Box::pin(async move {
            host.emit_native("message_update", &mut payload).await;
        }));
    }

    /// Poll the in-flight dispatch once and start the next queued one when it
    /// completed. Never blocks: a still-running dispatch stays in flight.
    pub(crate) async fn advance(&mut self, deps: &LoopDeps) {
        if let Some(future) = self.in_flight.as_mut() {
            if futures_util::poll!(future.as_mut()).is_ready() {
                self.in_flight = None;
            }
        }
        self.start_next(deps);
    }

    /// Build one event's payload on the provider-stream thread (the event's
    /// borrowed `partial` is not retained).
    pub(crate) fn payload_for(&self, event: &AssistantMessageEvent) -> JsonValue {
        if self.full_content {
            message_update_payload(event)
        } else {
            native_message_update_payload(event)
        }
    }

    /// Queue one already-built payload, awaiting the in-flight dispatch only
    /// when the backlog bound is exceeded.
    pub(crate) async fn enqueue_payload(&mut self, deps: &LoopDeps, payload: JsonValue) {
        self.pending.push_back(payload);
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

    /// Dispatch everything still queued, in order.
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
