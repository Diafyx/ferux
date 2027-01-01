//! Modules: files that Limine loads into memory next to the kernel.
//!
//! The Limine configuration lists them. Ferux checks what Limine reports about
//! each one, and copies its name and its address. The contents stay where
//! Limine put them.
//!
//! The checks accept all modules or none. A wrong entry means that the others
//! cannot be trusted either.

use core::ffi::c_char;
use core::ops::Range;
use core::ptr::NonNull;
use core::slice;

use super::{MemoryKind, MemoryMapError, MemoryRegion, Text};
use crate::paging::PAGE_SIZE;

/// The largest number of modules that Ferux has room for. The protocol sets no
/// limit.
pub const MODULE_LIMIT: usize = 32;

#[repr(C)]
pub(super) struct ModuleResponse {
    pub(super) revision: u64,
    pub(super) module_count: u64,
    pub(super) modules: *const *const File,
}

/// The first fields of a file. Ferux does not read the others, such as the
/// disk that the file is from.
#[repr(C)]
pub(super) struct File {
    pub(super) revision: u64,
    pub(super) address: *const u8,
    pub(super) size: u64,
    pub(super) path: *const c_char,
}

/// A file that Limine loaded next to the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Module {
    /// The last part of the path of the file. Two modules from different
    /// folders can have the same name.
    pub name: &'static str,
    pub contents: &'static [u8],
}

/// Why Ferux uses no module, although Limine loaded some.
///
/// `module` is the number of the first wrong one in the list. The first module
/// in the list has number 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModulesError {
    /// There are more modules than [`MODULE_LIMIT`].
    TooMany {
        /// The number of modules.
        modules: u64,
    },
    /// The name is empty, longer than 64 bytes, or has a byte that is not a
    /// printable ASCII character.
    BadName { module: usize },
    /// The contents do not start at a page, are not in the direct map, or are
    /// too long.
    BadAddress { module: usize },
    /// A page of the module is also usable memory, memory of the bootloader,
    /// or part of another module.
    NotExclusive { module: usize },
    /// There is no memory map or no direct map to check the addresses with.
    NotChecked,
}

/// What Ferux keeps of the modules.
pub(super) struct Modules {
    /// The number of modules, or why Ferux uses none.
    count: Result<usize, ModulesError>,
    /// Only the first `count` entries are modules.
    copies: [ModuleCopy; MODULE_LIMIT],
    /// The physical pages of each module, for the page tables. Empty for an
    /// empty module.
    pages: [Range<u64>; MODULE_LIMIT],
}

/// Where a module is.
pub(super) struct ModuleCopy {
    pub(super) name: Text,
    /// The first byte. It means nothing if the module is empty.
    pub(super) address: NonNull<u8>,
    pub(super) size: usize,
}

// SAFETY: The contents of a module do not belong to a thread, and nothing
// writes to them.
unsafe impl Send for ModuleCopy {}

// SAFETY: As for `Send`. A shared reference only gives a copy of the pointer.
unsafe impl Sync for ModuleCopy {}

impl Modules {
    /// The state before the copy: no modules.
    pub(super) const fn new() -> Self {
        Self {
            count: Ok(0),
            copies: [const {
                ModuleCopy {
                    name: Text::new(),
                    address: NonNull::dangling(),
                    size: 0,
                }
            }; MODULE_LIMIT],
            pages: [const { 0..0 }; MODULE_LIMIT],
        }
    }

    /// Checks and copies the modules in `response`. Limine does not answer the
    /// request if there are none.
    ///
    /// `direct_map` is the offset of Limine's direct map, and `regions` is the
    /// memory map.
    ///
    /// # Safety
    ///
    /// The pointers in `response`, and the files and the paths that they lead
    /// to, must be valid as the protocol specifies, and aligned. Nothing may
    /// write to that data during the call.
    pub(super) unsafe fn copy(
        &mut self,
        response: Option<&ModuleResponse>,
        direct_map: Option<u64>,
        regions: Result<&[MemoryRegion], MemoryMapError>,
    ) {
        self.count = match response {
            // SAFETY: The caller guarantees that the pointers are valid.
            Some(response) => unsafe { self.copy_all(response, direct_map, regions) },
            None => Ok(0),
        };
    }

    /// Does the work of [`Modules::copy`], and returns the number of modules.
    ///
    /// # Safety
    ///
    /// As for [`Modules::copy`].
    unsafe fn copy_all(
        &mut self,
        response: &ModuleResponse,
        direct_map: Option<u64>,
        regions: Result<&[MemoryRegion], MemoryMapError>,
    ) -> Result<usize, ModulesError> {
        let too_many = ModulesError::TooMany {
            modules: response.module_count,
        };
        let count = usize::try_from(response.module_count).map_err(|_| too_many)?;
        if count > MODULE_LIMIT {
            return Err(too_many);
        }
        if count == 0 {
            return Ok(0);
        }
        let (Some(direct_map), Ok(regions)) = (direct_map, regions) else {
            return Err(ModulesError::NotChecked);
        };
        // SAFETY: The protocol specifies `modules` as a pointer to an array of
        // `module_count` pointers. The caller guarantees that it is valid.
        let files = unsafe { slice::from_raw_parts(response.modules, count) };
        for (module, &file) in files.iter().enumerate() {
            // SAFETY: Each pointer in the array points to a file, which the
            // caller guarantees.
            let file = unsafe { &*file };
            // SAFETY: The protocol specifies `path` as a pointer to a
            // 0-terminated string, and the caller guarantees that it is.
            let name = unsafe { copy_name(file.path) };
            let name = name.ok_or(ModulesError::BadName { module })?;
            // Nobody reads an empty module, so its address does not matter.
            let (address, pages) = if file.size == 0 {
                (NonNull::dangling(), 0..0)
            } else {
                let bad_address = ModulesError::BadAddress { module };
                let pages = physical_pages(file.address as u64, file.size, direct_map)
                    .ok_or(bad_address)?;
                if !is_exclusive(&pages, regions, &self.pages[..module]) {
                    return Err(ModulesError::NotExclusive { module });
                }
                let address = NonNull::new(file.address.cast_mut()).ok_or(bad_address)?;
                (address, pages)
            };
            self.copies[module] = ModuleCopy {
                name,
                address,
                // `physical_pages` refused every size that does not fit.
                size: file.size as usize,
            };
            self.pages[module] = pages;
        }
        Ok(count)
    }

    /// The modules, without the unused rest of the array.
    pub(super) fn copies(&self) -> Result<&[ModuleCopy], ModulesError> {
        Ok(&self.copies[..self.count?])
    }

    /// The physical pages of each module that Ferux uses. The range of an
    /// empty module is empty.
    #[cfg(any(target_os = "none", test))]
    pub(super) fn pages(&self) -> &[Range<u64>] {
        &self.pages[..self.count.unwrap_or(0)]
    }
}

/// Copies the last part of a path. Returns `None` if it is empty, longer than
/// a [`Text`], or not printable ASCII.
///
/// # Safety
///
/// `path` must point to a 0-terminated string that nothing writes to during
/// the call.
unsafe fn copy_name(path: *const c_char) -> Option<Text> {
    let mut name = Text::new();
    let mut is_good = true;
    let mut next = path.cast::<u8>();
    loop {
        // SAFETY: The bytes before this one are not 0, so this byte is still
        // part of the string, or is its 0 byte.
        let byte = unsafe { next.read() };
        match byte {
            0 => return (is_good && !name.as_str().is_empty()).then_some(name),
            b'/' => {
                name = Text::new();
                is_good = true;
            }
            // The name goes to the log, where other bytes could do harm.
            b' '..=b'~' => is_good &= name.push(byte),
            _ => is_good = false,
        }
        // SAFETY: `byte` is not 0, so the string has at least one more byte.
        next = unsafe { next.add(1) };
    }
}

/// Returns the physical addresses of the pages that a module takes, from its
/// virtual address in the direct map at `direct_map`. Returns `None` if it does
/// not start at a page, is not in the direct map, or is too long for a slice.
fn physical_pages(address: u64, size: u64, direct_map: u64) -> Option<Range<u64>> {
    let start = address.checked_sub(direct_map)?;
    if !(address | start).is_multiple_of(PAGE_SIZE) {
        return None;
    }
    isize::try_from(size).ok()?;
    // The protocol gives a module its last page as a whole.
    let length = size.checked_next_multiple_of(PAGE_SIZE)?;
    // The virtual addresses must not wrap around. The physical ones are lower.
    address.checked_add(length)?;
    Some(start..start + length)
}

/// Whether no other use of memory shares a page with the module at `pages`.
/// `others` are the pages of other modules.
///
/// The frame allocator hands out usable memory, and later the memory of the
/// bootloader. The protocol lets regions of other kinds overlap.
fn is_exclusive(pages: &Range<u64>, regions: &[MemoryRegion], others: &[Range<u64>]) -> bool {
    let overlaps = |start: u64, end: u64| start < pages.end && pages.start < end;
    let in_region = regions.iter().any(|region| {
        matches!(
            region.kind,
            MemoryKind::Usable | MemoryKind::BootloaderReclaimable
        ) && overlaps(region.base, region.base.saturating_add(region.length))
    });
    let in_other = others.iter().any(|other| overlaps(other.start, other.end));
    !in_region && !in_other
}

/// Writes to the first byte of `module`, whose page must be read-only, so the
/// CPU raises a page fault. Only the test kernels call this.
///
/// Call [`idt::init`](crate::cpu::idt::init) first. Without Ferux's IDT, the
/// CPU finds no handler for the page fault and resets.
///
/// # Panics
///
/// If the module is empty, or if the page tables allow the write, as Limine's
/// do.
#[cfg(all(feature = "exception-tests", target_os = "none"))]
pub fn write_to_module(module: &Module) -> ! {
    assert!(!module.contents.is_empty(), "the module is empty");
    let address = module.contents.as_ptr();
    let page = crate::paging::lookup(address as u64)
        .expect("the page tables can be read")
        .expect("the module is mapped");
    assert!(!page.writable, "the module is writable");
    // SAFETY: The page tables make the page read-only, as checked above. So the
    // write faults before it changes memory, and the handler reports that and
    // halts the CPU core. If the CPU allows the write after all, it stores the
    // byte that is there already, and `ud2` stops the code right after. The
    // block never returns, so it may change every register.
    unsafe {
        core::arch::asm!(
            "mov al, byte ptr [rdx]",
            "mov byte ptr [rdx], al",
            "ud2",
            in("rdx") address,
            options(noreturn, nostack),
        )
    }
}

#[cfg(test)]
mod tests {
    use core::ptr;
    use std::ffi::CString;

    use super::super::TEXT_LIMIT;
    use super::*;

    const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;

    /// A file as a test describes it: the physical address, the size and the
    /// path.
    type Entry<'a> = (u64, u64, &'a str);

    fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
        MemoryRegion { base, length, kind }
    }

    /// Copies files that a test describes. Nothing reads their contents, so
    /// the addresses need not be valid.
    fn copy(entries: &[Entry<'_>], regions: &[MemoryRegion]) -> Modules {
        let paths: Vec<_> = entries
            .iter()
            .map(|(_, _, path)| CString::new(*path).unwrap())
            .collect();
        let files: Vec<_> = entries
            .iter()
            .zip(&paths)
            .map(|(&(physical, size, _), path)| File {
                revision: 0,
                address: ptr::without_provenance(DIRECT_MAP.wrapping_add(physical) as usize),
                size,
                path: path.as_ptr(),
            })
            .collect();
        copy_files(&files, files.len() as u64, Some(DIRECT_MAP), Ok(regions))
    }

    fn copy_files(
        files: &[File],
        module_count: u64,
        direct_map: Option<u64>,
        regions: Result<&[MemoryRegion], MemoryMapError>,
    ) -> Modules {
        let pointers: Vec<_> = files.iter().map(ptr::from_ref).collect();
        let response = ModuleResponse {
            revision: 0,
            module_count,
            modules: pointers.as_ptr(),
        };
        let mut modules = Modules::new();
        // SAFETY: The pointers lead to files and paths that live until after
        // the call. A test that gives a larger count than there are files uses
        // one above the limit, and then nothing is read.
        unsafe { modules.copy(Some(&response), direct_map, regions) };
        modules
    }

    /// The error for the last one of `entries`.
    fn error(entries: &[Entry<'_>], regions: &[MemoryRegion]) -> Option<ModulesError> {
        let modules = copy(entries, regions);
        if modules.count.is_err() {
            assert!(modules.pages().is_empty(), "all or nothing");
        }
        modules.copies().err()
    }

    #[test]
    fn the_file_has_the_protocol_layout() {
        use core::mem::offset_of;
        assert_eq!(offset_of!(File, address), 8);
        assert_eq!(offset_of!(File, size), 16);
        assert_eq!(offset_of!(File, path), 24);
        assert_eq!(offset_of!(ModuleResponse, module_count), 8);
        assert_eq!(offset_of!(ModuleResponse, modules), 16);
    }

    #[test]
    fn modules_keep_their_order_and_their_sizes() {
        let entries = [
            (0x40_0000, 1, "/boot/modules/b"),
            (0x20_0000, 0x1000, "/boot/modules/a"),
            (0x80_0000, 0x1001, "/c"),
        ];
        let modules = copy(&entries, &[]);
        let found: Vec<_> = modules
            .copies()
            .unwrap()
            .iter()
            .map(|copy| (copy.name.as_str(), copy.address.as_ptr() as u64, copy.size))
            .collect();
        let expected = [
            ("b", DIRECT_MAP + 0x40_0000, 1),
            ("a", DIRECT_MAP + 0x20_0000, 0x1000),
            ("c", DIRECT_MAP + 0x80_0000, 0x1001),
        ];
        assert_eq!(found, expected);
        let pages = [
            0x40_0000..0x40_1000,
            0x20_0000..0x20_1000,
            0x80_0000..0x80_2000,
        ];
        assert_eq!(modules.pages(), pages);
    }

    #[test]
    fn an_empty_module_needs_no_address() {
        let regions = [region(0, 0x100_0000, MemoryKind::Usable)];
        // Not aligned, in usable memory, and below the direct map.
        for physical in [1, 0x1000, 0u64.wrapping_sub(DIRECT_MAP)] {
            let modules = copy(&[(physical, 0, "/empty")], &regions);
            let [empty] = modules.copies().unwrap() else {
                panic!("there is one module");
            };
            assert_eq!((empty.name.as_str(), empty.size), ("empty", 0));
            assert!(modules.pages().iter().eq([&(0..0)]));
        }
    }

    #[test]
    fn too_many_modules_are_refused() {
        let paths: Vec<_> = (0..=MODULE_LIMIT).map(|i| format!("/{i}")).collect();
        let entries: Vec<_> = (1..)
            .zip(&paths)
            .map(|(page, path)| (page * PAGE_SIZE, 1, path.as_str()))
            .collect();
        assert_eq!(error(&entries[..MODULE_LIMIT], &[]), None, "exactly full");
        let too_many = |modules| Some(ModulesError::TooMany { modules });
        assert_eq!(error(&entries, &[]), too_many(MODULE_LIMIT as u64 + 1));
        let modules = copy_files(&[], u64::MAX, Some(DIRECT_MAP), Ok(&[]));
        assert_eq!(modules.copies().err(), too_many(u64::MAX));
    }

    #[test]
    fn modules_need_a_memory_map_and_a_direct_map() {
        let file = File {
            revision: 0,
            address: ptr::without_provenance((DIRECT_MAP + 0x1000) as usize),
            size: 1,
            path: c"/a".as_ptr(),
        };
        let files = [file];
        let error = |count, direct_map, regions| {
            copy_files(&files, count, direct_map, regions)
                .copies()
                .err()
        };
        let no_map = Err(MemoryMapError::NotProvided);
        assert_eq!(error(1, Some(DIRECT_MAP), Ok(&[])), None);
        assert_eq!(error(1, None, Ok(&[])), Some(ModulesError::NotChecked));
        assert_eq!(
            error(1, Some(DIRECT_MAP), no_map),
            Some(ModulesError::NotChecked)
        );
        assert_eq!(error(0, None, no_map), None, "nothing to check");
    }

    #[test]
    fn names_are_the_last_part_of_the_path() {
        let name = |path: &str| {
            let path = CString::new(path).unwrap();
            // SAFETY: A `CString` is 0-terminated, and nothing changes it.
            let name = unsafe { copy_name(path.as_ptr()) };
            name.map(|name| name.as_str().to_string())
        };
        assert_eq!(name("/boot/modules/init").as_deref(), Some("init"));
        assert_eq!(name("init-2.elf").as_deref(), Some("init-2.elf"));
        for path in ["", "/", "/boot/", "/a\n", "/a\u{1b}[2J", "/\u{e9}"] {
            assert_eq!(name(path), None, "{path:?}");
        }
        // Only the last part counts.
        let folder = "a".repeat(TEXT_LIMIT + 1);
        assert_eq!(name(&format!("/{folder}/b")).as_deref(), Some("b"));
        assert_eq!(name("/\u{e9}/b").as_deref(), Some("b"));
        assert_eq!(name(&format!("/{folder}")), None);
        assert_eq!(name(&folder[1..]).as_deref(), Some(&folder[1..]));

        let entries = [(0x1000, 1, "/a"), (0x2000, 1, "/")];
        let bad_name = ModulesError::BadName { module: 1 };
        assert_eq!(error(&entries, &[]), Some(bad_name));
    }

    #[test]
    fn addresses_must_be_pages_of_the_direct_map() {
        let pages = |address, size| physical_pages(address, size, DIRECT_MAP);
        assert_eq!(pages(DIRECT_MAP, 1), Some(0..0x1000));
        assert_eq!(pages(DIRECT_MAP + 0x3000, 0x1001), Some(0x3000..0x5000));
        assert_eq!(pages(DIRECT_MAP + 0x3001, 1), None, "not aligned");
        assert_eq!(pages(DIRECT_MAP + 0x3800, 1), None, "not aligned");
        assert_eq!(pages(DIRECT_MAP - 0x1000, 1), None, "below");
        assert_eq!(pages(0, 1), None, "null");
        let last = u64::MAX - 0xfff;
        assert_eq!(
            pages(last - 0x1000, 0x1000),
            Some(0x7fff_ffff_e000..0x7fff_ffff_f000)
        );
        assert_eq!(pages(last - 0x1000, 0x1001), None, "wraps around");
        assert_eq!(pages(DIRECT_MAP, 1 << 63), None, "too long for a slice");
        assert_eq!(pages(DIRECT_MAP, u64::MAX), None, "too long to round up");
        assert_eq!(physical_pages(0x3000, 1, 0x800), None, "a bad direct map");

        let entries = [(0x1000, 1, "/a"), (0x2800, 1, "/b")];
        let bad_address = ModulesError::BadAddress { module: 1 };
        assert_eq!(error(&entries, &[]), Some(bad_address));
    }

    #[test]
    fn modules_must_not_be_memory_that_ferux_hands_out() {
        use MemoryKind::*;
        // Pages 4 and 5.
        let module = [(0x4000, 0x1001, "/a")];
        let not_exclusive = Some(ModulesError::NotExclusive { module: 0 });
        for kind in [Usable, BootloaderReclaimable] {
            let with = |base, length| error(&module, &[region(base, length, kind)]);
            assert_eq!(with(0x1000, 0x3000), None, "right before");
            assert_eq!(with(0x6000, 0x1000), None, "right after");
            assert_eq!(with(0x1000, 0x4000), not_exclusive, "the first page");
            // The module has only one byte in this page.
            assert_eq!(with(0x5000, 0x1000), not_exclusive, "the last page");
            assert_eq!(with(0, 0x10_0000), not_exclusive, "all around");
            assert_eq!(with(0x4000, u64::MAX), not_exclusive, "without an end");
        }
        // The protocol allows this, and lists the modules themselves.
        for kind in [ExecutableAndModules, Reserved, Unknown(9)] {
            assert_eq!(error(&module, &[region(0, 0x10_0000, kind)]), None);
        }
    }

    #[test]
    fn modules_must_not_overlap() {
        let entries = |second, size| [(0x4000, 0x1001, "/a"), (second, size, "/b")];
        let not_exclusive = Some(ModulesError::NotExclusive { module: 1 });
        assert_eq!(error(&entries(0x3000, 0x1000), &[]), None);
        assert_eq!(error(&entries(0x6000, 1), &[]), None);
        assert_eq!(error(&entries(0x3000, 0x1001), &[]), not_exclusive);
        assert_eq!(error(&entries(0x5000, 1), &[]), not_exclusive);
        assert_eq!(error(&entries(0x4000, 1), &[]), not_exclusive);
        assert_eq!(error(&entries(0x4000, 0), &[]), None, "empty");
    }
}
