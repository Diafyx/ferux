//! Building page tables, and checking them against the plan.
//!
//! All tables are in one block of frames. The code works on that block as a
//! slice of tables and never turns an address into a pointer, so building
//! needs no `unsafe` code. A mistake in a table's address stops at the bounds
//! check of the slice.

use super::entry::{ADDRESS, Access, LARGE, Size, leaf, table_entry};
use super::space::{AddressSpace, KERNEL_PAGES, Mapping};
use super::walk::{Tables, find, table_index, visit, walk};
use super::{ENTRIES, Error, Hex, InitError, LARGE_PAGE_SIZE, PAGE_SIZE};
use crate::boot::MemoryRegion;

/// Why [`build`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuildError {
    /// The block has too few tables. A larger one may be enough.
    OutOfTables,
    /// The address space cannot be built.
    Failed(InitError),
}

/// Builds the tables for `space` and checks them. Returns how many it used.
/// They are the first ones in `tables`, and the very first is the top-level
/// table.
///
/// `tables` must hold only zeros, and `start` is its physical address.
/// `space` must have passed [`AddressSpace::validate`].
pub(super) fn build(
    space: &AddressSpace<'_, impl Iterator<Item = MemoryRegion> + Clone>,
    tables: &mut [[u64; ENTRIES]],
    start: u64,
) -> Result<usize, BuildError> {
    let mut arena = Arena {
        tables,
        start,
        used: 0,
    };
    let root = arena.new_table()?;
    space.for_each(|mapping| arena.map(root, mapping))?;
    // Kernel memory is mapped later, below this empty table. Its entry in the
    // top-level table is made here, so that no entry there changes after the
    // switch.
    arena.table_for(root, KERNEL_PAGES.start, 3)?;
    check(space, &arena, root).map_err(BuildError::Failed)?;
    Ok(arena.used)
}

/// Checks that the tables at `root` map exactly what `space` asks for: every
/// page with the right address, access and caching type, and nothing else. Also
/// checks that the table for kernel memory exists and is empty.
///
/// It reads the tables the way the CPU does. It shares only the positions of
/// the bits and `table_index` with [`build`], and unit tests compare those with
/// fixed numbers. It cannot find a mistake in `space` itself.
pub(super) fn check(
    space: &AddressSpace<'_, impl Iterator<Item = MemoryRegion> + Clone>,
    tables: &impl Tables,
    root: u64,
) -> Result<(), InitError> {
    let mut expected = 0;
    space.for_each(|mapping| {
        let mut offset = 0;
        while offset < mapping.length {
            let address = mapping.address + offset;
            let failed = InitError::CheckFailed(Hex(address));
            let page = find(tables, root, address).ok_or(failed)?;
            let correct = page.address == address
                && page.physical == mapping.physical + offset
                && page.size <= mapping.length - offset
                && page.writable == (mapping.access == Access::Writable)
                && page.executable == (mapping.access == Access::Executable)
                && !page.user
                && page.pat_entry == mapping.cache as u8;
            if !correct {
                return Err(failed);
            }
            offset += page.size;
        }
        expected += mapping.length;
        Ok(())
    })?;

    // Every mapping is there. So if the tables map more bytes than that, there
    // is a page that nobody asked for.
    let mut mapped = 0;
    let mut writable_code = None;
    visit(tables, root, &mut |page| {
        mapped += page.size;
        if page.writable && page.executable {
            writable_code = Some(page.address);
        }
    });
    if let Some(address) = writable_code {
        return Err(InitError::CheckFailed(Hex(address)));
    }
    if mapped != expected {
        return Err(InitError::UnexpectedPages(Hex(mapped.abs_diff(expected))));
    }

    // The table for kernel memory maps nothing, so it needs its own look.
    let has_table = walk(tables, root, KERNEL_PAGES.start, 3).is_ok();
    let is_empty = (0..ENTRIES as u64).all(|gib| {
        let address = KERNEL_PAGES.start + (gib << 30);
        walk(tables, root, address, 2) == Err(Error::NotMapped)
    });
    if !has_table || !is_empty {
        return Err(InitError::CheckFailed(Hex(KERNEL_PAGES.start)));
    }
    Ok(())
}

/// A block of tables that the CPU does not use yet.
struct Arena<'a> {
    tables: &'a mut [[u64; ENTRIES]],
    /// The physical address of the first table.
    start: u64,
    /// How many tables are in use, from the first one on.
    used: usize,
}

impl Arena<'_> {
    /// Takes the next unused table and returns its physical address.
    fn new_table(&mut self) -> Result<u64, BuildError> {
        if self.used == self.tables.len() {
            return Err(BuildError::OutOfTables);
        }
        self.used += 1;
        Ok(self.start + (self.used - 1) as u64 * PAGE_SIZE)
    }

    /// The position in the block of the table at the physical address `table`.
    fn number(&self, table: u64) -> usize {
        ((table - self.start) / PAGE_SIZE) as usize
    }

    fn entry(&mut self, table: u64, index: usize) -> &mut u64 {
        let number = self.number(table);
        &mut self.tables[number][index]
    }

    /// Maps every page of `mapping`. A page that is mapped already is an
    /// error, because two mappings could give it different rights.
    fn map(&mut self, root: u64, mapping: &Mapping) -> Result<(), BuildError> {
        let mut offset = 0;
        while offset < mapping.length {
            let address = mapping.address + offset;
            let physical = mapping.physical + offset;
            // A large page must not cover memory for which the firmware set
            // different caching types (in the MTRRs). The first 1 MiB is such
            // memory. For the same reason, each region is mapped on its own,
            // so no large page covers two of them.
            let large = mapping.large
                && physical != 0
                && (address | physical).is_multiple_of(LARGE_PAGE_SIZE)
                && mapping.length - offset >= LARGE_PAGE_SIZE;
            let size = if large { Size::Large } else { Size::Small };
            let table = self.table_for(root, address, size.level())?;
            let entry = self.entry(table, table_index(address, size.level()));
            if *entry != 0 {
                return Err(BuildError::Failed(InitError::MappedTwice(Hex(address))));
            }
            *entry = leaf(physical, mapping.access, mapping.cache, size);
            offset += size.bytes();
        }
        Ok(())
    }

    /// Returns the table at `level` on the way to `address`, and makes every
    /// table on the way that does not exist yet.
    fn table_for(&mut self, root: u64, address: u64, level: u32) -> Result<u64, BuildError> {
        let mut table = root;
        for current in (level + 1..=4).rev() {
            let index = table_index(address, current);
            let entry = *self.entry(table, index);
            table = if entry == 0 {
                let new = self.new_table()?;
                *self.entry(table, index) = table_entry(new);
                new
            } else if entry & LARGE != 0 {
                return Err(BuildError::Failed(InitError::MappedTwice(Hex(address))));
            } else {
                entry & ADDRESS
            };
        }
        Ok(table)
    }
}

impl Tables for Arena<'_> {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        self.tables[self.number(table)][index]
    }
}

#[cfg(test)]
mod tests {
    use super::super::entry::{Cache, NO_EXECUTE, PRESENT, USER, WRITABLE};
    use super::super::fixtures::{
        Built, DIRECT_MAP, FRAMEBUFFER, IMAGE, Plan, STACK_GUARD, qemu_memory_map, region,
        small_memory_map,
    };
    use super::*;
    use crate::boot::MemoryKind;

    const MIB: u64 = 1024 * 1024;
    const LARGE_PAGE: u64 = LARGE_PAGE_SIZE;

    fn usable(base: u64, length: u64) -> MemoryRegion {
        region(base, length, MemoryKind::Usable)
    }

    /// The size of the page at physical address `physical` in the direct map.
    fn size_at(built: &Built, physical: u64) -> Option<u64> {
        built.find(DIRECT_MAP + physical).map(|page| page.size)
    }

    #[test]
    fn large_pages_only_where_they_fit() {
        let built = Plan::new(vec![
            // Exactly one large page, but at physical address 0.
            usable(0, LARGE_PAGE),
            // Starts one small page before a large one, and ends one after.
            usable(4 * MIB - PAGE_SIZE, 4 * MIB + 2 * PAGE_SIZE),
            // One small page too short for a large one.
            usable(10 * MIB, LARGE_PAGE - PAGE_SIZE),
            // Long enough, but not aligned.
            usable(13 * MIB, 2 * LARGE_PAGE - PAGE_SIZE),
        ])
        .build()
        .unwrap();
        for (physical, size) in [
            (0, Some(PAGE_SIZE)),
            (LARGE_PAGE - PAGE_SIZE, Some(PAGE_SIZE)),
            (LARGE_PAGE, None),
            (4 * MIB - 2 * PAGE_SIZE, None),
            (4 * MIB - PAGE_SIZE, Some(PAGE_SIZE)),
            (4 * MIB, Some(LARGE_PAGE)),
            (6 * MIB, Some(LARGE_PAGE)),
            (8 * MIB, Some(PAGE_SIZE)),
            (8 * MIB + PAGE_SIZE, None),
            (10 * MIB, Some(PAGE_SIZE)),
            (12 * MIB - 2 * PAGE_SIZE, Some(PAGE_SIZE)),
            (12 * MIB - PAGE_SIZE, None),
            (13 * MIB, Some(PAGE_SIZE)),
            (14 * MIB, Some(LARGE_PAGE)),
            (16 * MIB, Some(PAGE_SIZE)),
            (17 * MIB - PAGE_SIZE, None),
        ] {
            assert_eq!(size_at(&built, physical), size, "{physical:#x}");
        }
    }

    #[test]
    fn a_direct_map_that_is_not_2_mib_aligned_uses_small_pages() {
        let mut plan = Plan::new(vec![usable(LARGE_PAGE, LARGE_PAGE)]);
        plan.direct_map = DIRECT_MAP + PAGE_SIZE;
        plan.framebuffer = None;
        let built = plan.build().unwrap();
        let page = built.find(plan.direct_map + LARGE_PAGE).unwrap();
        assert_eq!((page.physical, page.size), (LARGE_PAGE, PAGE_SIZE));
    }

    #[test]
    fn the_framebuffer_is_write_combining_in_both_page_sizes() {
        let built = Plan::new(Vec::new()).build().unwrap();
        for (offset, size) in [(0, LARGE_PAGE), (LARGE_PAGE, PAGE_SIZE)] {
            let page = built.find(DIRECT_MAP + FRAMEBUFFER.start + offset).unwrap();
            assert_eq!(page.size, size);
            assert_eq!(page.pat_entry, Cache::WriteCombining as u8);
            assert_eq!((page.writable, page.executable), (true, false));
        }
    }

    #[test]
    fn two_mappings_of_one_page_are_refused() {
        let small = usable(LARGE_PAGE, PAGE_SIZE);
        let large = usable(LARGE_PAGE, LARGE_PAGE);
        for regions in [
            [small, small],
            [large, large],
            [small, large],
            [large, small],
        ] {
            let result = Plan::new(regions.to_vec()).build().map(|built| built.used);
            let expected = InitError::MappedTwice(Hex(DIRECT_MAP + LARGE_PAGE));
            assert_eq!(result, Err(expected), "{regions:?}");
        }
        // The kernel image must not be writable as part of usable memory.
        let mut plan = Plan::new(vec![usable(16 * MIB, 16 * MIB)]);
        plan.image_physical = 20 * MIB;
        let expected = InitError::MappedTwice(Hex(DIRECT_MAP + 20 * MIB));
        assert_eq!(plan.build().map(|built| built.used), Err(expected));
    }

    #[test]
    fn a_block_with_too_few_tables_is_an_error() {
        let plan = Plan::new(small_memory_map());
        let needed = plan.build().unwrap().used;
        for count in 0..needed {
            let result = plan.build_in(count).map(|built| built.used);
            assert_eq!(result, Err(BuildError::OutOfTables), "{count} tables");
        }
        let result = plan.build_in(needed).map(|built| built.used);
        assert_eq!(result, Ok(needed));
    }

    #[test]
    fn the_qemu_memory_map_builds() {
        let built = Plan::new(qemu_memory_map()).build().unwrap();
        assert_eq!(built.used, 20);
        assert!(
            built.tables[built.used..]
                .iter()
                .all(|table| table == &[0; ENTRIES])
        );
        assert_eq!(built.find(0), None, "the first page");
        assert_eq!(built.find(u64::MAX), None, "the last page");
        assert_eq!(built.find(STACK_GUARD), None);
        assert_eq!(size_at(&built, 0xf76_d000), None, "ACPI memory");
        assert_eq!(size_at(&built, 0xe000_0000), None, "reserved memory");
        let code = built.find(IMAGE.start + 0x6000).unwrap();
        assert_eq!((code.writable, code.executable), (false, true));
        let code = built.find(DIRECT_MAP + code.physical).unwrap();
        assert_eq!((code.writable, code.executable), (false, false));
    }

    /// A machine with 1 TiB. Its direct map needs three tables at level 3.
    #[test]
    #[cfg_attr(miri, ignore = "too slow: more than 500,000 pages")]
    fn a_large_machine_builds() {
        const GIB: u64 = 1024 * MIB;
        let mut regions = qemu_memory_map();
        // On a real PC, the memory that the device addresses below 4 GiB hide
        // comes after the rest. So the last region ends above 1 TiB.
        regions.retain(|region| region.base < 4 * GIB);
        regions.push(usable(4 * GIB, 1022 * GIB + 0x7_3000));
        let built = Plan::new(regions).build_in(2048).unwrap();
        // One level 2 table for each GiB, and a few others.
        assert!((1024..1060).contains(&built.used), "{} tables", built.used);
        assert_eq!(size_at(&built, 1025 * GIB), Some(LARGE_PAGE));
        assert_eq!(size_at(&built, 1026 * GIB), Some(PAGE_SIZE));
        assert_eq!(size_at(&built, 1026 * GIB + 0x7_3000), None);
    }

    /// Compares the tables with a simple search in the list of regions, for
    /// memory maps that look random but are the same in every run.
    #[test]
    fn random_memory_maps_match_a_simple_model() {
        const ROUNDS: usize = if cfg!(miri) { 2 } else { 100 };
        const KINDS: [MemoryKind; 3] = [
            MemoryKind::Usable,
            MemoryKind::BootloaderReclaimable,
            MemoryKind::Reserved,
        ];
        let mut seed = 1u64;
        // A linear congruential generator, with the constants of MMIX.
        let mut random = |limit: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % limit
        };
        for _ in 0..ROUNDS {
            let mut regions = Vec::new();
            let mut page = 0;
            while page < 8 * MIB / PAGE_SIZE {
                // Half of the regions follow the last one without a gap.
                page += random(2) * random(700);
                let pages = 1 + random(1500);
                let kind = KINDS[random(3) as usize];
                regions.push(region(page * PAGE_SIZE, pages * PAGE_SIZE, kind));
                page += pages;
            }
            let plan = Plan::new(regions);
            let built = plan.build().unwrap();
            let model = |physical: u64| {
                plan.regions
                    .iter()
                    .any(|r| {
                        r.kind != MemoryKind::Reserved
                            && (r.base..r.base + r.length).contains(&physical)
                    })
                    .then_some(physical)
            };
            let check = |physical: u64| {
                let page = built.find(DIRECT_MAP + physical);
                let found = page.map(|page| page.translate(DIRECT_MAP + physical));
                assert_eq!(found, model(physical), "{physical:#x}");
            };
            for region in &plan.regions {
                check(region.base);
                check(region.base + region.length - 1);
                check(region.base + region.length);
            }
            for _ in 0..50 {
                check(random(page * PAGE_SIZE));
            }
        }
    }

    #[test]
    fn check_finds_every_kind_of_mistake() {
        let plan = Plan::new(small_memory_map());
        let mut built = plan.build().unwrap();
        let check_built =
            |built: &Built| plan.with_space(|space| check(space, built, Built::START));
        assert_eq!(check_built(&built), Ok(()));

        let code = IMAGE.start + 0x6000;
        let large = DIRECT_MAP + 4 * MIB;
        let framebuffer = DIRECT_MAP + FRAMEBUFFER.start;
        let mistakes: [(&str, u64, u32, u64); 9] = [
            ("a missing page", code, 1, PRESENT),
            ("a wrong address", code, 1, PAGE_SIZE),
            ("writable code", code, 1, WRITABLE),
            ("code that cannot run", code, 1, NO_EXECUTE),
            ("a read-only page that must be writable", large, 2, WRITABLE),
            ("executable memory", large, 2, NO_EXECUTE),
            ("a missing large page", large, 2, PRESENT),
            ("a cached framebuffer", framebuffer, 2, 1 << 12),
            ("uncached memory", large, 2, 1 << 4),
        ];
        for (name, address, level, bits) in mistakes {
            *built.entry_mut(address, level) ^= bits;
            let result = check_built(&built);
            let expected = InitError::CheckFailed(Hex(address));
            assert_eq!(result, Err(expected), "{name}");
            *built.entry_mut(address, level) ^= bits;
        }

        // Ring 3 can use a page only if every level allows it.
        for level in 1..=4 {
            assert_eq!(check_built(&built), Ok(()));
            *built.entry_mut(code, level) |= USER;
        }
        let expected = InitError::CheckFailed(Hex(code));
        assert_eq!(check_built(&built), Err(expected));
        for level in 1..=4 {
            *built.entry_mut(code, level) &= !USER;
        }

        // The table for kernel memory is missing, or not empty.
        let expected = InitError::CheckFailed(Hex(KERNEL_PAGES.start));
        let entry = *built.entry_mut(KERNEL_PAGES.start, 4);
        *built.entry_mut(KERNEL_PAGES.start, 4) = 0;
        assert_eq!(check_built(&built), Err(expected));
        *built.entry_mut(KERNEL_PAGES.start, 4) = entry;
        let last = KERNEL_PAGES.start + (511 << 30);
        // It points to a table that maps nothing: the first one after those in
        // use.
        *built.entry_mut(last, 3) = table_entry(Built::START + built.used as u64 * PAGE_SIZE);
        assert_eq!(check_built(&built), Err(expected));
        *built.entry_mut(last, 3) = 0;

        // Pages that nobody asked for.
        *built.entry_mut(STACK_GUARD, 1) = PRESENT | WRITABLE;
        let expected = InitError::CheckFailed(Hex(STACK_GUARD));
        assert_eq!(
            check_built(&built),
            Err(expected),
            "writable and executable"
        );
        *built.entry_mut(STACK_GUARD, 1) = PRESENT | NO_EXECUTE;
        let expected = InitError::UnexpectedPages(Hex(PAGE_SIZE));
        assert_eq!(check_built(&built), Err(expected));
    }
}
