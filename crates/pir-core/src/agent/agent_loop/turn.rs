use super::*;

/// Invoke the per-message persistence sink (when installed). Upstream
/// persists each `message_end` during the run (agent-session.ts:1144-1163).
///
/// INVARIANT (lazy message): `build` runs ONLY when a sink is installed, so a
/// host without session storage (print mode, store-less embedders) never pays
/// the caller-side deep clone of the assistant/tool-result message it would
/// have handed to a sink that does not exist. The builder is a pure clone, so
/// skipping it changes nothing observable.
pub(crate) async fn persist_message(options: &LoopOptions, build: impl FnOnce() -> Message) {
    if let Some(sink) = options.persist_message.as_ref() {
        sink(build()).await;
    }
}
