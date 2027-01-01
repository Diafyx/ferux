//! The system calls: what the kernel does when a program asks it for something.
//!
//! [`user_mode::run`] returns [`Exit::SystemCall`] when a program makes a call. Then
//! [`handle`] does the work. It reads the number and the arguments from the registers of
//! the program, and puts the answer there. The crate [`ferux_abi`] has the numbers and
//! says which registers are used.
//!
//! This code runs in the thread of the program, like any other kernel code: on the stack
//! of the thread, with the page tables of the kernel, and with interrupts on. So a call
//! may wait, and other threads have their turns.
//!
//! Every value in the registers is from the program, and can be anything. A wrong one is
//! an error for the program, and never a panic.
//!
//! [`handle`] reaches the rest of the kernel only through the trait [`System`]. So the
//! unit tests can call it on the host, with a simple replacement.
//!
//! [`user_mode::run`]: ferux_core::cpu::user_mode::run
//! [`Exit::SystemCall`]: ferux_core::cpu::user_mode::Exit::SystemCall

use core::fmt::{self, Write};
use core::time::Duration;

use ferux_abi::{Call, Error, MAX_TEXT, SUCCESS};
use ferux_core::cpu::idt::Registers;
use ferux_core::cpu::user_mode::{SYSTEM_CALL_VECTOR, UserContext};
#[cfg(target_os = "none")]
use ferux_core::{paging::user_space::UserSpace, thread, timer};

/// The trusted core does not depend on `ferux-abi`, so it has a number of its own.
const _: () = assert!(
    ferux_abi::VECTOR == SYSTEM_CALL_VECTOR,
    "programs and the kernel must use the same vector"
);

/// What happens with a program after a system call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "a program that has ended must not run again"]
pub enum Next {
    /// The program goes on. Its registers have the answer.
    Continue,
    /// The program has ended itself, with this exit code.
    End(u64),
}

/// What the system calls need from the rest of the kernel.
pub trait System {
    /// Fills `buffer` with the memory of the program from `address` on. Returns `false` if
    /// the program has no memory at some of these addresses. Then `buffer` must not be
    /// used.
    fn read_memory(&self, address: u64, buffer: &mut [u8]) -> bool;

    /// Writes one line of a program to the log.
    fn write_line(&mut self, line: Line<'_>);

    /// The time since the timer started.
    fn now(&self) -> Duration;

    /// Lets other threads run for at least `duration`.
    fn sleep(&mut self, duration: Duration);
}

/// The running kernel, for a program in the current thread.
#[cfg(target_os = "none")]
pub struct Kernel<'a> {
    /// The memory of the program.
    pub space: &'a UserSpace,
}

#[cfg(target_os = "none")]
impl System for Kernel<'_> {
    fn read_memory(&self, address: u64, buffer: &mut [u8]) -> bool {
        self.space.read(address, buffer).is_ok()
    }

    fn write_line(&mut self, line: Line<'_>) {
        match thread::current() {
            Some(thread) => crate::info!("Program in thread {thread}: {line}"),
            None => crate::info!("Program: {line}"),
        }
    }

    fn now(&self) -> Duration {
        timer::uptime()
    }

    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// Handles the system call that the program with these registers has made.
///
/// The kernel can wait here, so the caller must not hold a lock.
pub fn handle(context: &mut UserContext, system: &mut impl System) -> Next {
    let Registers { rax, rdi, rsi, .. } = context.registers;
    let result = match Call::from_number(rax) {
        Some(Call::Exit) => return Next::End(rdi),
        Some(Call::ConsoleWrite) => console_write(system, rdi, rsi),
        Some(Call::TimeNow) => Ok(nanoseconds(system.now())),
        Some(Call::SleepUntil) => {
            sleep_until(system, rdi);
            Ok(0)
        }
        None => Err(Error::UnknownCall),
    };
    answer(&mut context.registers, result);
    Next::Continue
}

/// Writes `length` bytes of the program from `address` on to the log.
fn console_write(system: &mut impl System, address: u64, length: u64) -> Result<u64, Error> {
    if length > MAX_TEXT {
        return Err(Error::TextTooLong);
    }
    let mut buffer = [0; MAX_TEXT as usize];
    let text = &mut buffer[..length as usize];
    // The only copy. The program can change its memory as soon as it runs again.
    if !system.read_memory(address, text) {
        return Err(Error::BadAddress);
    }
    if !text.is_empty() {
        // A line break at the end does not start another line.
        let text = text.strip_suffix(b"\n").unwrap_or(text);
        for line in text.split(|&byte| byte == b'\n') {
            system.write_line(Line(line));
        }
    }
    Ok(0)
}

/// Lets other threads run until the time since the start of the timer is at least `time`,
/// in nanoseconds.
fn sleep_until(system: &mut impl System, time: u64) {
    let missing = Duration::from_nanos(time).saturating_sub(system.now());
    if !missing.is_zero() {
        system.sleep(missing);
    }
}

/// `time` in nanoseconds. The number is large enough for more than 500 years.
fn nanoseconds(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// A line of text from a program, without the line break. It can have any bytes.
///
/// Its `Display` code writes `\u{fffd}`, the sign for a wrong character, in place of bytes
/// that are not UTF-8, of control characters, and of characters that change the direction of
/// text. So a program cannot control the terminal that shows the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line<'a>(&'a [u8]);

impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.0.utf8_chunks() {
            for c in chunk.valid().chars() {
                f.write_char(if is_harmless(c) {
                    c
                } else {
                    char::REPLACEMENT_CHARACTER
                })?;
            }
            if !chunk.invalid().is_empty() {
                f.write_char(char::REPLACEMENT_CHARACTER)?;
            }
        }
        Ok(())
    }
}

/// Whether a character only shows something. The others are control characters, such as the
/// one that starts a command for a terminal, and characters that start a new line or change
/// the direction of the text after them.
fn is_harmless(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{61c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Puts the answer to a call into the registers of the program.
///
/// RCX and R11 get a fixed value, although the kernel does not need them. So no program
/// can rely on their old values. The instruction `syscall`, which Ferux could use later,
/// overwrites both.
fn answer(registers: &mut Registers, result: Result<u64, Error>) {
    (registers.rax, registers.rdx) = match result {
        Ok(value) => (SUCCESS, value),
        Err(error) => (error.code(), 0),
    };
    registers.rcx = 0;
    registers.r11 = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the memory of the program is in these tests.
    const MEMORY: u64 = 0x50_0000;

    /// A kernel with a clock that only `sleep` moves.
    #[derive(Default)]
    struct TestSystem {
        memory: Vec<u8>,
        now: Duration,
        lines: Vec<String>,
        sleeps: Vec<Duration>,
    }

    impl TestSystem {
        fn with_memory(memory: &[u8]) -> Self {
            Self {
                memory: memory.to_vec(),
                ..Self::default()
            }
        }
    }

    impl System for TestSystem {
        fn read_memory(&self, address: u64, buffer: &mut [u8]) -> bool {
            let part = address
                .checked_sub(MEMORY)
                .and_then(|start| usize::try_from(start).ok())
                .and_then(|start| self.memory.get(start..)?.get(..buffer.len()));
            if let Some(part) = part {
                buffer.copy_from_slice(part);
            }
            part.is_some() || buffer.is_empty()
        }

        fn write_line(&mut self, line: Line<'_>) {
            self.lines.push(line.to_string());
        }

        fn now(&self) -> Duration {
            self.now
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
            self.now += duration;
        }
    }

    /// Makes a call with up to two arguments, and checks that only the registers of the
    /// answer change. Returns the answer.
    fn call(system: &mut TestSystem, call: Call, arguments: [u64; 2]) -> Result<u64, Error> {
        let mut before = program();
        before.registers.rax = call.number();
        [before.registers.rdi, before.registers.rsi] = arguments;
        let mut after = before;
        assert_eq!(handle(&mut after, system), Next::Continue);
        let Registers { rax, rdx, .. } = after.registers;
        assert_eq!(after, answered(before, rax, rdx));
        match Error::from_code(rax) {
            Some(error) => {
                assert_eq!(rdx, 0);
                Err(error)
            }
            None => {
                assert_eq!(rax, SUCCESS);
                Ok(rdx)
            }
        }
    }

    /// What is in the log after a program has written `text`.
    fn logged(text: &[u8]) -> Vec<String> {
        let mut system = TestSystem::with_memory(text);
        let length = text.len() as u64;
        assert_eq!(
            call(&mut system, Call::ConsoleWrite, [MEMORY, length]),
            Ok(0)
        );
        system.lines
    }

    /// A program with a value of its own in every register.
    fn program() -> UserContext {
        let registers = Registers {
            rax: 0x1111,
            rbx: 0x2222,
            rcx: 0x3333,
            rdx: 0x4444,
            rsi: 0x5555,
            rdi: 0x6666,
            rbp: 0x7777,
            r8: 0x8888,
            r9: 0x9999,
            r10: 0xaaaa,
            r11: 0xbbbb,
            r12: 0xcccc,
            r13: 0xdddd,
            r14: 0xeeee,
            r15: 0xffff,
        };
        UserContext {
            registers,
            rflags: 0x4_0cd7,
            ..UserContext::new(0x40_0002, 0x7fff_ffff_f000)
        }
    }

    /// The program after a call: only the four registers of the answer have changed.
    fn answered(before: UserContext, rax: u64, rdx: u64) -> UserContext {
        UserContext {
            registers: Registers {
                rax,
                rdx,
                rcx: 0,
                r11: 0,
                ..before.registers
            },
            ..before
        }
    }

    #[test]
    fn exit_ends_the_program_with_its_code() {
        for code in [0, 1, 42, 1 << 32, u64::MAX] {
            let mut context = program();
            context.registers.rax = Call::Exit.number();
            context.registers.rdi = code;
            let mut system = TestSystem::default();
            assert_eq!(handle(&mut context, &mut system), Next::End(code));
        }
    }

    #[test]
    fn an_unknown_number_is_an_error_for_the_program() {
        let unknown = Call::ALL.len() as u64 + 1;
        // The last ones are `exit` in the low 32, 16 and 8 bits.
        let numbers = [
            0,
            unknown,
            u64::MAX,
            1 << 63,
            1 << 32 | 1,
            1 << 16 | 1,
            1 << 8 | 1,
        ];
        for number in numbers {
            let mut before = program();
            before.registers.rax = number;
            let mut after = before;
            let mut system = TestSystem::default();
            assert_eq!(handle(&mut after, &mut system), Next::Continue);
            assert_eq!(after, answered(before, Error::UnknownCall.code(), 0));
        }
    }

    #[test]
    fn a_result_has_all_64_bits() {
        for value in [0, 1, 1 << 63, u64::MAX] {
            let before = program();
            let mut after = before;
            answer(&mut after.registers, Ok(value));
            assert_eq!(after, answered(before, SUCCESS, value));
        }
    }

    #[test]
    fn a_text_goes_to_the_log_line_by_line() {
        assert_eq!(logged(b"Hello"), ["Hello"]);
        assert_eq!(logged(b"Hello\n"), ["Hello"]);
        assert_eq!(logged(b"one\n\ntwo\n\n"), ["one", "", "two", ""]);
        assert_eq!(logged(b"\n"), [""]);
        assert_eq!(logged(b""), [""; 0]);
        assert_eq!(logged("Grüße, 世界".as_bytes()), ["Grüße, 世界"]);
    }

    #[test]
    fn a_text_cannot_control_the_terminal() {
        assert_eq!(
            logged(b"a\x1b[2Jb\rc\td\0"),
            ["a\u{fffd}[2Jb\u{fffd}c\u{fffd}d\u{fffd}"]
        );
        for c in [
            '\u{7f}', '\u{85}', '\u{9b}', '\u{61c}', '\u{200e}', '\u{200f}', '\u{2028}',
            '\u{2029}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}',
        ] {
            assert_eq!(logged(c.to_string().as_bytes()), ["\u{fffd}"], "{c:?}");
        }
        for c in [
            ' ', '~', '\u{a0}', '\u{61b}', '\u{2027}', '\u{202f}', '\u{2065}', '\u{206a}',
        ] {
            assert_eq!(logged(c.to_string().as_bytes()), [c.to_string()], "{c:?}");
        }
    }

    #[test]
    fn bytes_that_are_not_utf_8_are_replaced() {
        assert_eq!(logged(b"a\xffb"), ["a\u{fffd}b"]);
        // The first two of three bytes, at the end and before a line break.
        assert_eq!(logged(b"\xe4\xb8"), ["\u{fffd}"]);
        assert_eq!(logged(b"\xe4\xb8\n\x96"), ["\u{fffd}", "\u{fffd}"]);
    }

    #[test]
    fn a_text_has_a_largest_length() {
        let mut system = TestSystem::with_memory(&[b'x'; 2 * MAX_TEXT as usize]);
        let mut write = |address, length| call(&mut system, Call::ConsoleWrite, [address, length]);
        assert_eq!(write(MEMORY, MAX_TEXT), Ok(0));
        for length in [MAX_TEXT + 1, 1 << 32, 1 << 32 | 1, u64::MAX] {
            assert_eq!(
                write(MEMORY, length),
                Err(Error::TextTooLong),
                "{length:#x}"
            );
            assert_eq!(write(0, length), Err(Error::TextTooLong), "{length:#x}");
        }
        assert_eq!(system.lines, ["x".repeat(MAX_TEXT as usize)]);
    }

    #[test]
    fn a_wrong_address_is_an_error_and_writes_nothing() {
        let mut system = TestSystem::with_memory(b"text");
        let mut write = |address, length| call(&mut system, Call::ConsoleWrite, [address, length]);
        for (address, length) in [
            (0, 1),
            (MEMORY - 1, 2),
            (MEMORY, 5),
            (MEMORY + 4, 1),
            (u64::MAX, 2),
        ] {
            assert_eq!(
                write(address, length),
                Err(Error::BadAddress),
                "{address:#x}"
            );
        }
        // No bytes have no address.
        assert_eq!(write(0, 0), Ok(0));
        assert_eq!(write(u64::MAX, 0), Ok(0));
        assert!(system.lines.is_empty());
    }

    #[test]
    fn the_time_is_in_nanoseconds() {
        for (now, expected) in [
            (Duration::ZERO, 0),
            (Duration::new(3, 7), 3_000_000_007),
            (Duration::from_nanos(u64::MAX), u64::MAX),
            (Duration::MAX, u64::MAX),
        ] {
            let mut system = TestSystem {
                now,
                ..TestSystem::default()
            };
            assert_eq!(call(&mut system, Call::TimeNow, [1, 2]), Ok(expected));
        }
    }

    #[test]
    fn a_sleep_lasts_until_the_given_time() {
        let mut system = TestSystem {
            now: Duration::from_nanos(1000),
            ..TestSystem::default()
        };
        for past in [0, 999, 1000] {
            assert_eq!(call(&mut system, Call::SleepUntil, [past, 0]), Ok(0));
        }
        assert!(
            system.sleeps.is_empty(),
            "a time in the past needs no sleep"
        );
        assert_eq!(call(&mut system, Call::SleepUntil, [1001, 0]), Ok(0));
        assert_eq!(call(&mut system, Call::SleepUntil, [u64::MAX, 0]), Ok(0));
        assert_eq!(
            system
                .sleeps
                .iter()
                .map(Duration::as_nanos)
                .collect::<Vec<_>>(),
            [1, u128::from(u64::MAX) - 1001]
        );
    }

    /// Registers with values that look random but are the same in every run. Small numbers
    /// come often, because only they can be calls.
    #[test]
    fn no_registers_cause_a_panic_or_change_the_rest_of_the_program() {
        let mut state = 0x1234_5678_9abc_def1_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            match state >> 62 {
                0 => state % 16,
                1 => MEMORY + state % 4096,
                _ => state,
            }
        };
        let (mut ended, mut continued) = (0, 0);
        for _ in 0..if cfg!(miri) { 2_000 } else { 50_000 } {
            let mut before = program();
            let registers = &mut before.registers;
            for register in [
                &mut registers.rax,
                &mut registers.rdi,
                &mut registers.rsi,
                &mut registers.rdx,
                &mut registers.r10,
                &mut registers.r8,
                &mut registers.r9,
            ] {
                *register = random();
            }
            let mut system = TestSystem::with_memory(&[0xa5; 3000]);
            let mut after = before;
            match handle(&mut after, &mut system) {
                Next::End(code) => {
                    assert_eq!(before.registers.rax, Call::Exit.number());
                    assert_eq!(code, before.registers.rdi);
                    ended += 1;
                }
                Next::Continue => {
                    let Registers { rax, rdx, .. } = after.registers;
                    assert!(rax == SUCCESS || Error::from_code(rax).is_some() && rdx == 0);
                    assert_eq!(after, answered(before, rax, rdx));
                    continued += 1;
                }
            }
        }
        assert!(
            ended > 0 && continued > 0,
            "{ended} ended, {continued} did not"
        );
    }
}
