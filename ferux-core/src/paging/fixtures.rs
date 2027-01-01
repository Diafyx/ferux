//! Page tables, memory maps and kernel images for the unit tests.
//!
//! No test makes a pointer from an address. Every physical address is only
//! a number that leads to a table in ordinary memory.

use std::collections::HashMap;
use std::iter::Copied;
use std::ops::Range;
use std::slice::Iter;

use super::build::{BuildError, build};
use super::entry::{PRESENT, WRITABLE};
use super::image::{Image, PT_GNU_RELRO, PT_LOAD};
use super::space::AddressSpace;
use super::user::FrameMemory;
use super::walk::{EditTables, Tables, find, table_index};
use super::{ENTRIES, InitError, MappedPage, PAGE_SIZE};
use crate::boot::{MemoryKind, MemoryRegion};
use crate::frames::FRAME_SIZE;
use crate::frames::fixtures::TestMemory;

/// Page tables in a map from physical address to table. Records every write.
#[derive(Clone, Default)]
pub(super) struct FakeTables {
    pub(super) tables: HashMap<u64, [u64; ENTRIES]>,
    pub(super) writes: Vec<(u64, usize, u64)>,
}

impl Tables for FakeTables {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        self.tables[&table][index]
    }
}

impl EditTables for FakeTables {
    unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
        self.tables.get_mut(&table).unwrap()[index] = entry;
        self.writes.push((table, index, entry));
    }
}

/// Page tables in the frames of a [`TestMemory`].
pub(super) struct FrameTables<'a> {
    pub(super) memory: &'a TestMemory,
}

impl FrameTables<'_> {
    /// The memory of the frame at `physical`.
    ///
    /// # Safety
    ///
    /// It must be a frame that the allocator of the memory handed out, and
    /// nothing else may use the frame while the result is in use.
    pub(super) unsafe fn frame(&mut self, physical: u64) -> &mut [u8] {
        let start = self.memory.direct_map().wrapping_add(physical as usize);
        // SAFETY: The memory of the frame is initialized and lives as long as the
        // `TestMemory`. The caller guarantees that nothing else uses it.
        unsafe { core::slice::from_raw_parts_mut(start, FRAME_SIZE) }
    }

    fn entry(&self, table: u64, index: usize) -> *mut u64 {
        let offset = table as usize + index * size_of::<u64>();
        self.memory.direct_map().wrapping_add(offset).cast()
    }
}

impl Tables for FrameTables<'_> {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        // SAFETY: The caller guarantees that this is an entry of a page table. All
        // of them are frames of the `TestMemory`.
        unsafe { self.entry(table, index).read() }
    }
}

impl EditTables for FrameTables<'_> {
    unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
        // SAFETY: As for `read`.
        unsafe { self.entry(table, index).write(entry) }
    }
}

impl FrameMemory for FrameTables<'_> {
    unsafe fn copy_from_frame(&self, physical: u64, to: &mut [u8]) {
        let from = self.memory.direct_map().wrapping_add(physical as usize);
        // SAFETY: The caller guarantees that the bytes are in one frame of the
        // `TestMemory`, and that nothing writes to them now.
        unsafe { from.copy_to_nonoverlapping(to.as_mut_ptr(), to.len()) };
    }

    unsafe fn copy_to_frame(&mut self, physical: u64, from: &[u8]) {
        let to = self.memory.direct_map().wrapping_add(physical as usize);
        // SAFETY: As above, and nothing else uses the bytes now.
        unsafe { to.copy_from_nonoverlapping(from.as_ptr(), from.len()) };
    }
}

pub(super) const ROOT: u64 = 0x1000;
pub(super) const LEVEL_3: u64 = 0x2000;
pub(super) const LEVEL_2: u64 = 0x3000;
pub(super) const LEVEL_1: u64 = 0x4000;
/// A page at the start of the kernel image.
pub(super) const KERNEL: u64 = 0xffff_ffff_8000_0000;

/// A hierarchy that maps `KERNEL` to physical 0x10_0000 with 4 KiB pages.
pub(super) fn hierarchy() -> FakeTables {
    let mut fake = FakeTables::default();
    for (table, level, target) in [
        (ROOT, 4, LEVEL_3),
        (LEVEL_3, 3, LEVEL_2),
        (LEVEL_2, 2, LEVEL_1),
        (LEVEL_1, 1, 0x10_0000),
    ] {
        let mut entries = [0; ENTRIES];
        entries[table_index(KERNEL, level)] = target | PRESENT | WRITABLE;
        fake.tables.insert(table, entries);
    }
    fake
}

/// Where the kernel image is in memory. The sizes are those of the 0.2.0
/// release kernel.
pub(super) const IMAGE: Range<u64> = KERNEL..KERNEL + 0x3_5000;
/// The physical address of the kernel image.
pub(super) const IMAGE_PHYSICAL: u64 = 0xa02_4000;
/// The guard page below the kernel stack.
pub(super) const STACK_GUARD: u64 = KERNEL + 0x2_4000;
/// The offset of the direct map.
pub(super) const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
/// The physical addresses of the framebuffer.
pub(super) const FRAMEBUFFER: Range<u64> = 0x8000_0000..0x803e_8000;

/// The fields of an ELF program header that Ferux reads.
#[derive(Clone)]
pub(super) struct ProgramHeader {
    pub(super) kind: u32,
    pub(super) flags: u32,
    pub(super) offset: u64,
    pub(super) address: u64,
    pub(super) size: u64,
}

impl ProgramHeader {
    pub(super) fn load(flags: u32, offset: u64, address: u64, size: u64) -> Self {
        Self {
            kind: PT_LOAD,
            flags,
            offset,
            address,
            size,
        }
    }
}

/// The program headers of the 0.2.0 release kernel.
pub(super) fn release_program_headers() -> Vec<ProgramHeader> {
    let other = |kind, flags, offset, address, size| ProgramHeader {
        kind,
        ..ProgramHeader::load(flags, offset, address, size)
    };
    vec![
        // PT_PHDR: the program headers themselves.
        other(6, 4, 0x40, 0x40, 0x1f8),
        ProgramHeader::load(4, 0, 0, 0x5cc4),
        ProgramHeader::load(5, 0x5cd0, 0x6cd0, 0x957a),
        ProgramHeader::load(6, 0xf250, 0x1_1250, 0x1db0),
        ProgramHeader::load(6, 0x1_08a0, 0x1_38a0, 0x2_1760),
        // PT_DYNAMIC.
        other(2, 6, 0x1_04c8, 0x1_24c8, 0xe0),
        other(PT_GNU_RELRO, 4, 0xf250, 0x1_1250, 0x1db0),
        // PT_GNU_EH_FRAME and PT_GNU_STACK.
        other(0x6474_e550, 4, 0x5c9c, 0x5c9c, 0xc),
        other(0x6474_e551, 6, 0, 0, 0),
    ]
}

/// The start of an ELF file with these program headers.
pub(super) fn elf_headers(headers: &[ProgramHeader]) -> Vec<u8> {
    let mut bytes = vec![0; 64];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..18].copy_from_slice(&3u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&(headers.len() as u16).to_le_bytes());
    for header in headers {
        bytes.extend(header.kind.to_le_bytes());
        bytes.extend(header.flags.to_le_bytes());
        // The physical address repeats the virtual one, and the size in the
        // file the one in memory. Ferux reads neither.
        for value in [
            header.offset,
            header.address,
            header.address,
            header.size,
            header.size,
            0x1000,
        ] {
            bytes.extend(value.to_le_bytes());
        }
    }
    bytes
}

pub(super) fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
    MemoryRegion { base, length, kind }
}

/// A few regions with small and large pages, for tests that build often.
pub(super) fn small_memory_map() -> Vec<MemoryRegion> {
    vec![
        region(0, 0x1000, MemoryKind::BootloaderReclaimable),
        // Two small pages, then three large ones.
        region(0x1f_e000, 0x60_2000, MemoryKind::Usable),
        region(0x80_0000, 0x8000, MemoryKind::AcpiNvs),
        region(0x90_0000, 0x3000, MemoryKind::BootloaderReclaimable),
    ]
}

/// The memory map that QEMU and Limine give a machine with 256 MiB.
pub(super) fn qemu_memory_map() -> Vec<MemoryRegion> {
    use MemoryKind::*;
    // The start and the end of each region.
    let regions = [
        (0x0, 0x1000, BootloaderReclaimable),
        (0x1000, 0xa_0000, Usable),
        (0x10_0000, 0x80_0000, Usable),
        (0x80_0000, 0x80_8000, AcpiNvs),
        (0x80_8000, 0x80_b000, Usable),
        (0x80_b000, 0x80_c000, AcpiNvs),
        (0x80_c000, 0x81_0000, Usable),
        (0x81_0000, 0x90_0000, AcpiNvs),
        (0x90_0000, 0x178_0000, BootloaderReclaimable),
        (0x178_0000, 0x9fb_6000, Usable),
        (0x9fb_6000, 0xa02_4000, BootloaderReclaimable),
        (0xa02_4000, 0xa05_9000, ExecutableAndModules),
        (0xa05_9000, 0xa07_5000, BootloaderReclaimable),
        (0xa07_5000, 0xbb7_5000, Usable),
        (0xbb7_5000, 0xbba_e000, BootloaderReclaimable),
        (0xbba_e000, 0xe0a_4000, Usable),
        (0xe0a_4000, 0xec1_0000, BootloaderReclaimable),
        (0xec1_0000, 0xecd_1000, ReservedMapped),
        (0xecd_1000, 0xf4e_d000, BootloaderReclaimable),
        (0xf4e_d000, 0xf6e_d000, ReservedMapped),
        (0xf6e_d000, 0xf76_d000, Reserved),
        (0xf76_d000, 0xf77_f000, AcpiReclaimable),
        (0xf77_f000, 0xf7f_f000, AcpiNvs),
        (0xf7f_f000, 0xfe7_6000, BootloaderReclaimable),
        (0xfe7_6000, 0xfe7_7000, Usable),
        (0xfe7_7000, 0xfef_4000, BootloaderReclaimable),
        (0xfef_4000, 0xff7_8000, ReservedMapped),
        (0xff7_8000, 0x1000_0000, AcpiNvs),
        (0x8000_0000, 0x803e_8000, Framebuffer),
        (0xe000_0000, 0xf000_0000, Reserved),
        (0xfd_0000_0000, 0x100_0000_0000, Reserved),
    ];
    regions
        .map(|(start, end, kind)| region(start, end - start, kind))
        .to_vec()
}

/// The parts of an [`AddressSpace`], which a test can change.
pub(super) struct Plan {
    pub(super) regions: Vec<MemoryRegion>,
    pub(super) direct_map: u64,
    pub(super) image: Image,
    pub(super) image_physical: u64,
    pub(super) framebuffer: Option<Range<u64>>,
    pub(super) modules: Vec<Range<u64>>,
    pub(super) left_out: Vec<u64>,
}

impl Plan {
    /// The release kernel with a framebuffer, on a machine with this memory
    /// map.
    pub(super) fn new(regions: Vec<MemoryRegion>) -> Self {
        let headers = elf_headers(&release_program_headers());
        Self {
            regions,
            direct_map: DIRECT_MAP,
            image: Image::parse(&headers, IMAGE).unwrap(),
            image_physical: IMAGE_PHYSICAL,
            framebuffer: Some(FRAMEBUFFER),
            modules: Vec::new(),
            left_out: vec![STACK_GUARD],
        }
    }

    pub(super) fn with_space<T>(
        &self,
        f: impl FnOnce(&AddressSpace<'_, Copied<Iter<'_, MemoryRegion>>>) -> T,
    ) -> T {
        f(&AddressSpace {
            regions: self.regions.iter().copied(),
            direct_map: self.direct_map,
            image: &self.image,
            image_start: IMAGE.start,
            image_physical: self.image_physical,
            framebuffer: self.framebuffer.clone(),
            modules: &self.modules,
            left_out: &|address| self.left_out.contains(&address),
        })
    }

    /// Builds the tables in a block of `count` tables.
    pub(super) fn build_in(&self, count: usize) -> Result<Built, BuildError> {
        let mut tables = vec![[0; ENTRIES]; count];
        let used = self.with_space(|space| build(space, &mut tables, Built::START))?;
        Ok(Built { tables, used })
    }

    /// Builds the tables in a block that is large enough.
    pub(super) fn build(&self) -> Result<Built, InitError> {
        match self.build_in(64) {
            Ok(built) => Ok(built),
            Err(BuildError::Failed(error)) => Err(error),
            Err(BuildError::OutOfTables) => panic!("the plan needs more than 64 tables"),
        }
    }
}

/// Finished page tables. The first one is the top-level table.
pub(super) struct Built {
    pub(super) tables: Vec<[u64; ENTRIES]>,
    pub(super) used: usize,
}

impl Built {
    /// The physical address of the first table.
    pub(super) const START: u64 = 0x700_0000;

    pub(super) fn find(&self, address: u64) -> Option<MappedPage> {
        find(self, Self::START, address)
    }

    /// The entry of the table at `level` for `address`.
    pub(super) fn entry_mut(&mut self, address: u64, level: u32) -> &mut u64 {
        let table = super::walk::walk(self, Self::START, address, level).unwrap();
        &mut self.tables[Self::number(table)][table_index(address, level)]
    }

    fn number(table: u64) -> usize {
        ((table - Self::START) / PAGE_SIZE) as usize
    }
}

impl Tables for Built {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        self.tables[Self::number(table)][index]
    }
}
