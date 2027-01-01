//! Turning interrupts on and off on this CPU core.
//!
//! The interrupt flag (IF) in RFLAGS decides whether the CPU core takes
//! hardware interrupts. `cli` clears it and `sti` sets it. Exceptions, such as
//! a page fault, and non-maskable interrupts happen whatever the flag is.
//!
//! The CPU clears the flag when it starts a handler, and it gets its old value
//! back when the handler returns. Until then it must stay clear, so
//! `enable_interrupts` looks at the count of running handlers.
//!
//! Code that must not be interrupted holds an [`InterruptsOff`] guard. Every
//! [`SpinLock`](crate::sync::SpinLock) guard has one, and so do
//! [`without_interrupts`] and `wait_for`. The guards are counted:
//!
//! - The first guard saves whether interrupts were on, then turns them off.
//! - Further guards only add to the count.
//! - When the last guard is dropped, interrupts come back on if they were on
//!   before the first guard.
//!
//! So the guards can be dropped in any order, and interrupts stay off until
//! all of them are gone.
//!
//! While a program runs in user mode, interrupts are on and no guard counts, see
//! [`InterruptsOff::while_in_user_mode`]. So a thread that is paused there looks like
//! any other thread that the timer has paused.
//!
//! All counts are in one place, [`CoreState`]. Ferux runs on one CPU core for
//! now. Once it starts other cores, each core needs its own state.
//!
//! A device interrupt can let another thread run only at its end, in
//! `switch_point`. So while interrupts are off, the running thread is not paused.
//!
//! `may_wait` says whether the running code may wait for something that other
//! code or an interrupt has to do.

use core::arch::asm;
use core::marker::PhantomData;
#[cfg(target_os = "none")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(all(feature = "measurements", target_os = "none"))]
use crate::measure;
use crate::thread;

/// The RFLAGS bit of the interrupt flag.
#[cfg(any(target_os = "none", test))]
pub(super) const INTERRUPT_FLAG: u64 = 1 << 9;

/// Disables interrupts on this CPU core.
///
/// Prefer [`without_interrupts`], which turns them back on afterwards if
/// they were on.
pub fn disable_interrupts() {
    #[cfg(all(feature = "measurements", target_os = "none"))]
    let enabled = interrupts_enabled();
    // SAFETY: `cli` only clears the interrupt flag. It does not read or write
    // memory or the stack, and the kernel runs in ring 0, where it is
    // allowed. The block has no `nomem` option, so the compiler does not move
    // memory accesses from after it to before it.
    unsafe { asm!("cli", options(nostack)) };
    #[cfg(all(feature = "measurements", target_os = "none"))]
    if enabled {
        measure::interrupts_off();
    }
}

/// Whether interrupts are enabled on this CPU core.
#[cfg(target_os = "none")]
pub fn interrupts_enabled() -> bool {
    let rflags: u64;
    // SAFETY: `pushfq` pushes RFLAGS on the stack and `pop` takes it off
    // again into a register. The stack ends as it started, and no flag
    // changes.
    unsafe { asm!("pushfq", "pop {}", out(reg) rflags, options(nomem, preserves_flags)) };
    rflags & INTERRUPT_FLAG != 0
}

/// Why [`enable_interrupts`] left interrupts off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableError {
    /// The IDT is not loaded yet. The CPU core would reset at the first
    /// interrupt.
    IdtNotLoaded,
    /// A lock is held, or [`without_interrupts`] is running. An interrupt
    /// handler that takes the same lock would wait forever.
    HeldOff,
    /// An interrupt or exception handler is running. More interrupts could
    /// start handlers on top of it until the stack overflows. They come back
    /// on when the handler returns, if they were on before.
    InHandler,
}

/// Enables interrupts on this CPU core.
///
/// Refused, with interrupts left as they are, if the IDT is not loaded, if an
/// interrupt or exception handler is running, or if a lock is held or
/// [`without_interrupts`] is running.
#[cfg(target_os = "none")]
pub fn enable_interrupts() -> Result<(), EnableError> {
    if !super::idt::is_loaded() {
        return Err(EnableError::IdtNotLoaded);
    }
    if CORE.handlers.load(Ordering::Relaxed) != 0 {
        return Err(EnableError::InHandler);
    }
    if held() != 0 {
        return Err(EnableError::HeldOff);
    }
    set_interrupt_flag();
    Ok(())
}

/// Runs `f` with interrupts disabled on this CPU core. Afterwards,
/// interrupts are on again if they were on before.
///
/// No other thread runs in that time.
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let _off = InterruptsOff::new();
    f()
}

/// Whether the running code may wait for something that other code or an
/// interrupt has to do.
///
/// It is false in these cases:
///
/// - A [`SpinLock`](crate::sync::SpinLock) is held. Code that waits could keep
///   others from the lock for a long time, or for good. A
///   [`Mutex`](crate::sync::Mutex) does not count, because others can wait for it.
/// - [`without_interrupts`] is running. Its caller expects that nothing else
///   runs meanwhile.
/// - An interrupt or exception handler is running. The code that it stopped
///   cannot continue before the handler returns.
/// - Interrupts are off for another reason. Then nothing could end the wait.
#[cfg(target_os = "none")]
pub fn may_wait() -> bool {
    load().may_wait(interrupts_enabled())
}

/// Lets the CPU core sleep until `ready` returns a value, and returns it.
///
/// `ready` runs once at the start and again each time that this code continues
/// after an interrupt, with interrupts off. No interrupt can arrive between the
/// check and the sleep, so the core never sleeps through the one that it waits
/// for.
///
/// The whole core sleeps, so this uses up the turn of the thread. Other threads
/// run only when that turn is over. Once threads are started, use a
/// [`WaitQueue`](crate::thread::WaitQueue) instead.
///
/// Interrupts are on again when this function returns, unless `ready` left a
/// lock held, for example in the value. Then they come back on when that lock
/// is released.
///
/// # Panics
///
/// Panics if the code may not wait (see [`may_wait`]), or if `ready` returns
/// `None` and leaves a lock held.
#[cfg(target_os = "none")]
pub fn wait_for<R>(mut ready: impl FnMut() -> Option<R>) -> R {
    assert!(may_wait(), "waiting with interrupts off");
    loop {
        let off = InterruptsOff::new();
        if let Some(value) = ready() {
            return value;
        }
        off.sleep();
    }
}

/// Executes `sti`. Callers check that it is allowed.
#[cfg(target_os = "none")]
fn set_interrupt_flag() {
    #[cfg(feature = "measurements")]
    measure::interrupts_on();
    // SAFETY: `sti` only sets the interrupt flag, and the kernel runs in ring
    // 0, where it is allowed. An interrupt can run a handler right after it,
    // and then other threads, so the block has no `nomem` option, and the
    // compiler does not move memory accesses across it. The callers make sure
    // that the IDT is loaded, so every interrupt reaches a handler.
    unsafe { asm!("sti", options(nostack)) };
}

/// The interrupt state of a CPU core.
///
/// It describes the code that runs on the core now. There is one exception: right
/// after a context switch, `were_enabled` is still the value of the code that was
/// paused, until `InterruptsOff::after_switch`. Only that core changes the state.
///
/// Every change is made with interrupts off, so no thread is ever paused in the
/// middle of one. Only an exception can interrupt a change. It never lets another
/// thread run, and its handler puts the counts back before it returns. So `Relaxed`
/// is enough for all of them.
struct CoreState {
    /// The number of [`InterruptsOff`] guards of the running code.
    #[cfg(target_os = "none")]
    held: AtomicUsize,
    /// Whether interrupts were on before the first of these guards. Unlike the
    /// counts, this belongs to the code that created the guard. Code that is
    /// paused with a guard needs its own value back when it continues.
    #[cfg(target_os = "none")]
    were_enabled: AtomicBool,
    /// The number of handlers that are running, for interrupts and exceptions.
    /// It is more than 1 when an exception happens inside a handler.
    handlers: AtomicUsize,
    /// The number of device interrupt handlers that are running. Exceptions do
    /// not count.
    device_handlers: AtomicUsize,
}

/// The state of the only CPU core that Ferux uses.
static CORE: CoreState = CoreState {
    #[cfg(target_os = "none")]
    held: AtomicUsize::new(0),
    #[cfg(target_os = "none")]
    were_enabled: AtomicBool::new(false),
    handlers: AtomicUsize::new(0),
    device_handlers: AtomicUsize::new(0),
};

/// Returns the number of [`InterruptsOff`] guards that exist.
#[cfg(target_os = "none")]
fn held() -> usize {
    CORE.held.load(Ordering::Relaxed)
}

/// Host builds do not count the guards.
#[cfg(not(target_os = "none"))]
fn held() -> usize {
    0
}

/// Whether the handler of a device interrupt is running.
#[cfg(target_os = "none")]
pub(crate) fn in_interrupt() -> bool {
    CORE.device_handlers.load(Ordering::Relaxed) != 0
}

/// Runs `handler`, the handler of a device interrupt, and counts it as such
/// while it runs.
pub(super) fn run_device_handler(handler: fn()) {
    CORE.device_handlers.fetch_add(1, Ordering::Relaxed);
    handler();
    CORE.device_handlers.fetch_sub(1, Ordering::Relaxed);
}

/// Counts a handler for as long as it exists. At the end, it checks that the
/// handler released every lock that it took. Otherwise the next code that needs
/// such a lock would wait forever.
pub(super) struct HandlerGuard {
    /// How many locks were held when the handler started. This is not 0 if an
    /// exception stopped code that holds a lock.
    held: usize,
}

impl HandlerGuard {
    pub(super) fn new() -> Self {
        CORE.handlers.fetch_add(1, Ordering::Relaxed);
        Self { held: held() }
    }
}

impl Drop for HandlerGuard {
    fn drop(&mut self) {
        assert!(
            held() == self.held,
            "a handler returned without releasing a lock"
        );
        CORE.handlers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The one place where an interrupt can pause the running thread and continue
/// another one, see [`thread::preempt`]. Returns when it is the turn of this thread
/// again.
///
/// `dispatch` calls it at the end of a device interrupt, with interrupts off.
/// They were on before the interrupt, so the code that it stopped holds no lock. It can
/// be a program in user mode.
/// An exception can stop code that holds one, so it must never get here. Its
/// handler can also be on an IST stack, which the next exception would overwrite.
///
/// # Panics
///
/// Panics if a lock is held or a handler still counts as running.
pub(super) fn switch_point() {
    assert!(held() == 0, "an interrupt ended with a lock held");
    assert!(
        CORE.handlers.load(Ordering::Relaxed) == 0,
        "an interrupt ended inside a handler"
    );
    thread::preempt();
}

/// The count of guards and the saved interrupt state, without the effect on
/// the CPU, so that unit tests can check it on the host.
#[cfg(any(target_os = "none", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Nesting {
    held: usize,
    were_enabled: bool,
}

#[cfg(any(target_os = "none", test))]
impl Nesting {
    /// The state after one more guard, created when interrupts were
    /// `enabled`.
    fn push(self, enabled: bool) -> Self {
        Self {
            held: self.held.checked_add(1).expect("too many guards"),
            were_enabled: if self.held == 0 {
                enabled
            } else {
                self.were_enabled
            },
        }
    }

    /// The state after one guard less, and whether to enable interrupts.
    fn pop(self) -> (Self, bool) {
        let held = self
            .held
            .checked_sub(1)
            .expect("more guards dropped than created");
        (Self { held, ..self }, held == 0 && self.were_enabled)
    }

    /// Whether code in this state may wait, if interrupts are `enabled` now.
    fn may_wait(self, enabled: bool) -> bool {
        enabled && self.held == 0
    }
}

/// What a context switch does with the count and the saved state.
#[cfg(any(target_os = "none", test))]
impl Nesting {
    /// Checks that the guard of the switch is the only one, and returns the
    /// value that belongs to the code that is paused.
    fn before_switch(self) -> bool {
        assert!(self.held == 1, "a thread switch while a lock is held");
        self.were_enabled
    }

    /// The state when code continues whose own value is `were_enabled`. The
    /// count stays, because this code has one guard too.
    fn after_switch(self, were_enabled: bool) -> Self {
        Self {
            were_enabled,
            ..self
        }
    }
}

/// While this guard exists, interrupts are off on this CPU core.
///
/// It must be dropped by the thread that created it, so it is neither `Send`
/// nor `Sync`.
pub(crate) struct InterruptsOff {
    _not_send: PhantomData<*const ()>,
}

impl InterruptsOff {
    /// Turns interrupts off, and counts the guard.
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "none")]
        {
            let enabled = interrupts_enabled();
            // Interrupts go off before the count changes, so no handler sees
            // a count that does not match the flag.
            disable_interrupts();
            let nesting = load().push(enabled);
            store(nesting);
        }
        Self {
            _not_send: PhantomData,
        }
    }

    /// Gives up the guard, turns interrupts on, and lets the CPU core sleep
    /// until the next interrupt has been handled. No interrupt can arrive
    /// between the last two steps.
    ///
    /// # Panics
    ///
    /// Panics if this is not the last guard, or if interrupts were off before
    /// it.
    #[cfg(target_os = "none")]
    pub(crate) fn sleep(self) {
        let (nesting, enable) = load().pop();
        assert!(enable, "waiting while a lock is held");
        store(nesting);
        // The guard is off the count now, so `drop` must not run.
        core::mem::forget(self);
        #[cfg(feature = "measurements")]
        measure::interrupts_on();
        // SAFETY: As in `set_interrupt_flag`. Interrupts were on before the
        // first guard, so the IDT is loaded. The CPU takes no interrupt
        // between `sti` and the next instruction, so one that is already
        // pending ends the `hlt`.
        unsafe { asm!("sti", "hlt", options(nostack)) };
    }
}

#[cfg(target_os = "none")]
impl InterruptsOff {
    /// Gives up the guard while `run` runs a program in user mode, and takes it back
    /// afterwards. Interrupts are off in the code of `run` itself, but they are on in the
    /// program.
    ///
    /// The guard must not count meanwhile. An interrupt of the program can let other
    /// threads run, and these would inherit the count.
    ///
    /// # Panics
    ///
    /// Panics if this is not the last guard, if interrupts were off before it, or if
    /// `run` comes back with interrupts on.
    pub(crate) fn while_in_user_mode<R>(self, run: impl FnOnce() -> R) -> (Self, R) {
        let (nesting, enable) = load().pop();
        assert!(enable, "a program must not run while a lock is held");
        store(nesting);
        // The guard is off the count now, so `drop` must not run.
        core::mem::forget(self);
        #[cfg(feature = "measurements")]
        measure::interrupts_on();
        let result = run();
        assert!(!interrupts_enabled(), "a program ended with interrupts on");
        // The saved state can be from another thread by now, but the first guard replaces
        // it. Interrupts were on before `self`, so they come back on after the new one.
        store(load().push(true));
        let off = Self {
            _not_send: PhantomData,
        };
        (off, result)
    }
}

/// What a context switch does with the interrupt state. The switch itself is in
/// `thread::context`. Host builds have no guards to count, so there these
/// functions do nothing.
#[cfg(any(target_os = "none", test))]
impl InterruptsOff {
    /// Call this before a switch. Returns whether interrupts were on before
    /// this guard. The code that is paused keeps this value on its own stack,
    /// and gives it to [`after_switch`](Self::after_switch) when it continues.
    ///
    /// # Panics
    ///
    /// Panics if there is another guard, because then the code that is paused
    /// holds a lock, or if a handler is running. A handler would stay counted
    /// while other code runs, and it can be on an IST stack.
    pub(crate) fn before_switch(&self) -> bool {
        #[cfg(target_os = "none")]
        {
            assert!(
                CORE.handlers.load(Ordering::Relaxed) == 0,
                "a thread switch inside a handler"
            );
            load().before_switch()
        }
        #[cfg(not(target_os = "none"))]
        {
            true
        }
    }

    /// Call this first after a switch. Between the switch and this call, the
    /// saved state is still that of the code that was paused.
    pub(crate) fn after_switch(&self, were_enabled: bool) {
        #[cfg(target_os = "none")]
        store(load().after_switch(were_enabled));
        #[cfg(not(target_os = "none"))]
        let _ = were_enabled;
    }

    /// Takes over the guard of a switch, for code that runs on a new stack for
    /// the first time. The code that was paused has left its guard in the
    /// count, but the guard itself is on the other stack. Without this, the
    /// count would never go back to 0 here.
    ///
    /// Does not change the count. Call it only there, and only once.
    pub(crate) fn adopt() -> Self {
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for InterruptsOff {
    fn drop(&mut self) {
        #[cfg(target_os = "none")]
        {
            let (nesting, enable) = load().pop();
            store(nesting);
            if enable {
                set_interrupt_flag();
            }
        }
    }
}

#[cfg(target_os = "none")]
fn load() -> Nesting {
    Nesting {
        held: held(),
        were_enabled: CORE.were_enabled.load(Ordering::Relaxed),
    }
}

/// Changes the count of guards. Call it only with interrupts off.
#[cfg(target_os = "none")]
fn store(nesting: Nesting) {
    CORE.held.store(nesting.held, Ordering::Relaxed);
    CORE.were_enabled
        .store(nesting.were_enabled, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Nesting = Nesting {
        held: 0,
        were_enabled: false,
    };

    #[test]
    fn last_guard_restores_enabled_interrupts() {
        let one = NONE.push(true);
        let two = one.push(false);
        assert_eq!(
            two,
            Nesting {
                held: 2,
                were_enabled: true
            }
        );
        let (one, enable) = two.pop();
        assert!(!enable);
        let (none, enable) = one.pop();
        assert!(enable);
        assert_eq!(none.held, 0);
    }

    #[test]
    fn interrupts_that_were_off_stay_off() {
        let (none, enable) = NONE.push(false).pop();
        assert!(!enable);
        assert_eq!(none.held, 0);
    }

    #[test]
    fn code_may_wait_only_without_guards_and_with_interrupts_on() {
        assert!(NONE.may_wait(true));
        assert!(!NONE.may_wait(false));
        // A guard turns interrupts off, but the check does not rely on that.
        let one = NONE.push(true);
        assert!(!one.may_wait(false));
        assert!(!one.may_wait(true));
        assert!(one.pop().0.may_wait(true));
    }

    #[test]
    fn a_thread_gets_its_own_interrupt_state_back() {
        // The first thread was stopped by an interrupt, so interrupts were off
        // before its guard. The second one has paused itself with interrupts on.
        for (first, second) in [(false, true), (true, false)] {
            let core = NONE.push(first);
            let saved = core.before_switch();
            // The second thread continues, and gives up its guard.
            let (none, enable) = core.after_switch(second).pop();
            assert_eq!((none.held, enable), (0, second));
            // Then it is paused, and the first one continues.
            let core = none.push(second);
            assert_eq!(core.before_switch(), second);
            let (none, enable) = core.after_switch(saved).pop();
            assert_eq!((none.held, enable), (0, first));
        }
    }

    #[test]
    fn a_handler_between_a_switch_and_its_end_changes_nothing() {
        // An exception handler that takes a lock before `after_switch`.
        for enabled in [false, true] {
            let core = NONE.push(enabled);
            let (after_handler, enable) = core.push(false).pop();
            assert!(!enable);
            assert_eq!(after_handler, core);
        }
    }

    #[test]
    #[should_panic(expected = "a thread switch while a lock is held")]
    fn a_switch_with_a_second_guard_panics() {
        NONE.push(true).push(false).before_switch();
    }

    #[test]
    #[should_panic(expected = "more guards dropped than created")]
    fn dropping_more_guards_than_created_panics() {
        let _ = NONE.pop();
    }
}
