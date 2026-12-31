use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;

#[derive(Debug)]
pub enum OutboundError {
    Full,
    Closed,
    OverBudget,
}

struct OutboundInner {
    max_bytes: usize,
    queued_bytes: AtomicUsize,
}

#[derive(Clone)]
pub struct OutboundSender {
    tx: mpsc::Sender<Arc<str>>,
    inner: Arc<OutboundInner>,
}

pub struct OutboundReceiver {
    rx: mpsc::Receiver<Arc<str>>,
    inner: Arc<OutboundInner>,
}

pub fn outbound_channel(
    line_capacity: usize,
    max_bytes: usize,
) -> (OutboundSender, OutboundReceiver) {
    let (tx, rx) = mpsc::channel(line_capacity.max(1));
    let inner = Arc::new(OutboundInner {
        max_bytes: max_bytes.max(1),
        queued_bytes: AtomicUsize::new(0),
    });
    (
        OutboundSender {
            tx,
            inner: Arc::clone(&inner),
        },
        OutboundReceiver { rx, inner },
    )
}

impl OutboundInner {
    fn reserve(&self, bytes: usize) -> bool {
        let mut current = self.queued_bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > self.max_bytes {
                return false;
            }
            match self.queued_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn release(&self, bytes: usize) {
        self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }
}

struct Reservation {
    inner: Arc<OutboundInner>,
    bytes: usize,
}

impl Reservation {
    fn commit(mut self) {
        self.bytes = 0;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.inner.release(self.bytes);
        }
    }
}

impl OutboundSender {
    fn reserve(&self, bytes: usize) -> Result<Reservation, OutboundError> {
        if self.inner.reserve(bytes) {
            Ok(Reservation {
                inner: Arc::clone(&self.inner),
                bytes,
            })
        } else {
            Err(OutboundError::OverBudget)
        }
    }

    pub fn try_send(&self, line: Arc<str>) -> Result<(), OutboundError> {
        let reservation = self.reserve(line.len())?;
        match self.tx.try_send(line) {
            Ok(()) => {
                reservation.commit();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(line)) => {
                drop(reservation);
                let _ = line;
                Err(OutboundError::Full)
            }
            Err(mpsc::error::TrySendError::Closed(line)) => {
                drop(reservation);
                let _ = line;
                Err(OutboundError::Closed)
            }
        }
    }

    pub async fn send(&self, line: Arc<str>) -> Result<(), OutboundError> {
        let reservation = self.reserve(line.len())?;
        match self.tx.send(line).await {
            Ok(()) => {
                reservation.commit();
                Ok(())
            }
            Err(mpsc::error::SendError(line)) => {
                drop(reservation);
                let _ = line;
                Err(OutboundError::Closed)
            }
        }
    }

    pub fn queued_bytes(&self) -> usize {
        self.inner.queued_bytes.load(Ordering::Relaxed)
    }

    /// Free line slots in the bounded queue: how many more frames
    /// [`Self::try_send`] can accept without blocking.
    ///
    /// Every writer of a client's queue does so under the registry write lock
    /// (attach, broadcast and commit) or on the client's own socket task, so
    /// while `attach_subscriber` holds that lock no other producer can consume
    /// a slot before it enqueues the whole attach batch. The value is stable
    /// for the duration of that attach.
    pub fn free_line_slots(&self) -> usize {
        self.tx.capacity()
    }

    /// Free bytes in the queue's byte budget.
    ///
    /// Same stability argument as [`Self::free_line_slots`]: all writers hold
    /// the registry lock, so `attach_subscriber` can pre-check a whole batch
    /// without a concurrent producer moving `queued_bytes` underneath it.
    pub fn free_bytes(&self) -> usize {
        self.inner
            .max_bytes
            .saturating_sub(self.inner.queued_bytes.load(Ordering::Relaxed))
    }

    /// Whether `lines` more frames totalling `bytes` fit the bounded queue
    /// right now, both by slot count and by byte budget.
    ///
    /// This is a pre-check only: the actual enqueue is still unbounded
    /// `try_send`, but while the caller holds the registry lock (as
    /// `attach_subscriber` does) the answer cannot change before those sends.
    pub fn can_queue(&self, lines: usize, bytes: usize) -> bool {
        self.free_line_slots() >= lines && self.free_bytes() >= bytes
    }
}

impl Drop for OutboundReceiver {
    fn drop(&mut self) {
        self.rx.close();
        while let Ok(line) = self.rx.try_recv() {
            self.inner.release(line.len());
        }
    }
}

impl OutboundReceiver {
    pub async fn recv(&mut self) -> Option<Arc<str>> {
        let line = self.rx.recv().await?;
        self.inner.release(line.len());
        Some(line)
    }
}
