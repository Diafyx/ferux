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
//! [`user_mode::run`]: ferux_core::cpu::user_mode::run
//! [`Exit::SystemCall`]: ferux_core::cpu::user_mode::Exit::SystemCall

use ferux_abi::{Call, Error, SUCCESS};
use ferux_core::cpu::idt::Registers;
use ferux_core::cpu::user_mode::{SYSTEM_CALL_VECTOR, UserContext};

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

/// Handles the system call that the program with these registers has made.
pub fn handle(context: &mut UserContext) -> Next {
    let result = match Call::from_number(context.registers.rax) {
        Some(Call::Exit) => return Next::End(context.registers.rdi),
        None => Err(Error::UnknownCall),
    };
    answer(&mut context.registers, result);
    Next::Continue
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
            assert_eq!(handle(&mut context), Next::End(code));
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
            assert_eq!(handle(&mut after), Next::Continue);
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

    /// Registers with values that look random but are the same in every run. Small numbers
    /// come often, because only they can be calls.
    #[test]
    fn no_registers_cause_a_panic_or_change_the_rest_of_the_program() {
        let mut state = 0x1234_5678_9abc_def1_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            if state >> 62 == 0 { state % 16 } else { state }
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
            let mut after = before;
            match handle(&mut after) {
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
