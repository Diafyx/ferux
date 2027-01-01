//! The address space: every range of addresses that Ferux maps, and why.

#![forbid(unsafe_code)]

use core::iter;
use core::ops::Range;

use super::entry::{Access, Cache};
use super::image::Image;
use super::walk::table_index;
use super::{Hex, InitError, PAGE_SIZE};
use crate::boot::{MemoryKind, MemoryRegion};

/// The start of the higher half of the address space. The lower half is for
/// programs, so nothing in it is mapped.
const HIGHER_HALF: u64 = 0xffff_8000_0000_0000;

/// The direct map must end here or below. The last 1 TiB of the address space
/// is for other ranges: [`KERNEL_PAGES`] and the kernel image.
const DIRECT_MAP_END: u64 = 0xffff_ff00_0000_0000;

/// The addresses for kernel memory and device registers, which `pages` maps
/// while the kernel runs. The bitmap of the free pages takes 32 KiB for each GiB.
///
/// The range has entry 510 of the top-level table to itself, which covers 512
/// GiB. So it can grow without a new entry there.
pub(super) const KERNEL_PAGES: Range<u64> = DIRECT_MAP_END..DIRECT_MAP_END + 1024 * 1024 * 1024;

const _: () = assert!(table_index(KERNEL_PAGES.start, 4) == 510);
const _: () = assert!(table_index(KERNEL_PAGES.end - 1, 4) == 510);

/// The most physical address bits that a page table entry has room for.
const MAX_PHYSICAL_BITS: u32 = 52;

/// A range of addresses to map. Every value is a multiple of the page size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mapping {
    /// The first virtual address.
    pub(super) address: u64,
    /// The physical address that it maps to. The rest follows in a row.
    pub(super) physical: u64,
    /// The length in bytes.
    pub(super) length: u64,
    pub(super) access: Access,
    pub(super) cache: Cache,
    /// Whether to use large pages where they fit.
    pub(super) large: bool,
}

/// Everything that Ferux maps when it switches to its own page tables. No other
/// address is mapped then.
///
/// - The *direct map*: usable memory, bootloader-reclaimable memory, the
///   framebuffer, the modules and the kernel image, at a fixed offset from
///   their physical addresses. Never executable.
/// - The kernel image, with the access of each segment.
pub(super) struct AddressSpace<'a, R> {
    /// The physical memory map.
    pub(super) regions: R,
    /// The virtual address of physical address 0 in the direct map.
    pub(super) direct_map: u64,
    pub(super) image: &'a Image,
    /// The virtual address of the kernel image.
    pub(super) image_start: u64,
    /// The physical address of the kernel image.
    pub(super) image_physical: u64,
    /// The physical addresses of the framebuffer, as whole pages, if there is
    /// one that Ferux draws on.
    pub(super) framebuffer: Option<Range<u64>>,
    /// The physical addresses of the modules, as whole pages. Some may be
    /// empty.
    pub(super) modules: &'a [Range<u64>],
    /// Whether the image page at a virtual address stays unmapped, such as a
    /// guard page.
    pub(super) left_out: &'a dyn Fn(u64) -> bool,
}

impl<R: Iterator<Item = MemoryRegion> + Clone> AddressSpace<'_, R> {
    /// Checks that every address can be mapped, on a CPU with
    /// `physical_bits` bits in a physical address.
    pub(super) fn validate(&self, physical_bits: u32) -> Result<(), InitError> {
        if self.direct_map < HIGHER_HALF || !self.direct_map.is_multiple_of(PAGE_SIZE) {
            return Err(InitError::DirectMapOutOfRange);
        }
        let limit = 1u64 << physical_bits.min(MAX_PHYSICAL_BITS);
        let room = DIRECT_MAP_END.saturating_sub(self.direct_map);
        let regions = self
            .direct_mapped_regions()
            .map(|region| region.base..region.base.saturating_add(region.length));
        let image_pages = self.image.pages().map(|(address, _)| {
            let start = self
                .image_physical
                .saturating_add(address - self.image_start);
            start..start.saturating_add(PAGE_SIZE)
        });
        let ranges = regions
            .chain(self.framebuffer.clone())
            .chain(self.modules.iter().cloned())
            .chain(image_pages);
        for range in ranges {
            if !(range.start | range.end).is_multiple_of(PAGE_SIZE) {
                return Err(InitError::UnalignedMemory(Hex(range.start)));
            }
            if range.end > limit {
                return Err(InitError::AddressTooHigh(Hex(range.start)));
            }
            if range.end > room {
                return Err(InitError::DirectMapOutOfRange);
            }
        }
        Ok(())
    }

    /// Calls `f` with every mapping, and stops at the first error.
    ///
    /// The addresses must have passed [`AddressSpace::validate`].
    pub(super) fn for_each<E>(
        &self,
        mut f: impl FnMut(&Mapping) -> Result<(), E>,
    ) -> Result<(), E> {
        for region in self.direct_mapped_regions() {
            f(&Mapping {
                address: self.direct_map + region.base,
                physical: region.base,
                length: region.length,
                access: Access::Writable,
                cache: Cache::WriteBack,
                large: true,
            })?;
        }
        if let Some(framebuffer) = &self.framebuffer {
            f(&Mapping {
                address: self.direct_map + framebuffer.start,
                physical: framebuffer.start,
                length: framebuffer.end - framebuffer.start,
                access: Access::Writable,
                cache: Cache::WriteCombining,
                large: true,
            })?;
        }
        // There are shared references to the modules, so nothing may write to
        // them.
        for module in self.modules.iter().filter(|module| !module.is_empty()) {
            f(&Mapping {
                address: self.direct_map + module.start,
                physical: module.start,
                length: module.end - module.start,
                access: Access::ReadOnly,
                cache: Cache::WriteBack,
                large: true,
            })?;
        }
        for (address, access) in self.image.pages() {
            if (self.left_out)(address) {
                continue;
            }
            let physical = self.image_physical + (address - self.image_start);
            // The same memory must not be writable through the direct map if
            // it is read-only in the image.
            let direct_access = match access {
                Access::Writable => Access::Writable,
                Access::ReadOnly | Access::Executable => Access::ReadOnly,
            };
            let mappings = iter::once((address, access))
                .chain(iter::once((self.direct_map + physical, direct_access)));
            for (address, access) in mappings {
                f(&Mapping {
                    address,
                    physical,
                    length: PAGE_SIZE,
                    access,
                    cache: Cache::WriteBack,
                    large: false,
                })?;
            }
        }
        Ok(())
    }

    /// The regions that are in the direct map as a whole. The kernel image, the
    /// modules and the framebuffer are not among them, because the memory map
    /// does not say exactly where they are.
    fn direct_mapped_regions(&self) -> impl Iterator<Item = MemoryRegion> {
        self.regions.clone().filter(|region| match region.kind {
            // The frame allocator hands out usable memory, and reclaimable
            // memory once nothing needs the bootloader's data.
            MemoryKind::Usable | MemoryKind::BootloaderReclaimable => true,
            MemoryKind::Reserved
            | MemoryKind::AcpiReclaimable
            | MemoryKind::AcpiNvs
            | MemoryKind::BadMemory
            | MemoryKind::ExecutableAndModules
            | MemoryKind::Framebuffer
            | MemoryKind::ReservedMapped
            | MemoryKind::Unknown(_) => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{
        DIRECT_MAP, FRAMEBUFFER, IMAGE, IMAGE_PHYSICAL, Plan, STACK_GUARD, region,
    };
    use super::*;

    fn mappings(plan: &Plan) -> Vec<Mapping> {
        let mut mappings = Vec::new();
        plan.with_space(|space| {
            space.for_each(|mapping| {
                mappings.push(mapping.clone());
                Ok::<(), ()>(())
            })
        })
        .unwrap();
        mappings
    }

    fn validate(plan: &Plan) -> Result<(), InitError> {
        plan.with_space(|space| space.validate(40))
    }

    #[test]
    fn only_the_kinds_that_ferux_uses_are_mapped() {
        use MemoryKind::*;
        let kinds = [
            Usable,
            Reserved,
            AcpiReclaimable,
            AcpiNvs,
            BadMemory,
            BootloaderReclaimable,
            ExecutableAndModules,
            Framebuffer,
            ReservedMapped,
            Unknown(9),
        ];
        let mut plan = Plan::new(Vec::new());
        plan.framebuffer = None;
        let image_mappings = mappings(&plan).len();
        for kind in kinds {
            plan.regions = vec![region(0x10_0000, 0x3000, kind)];
            let mapped = mappings(&plan).len() - image_mappings;
            let expected = matches!(kind, Usable | BootloaderReclaimable);
            assert_eq!(mapped, usize::from(expected), "{kind:?}");
        }
    }

    #[test]
    fn regions_and_the_framebuffer_are_in_the_direct_map() {
        let plan = Plan::new(vec![region(0x10_0000, 0x3000, MemoryKind::Usable)]);
        let mappings = mappings(&plan);
        let usable = Mapping {
            address: DIRECT_MAP + 0x10_0000,
            physical: 0x10_0000,
            length: 0x3000,
            access: Access::Writable,
            cache: Cache::WriteBack,
            large: true,
        };
        let framebuffer = Mapping {
            address: DIRECT_MAP + FRAMEBUFFER.start,
            physical: FRAMEBUFFER.start,
            length: FRAMEBUFFER.end - FRAMEBUFFER.start,
            cache: Cache::WriteCombining,
            ..usable.clone()
        };
        assert_eq!(mappings[..2], [usable, framebuffer]);
    }

    #[test]
    fn modules_are_read_only_in_the_direct_map() {
        let mut plan = Plan::new(Vec::new());
        plan.framebuffer = None;
        let image_mappings = mappings(&plan).len();
        plan.modules = vec![0x40_0000..0x80_1000, 0..0, 0x10_0000..0x10_1000];
        let mappings = mappings(&plan);
        let module = |physical, length| Mapping {
            address: DIRECT_MAP + physical,
            physical,
            length,
            access: Access::ReadOnly,
            cache: Cache::WriteBack,
            large: true,
        };
        let expected = [module(0x40_0000, 0x40_1000), module(0x10_0000, 0x1000)];
        assert_eq!(mappings[..2], expected);
        assert_eq!(mappings.len(), 2 + image_mappings, "nothing if empty");
    }

    #[test]
    fn every_image_page_has_its_access_at_both_addresses() {
        let plan = Plan::new(Vec::new());
        let mappings = mappings(&plan);
        // The offset of a page in the image, the access there, and the access
        // in the direct map.
        for (offset, access, direct_access) in [
            (0, Access::ReadOnly, Access::ReadOnly),
            (0x6000, Access::Executable, Access::ReadOnly),
            (0x1_1000, Access::ReadOnly, Access::ReadOnly),
            (0x1_3000, Access::Writable, Access::Writable),
        ] {
            let physical = IMAGE_PHYSICAL + offset;
            let found: Vec<_> = mappings
                .iter()
                .filter(|mapping| mapping.physical == physical)
                .map(|mapping| (mapping.address, mapping.length, mapping.access))
                .collect();
            let expected = [
                (IMAGE.start + offset, PAGE_SIZE, access),
                (DIRECT_MAP + physical, PAGE_SIZE, direct_access),
            ];
            assert_eq!(found, expected, "offset {offset:#x}");
        }
        assert!(mappings.iter().all(|mapping| {
            mapping.access != Access::Executable || IMAGE.contains(&mapping.address)
        }));
    }

    #[test]
    fn left_out_pages_are_missing_at_both_addresses() {
        let plan = Plan::new(Vec::new());
        assert_eq!(plan.left_out, [STACK_GUARD]);
        let physical = IMAGE_PHYSICAL + (STACK_GUARD - IMAGE.start);
        let mappings = mappings(&plan);
        // The framebuffer, and every image page but one, twice.
        assert_eq!(mappings.len(), 1 + 2 * 0x34);
        assert!(mappings.iter().all(|mapping| mapping.physical != physical));
    }

    #[test]
    fn addresses_that_cannot_be_mapped_are_refused() {
        let with_region = |base, length| {
            let mut plan = Plan::new(vec![region(base, length, MemoryKind::Usable)]);
            plan.framebuffer = None;
            validate(&plan)
        };
        assert_eq!(with_region(0x10_0000, 0x1000), Ok(()));
        let unaligned = |base| Err(InitError::UnalignedMemory(Hex(base)));
        assert_eq!(with_region(0x10_0001, 0xfff), unaligned(0x10_0001));
        assert_eq!(with_region(0x10_0000, 0x1001), unaligned(0x10_0000));
        // The CPU in this test has 40 physical address bits.
        assert_eq!(with_region((1 << 40) - 0x1000, 0x1000), Ok(()));
        let too_high = |base| Err(InitError::AddressTooHigh(Hex(base)));
        assert_eq!(with_region(1 << 40, 0x1000), too_high(1 << 40));
        let last = u64::MAX - 0xfff;
        assert_eq!(with_region(last, 0x1000), unaligned(last), "ends at 2^64");

        // Regions of other kinds are not mapped, so they may be anywhere.
        let reserved = region(0xfd_0000_0001, 0x3_0000_0000, MemoryKind::Reserved);
        assert_eq!(validate(&Plan::new(vec![reserved])), Ok(()));

        let with_module = |module| {
            let mut plan = Plan::new(Vec::new());
            plan.modules = vec![0..0, module];
            validate(&plan)
        };
        assert_eq!(with_module((1 << 40) - 0x1000..1 << 40), Ok(()));
        assert_eq!(with_module(1 << 40..(1 << 40) + 0x1000), too_high(1 << 40));
        assert_eq!(with_module(0x1000..0x1800), unaligned(0x1000));

        let mut plan = Plan::new(Vec::new());
        plan.image_physical = 0x10_0800;
        assert_eq!(validate(&plan), unaligned(0x10_0800));
        plan.image_physical = 1 << 40;
        assert_eq!(validate(&plan), too_high(1 << 40));
    }

    #[test]
    fn a_direct_map_outside_its_range_is_refused() {
        let with_direct_map = |direct_map| {
            let mut plan = Plan::new(vec![region(0, 0x20_0000, MemoryKind::Usable)]);
            plan.direct_map = direct_map;
            validate(&plan)
        };
        let refused = Err(InitError::DirectMapOutOfRange);
        assert_eq!(with_direct_map(HIGHER_HALF), Ok(()));
        assert_eq!(with_direct_map(HIGHER_HALF + 0x1000), Ok(()));
        assert_eq!(with_direct_map(HIGHER_HALF + 0x800), refused);
        assert_eq!(with_direct_map(0), refused);
        // The framebuffer is the highest address in this plan.
        let highest = DIRECT_MAP_END - FRAMEBUFFER.end;
        assert_eq!(with_direct_map(highest), Ok(()));
        assert_eq!(with_direct_map(highest + 0x1000), refused);
        assert_eq!(with_direct_map(u64::MAX - 0xfff), refused);
    }
}
