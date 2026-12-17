//! Translates scan codes from the keyboard into key events, with the US
//! keyboard layout.
//!
//! The keyboard sends one byte when a key goes down, its *scan code* in set
//! 1, and the same byte plus 0x80 when the key comes up. Keys that the first
//! PC keyboard did not have send the byte 0xE0 in front. The bytes come from
//! [`ferux_core::keyboard`].

use core::fmt;

/// The prefix of the keys that were added after the first PC keyboard.
const EXTENDED: u8 = 0xe0;
/// The prefix of the Pause key. Two more bytes follow.
const PAUSE_PREFIX: u8 = 0xe1;
/// Set in the last byte of a scan code when the key comes up.
const RELEASED: u8 = 0x80;

/// The scan codes of the keys that change what other keys mean.
const LEFT_SHIFT: u8 = 0x2a;
const RIGHT_SHIFT: u8 = 0x36;
const CTRL: u8 = 0x1d;
const ALT: u8 = 0x38;

/// A key, named by what is printed on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A key of the main block that types a character. The value is the
    /// character without Shift: `Char('a')`, `Char('1')` or `Char(' ')`.
    Char(char),
    /// A key of the number pad, by its digit or symbol.
    Keypad(char),
    /// F1 to F12.
    F(u8),
    Escape,
    Backspace,
    Tab,
    Enter,
    KeypadEnter,
    LeftShift,
    RightShift,
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftSuper,
    RightSuper,
    Menu,
    CapsLock,
    NumLock,
    ScrollLock,
    PrintScreen,
    Pause,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    /// A key that is not on a US keyboard, such as a media key, by its scan
    /// code. Keys with the prefix 0xE0 have it in the upper byte.
    Unknown(u16),
}

/// What happened to a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The key went down.
    Pressed,
    /// The key is held down, and the keyboard repeats it.
    Repeated,
    /// The key came up.
    Released,
}

/// A change of one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub action: Action,
    /// The printable character that the key types now, with Shift, Caps Lock
    /// and Num Lock applied. `None` for other keys, and while Ctrl or Alt is
    /// held.
    pub character: Option<char>,
    /// Whether a Ctrl key is held.
    pub ctrl: bool,
    /// Whether an Alt key is held.
    pub alt: bool,
}

/// Shows the character, such as `'a'`, or else the key with the Ctrl and Alt
/// keys that are held, such as `Enter`, `F1` or `Ctrl+C`.
impl fmt::Display for KeyEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(character) = self.character {
            return write!(f, "'{character}'");
        }
        if self.ctrl && !matches!(self.key, Key::LeftCtrl | Key::RightCtrl) {
            f.write_str("Ctrl+")?;
        }
        if self.alt && !matches!(self.key, Key::LeftAlt | Key::RightAlt) {
            f.write_str("Alt+")?;
        }
        match self.key {
            Key::Char(' ') => f.write_str("Space"),
            Key::Char(c) => write!(f, "{}", c.to_ascii_uppercase()),
            Key::Keypad(c) => write!(f, "Keypad {c}"),
            Key::F(number) => write!(f, "F{number}"),
            Key::Unknown(code) => write!(f, "unknown (scan code {code:#x})"),
            key => write!(f, "{key:?}"),
        }
    }
}

/// Where the decoder is in a scan code of more than one byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// The next byte starts a scan code.
    Start,
    /// The last byte was [`EXTENDED`].
    Extended,
    /// The scan code of the Pause key, with this many bytes to come.
    Pause(u8),
}

/// Turns the bytes from the keyboard into key events. It remembers which keys
/// are held down, and whether Caps Lock and Num Lock are on.
#[derive(Debug)]
pub struct Decoder {
    state: State,
    /// One bit per scan code for the keys that are down: without the prefix,
    /// and with it.
    held: [u128; 2],
    caps_lock: bool,
    num_lock: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// Creates a decoder with no key held and Caps Lock and Num Lock off, as
    /// after a reset of the keyboard.
    pub const fn new() -> Self {
        Self {
            state: State::Start,
            held: [0; 2],
            caps_lock: false,
            num_lock: false,
        }
    }

    /// Forgets which keys are held. Call it when bytes were lost, because
    /// they may have said that a key came up.
    pub fn release_all(&mut self) {
        self.state = State::Start;
        self.held = [0; 2];
    }

    /// Takes the next byte. Returns an event when the byte completes a scan
    /// code.
    pub fn decode(&mut self, byte: u8) -> Option<KeyEvent> {
        match (self.state, byte) {
            // The keyboard lost track of its keys.
            (State::Start, 0x00 | 0xff) => {
                self.release_all();
                None
            }
            (State::Start, EXTENDED) => {
                self.state = State::Extended;
                None
            }
            (State::Start, PAUSE_PREFIX) => {
                self.state = State::Pause(2);
                None
            }
            (State::Start, _) => self.key_change(byte, false),
            (State::Extended, _) => {
                self.state = State::Start;
                // Some keys add a Shift that nobody pressed, for programs
                // that only know the first PC keyboard.
                if matches!(byte & !RELEASED, LEFT_SHIFT | RIGHT_SHIFT) {
                    return None;
                }
                self.key_change(byte, true)
            }
            (State::Pause(2..), _) => {
                self.state = State::Pause(1);
                None
            }
            (State::Pause(_), _) => {
                self.state = State::Start;
                let action = if byte & RELEASED == 0 {
                    Action::Pressed
                } else {
                    Action::Released
                };
                Some(self.event(Key::Pause, action))
            }
        }
    }

    /// Handles the last byte of a scan code.
    fn key_change(&mut self, byte: u8, extended: bool) -> Option<KeyEvent> {
        let code = byte & !RELEASED;
        let held = &mut self.held[usize::from(extended)];
        let bit = 1 << code;
        let action = if byte & RELEASED != 0 {
            *held &= !bit;
            Action::Released
        } else if *held & bit != 0 {
            Action::Repeated
        } else {
            *held |= bit;
            Action::Pressed
        };
        let key = key(code, extended);
        if action == Action::Pressed {
            match key {
                Key::CapsLock => self.caps_lock = !self.caps_lock,
                Key::NumLock => self.num_lock = !self.num_lock,
                _ => {}
            }
        }
        Some(self.event(key, action))
    }

    fn event(&self, key: Key, action: Action) -> KeyEvent {
        let [plain, extended] = self.held;
        let ctrl = (plain | extended) & (1 << CTRL) != 0;
        let alt = (plain | extended) & (1 << ALT) != 0;
        let shift = plain & (1 << LEFT_SHIFT | 1 << RIGHT_SHIFT) != 0;
        let character = if ctrl || alt {
            None
        } else {
            match key {
                Key::Char(c) if c.is_ascii_lowercase() => Some(if shift != self.caps_lock {
                    c.to_ascii_uppercase()
                } else {
                    c
                }),
                Key::Char(c) if shift => Some(with_shift(c)),
                Key::Char(c) => Some(c),
                Key::Keypad(c @ ('0'..='9' | '.')) => (shift != self.num_lock).then_some(c),
                Key::Keypad(c) => Some(c),
                _ => None,
            }
        };
        KeyEvent {
            key,
            action,
            character,
            ctrl,
            alt,
        }
    }
}

/// The character that a digit or symbol key types with Shift.
fn with_shift(c: char) -> char {
    match c {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        '`' => '~',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        other => other,
    }
}

/// The key with scan code `code`, with or without the prefix 0xE0.
fn key(code: u8, extended: bool) -> Key {
    if extended {
        return match code {
            0x1c => Key::KeypadEnter,
            0x1d => Key::RightCtrl,
            0x35 => Key::Keypad('/'),
            0x37 => Key::PrintScreen,
            0x38 => Key::RightAlt,
            // Pause sends this code while Ctrl is held.
            0x46 => Key::Pause,
            0x47 => Key::Home,
            0x48 => Key::Up,
            0x49 => Key::PageUp,
            0x4b => Key::Left,
            0x4d => Key::Right,
            0x4f => Key::End,
            0x50 => Key::Down,
            0x51 => Key::PageDown,
            0x52 => Key::Insert,
            0x53 => Key::Delete,
            0x5b => Key::LeftSuper,
            0x5c => Key::RightSuper,
            0x5d => Key::Menu,
            _ => Key::Unknown(u16::from(EXTENDED) << 8 | u16::from(code)),
        };
    }
    match code {
        0x01 => Key::Escape,
        0x02..=0x0d => row(b"1234567890-=", code - 0x02),
        0x0e => Key::Backspace,
        0x0f => Key::Tab,
        0x10..=0x1b => row(b"qwertyuiop[]", code - 0x10),
        0x1c => Key::Enter,
        0x1d => Key::LeftCtrl,
        0x1e..=0x29 => row(b"asdfghjkl;'`", code - 0x1e),
        0x2a => Key::LeftShift,
        0x2b..=0x35 => row(b"\\zxcvbnm,./", code - 0x2b),
        0x36 => Key::RightShift,
        0x37 => Key::Keypad('*'),
        0x38 => Key::LeftAlt,
        0x39 => Key::Char(' '),
        0x3a => Key::CapsLock,
        0x3b..=0x44 => Key::F(code - 0x3b + 1),
        0x45 => Key::NumLock,
        0x46 => Key::ScrollLock,
        0x47..=0x53 => Key::Keypad(char::from(b"789-456+1230."[usize::from(code - 0x47)])),
        // Print Screen sends this code while Alt is held.
        0x54 => Key::PrintScreen,
        0x57 => Key::F(11),
        0x58 => Key::F(12),
        _ => Key::Unknown(u16::from(code)),
    }
}

/// The key at `index` in a row of keys that type characters.
fn row(keys: &[u8], index: u8) -> Key {
    Key::Char(char::from(keys[usize::from(index)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes `bytes` and returns the events.
    fn events(decoder: &mut Decoder, bytes: &[u8]) -> Vec<KeyEvent> {
        bytes.iter().filter_map(|&b| decoder.decode(b)).collect()
    }

    /// Decodes `bytes` with a new decoder and returns how the presses are
    /// shown.
    fn presses(bytes: &[u8]) -> Vec<String> {
        events(&mut Decoder::new(), bytes)
            .iter()
            .filter(|event| event.action == Action::Pressed)
            .map(ToString::to_string)
            .collect()
    }

    /// The characters of the main block, pressed one after the other after
    /// `prefix`.
    fn typed(prefix: &[u8]) -> String {
        let mut decoder = Decoder::new();
        events(&mut decoder, prefix);
        (0x02..=0x39)
            // The codes of modifier keys and of the number pad.
            .filter(|code| ![0x1d, 0x2a, 0x36, 0x37, 0x38].contains(code))
            .flat_map(|code| events(&mut decoder, &[code, code | RELEASED]))
            .filter(|event| event.action == Action::Pressed)
            .filter_map(|event| event.character)
            .collect()
    }

    #[test]
    fn main_block_types_the_us_layout() {
        assert_eq!(
            typed(&[]),
            "1234567890-=qwertyuiop[]asdfghjkl;'`\\zxcvbnm,./ "
        );
    }

    #[test]
    fn shift_types_the_upper_characters() {
        let upper = "!@#$%^&*()_+QWERTYUIOP{}ASDFGHJKL:\"~|ZXCVBNM<>? ";
        assert_eq!(typed(&[LEFT_SHIFT]), upper);
        assert_eq!(typed(&[RIGHT_SHIFT]), upper);
    }

    #[test]
    fn caps_lock_only_changes_letters() {
        assert_eq!(
            typed(&[0x3a, 0xba]),
            "1234567890-=QWERTYUIOP[]ASDFGHJKL;'`\\ZXCVBNM,./ "
        );
        // Shift turns the letters back.
        assert_eq!(
            typed(&[0x3a, 0xba, LEFT_SHIFT]),
            "!@#$%^&*()_+qwertyuiop{}asdfghjkl:\"~|zxcvbnm<>? "
        );
        // A second press turns Caps Lock off.
        assert_eq!(typed(&[0x3a, 0xba, 0x3a, 0xba]), typed(&[]));
    }

    #[test]
    fn held_key_repeats_and_caps_lock_changes_once() {
        let mut decoder = Decoder::new();
        let actions: Vec<_> = events(&mut decoder, &[0x1e, 0x1e, 0x9e, 0x1e])
            .iter()
            .map(|event| event.action)
            .collect();
        use Action::{Pressed, Released, Repeated};
        assert_eq!(actions, [Pressed, Repeated, Released, Pressed]);
        assert_eq!(typed(&[0x3a, 0x3a, 0x3a, 0xba]), typed(&[0x3a, 0xba]));
    }

    #[test]
    fn one_shift_still_counts_when_the_other_comes_up() {
        let bytes = [LEFT_SHIFT, RIGHT_SHIFT, LEFT_SHIFT | RELEASED, 0x1e];
        assert_eq!(presses(&bytes), ["LeftShift", "RightShift", "'A'"]);
    }

    #[test]
    fn number_pad_types_digits_with_num_lock() {
        assert_eq!(presses(&[0x47]), ["Keypad 7"]);
        assert_eq!(presses(&[0x45, 0xc5, 0x47]), ["NumLock", "'7'"]);
        assert_eq!(
            presses(&[0x45, 0xc5, LEFT_SHIFT, 0x47]),
            ["NumLock", "LeftShift", "Keypad 7"]
        );
        // The symbols do not depend on Num Lock.
        assert_eq!(
            presses(&[0x37, 0x4a, 0x4e, 0xe0, 0x35, 0xe0, 0x1c]),
            ["'*'", "'-'", "'+'", "'/'", "KeypadEnter"]
        );
    }

    #[test]
    fn extended_keys_are_not_the_number_pad() {
        assert_eq!(
            presses(&[0xe0, 0x48, 0xe0, 0xc8, 0xe0, 0x47, 0xe0, 0x53]),
            ["Up", "Home", "Delete"]
        );
    }

    #[test]
    fn added_shift_is_ignored() {
        // Delete with Num Lock on, then the letter a.
        assert_eq!(
            presses(&[0xe0, 0x2a, 0xe0, 0x53, 0xe0, 0xd3, 0xe0, 0xaa, 0x1e]),
            ["Delete", "'a'"]
        );
    }

    #[test]
    fn print_screen_and_pause() {
        assert_eq!(
            presses(&[0xe0, 0x2a, 0xe0, 0x37, 0xe0, 0xb7, 0xe0, 0xaa]),
            ["PrintScreen"]
        );
        let mut decoder = Decoder::new();
        let pause = events(&mut decoder, &[0xe1, 0x1d, 0x45, 0xe1, 0x9d, 0xc5]);
        assert_eq!(pause.len(), 2);
        assert!(pause.iter().all(|event| event.key == Key::Pause));
        assert_eq!(pause[0].action, Action::Pressed);
        assert_eq!(pause[1].action, Action::Released);
        // Pause contains the codes of Ctrl and Num Lock, which must not count.
        assert!(!decoder.num_lock);
        assert_eq!(decoder.held, [0; 2]);
    }

    #[test]
    fn ctrl_and_alt_are_shown_in_front_of_the_key() {
        assert_eq!(presses(&[CTRL, 0x2e]), ["LeftCtrl", "Ctrl+C"]);
        assert_eq!(
            presses(&[0xe0, CTRL, ALT, 0xe0, 0x53]),
            ["RightCtrl", "Ctrl+LeftAlt", "Ctrl+Alt+Delete"]
        );
        assert_eq!(presses(&[ALT, 0x3e]), ["LeftAlt", "Alt+F4"]);
        assert_eq!(presses(&[CTRL, 0x39]), ["LeftCtrl", "Ctrl+Space"]);
        assert_eq!(presses(&[CTRL, CTRL | RELEASED, 0x2e]), ["LeftCtrl", "'c'"]);
    }

    #[test]
    fn function_keys() {
        assert_eq!(
            presses(&[0x3b, 0x44, 0x57, 0x58]),
            ["F1", "F10", "F11", "F12"]
        );
    }

    #[test]
    fn release_all_forgets_held_keys_but_not_the_locks() {
        let mut decoder = Decoder::new();
        events(&mut decoder, &[0x3a, 0xba, LEFT_SHIFT, 0x1e, EXTENDED]);
        decoder.release_all();
        let event = decoder.decode(0x1e).unwrap();
        assert_eq!(event.action, Action::Pressed);
        assert_eq!(event.character, Some('A'));
    }

    #[test]
    fn unknown_keys_show_their_scan_code() {
        assert_eq!(
            presses(&[0x56, 0xe0, 0x20]),
            ["unknown (scan code 0x56)", "unknown (scan code 0xe020)"]
        );
    }

    // This runs the decoder 262,144 times, which takes far too long under Miri.
    // The decoder is safe code, and the other tests run it under Miri.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn no_bytes_panic_after_any_prefix() {
        for prefix in [&[][..], &[EXTENDED], &[PAUSE_PREFIX], &[PAUSE_PREFIX, 0x1d]] {
            for first in 0..=u8::MAX {
                for second in 0..=u8::MAX {
                    let mut decoder = Decoder::new();
                    events(&mut decoder, prefix);
                    events(&mut decoder, &[first, second]);
                }
            }
        }
    }
}
