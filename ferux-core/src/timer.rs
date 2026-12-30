//! The timer tick, from channel 0 of the legacy PIT.
//!
//! The programmable interval timer (PIT) counts down from a *divisor* at a
//! fixed input clock of 3579545 / 3 Hz, about 1.193182 MHz, and raises PIC
//! line 0 once in each round, when it starts again from the divisor. [`init`]
//! sets the divisor for 100 ticks per second. The divisor must be a whole
//! number, so the real rate is about 99.998 Hz. [`uptime`] uses the real tick
//! length, so the rounding adds no error. It falls behind if ticks are lost,
//! because interrupts were off for too long.
//!
//! Each tick adds one to the counter that [`ticks`] returns, tells the
//! scheduler of [`thread`], which wakes the threads whose sleep is over, and
//! then runs the function given to [`init`], if any. All of this is in the
//! interrupt handler, with interrupts off.

#[cfg(target_os = "none")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::sync::SpinLock;
use crate::thread;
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

/// How long [`wait_for_tick`] waits, in cycles of the time stamp counter. It
/// needs no exact time, only a limit. Counters run at a few GHz. Even at
/// 10 GHz this is 0.2 seconds, or 20 ticks, and at 1 GHz it is 2 seconds.
#[cfg(target_os = "none")]
const TICK_LIMIT_CYCLES: u64 = 2_000_000_000;

/// The most cycles that [`poll`] counts between two looks, about 0.3 ms at
/// 3 GHz. Two looks are normally far closer. A longer gap means that this
/// code did not run: other threads had their turns, or the host paused a
/// virtual machine. In the second case, the virtual timer may have had no time
/// to raise its interrupt either.
#[cfg(any(target_os = "none", test))]
const MAX_GAP_CYCLES: u64 = 1_000_000;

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
/// after the IDT is loaded and [`crate::paging::init`] has switched the page
/// tables.
///
/// `on_tick` runs on every tick, with interrupts off. If it waits for a
/// lock that the interrupted code holds, the CPU core hangs. Locks turn
/// interrupts off, so this cannot happen with a [`SpinLock`]. The function
/// must not use the heap, also not to free memory. An attempt panics.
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

/// Whether [`init`] has started the timer. This does not mean that ticks
/// arrive, see [`wait_for_tick`].
#[cfg(target_os = "none")]
pub fn is_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// Waits for the next tick, to check that ticks arrive. Returns `false` if
/// none comes within a time limit, normally about a second, or if the timer is
/// not started or interrupts are off.
///
/// Some machines accept the setup of the PIT, but it never raises an
/// interrupt. Code that sleeps until a tick would then never wake up, so it
/// must call this first. The time limit comes from the CPU's time stamp
/// counter, which needs no interrupt, and the CPU core does not sleep.
#[cfg(target_os = "none")]
pub fn wait_for_tick() -> bool {
    if !is_running() || !crate::cpu::interrupts_enabled() {
        return false;
    }
    let before = ticks();
    let ticked = || ticks() != before;
    poll(TICK_LIMIT_CYCLES, crate::cpu::time_stamp, ticked)
}

/// Calls `done` until it returns `true`, for up to `limit` cycles of the
/// clock `now`. Returns whether `done` did. A gap between two looks counts as
/// at most [`MAX_GAP_CYCLES`], so a pause of the whole machine does not use up
/// the limit.
#[cfg(any(target_os = "none", test))]
fn poll(limit: u64, now: impl Fn() -> u64, done: impl Fn() -> bool) -> bool {
    let mut last = now();
    let mut waited = 0;
    while !done() {
        if waited >= limit {
            return false;
        }
        core::hint::spin_loop();
        let time = now();
        waited += time.saturating_sub(last).min(MAX_GAP_CYCLES);
        last = time;
    }
    true
}

/// Counts a tick, also in the turn of the running thread, wakes the threads whose
/// sleep is over, and runs the tick function. Only the interrupt handler for the
/// timer line calls it.
pub(crate) fn tick() {
    let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    thread::tick(now);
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
/// length. Lost ticks make it too short.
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

/// How many ticks a thread has to wait for, so that at least `duration` passes. For
/// a very long time, this is the largest number, which is never reached.
///
/// The number is rounded up. One more tick is added, because the wait can start
/// right before a tick. The first one then says nothing about the time that has
/// passed.
#[cfg(any(target_os = "none", test))]
pub(crate) fn ticks_to_wait(duration: Duration) -> u64 {
    // This cannot overflow, also not for the longest duration.
    let ticks = (duration.as_nanos() * u128::from(INPUT_NUMERATOR))
        .div_ceil(u128::from(DIVISOR * INPUT_DENOMINATOR) * 1_000_000_000);
    u64::try_from(ticks).unwrap_or(u64::MAX).saturating_add(1)
}

/// The real tick rate, in thousandths of a hertz: 99998 for about
/// 99.998 Hz.
pub const fn frequency_millihertz() -> u64 {
    INPUT_NUMERATOR * 1000 / (INPUT_DENOMINATOR * DIVISOR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Polls with a clock that moves by 10 on every look. `done` returns
    /// `true` from time `at` on. Returns the result and the time at the end.
    fn poll_until(limit: u64, at: u64) -> (bool, u64) {
        let time = Cell::new(1_000);
        let now = || {
            time.set(time.get() + 10);
            time.get()
        };
        let result = poll(limit, now, || time.get() >= at);
        (result, time.get())
    }

    #[test]
    fn poll_ends_when_the_condition_is_true() {
        assert_eq!(poll_until(100, 1_050), (true, 1_050));
        assert_eq!(poll_until(100, 0), (true, 1_010));
    }

    #[test]
    fn poll_gives_up_at_the_limit() {
        // The clock starts at 1010, so the limit is reached at 1110.
        assert_eq!(poll_until(100, u64::MAX), (false, 1_110));
    }

    #[test]
    fn poll_looks_once_more_at_the_limit() {
        assert_eq!(poll_until(100, 1_110), (true, 1_110));
    }

    #[test]
    fn poll_does_not_give_up_after_a_pause() {
        // The machine stops for a long time after the first look. The
        // condition becomes true a few looks later.
        let looks = Cell::new(0);
        let now = || {
            looks.set(looks.get() + 1);
            if looks.get() == 1 { 0 } else { 1 << 40 }
        };
        assert!(poll(2 * MAX_GAP_CYCLES, now, || looks.get() >= 5));
    }

    #[test]
    fn poll_accepts_a_clock_that_goes_back() {
        let looks = Cell::new(0_u64);
        let now = || {
            looks.set(looks.get() + 1);
            // 100, 200, then from 0 up again.
            match looks.get() {
                look @ ..=2 => look * 100,
                look => (look - 3) * 100,
            }
        };
        assert!(!poll(300, now, || false));
        // One step before the clock went back, and two after it.
        assert_eq!(looks.get(), 5);
    }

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

    /// Durations around the length of a tick and around many ticks, and some others.
    fn durations() -> Vec<Duration> {
        let mut durations = vec![Duration::from_nanos(1), Duration::from_millis(10)];
        for ticks in [1, 2, 3, 99, 100, 12_345, INPUT_NUMERATOR] {
            // Rounded down to a whole nanosecond.
            let length = uptime_after(ticks);
            let step = Duration::from_nanos(1);
            durations.extend([length - step, length, length + step]);
        }
        durations
    }

    #[test]
    fn a_wait_that_starts_right_before_a_tick_is_long_enough() {
        for duration in durations() {
            // Nearly nothing of the first tick is left, so only the others count.
            let whole = ticks_to_wait(duration) - 1;
            assert!(uptime_after(whole) >= duration, "{duration:?}");
        }
    }

    #[test]
    fn a_wait_has_no_more_ticks_than_needed() {
        for duration in durations() {
            let whole = ticks_to_wait(duration) - 1;
            assert!(uptime_after(whole - 1) < duration, "{duration:?}");
        }
    }

    #[test]
    fn the_ticks_of_a_wait_are_rounded_up() {
        // A tick takes 11932 * 3 / 3579545 seconds, about 10.00015 ms.
        let ticks = |nanos| ticks_to_wait(Duration::from_nanos(nanos));
        assert_eq!(ticks(1), 1 + 1);
        assert_eq!(ticks(10_000_000), 1 + 1);
        assert_eq!(ticks(10_000_153), 1 + 1);
        assert_eq!(ticks(10_000_154), 2 + 1);
        assert_eq!(ticks(1_000_000_000), 100 + 1);
        // 35796 seconds are a whole number of ticks.
        let whole = Duration::from_secs(35_796);
        assert_eq!(ticks_to_wait(whole), INPUT_NUMERATOR + 1);
    }

    #[test]
    fn a_wait_for_no_time_ends_at_the_next_tick() {
        assert_eq!(ticks_to_wait(Duration::ZERO), 1);
    }

    #[test]
    fn a_very_long_wait_never_ends() {
        assert_eq!(ticks_to_wait(Duration::MAX), u64::MAX);
        // This still fits.
        let years = Duration::from_secs(1 << 50);
        assert!((1 << 56..1 << 57).contains(&ticks_to_wait(years)));
    }

    #[test]
    fn uptime_does_not_overflow() {
        let _ = uptime_after(u64::MAX);
    }
}
