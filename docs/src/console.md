# Framebuffer console

This chapter describes how Ferux shows text on the screen.

## The framebuffer

Under UEFI there is no text mode. Limine sets up a graphics mode and passes the kernel a *framebuffer*: memory that holds the color of every pixel on the screen. Writing to that memory changes the picture.

The kernel asks for it with the framebuffer request in `ferux-core/src/boot.rs`. Limine reports, for each framebuffer:

| Field | Meaning |
|---|---|
| Address | Where the pixel memory starts |
| Width, height | The size of the screen in pixels |
| Pitch | The number of bytes from the start of one pixel row to the start of the next. It can be more than the width times the pixel size. |
| Bits per pixel | The size of one pixel |
| Memory model and masks | Where the red, green and blue bits are in a pixel |

`boot::take_framebuffer` checks these values and hands out the first framebuffer as a byte slice and its format. It hands it out only once, so its owner is the only code that can reach the pixel memory. This makes it sound to give out a mutable slice. The console turns the slice into a `framebuffer::Pixels`, which changes the pixels through shared references, with atomic access to each byte. All of the console is safe code. A [panic report](panics.md#exceptions-in-the-middle-of-a-change) needs that.

Ferux draws on framebuffers with the RGB memory model, 8 to 32 bits per pixel in whole bytes, and channels of 1 to 8 bits. If the framebuffer has another format, or there is none, the log goes to the serial port only.

## The console

The console in `kernel/src/console.rs` divides the screen into cells of 8 by 16 pixels, one character each. On a 1280 by 800 screen, that is 160 columns and 50 rows.

- Text goes from left to right and from top to bottom, starting in the top left cell.
- `\n` starts a new line, and `\r` goes back to the start of the line.
- A line that is longer than the screen continues on the next row.
- When the text reaches the bottom, all rows move up by one, and the last row starts empty.
- Pixels at the right and bottom edges that do not fill a whole cell stay black.

The text is light gray on black. [Panic reports](panics.md) are red. Writing a character changes only its own cell. Scrolling copies the pixel rows up in one move.

This copy reads almost the whole framebuffer. The framebuffer is mapped as *write-combining* memory: writes are collected and sent together, but reads do not use the cache, so they can be slow on real hardware. Interrupts are off during the copy, because the log holds the console lock. Timer ticks can be [lost](interrupts.md#lost-ticks) in that time.

## The font

The font is [Spleen](https://github.com/fcambus/spleen) 8x16, version 2.3.0, by Frederic Cambus, under the BSD 2-Clause license. `kernel/src/font.rs` holds its glyphs for the printable ASCII characters, from space to `~`. Each glyph is 16 bytes, one per pixel row, and a set bit is a pixel in the text color. Characters outside that range show as `?`.

The glyphs were converted from `spleen-8x16.bdf` of the 2.3.0 release without changes. The file records the checksum of the source and the full license text, and `NOTICE` credits the font.

## The log on the screen

The log writes every line to the serial port and to the console. A boot in QEMU reports the screen like this:

```text
[INFO ] Screen: 1280x800 pixels, 32 bits per pixel, 160x50 text console
```

If one of the two outputs is missing, the log says so on the other one and continues.
