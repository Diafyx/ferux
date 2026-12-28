//! Comparing the new tables with the ones that the CPU uses.
//!
//! This is the last check before the CPU gets the new tables. A mistake there
//! can reset the machine without a message. The tables are checked against
//! the plan before, but the plan itself can be wrong: a segment that ends one
//! page early, code that is not executable, memory that nobody thought of.
//!
//! So this check does not use the plan. It asks what the kernel can do now, on
//! the tables that Limine built, and what the code that runs now needs. Do not
//! use `Image` or `AddressSpace` here.

use core::ops::Range;

use super::entry::Cache;
use super::image::{
    ADDRESS_FIELD, PROGRAM_HEADER_SIZE, PROGRAM_HEADERS_FIELD, PT_GNU_RELRO, PT_LOAD, SIZE_FIELD,
    u32_at, u64_at,
};
use super::walk::{Tables, find};
use super::{MappedPage, PAGE_SIZE};

/// How the kernel uses some memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Use {
    Read,
    Write,
    Execute,
}

/// Compares two sets of page tables.
pub(super) struct Comparison<'a, Old, New> {
    /// The tables that the CPU uses, and their top-level table.
    pub(super) old: &'a Old,
    pub(super) old_root: u64,
    /// The new tables, and their top-level table.
    pub(super) new: &'a New,
    pub(super) new_root: u64,
    /// The offset of the direct map, in both sets of tables.
    pub(super) direct_map: u64,
}

impl<Old: Tables, New: Tables> Comparison<'_, Old, New> {
    /// Checks that memory in use stays usable: every page in `addresses` leads
    /// to the same physical address as before, with the caching type `cache`
    /// as before, and with the right that `usage` needs.
    ///
    /// The error is the address where this is not so.
    pub(super) fn memory(
        &self,
        addresses: Range<u64>,
        usage: Use,
        cache: Cache,
    ) -> Result<(), u64> {
        let mut address = addresses.start;
        while address < addresses.end {
            let old = find(self.old, self.old_root, address).ok_or(address)?;
            let new = find(self.new, self.new_root, address).ok_or(address)?;
            let allowed = match usage {
                Use::Read => true,
                Use::Write => new.writable,
                Use::Execute => new.executable,
            };
            let same = new.translate(address) == old.translate(address)
                && new.pat_entry == cache as u8
                && old.pat_entry == cache as u8;
            if !allowed || !same || new.user {
                return Err(address);
            }
            // To the next page. The two may differ in size.
            let rest = |start: u64, size: u64| size - (address - start);
            let step = rest(old.address, old.size).min(rest(new.address, new.size));
            address = address.saturating_add(step);
        }
        Ok(())
    }

    /// Checks every page of the kernel image, which is at `image`. `headers`
    /// are its first bytes, up to the end of the program headers.
    ///
    /// Each page must lead to the same memory with the same rights as before.
    /// The only allowed differences are that constants with addresses in them
    /// become read-only, and that the pages at `stack_guards` are not mapped.
    ///
    /// The same memory also has an address in the direct map. There, a page
    /// must have the same write access as in the image, must never be
    /// executable, and must not be mapped if the image page is not.
    ///
    /// The error is the address where this is not so.
    pub(super) fn image(
        &self,
        image: Range<u64>,
        headers: &[u8],
        stack_guards: &[u64],
    ) -> Result<(), u64> {
        let start = image.start;
        let relro = relro_pages(headers, start).ok_or(start)?;
        // The bootloader loads the image in one piece. A wrong sum is no
        // address in the direct map, so it is found below.
        let first = find(self.old, self.old_root, start).ok_or(start)?;
        let direct_mapped = self.direct_map.wrapping_add(first.translate(start));
        for address in image.step_by(PAGE_SIZE as usize) {
            let old = find(self.old, self.old_root, address);
            let new = find(self.new, self.new_root, address);
            let correct = match (old, new) {
                (_, new) if stack_guards.contains(&address) => new.is_none(),
                // Another guard page, or a gap between two segments.
                (None, None) => true,
                (Some(old), Some(new)) => {
                    new.translate(address) == old.translate(address)
                        && new.size == PAGE_SIZE
                        && new.executable == old.executable
                        && new.writable == (old.writable && !relro.contains(&address))
                        && new.pat_entry == Cache::WriteBack as u8
                        && !new.user
                }
                (Some(_), None) | (None, Some(_)) => false,
            };
            if !correct {
                return Err(address);
            }
            let second = direct_mapped.wrapping_add(address - start);
            if !self.is_second_address(new, second) {
                return Err(second);
            }
        }
        Ok(())
    }

    /// Whether `second`, an address in the direct map, gives the right access
    /// to the memory of the image page `page`.
    fn is_second_address(&self, page: Option<MappedPage>, second: u64) -> bool {
        match (page, find(self.new, self.new_root, second)) {
            (None, None) => true,
            (Some(page), Some(direct)) => {
                direct.translate(second) == page.physical
                    && direct.writable == page.writable
                    && !direct.executable
                    && direct.pat_entry == Cache::WriteBack as u8
                    && !direct.user
            }
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

/// Returns the pages with constants that the loader wrote addresses into.
///
/// `Image` reads the same header. This is a second, simpler reading on
/// purpose, so that a mistake there does not hide itself.
fn relro_pages(headers: &[u8], image_start: u64) -> Option<Range<u64>> {
    let table = u64_at(headers, PROGRAM_HEADERS_FIELD)? as usize;
    let find_kind = |kind| {
        headers
            .get(table..)?
            .as_chunks::<PROGRAM_HEADER_SIZE>()
            .0
            .iter()
            .find(|&header| u32_at(header, 0) == Some(kind))
    };
    // The first segment starts at the start of the image.
    let first = u64_at(find_kind(PT_LOAD)?, ADDRESS_FIELD)?;
    let relro = find_kind(PT_GNU_RELRO)?;
    let offset = u64_at(relro, ADDRESS_FIELD)?.checked_sub(first)?;
    let start = image_start.checked_add(offset)?;
    let end = start.checked_add(u64_at(relro, SIZE_FIELD)?)?;
    Some(start - start % PAGE_SIZE..end.checked_next_multiple_of(PAGE_SIZE)?)
}

#[cfg(test)]
mod tests {
    use super::super::LARGE_PAGE_SIZE;
    use super::super::entry::{Access, NO_EXECUTE, PRESENT, USER, WRITABLE};
    use super::super::fixtures::{
        Built, DIRECT_MAP, FRAMEBUFFER, IMAGE, IMAGE_PHYSICAL, Plan, ProgramHeader, STACK_GUARD,
        elf_headers, region, release_program_headers, small_memory_map,
    };
    use super::*;
    use crate::boot::MemoryKind;

    /// Constants with addresses in them.
    const RELRO: Range<u64> = IMAGE.start + 0x1_1000..IMAGE.start + 0x1_3000;

    /// This bit in an entry gives the page another caching type.
    const CACHE_DISABLE: u64 = 1 << 4;

    /// Tables like the ones that Limine builds: the write flag of each segment
    /// decides, and the guard page is mapped.
    fn limine_tables() -> Built {
        let mut plan = Plan::new(small_memory_map());
        plan.image.segments[2].as_mut().unwrap().access = Access::Writable;
        plan.left_out.clear();
        plan.build().unwrap()
    }

    fn comparison<'a>(old: &'a Built, new: &'a Built) -> Comparison<'a, Built, Built> {
        Comparison {
            old,
            old_root: Built::START,
            new,
            new_root: Built::START,
            direct_map: DIRECT_MAP,
        }
    }

    /// Builds the tables of a plan with a mistake in it. The check against the
    /// plan passes. Returns what the comparison of the image finds.
    fn compare_image(change: impl FnOnce(&mut Plan)) -> Result<(), u64> {
        let old = limine_tables();
        let mut plan = Plan::new(small_memory_map());
        change(&mut plan);
        let new = plan.build().expect("the check against the plan passes");
        let headers = elf_headers(&release_program_headers());
        comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD])
    }

    /// As `compare_image`, for memory in the direct map.
    fn compare_memory(
        physical: Range<u64>,
        cache: Cache,
        change: impl FnOnce(&mut Plan),
    ) -> Result<(), u64> {
        let old = limine_tables();
        let mut plan = Plan::new(small_memory_map());
        change(&mut plan);
        let new = plan.build().expect("the check against the plan passes");
        let addresses = DIRECT_MAP + physical.start..DIRECT_MAP + physical.end;
        comparison(&old, &new).memory(addresses, Use::Write, cache)
    }

    #[test]
    fn good_tables_pass() {
        assert_eq!(compare_image(|_| {}), Ok(()));
        for region in small_memory_map() {
            if region.kind == MemoryKind::AcpiNvs {
                continue;
            }
            let memory = region.base..region.base + region.length;
            assert_eq!(compare_memory(memory, Cache::WriteBack, |_| {}), Ok(()));
        }
        let result = compare_memory(FRAMEBUFFER, Cache::WriteCombining, |_| {});
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_segment_that_ends_early_is_found() {
        let last_page = IMAGE.end - PAGE_SIZE;
        for (segment, page) in [(0, 0x5000), (1, 0x1_0000), (3, last_page - IMAGE.start)] {
            let result = compare_image(|plan| {
                plan.image.segments[segment].as_mut().unwrap().pages.end -= PAGE_SIZE;
            });
            assert_eq!(result, Err(IMAGE.start + page), "segment {segment}");
        }
    }

    #[test]
    fn a_segment_with_the_wrong_access_is_found() {
        use Access::{Executable, ReadOnly, Writable};
        for (segment, offset, access) in [
            (0, 0, Executable),
            (0, 0, Writable),
            (1, 0x6000, ReadOnly),
            (1, 0x6000, Writable),
            (2, 0x1_1000, Writable),
            (2, 0x1_1000, Executable),
            (3, 0x1_3000, ReadOnly),
        ] {
            let result = compare_image(|plan| {
                plan.image.segments[segment].as_mut().unwrap().access = access;
            });
            assert_eq!(result, Err(IMAGE.start + offset), "{segment} {access:?}");
        }
    }

    #[test]
    fn a_wrong_physical_address_of_the_image_is_found() {
        let result = compare_image(|plan| plan.image_physical += PAGE_SIZE);
        assert_eq!(result, Err(IMAGE.start));
    }

    #[test]
    fn a_missing_page_of_the_image_is_found() {
        let page = IMAGE.start + 0x2_0000;
        let result = compare_image(|plan| plan.left_out.push(page));
        assert_eq!(result, Err(page));
    }

    #[test]
    fn a_mapped_stack_guard_page_is_found() {
        assert_eq!(
            compare_image(|plan| plan.left_out.clear()),
            Err(STACK_GUARD)
        );
    }

    #[test]
    fn each_stack_guard_page_must_be_unmapped() {
        let guards = [STACK_GUARD, IMAGE.start + 0x2_0000];
        let old = limine_tables();
        let headers = elf_headers(&release_program_headers());
        for (left_out, expected) in [
            (vec![guards[0]], Err(guards[1])),
            (vec![guards[1]], Err(guards[0])),
            (guards.to_vec(), Ok(())),
        ] {
            let mut plan = Plan::new(small_memory_map());
            plan.left_out = left_out;
            let new = plan.build().unwrap();
            let result = comparison(&old, &new).image(IMAGE, &headers, &guards);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn guard_pages_and_gaps_stay_unmapped() {
        // Two pages that the old tables do not have: the stack guard page and
        // another one.
        let page = IMAGE.start + 0x2_0000;
        let mut old = limine_tables();
        *old.entry_mut(STACK_GUARD, 1) = 0;
        *old.entry_mut(page, 1) = 0;
        let headers = elf_headers(&release_program_headers());
        let mut plan = Plan::new(small_memory_map());
        plan.left_out.push(page);
        let new = plan.build().unwrap();
        let result = comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD]);
        assert_eq!(result, Ok(()));

        plan.left_out.pop();
        let new = plan.build().unwrap();
        let result = comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD]);
        assert_eq!(result, Err(page));
    }

    #[test]
    fn a_page_of_the_image_with_another_caching_type_is_found() {
        let page = IMAGE.start + 0x1_3000;
        let old = limine_tables();
        let mut new = Plan::new(small_memory_map()).build().unwrap();
        *new.entry_mut(page, 1) |= CACHE_DISABLE;
        let headers = elf_headers(&release_program_headers());
        let result = comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD]);
        assert_eq!(result, Err(page));
    }

    /// An offset in the image, and a change to the table entry of that page.
    type Change = (u64, fn(u64) -> u64);

    #[test]
    fn a_mistake_at_the_second_address_of_the_image_is_found() {
        const CODE: u64 = 0x6000;
        const CONSTANT: u64 = 0x1_1000;
        const DATA: u64 = 0x1_3000;
        const GUARD: u64 = STACK_GUARD - IMAGE.start;
        const GUARD_ENTRY: u64 = (IMAGE_PHYSICAL + GUARD) | PRESENT | WRITABLE | NO_EXECUTE;

        let old = limine_tables();
        let headers = elf_headers(&release_program_headers());
        let changes: [Change; 9] = [
            (0, |entry| entry | WRITABLE),
            (CODE, |entry| entry | WRITABLE),
            (CONSTANT, |entry| entry | WRITABLE),
            (CODE, |entry| entry & !NO_EXECUTE),
            (DATA, |entry| entry & !WRITABLE),
            (DATA, |entry| entry + PAGE_SIZE),
            (DATA, |entry| entry | CACHE_DISABLE),
            (DATA, |_| 0),
            (GUARD, |_| GUARD_ENTRY),
        ];
        for (number, (offset, change)) in changes.into_iter().enumerate() {
            let mut new = Plan::new(small_memory_map()).build().unwrap();
            let second = DIRECT_MAP + IMAGE_PHYSICAL + offset;
            let entry = new.entry_mut(second, 1);
            *entry = change(*entry);
            let result = comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD]);
            assert_eq!(result, Err(second), "change {number}");
        }
    }

    #[test]
    fn a_page_that_ring_3_can_use_is_found() {
        let old = limine_tables();
        let headers = elf_headers(&release_program_headers());
        let tables_with = |page| {
            let mut new = Plan::new(small_memory_map()).build().unwrap();
            // Ring 3 can use a page only if every level allows it.
            for level in 1..=4 {
                *new.entry_mut(page, level) |= USER;
            }
            new
        };

        // A page of the image, at each of its two addresses.
        let data = IMAGE.start + 0x1_3000;
        let second = DIRECT_MAP + IMAGE_PHYSICAL + 0x1_3000;
        for page in [data, second] {
            let new = tables_with(page);
            let result = comparison(&old, &new).image(IMAGE, &headers, &[STACK_GUARD]);
            assert_eq!(result, Err(page), "{page:#x}");
        }

        // The second of three pages of other memory.
        let memory = DIRECT_MAP + 0x90_0000..DIRECT_MAP + 0x90_3000;
        let page = memory.start + PAGE_SIZE;
        let new = tables_with(page);
        let result = comparison(&old, &new).memory(memory, Use::Read, Cache::WriteBack);
        assert_eq!(result, Err(page));
    }

    #[test]
    fn missing_memory_is_found() {
        // Memory that the bootloader left.
        let result = compare_memory(0x90_1008..0x90_1018, Cache::WriteBack, |plan| {
            plan.regions
                .retain(|region| region.kind != MemoryKind::BootloaderReclaimable);
        });
        assert_eq!(result, Err(DIRECT_MAP + 0x90_1008));

        // The last large page of usable memory.
        let result = compare_memory(0x1f_e000..0x80_0000, Cache::WriteBack, |plan| {
            plan.regions[1].length -= LARGE_PAGE_SIZE;
        });
        assert_eq!(result, Err(DIRECT_MAP + 0x60_0000));
    }

    #[test]
    fn different_page_sizes_are_no_mistake() {
        let result = compare_memory(0x1f_e000..0x80_0000, Cache::WriteBack, |plan| {
            // The same memory as two regions, so the page at 4 MiB is split.
            plan.regions[1].length = 0x20_3000;
            plan.regions
                .push(region(0x40_1000, 0x3f_f000, MemoryKind::Usable));
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn every_small_page_in_an_old_large_page_is_checked() {
        let mut old = limine_tables();
        // The same memory as two regions, so the page at 4 MiB is split.
        let mut plan = Plan::new(small_memory_map());
        plan.regions[1].length = 0x20_3000;
        plan.regions
            .push(region(0x40_1000, 0x3f_f000, MemoryKind::Usable));
        let mut new = plan.build().unwrap();
        let memory = DIRECT_MAP + 0x40_0000..DIRECT_MAP + 0x60_0000;
        let check = |old: &Built, new: &Built| {
            comparison(old, new).memory(memory.clone(), Use::Write, Cache::WriteBack)
        };
        assert_eq!(check(&old, &new), Ok(()));

        let page = memory.start + 0x5000;
        let changes: [fn(u64) -> u64; 3] = [
            |_| 0,
            |entry| entry + PAGE_SIZE,
            |entry| entry | CACHE_DISABLE,
        ];
        for (number, change) in changes.into_iter().enumerate() {
            let entry = *new.entry_mut(page, 1);
            *new.entry_mut(page, 1) = change(entry);
            assert_eq!(check(&old, &new), Err(page), "change {number}");
            *new.entry_mut(page, 1) = entry;
        }

        // The old page must have the expected caching type too.
        *old.entry_mut(page, 2) |= CACHE_DISABLE;
        assert_eq!(check(&old, &new), Err(memory.start));
    }

    #[test]
    fn a_framebuffer_with_another_caching_type_is_found() {
        let result = compare_memory(FRAMEBUFFER, Cache::WriteCombining, |plan| {
            plan.framebuffer = None;
            let length = FRAMEBUFFER.end - FRAMEBUFFER.start;
            let memory = region(FRAMEBUFFER.start, length, MemoryKind::Usable);
            plan.regions.push(memory);
        });
        assert_eq!(result, Err(DIRECT_MAP + FRAMEBUFFER.start));
    }

    #[test]
    fn each_use_needs_its_right() {
        let old = limine_tables();
        let new = Plan::new(small_memory_map()).build().unwrap();
        let comparison = comparison(&old, &new);
        let code = IMAGE.start + 0x6000;
        let data = IMAGE.start + 0x1_3000;
        for (address, usage, allowed) in [
            (IMAGE.start, Use::Read, true),
            (IMAGE.start, Use::Write, false),
            (IMAGE.start, Use::Execute, false),
            (code, Use::Read, true),
            (code, Use::Write, false),
            (code, Use::Execute, true),
            (RELRO.start, Use::Write, false),
            (data, Use::Write, true),
            (data, Use::Execute, false),
        ] {
            let result = comparison.memory(address..address + 1, usage, Cache::WriteBack);
            let expected = if allowed { Ok(()) } else { Err(address) };
            assert_eq!(result, expected, "{address:#x} {usage:?}");
        }
    }

    #[test]
    fn the_constants_with_addresses_are_found_in_the_headers() {
        let mut headers = release_program_headers();
        let pages = |headers: &[ProgramHeader], start| relro_pages(&elf_headers(headers), start);
        assert_eq!(pages(&headers, IMAGE.start), Some(RELRO));
        assert_eq!(pages(&headers, 0x5000), Some(0x1_6000..0x1_8000));
        for header in &mut headers {
            header.address += 0x20_0000;
        }
        assert_eq!(pages(&headers, IMAGE.start), Some(RELRO));
        headers.remove(6);
        assert_eq!(pages(&headers, IMAGE.start), None);
        assert_eq!(pages(&[], IMAGE.start), None);
        assert_eq!(relro_pages(&[], IMAGE.start), None);
    }
}
