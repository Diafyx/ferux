//! Test kernel: locks turn interrupts off while they are held.
//!
//! Turns interrupts on, then checks the interrupt flag around locks taken
//! and released in different orders, around `without_interrupts`, and when
//! interrupts were off before. Also checks when `enable_interrupts` is
//! refused, for example inside a handler, when code may wait, that code with a
//! lock continues after a breakpoint, and that interrupts stay off while a lock
//! is held that `wait_for` returned. Limine masks the interrupts of the
//! legacy PICs, the I/O APIC and the local APIC, and this test starts neither
//! the timer nor the keyboard, so no interrupt arrives while they are on. One
//! that did would end the test with a panic report.
//!
//! The last check must panic: `wait_for` must not sleep while a lock is held.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::mem;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{self, EnableError, gdt, idt, trigger};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

static FIRST: SpinLock<u32> = SpinLock::new(0);
static SECOND: SpinLock<u32> = SpinLock::new(0);

/// What `enable_interrupts` returned in the breakpoint handler.
static IN_HANDLER: SpinLock<Option<Result<(), EnableError>>> = SpinLock::new(None);

/// What `may_wait` returned in the breakpoint handler.
static MAY_WAIT_IN_HANDLER: AtomicBool = AtomicBool::new(true);

/// Set when every other check has passed.
static LAST_CHECK: AtomicBool = AtomicBool::new(false);

fn on_breakpoint(_frame: &Frame) {
    MAY_WAIT_IN_HANDLER.store(cpu::may_wait(), Ordering::Relaxed);
    let result = cpu::enable_interrupts();
    *IN_HANDLER.lock() = Some(result);
}

fn main() -> ! {
    log::init();
    let mut failed = false;
    let mut check = |name: &str, ok: bool| {
        if ok {
            info!("ok: {name}");
        } else {
            error!("failed: {name}");
            failed = true;
        }
    };

    check("interrupts are off at entry", !cpu::interrupts_enabled());
    check("code may not wait with interrupts off", !cpu::may_wait());
    check(
        "enable is refused before the IDT",
        cpu::enable_interrupts() == Err(EnableError::IdtNotLoaded) && !cpu::interrupts_enabled(),
    );

    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    check(
        "enable works after the IDT",
        cpu::enable_interrupts() == Ok(()) && cpu::interrupts_enabled(),
    );
    check("code may wait with interrupts on", cpu::may_wait());

    let first = FIRST.lock();
    check("off while a lock is held", !cpu::interrupts_enabled());
    check("code may not wait while a lock is held", !cpu::may_wait());
    check(
        "enable is refused while a lock is held",
        cpu::enable_interrupts() == Err(EnableError::HeldOff) && !cpu::interrupts_enabled(),
    );
    drop(first);
    check("on again after the lock", cpu::interrupts_enabled());
    check("code may wait after the lock", cpu::may_wait());

    // Released in the order taken, not the reverse.
    let first = FIRST.lock();
    let second = SECOND.lock();
    drop(first);
    check(
        "off while the second of two locks is held",
        !cpu::interrupts_enabled(),
    );
    drop(second);
    check("on again after both locks", cpu::interrupts_enabled());

    let inside = cpu::without_interrupts(|| {
        let lock = FIRST.lock();
        drop(lock);
        cpu::interrupts_enabled()
    });
    check("off inside without_interrupts, also after a lock", !inside);
    let may_wait = cpu::without_interrupts(cpu::may_wait);
    check("code may not wait inside without_interrupts", !may_wait);
    check(
        "on again after without_interrupts",
        cpu::interrupts_enabled(),
    );

    trigger::breakpoint();
    let in_handler = *IN_HANDLER.lock();
    check(
        "enable is refused inside a handler",
        in_handler == Some(Err(EnableError::InHandler)),
    );
    check(
        "code may not wait inside a handler",
        !MAY_WAIT_IN_HANDLER.load(Ordering::Relaxed),
    );
    check(
        "on and allowed again after the handler",
        cpu::may_wait() && cpu::enable_interrupts() == Ok(()),
    );

    let first = FIRST.lock();
    let restored = trigger::breakpoint();
    check(
        "code with a lock continues after a breakpoint",
        restored && !cpu::interrupts_enabled(),
    );
    drop(first);
    check("on again after that lock", cpu::interrupts_enabled());

    let guard = cpu::wait_for(|| Some(FIRST.lock()));
    check(
        "off while a lock from wait_for is held",
        !cpu::interrupts_enabled(),
    );
    drop(guard);
    check(
        "on again after a lock from wait_for",
        cpu::interrupts_enabled(),
    );
    let inside = cpu::wait_for(|| Some(cpu::enable_interrupts()));
    check(
        "enable is refused inside wait_for",
        inside == Err(EnableError::HeldOff) && cpu::interrupts_enabled(),
    );

    cpu::disable_interrupts();
    drop(FIRST.lock());
    check(
        "off after a lock when off before",
        !cpu::interrupts_enabled(),
    );

    if failed {
        qemu::exit(Outcome::Failure);
    }

    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    LAST_CHECK.store(true, Ordering::Relaxed);
    cpu::wait_for(|| {
        // The lock stays held, but the closure returns no value.
        mem::forget(FIRST.lock());
        None::<()>
    });
    unreachable!("`wait_for` has no value to return");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let expected = info.message().as_str() == Some("waiting while a lock is held");
        qemu::exit(if expected && LAST_CHECK.load(Ordering::Relaxed) {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
