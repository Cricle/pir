use super::*;

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

thread_local! {
    /// `context_usage()` walks paid for by `push_session_context` on this
    /// thread. The P3-01 cache-hit short circuit is otherwise invisible to
    /// tests (the rebuilt payload is identical); this counter makes a
    /// regression that moves `context_usage()` back before the fingerprint
    /// check observable without timing a 10k-entry fixture.
    static CONTEXT_USAGE_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// R56 fragment-cache diagnostics: full fragment-set builds
    /// (structure change / first push) versus incremental extends paid by
    /// `serialize_projection_snapshot` on this thread. A steady append-only
    /// session must extend every push after the first.
    static FRAGMENT_FULL_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FRAGMENT_EXTENDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FRAGMENT_EXTENDS_CLONED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// R7 branch-text diagnostics: full branch renders versus append-extends
    /// paid by `push_session_context` on this thread. A steady append-only
    /// session must extend every push after the first.
    static BRANCH_TEXT_FULL_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static BRANCH_TEXT_EXTENDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// One `share_metadata` result: the resolved system prompt plus the declared
/// tool entries (name, description, JSON schema) for the TUI `/share` and
/// `/bug` export payloads.
mod cache;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use cache::*;
mod tree;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tree::*;
mod branch_text;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use branch_text::*;
mod session_impl_a;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use session_impl_a::*;
mod session_impl_b;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use session_impl_b::*;
mod credentials;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use credentials::*;
