//! The scheduler: it starts threads, gives each one its turn, and frees the memory
//! of those that have ended.
//!
//! The order of the threads is decided in `table`, without `unsafe` code. This
//! file connects that table with the memory of the threads and with the context
//! switch.
//!
//! A turn ends in four ways: the thread yields, it waits for an event
//! ([`wait_until`]), for some time ([`sleep`]) or for the end of another thread, it
//! ends, or the timer says that the turn is over ([`preempt`]).
//!
//! The *idle thread* runs when no other thread is ready. It frees the memory of
//! threads that have ended, and lets the CPU core sleep.
//!
//! These rules make it sound:
//!
//! - **The table owns each [`Record`]**, through a raw pointer. The assembly of the
//!   switch writes to a record while other code also has its address. A `Box` must
//!   not be used like that, because it promises to be the only pointer.
//! - **The table is not locked during a switch**, and no reference to it exists
//!   then. Interrupts stay off from the choice of the next thread to the end of the
//!   switch, so nothing can happen in between. This is enough for one CPU core. With
//!   several, another core could continue a thread before this one has left its
//!   stack. Then the lock has to be held until after the switch.
//! - **A record is freed only after its thread has left its stack.** A thread cannot
//!   free the stack that it stands on. So it only goes to the list of finished
//!   threads and switches away for good. Interrupts are off between the two, so
//!   other code, which frees the memory, runs only after the switch.
//! - **No reference to a record is in use at a switch.** The code of a thread that
//!   ends never returns, so a reference in one of its functions would count as used
//!   for good, also after the record is freed. A paused thread has the address of
//!   the thread that it switched to, which may end before it continues. Only raw
//!   pointers are left there, and nothing uses them again.
//! - **The timer can pause a thread between any two instructions** while interrupts
//!   are on, also in this file. So values that several threads change are used only
//!   behind the lock of the table, or with interrupts off. [`CURRENT`] changes at
//!   every switch, but when a thread continues, it points to that thread again.
//! - **No event is missed between the check and the wait.** Interrupts stay off from
//!   the check in [`wait_until`] until another thread runs. On one CPU core, only an
//!   interrupt or another thread can cause the event. With several cores, another
//!   core could cause it in between.

use alloc::boxed::Box;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};
use core::time::Duration;

use super::closure::{Main, try_box};
use super::context::{self, Context};
use super::name::Name;
use super::stack::Stack;
#[cfg(feature = "measurements")]
use super::stack_use;
use super::table::{Id, Table, Waiting};
use super::{InitError, SpawnError, Thread};
use crate::cpu::{self, InterruptsOff};
use crate::sync::SpinLock;
use crate::{paging, stack, timer};

/// The memory of a thread. Once the table has it, only `context` and `main` change.
struct Record {
    number: u64,
    name: Name,
    /// `None` for the main thread, which keeps the kernel stack.
    stack: Option<Stack>,
    /// Where the thread is paused.
    context: Context,
    /// What the thread runs, until its first turn.
    main: SpinLock<Option<Box<dyn Main + Send>>>,
}

// Does not compile if several threads could not use a record.
const _: () = {
    const fn check<T: Send + Sync>() {}
    check::<Record>();
};

/// The address of a record, for the table.
#[derive(Clone, Copy)]
struct RecordPointer(NonNull<Record>);

// SAFETY: Threads may share a `Record` and send it to each other, as checked above.
// The address alone gives no access: only the `unsafe` blocks in this file use it.
unsafe impl Send for RecordPointer {}

/// All threads and their order.
///
/// Locks are taken in this order: the owner of a mutex, a wait queue, the table,
/// the heap, then the locks behind the heap. The memory of a thread is freed only
/// while the table is not locked. Only the table itself can grow, and free its old
/// memory, while it is locked.
///
/// The handlers of device interrupts take the lock too, in [`tick`], [`preempt`]
/// and [`wake`]. They never wait for it, because interrupts are off while it is
/// held.
static TABLE: SpinLock<Table<RecordPointer>> = SpinLock::new(Table::new());

/// The record of the thread that runs. Null until [`init`] has started threads.
///
/// It is not behind the lock of the table, because a panic report needs it, and a
/// report cannot take a lock. It changes right before the switch. A stack overflow
/// between the two would be reported with the name of the next thread.
static CURRENT: AtomicPtr<Record> = AtomicPtr::new(ptr::null_mut());

fn is_started() -> bool {
    !CURRENT.load(Ordering::Relaxed).is_null()
}

/// Starts threads. See [`init`](super::init).
pub(super) fn init() -> Result<(), InitError> {
    if is_started() {
        return Err(InitError::AlreadyInitialized);
    }
    if !paging::own_tables_active() {
        return Err(InitError::PageTablesNotSwitched);
    }
    if !stack::kernel_stack().contains(&cpu::stack_pointer()) {
        return Err(InitError::NotOnKernelStack);
    }
    start().ok_or(InitError::OutOfMemory)
}

/// Makes the running code the main thread, and adds the idle thread. Without memory
/// for both, gives back what it took and returns `None`.
fn start() -> Option<()> {
    let mut main = try_box(Record {
        number: 0,
        name: Name::new("main"),
        stack: None,
        context: Context::new(),
        main: SpinLock::new(None),
    })?;
    let mut idle = new_record("idle", try_box(idle)?)?;
    // Declared after the records, so it is unlocked first if there is no memory.
    let mut table = TABLE.lock();
    [main[0].number, idle[0].number] = table.reserve_first().ok()?;
    let main = into_pointer(main);
    // The table does not need the numbers of these two: they have no handle.
    table.add_running(0, main);
    table.add_idle(1, into_pointer(idle));
    CURRENT.store(main.0.as_ptr(), Ordering::Release);
    Some(())
}

/// Starts a thread. See [`spawn`](super::spawn).
pub(super) fn spawn<F>(name: &str, main: F) -> Result<Id, SpawnError>
where
    F: FnOnce() + Send + 'static,
{
    if !is_started() {
        return Err(SpawnError::NotStarted);
    }
    // First, so that the new thread can use this memory.
    free_finished();
    let main = try_box(main).ok_or(SpawnError::OutOfMemory)?;
    add_thread(name, main).ok_or(SpawnError::OutOfMemory)
}

/// Makes a thread that runs `main`, and puts it behind all threads that are ready.
/// Returns its id.
///
/// If there is no memory at any step, gives back what the earlier steps took,
/// drops the closure, and returns `None`.
fn add_thread(name: &str, main: Box<dyn Main + Send>) -> Option<Id> {
    let mut record = new_record(name, main)?;
    // Declared after `record`, so it is unlocked first if there is no memory. The
    // record owns the closure of a caller, which can do anything when it is
    // dropped.
    let mut table = TABLE.lock();
    let number = table.reserve().ok()?;
    record[0].number = number;
    Some(table.add_ready(number, into_pointer(record)))
}

/// Makes the record of a thread that will run `main`, with a stack of its own. It
/// has no number yet, and the table does not know it. Returns `None` if there is no
/// memory.
fn new_record(name: &str, main: Box<dyn Main + Send>) -> Option<Box<[Record; 1]>> {
    let mut stack = Stack::new().ok()?;
    let context = Context::new();
    context.prepare(stack.memory(), thread_main);
    try_box(Record {
        number: 0,
        name: Name::new(name),
        stack: Some(stack),
        context,
        main: SpinLock::new(Some(main)),
    })
}

/// Turns a record into its address, for the table, which owns it from then on.
fn into_pointer(record: Box<[Record; 1]>) -> RecordPointer {
    RecordPointer(NonNull::from(Box::leak(record)).cast::<Record>())
}

/// Frees the memory of all threads that have ended.
///
/// It takes them out of the table one at a time. The timer can pause this code, and
/// then another thread can free the rest.
fn free_finished() {
    loop {
        // A statement of its own, so the table is not locked below.
        let finished = TABLE.lock().take_finished();
        let Some(RecordPointer(record)) = finished else {
            return;
        };
        // SAFETY: `into_pointer` got the pointer from a box of this type, and the table
        // returns each record only once, so this is its only owner. The thread has
        // ended. This code runs, so the CPU core has left the stack of that thread:
        // interrupts were off from the moment when it was in the list of finished
        // threads until the switch away from it. `CURRENT` has pointed to another
        // record since then. Nothing continues the thread again, because it is not
        // ready, and the raw pointers that paused threads still have to it are not
        // used any more.
        let record = unsafe { Box::from_raw(record.cast::<[Record; 1]>().as_ptr()) };
        #[cfg(feature = "measurements")]
        let (number, name, bytes) = {
            let Record {
                number,
                name,
                stack,
                ..
            } = &record[0];
            let contents = stack.as_ref().map_or(&[][..], Stack::contents);
            (*number, *name, stack_use::used(contents))
        };
        drop(record);
        // After the memory is free, so whoever sees the entry can rely on that.
        #[cfg(feature = "measurements")]
        stack_use::record(Thread { number, name }, bytes);
    }
}

/// Lets the next thread run. See [`yield_now`](super::yield_now).
#[track_caller]
pub(super) fn yield_now() {
    assert!(
        cpu::may_wait(),
        "a thread must not yield with a spin lock held, with interrupts off, or in a handler"
    );
    // The log calls this after each line, also in kernels that never start threads.
    if !is_started() {
        return;
    }
    let off = InterruptsOff::new();
    // A statement of its own, so the table is not locked during the switch.
    let threads = TABLE.lock().next_turn();
    if let Some((from, to)) = threads {
        // SAFETY: The table returned the two threads just now, and `off` has kept
        // interrupts off since then.
        unsafe { switch(&off, from, to) };
    }
}

/// Lets other threads run until `check` returns a value, and returns it. See
/// [`WaitQueue::wait_until`](super::WaitQueue::wait_until).
#[track_caller]
pub(super) fn wait_until<R>(
    waiting: &SpinLock<Waiting>,
    mut check: impl FnMut() -> Option<R>,
) -> R {
    assert!(
        is_started(),
        "a thread must not wait before threads are started"
    );
    assert!(
        cpu::may_wait(),
        "a thread must not wait with a spin lock held, with interrupts off, or in a handler"
    );
    let off = InterruptsOff::new();
    loop {
        if let Some(value) = check() {
            return value;
        }
        // As in `end_thread`: if `check` has left a lock held, the report must have
        // the name of this thread.
        off.before_switch();
        // Interrupts have been off since the check, so the event cannot have
        // happened yet. A statement of its own, so neither the queue nor the table
        // is locked during the switch.
        let (from, to) = {
            let mut waiting = waiting.lock();
            TABLE.lock().block(&mut waiting)
        };
        // SAFETY: As in `yield_now`.
        unsafe { switch(&off, from, to) };
    }
}

/// Lets other threads run for at least `duration`. See [`sleep`](super::sleep).
#[track_caller]
pub(super) fn sleep(duration: Duration) {
    // Also for no time at all, so a mistake shows up early.
    assert!(
        is_started(),
        "a thread must not sleep before threads are started"
    );
    if duration.is_zero() {
        yield_now();
    } else {
        sleep_ticks(timer::ticks_to_wait(duration));
    }
}

/// Lets other threads run until the timer has sent `ticks` more ticks.
#[track_caller]
pub(super) fn sleep_ticks(ticks: u64) {
    assert!(
        cpu::may_wait(),
        "a thread must not wait with a spin lock held, with interrupts off, or in a handler"
    );
    let off = InterruptsOff::new();
    // No tick can come between this and the switch, because interrupts are off. So
    // the thread cannot miss the tick that wakes it.
    let wake_at = timer::ticks().saturating_add(ticks);
    // A statement of its own, as in `yield_now`.
    let (from, to) = TABLE.lock().sleep(wake_at);
    // SAFETY: As in `yield_now`.
    unsafe { switch(&off, from, to) };
}

/// Lets other threads run until the thread `id` has ended.
#[track_caller]
pub(super) fn wait_for_end(id: Id) {
    assert!(
        cpu::may_wait(),
        "a thread must not wait with a spin lock held, with interrupts off, or in a handler"
    );
    let off = InterruptsOff::new();
    // A statement of its own, as in `yield_now`.
    let threads = TABLE.lock().block_until_end(id);
    if let Some((from, to)) = threads {
        // SAFETY: As in `yield_now`.
        unsafe { switch(&off, from, to) };
    }
}

/// Wakes the thread that waits longest, or all of them. Returns whether there was
/// one.
pub(super) fn wake(waiting: &SpinLock<Waiting>, all: bool) -> bool {
    let mut waiting = waiting.lock();
    let mut table = TABLE.lock();
    let woken = table.wake(&mut waiting);
    // No thread can start to wait meanwhile, because the queue is locked.
    while woken && all && table.wake(&mut waiting) {}
    woken
}

/// Wakes the thread that waits longest, and returns its number.
pub(super) fn wake_next(waiting: &SpinLock<Waiting>) -> Option<u64> {
    let mut waiting = waiting.lock();
    TABLE.lock().wake_next(&mut waiting)
}

/// What the idle thread does, for good. It must not wait, and it runs no code of a
/// caller, because that code could wait: a thread that has ended has no closure and
/// no values left.
fn idle() {
    loop {
        free_finished();
        let off = InterruptsOff::new();
        let (finished, ready) = {
            let table = TABLE.lock();
            (table.has_finished(), table.has_ready())
        };
        // Only a handler can wake a thread while this one runs, and at the end of the
        // handler, that thread replaces this one.
        assert!(!ready, "the idle thread runs although another one is ready");
        if !finished {
            // An interrupt that arrives from here on ends the sleep.
            off.sleep();
        }
    }
}

/// Counts a tick of the timer. See [`tick`](super::tick).
pub(super) fn tick(now: u64) {
    if is_started() {
        let mut table = TABLE.lock();
        table.wake_sleeping(now);
        table.tick();
    }
}

/// Pauses the running thread if its turn is over. See [`preempt`](super::preempt).
pub(super) fn preempt() {
    if !is_started() {
        return;
    }
    // Interrupts are off already, because the interrupt has not returned yet. The
    // guard remembers that, so they are off again when this thread continues. They
    // come back on when the interrupt returns.
    let off = InterruptsOff::new();
    // A statement of its own, as in `yield_now`.
    let threads = TABLE.lock().preempt();
    if let Some((from, to)) = threads {
        // SAFETY: As in `yield_now`.
        unsafe { switch(&off, from, to) };
    }
}

/// Ends the running thread, whose closure has returned and has dropped its values.
fn end_thread() -> ! {
    let off = InterruptsOff::new();
    // The switch checks this too, but the report must have the name of this thread
    // and not of the next one.
    off.before_switch();
    let (from, to) = TABLE.lock().finish();
    // SAFETY: As in `yield_now`. This code never continues, because the table does
    // not return a finished thread as the next one. It has only raw pointers.
    unsafe { switch(&off, from, to) };
    unreachable!("a thread continued after its end");
}

/// Pauses the running thread `from` and continues `to`. Returns when `from`
/// continues. Then `to` may have been freed.
///
/// # Safety
///
/// `from` and `to` must be the old and the new running thread, as the table
/// returned them, and interrupts must have been off since then.
unsafe fn switch(off: &InterruptsOff, from: RecordPointer, to: RecordPointer) {
    let (from, to) = (from.0.as_ptr(), to.0.as_ptr());
    CURRENT.store(to, Ordering::Release);
    // SAFETY: Both threads were in the table a moment ago, and only `free_finished`
    // frees records, in code that cannot have run since then. So both are valid.
    // This only computes two addresses and makes no reference.
    let (from, to) = unsafe { (&raw const (*from).context, &raw const (*to).context) };
    // SAFETY:
    // - `from` is the context of the running code: `init` made that code the
    //   running thread of the table, and since then the table changes its running
    //   thread only right before this function, with interrupts off. `from` is freed
    //   only if the thread has ended, and then after the switch.
    // - The stack of a thread is private to it: nothing else uses its memory after
    //   `add_thread` has prepared it. It is freed together with the record. The main
    //   thread has the kernel stack, which is never freed.
    // - Every stack has an unmapped guard page below it. `Stack::new` makes sure of
    //   that. For the kernel stack, `paging::init` leaves it out of the page tables,
    //   and `init` refuses to run before that.
    // - Threads share only what `Send` and `Sync` allow, because `spawn` asks for a
    //   closure that is `Send` and `'static`. So whatever another thread can change
    //   is atomic or behind a lock. This is enough also if the timer pauses the
    //   thread at any instruction. A paused thread holds no lock: the switch panics
    //   otherwise. No reference to the table exists here.
    // - `paging::init` also refuses to run before the IDT is loaded.
    unsafe { context::switch(off, from, to) };
}

/// The first Rust code of the scheduler on the stack of a new thread.
extern "sysv64" fn thread_main() -> ! {
    run_closure();
    end_thread()
}

/// Takes the closure of the running thread out of its record and runs it. It is a
/// function of its own, so nothing of the closure is left when it returns.
fn run_closure() {
    let record = CURRENT.load(Ordering::Acquire);
    // SAFETY: `switch` has set `CURRENT` to the record of this thread, and does so
    // again each time that the thread continues. The record is freed only after the
    // thread has ended. The reference is used only in this statement, and only for a
    // field that no other code uses.
    let main = unsafe { &(*record).main }.lock().take();
    main.expect("a new thread has a closure").run();
}

/// Returns the running thread, or `None` before [`init`]. It takes no lock, so a
/// panic report can call it.
pub(super) fn current() -> Option<Thread> {
    let record = NonNull::new(CURRENT.load(Ordering::Acquire))?.as_ptr();
    // SAFETY: `CURRENT` points to the thread that runs now, or to the next one if
    // an exception stopped a switch. Neither is freed before it has ended and other
    // code runs. If the timer pauses this code after the load, the pointer is still
    // that of this thread, which has not ended. The two fields do not change once
    // the table has the record.
    let (number, name) = unsafe { ((*record).number, (*record).name) };
    Some(Thread { number, name })
}

/// Returns the address of the guard page below the stack of the running thread.
/// `None` before [`init`], and for the main thread, which has the kernel stack. It
/// takes no lock either.
pub(super) fn guard_page() -> Option<u64> {
    let record = NonNull::new(CURRENT.load(Ordering::Acquire))?.as_ptr();
    // SAFETY: As in `current`. The field does not change once the table has the
    // record, and the reference is used only in this function.
    let stack = unsafe { &(*record).stack };
    stack.as_ref().map(Stack::guard_page)
}
