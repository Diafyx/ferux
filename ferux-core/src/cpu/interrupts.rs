//! Turning interrupts on and off on this CPU core.
//!
//! The interrupt flag (IF) in RFLAGS decides whether the CPU core takes
//! hardware interrupts. `cli` clears it and `sti` sets it. Exceptions, such as
//! a page fault, and non-maskable interrupts happen whatever the flag is.
//!
//! The CPU clears the flag when it starts a handler, and it gets its old value
//! back when the handler returns. Until then it must stay clear, so
//! `enable_interrupts` asks the IDT code whether a handler is running.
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
//! all of them are gone. Ferux runs on one CPU core for now. Once it starts
//! other cores, each core needs its own count.

use core::arch::asm;
use core::marker::PhantomData;
#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The RFLAGS bit of the interrupt flag.
#[cfg(target_os = "none")]
const INTERRUPT_FLAG: u64 = 1 << 9;

/// Disables interrupts on this CPU core.
///
/// Prefer [`without_interrupts`], which turns them back on afterwards if
/// they were on.
pub fn disable_interrupts() {
    // SAFETY: `cli` only clears the interrupt flag. It does not read or write
    // memory or the stack, and the kernel runs in ring 0, where it is
    // allowed. The block has no `nomem` option, so the compiler does not move
    // memory accesses from after it to before it.
    unsafe { asm!("cli", options(nostack)) };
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
    if super::idt::in_handler() {
        return Err(EnableError::InHandler);
    }
    if HELD.load(Ordering::Relaxed) != 0 {
        return Err(EnableError::HeldOff);
    }
    set_interrupt_flag();
    Ok(())
}

/// Runs `f` with interrupts disabled on this CPU core. Afterwards,
/// interrupts are on again if they were on before.
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let _off = InterruptsOff::new();
    f()
}

/// Lets the CPU core sleep until `ready` returns a value, and returns it.
///
/// `ready` runs once at the start and again after every interrupt, with
/// interrupts off. No interrupt can arrive between the check and the sleep,
/// so the core never sleeps through the one that it waits for.
///
/// Interrupts are on again when this function returns, unless `ready` left a
/// lock held, for example in the value. Then they come back on when that lock
/// is released.
///
/// # Panics
///
/// Panics if interrupts are off, because then the core would never wake up,
/// or if `ready` returns `None` and leaves a lock held.
#[cfg(target_os = "none")]
pub fn wait_for<R>(mut ready: impl FnMut() -> Option<R>) -> R {
    assert!(interrupts_enabled(), "waiting with interrupts off");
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
    // SAFETY: `sti` only sets the interrupt flag, and the kernel runs in ring
    // 0, where it is allowed. An interrupt can run a handler right after it,
    // so the block has no `nomem` option, and the compiler does not move
    // memory accesses across it. The callers make sure that the IDT is
    // loaded, so every interrupt reaches a handler.
    unsafe { asm!("sti", options(nostack)) };
}

/// The number of [`InterruptsOff`] guards that exist.
#[cfg(target_os = "none")]
static HELD: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of [`InterruptsOff`] guards that exist.
#[cfg(target_os = "none")]
pub(super) fn held() -> usize {
    HELD.load(Ordering::Relaxed)
}

/// Host builds do not count the guards.
#[cfg(not(target_os = "none"))]
pub(super) fn held() -> usize {
    0
}

/// Whether interrupts were on before the first of the guards that exist.
#[cfg(target_os = "none")]
static WERE_ENABLED: AtomicBool = AtomicBool::new(false);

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
}

/// While this guard exists, interrupts are off on this CPU core.
///
/// It must be dropped on the core that created it, so it is neither `Send`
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
    fn sleep(self) {
        let (nesting, enable) = load().pop();
        assert!(enable, "waiting while a lock is held");
        store(nesting);
        // The guard is off the count now, so `drop` must not run.
        core::mem::forget(self);
        // SAFETY: As in `set_interrupt_flag`. Interrupts were on before the
        // first guard, so the IDT is loaded. The CPU takes no interrupt
        // between `sti` and the next instruction, so one that is already
        // pending ends the `hlt`.
        unsafe { asm!("sti", "hlt", options(nostack)) };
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

// Only this CPU core changes the count, with interrupts off, so `Relaxed` is
// enough.
#[cfg(target_os = "none")]
fn load() -> Nesting {
    Nesting {
        held: HELD.load(Ordering::Relaxed),
        were_enabled: WERE_ENABLED.load(Ordering::Relaxed),
    }
}

#[cfg(target_os = "none")]
fn store(nesting: Nesting) {
    HELD.store(nesting.held, Ordering::Relaxed);
    WERE_ENABLED.store(nesting.were_enabled, Ordering::Relaxed);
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
    #[should_panic(expected = "more guards dropped than created")]
    fn dropping_more_guards_than_created_panics() {
        let _ = NONE.pop();
    }
}
