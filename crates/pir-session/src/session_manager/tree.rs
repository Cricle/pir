/// One row's source-independent facts: everything [`TreeRowMeta`] carries
/// except the identity and position fields the DFS fills in. Collected while
/// streaming a paged manager's skipped prefix (metadata only — the entry
/// itself is never retained) or derived from a resident entry on demand.
#[derive(Clone)]
pub(crate) struct TreeRowFacts {
    pub(crate) timestamp_ms: u64,
    pub(crate) label: Option<String>,
    pub(crate) label_timestamp: Option<String>,
    pub(crate) kind_hint: &'static str,
    pub(crate) preview: String,
    pub(crate) tool_name: Option<String>,
}
