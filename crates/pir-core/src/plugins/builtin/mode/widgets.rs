#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// Renders a foreman gate / verification gate / report custom message as a
/// readable card: a titled rule followed by wrapped body text, instead of the
/// default `[customType]` label plus a JSON dump.
pub(crate) struct GateMessageRenderer {
    pub(crate) fallback_title: &'static str,
}
