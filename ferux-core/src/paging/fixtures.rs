//! Page tables and memory maps for the unit tests.
//!
//! No test makes a pointer from an address. Every physical address is only
//! a number that leads to a table in ordinary memory.

use std::collections::HashMap;

use super::entry::{PRESENT, WRITABLE};
use super::walk::{EditTables, Tables, table_index};
use super::{ENTRIES, LARGE_PAGE_SIZE};
use crate::boot::{MemoryKind, MemoryRegion};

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

pub(super) const ROOT: u64 = 0x1000;
pub(super) const LEVEL_3: u64 = 0x2000;
pub(super) const LEVEL_2: u64 = 0x3000;
pub(super) const LEVEL_1: u64 = 0x4000;
/// A kernel page at the start of the kernel's 2 MiB slot.
pub(super) const KERNEL: u64 = 0xffff_ffff_8000_0000;
/// The next 2 MiB slot.
pub(super) const SLOT: u64 = KERNEL + LARGE_PAGE_SIZE;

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

pub(super) fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
    MemoryRegion { base, length, kind }
}
