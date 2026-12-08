//! A driver for the 16550 UART serial port.
//!
//! The serial port is the first output of Ferux. QEMU shows it on the
//! terminal, and CI can read it.

use core::fmt;

use crate::panic::PanicToken;
use crate::port;
use crate::sync::SpinLock;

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

/// Line status bit: the transmit register is empty, so the UART can take the
/// next byte.
const TRANSMIT_EMPTY: u8 = 1 << 5;

/// A serial port. All access to its registers goes through its lock.
pub struct Serial {
    state: SpinLock<State>,
}

struct State {
    /// The first of the port's eight I/O ports.
    base: u16,
    /// Whether `init` found a working UART.
    ready: bool,
}

/// The UART did not pass its self-test, so there is probably no serial port.
#[derive(Debug)]
pub struct NotFound;

impl Serial {
    /// Creates the driver for the UART at `base`. Private, so the only
    /// instances are the statics in this module, and each owns its ports.
    const fn new(base: u16) -> Self {
        Self {
            state: SpinLock::new(State { base, ready: false }),
        }
    }

    /// Sets up the UART for 115200 baud, 8 data bits, no parity and 1 stop
    /// bit, and checks that it works. Until this succeeds, output is dropped.
    pub fn init(&self) -> Result<(), NotFound> {
        let mut state = self.state.lock();
        let base = state.base;
        // SAFETY: The ports `base..base + 8` belong to this UART, and only this
        // driver uses them, always while holding the lock. The writes follow
        // the 16550 programming sequence and only change the UART's settings.
        // The UART has no direct memory access, so they cannot touch memory.
        let found = unsafe {
            // No interrupts from the UART.
            port::write_u8(base + INTERRUPT_ENABLE, 0x00);
            // Set DLAB to reach the divisor, and set the divisor to 1:
            // 115200 baud.
            port::write_u8(base + LINE_CONTROL, 0x80);
            port::write_u8(base + DATA, 0x01);
            port::write_u8(base + INTERRUPT_ENABLE, 0x00);
            // Clear DLAB. 8 data bits, no parity, 1 stop bit.
            port::write_u8(base + LINE_CONTROL, 0x03);
            // Enable and clear the FIFOs.
            port::write_u8(base + FIFO_CONTROL, 0xC7);
            // Self-test in loopback mode: a sent byte must come back.
            port::write_u8(base + MODEM_CONTROL, 0x1E);
            port::write_u8(base + DATA, 0xAE);
            let found = port::read_u8(base + DATA) == 0xAE;
            // Normal mode, with the DTR, RTS and OUT2 lines set.
            port::write_u8(base + MODEM_CONTROL, 0x0F);
            found
        };
        state.ready = found;
        if found { Ok(()) } else { Err(NotFound) }
    }

    /// Writes a string. A line feed is sent as carriage return and line feed,
    /// which serial terminals expect. Does nothing if `init` has not succeeded.
    pub fn write_str(&self, text: &str) {
        self.write_fmt(format_args!("{text}"));
    }

    /// Writes formatted text, as made by `format_args!`. Like
    /// [`write_str`](Self::write_str), but holds the lock for the whole text,
    /// so lines from different callers do not mix.
    pub fn write_fmt(&self, args: fmt::Arguments<'_>) {
        let state = self.state.lock();
        if !state.ready {
            return;
        }
        let mut writer = Writer { base: state.base };
        // `Writer` never fails, so an error can only come from a `Display`
        // implementation. The text written so far stays sent.
        let _ = fmt::write(&mut writer, args);
    }

    /// Writes formatted text for a panic report. Like
    /// [`write_fmt`](Self::write_fmt), but takes the lock even if the code
    /// that panicked holds it (see [`crate::panic`]).
    pub fn write_fmt_in_panic(&self, token: &mut PanicToken, args: fmt::Arguments<'_>) {
        let state = self.state.lock_in_panic(token);
        if !state.ready {
            return;
        }
        let mut writer = Writer { base: state.base };
        let _ = fmt::write(&mut writer, args);
    }
}

/// Writes to a UART whose lock the caller holds.
struct Writer {
    base: u16,
}

impl fmt::Write for Writer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                send(self.base, b'\r');
            }
            send(self.base, byte);
        }
        Ok(())
    }
}

/// Sends one byte. The caller must hold the lock of the UART at `base`, and
/// `init` must have succeeded for it.
fn send(base: u16, byte: u8) {
    // SAFETY: As in `Serial::init`, the ports belong to this UART and the
    // caller holds its lock. Reading the line status and writing the data
    // register only send the byte. They do not touch memory.
    unsafe {
        while port::read_u8(base + LINE_STATUS) & TRANSMIT_EMPTY == 0 {
            core::hint::spin_loop();
        }
        port::write_u8(base + DATA, byte);
    }
}
