//! The PS/2 controller (i8042) and its keyboard.
//!
//! The controller has a data port and a command port, and a one-byte output
//! buffer that holds the next byte for the CPU. [`init`] tests the controller
//! and the keyboard and turns on PIC line 1, which the controller raises when
//! a byte from the keyboard arrives.
//!
//! The interrupt handler only puts the byte in a queue. [`read`] takes it out
//! again. The bytes are *scan codes* of set 1, which say which key went down
//! or up. Turning them into characters is not part of the trusted core.

#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicBool, Ordering};

use crate::port;
use crate::sync::SpinLock;
#[cfg(target_os = "none")]
use crate::{cpu, pic, timer};

/// The data port: reads the output buffer, and sends a byte to the keyboard
/// or the argument of a controller command.
const DATA: u16 = 0x60;
/// The command port: a read returns the status, a write is a command to the
/// controller.
const COMMAND: u16 = 0x64;

/// Status bit: the output buffer holds a byte for the CPU.
const OUTPUT_FULL: u8 = 1 << 0;
/// Status bit: the controller has not taken the last written byte yet.
#[cfg(target_os = "none")]
const INPUT_FULL: u8 = 1 << 1;
/// What a read returns when no device answers at the port.
#[cfg(target_os = "none")]
const NO_DEVICE: u8 = 0xff;

/// Controller command: return the configuration byte.
#[cfg(target_os = "none")]
const READ_CONFIG: u8 = 0x20;
/// Controller command: the next data byte is the configuration byte.
#[cfg(target_os = "none")]
const WRITE_CONFIG: u8 = 0x60;
/// Controller command: turn the mouse port off.
#[cfg(target_os = "none")]
const DISABLE_MOUSE: u8 = 0xa7;
/// Controller command: test the controller. It answers [`SELF_TEST_OK`].
#[cfg(target_os = "none")]
const SELF_TEST: u8 = 0xaa;
#[cfg(target_os = "none")]
const SELF_TEST_OK: u8 = 0x55;
/// Controller command: test the keyboard port. It answers 0 if it works.
#[cfg(target_os = "none")]
const TEST_KEYBOARD_PORT: u8 = 0xab;
/// Controller command: turn the keyboard port off.
#[cfg(target_os = "none")]
const DISABLE_KEYBOARD: u8 = 0xad;

/// Configuration bit: raise PIC line 1 when a byte from the keyboard
/// arrives.
#[cfg(any(target_os = "none", test))]
const CONFIG_KEYBOARD_INTERRUPT: u8 = 1 << 0;
/// Configuration bit: raise PIC line 12 when a byte from the mouse arrives.
#[cfg(any(target_os = "none", test))]
const CONFIG_MOUSE_INTERRUPT: u8 = 1 << 1;
/// Configuration bit: the keyboard port is off.
#[cfg(any(target_os = "none", test))]
const CONFIG_KEYBOARD_OFF: u8 = 1 << 4;
/// Configuration bit: the mouse port is off.
#[cfg(any(target_os = "none", test))]
const CONFIG_MOUSE_OFF: u8 = 1 << 5;
/// Configuration bit: translate the scan codes of set 2, which keyboards
/// send by default, to set 1.
#[cfg(any(target_os = "none", test))]
const CONFIG_TRANSLATE: u8 = 1 << 6;

/// Keyboard command: reset and self-test. After the acknowledgment, the
/// keyboard sends [`KEYBOARD_TEST_OK`].
#[cfg(target_os = "none")]
const RESET_KEYBOARD: u8 = 0xff;
#[cfg(target_os = "none")]
const KEYBOARD_TEST_OK: u8 = 0xaa;
/// Keyboard command: send scan codes.
#[cfg(target_os = "none")]
const ENABLE_SCANNING: u8 = 0xf4;
/// The keyboard accepts a command.
#[cfg(target_os = "none")]
const ACKNOWLEDGE: u8 = 0xfa;
/// The keyboard asks for the last byte again.
#[cfg(target_os = "none")]
const RESEND: u8 = 0xfe;

/// How many timer ticks to wait for the controller, and for the keyboard to
/// acknowledge a command: about 0.2 seconds.
#[cfg(target_os = "none")]
const REPLY_TICKS: u64 = 20;
/// How many timer ticks to wait for the keyboard's self-test: about 1 second.
#[cfg(target_os = "none")]
const RESET_TICKS: u64 = 100;
/// How often to send a keyboard command before giving up.
#[cfg(target_os = "none")]
const ATTEMPTS: u32 = 3;
/// The most bytes to throw away while waiting for something else. A working
/// controller and keyboard hold far fewer.
#[cfg(target_os = "none")]
const MAX_OLD_BYTES: u32 = 64;

/// The number of bytes that the queue holds.
const QUEUE_SIZE: usize = 64;

/// The first byte of a scan code of two bytes.
const EXTENDED: u8 = 0xe0;
/// The first byte of a scan code of three bytes, which the Pause key sends.
const PAUSE_PREFIX: u8 = 0xe1;

/// Set by the first call to [`init`] that uses the controller.
#[cfg(target_os = "none")]
static STARTED: AtomicBool = AtomicBool::new(false);

/// The bytes from the keyboard that [`read`] has not taken yet.
static QUEUE: SpinLock<Queue> = SpinLock::new(Queue::new());

/// Why [`init`] did not start the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No timer tick arrives: the timer is not started, it gives no
    /// interrupts, or interrupts are off. The setup needs timer ticks to
    /// notice a device that does not answer.
    NoTicks,
    /// [`init`] was called before.
    AlreadyStarted,
    /// No PS/2 controller answers.
    NoController,
    /// The controller's self-test gave this result.
    ControllerTest(u8),
    /// The test of the keyboard port gave this result.
    PortTest(u8),
    /// The controller cannot translate scan codes to set 1.
    NoTranslation,
    /// No keyboard answers.
    NoKeyboard,
    /// The keyboard's self-test gave this result.
    KeyboardTest(u8),
}

/// What [`read`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// The next byte from the keyboard.
    Byte(u8),
    /// The queue was full, and this many bytes were dropped here. The next
    /// byte is the first of a scan code.
    Dropped(u32),
}

/// Sets up the PS/2 controller and the keyboard, and turns on their
/// interrupt. Call it once, after the timer is started and interrupts are on.
///
/// The mouse port is turned off.
#[cfg(target_os = "none")]
pub fn init() -> Result<(), Error> {
    // Every wait below sleeps until the next interrupt and counts ticks, so
    // without ticks it would never end.
    if !timer::wait_for_tick() {
        return Err(Error::NoTicks);
    }
    if STARTED.swap(true, Ordering::AcqRel) {
        return Err(Error::AlreadyStarted);
    }
    // PIC line 1 stays masked until the end, so until then only this function
    // reads the data port.
    if status() == NO_DEVICE {
        return Err(Error::NoController);
    }
    send_command(DISABLE_KEYBOARD)?;
    send_command(DISABLE_MOUSE)?;
    discard_old_bytes()?;

    let old_config = ask_controller(READ_CONFIG)?;
    match ask_controller(SELF_TEST)? {
        SELF_TEST_OK => {}
        result => return Err(Error::ControllerTest(result)),
    }
    match ask_controller(TEST_KEYBOARD_PORT)? {
        0 => {}
        result => return Err(Error::PortTest(result)),
    }

    // The configuration is written after the self-test, in case the test
    // changes it.
    // The keyboard port stays off until the configuration is read back, so no
    // scan code can arrive in its place.
    let config = polling_config(old_config);
    write_config(config | CONFIG_KEYBOARD_OFF)?;
    discard_old_bytes()?;
    if ask_controller(READ_CONFIG)? & CONFIG_TRANSLATE == 0 {
        return Err(Error::NoTranslation);
    }
    write_config(config)?;

    let reply = ask_keyboard(RESET_KEYBOARD)
        .and_then(|()| receive(RESET_TICKS).ok_or(Error::NoKeyboard))?;
    if reply != KEYBOARD_TEST_OK {
        return Err(Error::KeyboardTest(reply));
    }
    ask_keyboard(ENABLE_SCANNING)?;

    write_config(config | CONFIG_KEYBOARD_INTERRUPT)?;
    cpu::without_interrupts(|| {
        pic::unmask(pic::KEYBOARD_LINE);
        // A byte that arrived before the interrupt was on may not raise the
        // line again, and no further byte arrives until it is read.
        on_interrupt();
    });
    Ok(())
}

/// Waits for the next byte from the keyboard and returns it. The CPU core
/// sleeps while it waits.
///
/// # Panics
///
/// Panics if interrupts are off, because then no byte would ever arrive.
#[cfg(target_os = "none")]
pub fn read() -> Input {
    cpu::wait_for(|| QUEUE.lock().pop())
}

/// Moves a byte from the controller to the queue. Only the interrupt handler
/// for the keyboard line calls it, and [`init`] once, with interrupts off.
pub(crate) fn on_interrupt() {
    if status() & OUTPUT_FULL != 0 {
        let byte = read_data();
        QUEUE.lock().push(byte);
    }
}

/// The configuration for the setup: the keyboard port on, with translation
/// to set 1, the mouse port off, and no interrupts. The other bits stay as in
/// `old`.
#[cfg(any(target_os = "none", test))]
const fn polling_config(old: u8) -> u8 {
    let off = CONFIG_KEYBOARD_INTERRUPT | CONFIG_MOUSE_INTERRUPT | CONFIG_KEYBOARD_OFF;
    (old & !off) | CONFIG_MOUSE_OFF | CONFIG_TRANSLATE
}

/// Throws away the bytes that arrived before the setup.
#[cfg(target_os = "none")]
fn discard_old_bytes() -> Result<(), Error> {
    for _ in 0..MAX_OLD_BYTES {
        if status() & OUTPUT_FULL == 0 {
            return Ok(());
        }
        read_data();
    }
    // A real controller runs out of bytes.
    Err(Error::NoController)
}

/// Sends a command to the controller and returns its answer.
#[cfg(target_os = "none")]
fn ask_controller(command: u8) -> Result<u8, Error> {
    send_command(command)?;
    receive(REPLY_TICKS).ok_or(Error::NoController)
}

/// Writes the controller's configuration byte.
#[cfg(target_os = "none")]
fn write_config(config: u8) -> Result<(), Error> {
    send_command(WRITE_CONFIG)?;
    send_data(config)
}

/// Sends a command to the keyboard and waits until it accepts it. Scan codes
/// that arrive first, from a key pressed during the boot, are thrown away.
#[cfg(target_os = "none")]
fn ask_keyboard(command: u8) -> Result<(), Error> {
    for _ in 0..ATTEMPTS {
        send_data(command)?;
        for _ in 0..MAX_OLD_BYTES {
            match receive(REPLY_TICKS) {
                Some(ACKNOWLEDGE) => return Ok(()),
                Some(RESEND) => break,
                Some(_) => {}
                None => return Err(Error::NoKeyboard),
            }
        }
    }
    Err(Error::NoKeyboard)
}

/// Waits up to `ticks` timer ticks for a byte in the output buffer.
#[cfg(target_os = "none")]
fn receive(ticks: u64) -> Option<u8> {
    wait_for_status(ticks, |status| status & OUTPUT_FULL != 0).then(read_data)
}

/// Sends a command to the controller once it is ready.
#[cfg(target_os = "none")]
fn send_command(command: u8) -> Result<(), Error> {
    wait_until_ready()?;
    // SAFETY: `init` runs once, so this is the only code that writes to the
    // controller. The commands it sends only test and configure the
    // controller, which has no access to memory. None of them resets the
    // computer or changes the A20 line, which would change what memory
    // addresses mean.
    unsafe { port::write_u8(COMMAND, command) };
    Ok(())
}

/// Sends a byte to the keyboard, or as the argument of a controller command,
/// once the controller is ready.
#[cfg(target_os = "none")]
fn send_data(byte: u8) -> Result<(), Error> {
    wait_until_ready()?;
    // SAFETY: As in `send_command`. The byte is a keyboard command or the
    // configuration byte, and neither gives a device access to memory.
    unsafe { port::write_u8(DATA, byte) };
    Ok(())
}

#[cfg(target_os = "none")]
fn wait_until_ready() -> Result<(), Error> {
    if wait_for_status(REPLY_TICKS, |status| status & INPUT_FULL == 0) {
        Ok(())
    } else {
        Err(Error::NoController)
    }
}

/// Waits up to `ticks` timer ticks until `ready` accepts the status. Looks
/// once per interrupt and sleeps in between, so the ticks keep arriving.
#[cfg(target_os = "none")]
fn wait_for_status(ticks: u64, ready: impl Fn(u8) -> bool) -> bool {
    let start = timer::ticks();
    loop {
        if ready(status()) {
            return true;
        }
        if timer::ticks() - start > ticks {
            return false;
        }
        cpu::wait_for_interrupt();
    }
}

/// Reads the controller's status.
fn status() -> u8 {
    // SAFETY: Only this module uses the controller's ports. Reading the
    // status changes nothing.
    unsafe { port::read_u8(COMMAND) }
}

/// Takes the byte out of the output buffer.
fn read_data() -> u8 {
    // SAFETY: Only this module uses the controller's ports. The read makes
    // room for the next byte and does not affect memory.
    unsafe { port::read_u8(DATA) }
}

/// A queue of bytes in the order they arrived.
///
/// When it is full, it drops new bytes until it has been emptied. So all
/// dropped bytes are in one place, after the bytes in the queue. The gap
/// always ends between two scan codes. Otherwise the rest of a scan code would
/// look like another key.
struct Queue {
    bytes: [u8; QUEUE_SIZE],
    /// The index of the oldest byte.
    start: usize,
    length: usize,
    /// The number of bytes dropped after the last byte in the queue.
    dropped: u32,
    /// The number of bytes still to come in the current scan code, whether
    /// its first bytes were stored or dropped.
    to_come: u8,
}

impl Queue {
    const fn new() -> Self {
        Self {
            bytes: [0; QUEUE_SIZE],
            start: 0,
            length: 0,
            dropped: 0,
            to_come: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        self.to_come = match (self.to_come, byte) {
            (0, EXTENDED) => 1,
            (0, PAUSE_PREFIX) => 2,
            (to_come, _) => to_come.saturating_sub(1),
        };
        if self.length == QUEUE_SIZE || self.dropped > 0 {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.bytes[(self.start + self.length) % QUEUE_SIZE] = byte;
        self.length += 1;
    }

    #[cfg(any(target_os = "none", test))]
    fn pop(&mut self) -> Option<Input> {
        if self.length == 0 {
            if self.to_come > 0 {
                // If bytes were dropped, the rest of this scan code is dropped
                // too, before the gap is reported.
                return None;
            }
            let dropped = core::mem::take(&mut self.dropped);
            return (dropped > 0).then_some(Input::Dropped(dropped));
        }
        let byte = self.bytes[self.start];
        self.start = (self.start + 1) % QUEUE_SIZE;
        self.length -= 1;
        Some(Input::Byte(byte))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_keeps_the_order_when_it_wraps() {
        let mut queue = Queue::new();
        for round in 0..5 {
            for byte in 0..40 {
                queue.push(byte + round);
            }
            for byte in 0..40 {
                assert_eq!(queue.pop(), Some(Input::Byte(byte + round)));
            }
            assert_eq!(queue.pop(), None);
        }
    }

    #[test]
    fn full_queue_reports_dropped_bytes_where_they_are_missing() {
        let mut queue = Queue::new();
        for _ in 0..QUEUE_SIZE {
            queue.push(1);
        }
        queue.push(2);
        assert_eq!(queue.pop(), Some(Input::Byte(1)));
        // There is room again, but this byte would hide the gap.
        queue.push(3);
        for _ in 1..QUEUE_SIZE {
            assert_eq!(queue.pop(), Some(Input::Byte(1)));
        }
        assert_eq!(queue.pop(), Some(Input::Dropped(2)));
        assert_eq!(queue.pop(), None);
        queue.push(4);
        assert_eq!(queue.pop(), Some(Input::Byte(4)));
    }

    #[test]
    fn gap_ends_only_between_two_scan_codes() {
        // Right Ctrl goes down and up, then Pause, then A goes down.
        let codes: [&[u8]; 5] = [
            &[0xe0, 0x1d],
            &[0xe0, 0x9d],
            &[0xe1, 0x1d, 0x45],
            &[0xe1, 0x9d, 0xc5],
            &[0x1e],
        ];
        let bytes = codes.concat();
        // Where each scan code ends.
        let mut ends = Vec::new();
        let mut end = 0;
        for code in codes {
            end += code.len();
            ends.push(end);
        }
        // The first `stored` bytes still fit in the queue. It is emptied once
        // `arrived` bytes have arrived, and again after each further byte.
        for stored in 0..bytes.len() {
            for arrived in stored + 1..=bytes.len() {
                let mut queue = Queue::new();
                for _ in stored..QUEUE_SIZE {
                    queue.push(0x02);
                }
                for &byte in &bytes[..arrived] {
                    queue.push(byte);
                }
                let mut inputs: Vec<Input> = std::iter::from_fn(|| queue.pop()).collect();
                for &byte in &bytes[arrived..] {
                    queue.push(byte);
                    inputs.extend(queue.pop());
                }

                let end = *ends.iter().find(|&&end| end >= arrived).unwrap();
                let mut expected = vec![Input::Byte(0x02); QUEUE_SIZE - stored];
                expected.extend(bytes[..stored].iter().map(|&byte| Input::Byte(byte)));
                expected.push(Input::Dropped((end - stored) as u32));
                expected.extend(bytes[end..].iter().map(|&byte| Input::Byte(byte)));
                assert_eq!(inputs, expected, "stored {stored}, arrived {arrived}");
            }
        }
    }

    #[test]
    fn setup_config_translates_and_raises_no_interrupt() {
        assert_eq!(polling_config(0b0001_0111), 0b0110_0100);
        assert_eq!(polling_config(0), 0b0110_0000);
    }
}
