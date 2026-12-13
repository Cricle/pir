//! The live session-streaming flag `ctx.waitForIdle` / `ctx.isIdle` read.
//!
//! `ctx.waitForIdle()` (upstream `ExtensionCommandContext.waitForIdle`)
//! resolves when no prompt run is in flight. The QuickJS host fns are
//! `'static`, so the flag cannot ride the per-runtime state borrow; it lives in
//! a shared cell keyed by the runtime's `RuntimeState` `Arc` pointer identity,
//! which the host pushes on every run start/end and the `waitForIdle` host fn
//! polls/awaits.
//!
//! Keying by the state `Arc` pointer makes the cell PER-RUNTIME: two
//! concurrently live runtimes in one process (server sessions, subagent
//! children, TUI + headless) never observe each other's streaming state.
//! Sequential runtimes that share one state `Arc` (tests, `/reload` reusing the
//! same state) share their cell, with the idle default and a stale `false` left
//! behind by a torn-down session being benign. The key is stable for the state
//! Arc's lifetime (an actor can never collide with a live one) and the entry is
//! removed when the actor thread exits, so a recycled heap address always
//! starts from a fresh idle cell.

use std::sync::{Arc, Mutex as StdMutex};

use crate::runtime::RuntimeState;

/// One runtime's streaming state plus the wake handle idle waiters park on.
pub struct SessionStreamShared {
    pub streaming: bool,
    pub idle_notify: Arc<tokio::sync::Notify>,
}

/// The keyed shared cells, built once per process (`Arc::new` is not const, so
/// a plain `static` initializer cannot construct the `Notify` handles).
fn lock_session_stream_cells(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<usize, SessionStreamShared>> {
    static CELLS: std::sync::OnceLock<
        StdMutex<std::collections::HashMap<usize, SessionStreamShared>>,
    > = std::sync::OnceLock::new();
    CELLS
        .get_or_init(StdMutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The cell key for one extension runtime: the address of its shared
/// `RuntimeState` `Arc` (stable for the Arc's lifetime; both the pushing host
/// and the host-fn closures hold clones of the same Arc).
pub fn session_stream_key(state: &Arc<StdMutex<RuntimeState>>) -> usize {
    Arc::as_ptr(state) as *const u8 as usize
}

/// Push the streaming flag into the runtime's cell and wake idle waiters on the
/// streaming→idle transition.
pub fn session_stream_push(key: usize, streaming: bool) {
    let notified = {
        let mut cells = lock_session_stream_cells();
        let shared = cells.entry(key).or_insert_with(|| SessionStreamShared {
            streaming: false,
            idle_notify: Arc::new(tokio::sync::Notify::new()),
        });
        shared.streaming = streaming;
        Arc::clone(&shared.idle_notify)
    };
    if !streaming {
        notified.notify_waiters();
    }
}

/// Snapshot the streaming flag plus the wake handle for `waitForIdle` waiters.
/// A missing cell (runtime never pushed, or already torn down) is idle.
pub fn session_stream_snapshot(key: usize) -> (bool, Arc<tokio::sync::Notify>) {
    let mut cells = lock_session_stream_cells();
    let shared = cells.entry(key).or_insert_with(|| SessionStreamShared {
        streaming: false,
        idle_notify: Arc::new(tokio::sync::Notify::new()),
    });
    (shared.streaming, Arc::clone(&shared.idle_notify))
}

/// Drop the runtime's cell (actor-thread exit guard): a later runtime whose
/// state `Arc` reuses the address must not inherit a stale streaming flag.
pub fn session_stream_remove(key: usize) {
    lock_session_stream_cells().remove(&key);
}

/// How many per-runtime session-streaming cells are registered process-wide
/// (test seam for the plan-only leak).
pub fn session_stream_cell_count() -> usize {
    lock_session_stream_cells().len()
}

/// The registered cell's streaming flag for one runtime, or `None` when the
/// runtime has no cell (the fresh idle default). Reads WITHOUT inserting,
/// unlike [`session_stream_snapshot`], so a probe cannot create the entry it is
/// checking for.
pub fn session_stream_cell_state(state: &Arc<StdMutex<RuntimeState>>) -> Option<bool> {
    lock_session_stream_cells()
        .get(&session_stream_key(state))
        .map(|shared| shared.streaming)
}
