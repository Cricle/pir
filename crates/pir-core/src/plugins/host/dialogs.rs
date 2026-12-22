use super::*;

// ---------------------------------------------------------------------------
// Native dialog request/reply cell
// ---------------------------------------------------------------------------

/// First correlation id a NATIVE [`UiService`](crate::plugins::plugin::services::UiService)
/// dialog may use.
///
/// JS dialogs take `1, 2, 3, ...` from the runtime's own counter. Native ids
/// start in the top half of the `u64` space, so both faces put their requests
/// on the SAME [`crate::extensions::Notification::DialogRequest`] queue, are
/// promoted by the SAME FIFO overlay queue, and are answered by the SAME TUI
/// dialog responder without ever colliding. The id travels as the same `u64`
/// field and the same decimal-string reply key either face uses.
pub const NATIVE_DIALOG_ID_BASE: u64 = 1 << 63;

/// Typed request/reply half of a native `UiService::select/confirm/input/editor`
/// call.
///
/// The request itself does NOT live here: it is one ordinary
/// [`crate::extensions::Notification::DialogRequest`] on the JS runtime's
/// presentation queue (the exact kind/title/options wire shape the JS host fn
/// emits), so the TUI overlay, the FIFO `dialog_queue` promotion and the
/// timeout sweep need no native-specific queue. This cell owns only the
/// correlation half: the native id allocator and the one-shot reply sender the
/// TUI responder resolves. A cancelled or timed-out native future removes its
/// own entry ([`Self::cancel`]), so waiters never leak.
#[derive(Default)]
pub struct NativeDialogCell {
    /// Monotonic native sequence; ids are [`NATIVE_DIALOG_ID_BASE`] + this.
    next_id: AtomicU64,
    /// Pending native waiters keyed by dialog id.
    waiters: Mutex<std::collections::HashMap<u64, oneshot::Sender<JsonValue>>>,
}

impl NativeDialogCell {
    /// Whether `id` belongs to the reserved native range.
    pub fn is_native_dialog_id(id: u64) -> bool {
        id >= NATIVE_DIALOG_ID_BASE
    }

    /// Allocate a unique id and register its one-shot reply channel.
    ///
    /// The id is reserved before the caller pushes the notification, so a
    /// reply can never arrive for an unregistered id.
    pub fn register(&self) -> (u64, oneshot::Receiver<JsonValue>) {
        let id = NATIVE_DIALOG_ID_BASE.wrapping_add(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        (id, receiver)
    }

    /// Deliver one dialog reply (the TUI's settle/submit/cancel/timeout
    /// branch). Returns `false` when the waiter is gone — a dropped or
    /// timed-out future — so the responder can stay silent instead of
    /// reviving it.
    pub fn respond(&self, id: u64, value: JsonValue) -> bool {
        let sender = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        sender.is_some_and(|sender| sender.send(value).is_ok())
    }

    /// Remove a pending waiter without resolving it (future dropped, cancelled
    /// or past its deadline).
    pub fn cancel(&self, id: u64) {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Live waiter count (zero after every dialog settles, cancels or times
    /// out). Test/diagnostic probe for the no-leak contract.
    #[doc(hidden)]
    pub fn pending(&self) -> usize {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}
