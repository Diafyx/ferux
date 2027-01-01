//! Booting through the Limine boot protocol.
//!
//! The kernel asks Limine for information with *requests*: structures with a
//! fixed ID that Limine finds in the loaded kernel image. Before it starts the
//! kernel, Limine writes a pointer to its *response* into each request it
//! understood. The layouts and IDs follow the Limine protocol specification:
//! <https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md>
//!
//! The kernel defines its entry point with [`entry_point!`](crate::entry_point).
//!
//! The responses are in memory that Ferux reuses later. So the entry point
//! copies everything that Ferux needs into the kernel image, before the
//! kernel's main function runs, and never reads the responses again. The
//! compiler checks this: a reference to a response borrows a value of the
//! private type `BootloaderMemory`. The functions of this module give access
//! only to the copies. Until the copies are complete, they behave as if Limine
//! had not answered.
//!
//! The frame allocator takes the `BootloaderMemory` value before it reuses the
//! memory (see `frames::reclaim_bootloader_memory`), so no code can read a
//! response after that.

use core::cell::UnsafeCell;
use core::ffi::c_char;
#[cfg(any(target_os = "none", test))]
use core::ops::Range;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use core::{ptr, slice};

use crate::framebuffer::{Channel, Format, Framebuffer};
#[cfg(target_os = "none")]
use crate::paging::image::{self, ImageError};
use crate::sync::{SetOnce, SpinLock};

mod modules;

#[cfg(all(feature = "exception-tests", target_os = "none"))]
pub use modules::write_to_module;
pub use modules::{MODULE_LIMIT, Module, ModulesError};
use modules::{ModuleResponse, Modules};

/// The base revision of the protocol that Ferux is written for.
const BASE_REVISION: u64 = 6;

/// The first two values of every request ID.
const COMMON_MAGIC: [u64; 2] = [0xc7b1_dd30_df4c_8b88, 0x0a82_e883_a194_f07b];

/// The largest number of memory map regions that Ferux has room for. The
/// protocol sets no limit, but Limine 12 itself stops the boot with an error
/// if there are more than 1024.
pub const MEMORY_MAP_LIMIT: usize = 1024;

/// The largest number of bytes that Ferux keeps of the bootloader's name, and
/// of its version. The protocol sets no limit. Limine uses 6 and 7 bytes.
const TEXT_LIMIT: usize = 64;

/// Limine ignores every request before this value in the kernel image.
const START_MARKER: [u64; 4] = [
    0xf6b8_f4b3_9de7_d1ae,
    0xfab9_1a69_40fc_b9cf,
    0x785c_6ed0_15d3_e316,
    0x181e_920a_7852_b9d9,
];

/// Limine ignores every request after this value in the kernel image.
const END_MARKER: [u64; 2] = [0xadc0_e053_1bb1_0d03, 0x9572_709f_3176_4c62];

/// All requests to Limine, between the two markers.
///
/// Limine finds requests by their IDs, so without the markers, a `static` with
/// the right numbers in any crate would be a request, and Limine would write a
/// pointer into it. That needs no `unsafe` code. A second set of markers in
/// front of this one would replace it, so the build tool also checks that the
/// kernel file has no other markers (see `xtask/src/requests.rs`).
///
/// This is one `static`, because the linker may place separate ones in any
/// order, with other data between them.
#[repr(C, align(8))]
struct Requests {
    start: [u64; 4],
    base_revision: BaseRevisionTag,
    bootloader_info: Request<BootloaderInfoResponse>,
    memory_map: Request<MemoryMapResponse>,
    framebuffer: Request<FramebufferResponse>,
    hhdm: Request<HhdmResponse>,
    executable_address: Request<ExecutableAddressResponse>,
    /// Asks only for the files in the Limine configuration. Ferux names none
    /// itself, which would need revision 1 of the request.
    modules: Request<ModuleResponse>,
    /// Asks for 4-level paging, the only mode that Ferux's page table code
    /// supports, even on a CPU that has 5-level paging. Ferux does not read
    /// the response. It checks the paging mode in the CPU instead.
    paging_mode: Request<(), PagingModeFields>,
    end: [u64; 2],
}

#[used]
static REQUESTS: Requests = Requests {
    start: START_MARKER,
    base_revision: BaseRevisionTag(UnsafeCell::new([
        0xf956_2b2d_5c95_a6c8,
        0x6a7b_3849_4453_6bdc,
        BASE_REVISION,
    ])),
    bootloader_info: Request::new([0xf550_38d8_e2a1_202f, 0x2794_26fc_f5f5_9740]),
    memory_map: Request::new([0x67cf_3d9d_378a_806f, 0xe304_acdf_c50c_3c62]),
    framebuffer: Request::new([0x9d58_27dc_d881_dd75, 0xa314_8604_f6fa_b11b]),
    hhdm: Request::new([0x48dc_f1cb_8ad2_b852, 0x6398_4e95_9a98_244b]),
    executable_address: Request::new([0x71ba_7686_3cc5_5f63, 0xb264_4a48_c516_a487]),
    modules: Request::new([0x3e7e_2797_02be_32af, 0xca1c_4f3b_d128_0cee]),
    paging_mode: Request::with_fields(
        [0x95c1_a0ed_ab09_44cb, 0xa4e5_cb38_42f7_488a],
        1,
        PagingModeFields {
            mode: PAGING_MODE_4_LEVEL,
            max_mode: PAGING_MODE_4_LEVEL,
            min_mode: PAGING_MODE_4_LEVEL,
        },
    ),
    end: END_MARKER,
};

/// The paging mode value for 4-level paging on x86-64.
const PAGING_MODE_4_LEVEL: u64 = 0;

/// The base revision tag. Limine sets the third value to 0 if it supports the
/// requested revision, and the second value to the revision it used.
#[repr(C, align(8))]
struct BaseRevisionTag(UnsafeCell<[u64; 3]>);

// SAFETY: Limine writes the tag before the kernel starts. Afterwards, Ferux
// only reads it, so sharing it between threads is sound.
unsafe impl Sync for BaseRevisionTag {}

/// A request: the ID, the request revision, the response pointer that
/// Limine fills in, and the `fields` that some requests have after it.
#[repr(C, align(8))]
struct Request<T, F = ()> {
    id: [u64; 4],
    revision: u64,
    response: UnsafeCell<*const T>,
    fields: F,
}

// SAFETY: Limine writes the response pointer before the kernel starts.
// Afterwards, Ferux only reads it, and nothing writes to the response while
// there is a reference to it, so sharing the request between threads is sound.
// Limine only reads the fields, and they are shared only if `F` allows it.
unsafe impl<T, F: Sync> Sync for Request<T, F> {}

impl<T> Request<T> {
    /// A request of revision 0 with no fields after the response pointer.
    const fn new(id: [u64; 2]) -> Self {
        Self::with_fields(id, 0, ())
    }
}

impl<T, F> Request<T, F> {
    const fn with_fields(id: [u64; 2], revision: u64, fields: F) -> Self {
        Self {
            id: [COMMON_MAGIC[0], COMMON_MAGIC[1], id[0], id[1]],
            revision,
            response: UnsafeCell::new(ptr::null()),
            fields,
        }
    }

    /// The response, if Limine answered the request. It can be used only as
    /// long as `_memory` exists.
    fn response<'a>(&self, _memory: &'a BootloaderMemory) -> Option<&'a T> {
        // SAFETY: The pointer is valid to read, because it is a field of this
        // request. Limine wrote it before the kernel started, which the
        // compiler cannot see, so the read is volatile.
        let response = unsafe { ptr::read_volatile(self.response.get()) };
        // SAFETY: A pointer that Limine set points to a response of type `T`,
        // as the protocol specifies for this request ID, and Limine aligns
        // it. Responses are in bootloader-reclaimable memory. While `_memory`
        // exists, that memory is not reused, so the response is valid and
        // nothing writes to it.
        unsafe { response.as_ref() }
    }
}

/// The right to read what the bootloader left in its own memory, which is of
/// the kind bootloader reclaimable.
///
/// Every reference to a response borrows this value. So once it is gone, the
/// compiler accepts no code that still uses a response. The frame allocator
/// asks for the value itself before it reuses the memory. It cannot be copied,
/// so that happens only once.
pub(crate) struct BootloaderMemory {
    _private: (),
}

impl BootloaderMemory {
    /// # Safety
    ///
    /// There must be no other value of this type for the same memory, now or
    /// later. Until the value is dropped or given to the frame allocator,
    /// bootloader-reclaimable memory must not be reused, and nothing may write
    /// to the responses in it.
    pub(crate) unsafe fn new() -> Self {
        Self { _private: () }
    }
}

/// The value for the memory that Limine used, from the end of the copy until
/// [`take_bootloader_memory`] hands it out.
static BOOTLOADER_MEMORY: SpinLock<Option<BootloaderMemory>> = SpinLock::new(None);

/// Gives up the right to read the responses, so that the memory they are in
/// can be reused. Returns `None` before the copy is made, and on every call
/// after the first one that returned a value.
#[cfg(any(target_os = "none", test))]
pub(crate) fn take_bootloader_memory() -> Option<BootloaderMemory> {
    BOOTLOADER_MEMORY.lock().take()
}

#[repr(C)]
struct BootloaderInfoResponse {
    revision: u64,
    name: *const c_char,
    version: *const c_char,
}

#[repr(C)]
struct MemoryMapResponse {
    revision: u64,
    entry_count: u64,
    entries: *const *const MemoryMapEntry,
}

#[repr(C)]
struct MemoryMapEntry {
    base: u64,
    length: u64,
    kind: u64,
}

#[repr(C)]
struct HhdmResponse {
    revision: u64,
    offset: u64,
}

#[repr(C)]
struct ExecutableAddressResponse {
    revision: u64,
    physical_base: u64,
    virtual_base: u64,
}

/// The fields of a paging mode request of revision 1.
#[repr(C)]
struct PagingModeFields {
    mode: u64,
    max_mode: u64,
    min_mode: u64,
}

#[repr(C)]
struct FramebufferResponse {
    revision: u64,
    framebuffer_count: u64,
    framebuffers: *const *const FramebufferEntry,
}

/// The fields of revision 0. Later revisions add fields after these, which
/// Ferux does not read.
#[repr(C)]
struct FramebufferEntry {
    address: *mut u8,
    width: u64,
    height: u64,
    pitch: u64,
    bits_per_pixel: u16,
    memory_model: u8,
    red_mask_size: u8,
    red_mask_shift: u8,
    green_mask_size: u8,
    green_mask_shift: u8,
    blue_mask_size: u8,
    blue_mask_shift: u8,
}

/// Defines the kernel entry point that Limine starts.
///
/// The argument is the kernel's main function, `fn() -> !`. The entry point
/// checks the base revision, copies what Limine reported into the kernel
/// image, switches to the kernel stack (see [`crate::stack`]), then calls it.
///
/// ```ignore
/// ferux_core::entry_point!(kernel_main);
///
/// fn kernel_main() -> ! {
///     ferux_core::cpu::halt_forever()
/// }
/// ```
#[macro_export]
macro_rules! entry_point {
    ($main:path) => {
        /// The entry point. Limine jumps here, and the linker uses `_start`
        /// as the executable's entry address.
        // SAFETY: No other code defines a symbol with this name. If a program
        // had two, the build would fail.
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            let main: fn() -> ! = $main;
            $crate::boot::start(main)
        }
    };
}

/// Checks the base revision, copies what Limine reported, switches to the
/// kernel stack, and runs the kernel's main function on it. [`entry_point!`]
/// calls it. Do not call it yourself: a second call panics.
#[doc(hidden)]
pub fn start(main: fn() -> !) -> ! {
    if read_base_revision_tag()[2] != 0 {
        // The responses may not have the layout that Ferux expects, so stop
        // here. Report it on the serial port if there is one.
        let serial = &crate::serial::COM1;
        if serial.init().is_ok() {
            serial.write_fmt(format_args!(
                "\nerror: the bootloader does not support Limine base revision {BASE_REVISION}\n"
            ));
        }
        crate::cpu::halt_forever();
    }
    copy_from_bootloader();
    // Host builds only compile this function. They never switch stacks.
    #[cfg(target_os = "none")]
    crate::stack::run_on_kernel_stack(main);
    #[cfg(not(target_os = "none"))]
    main()
}

fn read_base_revision_tag() -> [u64; 3] {
    // SAFETY: The tag is a static, so the pointer is valid to read. Limine
    // wrote the tag before the kernel started, which the compiler cannot see,
    // so the read is volatile.
    unsafe { ptr::read_volatile(REQUESTS.base_revision.0.get()) }
}

/// The base revision that Limine used to load Ferux. Limine sets it in the
/// second value of the tag, and Ferux only runs if it is the revision that
/// Ferux asks for.
pub fn base_revision() -> u64 {
    let tag = read_base_revision_tag();
    // A bootloader that does not report the revision leaves the magic value.
    if tag[1] == 0x6a7b_3849_4453_6bdc {
        BASE_REVISION
    } else {
        tag[1]
    }
}

// Symbols that the linker defines: the start of the kernel image and the end
// of its last section. They have no size, because no Rust variable is there.
// The memory at `_end` may not be mapped.
#[cfg(target_os = "none")]
unsafe extern "C" {
    static __executable_start: [u8; 0];
    static _end: [u8; 0];
}

/// Returns the virtual address range of the kernel image in memory, from its
/// first byte to the end of its last section.
#[cfg(target_os = "none")]
pub fn kernel_image() -> Range<u64> {
    // Taking the address of a symbol does not read the memory there, so it is
    // safe. The linker defines both symbols for every executable it writes.
    let (start, end) = (&raw const __executable_start, &raw const _end);
    start as u64..end as u64
}

/// Returns the ELF header and the program headers of the kernel image, which
/// are its first bytes in memory.
#[cfg(target_os = "none")]
pub(crate) fn image_headers() -> Result<&'static [u8], ImageError> {
    let start = (&raw const __executable_start).cast::<u8>();
    // SAFETY: The linker puts the ELF header at `__executable_start`, at the
    // start of the first segment. Limine maps every segment readable, and
    // Ferux's own page tables do too. The header belongs to no Rust variable,
    // and nothing writes to it.
    let elf_header = unsafe { slice::from_raw_parts(start, image::ELF_HEADER_SIZE) };
    let len = image::headers_len(elf_header)?;
    // SAFETY: As above. `headers_len` returns where the program headers end,
    // as the linker wrote it in the ELF header. They are in the first page of
    // the same segment, right after the ELF header, and belong to no Rust
    // variable either.
    Ok(unsafe { slice::from_raw_parts(start, len) })
}

/// The copies of what Limine reported. They are in the kernel image, so they
/// stay valid for the whole run.
static BOOT_INFO: SetOnce<BootInfo> = SetOnce::new(BootInfo::new());

/// What Ferux keeps of the responses.
struct BootInfo {
    hhdm_offset: Option<u64>,
    /// The name and the version of the bootloader.
    bootloader: Option<(Text, Text)>,
    framebuffer: Option<FramebufferCopy>,
    executable_address: Option<ExecutableAddress>,
    /// The number of regions in the memory map, or why there is no copy.
    region_count: Result<usize, MemoryMapError>,
    /// The memory map. Only the first `region_count` regions are part of it.
    regions: [MemoryRegion; MEMORY_MAP_LIMIT],
    modules: Modules,
}

/// The responses to copy from. `None` if Limine did not answer the request.
struct Responses<'a> {
    hhdm: Option<&'a HhdmResponse>,
    bootloader: Option<&'a BootloaderInfoResponse>,
    framebuffer: Option<&'a FramebufferResponse>,
    executable_address: Option<&'a ExecutableAddressResponse>,
    memory_map: Option<&'a MemoryMapResponse>,
    modules: Option<&'a ModuleResponse>,
}

impl<'a> Responses<'a> {
    fn read(memory: &'a BootloaderMemory) -> Self {
        Self {
            hhdm: REQUESTS.hhdm.response(memory),
            bootloader: REQUESTS.bootloader_info.response(memory),
            framebuffer: REQUESTS.framebuffer.response(memory),
            executable_address: REQUESTS.executable_address.response(memory),
            memory_map: REQUESTS.memory_map.response(memory),
            modules: REQUESTS.modules.response(memory),
        }
    }
}

impl BootInfo {
    /// The state before the copy, as if Limine had answered no request.
    const fn new() -> Self {
        Self {
            hhdm_offset: None,
            bootloader: None,
            framebuffer: None,
            executable_address: None,
            region_count: Err(MemoryMapError::NotProvided),
            regions: [MemoryRegion {
                base: 0,
                length: 0,
                kind: MemoryKind::Usable,
            }; MEMORY_MAP_LIMIT],
            modules: Modules::new(),
        }
    }

    /// Copies everything that Ferux needs from the responses.
    ///
    /// # Safety
    ///
    /// Every pointer in the responses, and in the data they lead to, must be
    /// valid as the protocol specifies, and aligned for its type. Nothing may
    /// write to that data during the call.
    unsafe fn copy(&mut self, responses: &Responses<'_>) {
        self.hhdm_offset = responses.hhdm.map(|response| response.offset);
        self.bootloader = responses.bootloader.map(|response| {
            // SAFETY: The protocol specifies both pointers as non-null
            // pointers to 0-terminated strings, and the caller guarantees
            // that they are.
            unsafe { (Text::copy(response.name), Text::copy(response.version)) }
        });
        self.framebuffer = responses.framebuffer.and_then(|response| {
            // SAFETY: The caller guarantees that the pointers are valid.
            unsafe { copy_framebuffer(response) }
        });
        self.executable_address = responses
            .executable_address
            .map(|response| ExecutableAddress {
                physical_base: response.physical_base,
                virtual_base: response.virtual_base,
            });
        self.region_count = match responses.memory_map {
            // SAFETY: The caller guarantees that the pointers are valid.
            Some(response) => unsafe { copy_memory_map(response, &mut self.regions) },
            None => Err(MemoryMapError::NotProvided),
        };
        let regions = self.region_count.map(|count| &self.regions[..count]);
        // SAFETY: The caller guarantees that the pointers are valid.
        unsafe {
            self.modules
                .copy(responses.modules, self.hhdm_offset, regions);
        }
    }

    /// The memory map, without the unused rest of `regions`.
    fn memory_map(&self) -> Result<&[MemoryRegion], MemoryMapError> {
        Ok(&self.regions[..self.region_count?])
    }
}

/// Copies what Limine reported into [`BOOT_INFO`]. Only [`start`] calls it,
/// before the kernel's main function. A second call panics and reads nothing.
fn copy_from_bootloader() {
    let result = BOOT_INFO.set(|info| {
        // SAFETY: `set` runs this closure only once, so this is the only
        // value for this memory. Only the frame allocator reuses the memory,
        // and it asks for the value first. Nothing writes to the responses
        // before that.
        let memory = unsafe { BootloaderMemory::new() };
        let responses = Responses::read(&memory);
        // SAFETY: Limine set the pointers in the responses as the protocol
        // specifies, and aligns the data. All data that `copy` reads through
        // them is in the same memory as the responses, so it is valid as long
        // as `memory` exists, and nothing writes to it. `copy` does not read
        // the pixel memory or the contents of the modules.
        unsafe { info.copy(&responses) };
        *BOOTLOADER_MEMORY.lock() = Some(memory);
    });
    result.expect("the boot information is copied only once");
}

/// Returns the offset of the higher-half direct map (HHDM), if Limine
/// provided it: physical address `p` is at virtual address `offset + p`.
///
/// In Limine's page tables, with base revision 6, the direct map covers
/// usable memory, bootloader-reclaimable memory, the kernel, the modules, the
/// framebuffer, ACPI memory and reserved memory that the memory map marks as
/// mapped. In Ferux's own tables (see `paging::init`), the offset is the same,
/// but ACPI memory and reserved memory are left out, and so are guard pages.
/// Neither covers device registers.
pub fn hhdm_offset() -> Option<u64> {
    BOOT_INFO.get()?.hhdm_offset
}

/// Where Limine put the kernel image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutableAddress {
    /// The physical address of the image, which is in one piece.
    pub physical_base: u64,
    /// The virtual address of the image.
    pub virtual_base: u64,
}

/// Returns where Limine put the kernel image, if it reported that.
pub fn executable_address() -> Option<ExecutableAddress> {
    BOOT_INFO.get()?.executable_address
}

/// Text that was copied from the bootloader.
struct Text {
    bytes: [u8; TEXT_LIMIT],
    /// The number of bytes that are part of the text.
    length: usize,
}

impl Text {
    /// Text with no bytes.
    const fn new() -> Self {
        Self {
            bytes: [0; TEXT_LIMIT],
            length: 0,
        }
    }

    /// Adds a byte at the end. Returns whether there was room for it.
    fn push(&mut self, byte: u8) -> bool {
        let Some(free) = self.bytes.get_mut(self.length) else {
            return false;
        };
        *free = byte;
        self.length += 1;
        true
    }

    /// Copies a 0-terminated string, without the 0 byte. A longer string than
    /// [`TEXT_LIMIT`] bytes is cut there.
    ///
    /// # Safety
    ///
    /// `string` must point to a 0-terminated string that nothing writes to
    /// during the call.
    unsafe fn copy(string: *const c_char) -> Self {
        let mut text = Self::new();
        while text.length < TEXT_LIMIT {
            // SAFETY: The bytes before this one are not 0, so this byte is
            // still part of the string, or is its 0 byte.
            let byte = unsafe { string.cast::<u8>().add(text.length).read() };
            if byte == 0 {
                break;
            }
            text.push(byte);
        }
        text
    }

    /// The text, or a note if it is not valid UTF-8. The protocol promises
    /// ASCII, which always is.
    fn as_str(&self) -> &str {
        str::from_utf8(&self.bytes[..self.length]).unwrap_or("(not ASCII)")
    }
}

/// The name and version of the bootloader. Each is cut after 64 bytes.
pub struct BootloaderInfo {
    pub name: &'static str,
    pub version: &'static str,
}

/// Returns the bootloader's name and version, if Limine provided them.
pub fn bootloader_info() -> Option<BootloaderInfo> {
    let (name, version) = BOOT_INFO.get()?.bootloader.as_ref()?;
    Some(BootloaderInfo {
        name: name.as_str(),
        version: version.as_str(),
    })
}

/// Where the first framebuffer is, and its format.
struct FramebufferCopy {
    /// The pixel memory. It is not bootloader-reclaimable memory.
    address: NonNull<u8>,
    format: Format,
}

// SAFETY: The pixel memory does not belong to a thread. Only
// `take_framebuffer` reaches the memory through the pointer, and only once.
// `framebuffer_range` only reads the address.
unsafe impl Send for FramebufferCopy {}

// SAFETY: As for `Send`. A shared reference only gives a copy of the pointer.
unsafe impl Sync for FramebufferCopy {}

/// Returns the address and the format of the first framebuffer, if there is
/// one that Ferux can draw on.
///
/// # Safety
///
/// The pointers in `response`, and the framebuffer structure that they lead
/// to, must be valid as the protocol specifies, and aligned. Nothing may write
/// to that data during the call.
unsafe fn copy_framebuffer(response: &FramebufferResponse) -> Option<FramebufferCopy> {
    if response.framebuffer_count == 0 {
        return None;
    }
    // SAFETY: The protocol specifies `framebuffers` as a pointer to an array
    // of `framebuffer_count` pointers to entries. The caller guarantees that
    // they are valid, and there is at least one.
    let entry = unsafe { &**response.framebuffers };
    Some(FramebufferCopy {
        address: NonNull::new(entry.address)?,
        format: framebuffer_format(entry)?,
    })
}

/// Set once the framebuffer has been handed out.
static FRAMEBUFFER_TAKEN: AtomicBool = AtomicBool::new(false);

/// Returns the first framebuffer that Limine set up, if there is one in a
/// format that Ferux can draw on.
///
/// The framebuffer is handed out only once, so its owner is the only code
/// that can reach the pixel memory. Later calls return `None`.
pub fn take_framebuffer() -> Option<Framebuffer> {
    let FramebufferCopy { address, format } = BOOT_INFO.get()?.framebuffer.as_ref()?;
    if FRAMEBUFFER_TAKEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    // SAFETY: Limine maps the framebuffer at `address`, readable and
    // writable, for `pitch * height` bytes. That is `format.buffer_len()`,
    // which `Format::new` checked is at most `isize::MAX`. Ferux's own page
    // tables map the same bytes at the same address, which `paging::init`
    // checks. The memory is of the framebuffer kind, which Ferux never uses
    // for anything else, and every byte value is a valid `u8`.
    // `FRAMEBUFFER_TAKEN` makes sure that this is the only reference to the
    // memory, so it can be mutable and live for the rest of the run.
    let buffer = unsafe { slice::from_raw_parts_mut(address.as_ptr(), format.buffer_len()) };
    Some(Framebuffer {
        buffer,
        format: *format,
    })
}

/// Returns the virtual addresses of the framebuffer that
/// [`take_framebuffer`] hands out, also if it was handed out already.
#[cfg(any(target_os = "none", test))]
pub(crate) fn framebuffer_range() -> Option<Range<u64>> {
    let FramebufferCopy { address, format } = BOOT_INFO.get()?.framebuffer.as_ref()?;
    let start = address.as_ptr() as u64;
    Some(start..start + format.buffer_len() as u64)
}

/// The only memory model in the Limine protocol: pixels with red, green and
/// blue bit fields.
const MEMORY_MODEL_RGB: u8 = 1;

/// Returns the format of a framebuffer, or `None` if Ferux cannot draw on it.
fn framebuffer_format(entry: &FramebufferEntry) -> Option<Format> {
    if entry.memory_model != MEMORY_MODEL_RGB {
        return None;
    }
    Format::new(
        usize::try_from(entry.width).ok()?,
        usize::try_from(entry.height).ok()?,
        usize::try_from(entry.pitch).ok()?,
        entry.bits_per_pixel,
        Channel {
            size: entry.red_mask_size,
            shift: entry.red_mask_shift,
        },
        Channel {
            size: entry.green_mask_size,
            shift: entry.green_mask_shift,
        },
        Channel {
            size: entry.blue_mask_size,
            shift: entry.blue_mask_shift,
        },
    )
}

/// The kind of a memory region, as Limine reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    /// Free RAM.
    Usable,
    /// Reserved by the firmware or the hardware.
    Reserved,
    /// ACPI tables, which can be reused once they are no longer needed.
    AcpiReclaimable,
    /// ACPI non-volatile storage.
    AcpiNvs,
    /// Memory that does not work reliably.
    BadMemory,
    /// Data from the bootloader, such as its page tables. Reusable once it is
    /// no longer needed.
    BootloaderReclaimable,
    /// The kernel and its modules.
    ExecutableAndModules,
    /// The framebuffer.
    Framebuffer,
    /// Reserved, but mapped by the bootloader, such as ACPI and EFI runtime
    /// data.
    ReservedMapped,
    /// A kind that this version of Ferux does not know.
    Unknown(u64),
}

impl MemoryKind {
    fn from_raw(raw: u64) -> Self {
        match raw {
            0 => Self::Usable,
            1 => Self::Reserved,
            2 => Self::AcpiReclaimable,
            3 => Self::AcpiNvs,
            4 => Self::BadMemory,
            5 => Self::BootloaderReclaimable,
            6 => Self::ExecutableAndModules,
            7 => Self::Framebuffer,
            8 => Self::ReservedMapped,
            other => Self::Unknown(other),
        }
    }
}

/// One region of the physical memory map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryRegion {
    /// The physical start address.
    pub base: u64,
    /// The length in bytes.
    pub length: u64,
    pub kind: MemoryKind,
}

/// Why there is no copy of the memory map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryMapError {
    /// Limine did not provide a memory map.
    NotProvided,
    /// The memory map has more regions than [`MEMORY_MAP_LIMIT`]. Ferux then
    /// uses no part of it: a region that is left out could be memory that is
    /// in use.
    TooLong {
        /// The number of regions in the memory map.
        regions: u64,
    },
}

/// Copies the memory map to the start of `regions`, and returns how many
/// regions it has. If they do not fit, copies nothing.
///
/// # Safety
///
/// The pointers in `response`, and the entries that they lead to, must be
/// valid as the protocol specifies, and aligned. Nothing may write to that data
/// during the call.
unsafe fn copy_memory_map(
    response: &MemoryMapResponse,
    regions: &mut [MemoryRegion],
) -> Result<usize, MemoryMapError> {
    let too_long = MemoryMapError::TooLong {
        regions: response.entry_count,
    };
    let count = usize::try_from(response.entry_count).map_err(|_| too_long)?;
    let regions = regions.get_mut(..count).ok_or(too_long)?;
    // SAFETY: The protocol specifies `entries` as a pointer to an array of
    // `entry_count` pointers. The caller guarantees that it is valid.
    let entries = unsafe { slice::from_raw_parts(response.entries, count) };
    for (region, &entry) in regions.iter_mut().zip(entries) {
        // SAFETY: Each pointer in the array points to a memory map entry,
        // which the caller guarantees.
        let entry = unsafe { &*entry };
        *region = MemoryRegion {
            base: entry.base,
            length: entry.length,
            kind: MemoryKind::from_raw(entry.kind),
        };
    }
    Ok(count)
}

/// Returns the physical memory map, sorted by start address. It describes the
/// memory at the start of the kernel and never changes.
pub fn memory_map() -> Result<impl Iterator<Item = MemoryRegion> + Clone, MemoryMapError> {
    let info = BOOT_INFO.get().ok_or(MemoryMapError::NotProvided)?;
    Ok(info.memory_map()?.iter().copied())
}

/// Returns the files that Limine loaded next to the kernel, in the order of the
/// Limine configuration. There are none if the configuration lists none.
///
/// An error means that Limine loaded files, but Ferux uses none of them. Their
/// memory then stays unused.
pub fn modules() -> Result<impl Iterator<Item = Module> + Clone, ModulesError> {
    let copies = match BOOT_INFO.get() {
        Some(info) => info.modules.copies()?,
        None => &[],
    };
    Ok(copies.iter().map(|copy| Module {
        name: copy.name.as_str(),
        // SAFETY:
        // - The copy checked that the size fits a slice. Every byte value is a
        //   valid `u8`. The address of an empty module is not null either.
        // - Limine maps the module at this address, readable. Ferux's own page
        //   tables map the same bytes at the same address, which
        //   `paging::init` checks, and never unmap them.
        // - The bytes never change. By the protocol, the module has its pages
        //   to itself, and the checks of the copy make sure that they are not
        //   memory of the frame allocator, also not after it got the memory
        //   of the bootloader. `paging::init` maps them read-only, and refuses
        //   to map a page twice, so they are not the kernel image or the
        //   framebuffer. `map_device_page` refuses them. Ferux makes no other
        //   pointer to them, so nothing writes to them before the switch
        //   either.
        contents: unsafe { slice::from_raw_parts(copy.address.as_ptr(), copy.size) },
    }))
}

/// Returns the physical addresses of the pages of each module that
/// [`modules()`] returns. The range of an empty module is empty.
#[cfg(any(target_os = "none", test))]
pub(crate) fn module_pages() -> &'static [Range<u64>] {
    BOOT_INFO.get().map_or(&[], |info| info.modules.pages())
}

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::modules::File;
    use super::*;

    #[test]
    fn memory_kinds_follow_the_protocol_numbers() {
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
        for (number, kind) in (0..).zip(kinds) {
            assert_eq!(MemoryKind::from_raw(number), kind, "{number}");
        }
    }

    #[test]
    fn request_ids_start_with_the_common_magic() {
        assert_eq!(REQUESTS.memory_map.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.bootloader_info.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.framebuffer.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.hhdm.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.executable_address.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.modules.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.paging_mode.id[..2], COMMON_MAGIC);
    }

    #[test]
    fn requests_are_between_the_markers() {
        assert_eq!(offset_of!(Requests, start), 0);
        assert_eq!(
            offset_of!(Requests, base_revision),
            size_of_val(&START_MARKER)
        );
        assert_eq!(
            offset_of!(Requests, end),
            size_of::<Requests>() - size_of_val(&END_MARKER)
        );
    }

    #[test]
    fn paging_mode_request_has_the_protocol_layout() {
        // id[4], revision, response, mode, max_mode, min_mode.
        assert_eq!(size_of::<Request<(), PagingModeFields>>(), 9 * 8);
        assert_eq!(offset_of!(Request<(), PagingModeFields>, fields), 6 * 8);
        assert_eq!(REQUESTS.paging_mode.revision, 1);
        let fields = &REQUESTS.paging_mode.fields;
        assert_eq!([fields.mode, fields.max_mode, fields.min_mode], [0, 0, 0]);
        // A request without fields keeps the revision 0 layout.
        assert_eq!(size_of::<Request<HhdmResponse>>(), 6 * 8);
    }

    /// The framebuffer that QEMU has, but without an address.
    fn rgb_entry() -> FramebufferEntry {
        FramebufferEntry {
            address: ptr::null_mut(),
            width: 1280,
            height: 800,
            pitch: 5120,
            bits_per_pixel: 32,
            memory_model: MEMORY_MODEL_RGB,
            red_mask_size: 8,
            red_mask_shift: 16,
            green_mask_size: 8,
            green_mask_shift: 8,
            blue_mask_size: 8,
            blue_mask_shift: 0,
        }
    }

    #[test]
    fn framebuffer_format_reads_the_entry() {
        let mut entry = rgb_entry();
        let format = framebuffer_format(&entry).unwrap();
        assert_eq!((format.width(), format.height()), (1280, 800));
        assert_eq!(format.color(0x12, 0x34, 0x56), 0x0012_3456);

        // Ferux only knows the RGB memory model.
        entry.memory_model = 2;
        assert!(framebuffer_format(&entry).is_none());
    }

    #[test]
    fn nothing_is_known_before_the_copy() {
        // SAFETY: The host tests have no bootloader, so there is no memory
        // that this value could give access to.
        let memory = unsafe { BootloaderMemory::new() };
        let responses = Responses::read(&memory);
        assert!(responses.hhdm.is_none());
        assert!(responses.bootloader.is_none());
        assert!(responses.framebuffer.is_none());
        assert!(responses.executable_address.is_none());
        assert!(responses.memory_map.is_none());
        assert!(responses.modules.is_none());
        // Host tests never make the copy.
        assert!(take_bootloader_memory().is_none());
        assert!(bootloader_info().is_none());
        assert_eq!(memory_map().err(), Some(MemoryMapError::NotProvided));
        assert!(take_framebuffer().is_none());
        assert!(framebuffer_range().is_none());
        assert!(hhdm_offset().is_none());
        assert!(executable_address().is_none());
        assert_eq!(modules().unwrap().count(), 0);
        assert!(module_pages().is_empty());
    }

    /// Copies responses that a test made.
    fn copy(responses: &Responses<'_>) -> BootInfo {
        let mut info = BootInfo::new();
        // SAFETY: The tests build the responses as the protocol specifies,
        // from values that live until after the call.
        unsafe { info.copy(responses) };
        info
    }

    #[test]
    fn unanswered_requests_leave_everything_empty() {
        let info = copy(&Responses {
            hhdm: None,
            bootloader: None,
            framebuffer: None,
            executable_address: None,
            memory_map: None,
            modules: None,
        });
        assert!(info.hhdm_offset.is_none());
        assert!(info.bootloader.is_none());
        assert!(info.framebuffer.is_none());
        assert!(info.executable_address.is_none());
        assert_eq!(info.memory_map(), Err(MemoryMapError::NotProvided));
        assert!(info.modules.copies().unwrap().is_empty());
    }

    #[test]
    fn the_copies_do_not_need_the_responses() {
        // The pixel memory is not part of the responses.
        let mut pixels = [0u8; 4 * 4 * 2];
        let address = pixels.as_mut_ptr();
        // Everything else that the responses lead to is gone after this block.
        // Miri reports any use of it later.
        let info = {
            let name = String::from("Limine\0");
            let version = String::from("12.11.3\0");
            let entries = [(0x1000, 0x9_f000, 0), (0x10_0000, 0x1000, 5)]
                .map(|(base, length, kind)| Box::new(MemoryMapEntry { base, length, kind }));
            let entries = entries.each_ref().map(|entry| ptr::from_ref(&**entry));
            let entry = FramebufferEntry {
                address,
                width: 4,
                height: 2,
                pitch: 16,
                ..rgb_entry()
            };
            let framebuffers = [ptr::from_ref(&entry)];
            let path = String::from("/boot/modules/first\0");
            // Nothing reads the contents, so the address need not be valid.
            let file = File {
                revision: 0,
                address: ptr::without_provenance(0xffff_8000_0020_0000),
                size: 0x1001,
                path: path.as_ptr().cast(),
            };
            let files = [ptr::from_ref(&file)];
            copy(&Responses {
                hhdm: Some(&HhdmResponse {
                    revision: 0,
                    offset: 0xffff_8000_0000_0000,
                }),
                bootloader: Some(&BootloaderInfoResponse {
                    revision: 0,
                    name: name.as_ptr().cast(),
                    version: version.as_ptr().cast(),
                }),
                framebuffer: Some(&FramebufferResponse {
                    revision: 0,
                    framebuffer_count: 1,
                    framebuffers: framebuffers.as_ptr(),
                }),
                executable_address: Some(&ExecutableAddressResponse {
                    revision: 0,
                    physical_base: 0xa02_4000,
                    virtual_base: 0xffff_ffff_8000_0000,
                }),
                memory_map: Some(&MemoryMapResponse {
                    revision: 0,
                    entry_count: 2,
                    entries: entries.as_ptr(),
                }),
                modules: Some(&ModuleResponse {
                    revision: 0,
                    module_count: 1,
                    modules: files.as_ptr(),
                }),
            })
        };

        assert_eq!(info.hhdm_offset, Some(0xffff_8000_0000_0000));
        let (name, version) = info.bootloader.as_ref().unwrap();
        assert_eq!((name.as_str(), version.as_str()), ("Limine", "12.11.3"));
        let framebuffer = info.framebuffer.as_ref().unwrap();
        assert_eq!(framebuffer.address.as_ptr(), address);
        assert_eq!(framebuffer.format.buffer_len(), pixels.len());
        assert_eq!(
            info.executable_address,
            Some(ExecutableAddress {
                physical_base: 0xa02_4000,
                virtual_base: 0xffff_ffff_8000_0000,
            })
        );
        let region = |base, length, kind| MemoryRegion { base, length, kind };
        assert_eq!(
            info.memory_map().unwrap(),
            [
                region(0x1000, 0x9_f000, MemoryKind::Usable),
                region(0x10_0000, 0x1000, MemoryKind::BootloaderReclaimable),
            ]
        );
        let [module] = info.modules.copies().unwrap() else {
            panic!("there is one module");
        };
        assert_eq!((module.name.as_str(), module.size), ("first", 0x1001));
        assert_eq!(module.address.as_ptr() as u64, 0xffff_8000_0020_0000);
        assert!(info.modules.pages().iter().eq([&(0x20_0000..0x20_2000)]));
    }

    #[test]
    fn a_memory_map_that_does_not_fit_is_refused() {
        let empty = MemoryRegion {
            base: 0,
            length: 0,
            kind: MemoryKind::Usable,
        };
        let entry = MemoryMapEntry {
            base: 0x1000,
            length: 0x1000,
            kind: 1,
        };
        let entries = [ptr::from_ref(&entry); 3];
        let copy_to = |regions: &mut [MemoryRegion], entry_count| {
            let response = MemoryMapResponse {
                revision: 0,
                entry_count,
                entries: entries.as_ptr(),
            };
            // SAFETY: `entries` has 3 valid pointers. No test asks for more
            // entries than that with enough room for them.
            unsafe { copy_memory_map(&response, regions) }
        };

        let mut regions = [empty; 3];
        assert_eq!(copy_to(&mut regions, 3), Ok(3), "exactly full");
        assert!(regions.iter().all(|region| region.base == 0x1000));
        assert_eq!(copy_to(&mut regions, 0), Ok(0));

        let mut regions = [empty; 2];
        let too_long = |regions| Err(MemoryMapError::TooLong { regions });
        assert_eq!(copy_to(&mut regions, 3), too_long(3));
        assert_eq!(copy_to(&mut regions, u64::MAX), too_long(u64::MAX));
        assert_eq!(regions, [empty; 2], "nothing was copied");
    }

    #[test]
    fn a_framebuffer_that_ferux_cannot_use_is_left_out() {
        let copy_entry = |framebuffer_count, entry: &FramebufferEntry| {
            let framebuffers = [ptr::from_ref(entry)];
            let response = FramebufferResponse {
                revision: 0,
                framebuffer_count,
                framebuffers: framebuffers.as_ptr(),
            };
            // SAFETY: The array has one valid pointer, and only the first
            // one is read.
            unsafe { copy_framebuffer(&response) }
        };
        let mut entry = rgb_entry();
        assert!(copy_entry(1, &entry).is_none(), "no address");
        entry.address = NonNull::dangling().as_ptr();
        assert!(copy_entry(1, &entry).is_some());
        assert!(copy_entry(0, &entry).is_none(), "no framebuffer");
        entry.memory_model = 2;
        assert!(copy_entry(1, &entry).is_none(), "unknown memory model");
    }

    /// Copies a 0-terminated string.
    fn copy_text(string: &std::ffi::CStr) -> Text {
        // SAFETY: A `CStr` is 0-terminated, and nothing changes it while it
        // is borrowed.
        unsafe { Text::copy(string.as_ptr()) }
    }

    #[test]
    fn long_text_is_cut() {
        assert_eq!(copy_text(c"").as_str(), "");
        assert_eq!(copy_text(c"Limine").as_str(), "Limine");
        for length in [TEXT_LIMIT - 1, TEXT_LIMIT, TEXT_LIMIT + 1] {
            let string = std::ffi::CString::new("a".repeat(length)).unwrap();
            let kept = "a".repeat(length.min(TEXT_LIMIT));
            assert_eq!(copy_text(&string).as_str(), kept);
        }
        assert_eq!(copy_text(c"a\xffb").as_str(), "(not ASCII)");
    }
}
