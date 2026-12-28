//! The names of threads.

#![forbid(unsafe_code)]

/// The most bytes that a name can have.
const MAX_BYTES: usize = 32;

/// The name of a thread. It holds its own copy of the text, so it needs no
/// memory from the heap, and a panic report can copy it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Name {
    bytes: [u8; MAX_BYTES],
    length: usize,
}

impl Name {
    /// Copies `name`. A name that is too long is cut after the last whole
    /// character that fits.
    #[cfg(any(target_os = "none", test))]
    pub(super) fn new(name: &str) -> Self {
        let length = name.floor_char_boundary(MAX_BYTES);
        let mut bytes = [0; MAX_BYTES];
        bytes[..length].copy_from_slice(&name.as_bytes()[..length]);
        Self { bytes, length }
    }

    pub(super) fn as_str(&self) -> &str {
        // `new` cuts only between characters, so this never fails.
        str::from_utf8(&self.bytes[..self.length]).expect("the name is valid text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_fits_is_kept() {
        let longest = "x".repeat(MAX_BYTES);
        for name in ["", "main", "größer 線程", &longest] {
            assert_eq!(Name::new(name).as_str(), name);
        }
    }

    #[test]
    fn a_long_name_is_cut_after_the_last_whole_character() {
        for (character, kept) in [("x", 32), ("é", 31), ("線", 31), ("🦀", 31)] {
            // The character starts at the last byte that fits.
            let name = format!("{}{character}{character}", "a".repeat(31));
            assert_eq!(Name::new(&name).as_str(), &name[..kept]);
        }
        // One of two bytes fits, two of three, and three of four.
        for (character, start) in [("é", 31), ("線", 30), ("🦀", 29)] {
            let name = "a".repeat(start) + character;
            assert_eq!(Name::new(&name).as_str(), &name[..start]);
        }
    }
}
