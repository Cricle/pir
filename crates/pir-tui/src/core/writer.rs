use super::*;

impl OutputWriter {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(WriterState {
                queue: std::collections::VecDeque::new(),
                enqueued_seq: 0,
                settled_seq: 0,
                dropped_frames: 0,
                closed: false,
            }),
            drained: Condvar::new(),
            capacity,
            drop_epoch: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WriterState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue `bytes`, dropping the OLDEST pending frames when the queue is
    /// full. The caller holds the mutex only for O(queue) bookkeeping — no
    /// I/O — so this never blocks on a stalled console.
    pub(crate) fn enqueue(&self, bytes: Vec<u8>) {
        let mut state = self.lock();
        while state.queue.len() >= self.capacity {
            let Some(dropped) = state.queue.pop_front() else {
                break;
            };
            state.dropped_frames += 1;
            state.settled_seq = state.settled_seq.max(dropped.seq);
            self.drop_epoch.fetch_add(1, Ordering::Relaxed);
        }
        state.enqueued_seq += 1;
        let seq = state.enqueued_seq;
        state.queue.push_back(PendingFrame { seq, bytes });
        drop(state);
        // `notify_all`, not `notify_one`: the waiter set holds both the
        // writer thread (waiting for work) and any `flush_bounded` caller
        // (waiting for drain); waking only the flusher would leave the new
        // frame unclaimed.
        self.drained.notify_all();
    }

    /// Wait until every frame enqueued before this call has been written or
    /// dropped, or `timeout` elapses. Returns whether the queue drained
    /// within the bound. Never waits indefinitely.
    pub(crate) fn flush_bounded(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        let mut state = self.lock();
        let target = state.enqueued_seq;
        while state.settled_seq < target {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return false;
            }
            let (guard, _) = self
                .drained
                .wait_timeout(state, timeout - elapsed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        true
    }

    /// Tell the writer to finish the queued frames and exit.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.drained.notify_all();
    }

    pub(crate) fn dropped_frames(&self) -> u64 {
        self.lock().dropped_frames
    }

    pub(crate) fn pending_frames(&self) -> usize {
        self.lock().queue.len()
    }

    pub(crate) fn enqueued_seq(&self) -> u64 {
        self.lock().enqueued_seq
    }
}

/// Body of the `pir-tui-writer` thread: write + flush each chunk in queue
/// order, publishing the settled sequence after every chunk so
/// [`OutputWriter::flush_bounded`] can observe progress.
fn writer_loop(sink: &mut dyn TerminalSink, writer: &OutputWriter) {
    loop {
        let frame = {
            let mut state = writer.lock();
            loop {
                if let Some(frame) = state.queue.pop_front() {
                    break Some(frame);
                }
                if state.closed {
                    break None;
                }
                state = writer
                    .drained
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(frame) = frame else {
            break;
        };
        let _ = sink.write_all(&frame.bytes);
        let _ = sink.flush();
        let mut state = writer.lock();
        state.settled_seq = state.settled_seq.max(frame.seq);
        drop(state);
        writer.drained.notify_all();
    }
}

/// Spawn the dedicated writer thread. `Err` means the thread could not be
/// created; the terminal then falls back to the synchronous direct path for
/// every write (the same bounded semantics as before W10-I, never a panic).
pub(crate) fn spawn_writer(
    sink: Box<dyn TerminalSink>,
    writer: Arc<OutputWriter>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("pir-tui-writer".to_string())
        .spawn(move || {
            let mut sink = sink;
            writer_loop(sink.as_mut(), &writer);
        })
        .map(|_handle| ())
}

// ---------------------------------------------------------------------------
// TuiCore: the differential renderer + terminal driver.
// ---------------------------------------------------------------------------
