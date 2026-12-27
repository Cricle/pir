//! The chunk-sink table behind the `user_bash` operations host function.
//!
//! A `user_bash` handler may return a `{operations}` object holding an
//! `exec(command, cwd, {onData, …})` closure that cannot cross the JSON host
//! boundary; the prelude keeps it in QuickJS state and exports it under a
//! token (`__pirBashOperations`). The sync host fn `bashOperationData` appends
//! streamed chunks here, and the session-side executor registers/removes the
//! entry around the call.
//!
//! Token ownership: the token is MINTED by the host (`mintBashOperationsToken`,
//! called from the prelude while exporting the handler result) and later
//! CLAIMED once by the executor (`claim_sink`). A JS-minted random string can
//! never be claimed, and a second `exec` for the same token cannot overwrite a
//! live sink. The unclaimed set is bounded, so a handler whose operations are
//! never executed cannot grow it for the runtime's lifetime.
//!
//! Deliberately a small process-wide map (not runtime state): the host fn is a
//! plain closure that must not re-enter the actor or take the runtime-state
//! lock while a JS turn is suspended.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

/// Wire key the prelude puts on an exported `{operations}` object.
pub const OPERATIONS_TOKEN_KEY: &str = "__pirBashOperations";

/// Cap on host-minted tokens that were exported but never claimed (a handler
/// returning operations the host never executes). Oldest evicted first.
const MAX_PENDING_TOKENS: usize = 256;

type ChunkSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Structured failure of one custom `BashOperations.exec` call.
///
/// The kind is what lets the session decide whether the command was
/// CANCELLED (caller abort / hook timeout) as opposed to a real execution
/// error whose text merely mentions "abort".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashOperationsErrorKind {
    /// The caller aborted the command (`AbortError` from the JS handler).
    Cancelled,
    /// The hook budget elapsed before `exec` settled.
    TimedOut,
    /// No runnable JS runtime / token for the call.
    Unavailable,
    /// The handler threw, returned a malformed reply, or the bridge failed.
    Failed,
}

/// One failed `BashOperations.exec`, with its structured kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashOperationsError {
    /// Why the call failed.
    pub kind: BashOperationsErrorKind,
    /// Human-readable detail (never parsed for the kind).
    pub message: String,
}

impl BashOperationsError {
    /// A failure with an explicit kind.
    pub fn new(kind: BashOperationsErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The handler aborted the command.
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(BashOperationsErrorKind::Cancelled, message)
    }

    /// The hook budget elapsed.
    pub fn timed_out(message: impl Into<String>) -> Self {
        Self::new(BashOperationsErrorKind::TimedOut, message)
    }

    /// No runnable operations exist for this call.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(BashOperationsErrorKind::Unavailable, message)
    }

    /// Any other failure.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(BashOperationsErrorKind::Failed, message)
    }

    /// Whether the session should report the command as cancelled.
    pub fn is_cancellation(&self) -> bool {
        matches!(
            self.kind,
            BashOperationsErrorKind::Cancelled | BashOperationsErrorKind::TimedOut
        )
    }
}

impl std::fmt::Display for BashOperationsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BashOperationsError {}

/// Why a `BashOperations` token could not be claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    /// The token was never minted by this host (a JS random string, stale
    /// runtime, or an evicted pending token).
    Unminted,
    /// The token already has a live sink: a second executor must not overwrite
    /// the running one.
    InUse,
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unminted => {
                "the custom bash operations token was not minted by this host \
                 (the operations object is stale or was never exported)"
            }
            Self::InUse => "the custom bash operations token is already executing",
        })
    }
}

impl std::error::Error for ClaimError {}

struct Registration {
    id: u64,
    sink: ChunkSink,
}

#[derive(Default)]
struct Table {
    next_mint: u64,
    /// Host-minted tokens not yet claimed, oldest first.
    minted: VecDeque<String>,
    next_registration: u64,
    sinks: HashMap<String, Registration>,
}

fn table() -> &'static Mutex<Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(Table::default()))
}

fn with_table<R>(f: impl FnOnce(&mut Table) -> R) -> R {
    let mut table = table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut table)
}

/// Mint one host-owned token for an exported `BashOperations.exec`.
///
/// Only a minted token can be claimed; the returned string is opaque to the
/// script. The pending set is bounded and evicts the oldest entry.
pub fn mint_token() -> String {
    with_table(|table| {
        table.next_mint = table.next_mint.wrapping_add(1);
        let token = format!("bash-op-{}", table.next_mint);
        if table.minted.len() >= MAX_PENDING_TOKENS {
            table.minted.pop_front();
        }
        table.minted.push_back(token.clone());
        token
    })
}

/// Atomically move `token` from the pending set to a live sink.
///
/// Fails for an unminted token and for a token that already has a sink, so a
/// second `exec` can never replace a running one.
pub fn claim_sink(token: &str, sink: ChunkSink) -> Result<SinkGuard, ClaimError> {
    with_table(|table| {
        let Some(position) = table.minted.iter().position(|minted| minted == token) else {
            return Err(if table.sinks.contains_key(token) {
                ClaimError::InUse
            } else {
                ClaimError::Unminted
            });
        };
        table.minted.remove(position);
        let id = table.next_registration;
        table.next_registration = table.next_registration.wrapping_add(1);
        table
            .sinks
            .insert(token.to_owned(), Registration { id, sink });
        Ok(SinkGuard {
            token: token.to_owned(),
            id,
        })
    })
}

/// Deliver one output chunk to the token's registered sink. Unknown tokens
/// (a released/aborted command) drop the chunk.
pub fn deliver_chunk(token: &str, data: &str) {
    let sink = with_table(|table| table.sinks.get(token).map(|entry| entry.sink.clone()));
    if let Some(sink) = sink {
        sink(data);
    }
}

/// Mint and claim in one step for a caller outside the JS path. Test-only
/// seam; the returned guard unregisters on drop.
#[doc(hidden)]
pub fn register_sink_for_test(sink: ChunkSink) -> (String, SinkGuard) {
    let token = mint_token();
    match claim_sink(&token, sink) {
        Ok(guard) => (token, guard),
        // Unreachable by construction: `mint_token` just added this token to
        // the pending set and no sink holds it yet.
        Err(error) => panic!("a freshly minted token must claim exactly once: {error}"),
    }
}

/// Removes the sink when the execution ends (normal, error or future drop).
///
/// The registration id makes the removal conditional: an old guard that is
/// dropped after its token was re-minted and re-claimed (same string only if
/// the counter wrapped) must not delete the NEW sink.
pub struct SinkGuard {
    token: String,
    id: u64,
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        with_table(|table| {
            if table
                .sinks
                .get(&self.token)
                .is_some_and(|entry| entry.id == self.id)
            {
                table.sinks.remove(&self.token);
            }
        });
    }
}
