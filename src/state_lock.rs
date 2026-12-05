//! A mutex that refuses to be locked twice by the same thread.
//!
//! `std::sync::Mutex` isn't re-entrant: a thread that locks it while already holding it waits
//! for itself forever. On the UI thread that freezes the window ("Not Responding") with nothing
//! in any log. The easy way to do it by accident is a lock taken inside a call's arguments,
//! because the guard lives until the end of the whole statement:
//!
//! ```ignore
//! note_playing_source(&state, library_source(&state.lock().unwrap(), uri)); // held here...
//! fn note_playing_source(state: ..) { state.lock() } // ...and locked again: frozen
//! ```
//!
//! [`StateMutex`] notes which thread holds it. A second lock from that same thread panics with
//! the line that asked for it, instead of hanging. The panic goes to `crash.log`, and the app
//! restarts and plays on, where a hang would need Task Manager and leave nothing to go on.

use std::{
    cell::Cell,
    ops::{Deref, DerefMut},
    panic::Location,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, MutexGuard, PoisonError, TryLockError,
    },
};

/// No thread holds the lock.
const NOBODY: u64 = 0;

fn this_thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static ID: Cell<u64> = const { Cell::new(NOBODY) };
    }
    ID.with(|id| {
        if id.get() == NOBODY {
            id.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        id.get()
    })
}

pub struct StateMutex<T> {
    inner: Mutex<T>,
    /// The thread holding `inner`, or [`NOBODY`].
    holder: AtomicU64,
    /// Where the holder locked it, for the panic message.
    held_at: Mutex<Option<&'static Location<'static>>>,
}

pub struct StateGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    lock: &'a StateMutex<T>,
}

impl<T> StateMutex<T> {
    pub fn new(value: T) -> Self {
        Self { inner: Mutex::new(value), holder: AtomicU64::new(NOBODY), held_at: Mutex::new(None) }
    }

    /// Locks it, as `std::sync::Mutex::lock` does, but panics rather than wait forever if this
    /// thread already holds it.
    #[track_caller]
    pub fn lock(&self) -> Result<StateGuard<'_, T>, PoisonError<StateGuard<'_, T>>> {
        let me = this_thread();
        let caller = Location::caller();
        if self.holder.load(Ordering::Acquire) == me {
            let first = self.held_at.lock().unwrap_or_else(PoisonError::into_inner).map(|at| at.to_string());
            panic!(
                "the app state was locked again by the thread already holding it, which would hang forever: \
                 locked at {}, locked again at {caller}",
                first.as_deref().unwrap_or("an unknown place"),
            );
        }
        let (guard, poisoned) = match self.inner.try_lock() {
            Ok(guard) => (guard, false),
            Err(TryLockError::Poisoned(error)) => (error.into_inner(), true),
            Err(TryLockError::WouldBlock) => match self.inner.lock() {
                Ok(guard) => (guard, false),
                Err(error) => (error.into_inner(), true),
            },
        };
        self.holder.store(me, Ordering::Release);
        *self.held_at.lock().unwrap_or_else(PoisonError::into_inner) = Some(caller);
        let guard = StateGuard { guard, lock: self };
        if poisoned {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }
}

impl<T> Drop for StateGuard<'_, T> {
    fn drop(&mut self) {
        // Cleared while `inner` is still held, so no other thread can have set it yet.
        self.lock.holder.store(NOBODY, Ordering::Release);
    }
}

impl<T> Deref for StateGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for StateGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn locks_and_unlocks() {
        let lock = StateMutex::new(1);
        *lock.lock().unwrap() += 1;
        assert_eq!(*lock.lock().unwrap(), 2);
    }

    #[test]
    fn a_second_lock_on_the_same_thread_panics_instead_of_hanging() {
        let lock = StateMutex::new(0);
        fn reads(lock: &StateMutex<i32>, _value: i32) -> i32 {
            *lock.lock().unwrap()
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // The pattern that froze the app on 2026-12-05.
            reads(&lock, *lock.lock().unwrap())
        }));
        let message = result.unwrap_err();
        let message = message.downcast_ref::<String>().unwrap();
        assert!(message.contains("locked again"), "{message}");
        assert!(message.contains("state_lock.rs"), "{message}");
    }

    #[test]
    fn other_threads_still_wait_their_turn() {
        let lock = Arc::new(StateMutex::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let lock = Arc::clone(&lock);
                std::thread::spawn(move || {
                    for _ in 0..1000 {
                        *lock.lock().unwrap() += 1;
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock().unwrap(), 8000);
    }
}
