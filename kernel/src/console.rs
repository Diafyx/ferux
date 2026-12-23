//! A text console on the framebuffer.
//!
//! The console splits the screen into a grid of character cells, one glyph
//! of the font each, and writes text into it from left to right and top to
//! bottom. A line that is too long continues on the next row. When the cursor
//! passes the last row, all rows move up by one and the last row starts empty.
//!
//! All methods take a shared reference, so a panic report can write to the
//! console while the code that panicked still has references to it. A CPU
//! exception can even stop that code in the middle of a method, so everything
//! that changes is atomic (see [`PanicLock`](ferux_core::sync::PanicLock)).
//! The report may then start in the wrong cell, but it is still written.

use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use ferux_core::framebuffer::{Format, Pixels};

use crate::font;

/// A color with 8 bits each for red, green and blue.
pub type Color = (u8, u8, u8);

/// The normal text color: light gray.
pub const GRAY: Color = (0xcc, 0xcc, 0xcc);

/// The text color for errors: red.
pub const RED: Color = (0xff, 0x55, 0x55);

/// The background color: black.
const BACKGROUND: Color = (0x00, 0x00, 0x00);

/// A text console that draws into a framebuffer.
pub struct Console<'a> {
    pixels: Pixels<'a>,
    format: Format,
    columns: usize,
    rows: usize,
    /// The cell where the next character goes. `column` is equal to
    /// `columns` after a full line, until the next character wraps it.
    column: AtomicUsize,
    row: AtomicUsize,
    /// The pixel values of the text and of the background.
    foreground: AtomicU32,
    background: u32,
}

impl<'a> Console<'a> {
    /// Creates a console that uses all of `buffer`, clears the screen, and
    /// puts the cursor in the top left cell. `buffer` must be at least
    /// `format.buffer_len()` bytes long.
    ///
    /// # Panics
    ///
    /// Panics if `buffer` is too short for `format`.
    pub fn new(buffer: &'a mut [u8], format: Format) -> Self {
        assert!(buffer.len() >= format.buffer_len());
        let console = Self {
            pixels: Pixels::new(buffer),
            format,
            columns: format.width() / font::WIDTH,
            rows: format.height() / font::HEIGHT,
            column: AtomicUsize::new(0),
            row: AtomicUsize::new(0),
            foreground: AtomicU32::new(pixel(&format, GRAY)),
            background: pixel(&format, BACKGROUND),
        };
        console.clear_pixel_rows(0, format.height());
        console
    }

    /// The number of characters in one row of text.
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// The number of rows of text.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Sets the color of the text written from now on. The default is
    /// [`GRAY`].
    pub fn set_color(&self, color: Color) {
        let foreground = pixel(&self.format, color);
        self.foreground.store(foreground, Ordering::Relaxed);
    }

    /// Writes one character. `'\n'` starts a new line and `'\r'` returns to
    /// the start of the line. Characters that the font does not have show as
    /// `?`.
    pub fn write_char(&self, c: char) {
        if self.columns == 0 || self.rows == 0 {
            // The screen is smaller than one character.
            return;
        }
        match c {
            '\n' => self.new_line(),
            '\r' => self.column.store(0, Ordering::Relaxed),
            _ => {
                if self.column.load(Ordering::Relaxed) == self.columns {
                    self.new_line();
                }
                let column = self.column.load(Ordering::Relaxed);
                self.draw_glyph(font::glyph(c));
                self.column.store(column + 1, Ordering::Relaxed);
            }
        }
    }

    fn new_line(&self) {
        self.column.store(0, Ordering::Relaxed);
        let next = self.row.load(Ordering::Relaxed) + 1;
        if next < self.rows {
            self.row.store(next, Ordering::Relaxed);
        } else {
            self.scroll();
        }
    }

    /// Moves every row of text up by one and clears the last row.
    fn scroll(&self) {
        let row_bytes = self.format.pitch() * font::HEIGHT;
        let text_bytes = row_bytes * self.rows;
        self.pixels.copy_down(row_bytes..text_bytes, 0);
        let last_row = (self.rows - 1) * font::HEIGHT;
        self.clear_pixel_rows(last_row, last_row + font::HEIGHT);
    }

    fn draw_glyph(&self, glyph: &[u8; font::HEIGHT]) {
        let x = self.column.load(Ordering::Relaxed) * font::WIDTH;
        let y = self.row.load(Ordering::Relaxed) * font::HEIGHT;
        let foreground = self.foreground.load(Ordering::Relaxed);
        for (dy, bits) in glyph.iter().enumerate() {
            for dx in 0..font::WIDTH {
                let set = bits & (0x80 >> dx) != 0;
                let color = if set { foreground } else { self.background };
                self.put_pixel(x + dx, y + dy, color);
            }
        }
    }

    /// Fills the pixel rows from `start` up to, but not including, `end` with
    /// the background color.
    fn clear_pixel_rows(&self, start: usize, end: usize) {
        for y in start..end {
            for x in 0..self.format.width() {
                self.put_pixel(x, y, self.background);
            }
        }
    }

    fn put_pixel(&self, x: usize, y: usize, value: u32) {
        let size = self.format.bytes_per_pixel();
        let start = y * self.format.pitch() + x * size;
        // The lowest byte of a pixel value comes first in memory.
        self.pixels.write(start, &value.to_le_bytes()[..size]);
    }
}

/// Returns the pixel value for `color`.
fn pixel(format: &Format, (red, green, blue): Color) -> u32 {
    format.color(red, green, blue)
}

impl fmt::Write for &Console<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for c in text.chars() {
            // Not `self.write_char(c)`. Inside this `impl`, that would call
            // the `write_char` of `fmt::Write`, which calls this function.
            Console::write_char(self, c);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferux_core::framebuffer::Channel;

    /// A screen with 4 bytes per pixel, blue in the lowest byte.
    fn pixels(width: usize, height: usize, pitch: usize) -> Format {
        let red = Channel { size: 8, shift: 16 };
        let green = Channel { size: 8, shift: 8 };
        let blue = Channel { size: 8, shift: 0 };
        Format::new(width, height, pitch, 32, red, green, blue).unwrap()
    }

    /// A screen of `columns` x `rows` characters, with 8 unused bytes at the
    /// end of every pixel row.
    fn format(columns: usize, rows: usize) -> Format {
        let width = columns * font::WIDTH;
        pixels(width, rows * font::HEIGHT, width * 4 + 8)
    }

    fn buffer(format: Format) -> Vec<u8> {
        vec![0xff; format.buffer_len()]
    }

    /// Reads the screen back as text: the character whose glyph matches each
    /// cell, or `'#'` if none does.
    fn screen_text(buffer: &[u8], format: Format) -> Vec<String> {
        let cell = |column: usize, row: usize| {
            let mut glyph = [0u8; font::HEIGHT];
            for (dy, bits) in glyph.iter_mut().enumerate() {
                for dx in 0..font::WIDTH {
                    let start = (row * font::HEIGHT + dy) * format.pitch()
                        + (column * font::WIDTH + dx) * 4;
                    if buffer[start..start + 4] == [0xcc, 0xcc, 0xcc, 0x00] {
                        *bits |= 0x80 >> dx;
                    }
                }
            }
            (' '..='~')
                .find(|&c| *font::glyph(c) == glyph)
                .unwrap_or('#')
        };
        (0..format.height() / font::HEIGHT)
            .map(|row| {
                (0..format.width() / font::WIDTH)
                    .map(|column| cell(column, row))
                    .collect()
            })
            .collect()
    }

    fn write(columns: usize, rows: usize, text: &str) -> Vec<String> {
        let format = format(columns, rows);
        let mut buffer = buffer(format);
        let console = Console::new(&mut buffer, format);
        fmt::Write::write_str(&mut &console, text).unwrap();
        screen_text(&buffer, format)
    }

    #[test]
    fn new_console_clears_the_screen() {
        assert_eq!(write(3, 2, ""), ["   ", "   "]);
    }

    #[test]
    fn new_console_leaves_the_pitch_padding_alone() {
        let format = format(2, 1);
        let mut buffer = buffer(format);
        Console::new(&mut buffer, format);
        let row_end = format.width() * 4;
        assert!(buffer[row_end..format.pitch()].iter().all(|&b| b == 0xff));
    }

    #[test]
    fn writes_text_and_new_lines() {
        assert_eq!(write(4, 3, "ab\ncd"), ["ab  ", "cd  ", "    "]);
    }

    #[test]
    fn carriage_return_goes_back_to_the_line_start() {
        assert_eq!(write(4, 1, "abc\rx"), ["xbc "]);
    }

    #[test]
    fn long_lines_wrap() {
        assert_eq!(write(3, 3, "abcdefg"), ["abc", "def", "g  "]);
    }

    #[test]
    fn a_full_line_then_a_new_line_adds_no_empty_row() {
        assert_eq!(write(3, 3, "abc\nd"), ["abc", "d  ", "   "]);
    }

    #[test]
    fn scrolls_at_the_bottom() {
        assert_eq!(write(2, 2, "a\nb\nc\nd"), ["c ", "d "]);
    }

    /// Writes a line of its own to the console when it is formatted. A panic
    /// report does the same if the panic happens while a log line is
    /// formatted.
    struct WritesInside<'a>(&'a Console<'a>);

    impl fmt::Display for WritesInside<'_> {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut console = self.0;
            fmt::Write::write_str(&mut console, "\ncd")
        }
    }

    #[test]
    fn can_be_written_while_another_write_is_not_finished() {
        let format = format(3, 2);
        let mut buffer = buffer(format);
        let console = Console::new(&mut buffer, format);
        let inner = WritesInside(&console);
        fmt::Write::write_fmt(&mut &console, format_args!("ab{inner}e")).unwrap();
        assert_eq!(screen_text(&buffer, format), ["ab ", "cde"]);
    }

    #[test]
    fn can_be_written_after_a_change_that_stopped_in_the_middle() {
        // The row and the column are stored one after the other, so a panic
        // report can find any pair of them.
        let format = format(3, 2);
        for row in 0..2 {
            for column in 0..=3 {
                let mut buffer = buffer(format);
                let console = Console::new(&mut buffer, format);
                console.row.store(row, Ordering::Relaxed);
                console.column.store(column, Ordering::Relaxed);
                fmt::Write::write_str(&mut &console, "\nab").unwrap();
                let text = screen_text(&buffer, format);
                assert_eq!(text[1], "ab ", "from row {row}, column {column}");
            }
        }
    }

    #[test]
    fn set_color_changes_the_color_of_new_text() {
        let format = format(2, 1);
        let mut buffer = buffer(format);
        let console = Console::new(&mut buffer, format);
        console.write_char('#');
        console.set_color(RED);
        console.write_char('#');
        let row = 8 * format.pitch();
        let pixels: Vec<[u8; 4]> = buffer[row..row + 16 * 4]
            .chunks(4)
            .map(|pixel| pixel.try_into().unwrap())
            .collect();
        // Pixel row 8 of `#` has set pixels.
        let gray = [0xcc, 0xcc, 0xcc, 0x00];
        let red = [0x55, 0x55, 0xff, 0x00];
        assert!(pixels[..8].contains(&gray) && !pixels[..8].contains(&red));
        assert!(pixels[8..].contains(&red) && !pixels[8..].contains(&gray));
    }

    #[test]
    fn unknown_characters_show_as_a_question_mark() {
        assert_eq!(write(3, 1, "\té"), ["?? "]);
    }

    #[test]
    fn partial_cells_at_the_edges_are_not_used() {
        // 2.5 characters wide and 1.5 rows high.
        let format = pixels(20, 24, 80);
        let mut buffer = buffer(format);
        let console = Console::new(&mut buffer, format);
        assert_eq!((console.columns(), console.rows()), (2, 1));
        fmt::Write::write_str(&mut &console, "abc").unwrap();
        assert_eq!(screen_text(&buffer, format), ["c "]);
    }

    #[test]
    fn a_screen_smaller_than_one_character_ignores_text() {
        let format = pixels(4, 4, 16);
        let mut buffer = buffer(format);
        let console = Console::new(&mut buffer, format);
        fmt::Write::write_str(&mut &console, "a\nb").unwrap();
        assert!(buffer.iter().all(|&b| b == 0));
    }
}
