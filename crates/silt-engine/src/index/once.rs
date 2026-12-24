#![forbid(unsafe_code)]
//! A value that all searches share and that the first one to need it makes.

use std::sync::{Mutex, OnceLock, PoisonError};

use crate::error::Result;

/// Like [`OnceLock`], but making the value can fail. `OnceLock::get_or_try_init` is not stable yet.
///
/// While one thread makes the value, all others that need it wait. If each made its own instead, a
/// server that gets a hundred searches right after its start would need the memory a hundred times.
#[derive(Debug)]
pub(super) struct TryOnceLock<T> {
    value: OnceLock<T>,
    making: Mutex<()>,
}

impl<T> TryOnceLock<T> {
    pub(super) const fn new() -> Self {
        Self {
            value: OnceLock::new(),
            making: Mutex::new(()),
        }
    }

    /// Returns the value, which `make` provides if there is none yet. After an error, the next caller
    /// tries again.
    pub(super) fn get_or_try_init(&self, make: impl FnOnce() -> Result<T>) -> Result<&T> {
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        // The lock guards no data, so a panic in `make` leaves nothing behind that could be wrong.
        let _making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        let value = make()?;
        Ok(self.value.get_or_init(|| value))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::error::SiltError;

    #[test]
    fn threads_that_need_the_value_at_the_same_time_make_it_once() {
        const THREADS: usize = 16;
        let lock = TryOnceLock::new();
        let made = AtomicUsize::new(0);
        let start = Barrier::new(THREADS);
        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    start.wait();
                    let value = lock.get_or_try_init(|| {
                        // Long enough for all others to find that there is no value yet.
                        thread::sleep(Duration::from_millis(50));
                        Ok(made.fetch_add(1, Ordering::SeqCst))
                    });
                    assert_eq!(value.ok(), Some(&0));
                });
            }
        });
        assert_eq!(made.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_next_caller_tries_again_after_an_error() {
        let lock = TryOnceLock::new();
        let failed = lock.get_or_try_init(|| Err(SiltError::Busy));
        assert!(matches!(failed, Err(SiltError::Busy)));
        assert_eq!(lock.get_or_try_init(|| Ok(7)).ok(), Some(&7));
        assert_eq!(lock.get_or_try_init(|| Ok(8)).ok(), Some(&7));
    }
}
