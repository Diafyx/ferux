//! Test kernel: the timer ticks.
//!
//! Starts the timer, checks that only the timer line of the PICs is
//! unmasked, turns interrupts on, and sleeps with `hlt` until 50 ticks have
//! arrived. If they never arrive, the runner stops the test after
//! its time limit. The test does not compare the ticks with the host clock,
//! because emulated time on a busy machine is not exact.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::time::Duration;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, pic, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The number of ticks to wait for.
const TICKS: u64 = 50;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    let second = timer::init(None);
    let masked = pic::masked_lines();
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    while timer::ticks() < TICKS {
        cpu::wait_for_interrupt();
    }
    let uptime = timer::uptime();
    info!(
        "ticks: {}, uptime: {uptime:?}, second init: {second:?}, masked lines: {masked:#06x}",
        timer::ticks()
    );

    // 50 ticks of about 10 ms each. A few more may arrive before the check.
    let expected = Duration::from_millis(500)..Duration::from_millis(600);
    let only_timer = !(1 << pic::TIMER_LINE);
    if second == Err(timer::Error::AlreadyStarted)
        && masked == only_timer
        && expected.contains(&uptime)
    {
        info!("ok: {TICKS} ticks arrived");
        qemu::exit(Outcome::Success)
    } else {
        error!("failed: second init refused, only the timer line unmasked, uptime about 500 ms");
        qemu::exit(Outcome::Failure)
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
