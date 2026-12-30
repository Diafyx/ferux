//! The PS/2 controller (i8042) and its keyboard.
//!
//! The controller has a data port and a command port, and a one-byte output
//! buffer that holds the next byte for the CPU. [`init`] sets up the
//! controller, resets the keyboard and turns on PIC line 1, which the
//! controller raises when a byte from the keyboard arrives.
//!
//! The interrupt handler only puts the byte in a queue. [`read`] takes it out
//! again. The bytes are *scan codes* of set 1, which say which key went down
//! or up. Turning them into characters is not part of the trusted core.

#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicBool, Ordering};

use crate::port;
use crate::sync::SpinLock;
use crate::thread::WaitQueue;
#[cfg(target_os = "none")]
use crate::{cpu, pic, thread, timer};

/// The data port: reads the output buffer, and sends a byte to the keyboard
/// or the argument of a controller command.
const DATA: u16 = 0x60;
/// The command port: a read returns the status, a write is a command to the
/// controller.
const COMMAND: u16 = 0x64;

/// Status bit: the output buffer holds a byte for the CPU.
const OUTPUT_FULL: u8 = 1 << 0;
/// Status bit: the controller has not taken the last written byte yet.
#[cfg(any(target_os = "none", test))]
const INPUT_FULL: u8 = 1 << 1;
/// What a read returns when no device answers at the port.
#[cfg(any(target_os = "none", test))]
const NO_DEVICE: u8 = 0xff;

/// Controller command: return the configuration byte.
#[cfg(any(target_os = "none", test))]
const READ_CONFIG: u8 = 0x20;
/// Controller command: the next data byte is the configuration byte.
#[cfg(any(target_os = "none", test))]
const WRITE_CONFIG: u8 = 0x60;
/// Controller command: turn the mouse port off.
#[cfg(any(target_os = "none", test))]
const DISABLE_MOUSE: u8 = 0xa7;
/// Controller command: turn the keyboard port off.
#[cfg(any(target_os = "none", test))]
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
#[cfg(any(target_os = "none", test))]
const RESET_KEYBOARD: u8 = 0xff;
#[cfg(any(target_os = "none", test))]
const KEYBOARD_TEST_OK: u8 = 0xaa;
/// Keyboard command: send scan codes.
#[cfg(any(target_os = "none", test))]
const ENABLE_SCANNING: u8 = 0xf4;
/// The keyboard accepts a command.
#[cfg(any(target_os = "none", test))]
const ACKNOWLEDGE: u8 = 0xfa;
/// The keyboard asks for the last byte again.
#[cfg(any(target_os = "none", test))]
const RESEND: u8 = 0xfe;

/// How many timer ticks to wait for the controller, and for the keyboard to
/// acknowledge a command: about 0.2 seconds.
#[cfg(any(target_os = "none", test))]
const REPLY_TICKS: u64 = 20;
/// How many timer ticks to wait for the keyboard's self-test: about 1 second.
#[cfg(any(target_os = "none", test))]
const RESET_TICKS: u64 = 100;
/// How often to send a keyboard command before giving up.
#[cfg(any(target_os = "none", test))]
const ATTEMPTS: u32 = 3;
/// The most bytes to throw away while waiting for something else. A working
/// controller and keyboard hold far fewer.
#[cfg(any(target_os = "none", test))]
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

/// The threads that wait in [`read`].
static READERS: WaitQueue = WaitQueue::new();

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
/// If threads are started, others run while this waits for the devices. The mouse
/// port is turned off.
#[cfg(target_os = "none")]
pub fn init() -> Result<(), Error> {
    // Every wait below sleeps until the next tick and counts ticks, so without
    // ticks it would never end.
    if !timer::wait_for_tick() {
        return Err(Error::NoTicks);
    }
    if STARTED.swap(true, Ordering::AcqRel) {
        return Err(Error::AlreadyStarted);
    }
    // PIC line 1 stays masked until the end, so until then only this function
    // reads the data port.
    set_up(&Hardware)?;
    cpu::without_interrupts(|| {
        pic::unmask(pic::KEYBOARD_LINE);
        // A byte that arrived before the interrupt was on may not raise the
        // line again, and no further byte arrives until it is read.
        on_interrupt();
    });
    Ok(())
}

/// Sets up the controller and the keyboard, and lets the controller raise
/// its interrupt line for the keyboard.
#[cfg(any(target_os = "none", test))]
fn set_up(machine: &impl Machine) -> Result<(), Error> {
    if machine.status() == NO_DEVICE {
        return Err(Error::NoController);
    }
    send_command(machine, DISABLE_KEYBOARD)?;
    send_command(machine, DISABLE_MOUSE)?;
    discard_old_bytes(machine)?;

    // The controller can also test itself and the keyboard port. Both tests
    // are left out: on some machines they fail or cause problems, although the
    // keyboard works. The steps below check what Ferux needs.
    let old_config = ask_controller(machine, READ_CONFIG)?;
    // The keyboard port stays off until the configuration is read back, so no
    // scan code can arrive in its place.
    let config = polling_config(old_config);
    write_config(machine, config | CONFIG_KEYBOARD_OFF)?;
    discard_old_bytes(machine)?;
    if ask_controller(machine, READ_CONFIG)? & CONFIG_TRANSLATE == 0 {
        return Err(Error::NoTranslation);
    }
    write_config(machine, config)?;

    let reply = ask_keyboard(machine, RESET_KEYBOARD)
        .and_then(|()| receive(machine, RESET_TICKS).ok_or(Error::NoKeyboard))?;
    if reply != KEYBOARD_TEST_OK {
        return Err(Error::KeyboardTest(reply));
    }
    ask_keyboard(machine, ENABLE_SCANNING)?;

    write_config(machine, config | CONFIG_KEYBOARD_INTERRUPT)
}

/// Waits for the next byte from the keyboard and returns it. Other threads run
/// while it waits.
///
/// # Panics
///
/// Panics if threads are not started, or if the code may not wait, see
/// [`WaitQueue::wait_until`].
#[cfg(target_os = "none")]
#[track_caller]
pub fn read() -> Input {
    READERS.wait_until(|| QUEUE.lock().pop())
}

/// Moves a byte from the controller to the queue, and wakes a thread that waits
/// for it. Only the interrupt handler for the keyboard line calls it, and [`init`]
/// once, with interrupts off.
pub(crate) fn on_interrupt() {
    if status() & OUTPUT_FULL != 0 {
        let byte = read_data();
        QUEUE.lock().push(byte);
        READERS.wake_one();
    }
}

/// The ports of the controller and the timer, as the setup uses them. The
/// unit tests use a model of a controller instead.
#[cfg(any(target_os = "none", test))]
trait Machine {
    /// Reads the controller's status.
    fn status(&self) -> u8;
    /// Takes the byte out of the output buffer.
    fn read_data(&self) -> u8;
    /// Writes to the command port.
    fn write_command(&self, command: u8);
    /// Writes to the data port.
    fn write_data(&self, byte: u8);
    /// The number of timer ticks so far.
    fn ticks(&self) -> u64;
    /// Sleeps until the next tick.
    fn sleep(&self);
}

/// The real controller and the timer. Only [`init`] uses it.
#[cfg(target_os = "none")]
struct Hardware;

#[cfg(target_os = "none")]
impl Machine for Hardware {
    fn status(&self) -> u8 {
        status()
    }

    fn read_data(&self) -> u8 {
        read_data()
    }

    fn write_command(&self, command: u8) {
        // SAFETY: Only `init` uses `Hardware`, and it runs once, so this is the
        // only code that writes to the controller. The commands it sends only
        // configure the controller, which has no access to memory. None of
        // them resets the computer or changes the A20 line, which would change
        // what memory addresses mean.
        unsafe { port::write_u8(COMMAND, command) };
    }

    fn write_data(&self, byte: u8) {
        // SAFETY: As in `write_command`. The byte is a keyboard command or the
        // configuration byte, and neither gives a device access to memory.
        unsafe { port::write_u8(DATA, byte) };
    }

    fn ticks(&self) -> u64 {
        timer::ticks()
    }

    fn sleep(&self) {
        if thread::current().is_some() {
            thread::sleep_until_next_tick();
        } else {
            // It may be the interrupt of another device. Then the setup only looks
            // at the status once more.
            cpu::wait_for_interrupt();
        }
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
#[cfg(any(target_os = "none", test))]
fn discard_old_bytes(machine: &impl Machine) -> Result<(), Error> {
    for _ in 0..MAX_OLD_BYTES {
        if machine.status() & OUTPUT_FULL == 0 {
            return Ok(());
        }
        machine.read_data();
    }
    // A real controller runs out of bytes.
    Err(Error::NoController)
}

/// Sends a command to the controller and returns its answer.
#[cfg(any(target_os = "none", test))]
fn ask_controller(machine: &impl Machine, command: u8) -> Result<u8, Error> {
    send_command(machine, command)?;
    receive(machine, REPLY_TICKS).ok_or(Error::NoController)
}

/// Writes the controller's configuration byte.
#[cfg(any(target_os = "none", test))]
fn write_config(machine: &impl Machine, config: u8) -> Result<(), Error> {
    send_command(machine, WRITE_CONFIG)?;
    send_data(machine, config)
}

/// Sends a command to the keyboard and waits until it accepts it. Scan codes
/// that arrive first, from a key pressed during the boot, are thrown away.
#[cfg(any(target_os = "none", test))]
fn ask_keyboard(machine: &impl Machine, command: u8) -> Result<(), Error> {
    for _ in 0..ATTEMPTS {
        send_data(machine, command)?;
        for _ in 0..MAX_OLD_BYTES {
            match receive(machine, REPLY_TICKS) {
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
#[cfg(any(target_os = "none", test))]
fn receive(machine: &impl Machine, ticks: u64) -> Option<u8> {
    let arrived = wait_for_status(machine, ticks, |status| status & OUTPUT_FULL != 0);
    arrived.then(|| machine.read_data())
}

/// Sends a command to the controller once it is ready.
#[cfg(any(target_os = "none", test))]
fn send_command(machine: &impl Machine, command: u8) -> Result<(), Error> {
    wait_until_ready(machine)?;
    machine.write_command(command);
    Ok(())
}

/// Sends a byte to the keyboard, or as the argument of a controller command,
/// once the controller is ready.
#[cfg(any(target_os = "none", test))]
fn send_data(machine: &impl Machine, byte: u8) -> Result<(), Error> {
    wait_until_ready(machine)?;
    machine.write_data(byte);
    Ok(())
}

#[cfg(any(target_os = "none", test))]
fn wait_until_ready(machine: &impl Machine) -> Result<(), Error> {
    if wait_for_status(machine, REPLY_TICKS, |status| status & INPUT_FULL == 0) {
        Ok(())
    } else {
        Err(Error::NoController)
    }
}

/// Waits up to `ticks` timer ticks until `ready` accepts the status. Looks
/// once per tick and sleeps in between.
///
/// Reads the ticks before the status. Other threads can run between the two, for
/// longer than the limit. So the last look at the status must come after the limit.
#[cfg(any(target_os = "none", test))]
fn wait_for_status(machine: &impl Machine, ticks: u64, ready: impl Fn(u8) -> bool) -> bool {
    let start = machine.ticks();
    loop {
        let too_late = machine.ticks() - start > ticks;
        if ready(machine.status()) {
            return true;
        }
        if too_late {
            return false;
        }
        machine.sleep();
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
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// A model of a controller with a keyboard. It answers at once, and each
    /// sleep takes one timer tick.
    struct Model {
        /// Whether the controller answers commands.
        answers: bool,
        /// The answers to the self-test of the controller and to its test of
        /// the keyboard port.
        self_test: u8,
        port_test: u8,
        /// Whether the controller can translate scan codes.
        translates: bool,
        /// The result of the keyboard's self-test, or `None` without a
        /// keyboard.
        keyboard_test: Option<u8>,
        config: Cell<u8>,
        /// Whether the next data byte is the configuration.
        config_follows: Cell<bool>,
        /// Whether the keyboard sends scan codes.
        scanning: Cell<bool>,
        /// The bytes for the CPU.
        output: RefCell<VecDeque<u8>>,
        ticks: Cell<u64>,
    }

    impl Model {
        /// A controller and a keyboard that pass all their tests. The firmware
        /// left the interrupts on and translation off.
        fn working() -> Self {
            Self {
                answers: true,
                self_test: 0x55,
                port_test: 0,
                translates: true,
                keyboard_test: Some(KEYBOARD_TEST_OK),
                config: Cell::new(CONFIG_KEYBOARD_INTERRUPT | CONFIG_MOUSE_INTERRUPT),
                config_follows: Cell::new(false),
                scanning: Cell::new(false),
                output: RefCell::new(VecDeque::new()),
                ticks: Cell::new(0),
            }
        }

        fn answer(&self, byte: u8) {
            if self.answers {
                self.output.borrow_mut().push_back(byte);
            }
        }
    }

    impl Machine for Model {
        fn status(&self) -> u8 {
            if self.output.borrow().is_empty() {
                0
            } else {
                OUTPUT_FULL
            }
        }

        fn read_data(&self) -> u8 {
            let byte = self.output.borrow_mut().pop_front();
            byte.expect("the setup read a byte that did not arrive")
        }

        fn write_command(&self, command: u8) {
            let config = self.config.get();
            match command {
                DISABLE_KEYBOARD => self.config.set(config | CONFIG_KEYBOARD_OFF),
                DISABLE_MOUSE => self.config.set(config | CONFIG_MOUSE_OFF),
                READ_CONFIG => self.answer(config),
                WRITE_CONFIG => self.config_follows.set(true),
                0xaa => self.answer(self.self_test),
                0xab => self.answer(self.port_test),
                _ => panic!("the setup sent the command {command:#x}"),
            }
        }

        fn write_data(&self, byte: u8) {
            if self.config_follows.take() {
                self.config.set(byte);
                if !self.translates {
                    self.config.set(byte & !CONFIG_TRANSLATE);
                }
                return;
            }
            let port_is_on = self.config.get() & CONFIG_KEYBOARD_OFF == 0;
            assert!(port_is_on, "the keyboard port is off");
            let Some(result) = self.keyboard_test else {
                return;
            };
            self.answer(ACKNOWLEDGE);
            match byte {
                RESET_KEYBOARD => self.answer(result),
                ENABLE_SCANNING => self.scanning.set(true),
                _ => panic!("the setup sent {byte:#x} to the keyboard"),
            }
        }

        fn ticks(&self) -> u64 {
            self.ticks.get()
        }

        fn sleep(&self) {
            self.ticks.set(self.ticks.get() + 1);
        }
    }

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

    #[test]
    fn setup_does_not_depend_on_the_tests_of_the_controller() {
        // The answers of a working controller are 0x55 and 0.
        for (self_test, port_test) in [(0x55, 0), (0xfc, 0), (0x55, 1), (0xfa, 0xfa)] {
            let model = Model {
                self_test,
                port_test,
                ..Model::working()
            };
            assert_eq!(set_up(&model), Ok(()));
            // The mouse port is off, translation and the interrupt are on.
            assert_eq!(model.config.get(), 0b0110_0001);
            assert!(model.scanning.get());
            assert!(model.output.borrow().is_empty());
        }
    }

    /// A device that is ready at the second look. Right after the first look, other
    /// threads run for a long time.
    struct Paused {
        looks: Cell<u64>,
    }

    impl Machine for Paused {
        fn status(&self) -> u8 {
            let looks = self.looks.replace(self.looks.get() + 1);
            if looks == 0 { 0 } else { OUTPUT_FULL }
        }

        fn ticks(&self) -> u64 {
            self.looks.get() * 1_000
        }

        fn sleep(&self) {}

        fn read_data(&self) -> u8 {
            unreachable!()
        }

        fn write_command(&self, _: u8) {
            unreachable!()
        }

        fn write_data(&self, _: u8) {
            unreachable!()
        }
    }

    #[test]
    fn a_wait_looks_once_more_after_a_long_pause() {
        let machine = Paused {
            looks: Cell::new(0),
        };
        let arrived = wait_for_status(&machine, REPLY_TICKS, |status| status & OUTPUT_FULL != 0);
        assert!(arrived);
    }

    #[test]
    fn setup_checks_what_ferux_needs() {
        let silent = Model {
            answers: false,
            ..Model::working()
        };
        assert_eq!(set_up(&silent), Err(Error::NoController));

        let without_translation = Model {
            translates: false,
            ..Model::working()
        };
        assert_eq!(set_up(&without_translation), Err(Error::NoTranslation));

        let without_keyboard = Model {
            keyboard_test: None,
            ..Model::working()
        };
        assert_eq!(set_up(&without_keyboard), Err(Error::NoKeyboard));

        let broken_keyboard = Model {
            keyboard_test: Some(0xfc),
            ..Model::working()
        };
        assert_eq!(set_up(&broken_keyboard), Err(Error::KeyboardTest(0xfc)));
    }
}
