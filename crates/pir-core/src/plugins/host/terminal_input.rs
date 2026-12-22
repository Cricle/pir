use super::*;

// ---------------------------------------------------------------------------
// Raw terminal input (native `ctx.ui.onTerminalInput`)
// ---------------------------------------------------------------------------

/// Default per-handler budget for [`PluginHost::dispatch_terminal_input`].
///
/// The TUI imposes a shorter synchronous decision budget
/// (`tui::terminal_input::TERMINAL_INPUT_SYNC_BUDGET`); this bound protects the
/// host/worker side from a handler that never returns.
pub const DEFAULT_TERMINAL_INPUT_HANDLER_TIMEOUT: Duration = Duration::from_millis(50);

/// Default per-call deadline for native (Rust) plugin handlers.
///
/// The native face shares the caller's task: unlike the QuickJS actor there is
/// no mailbox thread that can be abandoned, so a handler whose future never
/// resolves would pin the agent loop forever ([`PluginHost::emit`],
/// [`PluginHost::call_tool_with_context`] and [`PluginHost::dispatch_command`]).
/// Apply the same 30 s budget the JS runtime gives ordinary tool/command calls
/// ([`crate::extensions::DEFAULT_CALL_TIMEOUT`]) so a native handler is never
/// cut off earlier than its JS counterpart. Hosts that need a longer budget
/// (a native handler that legitimately streams for minutes) raise it with
/// [`PluginHost::set_native_call_timeout`].
pub const DEFAULT_NATIVE_CALL_TIMEOUT: Duration = crate::extensions::DEFAULT_CALL_TIMEOUT;

/// Bounds of the JS face's `terminal_input` budget. The JS prelude delivers
/// hooks through the actor mailbox, so an `await` in a handler (a dialog, a
/// small file read) easily outlives the native 50 ms budget; 2-5 s is the
/// async-handler window, capped so a hung handler cannot hold the adapter.
pub(super) const TERMINAL_INPUT_JS_HANDLER_MIN: Duration = Duration::from_secs(2);
pub(super) const TERMINAL_INPUT_JS_HANDLER_MAX: Duration = Duration::from_secs(5);

/// Native raw-terminal-input subscriptions (`UiService::on_terminal_input`).
///
/// The upstream JS face keeps its handlers in the prelude's registration
/// list; the native face keeps its own callbacks here, in registration order.
/// Both are consulted by [`PluginHost::dispatch_terminal_input`] for the same
/// physical input, so the two faces observe one event with identical
/// consume/replace semantics.
///
/// `interest` is the O(1) fast-path gate the TUI reads per key: a session
/// with no native registration skips the dispatch entirely (one atomic load),
/// exactly like the JS-side atomic gate (`ExtensionHandle::
/// has_terminal_input_handlers`).
#[derive(Default)]
pub struct TerminalInputRegistry {
    /// `(subscription id, handler)` in registration order.
    handlers: Mutex<Vec<(u64, Arc<dyn TerminalInputHandler>)>>,
    next_id: AtomicU64,
    /// `handlers` is non-empty. Kept as an atomic so the TUI's per-key fast
    /// path never takes the registry mutex.
    interest: AtomicBool,
}

impl TerminalInputRegistry {
    /// Register one native handler; the returned [`Subscription`] removes it
    /// (idempotently — cancelling twice is a no-op, matching upstream's
    /// unsubscribe function).
    pub fn register(self: &Arc<Self>, handler: Arc<dyn TerminalInputHandler>) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, handler));
        self.interest.store(true, Ordering::Release);
        let registry = Arc::clone(self);
        Subscription::new(move || registry.remove(id))
    }

    fn remove(&self, id: u64) {
        let mut handlers = self
            .handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        handlers.retain(|(handler_id, _)| *handler_id != id);
        self.interest.store(!handlers.is_empty(), Ordering::Release);
    }

    /// Snapshot the handlers in registration order. A handler unsubscribed
    /// mid-dispatch still finishes this round (upstream iterates the live
    /// `Set`, but a snapshot makes the "one dispatch per face" contract
    /// observable and cannot recurse).
    pub(super) fn snapshot(&self) -> Vec<Arc<dyn TerminalInputHandler>> {
        self.handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(_, handler)| Arc::clone(handler))
            .collect()
    }

    /// Whether any native subscription is live.
    pub fn has_handlers(&self) -> bool {
        self.interest.load(Ordering::Acquire)
    }
}
