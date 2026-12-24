#![forbid(unsafe_code)]
//! Memory that is shared by what runs at the same time.
//!
//! Some searches keep a few bytes for every document or term they match. A single one is no problem, but
//! a server can get a hundred of them at once.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::error::{Result, SiltError};

/// Limits how much memory is in use at the same time. Whoever needs more than is left waits for others
/// to finish, and those who need less go first.
///
/// Whoever came first can have any amount, which does not count. So there is always one that goes on,
/// although others can have a part while they wait for more, and it is everybody's turn at some point.
/// All of them together need at most the budget and what the largest needs.
#[derive(Debug)]
pub struct MemoryBudget {
    bytes: usize,
    max_delay: Duration,
    state: Mutex<BudgetState>,
    changed: Condvar,
}

#[derive(Debug)]
struct BudgetState {
    /// Parts of everyone who has one or waits for it, by when they came.
    parts: BTreeMap<u64, Part>,
    next_number: u64,
}

#[derive(Debug, Default, Clone, Copy)]
struct Part {
    bytes: usize,
    /// How many more bytes its owner waits for, if any.
    wanted: Option<usize>,
}

impl MemoryBudget {
    /// Most bytes beyond its part that anybody may use. What needs little so never waits for what needs a
    /// lot.
    pub const UNCOUNTED_BYTES: usize = 1024 * 1024;

    /// Creates a budget of `bytes`. Nobody waits longer than `max_delay` until they have all they need.
    #[must_use]
    pub const fn new(bytes: usize, max_delay: Duration) -> Self {
        Self {
            bytes,
            max_delay,
            state: Mutex::new(BudgetState {
                parts: BTreeMap::new(),
                next_number: 0,
            }),
            changed: Condvar::new(),
        }
    }

    /// Returns a part of the budget that is still empty.
    #[must_use]
    pub fn reservation(self: &Arc<Self>) -> MemoryReservation {
        MemoryReservation {
            budget: Arc::clone(self),
            number: None,
            bytes: 0,
            waited: Duration::ZERO,
        }
    }

    /// Notes that the part `known`, or a new one, has to grow by `more` bytes. Returns its number.
    fn want(&self, known: Option<u64>, more: usize) -> (u64, MutexGuard<'_, BudgetState>) {
        let mut state = self.state();
        let number = known.unwrap_or(state.next_number);
        if known.is_none() {
            state.next_number = number.wrapping_add(1);
        }
        state.parts.entry(number).or_default().wanted = Some(more);
        (number, state)
    }

    /// Waits up to `max_delay` until the part `known`, or a new one, can grow by `more` bytes. Returns its
    /// number and whether it did.
    fn wait_for(&self, known: Option<u64>, more: usize, max_delay: Duration) -> (u64, bool) {
        // Others make way for whoever wants more, so they must not see it before it really has to wait.
        let (number, state) = self.want(known, more);
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, max_delay, |state| {
                !state.allows(number, more, self.bytes)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let is_allowed = state.allows(number, more, self.bytes);
        if let Some(part) = state.parts.get_mut(&number) {
            part.wanted = None;
            if is_allowed {
                part.bytes = part.bytes.saturating_add(more);
            }
        }
        drop(state);
        // There may be enough left for the next one, too.
        self.changed.notify_all();
        (number, is_allowed)
    }

    fn state(&self) -> MutexGuard<'_, BudgetState> {
        // Nothing can panic while it holds the lock, so the state is right in any case.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl BudgetState {
    /// Returns whether the part `number` can grow by `more` bytes in a budget of `bytes`.
    fn allows(&self, number: u64, more: usize, bytes: usize) -> bool {
        let mut parts = self.parts.iter();
        if parts.next().is_none_or(|(&first, _)| first == number) {
            return true;
        }
        let counted = parts.map(|(_, part)| part.bytes);
        let total = counted.fold(more, usize::saturating_add);
        let is_next = (self.parts.iter())
            .filter_map(|(&other, part)| Some((part.wanted?, other)))
            .all(|other| other >= (more, number));
        is_next && total <= bytes
    }
}

/// Part of a [`MemoryBudget`], which others can use again once this is dropped.
#[derive(Debug)]
pub struct MemoryReservation {
    budget: Arc<MemoryBudget>,
    /// Tells when this first had to wait for a part. `None` as long as it has none.
    number: Option<u64>,
    bytes: usize,
    /// How long it took in total to get this part.
    waited: Duration,
}

impl MemoryReservation {
    /// Waits until this part of the budget may have `bytes` in total. It keeps what it has if that is
    /// more, or almost enough.
    ///
    /// # Errors
    /// Returns [`SiltError::Busy`] if others do not leave enough in time.
    pub fn grow_to(&mut self, bytes: usize) -> Result<()> {
        let more = bytes.saturating_sub(self.bytes);
        if more <= MemoryBudget::UNCOUNTED_BYTES {
            return Ok(());
        }
        let start = Instant::now();
        let max_delay = self.budget.max_delay.saturating_sub(self.waited);
        let (number, is_allowed) = self.budget.wait_for(self.number, more, max_delay);
        self.number = Some(number);
        self.waited = self.waited.saturating_add(start.elapsed());
        if is_allowed {
            self.bytes = bytes;
            return Ok(());
        }
        // Whoever has nothing would otherwise still count as someone who came before the others.
        self.shrink_to(self.bytes);
        Err(SiltError::Busy)
    }

    /// Lets others use all of this part but `bytes`.
    pub fn shrink_to(&mut self, bytes: usize) {
        let Some(number) = self.number else {
            return;
        };
        let mut state = self.budget.state();
        if bytes > MemoryBudget::UNCOUNTED_BYTES && self.bytes > 0 {
            self.bytes = self.bytes.min(bytes);
            if let Some(part) = state.parts.get_mut(&number) {
                part.bytes = self.bytes;
            }
        } else {
            self.bytes = 0;
            self.number = None;
            self.waited = Duration::ZERO;
            state.parts.remove(&number);
        }
        drop(state);
        self.budget.changed.notify_all();
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        self.shrink_to(0);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    const MB: usize = 1024 * 1024;
    /// If nobody woke a waiting thread up, its test would take this long.
    const LONG: Duration = Duration::from_secs(60);
    const NONE: [usize; 0] = [];

    fn budget(bytes: usize, max_delay: Duration) -> Arc<MemoryBudget> {
        Arc::new(MemoryBudget::new(bytes, max_delay))
    }

    fn reserve(budget: &Arc<MemoryBudget>, bytes: usize) -> Result<MemoryReservation> {
        let mut reservation = budget.reservation();
        reservation.grow_to(bytes)?;
        Ok(reservation)
    }

    fn wait_until_waiting(budget: &MemoryBudget, count: usize) {
        let waiting = || {
            (budget.state().parts.values())
                .filter(|part| part.wanted.is_some())
                .count()
        };
        while waiting() < count {
            thread::yield_now();
        }
    }

    fn sizes(budget: &MemoryBudget) -> Vec<usize> {
        (budget.state().parts.values())
            .map(|part| part.bytes)
            .collect()
    }

    #[test]
    fn searches_that_grow_at_the_same_time_all_finish_within_the_budget() {
        const BUDGET: usize = 20 * MB;
        const LARGEST: usize = 13 * MB;
        let budget = budget(BUDGET, LONG);
        let used = AtomicUsize::new(0);
        thread::scope(|scope| {
            for thread in 0..12 {
                let (budget, used) = (&budget, &used);
                scope.spawn(move || {
                    for round in 0..200 {
                        // Together the first steps fill the budget, so without an order all would wait.
                        // Every step takes more than what does not count.
                        let mut reservation = budget.reservation();
                        let mut own = 0;
                        for bytes in [2 * MB, 5 * MB, (7 + (thread + round) % 7) * MB] {
                            assert!(reservation.grow_to(bytes).is_ok());
                            let before = used.fetch_add(bytes - own, Ordering::SeqCst);
                            assert!(before + bytes - own <= BUDGET + LARGEST);
                            own = bytes;
                            thread::yield_now();
                        }
                        used.fetch_sub(own, Ordering::SeqCst);
                        drop(reservation);
                    }
                });
            }
        });
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn little_memory_never_has_to_be_waited_for() {
        let budget = budget(0, Duration::ZERO);
        let more = MemoryBudget::UNCOUNTED_BYTES + 1;
        let first = reserve(&budget, more);
        assert!(first.is_ok());
        assert!(reserve(&budget, MemoryBudget::UNCOUNTED_BYTES).is_ok());
        assert!(matches!(reserve(&budget, more), Err(SiltError::Busy)));
        drop(first);
        assert!(reserve(&budget, more).is_ok());
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn nobody_is_turned_away_while_there_is_enough_for_all() {
        let budget = budget(100 * MB, Duration::ZERO);
        thread::scope(|scope| {
            for thread in 0..8 {
                let budget = &budget;
                scope.spawn(move || {
                    for _ in 0..2_000 {
                        assert!(reserve(budget, (2 + thread) * MB).is_ok());
                    }
                });
            }
        });
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn whoever_came_first_does_not_count() {
        let budget = budget(4 * MB, Duration::ZERO);
        let first = reserve(&budget, 100 * MB);
        assert!(first.is_ok());
        let second = reserve(&budget, 2 * MB);
        assert!(second.is_ok());
        assert!(reserve(&budget, 3 * MB).is_err());
        let third = reserve(&budget, 2 * MB);
        assert!(third.is_ok());
        drop(first);
        // Now it is the second one that does not count.
        assert!(reserve(&budget, 100 * MB).is_err());
        assert!(reserve(&budget, 2 * MB).is_ok());
        assert_eq!(sizes(&budget), [2 * MB, 2 * MB]);
    }

    #[test]
    fn those_who_need_the_same_take_turns_and_those_who_need_less_go_first() {
        let budget = budget(10 * MB, LONG);
        let first = reserve(&budget, 2 * MB);
        assert!(first.is_ok());
        let second = reserve(&budget, 6 * MB);
        assert!(second.is_ok());
        let finished = Mutex::new(Vec::new());
        thread::scope(|scope| {
            for (position, bytes) in [8, 6, 7, 6].into_iter().enumerate() {
                let (budget, finished) = (&budget, &finished);
                scope.spawn(move || {
                    let reservation = reserve(budget, bytes * MB);
                    assert!(reservation.is_ok());
                    finished.lock().unwrap().push(position);
                });
                wait_until_waiting(budget, position + 1);
            }
            assert!(reserve(&budget, 4 * MB).is_ok());
            assert!(finished.lock().unwrap().is_empty());
            // The first one stays, so that all others count.
            drop(second);
        });
        assert_eq!(*finished.lock().unwrap(), [1, 3, 2, 0]);
        drop(first);
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn it_is_the_turn_of_what_needs_the_most_once_all_before_it_are_done() {
        let budget = budget(10 * MB, LONG);
        let first = reserve(&budget, 6 * MB);
        assert!(first.is_ok());
        thread::scope(|scope| {
            let largest = scope.spawn(|| reserve(&budget, 11 * MB).is_ok());
            wait_until_waiting(&budget, 1);
            let later = reserve(&budget, 4 * MB);
            assert!(later.is_ok());
            drop(first);
            assert!(largest.join().unwrap());
            drop(later);
        });
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn whoever_gives_up_lets_others_go_on_and_keeps_its_part() {
        let budget = budget(10 * MB, Duration::from_millis(50));
        let first = reserve(&budget, 5 * MB);
        assert!(first.is_ok());
        let mut second = budget.reservation();
        assert!(second.grow_to(2 * MB).is_ok());
        assert!(second.grow_to(11 * MB).is_err());
        assert_eq!(sizes(&budget), [5 * MB, 2 * MB]);
        assert!(reserve(&budget, 8 * MB).is_ok());
        drop(first);
        assert!(second.grow_to(11 * MB).is_ok());
        drop(second);
        assert_eq!(sizes(&budget), NONE);
    }

    #[test]
    fn growing_in_many_steps_does_not_take_longer() {
        let max_delay = Duration::from_millis(100);
        let budget = budget(2 * MB, max_delay);
        let first = reserve(&budget, 8 * MB);
        assert!(first.is_ok());
        let mut second = budget.reservation();
        assert!(second.grow_to(2 * MB).is_ok());

        let time_to_give_up = |second: &mut MemoryReservation| {
            let start = Instant::now();
            assert!(second.grow_to(4 * MB).is_err());
            start.elapsed()
        };
        assert!(time_to_give_up(&mut second) >= max_delay);
        let later: Duration = (0..20).map(|_| time_to_give_up(&mut second)).sum();
        assert!(later < max_delay * 10);
        // What comes after it has given everything back is something else, and may wait again.
        second.shrink_to(0);
        assert!(time_to_give_up(&mut second) >= max_delay);
        drop(first);
        assert!(second.grow_to(4 * MB).is_ok());
    }

    #[test]
    fn others_can_use_what_is_given_back() {
        let budget = budget(8 * MB, Duration::ZERO);
        let first = reserve(&budget, 2 * MB);
        let mut second = budget.reservation();
        assert!(second.grow_to(8 * MB).is_ok());
        assert!(reserve(&budget, 3 * MB).is_err());
        second.shrink_to(5 * MB);
        assert!(reserve(&budget, 3 * MB).is_ok());
        // It never gets more this way.
        second.shrink_to(100 * MB);
        assert_eq!(sizes(&budget), [2 * MB, 5 * MB]);
        second.shrink_to(MemoryBudget::UNCOUNTED_BYTES);
        assert_eq!(sizes(&budget), [2 * MB]);
        drop(first);
        assert_eq!(sizes(&budget), NONE);
    }
}
