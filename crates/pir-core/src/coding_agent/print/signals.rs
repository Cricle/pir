use super::*;

impl PrintTermination {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            signal: pir_ai_types::AbortSignal::new(),
            requested: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
        })
    }

    /// Record the termination request BEFORE aborting the run: the run's
    /// post-settle path checks `requested` to distinguish a real process
    /// termination from an extension abort.
    pub(crate) fn request(&self, code: i32) {
        self.exit_code.store(code, Ordering::SeqCst);
        self.requested.store(true, Ordering::SeqCst);
        self.signal.abort();
    }

    pub(crate) fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code.load(Ordering::SeqCst)
    }
}
