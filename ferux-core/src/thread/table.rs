//! The bookkeeping of threads: what each one does now, and whose turn is next.
//!
//! All threads are in one [`Table`], each in a slot of its own. A slot is in at
//! most one list at a time: the ready threads, the sleeping ones, the finished ones,
//! the free slots, or the threads that wait for the same event ([`Waiting`]). A list
//! needs no memory of its own, because each slot has the number of the next one. So
//! moving a thread from one list to another never allocates or frees memory, and an
//! interrupt handler may do it. Only [`Table::reserve`] and
//! [`Table::reserve_first`] allocate.
//!
//! One thread is special, the *idle thread*. It is in no list, and it runs only
//! while no other thread is ready.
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
    /// It waits for an event, in a list [`Waiting`], or for a tick of the timer, in
    /// the list `sleeping`. It gets no turn until it is woken.
    Blocked,
    /// It is the idle thread, and another thread runs. Its slot is in no list.
    Idle,
    /// It has ended, but its memory is still there. It is in the list
    /// `finished`.
    Finished,
    /// There is no thread in the slot. It is in the list `free`.
    Free,
}

/// Says which thread is meant, also after it has ended and its slot is in use again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Id {
    slot: usize,
    /// The number of the thread, which is never used again.
    pub(super) number: u64,
}

/// A place in the table.
struct Slot<T> {
    state: State,
    /// The number of the last thread that got this slot.
    number: u64,
    /// The slot of the thread that waits for the end of this one, if there is one.
    joining: Option<usize>,
    /// The tick that wakes the thread. It means something only in the list
    /// `sleeping`.
    wake_at: u64,
    /// The number of the next slot in the same list.
    next: Option<usize>,
    /// The thread, unless the slot is free.
    thread: Option<T>,
}

/// A list of slots. The first one is taken out.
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
        self.insert(slots, self.last, number);
    }

    /// Puts slot `number`, which must be in no list, behind slot `previous` of this
    /// list, or at the start if that is `None`.
    fn insert<T>(&mut self, slots: &mut [Slot<T>], previous: Option<usize>, number: usize) {
        let next = match previous {
            Some(previous) => slots[previous].next.replace(number),
            None => self.first.replace(number),
        };
        slots[number].next = next;
        if next.is_none() {
            self.last = Some(number);
        }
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

/// The threads that wait for the same event. The one that waits longest is first.
///
/// Only the slots of the table know the order, so use a list with one table only.
pub(super) struct Waiting(List);

impl Waiting {
    /// A list without threads.
    pub(super) const fn new() -> Self {
        Self(List::new())
    }
}

/// All threads. The scheduler has one table, in a static. Unit tests make their
/// own.
pub(super) struct Table<T> {
    slots: Vec<Slot<T>>,
    /// The threads that wait for their turn. The first one is next.
    ready: List,
    /// The threads that wait for a tick of the timer. The one that is woken first is
    /// first.
    sleeping: List,
    /// The threads that have ended.
    finished: List,
    /// The slots without a thread.
    free: List,
    /// The slot of the thread that runs. `None` before the first thread.
    running: Option<usize>,
    /// The slot of the idle thread, also while it runs. `None` before it is added.
    idle: Option<usize>,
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
            sleeping: List::new(),
            finished: List::new(),
            free: List::new(),
            running: None,
            idle: None,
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
        Ok(self.new_number())
    }

    /// Makes room for the first two threads, and returns their numbers, 0 and 1.
    /// So the main thread and the idle thread are added together or not at all.
    ///
    /// If there is no memory, nothing changes.
    pub(super) fn reserve_first(&mut self) -> Result<[u64; 2], TryReserveError> {
        self.slots.try_reserve(2)?;
        Ok([self.new_number(), self.new_number()])
    }

    /// Adds the thread that runs already. Call [`reserve`](Self::reserve) first,
    /// so that this does not need memory.
    ///
    /// # Panics
    ///
    /// Panics if there is a running thread already.
    pub(super) fn add_running(&mut self, number: u64, thread: T) {
        self.add(number, thread, State::Running);
    }

    /// Adds a thread that waits for its turn, behind all others. Call
    /// [`reserve`](Self::reserve) first, so that this does not need memory.
    pub(super) fn add_ready(&mut self, number: u64, thread: T) -> Id {
        let slot = self.add(number, thread, State::Ready);
        Id { slot, number }
    }

    /// Adds the idle thread. It gets a turn when no other thread is ready. Call
    /// [`reserve`](Self::reserve) first, so that this does not need memory.
    ///
    /// # Panics
    ///
    /// Panics if there is an idle thread already.
    pub(super) fn add_idle(&mut self, number: u64, thread: T) {
        assert!(self.idle.is_none(), "there is only one idle thread");
        self.idle = Some(self.add(number, thread, State::Idle));
    }

    /// Ends the turn of the running thread and starts that of the next one.
    /// Returns the two threads, in this order.
    ///
    /// If no other thread is ready, nothing changes, and the running thread goes
    /// on. The idle thread does not count as ready.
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
    /// thread has no ticks left, or if it is the idle thread, which has to give way
    /// at once.
    ///
    /// If no other thread is ready then, the running thread goes on without a new
    /// turn. So the first call after another thread is ready ends its turn.
    pub(super) fn preempt(&mut self) -> Option<(T, T)> {
        if self.ticks_left > 0 && !self.idle_runs() {
            return None;
        }
        self.next_turn()
    }

    /// Ends the running thread and starts the turn of the next one. Returns the
    /// two threads, in this order. The thread that waits for the end, if there is
    /// one, becomes ready first.
    ///
    /// # Panics
    ///
    /// Panics if no other thread is ready and there is no idle thread, or if the
    /// idle thread runs.
    pub(super) fn finish(&mut self) -> (T, T) {
        assert!(!self.idle_runs(), "the idle thread must not end");
        let running = self.running.expect("a thread is running");
        if let Some(joining) = self.slots[running].joining.take() {
            self.change(joining, State::Blocked, State::Ready);
        }
        let next = self.ready_or_idle();
        self.replace_running(State::Finished, next)
    }

    /// Puts the running thread at the end of `waiting` and starts the turn of the
    /// next one. Returns the two threads, in this order.
    ///
    /// # Panics
    ///
    /// Panics if no other thread is ready and there is no idle thread, or if the
    /// idle thread runs. If that one could wait, there might be no thread left to
    /// run.
    pub(super) fn block(&mut self, waiting: &mut Waiting) -> (T, T) {
        let (running, threads) = self.block_running();
        waiting.0.push(&mut self.slots, running);
        threads
    }

    /// Lets the running thread sleep until the tick `wake_at`, and starts the turn of
    /// the next one. Returns the two threads, in this order. A tick that is over
    /// already means the next call of [`wake_sleeping`](Self::wake_sleeping).
    ///
    /// This looks at all threads that sleep and are woken before this one.
    ///
    /// # Panics
    ///
    /// Panics in the same cases as [`block`](Self::block).
    pub(super) fn sleep(&mut self, wake_at: u64) -> (T, T) {
        let (running, threads) = self.block_running();
        self.slots[running].wake_at = wake_at;
        let (mut previous, mut next) = (None, self.sleeping.first);
        // Behind the threads with the same tick, because they came first.
        while let Some(number) = next
            && self.slots[number].wake_at <= wake_at
        {
            (previous, next) = (next, self.slots[number].next);
        }
        self.sleeping.insert(&mut self.slots, previous, running);
        threads
    }

    /// Puts every sleeping thread whose tick has come behind all threads that are
    /// ready. `now` is the number of ticks so far. This looks only at these threads
    /// and at the next one.
    pub(super) fn wake_sleeping(&mut self, now: u64) {
        while let Some(first) = self.sleeping.first
            && self.slots[first].wake_at <= now
        {
            self.sleeping.pop(&mut self.slots);
            self.change(first, State::Blocked, State::Ready);
        }
    }

    /// Lets the running thread wait for the end of the thread `id`, and starts the
    /// turn of the next one. Returns the two threads, in this order. If the thread
    /// `id` has ended already, nothing changes.
    ///
    /// # Panics
    ///
    /// Panics if the running thread is `id` itself, if another thread waits for its
    /// end already, or in the same cases as [`block`](Self::block).
    pub(super) fn block_until_end(&mut self, id: Id) -> Option<(T, T)> {
        let slot = &self.slots[id.slot];
        if slot.number != id.number || matches!(slot.state, State::Finished | State::Free) {
            return None;
        }
        assert!(
            self.running != Some(id.slot),
            "a thread must not wait for its own end"
        );
        assert!(slot.joining.is_none(), "two threads wait for the same end");
        let (running, threads) = self.block_running();
        self.slots[id.slot].joining = Some(running);
        Some(threads)
    }

    /// Blocks the running thread, and starts the turn of the next one. Returns the
    /// slot of the blocked thread, which the caller has to put in a list or to
    /// remember, and the two threads.
    fn block_running(&mut self) -> (usize, (T, T)) {
        assert!(!self.idle_runs(), "the idle thread must not wait");
        let running = self.running.expect("a thread is running");
        let next = self.ready_or_idle();
        (running, self.replace_running(State::Blocked, next))
    }

    /// Takes the thread that waits longest out of `waiting`, and puts it behind all
    /// threads that are ready. Returns whether there was one.
    pub(super) fn wake(&mut self, waiting: &mut Waiting) -> bool {
        self.wake_next(waiting).is_some()
    }

    /// Does the same as [`wake`](Self::wake), and returns the number of the thread, which
    /// is never used again.
    pub(super) fn wake_next(&mut self, waiting: &mut Waiting) -> Option<u64> {
        let slot = waiting.0.pop(&mut self.slots)?;
        self.change(slot, State::Blocked, State::Ready);
        Some(self.slots[slot].number)
    }

    /// Takes out the thread that ended first, and returns it. Nothing else in the
    /// table knows it any more, so its memory can be freed.
    pub(super) fn take_finished(&mut self) -> Option<T> {
        let number = self.finished.pop(&mut self.slots)?;
        let thread = self.slots[number].thread.take();
        self.change(number, State::Finished, State::Free);
        thread
    }

    /// Whether the memory of a thread that has ended can be freed.
    pub(super) fn has_finished(&self) -> bool {
        self.finished.first.is_some()
    }

    /// Whether a thread waits for its turn. The idle thread does not count.
    pub(super) fn has_ready(&self) -> bool {
        self.ready.first.is_some()
    }

    fn new_number(&mut self) -> u64 {
        let number = self.next_number;
        self.next_number += 1;
        number
    }

    /// Whether the idle thread is the running one.
    fn idle_runs(&self) -> bool {
        self.idle.is_some() && self.idle == self.running
    }

    /// Takes out the ready thread whose turn is next. If there is none, returns the
    /// idle thread, which must not be the running one.
    fn ready_or_idle(&mut self) -> usize {
        let next = self.ready.pop(&mut self.slots).or(self.idle);
        next.expect("there is no other thread to run")
    }

    /// Puts `thread`, which has the number `number`, in a free slot, with the state
    /// `state`. Returns the number of the slot.
    fn add(&mut self, number: u64, thread: T, state: State) -> usize {
        let slot = self.free.pop(&mut self.slots).unwrap_or_else(|| {
            self.slots.push(Slot {
                state: State::Free,
                number,
                joining: None,
                wake_at: 0,
                next: None,
                thread: None,
            });
            self.slots.len() - 1
        });
        self.slots[slot].number = number;
        self.slots[slot].thread = Some(thread);
        self.change(slot, State::Free, state);
        slot
    }

    /// Gives the running thread the state `state`, and lets the thread in slot
    /// `next` run in its place. That is the idle thread, or one that was taken out
    /// of the list `ready`. The idle thread always gets the state `Idle` instead.
    fn replace_running(&mut self, state: State, next: usize) -> (T, T) {
        let state = if self.idle_runs() { State::Idle } else { state };
        let next_state = if self.idle == Some(next) {
            State::Idle
        } else {
            State::Ready
        };
        let running = self.running.take().expect("a thread is running");
        self.change(running, State::Running, state);
        self.change(next, next_state, State::Running);
        (self.thread(running), self.thread(next))
    }

    fn thread(&self, number: usize) -> T {
        self.slots[number].thread.expect("the slot has a thread")
    }

    /// Changes the state of slot `number`, and puts the slot where that state
    /// belongs. The slot must be out of its old list already. All changes go
    /// through here, so the state and the list always match. Only a blocked thread is
    /// put in its list by [`block`](Self::block) or [`sleep`](Self::sleep). A thread
    /// that waits for the end of another one is in no list.
    fn change(&mut self, number: usize, from: State, to: State) {
        let slot = &mut self.slots[number];
        assert!(slot.state == from, "a thread has the wrong state");
        slot.state = to;
        let list = match to {
            State::Ready => &mut self.ready,
            State::Finished => &mut self.finished,
            State::Free => &mut self.free,
            State::Blocked | State::Idle => return,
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
        table.add_ready(number, number);
        number
    }

    /// A table with the main thread, which is number 0, and `others` more.
    fn table_with(others: u64) -> Table<u64> {
        let mut table = Table::new();
        let main = table.reserve().unwrap();
        assert_eq!(main, 0);
        table.add_running(main, main);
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
        /// The threads that wait, for each of two events.
        waiting: [VecDeque<u64>; 2],
        /// The threads that sleep, with the tick that wakes them.
        sleeping: Vec<(u64, u64)>,
        /// The idle thread, if there is one.
        idle: Option<u64>,
    }

    impl Model {
        /// Compares the table with the model. The lists and the running thread
        /// together must have every slot exactly once. An idle thread that does
        /// not run is in no list.
        fn check(&self, table: &Table<u64>, waiting: &[Waiting; 2]) {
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
            let sleeping = threads(table, &table.sleeping, State::Blocked);
            let expected = self.sleeping.iter().map(|&(_, thread)| Some(thread));
            assert!(sleeping.iter().copied().eq(expected));
            let mut others = ready.len() + sleeping.len() + finished.len() + free.len();
            for (list, expected) in waiting.iter().zip(&self.waiting) {
                let blocked = threads(table, &list.0, State::Blocked);
                assert!(blocked.iter().flatten().eq(expected));
                assert_eq!(blocked.len(), expected.len());
                others += blocked.len();
            }
            if let Some(idle) = self.idle
                && idle != self.running
            {
                let slot = &table.slots[table.idle.unwrap()];
                assert_eq!(slot.state, State::Idle);
                assert_eq!((slot.next, slot.thread), (None, Some(idle)));
                others += 1;
            }
            assert_eq!(others + 1, table.slots.len());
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
    #[should_panic(expected = "there is no other thread to run")]
    fn the_only_thread_cannot_end() {
        table_with(0).finish();
    }

    #[test]
    #[should_panic(expected = "two threads run at the same time")]
    fn a_second_running_thread_is_refused() {
        table_with(0).add_running(1, 1);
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

    /// A table with the main thread, which is number 0, the idle thread, which is
    /// number 1, and `others` more.
    fn table_with_idle(others: u64) -> Table<u64> {
        let mut table = Table::new();
        assert_eq!(table.reserve_first().unwrap(), [0, 1]);
        table.add_running(0, 0);
        table.add_idle(1, 1);
        for expected in 2..2 + others {
            assert_eq!(spawn(&mut table), expected);
        }
        table
    }

    #[test]
    fn a_blocked_thread_gets_no_turn_until_it_is_woken() {
        let mut table = table_with(2);
        let mut waiting = Waiting::new();
        assert_eq!(table.block(&mut waiting), (0, 1));
        assert_eq!(table.next_turn(), Some((1, 2)));
        assert_eq!(table.next_turn(), Some((2, 1)));
        assert!(table.wake(&mut waiting));
        // It is behind the thread that was ready before it.
        assert_eq!(table.next_turn(), Some((1, 2)));
        assert_eq!(table.next_turn(), Some((2, 0)));
        assert!(!table.wake(&mut waiting));
    }

    #[test]
    fn the_thread_that_waits_longest_is_woken_first() {
        let mut table = table_with(3);
        let mut waiting = Waiting::new();
        assert_eq!(table.block(&mut waiting), (0, 1));
        assert_eq!(table.block(&mut waiting), (1, 2));
        assert_eq!(table.block(&mut waiting), (2, 3));
        assert_eq!(table.next_turn(), None);
        while table.wake(&mut waiting) {}
        assert_eq!(table.next_turn(), Some((3, 0)));
        assert_eq!(table.next_turn(), Some((0, 1)));
        assert_eq!(table.next_turn(), Some((1, 2)));
    }

    /// The ready threads, the next one first.
    fn ready(table: &Table<u64>) -> Vec<u64> {
        let ready = threads(table, &table.ready, State::Ready);
        ready.into_iter().flatten().collect()
    }

    #[test]
    fn sleeping_threads_wake_in_the_order_of_their_times() {
        // The first thread to sleep is the last, the first or a middle one to wake.
        for times in [[30, 20, 10], [10, 20, 30], [20, 30, 10], [30, 10, 20]] {
            let mut table = table_with_idle(3);
            // The main thread is the last one that runs.
            assert_eq!(table.next_turn(), Some((0, 2)));
            for time in times {
                table.sleep(time);
            }
            for now in 0..40 {
                let before = ready(&table);
                table.wake_sleeping(now);
                let mut expected = before;
                let woken = times.iter().position(|&time| time == now);
                expected.extend(woken.map(|index| index as u64 + 2));
                assert_eq!(ready(&table), expected, "times {times:?}, tick {now}");
            }
        }
    }

    #[test]
    fn threads_with_the_same_time_wake_together_in_the_order_in_which_they_came() {
        let mut table = table_with_idle(5);
        assert_eq!(table.next_turn(), Some((0, 2)));
        for time in [7, 9, 7, 5, 7] {
            table.sleep(time);
        }
        table.wake_sleeping(6);
        assert_eq!(ready(&table), [5]);
        table.wake_sleeping(7);
        assert_eq!(ready(&table), [5, 2, 4, 6]);
        table.wake_sleeping(8);
        assert_eq!(ready(&table), [5, 2, 4, 6]);
        table.wake_sleeping(9);
        assert_eq!(ready(&table), [5, 2, 4, 6, 3]);
    }

    #[test]
    fn a_sleeping_thread_gets_no_turn_until_its_time() {
        let mut table = table_with_idle(0);
        assert_eq!(table.sleep(3), (0, 1));
        for now in 0..3 {
            table.wake_sleeping(now);
            table.tick();
            assert_eq!(table.preempt(), None);
        }
        table.wake_sleeping(3);
        // It replaces the idle thread at once.
        assert_eq!(table.preempt(), Some((1, 0)));
        // It can sleep again. This tick is over already, so the next look wakes it.
        assert_eq!(table.sleep(1), (0, 1));
        table.wake_sleeping(4);
        assert_eq!(table.preempt(), Some((1, 0)));
        // The largest number is never reached.
        assert_eq!(table.sleep(u64::MAX), (0, 1));
        table.wake_sleeping(u64::MAX - 1);
        assert_eq!(table.preempt(), None);
    }

    #[test]
    #[should_panic(expected = "the idle thread must not wait")]
    fn the_idle_thread_cannot_sleep() {
        let mut table = table_with_idle(0);
        table.sleep(1);
        table.sleep(1);
    }

    #[test]
    fn the_idle_thread_runs_only_if_no_other_thread_is_ready() {
        let mut table = table_with_idle(1);
        let mut waiting = Waiting::new();
        assert_eq!(table.next_turn(), Some((0, 2)));
        assert_eq!(table.next_turn(), Some((2, 0)));
        assert_eq!(table.next_turn(), Some((0, 2)));
        assert!(!table.has_finished());
        assert_eq!(table.finish(), (2, 0));
        assert!(table.has_finished());
        // The main thread is alone now.
        assert_eq!(table.next_turn(), None);
        assert_eq!(table.block(&mut waiting), (0, 1));
        assert_eq!(table.next_turn(), None);
    }

    #[test]
    fn a_woken_thread_replaces_the_idle_thread_at_once() {
        let mut table = table_with_idle(0);
        let mut waiting = Waiting::new();
        assert_eq!(table.block(&mut waiting), (0, 1));
        assert_eq!(table.preempt(), None);
        assert!(table.wake(&mut waiting));
        // No tick has passed since the turn of the idle thread began.
        assert_eq!(table.preempt(), Some((1, 0)));
        // The idle thread did not become ready.
        assert!(!table.has_ready());
        assert_eq!(table.next_turn(), None);
    }

    #[test]
    #[should_panic(expected = "the idle thread must not wait")]
    fn the_idle_thread_cannot_wait() {
        let mut table = table_with_idle(0);
        let mut waiting = Waiting::new();
        table.block(&mut waiting);
        table.block(&mut waiting);
    }

    #[test]
    #[should_panic(expected = "the idle thread must not end")]
    fn the_idle_thread_cannot_end() {
        let mut table = table_with_idle(0);
        table.block(&mut Waiting::new());
        table.finish();
    }

    #[test]
    #[should_panic(expected = "there is only one idle thread")]
    fn a_second_idle_thread_is_refused() {
        table_with_idle(0).add_idle(2, 2);
    }

    /// Adds a thread, and returns its id.
    fn spawn_id(table: &mut Table<u64>) -> Id {
        let number = table.reserve().unwrap();
        table.add_ready(number, number)
    }

    #[test]
    fn a_thread_can_wait_for_the_end_of_another_one() {
        let mut table = table_with_idle(0);
        let id = spawn_id(&mut table);
        assert_eq!(table.block_until_end(id), Some((0, 2)));
        // The main thread gets no turn before the other one has ended.
        assert_eq!(table.next_turn(), None);
        assert_eq!(table.finish(), (2, 0));
        assert_eq!(table.block_until_end(id), None);
        assert_eq!(table.next_turn(), None);
    }

    #[test]
    fn a_thread_that_has_ended_is_not_mixed_up_with_the_next_one_in_its_slot() {
        let mut table = table_with_idle(0);
        let old = spawn_id(&mut table);
        assert_eq!(table.next_turn(), Some((0, 2)));
        assert_eq!(table.finish(), (2, 0));
        // Its memory is not free yet.
        assert_eq!(table.block_until_end(old), None);
        assert_eq!(table.take_finished(), Some(2));
        assert_eq!(table.block_until_end(old), None);
        let new = spawn_id(&mut table);
        assert_eq!((new.slot, new.number), (old.slot, 3));
        assert_eq!(table.block_until_end(old), None);
        assert_eq!(table.block_until_end(new), Some((0, 3)));
    }

    #[test]
    #[should_panic(expected = "a thread must not wait for its own end")]
    fn a_thread_cannot_wait_for_its_own_end() {
        let mut table = table_with_idle(0);
        let id = spawn_id(&mut table);
        table.next_turn();
        table.block_until_end(id);
    }

    #[test]
    #[should_panic(expected = "two threads wait for the same end")]
    fn only_one_thread_can_wait_for_an_end() {
        let mut table = table_with_idle(0);
        let id = spawn_id(&mut table);
        spawn_id(&mut table);
        assert_eq!(table.block_until_end(id), Some((0, 2)));
        assert_eq!(table.next_turn(), Some((2, 3)));
        table.block_until_end(id);
    }

    /// Compares the table with plain lists, over many steps in an order that
    /// looks random but is the same in every run.
    #[test]
    fn many_steps_match_a_simple_model() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 20_000 };
        const MOST: usize = 24;
        const IDLE: u64 = 1;
        let mut table = table_with_idle(0);
        let mut waiting = [Waiting::new(), Waiting::new()];
        let mut model = Model {
            ticks_left: TURN_TICKS,
            idle: Some(IDLE),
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
        let mut started = IDLE;
        let mut idle_turns = 0;
        let mut now = 0;
        let mut most_sleeping = 0;
        for _ in 0..ROUNDS {
            let idle_runs = model.running == IDLE;
            match random(11) {
                0 if table.slots.len() < MOST || !model.finished.is_empty() => {
                    started += 1;
                    assert_eq!(spawn(&mut table), started);
                    model.ready.push_back(started);
                }
                1 if model.running != 0 && !idle_runs => {
                    let next = model.ready.pop_front().unwrap_or(IDLE);
                    assert_eq!(table.finish(), (model.running, next));
                    model.finished.push_back(model.running);
                    model.running = next;
                    model.ticks_left = TURN_TICKS;
                }
                2 => assert_eq!(table.take_finished(), model.finished.pop_front()),
                3 => {
                    now += 1;
                    table.wake_sleeping(now);
                    table.tick();
                    let due = model.sleeping.partition_point(|&(time, _)| time <= now);
                    let woken = model.sleeping.drain(..due).map(|(_, thread)| thread);
                    model.ready.extend(woken);
                    model.ticks_left = model.ticks_left.saturating_sub(1);
                }
                4 if model.ticks_left > 0 && !idle_runs => assert_eq!(table.preempt(), None),
                5 | 6 if !idle_runs => {
                    let event = random(2);
                    let next = model.ready.pop_front().unwrap_or(IDLE);
                    let threads = table.block(&mut waiting[event]);
                    assert_eq!(threads, (model.running, next));
                    model.waiting[event].push_back(model.running);
                    model.running = next;
                    model.ticks_left = TURN_TICKS;
                }
                7 | 9 => {
                    let event = random(2);
                    let woken = model.waiting[event].pop_front();
                    assert_eq!(table.wake(&mut waiting[event]), woken.is_some());
                    model.ready.extend(woken);
                }
                8 if !idle_runs => {
                    // Often the same tick for several threads, and sometimes one that
                    // is over.
                    let time = (now + random(8) as u64).saturating_sub(1);
                    let next = model.ready.pop_front().unwrap_or(IDLE);
                    assert_eq!(table.sleep(time), (model.running, next));
                    model.sleeping.push((time, model.running));
                    // This keeps the order of equal ones.
                    model.sleeping.sort_by_key(|&(time, _)| time);
                    model.running = next;
                    model.ticks_left = TURN_TICKS;
                }
                choice => {
                    let expected = model.ready.pop_front().map(|next| {
                        if !idle_runs {
                            model.ready.push_back(model.running);
                        }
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
            idle_turns += usize::from(!idle_runs && model.running == IDLE);
            most_sleeping = most_sleeping.max(model.sleeping.len());
            model.check(&table, &waiting);
        }
        assert!(most_sleeping >= 5, "too few sleep: {most_sleeping}");
        assert!(started > ROUNDS as u64 / 20, "too few threads: {started}");
        assert!(
            idle_turns > ROUNDS / 100,
            "too few idle turns: {idle_turns}"
        );
    }
}
