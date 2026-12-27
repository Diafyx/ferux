//! The segments of the kernel image, and what the kernel may do in each.
//!
//! The kernel is an ELF file. Its *program headers* list the parts that a
//! loader puts in memory, the segments, with their permissions. The linker
//! puts the headers at the start of the first segment, so they are in memory
//! next to the kernel itself. They are what Limine used to load the kernel.
//!
//! The permissions in the headers are not enough. Constants that hold an
//! address, such as a table of strings, are in a segment that is marked as
//! writable, because the loader writes the final addresses into them. The
//! linker lists this part again, in a header of the kind *RELRO* (read-only
//! after relocation). Limine has finished with it before it starts the kernel,
//! so [`Image`] makes it read-only.

#![forbid(unsafe_code)]

use core::ops::Range;

use super::entry::Access;
use super::{Hex, PAGE_SIZE};

/// The size of the ELF header, which is at the start of the file.
pub(crate) const ELF_HEADER_SIZE: usize = 64;
/// The size of one program header.
pub(super) const PROGRAM_HEADER_SIZE: usize = 56;

/// The kind of a program header for a segment that the loader puts in memory.
pub(super) const PT_LOAD: u32 = 1;
/// The kind of the program header for memory that is read-only after the
/// loader has written the final addresses.
pub(super) const PT_GNU_RELRO: u32 = 0x6474_e552;

/// The offset in the ELF header of the file offset of the program headers.
pub(super) const PROGRAM_HEADERS_FIELD: usize = 32;
/// The offset in a program header of the segment's address.
pub(super) const ADDRESS_FIELD: usize = 16;
/// The offset in a program header of the segment's size in memory.
pub(super) const SIZE_FIELD: usize = 40;

/// Segment flag: the segment holds code.
const EXECUTE_FLAG: u32 = 1;
/// Segment flag: the segment can be written.
const WRITE_FLAG: u32 = 2;

/// The most segments that Ferux accepts. The linker makes 4.
const MAX_SEGMENTS: usize = 8;

/// Why Ferux cannot use the ELF headers of its own image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// There is no header of a 64-bit x86 ELF file at the start of the image.
    NoElfHeader,
    /// The program headers are not in the first page of the image.
    HeadersOutsideFirstPage,
    /// The first segment is missing, or does not start with the ELF header at
    /// the start of the image.
    UnexpectedFirstSegment,
    /// There are more segments than Ferux accepts.
    TooManySegments,
    /// The addresses of a segment make no sense. The value is its address in
    /// the file.
    BadAddress(Hex),
    /// The segment at this address is both writable and executable.
    WritableAndExecutable(Hex),
    /// The segment at this address starts before the end of the one before it,
    /// or in the same page.
    SharedPage(Hex),
    /// The last segment ends at this address, and not at the end of the image.
    UnexpectedEnd(Hex),
    /// The image has no RELRO header, so constants would stay writable.
    NoRelro,
    /// There is more than one RELRO header, or the one that starts at this
    /// address does not cover exactly one writable segment.
    UnexpectedRelro(Hex),
}

/// A part of the image with the same permissions in every page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Segment {
    /// The virtual addresses, as whole pages.
    pub(super) pages: Range<u64>,
    pub(super) access: Access,
}

/// The segments of the kernel image, from the lowest address up. No two share
/// a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Image {
    pub(super) segments: [Option<Segment>; MAX_SEGMENTS],
}

impl Image {
    /// Reads the segments from `headers`, the first bytes of the image, up to
    /// the end of the program headers. `image` is where the image is in
    /// memory.
    pub(super) fn parse(headers: &[u8], image: Range<u64>) -> Result<Self, ImageError> {
        let len = headers_len(headers)?;
        let headers = headers
            .get(..len)
            .ok_or(ImageError::HeadersOutsideFirstPage)?;
        let table = u64_at(headers, PROGRAM_HEADERS_FIELD)
            .and_then(|start| headers.get(start as usize..))
            .ok_or(ImageError::HeadersOutsideFirstPage)?;

        let mut segments = [const { None::<Segment> }; MAX_SEGMENTS];
        let mut end = image.start;
        // What to add to an address in the file to get the one in memory. The
        // first segment sets it, because it starts at the start of the image.
        let mut slide = None;
        let mut relro = None;
        for header in table.as_chunks::<PROGRAM_HEADER_SIZE>().0 {
            let (Some(kind), Some(flags), Some(offset), Some(address), Some(size)) = (
                u32_at(header, 0),
                u32_at(header, 4),
                u64_at(header, 8),
                u64_at(header, ADDRESS_FIELD),
                u64_at(header, SIZE_FIELD),
            ) else {
                unreachable!("every field is inside a program header");
            };
            if kind == PT_GNU_RELRO && relro.replace((address, size)).is_some() {
                return Err(ImageError::UnexpectedRelro(Hex(address)));
            }
            // Limine skips empty segments too.
            if kind != PT_LOAD || size == 0 {
                continue;
            }
            let slide = match slide {
                Some(slide) => slide,
                None if offset == 0 && (address | image.start).is_multiple_of(PAGE_SIZE) => {
                    *slide.insert(image.start.wrapping_sub(address))
                }
                None => return Err(ImageError::UnexpectedFirstSegment),
            };
            let pages = pages(address, size, slide).ok_or(ImageError::BadAddress(Hex(address)))?;
            let access = match (flags & WRITE_FLAG != 0, flags & EXECUTE_FLAG != 0) {
                (true, true) => return Err(ImageError::WritableAndExecutable(Hex(pages.start))),
                (true, false) => Access::Writable,
                (false, true) => Access::Executable,
                (false, false) => Access::ReadOnly,
            };
            if pages.start < end {
                return Err(ImageError::SharedPage(Hex(pages.start)));
            }
            end = pages.end;
            let free = segments.iter_mut().find(|segment| segment.is_none());
            *free.ok_or(ImageError::TooManySegments)? = Some(Segment { pages, access });
        }
        let slide = slide.ok_or(ImageError::UnexpectedFirstSegment)?;
        if image.end.checked_next_multiple_of(PAGE_SIZE) != Some(end) {
            return Err(ImageError::UnexpectedEnd(Hex(end)));
        }

        let (address, size) = relro.ok_or(ImageError::NoRelro)?;
        let relro = pages(address, size, slide).ok_or(ImageError::BadAddress(Hex(address)))?;
        // If the linker puts other data next to these constants one day, part
        // of them would stay writable, or data would become read-only.
        let segment = segments
            .iter_mut()
            .flatten()
            .find(|segment| segment.pages == relro && segment.access == Access::Writable)
            .ok_or(ImageError::UnexpectedRelro(Hex(relro.start)))?;
        segment.access = Access::ReadOnly;
        Ok(Self { segments })
    }

    /// Returns the address of every page of every segment, and what the
    /// kernel may do there.
    pub(super) fn pages(&self) -> impl Iterator<Item = (u64, Access)> {
        self.segments.iter().flatten().flat_map(|segment| {
            segment
                .pages
                .clone()
                .step_by(PAGE_SIZE as usize)
                .map(move |address| (address, segment.access))
        })
    }
}

/// Returns the length of the ELF header and the program headers together,
/// from the ELF header in the first [`ELF_HEADER_SIZE`] bytes of `elf`. It is
/// at most one page.
pub(crate) fn headers_len(elf: &[u8]) -> Result<usize, ImageError> {
    // Byte 4 is 2 for a 64-bit file, and byte 5 is 1 for little-endian
    // numbers. The machine is 62 for x86-64.
    let known = elf.starts_with(b"\x7fELF\x02\x01")
        && u16_at(elf, 18) == Some(62)
        && u16_at(elf, 54) == Some(PROGRAM_HEADER_SIZE as u16);
    let (true, Some(start), Some(count)) =
        (known, u64_at(elf, PROGRAM_HEADERS_FIELD), u16_at(elf, 56))
    else {
        return Err(ImageError::NoElfHeader);
    };
    start
        .checked_add(u64::from(count) * PROGRAM_HEADER_SIZE as u64)
        .filter(|&end| start >= ELF_HEADER_SIZE as u64 && end <= PAGE_SIZE)
        .map(|end| end as usize)
        .ok_or(ImageError::HeadersOutsideFirstPage)
}

/// Returns the pages in memory that hold `size` bytes at `address` in the
/// file, or `None` if there are no such addresses.
fn pages(address: u64, size: u64, slide: u64) -> Option<Range<u64>> {
    let start = address.wrapping_add(slide);
    let end = start.checked_add(size)?;
    Some(start - start % PAGE_SIZE..end.checked_next_multiple_of(PAGE_SIZE)?)
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

pub(super) fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

pub(super) fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{IMAGE, ProgramHeader, elf_headers, release_program_headers};
    use super::*;

    const READ: u32 = 4;
    const WRITE: u32 = READ | WRITE_FLAG;
    const EXECUTE: u32 = READ | EXECUTE_FLAG;

    fn parse(headers: &[ProgramHeader]) -> Result<Image, ImageError> {
        Image::parse(&elf_headers(headers), IMAGE)
    }

    /// The offset of each segment's pages from the start of the image, and
    /// its access.
    fn segments(image: &Image, start: u64) -> Vec<(Range<u64>, Access)> {
        image
            .segments
            .iter()
            .flatten()
            .map(|segment| {
                let pages = &segment.pages;
                (pages.start - start..pages.end - start, segment.access)
            })
            .collect()
    }

    /// The segments of the release kernel. The third one is the RELRO part,
    /// which has the write flag in its program header.
    fn release_segments() -> Vec<(Range<u64>, Access)> {
        vec![
            (0..0x6000, Access::ReadOnly),
            (0x6000..0x1_1000, Access::Executable),
            (0x1_1000..0x1_3000, Access::ReadOnly),
            (0x1_3000..0x3_5000, Access::Writable),
        ]
    }

    #[test]
    fn the_segments_of_a_real_kernel_have_the_right_permissions() {
        let image = parse(&release_program_headers()).unwrap();
        assert_eq!(segments(&image, IMAGE.start), release_segments());
        assert_eq!(image.pages().count(), 0x35);
        assert!(image.pages().is_sorted_by_key(|(page, _)| page));
        assert_eq!(
            image.pages().nth(0x11),
            Some((IMAGE.start + 0x1_1000, Access::ReadOnly))
        );
    }

    #[test]
    fn the_image_can_be_anywhere() {
        // The addresses in the file start at 0 or not, and Limine can put the
        // image at any page.
        for (in_file, start) in [
            (0, 0xffff_ffff_9234_5000),
            (0x20_0000, 0xffff_ffff_8000_0000),
            (0xffff_ffff_8000_0000, 0xffff_ffff_8000_0000),
            (0xffff_ffff_8000_0000, 0xffff_ffff_a000_0000),
        ] {
            let mut headers = release_program_headers();
            for header in &mut headers {
                header.address += in_file;
            }
            let end = start + (IMAGE.end - IMAGE.start);
            let image = Image::parse(&elf_headers(&headers), start..end).unwrap();
            assert_eq!(segments(&image, start), release_segments());
        }
    }

    #[test]
    fn empty_segments_are_skipped() {
        let mut headers = release_program_headers();
        headers.insert(2, ProgramHeader::load(EXECUTE | WRITE, 0x1000, 0x1000, 0));
        assert_eq!(parse(&headers), parse(&release_program_headers()));
    }

    #[test]
    fn a_gap_between_segments_belongs_to_none() {
        let mut headers = release_program_headers();
        headers[2].address = 0x7000;
        headers[2].size = 0xa000;
        let image = parse(&headers).unwrap();
        assert!(image.pages().all(|(page, _)| page != IMAGE.start + 0x6000));
        assert_eq!(image.pages().count(), 0x34);
    }

    #[test]
    fn a_writable_and_executable_segment_is_refused() {
        let mut headers = release_program_headers();
        headers[2].flags = EXECUTE | WRITE;
        let expected = ImageError::WritableAndExecutable(Hex(IMAGE.start + 0x6000));
        assert_eq!(parse(&headers), Err(expected));
    }

    #[test]
    fn segments_that_share_a_page_are_refused() {
        let mut headers = release_program_headers();
        headers[1].size = 0x6001;
        let expected = ImageError::SharedPage(Hex(IMAGE.start + 0x6000));
        assert_eq!(parse(&headers), Err(expected));

        let mut headers = release_program_headers();
        headers.swap(2, 4);
        let expected = ImageError::SharedPage(Hex(IMAGE.start + 0x1_1000));
        assert_eq!(parse(&headers), Err(expected));
    }

    #[test]
    fn an_image_that_does_not_end_with_its_last_segment_is_refused() {
        for size in [0x2_0760, 0x2_1761] {
            let mut headers = release_program_headers();
            headers[4].size = size;
            let end = (IMAGE.start + 0x1_38a0 + size).next_multiple_of(PAGE_SIZE);
            assert_eq!(parse(&headers), Err(ImageError::UnexpectedEnd(Hex(end))));
        }
    }

    #[test]
    fn an_unexpected_first_segment_is_refused() {
        let first = Err(ImageError::UnexpectedFirstSegment);
        let mut headers = release_program_headers();
        headers[1].offset = 0x1000;
        assert_eq!(parse(&headers), first);

        let mut headers = release_program_headers();
        headers[1].address = 8;
        assert_eq!(parse(&headers), first);

        assert_eq!(parse(&[]), first);
        let headers = elf_headers(&release_program_headers());
        assert_eq!(Image::parse(&headers, 1..0x3_5001), first);
    }

    #[test]
    fn too_many_segments_are_refused() {
        let load = |page: u64| ProgramHeader::load(READ, page * 0x1000, page * 0x1000, 0x1000);
        let headers: Vec<_> = (0..=MAX_SEGMENTS as u64).map(load).collect();
        assert_eq!(parse(&headers), Err(ImageError::TooManySegments));
    }

    #[test]
    fn addresses_beyond_the_end_are_refused() {
        let mut headers = release_program_headers();
        headers[4].size = u64::MAX;
        assert_eq!(
            parse(&headers),
            Err(ImageError::BadAddress(Hex(headers[4].address)))
        );
    }

    #[test]
    fn an_image_without_relro_is_refused() {
        let mut headers = release_program_headers();
        headers.retain(|header| header.kind != PT_GNU_RELRO);
        assert_eq!(parse(&headers), Err(ImageError::NoRelro));
    }

    #[test]
    fn two_relro_headers_are_refused() {
        let mut headers = release_program_headers();
        headers.push(headers[6].clone());
        let expected = ImageError::UnexpectedRelro(Hex(0x1_1250));
        assert_eq!(parse(&headers), Err(expected));
    }

    #[test]
    fn relro_that_is_not_one_writable_segment_is_refused() {
        // One page of the segment, one page more, and the segment before it.
        for (address, size) in [(0x1_1250, 0xdb0), (0x1_1250, 0x1db1), (0x6cd0, 0xa330)] {
            let mut headers = release_program_headers();
            headers[6].address = address;
            headers[6].size = size;
            let start = IMAGE.start + address - address % PAGE_SIZE;
            let expected = ImageError::UnexpectedRelro(Hex(start));
            assert_eq!(parse(&headers), Err(expected), "{address:#x}");
        }
    }

    #[test]
    fn damaged_elf_headers_are_refused() {
        let good = elf_headers(&release_program_headers());
        assert_eq!(headers_len(&good), Ok(good.len()));
        // The magic number, the class, the byte order, the machine, and the
        // size of a program header.
        for offset in [0, 1, 2, 3, 4, 5, 18, 19, 54, 55] {
            let mut headers = good.clone();
            headers[offset] ^= 1;
            assert_eq!(headers_len(&headers), Err(ImageError::NoElfHeader));
        }
        // Program headers inside the ELF header, beyond the page, and beyond
        // the last address, then too many of them.
        for start in [0, 63, 0xe09, u64::MAX] {
            let mut headers = good.clone();
            headers[32..40].copy_from_slice(&start.to_le_bytes());
            assert_eq!(
                headers_len(&headers),
                Err(ImageError::HeadersOutsideFirstPage)
            );
        }
        let mut headers = good.clone();
        headers[56] = 73;
        assert_eq!(
            headers_len(&headers),
            Err(ImageError::HeadersOutsideFirstPage)
        );
        for len in 0..good.len() {
            assert!(Image::parse(&good[..len], IMAGE).is_err(), "{len} bytes");
        }
    }
}
