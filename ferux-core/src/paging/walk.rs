//! Reading page tables: where an address leads, and which pages are mapped.
//!
//! The code works on every set of tables that implements [`Tables`]: the ones
//! that the CPU uses, new ones that it does not use yet, and the ones in unit
//! tests.

use super::entry::{
    ADDRESS, LARGE, MappedPage, NO_EXECUTE, PAT_HIGH_SHIFT, PAT_HIGH_SHIFT_LARGE, PAT_LOW_SHIFT,
    PRESENT, USER, WRITABLE,
};
use super::{ENTRIES, Error};

/// Reads page table entries, by the physical address of their table.
pub(super) trait Tables {
    /// Returns entry `index` of the table at `table`.
    ///
    /// # Safety
    ///
    /// `table` must be the physical address of a page table that `self`
    /// covers, and `index` less than 512.
    unsafe fn read(&self, table: u64, index: usize) -> u64;
}

/// Changes page table entries, by the physical address of their table.
pub(super) trait EditTables: Tables {
    /// Writes entry `index` of the table at `table`.
    ///
    /// # Safety
    ///
    /// As for [`Tables::read`]. The new entry must not map memory that Rust
    /// code uses in a way that breaks it.
    unsafe fn write(&mut self, table: u64, index: usize, entry: u64);
}

/// Returns the index into the table at `level` (4 to 1) for `address`.
pub(super) const fn table_index(address: u64, level: u32) -> usize {
    ((address >> shift(level)) & 0x1ff) as usize
}

/// The number of address bits below the index into a table at `level`. One
/// entry at that level covers this power of two in bytes.
pub(super) const fn shift(level: u32) -> u32 {
    12 + 9 * (level - 1)
}

/// Returns `address` with bits 48 to 63 set to bit 47, as the CPU requires.
const fn canonical(address: u64) -> u64 {
    (((address << 16) as i64) >> 16) as u64
}

/// Follows the tables from the top-level table at `root` down to the table
/// at `level` on the way to `address`, and returns its physical address.
/// Every entry on the way must be present and must not map a large page.
///
/// `root` must be the top-level table of the hierarchy that `tables` reads.
pub(super) fn walk(
    tables: &impl Tables,
    root: u64,
    address: u64,
    level: u32,
) -> Result<u64, Error> {
    let mut table = root;
    for current in (level + 1..=4).rev() {
        // SAFETY: `table` is `root`, or the address in a present entry that
        // maps no large page, which is the table one level down. `table_index`
        // returns less than 512.
        let entry = unsafe { tables.read(table, table_index(address, current)) };
        if entry & PRESENT == 0 {
            return Err(Error::NotMapped);
        }
        if entry & LARGE != 0 {
            return Err(Error::LargePage);
        }
        table = entry & ADDRESS;
    }
    Ok(table)
}

/// Returns the page that `address` is in, or `None` if it is not mapped. An
/// entry with a reserved bit counts as not mapped, because the CPU raises a
/// page fault on any access through it. Address bits above the limit of the CPU
/// are reserved too, but not checked (see `has_reserved_bits`).
///
/// `root` must be the top-level table of the hierarchy that `tables` reads.
pub(super) fn find(tables: &impl Tables, root: u64, address: u64) -> Option<MappedPage> {
    if canonical(address) != address {
        return None;
    }
    let mut table = root;
    let mut rights = Rights::ALL;
    let mut level = 4;
    loop {
        // SAFETY: `table` is `root`, or the address in a present entry that
        // maps no page, which is the table one level down. `table_index`
        // returns less than 512.
        let entry = unsafe { tables.read(table, table_index(address, level)) };
        if entry & PRESENT == 0 || has_reserved_bits(entry, level) {
            return None;
        }
        rights = rights.and(entry);
        if maps_page(entry, level) {
            return Some(mapped_page(entry, level, address, rights));
        }
        table = entry & ADDRESS;
        level -= 1;
    }
}

/// Calls `f` with every page that is mapped, from the lowest address up.
///
/// `root` must be the top-level table of the hierarchy that `tables` reads.
pub(super) fn visit(tables: &impl Tables, root: u64, f: &mut impl FnMut(MappedPage)) {
    visit_table(tables, root, 4, 0, Rights::ALL, f);
}

/// Calls `f` with every page that is mapped through the table at `table`. The
/// table is at `level` and covers the addresses from `start` on. `rights` are
/// the rights of the entries that lead to it.
fn visit_table(
    tables: &impl Tables,
    table: u64,
    level: u32,
    start: u64,
    rights: Rights,
    f: &mut impl FnMut(MappedPage),
) {
    for index in 0..ENTRIES {
        // SAFETY: The caller passes the top-level table, or the address in a
        // present entry that maps no page, which is the table one level down.
        let entry = unsafe { tables.read(table, index) };
        if entry & PRESENT == 0 || has_reserved_bits(entry, level) {
            continue;
        }
        let address = canonical(start | (index as u64) << shift(level));
        let rights = rights.and(entry);
        if maps_page(entry, level) {
            f(mapped_page(entry, level, address, rights));
        } else {
            visit_table(tables, entry & ADDRESS, level - 1, address, rights, f);
        }
    }
}

/// Whether a present entry at `level` maps a page, instead of pointing to a
/// table.
const fn maps_page(entry: u64, level: u32) -> bool {
    level == 1 || entry & LARGE != 0
}

/// Whether `entry` at `level` has a bit set that must be 0: the large page bit
/// at level 4, or a low address bit of a large page, except the PAT bit.
///
/// Four more kinds are reserved on some CPUs only, and not checked here:
/// address bits above the limit of the CPU, the large page bit at level 3 if
/// the CPU has no 1 GiB pages, the no-execute bit if it is turned off, and bit
/// 8 at level 4 on AMD CPUs.
const fn has_reserved_bits(entry: u64, level: u32) -> bool {
    if level == 1 || entry & LARGE == 0 {
        return false;
    }
    let low_address_bits = ADDRESS & ((1 << shift(level)) - 1);
    level == 4 || entry & low_address_bits & !(1 << PAT_HIGH_SHIFT_LARGE) != 0
}

/// The page that `entry` at `level` maps for `address`.
fn mapped_page(entry: u64, level: u32, address: u64, rights: Rights) -> MappedPage {
    let size = 1 << shift(level);
    let pat_high_shift = if level == 1 {
        PAT_HIGH_SHIFT
    } else {
        PAT_HIGH_SHIFT_LARGE
    };
    let pat_low = (entry >> PAT_LOW_SHIFT) & 0b11;
    let pat_high = (entry >> pat_high_shift) & 1;
    MappedPage {
        address: address & !(size - 1),
        // The lowest address bits of a large page's entry have another use.
        physical: entry & ADDRESS & !(size - 1),
        size,
        writable: rights.writable,
        executable: rights.executable,
        user: rights.user,
        pat_entry: ((pat_high << 2) | pat_low) as u8,
    }
}

/// What the entries on the way to a page allow. The CPU allows only what
/// every one of them allows.
#[derive(Clone, Copy)]
struct Rights {
    writable: bool,
    executable: bool,
    user: bool,
}

impl Rights {
    /// Before the first entry, everything is allowed.
    const ALL: Self = Self {
        writable: true,
        executable: true,
        user: true,
    };

    /// The rights after one more entry.
    const fn and(self, entry: u64) -> Self {
        Self {
            writable: self.writable && entry & WRITABLE != 0,
            executable: self.executable && entry & NO_EXECUTE == 0,
            user: self.user && entry & USER != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::PAGE_SIZE;
    use super::super::fixtures::{FakeTables, KERNEL, LEVEL_1, LEVEL_2, LEVEL_3, ROOT, hierarchy};
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn table(fake: &mut FakeTables, address: u64) -> &mut [u64; ENTRIES] {
        fake.tables.get_mut(&address).unwrap()
    }

    #[test]
    fn indices_split_the_address() {
        let address = 0xffff_ffff_8020_3000;
        let indices: Vec<usize> = (1..=4).rev().map(|l| table_index(address, l)).collect();
        assert_eq!(indices, [511, 510, 1, 3]);
    }

    #[test]
    fn walk_returns_the_table_at_each_level() {
        let fake = hierarchy();
        let tables = [1, 2, 3, 4].map(|level| walk(&fake, ROOT, KERNEL, level));
        assert_eq!(tables, [Ok(LEVEL_1), Ok(LEVEL_2), Ok(LEVEL_3), Ok(ROOT)]);
        assert_eq!(walk(&fake, ROOT, 0, 3), Err(Error::NotMapped));
    }

    #[test]
    fn find_follows_the_tables() {
        let fake = hierarchy();
        let page = find(&fake, ROOT, KERNEL + 0x123).unwrap();
        assert_eq!(
            page,
            MappedPage {
                address: KERNEL,
                physical: 0x10_0000,
                size: PAGE_SIZE,
                writable: true,
                executable: true,
                user: false,
                pat_entry: 0,
            }
        );
        assert_eq!(page.translate(KERNEL + 0x123), 0x10_0123);
        assert_eq!(find(&fake, ROOT, KERNEL + PAGE_SIZE), None);
        // The same table indices, but not an address that the CPU accepts.
        assert_eq!(find(&fake, ROOT, KERNEL & 0xffff_ffff_ffff), None);
    }

    #[test]
    fn find_reads_all_three_page_sizes() {
        let mut fake = hierarchy();
        // In both large entries, bit 12 is the PAT bit and not part of the
        // address. A write-combining page also has bit 3 set.
        table(&mut fake, LEVEL_2)[1] = 0x4020_0000 | LARGE | PRESENT | 1 << 12 | 1 << 3;
        table(&mut fake, LEVEL_3)[511] = 0x8000_0000 | LARGE | PRESENT | 1 << 12 | 1 << 3;
        // Bit 7 of a large entry says that the page is large, so it must not
        // count as the PAT bit.
        table(&mut fake, LEVEL_2)[2] = 0x4040_0000 | LARGE | PRESENT | 1 << 3;
        // In a small entry, bit 12 is part of the address, and bit 7 is the
        // PAT bit.
        table(&mut fake, LEVEL_1)[2] = 0x1000 | PRESENT | 1 << 7 | 1 << 4;
        // The address ends at bit 51. Bits 52 to 62 are not part of it.
        table(&mut fake, LEVEL_1)[3] = 0x7fff_ffff_ffff_f000 | PRESENT;

        let fields = |address| {
            let page = find(&fake, ROOT, address).unwrap();
            (page.address, page.physical, page.size, page.pat_entry)
        };
        let small = KERNEL + 2 * PAGE_SIZE;
        assert_eq!(fields(small + 8), (small, 0x1000, PAGE_SIZE, 6));
        let highest = 0x000f_ffff_ffff_f000;
        let next = small + PAGE_SIZE;
        assert_eq!(fields(next), (next, highest, PAGE_SIZE, 0));
        let large = KERNEL + 0x20_0000;
        assert_eq!(fields(large + 0x1234), (large, 0x4020_0000, 0x20_0000, 5));
        let without_pat = KERNEL + 0x40_0000;
        assert_eq!(
            fields(without_pat),
            (without_pat, 0x4040_0000, 0x20_0000, 1)
        );
        let huge = KERNEL + GIB;
        assert_eq!(fields(huge + 0x1234_5678), (huge, 0x8000_0000, GIB, 5));
    }

    #[test]
    fn an_entry_with_a_reserved_bit_maps_nothing() {
        let large = 0x4000_0000 | LARGE | PRESENT;
        for (level, address, entry) in [
            (4, ROOT, LEVEL_3 | LARGE | PRESENT),
            (3, LEVEL_3, large | 1 << 13),
            (3, LEVEL_3, large | 1 << 29),
            (2, LEVEL_2, large | 1 << 13),
            (2, LEVEL_2, large | 1 << 20),
        ] {
            let mut fake = hierarchy();
            table(&mut fake, address)[table_index(KERNEL, level)] = entry;
            assert_eq!(find(&fake, ROOT, KERNEL), None, "{level} {entry:#x}");
            let mut pages = 0;
            visit(&fake, ROOT, &mut |_| pages += 1);
            assert_eq!(pages, 0, "{level} {entry:#x}");
        }
        // Bit 29 is a normal address bit in a 2 MiB page.
        let mut fake = hierarchy();
        table(&mut fake, LEVEL_2)[table_index(KERNEL, 2)] = large | 1 << 29;
        assert_eq!(find(&fake, ROOT, KERNEL).unwrap().physical, 0x6000_0000);
    }

    #[test]
    fn find_combines_the_rights_of_every_level() {
        let rights = |change: &dyn Fn(&mut FakeTables)| {
            let mut fake = hierarchy();
            change(&mut fake);
            let page = find(&fake, ROOT, KERNEL).unwrap();
            (page.writable, page.executable, page.user)
        };
        assert_eq!(rights(&|_| {}), (true, true, false));
        // The user bit is bit 2.
        let all_user = |fake: &mut FakeTables| {
            for table in fake.tables.values_mut() {
                table.iter_mut().for_each(|entry| *entry |= 1 << 2);
            }
        };
        assert_eq!(rights(&all_user), (true, true, true));
        for (level, address) in [(4, ROOT), (3, LEVEL_3), (2, LEVEL_2), (1, LEVEL_1)] {
            let index = table_index(KERNEL, level);
            let no_execute = rights(&|fake| table(fake, address)[index] |= NO_EXECUTE);
            assert_eq!(no_execute, (true, false, false), "level {level}");
            let read_only = rights(&|fake| table(fake, address)[index] &= !WRITABLE);
            assert_eq!(read_only, (false, true, false), "level {level}");
            let not_user = rights(&|fake| {
                all_user(fake);
                table(fake, address)[index] &= !(1 << 2);
            });
            assert_eq!(not_user, (true, true, false), "level {level}");
        }
    }

    #[test]
    fn visit_returns_every_page_once_in_order() {
        let mut fake = hierarchy();
        table(&mut fake, LEVEL_1)[511] = 0x5000 | PRESENT;
        table(&mut fake, LEVEL_2)[1] = 0x20_0000 | LARGE | PRESENT;
        table(&mut fake, LEVEL_3)[511] = 0x4000_0000 | LARGE | PRESENT;
        // An address in the lower half, and an entry that is not present.
        table(&mut fake, ROOT)[0] = LEVEL_3 | PRESENT;
        table(&mut fake, LEVEL_1)[5] = 0x7000 | WRITABLE;

        let mut pages = Vec::new();
        visit(&fake, ROOT, &mut |page| pages.push(page));
        let low = KERNEL & 0x7f_ffff_ffff;
        let expected: Vec<u64> = [low, KERNEL]
            .iter()
            .flat_map(|start| [0, 0x1f_f000, 0x20_0000, GIB].map(|offset| start + offset))
            .collect();
        let addresses: Vec<u64> = pages.iter().map(|page| page.address).collect();
        assert_eq!(addresses, expected);
        for page in pages {
            assert_eq!(find(&fake, ROOT, page.address), Some(page));
        }
    }
}
