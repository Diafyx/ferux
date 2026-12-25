//! A driver for the 16550 UART serial port.
//!
//! The serial port is the first output of Ferux. QEMU shows it on the
//! terminal, and CI can read it.

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::panic::PanicToken;
use crate::port;
use crate::sync::PanicLock;

/// The first serial port, COM1, at I/O port `0x3F8`.
pub static COM1: Serial = Serial::new(0x3F8);

// Register offsets from the base port.
/// Data register: the next byte to send or the last byte received.
const DATA: u16 = 0;
/// Interrupt enable register. With DLAB set, the high byte of the divisor.
const INTERRUPT_ENABLE: u16 = 1;
/// FIFO control register.
const FIFO_CONTROL: u16 = 2;
/// Line control register: data format, and the DLAB bit.
const LINE_CONTROL: u16 = 3;
/// Modem control register.
const MODEM_CONTROL: u16 = 4;
/// Line status register.
const LINE_STATUS: u16 = 5;

/// Line status bit: the data register holds a received byte.
const DATA_READY: u8 = 1 << 0;
/// Line status bit: the transmit register is empty, so the UART can take the
/// next byte.
const TRANSMIT_EMPTY: u8 = 1 << 5;
/// Line status bit: the UART has sent everything, also the last bit of the
/// last byte.
const TRANSMITTER_IDLE: u8 = 1 << 6;

/// The byte that the self-test sends.
const TEST_BYTE: u8 = 0xAE;

/// How often to read the line status before giving up. The serial port starts
/// before the timer, so the limit counts reads. One read takes about 1
/// microsecond on a PC, so this is about 1 second. In a virtual machine, it
/// can be several times longer or shorter.
///
/// One byte takes only 87 microseconds, but the UART of a virtual machine
/// stays busy for longer if the program that reads its output pauses.
const MAX_READS: u32 = 1_000_000;

/// A serial port. All access to its registers goes through its lock, except
/// during a panic report, when no other code runs any more.
pub struct Serial {
    state: PanicLock<State<Ports>>,
}

/// The UART did not pass its self-test, so there is probably no serial port.
#[derive(Debug)]
pub struct NotFound;

impl Serial {
    /// Creates the driver for the UART at `base`. Private, so the only
    /// instances are the statics in this module, and each owns its ports.
    const fn new(base: u16) -> Self {
        Self {
            state: PanicLock::new(State::new(Ports { base })),
        }
    }

    /// Sets up the UART for 115200 baud, 8 data bits, no parity and 1 stop
    /// bit, and checks that it works. Until this succeeds, output is dropped.
    pub fn init(&self) -> Result<(), NotFound> {
        if self.state.lock().init() {
            Ok(())
        } else {
            Err(NotFound)
        }
    }

    /// Writes a string. A line feed is sent as carriage return and line feed,
    /// which serial terminals expect. Does nothing if `init` has not succeeded.
    ///
    /// If the UART does not take a byte for about a second, the text is
    /// dropped until the UART is ready again.
    pub fn write_str(&self, text: &str) {
        self.write_fmt(format_args!("{text}"));
    }

    /// Writes formatted text, as made by `format_args!`. Like
    /// [`write_str`](Self::write_str), but holds the lock for the whole text,
    /// so lines from different callers do not mix.
    ///
    /// The lock is also held while the values in `args` are formatted. If the
    /// `Display` code of a value writes to this port, the CPU core waits
    /// forever.
    pub fn write_fmt(&self, args: fmt::Arguments<'_>) {
        self.state.lock().write_fmt(args);
    }

    /// Writes formatted text for a panic report. Like
    /// [`write_fmt`](Self::write_fmt), but works even if the code that
    /// panicked holds the lock (see [`crate::panic`]).
    pub fn write_fmt_in_panic(&self, token: &mut PanicToken, args: fmt::Arguments<'_>) {
        self.state.get_in_panic(token).write_report(args);
    }
}

/// The registers of a UART, by their offset from the base port. The unit tests
/// use a model of a UART instead of real ports.
trait Registers {
    fn read(&self, register: u16) -> u8;
    fn write(&self, register: u16, value: u8);
}

/// The eight I/O ports of a real UART.
struct Ports {
    base: u16,
}

impl Registers for Ports {
    fn read(&self, register: u16) -> u8 {
        // SAFETY: `register` is one of the offsets above, so the port belongs
        // to this UART. Only this driver uses it, while it holds the lock or
        // for a panic report, when no other code runs any more. The UART has
        // no direct memory access, so the read cannot touch memory.
        unsafe { port::read_u8(self.base + register) }
    }

    fn write(&self, register: u16, value: u8) {
        // SAFETY: As in `read`. The write only changes the settings of the
        // UART or sends a byte.
        unsafe { port::write_u8(self.base + register, value) };
    }
}

/// A UART and what the driver knows about it.
struct State<R> {
    registers: R,
    /// Whether `init` found a working UART.
    ready: AtomicBool,
    /// Whether the UART did not get ready for the last byte in time.
    stalled: AtomicBool,
}

impl<R: Registers> State<R> {
    /// See [`Serial::init`]. Returns whether the UART passed the self-test.
    fn init(&self) -> bool {
        let uart = &self.registers;
        self.ready.store(false, Ordering::Relaxed);
        self.stalled.store(false, Ordering::Relaxed);
        // The firmware or the bootloader may have written to the port just
        // before. Its last byte would otherwise be cut off, or come back in
        // the self-test. If there is no UART, every read returns `0xFF`, so
        // there is no wait.
        if !self.wait_for(TRANSMITTER_IDLE, MAX_READS) {
            return false;
        }
        // No interrupts from the UART.
        uart.write(INTERRUPT_ENABLE, 0x00);
        // Set DLAB to reach the divisor, and set the divisor to 1: 115200
        // baud.
        uart.write(LINE_CONTROL, 0x80);
        uart.write(DATA, 0x01);
        uart.write(INTERRUPT_ENABLE, 0x00);
        // Clear DLAB. 8 data bits, no parity, 1 stop bit.
        uart.write(LINE_CONTROL, 0x03);
        // Self-test in loopback mode: a sent byte must come back. The FIFOs
        // are enabled and cleared after the UART has stopped listening to the
        // line, so no byte that arrived before is in front of the test byte.
        // Only a byte that was half received at that moment can still come
        // first, and then the test fails.
        uart.write(MODEM_CONTROL, 0x1E);
        uart.write(FIFO_CONTROL, 0xC7);
        uart.write(DATA, TEST_BYTE);
        // Also in loopback mode, a real UART needs the time of one byte until
        // it has received it.
        let found = self.wait_for(DATA_READY, MAX_READS) && uart.read(DATA) == TEST_BYTE;
        // Normal mode, with the DTR, RTS, OUT1 and OUT2 lines set.
        uart.write(MODEM_CONTROL, 0x0F);
        self.ready.store(found, Ordering::Relaxed);
        found
    }

    fn write_fmt(&self, args: fmt::Arguments<'_>) {
        if !self.ready.load(Ordering::Relaxed) {
            return;
        }
        // `Writer` never fails, so an error can only come from a `Display`
        // implementation. The text written so far stays sent.
        let _ = fmt::write(&mut Writer { state: self }, args);
    }

    /// Writes text for a panic report. The report gets one long wait of its own,
    /// also if the UART did not get ready for earlier text.
    fn write_report(&self, args: fmt::Arguments<'_>) {
        self.stalled.store(false, Ordering::Relaxed);
        self.write_fmt(args);
    }

    /// Sends one byte, or drops it if the UART does not get ready.
    ///
    /// If it did not get ready last time, this looks only once. So a UART that
    /// stopped working costs one long wait and not one for each byte, and one
    /// that was only paused is used again.
    fn send(&self, byte: u8) {
        let stalled = self.stalled.load(Ordering::Relaxed);
        let reads = if stalled { 1 } else { MAX_READS };
        let ready = self.wait_for(TRANSMIT_EMPTY, reads);
        self.stalled.store(!ready, Ordering::Relaxed);
        if ready {
            self.registers.write(DATA, byte);
        }
    }

    /// Reads the line status until `bit` is set, at most `reads` times.
    /// Returns whether it was set.
    fn wait_for(&self, bit: u8, reads: u32) -> bool {
        for _ in 0..reads {
            if self.registers.read(LINE_STATUS) & bit != 0 {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }
}

impl<R> State<R> {
    const fn new(registers: R) -> Self {
        Self {
            registers,
            ready: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
        }
    }
}

/// Writes to a UART whose lock the caller holds, or for a panic report.
struct Writer<'a, R> {
    state: &'a State<R>,
}

impl<R: Registers> fmt::Write for Writer<'_, R> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.state.send(b'\r');
            }
            self.state.send(byte);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// How many reads of the line status the model needs to send one byte.
    const BYTE_TIME: u32 = 100;

    /// A model of a UART without FIFOs. Its clock is the number of times that
    /// the line status was read.
    #[derive(Default)]
    struct Model {
        time: Cell<u32>,
        /// Whether the UART has stopped sending.
        dead: Cell<bool>,
        /// Whether a byte arrives from the line before each write to a
        /// register. In loopback mode, none does.
        typing: Cell<bool>,
        loopback: Cell<bool>,
        divisor_access: Cell<bool>,
        divisor: Cell<u8>,
        /// The byte that waits until the one in `shifting` is sent.
        waiting: Cell<Option<u8>>,
        /// The byte on the line, and the time when it is complete.
        shifting: Cell<Option<(u8, u32)>>,
        received: RefCell<VecDeque<u8>>,
        /// The bytes that left the machine.
        sent: RefCell<Vec<u8>>,
    }

    impl Model {
        fn start_next(&self) {
            if self.shifting.get().is_none()
                && let Some(byte) = self.waiting.take()
            {
                self.shifting.set(Some((byte, self.time.get() + BYTE_TIME)));
            }
        }

        fn pass_time(&self) {
            self.time.set(self.time.get() + 1);
            if let Some((byte, end)) = self.shifting.get()
                && self.time.get() >= end
                && !self.dead.get()
            {
                self.shifting.set(None);
                if self.loopback.get() {
                    self.received.borrow_mut().push_back(byte);
                } else {
                    self.sent.borrow_mut().push(byte);
                }
                self.start_next();
            }
        }

        /// Everything that was sent, once the last byte is out.
        fn all_sent(&self) -> Vec<u8> {
            while self.read(LINE_STATUS) & TRANSMITTER_IDLE == 0 {}
            self.sent.borrow().clone()
        }
    }

    impl Registers for Model {
        fn read(&self, register: u16) -> u8 {
            match register {
                DATA => self.received.borrow_mut().pop_front().unwrap_or(0),
                LINE_STATUS => {
                    self.pass_time();
                    let mut status = 0;
                    if !self.received.borrow().is_empty() {
                        status |= DATA_READY;
                    }
                    if self.waiting.get().is_none() {
                        status |= TRANSMIT_EMPTY;
                        if self.shifting.get().is_none() {
                            status |= TRANSMITTER_IDLE;
                        }
                    }
                    status
                }
                _ => panic!("the driver read register {register}"),
            }
        }

        fn write(&self, register: u16, value: u8) {
            if self.typing.get() && !self.loopback.get() {
                self.received.borrow_mut().push_back(b'?');
            }
            match register {
                DATA if self.divisor_access.get() => self.divisor.set(value),
                DATA => {
                    let lost = self.waiting.replace(Some(value));
                    assert_eq!(lost, None, "a byte was overwritten");
                    self.start_next();
                }
                FIFO_CONTROL => {
                    // Bit 1 clears the received bytes, bit 2 the others.
                    if value & (1 << 1) != 0 {
                        self.received.borrow_mut().clear();
                    }
                    if value & (1 << 2) != 0 {
                        self.waiting.set(None);
                    }
                }
                LINE_CONTROL => {
                    // Access to the divisor, or 8 data bits, no parity and 1
                    // stop bit.
                    assert!(value == 0x80 || value == 0x03, "{value:#x}");
                    self.divisor_access.set(value == 0x80);
                }
                MODEM_CONTROL => self.loopback.set(value & 0x10 != 0),
                INTERRUPT_ENABLE => assert_eq!(value, 0),
                _ => panic!("the driver wrote register {register}"),
            }
        }
    }

    /// Every read returns the same value. Counts the reads.
    struct Constant(u8, Cell<u32>);

    impl Registers for Constant {
        fn read(&self, _: u16) -> u8 {
            self.1.set(self.1.get() + 1);
            self.0
        }

        fn write(&self, _: u16, _: u8) {}
    }

    /// The driver for a model that is ready to send.
    fn started() -> State<Model> {
        let state = State::new(Model::default());
        assert!(state.init());
        state
    }

    #[test]
    fn init_waits_for_the_test_byte() {
        let state = started();
        assert_eq!(state.registers.divisor.get(), 1);
        assert!(!state.registers.loopback.get());
        assert_eq!(state.registers.all_sent(), b"");
    }

    #[test]
    fn init_lets_the_bootloader_finish() {
        let model = Model::default();
        // Two bytes from the bootloader: one on the line, one waiting.
        model.write(DATA, b'o');
        model.write(DATA, b'k');
        let state = State::new(model);
        assert!(state.init());
        assert_eq!(state.registers.all_sent(), b"ok");
    }

    #[test]
    fn init_ignores_bytes_that_arrive_before_the_self_test() {
        let model = Model::default();
        model.typing.set(true);
        assert!(State::new(model).init());
    }

    #[test]
    fn init_fails_at_once_without_a_uart() {
        let state = State::new(Constant(0xff, Cell::new(0)));
        assert!(!state.init());
        assert_eq!(state.registers.1.get(), 3);
        // The text is dropped without a look at the UART.
        state.write_fmt(format_args!("text"));
        assert_eq!(state.registers.1.get(), 3);
    }

    #[test]
    #[cfg_attr(miri, ignore = "a million reads take too long")]
    fn init_gives_up_after_one_long_wait() {
        let state = State::new(Constant(0, Cell::new(0)));
        assert!(!state.init());
        assert_eq!(state.registers.1.get(), MAX_READS);
    }

    #[test]
    fn text_is_sent_with_carriage_returns() {
        let state = started();
        state.write_fmt(format_args!("a{}\nb", 1));
        assert_eq!(state.registers.all_sent(), b"a1\r\nb");
    }

    #[test]
    #[cfg_attr(miri, ignore = "a million reads take too long")]
    fn a_stalled_uart_costs_one_long_wait_and_can_recover() {
        let state = started();
        let time = &state.registers.time;
        state.registers.dead.set(true);
        // The model has room for two bytes.
        state.write_fmt(format_args!("ab"));
        for reads in [MAX_READS, 1, 1] {
            let start = time.get();
            state.write_fmt(format_args!("x"));
            assert_eq!(time.get() - start, reads);
        }
        // A panic report waits once more.
        let start = time.get();
        state.write_report(format_args!("x"));
        assert_eq!(time.get() - start, MAX_READS);
        state.registers.dead.set(false);
        state.write_fmt(format_args!("cd"));
        assert_eq!(state.registers.all_sent(), b"abcd");
        assert!(!state.stalled.load(Ordering::Relaxed));
    }
}
