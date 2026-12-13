//! The timer tick, from channel 0 of the legacy PIT.
//!
//! The programmable interval timer (PIT) counts down from a *divisor* at a
//! fixed input clock of 3579545 / 3 Hz, about 1.193182 MHz, and raises PIC
//! line 0 each time it reaches zero. [`init`] sets the divisor for 100 ticks
//! per second. The divisor must be a whole number, so the real rate is about
//! 99.998 Hz. [`uptime`] uses the real tick length, so it does not drift.
//!
//! Each tick adds one to the counter that [`ticks`] returns, then runs the
//! function given to [`init`], if any. It runs in the interrupt handler,
//! with interrupts off.

#[cfg(target_os = "none")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::sync::SpinLock;
#[cfg(target_os = "none")]
use crate::{pic, port};

/// The number of ticks per second that Ferux asks for.
pub const REQUESTED_HZ: u64 = 100;

/// The PIT input clock is `INPUT_NUMERATOR / INPUT_DENOMINATOR` Hz, a third
/// of the NTSC color carrier frequency.
const INPUT_NUMERATOR: u64 = 3_579_545;
const INPUT_DENOMINATOR: u64 = 3;

/// The divisor nearest to [`REQUESTED_HZ`].
const DIVISOR: u64 =
    (INPUT_NUMERATOR + INPUT_DENOMINATOR * REQUESTED_HZ / 2) / (INPUT_DENOMINATOR * REQUESTED_HZ);

// The PIT takes a 16-bit divisor.
const _: () = assert!(DIVISOR > 1 && DIVISOR <= 0xffff);

/// The command port of the PIT, and the data port of channel 0.
#[cfg(target_os = "none")]
const COMMAND: u16 = 0x43;
#[cfg(target_os = "none")]
const CHANNEL_0: u16 = 0x40;
/// The command for channel 0 (bits 7-6: 00), low byte then high byte of the
/// divisor (bits 5-4: 11), mode 2, the rate generator (bits 3-1: 010), and
/// a binary count (bit 0: 0).
#[cfg(target_os = "none")]
const CHANNEL_0_RATE_GENERATOR: u8 = 0x34;

/// The ticks since [`init`].
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Set by the first call to [`init`].
#[cfg(target_os = "none")]
static STARTED: AtomicBool = AtomicBool::new(false);

/// Set once the PIT runs.
#[cfg(target_os = "none")]
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The function that runs on every tick.
static ON_TICK: SpinLock<Option<fn()>> = SpinLock::new(None);

/// Why [`init`] did not start the timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// [`init`] was called before. The timer starts only once.
    AlreadyStarted,
    /// The PIC could not be routed to the CPU core.
    Route(crate::apic::Error),
}

/// Starts the timer: moves the PIC lines to vectors 32 to 47, masks all of
/// them except the timer line, routes the PIC to this CPU core through the
/// local APIC, and starts the PIT at about 100 Hz. Call it once, at boot,
/// after the IDT is loaded.
///
/// `on_tick` runs on every tick, with interrupts off. If it waits for a
/// lock that the interrupted code holds, the CPU core hangs. Locks turn
/// interrupts off, so this cannot happen with a [`SpinLock`].
///
/// Interrupts stay off. Turn them on with
/// [`crate::cpu::enable_interrupts`].
#[cfg(target_os = "none")]
pub fn init(on_tick: Option<fn()>) -> Result<(), Error> {
    if STARTED.swap(true, Ordering::AcqRel) {
        return Err(Error::AlreadyStarted);
    }
    crate::cpu::without_interrupts(|| {
        *ON_TICK.lock() = on_tick;
        pic::init();
        crate::apic::route_legacy_interrupts().map_err(Error::Route)?;
        let [low, high] = (DIVISOR as u16).to_le_bytes();
        // SAFETY: Only this function uses the PIT ports, and it runs once.
        // The writes only set the PIT's mode and divisor. The PIT has no
        // access to memory.
        unsafe {
            port::write_u8(COMMAND, CHANNEL_0_RATE_GENERATOR);
            port::write_u8(CHANNEL_0, low);
            port::write_u8(CHANNEL_0, high);
        }
        RUNNING.store(true, Ordering::Release);
        Ok(())
    })
}

/// Whether [`init`] has started the timer.
#[cfg(target_os = "none")]
pub fn is_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// Counts a tick and runs the tick function. Only the interrupt handler for
/// the timer line calls it.
pub(crate) fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    // Copy the function out, so the lock is not held while it runs.
    let on_tick = *ON_TICK.lock();
    if let Some(on_tick) = on_tick {
        on_tick();
    }
}

/// The number of ticks since the timer started.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// The time since the timer started, from the ticks and the real tick
/// length.
pub fn uptime() -> Duration {
    uptime_after(ticks())
}

/// The time that `ticks` ticks take: `ticks * DIVISOR` input clock cycles.
fn uptime_after(ticks: u64) -> Duration {
    let nanos = u128::from(ticks) * u128::from(DIVISOR * INPUT_DENOMINATOR) * 1_000_000_000
        / u128::from(INPUT_NUMERATOR);
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}

/// The real tick rate, in thousandths of a hertz: 99998 for about
/// 99.998 Hz.
pub const fn frequency_millihertz() -> u64 {
    INPUT_NUMERATOR * 1000 / (INPUT_DENOMINATOR * DIVISOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divisor_is_the_nearest_for_100_hz() {
        assert_eq!(DIVISOR, 11932);
        assert_eq!(frequency_millihertz(), 99_998);
    }

    #[test]
    fn uptime_uses_the_real_tick_length() {
        assert_eq!(uptime_after(0), Duration::ZERO);
        // 100 ticks take 100 * 11932 * 3 / 3579545 seconds.
        assert_eq!(uptime_after(100), Duration::from_nanos(1_000_015_365));
        // After this many ticks the length is a whole number of seconds.
        assert_eq!(uptime_after(INPUT_NUMERATOR), Duration::from_secs(35_796));
    }

    #[test]
    fn uptime_does_not_overflow() {
        let _ = uptime_after(u64::MAX);
    }
}
