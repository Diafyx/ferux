//! The entries of page tables: what their bits mean, and what is known about
//! the page that an entry maps.

#![forbid(unsafe_code)]

/// Entry bit: the entry is used.
pub(super) const PRESENT: u64 = 1 << 0;
/// Entry bit: writes are allowed.
pub(super) const WRITABLE: u64 = 1 << 1;
/// Entry bit: code in ring 3 may use the page. Ferux never sets it.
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

/// The entry that points to the table at `table`. It does not limit what the
/// kernel may do, so the entries below it decide what is allowed there.
pub(super) const fn table_entry(table: u64) -> u64 {
    table | PRESENT | WRITABLE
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
