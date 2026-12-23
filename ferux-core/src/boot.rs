//! Booting through the Limine boot protocol.
//!
//! The kernel asks Limine for information with *requests*: structures with a
//! fixed ID that Limine finds in the loaded kernel image. Before it starts the
//! kernel, Limine writes a pointer to its *response* into each request it
//! understood. The layouts and IDs follow the Limine protocol specification:
//! <https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md>
//!
//! The kernel defines its entry point with [`entry_point!`](crate::entry_point).
//! Ferux reads the responses only after entry and never writes to them.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char};
use core::sync::atomic::{AtomicBool, Ordering};
use core::{ptr, slice};

use crate::framebuffer::{Channel, Format, Framebuffer};

/// The base revision of the protocol that Ferux is written for.
const BASE_REVISION: u64 = 6;

/// The first two values of every request ID.
const COMMON_MAGIC: [u64; 2] = [0xc7b1_dd30_df4c_8b88, 0x0a82_e883_a194_f07b];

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
// Afterwards, Ferux only reads it, and the response is never written either,
// so sharing the request between threads is sound. Limine only reads the
// fields, and they are shared only if `F` allows it.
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

    /// The response, if Limine answered the request.
    fn response(&self) -> Option<&'static T> {
        // SAFETY: The pointer is valid to read, because it is a field of this
        // request. Limine wrote it before the kernel started, which the
        // compiler cannot see, so the read is volatile.
        let response = unsafe { ptr::read_volatile(self.response.get()) };
        // SAFETY: A pointer that Limine set points to a response of type `T`,
        // as the protocol specifies for this request ID. Responses are in
        // bootloader-reclaimable memory, which Ferux never reuses yet, so they
        // stay valid for the rest of the run. Nothing writes to them.
        unsafe { response.as_ref() }
    }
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
/// checks the base revision, switches to the kernel stack (see
/// [`crate::stack`]), then calls it.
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
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            let main: fn() -> ! = $main;
            $crate::boot::start(main)
        }
    };
}

/// Checks the base revision, switches to the kernel stack, and runs the
/// kernel's main function on it. [`entry_point!`] calls it. Do not call it
/// yourself: a second call panics.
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
    // Host builds have no kernel stack. They only compile this function.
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
// of its last section. Only their addresses are used. The memory at `_end`
// may not be mapped.
#[cfg(target_os = "none")]
unsafe extern "C" {
    static __executable_start: u8;
    static _end: u8;
}

/// Returns the virtual address range of the kernel image in memory, from its
/// first byte to the end of its last section.
#[cfg(target_os = "none")]
pub fn kernel_image() -> core::ops::Range<u64> {
    // Taking the address of a symbol does not read the memory there, so it is
    // safe. The linker defines both symbols for every executable it writes.
    let (start, end) = (&raw const __executable_start, &raw const _end);
    start as u64..end as u64
}

/// Returns the offset of the higher-half direct map (HHDM), if Limine
/// provided it. Limine maps physical memory at this virtual offset: physical
/// address `p` is at virtual address `offset + p`. With base revision 6 this
/// covers usable memory, bootloader-reclaimable memory such as the page
/// tables, the kernel, the framebuffer, ACPI memory and reserved memory that
/// the memory map marks as mapped. It does not cover device registers.
pub fn hhdm_offset() -> Option<u64> {
    REQUESTS.hhdm.response().map(|response| response.offset)
}

/// The name and version of the bootloader.
pub struct BootloaderInfo {
    pub name: &'static str,
    pub version: &'static str,
}

/// Returns the bootloader's name and version, if Limine provided them.
pub fn bootloader_info() -> Option<BootloaderInfo> {
    let response = REQUESTS.bootloader_info.response()?;
    // SAFETY: The protocol specifies both pointers as non-null pointers to
    // 0-terminated strings in bootloader-reclaimable memory, which stays
    // valid and unchanged for the rest of the run (see `Request::response`).
    let (name, version) = unsafe {
        (
            CStr::from_ptr(response.name),
            CStr::from_ptr(response.version),
        )
    };
    Some(BootloaderInfo {
        name: name.to_str().unwrap_or("(not ASCII)"),
        version: version.to_str().unwrap_or("(not ASCII)"),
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
    if FRAMEBUFFER_TAKEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    let response = REQUESTS.framebuffer.response()?;
    if response.framebuffer_count == 0 {
        return None;
    }
    // SAFETY: The protocol specifies `framebuffers` as a pointer to an array
    // of `framebuffer_count` pointers, so the first one is valid to read. The
    // array and the entries are in bootloader-reclaimable memory that stays
    // valid and unchanged for the rest of the run (see `Request::response`).
    let entry = unsafe { &**response.framebuffers };
    let format = framebuffer_format(entry)?;
    if entry.address.is_null() {
        return None;
    }
    // SAFETY: Limine maps the framebuffer at `address`, readable and
    // writable, for `pitch * height` bytes. That is `format.buffer_len()`,
    // which `Format::new` checked is at most `isize::MAX`. The memory is of
    // the framebuffer kind, which Ferux never uses for anything else, and
    // every byte value is a valid `u8`. `FRAMEBUFFER_TAKEN` makes sure that
    // this is the only reference to the memory, so it can be mutable and
    // live for the rest of the run.
    let buffer = unsafe { slice::from_raw_parts_mut(entry.address, format.buffer_len()) };
    Some(Framebuffer { buffer, format })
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
    /// Data from the bootloader, such as these responses. Reusable once it is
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

/// Returns the physical memory map, sorted by start address, if Limine
/// provided it.
pub fn memory_map() -> Option<impl Iterator<Item = MemoryRegion> + Clone> {
    let response = REQUESTS.memory_map.response()?;
    let count = usize::try_from(response.entry_count).ok()?;
    // SAFETY: The protocol specifies `entries` as a pointer to an array of
    // `entry_count` pointers, in bootloader-reclaimable memory that stays
    // valid and unchanged for the rest of the run (see `Request::response`).
    let entries = unsafe { slice::from_raw_parts(response.entries, count) };
    Some(entries.iter().map(|&entry| {
        // SAFETY: Each pointer in the array points to a memory map entry in
        // the same bootloader-reclaimable memory.
        let entry = unsafe { &*entry };
        MemoryRegion {
            base: entry.base,
            length: entry.length,
            kind: MemoryKind::from_raw(entry.kind),
        }
    }))
}

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn memory_kinds_follow_the_protocol_numbers() {
        assert_eq!(MemoryKind::from_raw(0), MemoryKind::Usable);
        assert_eq!(MemoryKind::from_raw(5), MemoryKind::BootloaderReclaimable);
        assert_eq!(MemoryKind::from_raw(8), MemoryKind::ReservedMapped);
        assert_eq!(MemoryKind::from_raw(9), MemoryKind::Unknown(9));
    }

    #[test]
    fn request_ids_start_with_the_common_magic() {
        assert_eq!(REQUESTS.memory_map.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.bootloader_info.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.framebuffer.id[..2], COMMON_MAGIC);
        assert_eq!(REQUESTS.hhdm.id[..2], COMMON_MAGIC);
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

    #[test]
    fn framebuffer_format_reads_the_entry() {
        let mut entry = FramebufferEntry {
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
        };
        let format = framebuffer_format(&entry).unwrap();
        assert_eq!((format.width(), format.height()), (1280, 800));
        assert_eq!(format.color(0x12, 0x34, 0x56), 0x0012_3456);

        // Ferux only knows the RGB memory model.
        entry.memory_model = 2;
        assert!(framebuffer_format(&entry).is_none());
    }

    #[test]
    fn requests_have_no_response_on_the_host() {
        // No bootloader runs the host tests, so nothing fills in a response.
        assert!(bootloader_info().is_none());
        assert!(memory_map().is_none());
        assert!(take_framebuffer().is_none());
        assert!(hhdm_offset().is_none());
    }
}
