//! Checks the Limine requests in a kernel file.
//!
//! Limine finds requests by their IDs, whichever crate they come from.
//! `ferux-core` puts its requests between two markers, and Limine ignores all
//! others. But it stops at the first end marker, so a second set of markers in
//! front of the right one would replace it. The compiler cannot see any of
//! this, so the build fails if the file has a second marker, or a request that
//! is not between the markers.
//!
//! Limine relocates the kernel before it looks for requests, so a value in
//! memory can differ from the value in the file. Safe code can choose such a
//! value, with `wrapping_add` on the address of a `static`. The build therefore
//! also fails if a relocation gives anything but an address in the kernel. No
//! part of a marker or of a request ID is such an address.

use std::fs;
use std::path::Path;

use crate::io_error;

/// The values that Limine looks for, from the Limine protocol.
const START_MARKER: [u64; 4] = [
    0xf6b8_f4b3_9de7_d1ae,
    0xfab9_1a69_40fc_b9cf,
    0x785c_6ed0_15d3_e316,
    0x181e_920a_7852_b9d9,
];
const END_MARKER: [u64; 2] = [0xadc0_e053_1bb1_0d03, 0x9572_709f_3176_4c62];
const BASE_REVISION_TAG: [u64; 2] = [0xf956_2b2d_5c95_a6c8, 0x6a7b_3849_4453_6bdc];
const REQUEST: [u64; 2] = [0xc7b1_dd30_df4c_8b88, 0x0a82_e883_a194_f07b];

/// The program header type of a segment that is loaded into memory.
const PT_LOAD: u64 = 1;
/// The program header type of the dynamic table, which says where the
/// relocations are.
const PT_DYNAMIC: u64 = 2;

/// Entries of the dynamic table: its end, and the address and the size of the
/// relocations.
const DT_NULL: u64 = 0;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
/// Two other kinds of relocation tables. The kernel has none of them.
const DT_JMPREL: u64 = 23;
const DT_RELR: u64 = 36;

/// The size of one relocation: its address, its type and its value.
const RELOCATION_SIZE: usize = 24;
/// The relocation type that writes the load address plus the value.
const R_X86_64_RELATIVE: u64 = 8;

/// No kernel has a segment above this address. The limit keeps a damaged file
/// from using up the memory of the host.
const MAX_ADDRESS: usize = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Start,
    End,
    /// A request or the base revision tag.
    Request,
}

/// Checks that Limine finds only the requests of `ferux-core` in the kernel
/// file at `path`.
pub fn check(path: &Path) -> Result<(), String> {
    let file = fs::read(path).map_err(|e| io_error("read", path, &e))?;
    let image =
        load(&file).ok_or_else(|| format!("{} is not a loadable ELF file", path.display()))?;
    check_image(&image).map_err(|e| format!("{}: {e}", path.display()))
}

fn check_image(image: &Image) -> Result<(), &'static str> {
    if !relocations_are_addresses(image).unwrap_or(false) {
        return Err("a relocation gives a value that is not an address in the kernel");
    }
    check_items(&items(&image.memory))
}

fn check_items(items: &[Item]) -> Result<(), &'static str> {
    let [Item::Start, requests @ .., Item::End] = items else {
        return Err("the boot requests are not between a start and an end marker");
    };
    if requests.is_empty() {
        return Err("there is no boot request between the markers");
    }
    if requests.iter().any(|&item| item != Item::Request) {
        return Err("there is more than one start or end marker for boot requests");
    }
    Ok(())
}

/// A kernel as Limine puts it into memory, before the relocations.
struct Image {
    /// The loaded segments, each at its address, with zeros between them.
    memory: Vec<u8>,
    /// The end of the last segment, with the memory that is not in the file.
    end: u64,
    /// The address of the dynamic table.
    dynamic: Option<usize>,
}

/// Loads an ELF file. Returns `None` if a header or a segment is not inside
/// the file, or if the segments overlap or are not in the order of their
/// addresses, which Limine refuses too.
fn load(file: &[u8]) -> Option<Image> {
    if !file.starts_with(b"\x7fELF") {
        return None;
    }
    let table = number(file, 32, 8)?;
    let entry_size = number(file, 54, 2)?;
    let count = number(file, 56, 2)?;

    let mut image = Image {
        memory: Vec::new(),
        end: 0,
        dynamic: None,
    };
    for index in 0..count {
        let header = usize::try_from(table.checked_add(index * entry_size)?).ok()?;
        let field = |offset| number(file, header.checked_add(offset)?, 8);
        let kind = number(file, header, 4)?;
        if kind != PT_LOAD && kind != PT_DYNAMIC {
            continue;
        }
        let address = usize::try_from(field(16)?).ok()?;
        if kind == PT_DYNAMIC {
            image.dynamic = Some(address);
            continue;
        }
        let start = usize::try_from(field(8)?).ok()?;
        let size = usize::try_from(field(32)?).ok()?;
        let segment = file.get(start..start.checked_add(size)?)?;
        if address < image.memory.len() || address > MAX_ADDRESS {
            return None;
        }
        image.memory.resize(address, 0);
        image.memory.extend_from_slice(segment);
        image.end = field(16)?.checked_add(field(40)?)?;
    }
    Some(image)
}

/// Checks that each relocation writes an address in the kernel to an aligned
/// place. Returns `None` if a table is not inside the image.
fn relocations_are_addresses(image: &Image) -> Option<bool> {
    let Some(dynamic) = image.dynamic else {
        return Some(true);
    };
    let mut table = 0;
    let mut size = 0;
    for entry in (dynamic..).step_by(16) {
        let value = number(&image.memory, entry.checked_add(8)?, 8)?;
        match number(&image.memory, entry, 8)? {
            DT_NULL => break,
            DT_RELA => table = usize::try_from(value).ok()?,
            DT_RELASZ => size = usize::try_from(value).ok()?,
            DT_JMPREL | DT_RELR => return Some(false),
            _ => {}
        }
    }
    let relocations = image.memory.get(table..table.checked_add(size)?)?;
    Some(relocations.chunks(RELOCATION_SIZE).all(|relocation| {
        number(relocation, 0, 8).is_some_and(|address| address.is_multiple_of(8))
            && number(relocation, 8, 8) == Some(R_X86_64_RELATIVE)
            && number(relocation, 16, 8).is_some_and(|value| value <= image.end)
    }))
}

/// Finds everything that Limine looks for in the memory of a kernel, in the
/// order of the addresses. All of it is 8-byte aligned.
fn items(memory: &[u8]) -> Vec<Item> {
    let values: Vec<u64> = memory
        .as_chunks()
        .0
        .iter()
        .map(|&bytes| u64::from_le_bytes(bytes))
        .collect();
    let mut items = Vec::new();
    for index in 0..values.len() {
        let rest = &values[index..];
        if rest.starts_with(&START_MARKER) {
            items.push(Item::Start);
        } else if rest.starts_with(&END_MARKER) {
            items.push(Item::End);
        } else if rest.starts_with(&REQUEST) || rest.starts_with(&BASE_REVISION_TAG) {
            items.push(Item::Request);
        }
    }
    items
}

/// Reads a little-endian number of `size` bytes, at most 8.
fn number(file: &[u8], offset: usize, size: usize) -> Option<u64> {
    let bytes = file.get(offset..offset.checked_add(size)?)?;
    let mut value = [0; 8];
    value[..size].copy_from_slice(bytes);
    Some(u64::from_le_bytes(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ELF file with one segment for each type, address and list of values.
    fn elf(segments: &[(u64, u64, &[u64])]) -> Vec<u8> {
        let mut file = vec![0; 64 + 56 * segments.len()];
        file[..4].copy_from_slice(b"\x7fELF");
        file[32] = 64;
        file[54] = 56;
        file[56] = u8::try_from(segments.len()).unwrap();
        for (index, &(kind, address, values)) in segments.iter().enumerate() {
            let start = file.len() as u64;
            let size = 8 * values.len() as u64;
            // The type, the offset, both addresses, and both sizes.
            let header = [kind, start, address, address, size, size];
            for (field, value) in header.iter().enumerate() {
                let at = 64 + 56 * index + 8 * field;
                file[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            file.extend(values.iter().flat_map(|value| value.to_le_bytes()));
        }
        file
    }

    /// Checks a file with these loaded segments, one page apart.
    fn result(segments: &[&[u64]]) -> Result<(), &'static str> {
        let segments: Vec<_> = segments
            .iter()
            .zip(0..)
            .map(|(&values, page)| (PT_LOAD, page * 0x1000, values))
            .collect();
        check_image(&load(&elf(&segments)).unwrap())
    }

    /// The markers with a tag and a request between them.
    fn requests() -> Vec<u64> {
        [
            &START_MARKER[..],
            &BASE_REVISION_TAG,
            &[6],
            &REQUEST,
            &[1, 2, 0, 0],
            &END_MARKER,
        ]
        .concat()
    }

    #[test]
    fn requests_between_the_markers_pass() {
        let requests = requests();
        assert_eq!(result(&[&requests]), Ok(()));
        assert_eq!(result(&[&[1, 2, 3], &requests, &[4]]), Ok(()));
    }

    #[test]
    fn requests_outside_the_markers_fail() {
        let requests = requests();
        assert!(result(&[&REQUEST, &requests]).is_err());
        assert!(result(&[&requests, &REQUEST]).is_err());
        assert!(result(&[&BASE_REVISION_TAG, &requests]).is_err());
    }

    #[test]
    fn a_second_marker_fails() {
        let requests = requests();
        assert!(result(&[&requests, &requests]).is_err());
        assert!(result(&[&START_MARKER, &requests]).is_err());
        assert!(result(&[&requests, &END_MARKER]).is_err());
    }

    #[test]
    fn missing_markers_or_requests_fail() {
        assert!(result(&[&[1, 2, 3]]).is_err());
        assert!(result(&[&REQUEST]).is_err());
        assert!(result(&[&START_MARKER, &END_MARKER]).is_err());
    }

    #[test]
    fn only_loaded_segments_count() {
        let requests = requests();
        let file = elf(&[(PT_LOAD, 0, &requests), (4, 0, &REQUEST)]);
        assert_eq!(check_image(&load(&file).unwrap()), Ok(()));
    }

    #[test]
    fn a_marker_across_two_segments_fails() {
        let requests = requests();
        let file = elf(&[
            (PT_LOAD, 0, &END_MARKER[..1]),
            (PT_LOAD, 8, &END_MARKER[1..]),
            (PT_LOAD, 0x1000, &requests),
        ]);
        assert!(check_image(&load(&file).unwrap()).is_err());
    }

    #[test]
    fn segments_that_overlap_fail() {
        let file = elf(&[(PT_LOAD, 0, &[1, 2]), (PT_LOAD, 8, &[3])]);
        assert!(load(&file).is_none());
    }

    /// Checks a file with the requests and one relocation.
    fn relocated(relocation: [u64; 3]) -> Result<(), &'static str> {
        let requests = requests();
        let dynamic = [DT_RELA, 0x1000, DT_RELASZ, 24, DT_NULL, 0];
        let file = elf(&[
            (PT_LOAD, 0, &requests),
            (PT_LOAD, 0x1000, &relocation),
            (PT_LOAD, 0x2000, &dynamic),
            (PT_DYNAMIC, 0x2000, &dynamic),
        ]);
        check_image(&load(&file).unwrap())
    }

    #[test]
    fn a_relocation_must_give_an_address_in_the_kernel() {
        // The last segment ends here.
        let end = 0x2000 + 6 * 8;
        assert_eq!(relocated([0x3000, R_X86_64_RELATIVE, 0]), Ok(()));
        assert_eq!(relocated([0x3000, R_X86_64_RELATIVE, end]), Ok(()));
        assert!(relocated([0x3000, R_X86_64_RELATIVE, end + 1]).is_err());
        // Limine adds the load address, which gives the first value of a request.
        let value = REQUEST[0].wrapping_sub(0xffff_ffff_8000_0000);
        assert!(relocated([0x3000, R_X86_64_RELATIVE, value]).is_err());
        // Another type, and a place that is not aligned.
        assert!(relocated([0x3000, 6, 0]).is_err());
        assert!(relocated([0x3001, R_X86_64_RELATIVE, 0]).is_err());
    }

    #[test]
    fn a_damaged_file_does_not_load() {
        let file = elf(&[(PT_LOAD, 0, &requests())]);
        assert!(load(&file).is_some());
        assert!(load(&file[..file.len() - 1]).is_none());
        assert!(load(&file[..40]).is_none());
        assert!(load(b"text").is_none());
    }
}
