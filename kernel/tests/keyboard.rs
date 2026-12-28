//! Test kernel: typed keys arrive as the expected characters.
//!
//! Sets up the keyboard and logs `READY`. The test runner then presses keys
//! through the QEMU monitor (see the `keyboard` case in `xtask/src/test.rs`).
//! The test compares each key press with `EXPECTED`. It also checks that the
//! keyboard is refused before the timer runs and a second time, and that only
//! the timer and keyboard lines of the PICs are unmasked.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::keyboard::{self, Error, Input};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, pic, thread, timer};
use kernel::keyboard::{Action, Decoder, Key};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The key presses that the runner sends, with the character each one types.
const EXPECTED: &[(Key, Option<char>)] = &[
    (Key::Char('a'), Some('a')),
    (Key::LeftShift, None),
    (Key::Char('a'), Some('A')),
    (Key::CapsLock, None),
    (Key::Char('b'), Some('B')),
    (Key::LeftShift, None),
    (Key::Char('b'), Some('b')),
    (Key::Char('1'), Some('1')),
    (Key::CapsLock, None),
    (Key::Char('c'), Some('c')),
    (Key::LeftShift, None),
    (Key::Char('1'), Some('!')),
    (Key::Char(' '), Some(' ')),
    (Key::Enter, None),
    (Key::Up, None),
    (Key::F(12), None),
    (Key::LeftCtrl, None),
    (Key::Char('c'), None),
    (Key::Keypad('7'), None),
    (Key::NumLock, None),
    (Key::Keypad('7'), Some('7')),
];

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    let before_timer = keyboard::init();
    timer::init(None).expect("the timer is started only once, here");
    let interrupts_off = keyboard::init();
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    let first = keyboard::init();
    let second = keyboard::init();
    let masked = pic::masked_lines();
    info!("init: {before_timer:?}, {interrupts_off:?}, {first:?}, {second:?}");
    info!("masked lines: {masked:#06x}");
    if before_timer != Err(Error::NoTicks)
        || interrupts_off != Err(Error::NoTicks)
        || first != Ok(())
        || second != Err(Error::AlreadyStarted)
        || masked != !(1 << pic::TIMER_LINE | 1 << pic::KEYBOARD_LINE)
    {
        error!("failed: the keyboard setup");
        qemu::exit(Outcome::Failure)
    }

    // Only a thread can wait for a key.
    thread::init().expect("threads are started only once, here");
    info!("READY");
    let mut decoder = Decoder::new();
    for &(key, character) in EXPECTED {
        let event = loop {
            let Input::Byte(byte) = keyboard::read() else {
                error!("failed: bytes were dropped");
                qemu::exit(Outcome::Failure)
            };
            if let Some(event) = decoder.decode(byte)
                && event.action == Action::Pressed
            {
                break event;
            }
        };
        info!("Key: {event}");
        if (event.key, event.character) != (key, character) {
            error!("failed: expected {key:?} with {character:?}, got {event:?}");
            qemu::exit(Outcome::Failure)
        }
    }
    info!("ok: {} key presses", EXPECTED.len());
    qemu::exit(Outcome::Success)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
