//! The framebuffer: the memory that holds the pixels of the screen.
//!
//! The screen is `height` rows of `width` pixels. Row `y` starts `y * pitch`
//! bytes into the buffer, and pixel `x` of that row starts
//! `x * bytes_per_pixel` bytes into the row. A pixel stores its red, green and
//! blue values in the bit fields that [`Format`] describes.
//!
//! [`crate::boot::take_framebuffer`] hands out the framebuffer that Limine set
//! up. [`Pixels`] draws on it through shared references. Neither needs `unsafe`
//! code outside this crate.

use core::arch::asm;
use core::ops::Range;
use core::sync::atomic::{AtomicU8, Ordering};

/// The framebuffer of the screen.
pub struct Framebuffer {
    /// The pixel memory, exactly [`Format::buffer_len`] bytes long.
    pub buffer: &'static mut [u8],
    /// The size and pixel format of the screen.
    pub format: Format,
}

/// Pixel memory that can be changed through shared references.
///
/// The console that owns it is behind a
/// [`PanicLock`](crate::sync::PanicLock). A panic report must be able to draw
/// while the code that panicked still has references to the console, and may
/// be in the middle of drawing. So there is no `&mut` reference to the pixels,
/// and every access to them is atomic for each byte.
pub struct Pixels<'a> {
    bytes: &'a [AtomicU8],
}

impl<'a> Pixels<'a> {
    /// Takes over `buffer` as pixel memory.
    pub fn new(buffer: &'a mut [u8]) -> Self {
        Self {
            bytes: AtomicU8::from_mut_slice(buffer),
        }
    }

    /// Copies `bytes` into the memory, starting at byte `offset`.
    ///
    /// # Panics
    ///
    /// Panics if the bytes do not fit in the memory.
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        assert!(
            offset <= self.bytes.len() && bytes.len() <= self.bytes.len() - offset,
            "write outside the pixel memory"
        );
        for (i, &byte) in bytes.iter().enumerate() {
            self.bytes[offset + i].store(byte, Ordering::Relaxed);
        }
    }

    /// Copies the bytes in the range `from` to the bytes that start at `to`,
    /// which must not be after the start of `from`. The two parts may overlap.
    ///
    /// # Panics
    ///
    /// Panics if `from` is not inside the memory, or if `to` is after the
    /// start of `from`.
    pub fn copy_down(&self, from: Range<usize>, to: usize) {
        assert!(
            from.start <= from.end && from.end <= self.bytes.len(),
            "copy from outside the pixel memory"
        );
        assert!(to <= from.start, "copy to a higher address");
        let count = from.end - from.start;
        if cfg!(miri) {
            // Miri cannot run `asm!`. This loop does the same, but it is far
            // too slow for a whole screen.
            for i in 0..count {
                let byte = self.bytes[from.start + i].load(Ordering::Relaxed);
                self.bytes[to + i].store(byte, Ordering::Relaxed);
            }
            return;
        }
        let start = self.bytes.as_ptr().cast::<u8>().cast_mut();
        // SAFETY: The checks keep both parts inside the memory, which `new`
        // borrowed for `'a`, and which may be changed through a shared
        // reference because it consists of `AtomicU8`. The direction flag is
        // clear at the start of every `asm!` block, so the copy goes from low
        // to high addresses. With `to` not after `from.start`, it never
        // overwrites a byte before it has read it. The CPU never splits the
        // access to one byte, so this is the same as a loop of relaxed atomic
        // loads and stores, and cannot cause a data race. The instructions
        // change no flags and do not use the stack.
        unsafe {
            asm!(
                "rep movsq",
                "mov ecx, {rest:e}",
                "rep movsb",
                rest = in(reg) count % 8,
                inout("rcx") count / 8 => _,
                inout("rsi") start.add(from.start) => _,
                inout("rdi") start.add(to) => _,
                options(nostack, preserves_flags),
            );
        }
    }
}

/// The size and pixel format of a framebuffer. [`Format::new`] checks the
/// values, so every `Format` describes a screen that Ferux can draw on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    width: usize,
    height: usize,
    pitch: usize,
    bytes_per_pixel: usize,
    red: Channel,
    green: Channel,
    blue: Channel,
}

/// Where one color channel lies in a pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    /// The number of bits.
    pub size: u8,
    /// The position of the lowest bit.
    pub shift: u8,
}

impl Format {
    /// Returns the format, or `None` if Ferux cannot draw on it.
    ///
    /// Ferux draws on pixels of 8 to 32 bits in whole bytes, with each
    /// channel 1 to 8 bits wide and inside the pixel. The width and height
    /// must not be 0, a row must fit in `pitch` bytes, and the buffer length,
    /// `pitch * height`, must be at most `isize::MAX`, the largest size of a
    /// Rust slice.
    pub fn new(
        width: usize,
        height: usize,
        pitch: usize,
        bits_per_pixel: u16,
        red: Channel,
        green: Channel,
        blue: Channel,
    ) -> Option<Self> {
        if !bits_per_pixel.is_multiple_of(8) || !(8..=32).contains(&bits_per_pixel) {
            return None;
        }
        let bytes_per_pixel = usize::from(bits_per_pixel / 8);
        let row_length = width.checked_mul(bytes_per_pixel)?;
        let buffer_len = pitch.checked_mul(height)?;
        let channels_fit = [red, green, blue].iter().all(|channel| {
            (1..=8).contains(&channel.size)
                && u16::from(channel.shift) + u16::from(channel.size) <= bits_per_pixel
        });
        if width == 0
            || height == 0
            || pitch < row_length
            || buffer_len > isize::MAX as usize
            || !channels_fit
        {
            return None;
        }
        Some(Self {
            width,
            height,
            pitch,
            bytes_per_pixel,
            red,
            green,
            blue,
        })
    }

    /// The width in pixels.
    pub fn width(&self) -> usize {
        self.width
    }

    /// The height in pixels.
    pub fn height(&self) -> usize {
        self.height
    }

    /// The number of bytes from the start of one row to the start of the
    /// next. It can be more than `width * bytes_per_pixel`.
    pub fn pitch(&self) -> usize {
        self.pitch
    }

    /// The number of bytes in one pixel, from 1 to 4.
    pub fn bytes_per_pixel(&self) -> usize {
        self.bytes_per_pixel
    }

    /// The length of the pixel memory in bytes: `pitch * height`.
    pub fn buffer_len(&self) -> usize {
        // `new` checked that this does not overflow.
        self.pitch * self.height
    }

    /// Returns the pixel value for a color with 8 bits for each channel.
    /// Channels with fewer bits keep the highest bits of the value.
    pub fn color(&self, red: u8, green: u8, blue: u8) -> u32 {
        [(self.red, red), (self.green, green), (self.blue, blue)]
            .iter()
            .fold(0, |pixel, &(channel, value)| {
                pixel | (u32::from(value) >> (8 - channel.size)) << channel.shift
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const RED: Channel = Channel { size: 8, shift: 16 };
    const GREEN: Channel = Channel { size: 8, shift: 8 };
    const BLUE: Channel = Channel { size: 8, shift: 0 };

    #[test]
    fn pixels_can_be_changed_through_several_references() {
        let mut buffer = [0; 6];
        let pixels = Pixels::new(&mut buffer);
        let (first, second) = (&pixels, &pixels);
        first.write(0, &[1, 2, 3, 4]);
        second.write(5, &[9]);
        first.write(6, &[]);
        // The two parts overlap.
        first.copy_down(1..4, 0);
        assert_eq!(buffer, [2, 3, 4, 4, 0, 9]);
    }

    #[test]
    fn pixels_copy_every_length_and_distance() {
        // The copy moves 8 bytes at a time, then the rest.
        let old: Vec<u8> = (0..40).collect();
        for count in 0..=20 {
            for distance in 0..=20 {
                let mut buffer = old.clone();
                Pixels::new(&mut buffer).copy_down(distance..distance + count, 0);
                let mut expected = old.clone();
                expected.copy_within(distance..distance + count, 0);
                assert_eq!(buffer, expected, "{count} bytes, {distance} down");
            }
        }
    }

    /// A panic report can draw while the stopped code is in the middle of
    /// drawing. Two threads stand for the two here. Under Miri, this fails if
    /// an access to the pixels is not atomic.
    #[test]
    fn pixels_can_be_changed_by_two_threads_at_once() {
        let mut buffer = [7; 64];
        let pixels = Pixels::new(&mut buffer);
        let draw = || {
            pixels.write(8, &[7; 4]);
            pixels.copy_down(8..64, 0);
        };
        thread::scope(|scope| {
            scope.spawn(draw);
            draw();
        });
        assert_eq!(buffer, [7; 64]);
    }

    #[test]
    #[should_panic(expected = "write outside the pixel memory")]
    fn pixels_refuse_a_write_past_the_end() {
        Pixels::new(&mut [0; 4]).write(3, &[1, 2]);
    }

    #[test]
    #[should_panic(expected = "write outside the pixel memory")]
    fn pixels_refuse_an_offset_that_would_overflow() {
        Pixels::new(&mut [0; 4]).write(usize::MAX, &[1, 2]);
    }

    #[test]
    #[should_panic(expected = "copy from outside the pixel memory")]
    fn pixels_refuse_a_copy_from_past_the_end() {
        Pixels::new(&mut [0; 4]).copy_down(2..5, 0);
    }

    #[test]
    #[should_panic(expected = "copy to a higher address")]
    fn pixels_refuse_a_copy_to_a_higher_address() {
        Pixels::new(&mut [0; 4]).copy_down(0..2, 1);
    }

    #[test]
    fn accepts_a_common_format() {
        // The format of QEMU's display: 32 bits per pixel, blue in the lowest
        // byte.
        let format = Format::new(1280, 800, 5120, 32, RED, GREEN, BLUE).unwrap();
        assert_eq!(format.bytes_per_pixel(), 4);
        assert_eq!(format.buffer_len(), 5120 * 800);
        assert_eq!(format.color(0x12, 0x34, 0x56), 0x0012_3456);
    }

    #[test]
    fn narrow_channels_keep_the_highest_bits() {
        // 16 bits per pixel: 5 bits red, 6 bits green, 5 bits blue.
        let red = Channel { size: 5, shift: 11 };
        let green = Channel { size: 6, shift: 5 };
        let blue = Channel { size: 5, shift: 0 };
        let format = Format::new(1280, 800, 2560, 16, red, green, blue).unwrap();
        assert_eq!(format.color(0xff, 0xff, 0xff), 0xffff);
        assert_eq!(format.color(0x80, 0, 0), 0x8000);
    }

    #[test]
    fn rejects_formats_it_cannot_draw() {
        let new = |width, height, pitch, bits, red| {
            Format::new(width, height, pitch, bits, red, GREEN, BLUE)
        };
        // Pixel sizes that are not whole bytes, or larger than 32 bits.
        assert!(new(1280, 800, 5120, 12, RED).is_none());
        assert!(new(1280, 800, 10240, 64, RED).is_none());
        // An empty screen.
        assert!(new(0, 800, 5120, 32, RED).is_none());
        assert!(new(1280, 0, 5120, 32, RED).is_none());
        // A row that does not fit in the pitch.
        assert!(new(1280, 800, 5116, 32, RED).is_none());
        // A buffer length that overflows, or is too large for a slice.
        assert!(new(1280, 800, usize::MAX, 32, RED).is_none());
        assert!(new(1280, 2, usize::MAX / 2, 32, RED).is_none());
        // Channels that are empty, too wide, or outside the pixel.
        assert!(new(1280, 800, 5120, 32, Channel { size: 0, shift: 16 }).is_none());
        assert!(new(1280, 800, 5120, 32, Channel { size: 9, shift: 16 }).is_none());
        assert!(new(1280, 800, 5120, 32, Channel { size: 8, shift: 25 }).is_none());
    }
}
