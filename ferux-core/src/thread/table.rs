//! The bookkeeping of threads: what each one does now, and whose turn is next.
//!
//! All threads are in one [`Table`], each in a slot of its own. A slot is in at
//! most one list at a time: the ready threads, the finished ones, or the free
//! slots. A list needs no memory of its own, because each slot has the number of
//! the next one. So moving a thread from one list to another never allocates or
//! frees memory, and an interrupt handler may do it. Only [`Table::reserve`]
//! allocates.
//!
//! The table also counts the ticks of the timer that the running thread has left
//! in its turn. It does not know what sends the ticks, or how long one is.
//!
//! The table does not start, switch or free anything. It holds one value for each
//! thread and hands it out. In the kernel, that is a pointer to the memory of the
//! thread, and in the unit tests a number.
//!
//! This file has no `unsafe` code. A mistake in it can give a wrong order or a
//! panic, but no access to wrong memory.

#![forbid(unsafe_code)]

use alloc::collections::TryReserveError;
use alloc::vec::Vec;

/// How many ticks of the timer a turn has. After the last one, the next ready
/// thread is due.
///
/// A turn can start right before a tick. So it takes between one and two times the
/// time from one tick to the next. With 1 instead of 2, a thread could get almost no
/// time.
const TURN_TICKS: u32 = 2;

/// What a thread does now. It also says which list its slot is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// It waits for its turn, in the list `ready`.
    Ready,
    /// It runs on the CPU core. Its slot is in no list.
    Running,
    /// It has ended, but its memory is still there. It is in the list
    /// `finished`.
    Finished,
    /// There is no thread in the slot. It is in the list `free`.
    Free,
}

/// A place in the table.
struct Slot<T> {
    state: State,
    /// The number of the next slot in the same list.
    next: Option<usize>,
    /// The thread, unless the slot is free.
    thread: Option<T>,
}

/// A list of slots. New ones go to the end, and the first one is taken out.
struct List {
    first: Option<usize>,
    last: Option<usize>,
}

impl List {
    const fn new() -> Self {
        Self {
            first: None,
            last: None,
        }
    }

    /// Puts slot `number`, which must be in no list, at the end.
    fn push<T>(&mut self, slots: &mut [Slot<T>], number: usize) {
        slots[number].next = None;
        match self.last {
            Some(last) => slots[last].next = Some(number),
            None => self.first = Some(number),
        }
        self.last = Some(number);
    }

    /// Takes out the first slot, and returns its number.
    fn pop<T>(&mut self, slots: &mut [Slot<T>]) -> Option<usize> {
        let first = self.first?;
        self.first = slots[first].next.take();
        if self.first.is_none() {
            self.last = None;
        }
        Some(first)
    }
}

/// All threads. The scheduler has one table, in a static. Unit tests make their
/// own.
pub(super) struct Table<T> {
    slots: Vec<Slot<T>>,
    /// The threads that wait for their turn. The first one is next.
    ready: List,
    /// The threads that have ended.
    finished: List,
    /// The slots without a thread.
    free: List,
    /// The slot of the thread that runs. `None` before the first thread.
    running: Option<usize>,
    /// How many ticks the running thread has left. One number is enough for all
    /// threads, because every turn starts with [`TURN_TICKS`].
    ticks_left: u32,
    /// The number for the next thread.
    next_number: u64,
}

impl<T: Copy> Table<T> {
    /// A table without threads.
    pub(super) const fn new() -> Self {
        Self {
            slots: Vec::new(),
            ready: List::new(),
            finished: List::new(),
            free: List::new(),
            running: None,
            ticks_left: 0,
            next_number: 0,
        }
    }

    /// Makes room for one more thread, and returns the number for it. The first
    /// thread gets 0, and no number is ever returned again.
    ///
    /// If there is no memory, nothing changes.
    pub(super) fn reserve(&mut self) -> Result<u64, TryReserveError> {
        if self.free.first.is_none() {
            self.slots.try_reserve(1)?;
        }
        let number = self.next_number;
        self.next_number += 1;
        Ok(number)
    }

    /// Adds the thread that runs already. Call [`reserve`](Self::reserve) first,
    /// so that this does not need memory.
    ///
    /// # Panics
    ///
    /// Panics if there is a running thread already.
    pub(super) fn add_running(&mut self, thread: T) {
        self.add(thread, State::Running);
    }

    /// Adds a thread that waits for its turn, behind all others. Call
    /// [`reserve`](Self::reserve) first, so that this does not need memory.
    pub(super) fn add_ready(&mut self, thread: T) {
        self.add(thread, State::Ready);
    }

    /// Ends the turn of the running thread and starts that of the next one.
    /// Returns the two threads, in this order.
    ///
    /// If no other thread is ready, nothing changes, and the running thread goes
    /// on.
    pub(super) fn next_turn(&mut self) -> Option<(T, T)> {
        // Taken out first, so the running thread is never its own successor.
        let next = self.ready.pop(&mut self.slots)?;
        Some(self.replace_running(State::Ready, next))
    }

    /// Counts a tick of the timer in the turn of the running thread. This never
    /// ends the turn, see [`preempt`](Self::preempt).
    pub(super) fn tick(&mut self) {
        // It stays 0 while no other thread is ready.
        self.ticks_left = self.ticks_left.saturating_sub(1);
    }

    /// Does the same as [`next_turn`](Self::next_turn), but only if the running
    /// thread has no ticks left.
    ///
    /// If no other thread is ready then, the running thread goes on without a new
    /// turn. So the first call after another thread is ready ends its turn.
    pub(super) fn preempt(&mut self) -> Option<(T, T)> {
        if self.ticks_left > 0 {
            return None;
        }
        self.next_turn()
    }

    /// Ends the running thread and starts the turn of the next one. Returns the
    /// two threads, in this order.
    ///
    /// # Panics
    ///
    /// Panics if no other thread is ready.
    pub(super) fn finish(&mut self) -> (T, T) {
        let next = self.ready.pop(&mut self.slots);
        let next = next.expect("the main thread never ends, so a thread is ready");
        self.replace_running(State::Finished, next)
    }

    /// Takes out the thread that ended first, and returns it. Nothing else in the
    /// table knows it any more, so its memory can be freed.
    pub(super) fn take_finished(&mut self) -> Option<T> {
        let number = self.finished.pop(&mut self.slots)?;
        let thread = self.slots[number].thread.take();
        self.change(number, State::Finished, State::Free);
        thread
    }

    /// Puts `thread` in a free slot, with the state `state`.
    fn add(&mut self, thread: T, state: State) {
        let number = self.free.pop(&mut self.slots).unwrap_or_else(|| {
            self.slots.push(Slot {
                state: State::Free,
                next: None,
                thread: None,
            });
            self.slots.len() - 1
        });
        self.slots[number].thread = Some(thread);
        self.change(number, State::Free, state);
    }

    /// Gives the running thread the state `state`, and lets the thread in slot
    /// `next`, which was taken out of the list `ready`, run in its place.
    fn replace_running(&mut self, state: State, next: usize) -> (T, T) {
        let running = self.running.take().expect("a thread is running");
        self.change(running, State::Running, state);
        self.change(next, State::Ready, State::Running);
        (self.thread(running), self.thread(next))
    }

    fn thread(&self, number: usize) -> T {
        self.slots[number].thread.expect("the slot has a thread")
    }

    /// Changes the state of slot `number`, and puts the slot where that state
    /// belongs. The slot must be out of its old list already. All changes go
    /// through here, so the state and the list always match.
    fn change(&mut self, number: usize, from: State, to: State) {
        let slot = &mut self.slots[number];
        assert!(slot.state == from, "a thread has the wrong state");
        slot.state = to;
        let list = match to {
            State::Ready => &mut self.ready,
            State::Finished => &mut self.finished,
            State::Free => &mut self.free,
            State::Running => {
                let old = self.running.replace(number);
                assert!(old.is_none(), "two threads run at the same time");
                self.ticks_left = TURN_TICKS;
                return;
            }
        };
        list.push(&mut self.slots, number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    /// Adds a thread with its own number as its value, and returns it.
    fn spawn(table: &mut Table<u64>) -> u64 {
        let number = table.reserve().unwrap();
        table.add_ready(number);
        number
    }

    /// A table with the main thread, which is number 0, and `others` more.
    fn table_with(others: u64) -> Table<u64> {
        let mut table = Table::new();
        let main = table.reserve().unwrap();
        assert_eq!(main, 0);
        table.add_running(main);
        for expected in 1..=others {
            assert_eq!(spawn(&mut table), expected);
        }
        table
    }

    /// The threads in a list, from the first to the last. Checks the list and
    /// the state of each of its slots.
    fn threads(table: &Table<u64>, list: &List, state: State) -> Vec<Option<u64>> {
        let mut threads = Vec::new();
        let (mut last, mut next) = (None, list.first);
        while let Some(number) = next {
            let slot = &table.slots[number];
            assert_eq!(slot.state, state);
            threads.push(slot.thread);
            assert!(threads.len() <= table.slots.len(), "the list is a circle");
            (last, next) = (next, slot.next);
        }
        assert_eq!(list.last, last);
        threads
    }

    /// What the table must do, in plain lists.
    #[derive(Default)]
    struct Model {
        running: u64,
        ticks_left: u32,
        ready: VecDeque<u64>,
        finished: VecDeque<u64>,
    }

    impl Model {
        /// Compares the table with the model. The lists and the running thread
        /// together must have every slot exactly once.
        fn check(&self, table: &Table<u64>) {
            let ready = threads(table, &table.ready, State::Ready);
            let finished = threads(table, &table.finished, State::Finished);
            let free = threads(table, &table.free, State::Free);
            assert!(ready.iter().flatten().eq(&self.ready));
            assert_eq!(ready.len(), self.ready.len());
            assert!(finished.iter().flatten().eq(&self.finished));
            assert_eq!(finished.len(), self.finished.len());
            assert!(free.iter().all(Option::is_none));
            let running = &table.slots[table.running.unwrap()];
            assert_eq!(running.state, State::Running);
            assert_eq!((running.next, running.thread), (None, Some(self.running)));
            assert_eq!(table.ticks_left, self.ticks_left);
            let in_lists = ready.len() + finished.len() + free.len();
            assert_eq!(in_lists + 1, table.slots.len());
        }
    }

    #[test]
    fn threads_take_turns_in_the_order_in_which_they_came() {
        let mut table = table_with(3);
        let turns: Vec<_> = (0..8).map(|_| table.next_turn().unwrap()).collect();
        let round: [(u64, u64); 4] = [(0, 1), (1, 2), (2, 3), (3, 0)];
        assert_eq!(turns, [round, round].concat());
    }

    #[test]
    fn a_thread_alone_goes_on() {
        let mut table = table_with(0);
        assert_eq!(table.next_turn(), None);
        assert_eq!(table.next_turn(), None);
        // It still is the running thread.
        spawn(&mut table);
        assert_eq!(table.next_turn(), Some((0, 1)));
    }

    #[test]
    fn a_table_without_threads_has_no_next_turn() {
        let mut table = Table::<u64>::new();
        assert_eq!(table.next_turn(), None);
        assert_eq!(table.take_finished(), None);
    }

    /// With `n` threads that are ready or running, each one waits for at most
    /// `n - 1` turns of others. Here, threads also start and end all the time.
    #[test]
    fn a_thread_waits_for_one_turn_of_each_thread_ahead_of_it() {
        let ready = |table: &Table<u64>| threads(table, &table.ready, State::Ready).len();
        for others in 1..10 {
            let mut table = table_with(others);
            // For each ready thread: how many turns had begun when it became
            // ready, and how many threads were ready before it.
            let mut waiting: HashMap<u64, (usize, usize)> =
                (1..=others).map(|n| (n, (0, n as usize - 1))).collect();
            for turns in 0..200 {
                let ahead = ready(&table);
                let (old, new) = if turns % 5 == 4 && table.running != Some(0) {
                    table.finish()
                } else {
                    let (old, new) = table.next_turn().unwrap();
                    waiting.insert(old, (turns, ahead));
                    (old, new)
                };
                assert_ne!(old, new);
                let (since, ahead) = waiting.remove(&new).unwrap();
                assert_eq!(turns - since, ahead, "thread {new}");
                if table.take_finished().is_some() {
                    let ahead = ready(&table);
                    waiting.insert(spawn(&mut table), (turns + 1, ahead));
                }
            }
        }
    }

    #[test]
    fn a_turn_ends_after_two_ticks() {
        let mut table = table_with(2);
        for turn in [(0, 1), (1, 2), (2, 0), (0, 1)] {
            assert_eq!(table.preempt(), None);
            table.tick();
            assert_eq!(table.preempt(), None);
            table.tick();
            assert_eq!(table.preempt(), Some(turn));
        }
    }

    #[test]
    fn a_thread_alone_goes_on_after_its_turn() {
        let mut table = table_with(0);
        // More ticks than a turn has.
        for _ in 0..5 {
            table.tick();
            assert_eq!(table.preempt(), None);
        }
        // Its turn is over already, so this needs no more ticks.
        spawn(&mut table);
        assert_eq!(table.preempt(), Some((0, 1)));
        assert_eq!(table.preempt(), None);
    }

    #[test]
    fn a_thread_always_continues_with_a_full_turn() {
        let mut table = table_with(2);
        // The main thread yields after one tick, and then thread 1 ends after one.
        table.tick();
        assert_eq!(table.next_turn(), Some((0, 1)));
        table.tick();
        assert_eq!(table.preempt(), None);
        assert_eq!(table.finish(), (1, 2));
        table.tick();
        assert_eq!(table.preempt(), None);
        table.tick();
        assert_eq!(table.preempt(), Some((2, 0)));
    }

    #[test]
    fn threads_that_are_always_ready_get_equally_many_turns() {
        for others in 1..10 {
            let mut table = table_with(others);
            let mut turns = vec![0u32; others as usize + 1];
            // The main thread runs already.
            turns[0] = 1;
            for interrupt in 0..500 {
                // Some interrupts are from another device than the timer.
                if interrupt % 3 != 0 {
                    table.tick();
                }
                if let Some((_, next)) = table.preempt() {
                    turns[next as usize] += 1;
                }
                let least = *turns.iter().min().unwrap();
                let most = *turns.iter().max().unwrap();
                assert!(most - least <= 1, "{turns:?}");
            }
            assert!(turns.iter().all(|&count| count > 10), "{turns:?}");
        }
    }

    #[test]
    fn a_finished_thread_never_runs_again() {
        let mut table = table_with(2);
        assert_eq!(table.next_turn(), Some((0, 1)));
        assert_eq!(table.finish(), (1, 2));
        assert_eq!(table.finish(), (2, 0));
        assert_eq!(table.next_turn(), None);
        // They come out in the order in which they ended, and only once.
        assert_eq!(table.take_finished(), Some(1));
        assert_eq!(table.take_finished(), Some(2));
        assert_eq!(table.take_finished(), None);
    }

    #[test]
    #[should_panic(expected = "the main thread never ends")]
    fn the_only_thread_cannot_end() {
        table_with(0).finish();
    }

    #[test]
    #[should_panic(expected = "two threads run at the same time")]
    fn a_second_running_thread_is_refused() {
        table_with(0).add_running(1);
    }

    #[test]
    fn slots_are_used_again_but_numbers_are_not() {
        let mut table = table_with(0);
        for expected in 1..=100 {
            assert_eq!(spawn(&mut table), expected);
            assert_eq!(table.next_turn(), Some((0, expected)));
            assert_eq!(table.finish(), (expected, 0));
            assert_eq!(table.take_finished(), Some(expected));
        }
        assert_eq!(table.slots.len(), 2);
    }

    /// Compares the table with plain lists, over many steps in an order that
    /// looks random but is the same in every run.
    #[test]
    fn many_steps_match_a_simple_model() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 20_000 };
        const MOST: usize = 24;
        let mut table = table_with(0);
        let mut model = Model {
            ticks_left: TURN_TICKS,
            ..Model::default()
        };
        let mut seed = 1u64;
        // A linear congruential generator, with the constants of MMIX.
        let mut random = |limit: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % limit
        };
        let mut started = 0;
        for _ in 0..ROUNDS {
            match random(6) {
                0 if model.ready.len() + model.finished.len() < MOST => {
                    started += 1;
                    assert_eq!(spawn(&mut table), started);
                    model.ready.push_back(started);
                }
                1 if model.running != 0 => {
                    let next = model.ready.pop_front().unwrap();
                    assert_eq!(table.finish(), (model.running, next));
                    model.finished.push_back(model.running);
                    model.running = next;
                    model.ticks_left = TURN_TICKS;
                }
                2 => assert_eq!(table.take_finished(), model.finished.pop_front()),
                3 => {
                    table.tick();
                    model.ticks_left = model.ticks_left.saturating_sub(1);
                }
                4 if model.ticks_left > 0 => assert_eq!(table.preempt(), None),
                choice => {
                    let expected = model.ready.pop_front().map(|next| {
                        model.ready.push_back(model.running);
                        model.ticks_left = TURN_TICKS;
                        (std::mem::replace(&mut model.running, next), next)
                    });
                    // Both ways to end a turn choose the same thread.
                    let turn = if choice == 4 {
                        table.preempt()
                    } else {
                        table.next_turn()
                    };
                    assert_eq!(turn, expected);
                }
            }
            model.check(&table);
        }
        assert!(started > ROUNDS as u64 / 20, "too few threads: {started}");
    }
}
