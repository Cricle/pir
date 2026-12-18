#[cfg(not(feature = "parallel"))]
use core::cell::RefCell as Cell;

#[cfg(feature = "parallel")]
use std::sync::Mutex as Cell;

#[cfg(not(feature = "parallel"))]
pub use core::cell::RefMut as Lock;

#[cfg(not(feature = "parallel"))]
pub use alloc::rc::{Rc as Ref, Weak};

#[cfg(feature = "parallel")]
pub use std::sync::{Arc as Ref, MutexGuard as Lock, Weak};

#[repr(transparent)]
pub struct Mut<T: ?Sized>(Cell<T>);

impl<T> Mut<T> {
    pub fn new(inner: T) -> Self {
        Self(Cell::new(inner))
    }
}

impl<T: Default> Default for Mut<T> {
    fn default() -> Self {
        Mut::new(T::default())
    }
}

impl<T: ?Sized> Mut<T> {
    pub fn lock(&self) -> Lock<T> {
        #[cfg(not(feature = "parallel"))]
        {
            self.0.borrow_mut()
        }

        #[cfg(feature = "parallel")]
        {
            // Poison-tolerant on purpose. A panic anywhere while this lock is
            // held (a compiler worker unwinding mid-install, a host callback)
            // poisons it; unwrapping that turns every later use — crucially
            // the teardown that detaches the JIT backend — into a panic of its
            // own. Rust makes a panic inside a destructor non-unwinding, so
            // that aborts the process instead of letting the caller unwind.
            // The guarded data is a runtime handle table, not an invariant a
            // partial write can corrupt, so recovering the inner guard is the
            // correct behaviour: fall back to the interpreter instead of
            // aborting a host that had nothing to do with the bug. Measured
            // before this fix: `jit` exit 101 where the interpreter exits 0.
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    pub fn try_lock(&self) -> Option<Lock<T>> {
        #[cfg(not(feature = "parallel"))]
        {
            self.0.try_borrow_mut().ok()
        }

        #[cfg(feature = "parallel")]
        {
            self.0.try_lock().ok()
        }
    }
}
