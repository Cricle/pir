//! The chunk-sink table behind the `user_bash` operations host function.
//!
//! A `user_bash` handler may return a `{operations}` object holding an
//! `exec(command, cwd, {onData, …})` closure that cannot cross the JSON host
//! boundary; the prelude keeps it in QuickJS state and exports it under a
//! token (`__pirBashOperations`). The sync host fn `bashOperationData` appends
//! streamed chunks here, and the session-side executor registers/removes the
//! entry around the call.
//!
//! Deliberately a small process-wide map (not runtime state): the host fn is a
//! plain closure that must not re-enter the actor or take the runtime-state
//! lock while a JS turn is suspended.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Wire key the prelude puts on an exported `{operations}` object.
pub const OPERATIONS_TOKEN_KEY: &str = "__pirBashOperations";

type ChunkSink = Arc<dyn Fn(&str) + Send + Sync>;

fn sinks() -> &'static Mutex<HashMap<String, ChunkSink>> {
    static SINKS: OnceLock<Mutex<HashMap<String, ChunkSink>>> = OnceLock::new();
    SINKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Deliver one output chunk to the token's registered sink. Unknown tokens
/// (a released/aborted command) drop the chunk.
pub fn deliver_chunk(token: &str, data: &str) {
    let sink = sinks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(token)
        .cloned();
    if let Some(sink) = sink {
        sink(data);
    }
}

/// Registers a sink outside the JS path. Test-only seam; the returned guard
/// unregisters on drop.
#[doc(hidden)]
pub fn register_sink_for_test(token: &str, sink: Arc<dyn Fn(&str) + Send + Sync>) -> impl Drop {
    sinks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(token.to_owned(), sink);
    SinkRegistration {
        token: token.to_owned(),
    }
}

/// Removes the sink when the execution ends (normal, error or future drop).
struct SinkRegistration {
    token: String,
}

impl Drop for SinkRegistration {
    fn drop(&mut self) {
        sinks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.token);
    }
}
