//! The two legacy 8259 programmable interrupt controllers (PICs).
//!
//! The PICs collect the interrupt lines of the older devices, 16 in all:
//! lines 0 to 7 on the first PIC and lines 8 to 15 on the second, which
//! reports to the first PIC through its line 2. Line 0 is the PIT timer, and
//! line 1 the keyboard.
//!
//! The firmware chooses the vectors of the PICs. A PC BIOS gives the first PIC
//! vectors 8 to 15, which are CPU exceptions in 64-bit mode. `init` moves the
//! lines to vectors 32 to 47 and masks every line except the timer. A driver
//! turns its own line on with `unmask` once its device is set up.
//!
//! A PIC can report a *spurious* interrupt on its lowest-priority line, 7 or
//! 15, when a line goes away before the CPU takes it. Its in-service register
//! then shows no interrupt for that line. A spurious interrupt gets no
//! end-of-interrupt, except that the first PIC still needs one for a
//! spurious line 15, because it saw a real interrupt on its line 2.

use crate::port;
use crate::sync::SpinLock;
#[cfg(target_os = "none")]
use crate::sync::SpinLockGuard;

/// The vector of line 0. Lines 0 to 15 use vectors 32 to 47.
pub const FIRST_VECTOR: u8 = 32;

/// The number of lines on both PICs.
const LINES: u8 = 16;

/// The command and data ports of the first PIC.
const FIRST_COMMAND: u16 = 0x20;
#[cfg(target_os = "none")]
const FIRST_DATA: u16 = 0x21;
/// The command and data ports of the second PIC.
const SECOND_COMMAND: u16 = 0xa0;
#[cfg(target_os = "none")]
const SECOND_DATA: u16 = 0xa1;

/// Initialization command word 1: start the initialization, and expect
/// command word 4.
#[cfg(target_os = "none")]
const ICW1_INIT: u8 = 0x11;
/// Initialization command word 4: 8086 mode.
#[cfg(target_os = "none")]
const ICW4_8086: u8 = 0x01;
/// Operation command word 3: the next read of the command port returns the
/// in-service register.
const OCW3_READ_IN_SERVICE: u8 = 0x0b;
/// Operation command word 2: a non-specific end-of-interrupt.
const END_OF_INTERRUPT: u8 = 0x20;

/// The line of the PIT timer.
pub const TIMER_LINE: u8 = 0;

/// The line of the PS/2 keyboard.
pub const KEYBOARD_LINE: u8 = 1;

/// The lines that stay unmasked after [`init`]: only the timer.
#[cfg(any(target_os = "none", test))]
const UNMASKED: u16 = 1 << TIMER_LINE;

/// Owns the ports of both PICs. Every access goes through this lock.
static PICS: SpinLock<()> = SpinLock::new(());

/// Moves the lines to vectors 32 to 47 and masks every line except the
/// timer.
#[cfg(target_os = "none")]
pub(crate) fn init() {
    let _pics = PICS.lock();
    let [first_mask, second_mask] = masks(UNMASKED);
    let steps = [
        (FIRST_COMMAND, ICW1_INIT),
        (SECOND_COMMAND, ICW1_INIT),
        // Command word 2: the vector of each PIC's first line.
        (FIRST_DATA, FIRST_VECTOR),
        (SECOND_DATA, FIRST_VECTOR + 8),
        // Command word 3: the second PIC is on line 2 of the first, and
        // it has cascade number 2.
        (FIRST_DATA, 1 << 2),
        (SECOND_DATA, 2),
        (FIRST_DATA, ICW4_8086),
        (SECOND_DATA, ICW4_8086),
        (FIRST_DATA, first_mask),
        (SECOND_DATA, second_mask),
    ];
    for (port, value) in steps {
        // SAFETY: The lock is held, so this is the only code that uses the
        // PIC ports. The writes only configure the PICs, which have no access
        // to memory.
        unsafe { port::write_u8(port, value) };
        wait();
    }
}

/// Lets interrupts on `line` through, and leaves the other lines as they are.
#[cfg(target_os = "none")]
pub(crate) fn unmask(line: u8) {
    let pics = PICS.lock();
    let [first_mask, second_mask] = masks(!read_masks(&pics) | 1 << line);
    // SAFETY: The lock is held, so this is the only code that uses the PIC
    // ports. After the initialization, a write to a data port only sets the
    // PIC's mask register.
    unsafe {
        port::write_u8(FIRST_DATA, first_mask);
        port::write_u8(SECOND_DATA, second_mask);
    }
}

/// Returns the lines that are masked now, one bit per line, as the PICs
/// report them.
#[cfg(target_os = "none")]
pub fn masked_lines() -> u16 {
    read_masks(&PICS.lock())
}

/// Reads the mask registers of both PICs.
#[cfg(target_os = "none")]
fn read_masks(_pics: &SpinLockGuard<'_, ()>) -> u16 {
    // SAFETY: The lock is held, so this is the only code that uses the PIC
    // ports. A read of a data port returns the PIC's mask register and
    // changes nothing.
    let masks = unsafe { [port::read_u8(FIRST_DATA), port::read_u8(SECOND_DATA)] };
    u16::from_le_bytes(masks)
}

/// Gives an old PIC time to take the last command, with a write to port
/// 0x80, which only POST code cards read.
#[cfg(target_os = "none")]
fn wait() {
    // SAFETY: Port 0x80 has no device that Ferux uses, and a write to it
    // changes nothing that Rust code can see.
    unsafe { port::write_u8(0x80, 0) };
}

/// Returns the line of `vector`, if it is one of the PIC vectors.
pub(crate) fn line(vector: u64) -> Option<u8> {
    let line = vector.checked_sub(u64::from(FIRST_VECTOR))?;
    (line < u64::from(LINES)).then_some(line as u8)
}

/// What to do about an interrupt on a PIC line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A real interrupt. Handle it, then call [`end_of_interrupt`].
    Real,
    /// A spurious interrupt, already dealt with. Do nothing more.
    Spurious,
}

/// Checks whether an interrupt on `line` is real or spurious, and sends
/// the end-of-interrupt that a spurious line 15 needs.
pub(crate) fn classify(line: u8) -> Kind {
    let _pics = PICS.lock();
    if !may_be_spurious(line) {
        return Kind::Real;
    }
    let command = if line < 8 {
        FIRST_COMMAND
    } else {
        SECOND_COMMAND
    };
    // SAFETY: The lock is held, so this is the only code that uses the PIC
    // ports. Selecting and reading the in-service register changes nothing
    // else in the PIC.
    let in_service = unsafe {
        port::write_u8(command, OCW3_READ_IN_SERVICE);
        port::read_u8(command)
    };
    if in_service & (1 << (line % 8)) != 0 {
        return Kind::Real;
    }
    if line == 15 {
        // SAFETY: As above. The first PIC saw a real interrupt on line 2.
        unsafe { port::write_u8(FIRST_COMMAND, END_OF_INTERRUPT) };
    }
    Kind::Spurious
}

/// Tells the PICs that the interrupt on `line` is handled, so they can
/// report the next one.
pub(crate) fn end_of_interrupt(line: u8) {
    let _pics = PICS.lock();
    for command in end_of_interrupt_ports(line) {
        // SAFETY: The lock is held, so this is the only code that uses the
        // PIC ports. An end-of-interrupt only changes the PIC's state.
        unsafe { port::write_u8(*command, END_OF_INTERRUPT) };
    }
}

/// Whether a PIC can report `line` as a spurious interrupt.
const fn may_be_spurious(line: u8) -> bool {
    line == 7 || line == 15
}

/// The command ports that need an end-of-interrupt for `line`: both PICs
/// for a line of the second PIC, the second one first.
fn end_of_interrupt_ports(line: u8) -> &'static [u16] {
    if line < 8 {
        &[FIRST_COMMAND]
    } else {
        &[SECOND_COMMAND, FIRST_COMMAND]
    }
}

/// The mask bytes of the first and the second PIC for the lines in
/// `unmasked`. A set bit masks its line. The first PIC's line 2 stays
/// masked unless a line of the second PIC is unmasked.
#[cfg(any(target_os = "none", test))]
fn masks(unmasked: u16) -> [u8; 2] {
    let second = (unmasked >> 8) as u8;
    let mut first = unmasked as u8;
    if second != 0 {
        first |= 1 << 2;
    }
    [!first, !second]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_32_to_47_are_the_lines() {
        assert_eq!(line(31), None);
        assert_eq!(line(32), Some(0));
        assert_eq!(line(47), Some(15));
        assert_eq!(line(48), None);
    }

    #[test]
    fn only_the_timer_line_is_unmasked() {
        assert_eq!(masks(UNMASKED), [0xfe, 0xff]);
    }

    #[test]
    fn a_line_of_the_second_pic_also_unmasks_line_2() {
        assert_eq!(masks(1 << 12), [0xfb, 0xef]);
    }

    #[test]
    fn the_second_pic_gets_its_end_of_interrupt_first() {
        assert_eq!(end_of_interrupt_ports(0), [FIRST_COMMAND]);
        assert_eq!(end_of_interrupt_ports(7), [FIRST_COMMAND]);
        assert_eq!(end_of_interrupt_ports(12), [SECOND_COMMAND, FIRST_COMMAND]);
    }

    #[test]
    fn only_the_lowest_lines_can_be_spurious() {
        let spurious: Vec<u8> = (0..LINES).filter(|&l| may_be_spurious(l)).collect();
        assert_eq!(spurious, [7, 15]);
    }
}
