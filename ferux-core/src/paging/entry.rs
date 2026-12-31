//! The entries of page tables: what their bits mean.
//!
//! [`leaf`] makes the entry that maps a page, from an [`Access`] and a
//! [`Cache`] type. No [`Access`] is both writable and executable, so Ferux
//! cannot make an entry for such a page.
//!
//! Only `user_leaf` and `user_table_entry` make entries that are open to code in
//! ring 3. They are for the memory of programs. The tables of the kernel use
//! [`leaf`] and [`table_entry`], which cannot set the bit for that.

#![forbid(unsafe_code)]

use super::{LARGE_PAGE_SIZE, PAGE_SIZE};

/// Entry bit: the entry is used.
pub(super) const PRESENT: u64 = 1 << 0;
/// Entry bit: writes are allowed.
pub(super) const WRITABLE: u64 = 1 << 1;
/// Entry bit: code in ring 3 may use the page, if the entries at all levels have
/// it. The entries for the kernel never do.
pub(super) const USER: u64 = 1 << 2;
/// Entry bit at levels 3 and 2: the entry maps a large page.
pub(super) const LARGE: u64 = 1 << 7;
/// Entry bit: instructions may not be fetched from the page.
pub(super) const NO_EXECUTE: u64 = 1 << 63;
/// The bits of an entry that hold a physical address. In an entry that maps a
/// large page, the lowest of them are not part of the address: bit 12 is the
/// PAT bit.
pub(super) const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// The position of the two lower bits of the PAT entry number, in every entry
/// that maps a page.
pub(super) const PAT_LOW_SHIFT: u32 = 3;
/// The position of the highest bit of the PAT entry number, for a 4 KiB page.
pub(super) const PAT_HIGH_SHIFT: u32 = 7;
/// The position of the highest bit of the PAT entry number, for a large page.
/// Bit 7 marks the large page itself.
pub(super) const PAT_HIGH_SHIFT_LARGE: u32 = 12;

/// What may be done with a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Read, for constants.
    ReadOnly,
    /// Read and write, for variables and memory.
    Writable,
    /// Read and run, for code.
    Executable,
}

/// How the CPU caches a page. The value is the number of the entry in the
/// page attribute table (PAT) that the page uses. Limine sets up the PAT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Cache {
    /// For normal memory.
    WriteBack = 0,
    /// For device registers: every access goes to the device.
    Uncached = 3,
    /// For the framebuffer: writes are collected and sent together.
    WriteCombining = 5,
}

impl Cache {
    /// Every type that Ferux uses.
    pub(super) const ALL: [Self; 3] = [Self::WriteBack, Self::Uncached, Self::WriteCombining];

    /// Whether `pat`, the value of the PAT register, has this type in the
    /// entry that this type uses.
    pub(super) const fn is_set_in(self, pat: u64) -> bool {
        let memory_type = match self {
            Self::WriteBack => 6,
            Self::Uncached => 0,
            Self::WriteCombining => 1,
        };
        (pat >> (8 * self as u64)) & 0x7 == memory_type
    }
}

/// The page sizes that Ferux uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Size {
    /// 4 KiB, mapped by a page table.
    Small,
    /// 2 MiB, mapped by a table at level 2.
    Large,
}

impl Size {
    /// The size in bytes.
    pub(super) const fn bytes(self) -> u64 {
        match self {
            Self::Small => PAGE_SIZE,
            Self::Large => LARGE_PAGE_SIZE,
        }
    }

    /// The level of the table whose entry maps a page of this size.
    pub(super) const fn level(self) -> u32 {
        match self {
            Self::Small => 1,
            Self::Large => 2,
        }
    }
}

/// The entry that points to the table at `table`. It does not limit what the
/// kernel may do, so the entries below it decide what is allowed there.
pub(super) const fn table_entry(table: u64) -> u64 {
    table | PRESENT | WRITABLE
}

/// The entry that maps the page at the physical address `physical`, which
/// must be a multiple of the page size.
pub(super) const fn leaf(physical: u64, access: Access, cache: Cache, size: Size) -> u64 {
    let access = match access {
        Access::ReadOnly => NO_EXECUTE,
        Access::Writable => WRITABLE | NO_EXECUTE,
        Access::Executable => 0,
    };
    let (large, pat_high_shift) = match size {
        Size::Small => (0, PAT_HIGH_SHIFT),
        Size::Large => (LARGE, PAT_HIGH_SHIFT_LARGE),
    };
    let pat_entry = cache as u64;
    let cache = ((pat_entry & 0b11) << PAT_LOW_SHIFT) | ((pat_entry >> 2) << pat_high_shift);
    physical | PRESENT | access | large | cache
}

/// The entry that points to the table at `table`, in the tables of a program. As
/// for [`table_entry`], the entries below it decide what is allowed there.
#[cfg(any(target_os = "none", test))]
pub(super) const fn user_table_entry(table: u64) -> u64 {
    table_entry(table) | USER
}

/// The entry that maps a page of a program to the frame at `physical`. Programs
/// have only small pages of normal memory.
#[cfg(any(target_os = "none", test))]
pub(super) const fn user_leaf(physical: u64, access: Access) -> u64 {
    leaf(physical, access, Cache::WriteBack, Size::Small) | USER
}

/// A page that page tables map, and what the CPU allows there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedPage {
    /// The virtual address of the start of the page.
    pub address: u64,
    /// The physical address of the start of the page.
    pub physical: u64,
    /// The size in bytes: 4 KiB, 2 MiB or 1 GiB.
    pub size: u64,
    /// Whether the kernel can write to the page.
    pub writable: bool,
    /// Whether the kernel can run code from the page.
    pub executable: bool,
    /// Whether code in ring 3 can use the page.
    pub user: bool,
    /// The number of the PAT entry that sets the caching type.
    pub pat_entry: u8,
}

impl MappedPage {
    /// Returns the physical address that `address`, which must be in this
    /// page, maps to.
    pub fn translate(&self, address: u64) -> u64 {
        self.physical + (address - self.address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_have_the_bits_from_the_manual() {
        use Access::{Executable, ReadOnly, Writable};
        use Cache::{Uncached, WriteBack, WriteCombining};
        use Size::{Large, Small};

        let entries = [
            // Device registers: present, writable, PWT, PCD, no-execute.
            (
                0xfee0_0000,
                Writable,
                Uncached,
                Small,
                0x8000_0000_fee0_001b,
            ),
            // The framebuffer: PWT and the PAT bit, which is bit 7 for a
            // small page and bit 12 for a large one.
            (
                0x8000_0000,
                Writable,
                WriteCombining,
                Small,
                0x8000_0000_8000_008b,
            ),
            (
                0x8000_0000,
                Writable,
                WriteCombining,
                Large,
                0x8000_0000_8000_108b,
            ),
            (
                0x0020_0000,
                Writable,
                WriteBack,
                Large,
                0x8000_0000_0020_0083,
            ),
            (0x0010_0000, Executable, WriteBack, Small, 0x0010_0001),
            (
                0x0010_0000,
                ReadOnly,
                WriteBack,
                Small,
                0x8000_0000_0010_0001,
            ),
        ];
        for (physical, access, cache, size, expected) in entries {
            let entry = leaf(physical, access, cache, size);
            assert_eq!(entry, expected, "{access:?} {cache:?} {size:?}");
        }
        assert_eq!(table_entry(0x4000), 0x4003);

        let user_entries = [
            (ReadOnly, 0x8000_0000_0010_0005),
            (Writable, 0x8000_0000_0010_0007),
            (Executable, 0x0010_0005),
        ];
        for (access, expected) in user_entries {
            assert_eq!(user_leaf(0x0010_0000, access), expected, "{access:?}");
        }
        assert_eq!(user_table_entry(0x4000), 0x4007);
    }

    #[test]
    fn no_access_is_writable_and_executable() {
        for access in [Access::ReadOnly, Access::Writable, Access::Executable] {
            for size in [Size::Small, Size::Large] {
                let entry = leaf(0, access, Cache::WriteBack, size);
                assert!(entry & WRITABLE == 0 || entry & NO_EXECUTE != 0);
            }
            let entry = user_leaf(0, access);
            assert!(entry & WRITABLE == 0 || entry & NO_EXECUTE != 0);
        }
    }

    #[test]
    fn entries_for_the_kernel_are_closed_to_user_mode() {
        for access in [Access::ReadOnly, Access::Writable, Access::Executable] {
            for cache in Cache::ALL {
                for size in [Size::Small, Size::Large] {
                    assert_eq!(leaf(0, access, cache, size) & USER, 0);
                }
            }
        }
        assert_eq!(table_entry(0) & USER, 0);
    }

    #[test]
    fn the_pat_must_have_the_type_in_the_right_entry() {
        let types = |pat| Cache::ALL.map(|cache| cache.is_set_in(pat));
        // Limine's layout: WB, WT, UC-, UC, WP, WC.
        assert_eq!(types(0x0000_0105_0007_0406), [true, true, true]);
        // The power-on layout: WB, WT, UC-, UC, repeated.
        assert_eq!(types(0x0007_0406_0007_0406), [true, true, false]);
        // Entry 3 set to write-back.
        assert_eq!(types(0x0000_0105_0607_0406), [true, false, true]);
        // Entry 0 set to uncached.
        assert_eq!(types(0x0000_0105_0007_0400), [false, true, true]);
    }
}
