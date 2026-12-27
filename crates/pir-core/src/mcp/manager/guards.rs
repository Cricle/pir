use super::*;

/// Restores `Stale` when a discovery future ends without recording a result
/// (cancelled by a timeout/abort), so the next call retries instead of
/// observing a permanently `Discovering` server.
pub(in crate::mcp) struct DiscoveryGuard<'a> {
    pub(in crate::mcp) connection: &'a ServerConnection,
}

impl Drop for DiscoveryGuard<'_> {
    fn drop(&mut self) {
        let _ = self.connection.readiness.compare_exchange(
            ServerReadiness::Discovering.code(),
            ServerReadiness::Stale.code(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

/// Clears the single-flight token and wakes the waiters when a connect ends —
/// by finishing, failing, or being cancelled (the drop runs on cancellation
/// too, so an abandoned connect never leaves the server permanently busy).
pub(in crate::mcp) struct ConnectFlight<'a> {
    pub(in crate::mcp) connection: &'a ServerConnection,
}

impl Drop for ConnectFlight<'_> {
    fn drop(&mut self) {
        self.connection.connecting.store(false, Ordering::SeqCst);
        self.connection.notify_settled();
    }
}

/// Clears the "close in progress" marker and wakes the waiters when a close
/// ends, cancellation included.
pub(in crate::mcp) struct ClosingGuard<'a> {
    pub(in crate::mcp) connection: &'a ServerConnection,
}

impl Drop for ClosingGuard<'_> {
    fn drop(&mut self) {
        self.connection.closing.store(false, Ordering::SeqCst);
        self.connection.notify_settled();
    }
}
