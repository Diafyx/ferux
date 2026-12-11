//! Test kernel: locks turn interrupts off while they are held.
//!
//! Turns interrupts on, then checks the interrupt flag around locks taken
//! and released in different orders, around `without_interrupts`, and when
//! interrupts were off before. Also checks when `enable_interrupts` is
//! refused. Limine masks the interrupts of the legacy PICs, the I/O APIC and
//! the local APIC, and Ferux unmasks none yet, so no interrupt arrives while
//! they are on. One that did would end the test with a panic report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, EnableError, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

static FIRST: SpinLock<u32> = SpinLock::new(0);
static SECOND: SpinLock<u32> = SpinLock::new(0);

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
    check(
        "enable is refused before the IDT",
        cpu::enable_interrupts() == Err(EnableError::IdtNotLoaded) && !cpu::interrupts_enabled(),
    );

    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    check(
        "enable works after the IDT",
        cpu::enable_interrupts() == Ok(()) && cpu::interrupts_enabled(),
    );

    let first = FIRST.lock();
    check("off while a lock is held", !cpu::interrupts_enabled());
    check(
        "enable is refused while a lock is held",
        cpu::enable_interrupts() == Err(EnableError::HeldOff) && !cpu::interrupts_enabled(),
    );
    drop(first);
    check("on again after the lock", cpu::interrupts_enabled());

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
    check(
        "on again after without_interrupts",
        cpu::interrupts_enabled(),
    );

    cpu::disable_interrupts();
    drop(FIRST.lock());
    check(
        "off after a lock when off before",
        !cpu::interrupts_enabled(),
    );

    cpu::disable_interrupts();
    qemu::exit(if failed {
        Outcome::Failure
    } else {
        Outcome::Success
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
