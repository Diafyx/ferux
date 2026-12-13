//! The framebuffer: the memory that holds the pixels of the screen.
//!
//! The screen is `height` rows of `width` pixels. Row `y` starts `y * pitch`
//! bytes into the buffer, and pixel `x` of that row starts
//! `x * bytes_per_pixel` bytes into the row. A pixel stores its red, green and
//! blue values in the bit fields that [`Format`] describes.
//!
//! [`crate::boot::take_framebuffer`] hands out the framebuffer that Limine set
//! up. Drawing on it needs no `unsafe` code.

/// The framebuffer of the screen.
pub struct Framebuffer {
    /// The pixel memory, exactly [`Format::buffer_len`] bytes long.
    pub buffer: &'static mut [u8],
    /// The size and pixel format of the screen.
    pub format: Format,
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

    const RED: Channel = Channel { size: 8, shift: 16 };
    const GREEN: Channel = Channel { size: 8, shift: 8 };
    const BLUE: Channel = Channel { size: 8, shift: 0 };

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
