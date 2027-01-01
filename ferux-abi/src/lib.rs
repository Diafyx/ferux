//! The interface between programs and the Ferux kernel: the numbers of the system
//! calls and of their errors.
//!
//! The kernel and the programs both use this crate, so they cannot disagree. It has no
//! dependencies.
//!
//! # Making a system call
//!
//! A program puts the number of the call and its arguments into registers, and runs the
//! instruction `int 0x80`. When the program continues, the answer is in two registers.
//!
//! | Register | Before | After |
//! |---|---|---|
//! | RAX | The number of the [`Call`] | 0, or the code of the [`Error`] |
//! | RDI, RSI, RDX, R10, R8, R9 | Arguments 1 to 6 | No change, except for RDX |
//! | RDX | Argument 3 | The result, or 0 after an error |
//! | RCX, R11 | Not used | 0 |
//!
//! All other registers, the flags and the stack keep their values. A call ignores the
//! registers of arguments that it does not have.
//!
//! # No promise before version 1.0
//!
//! Every version of Ferux can change the calls, their numbers and their errors. Programs
//! have to be built again for each version.

#![no_std]
#![forbid(unsafe_code)]

/// The number that a program gives to the instruction `int` for a system call.
pub const VECTOR: u8 = 0x80;

/// The value of RAX after a call without an error.
pub const SUCCESS: u64 = 0;

/// A system call. The value is its number.
///
/// No call has the number 0. So a program that forgets to set RAX gets an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Call {
    /// Ends the program. It does not return.
    ///
    /// Argument 1 is the exit code. 0 means that the program did its work, and the
    /// program decides what other codes mean.
    Exit = 1,
}

impl Call {
    /// Every call, in the order of the numbers.
    pub const ALL: &[Self] = &[Self::Exit];

    /// Returns the number of the call, for RAX.
    pub const fn number(self) -> u64 {
        self as u64
    }

    /// Returns the call with this number, if there is one.
    pub fn from_number(number: u64) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|call| call.number() == number)
    }
}

/// Why a system call failed. The value is its code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Error {
    /// No call has this number.
    UnknownCall = 1,
}

impl Error {
    /// Every error, in the order of the codes.
    pub const ALL: &[Self] = &[Self::UnknownCall];

    /// Returns the code of the error, for RAX. It is never [`SUCCESS`].
    pub const fn code(self) -> u64 {
        self as u64
    }

    /// Returns the error with this code, if there is one.
    pub fn from_code(code: u64) -> Option<Self> {
        Self::ALL.iter().copied().find(|error| error.code() == code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_and_errors_have_fixed_numbers() {
        assert_eq!(VECTOR, 0x80);
        assert_eq!(Call::Exit.number(), 1);
        assert_eq!(Error::UnknownCall.code(), 1);
    }

    #[test]
    fn the_numbers_start_at_1_without_a_gap() {
        for (number, call) in (1..).zip(Call::ALL) {
            assert_eq!(call.number(), number);
            assert_eq!(Call::from_number(number), Some(*call));
        }
        for (code, error) in (1..).zip(Error::ALL) {
            assert_eq!(error.code(), code);
            assert_eq!(Error::from_code(code), Some(*error));
        }
    }

    #[test]
    fn other_numbers_are_nothing() {
        let calls = Call::ALL.len() as u64;
        for number in [0, calls + 1, 1 << 32 | 1, 1 << 63 | 1, u64::MAX] {
            assert_eq!(Call::from_number(number), None);
        }
        assert_eq!(Error::from_code(SUCCESS), None);
        assert_eq!(Error::from_code(Error::ALL.len() as u64 + 1), None);
    }
}
