//! The Global Descriptor Table (GDT) and the Task State Segment (TSS).
//!
//! In 64-bit mode, the CPU ignores most of what segments used to do, such as
//! the base address and the limit of code and data. Three things are still
//! needed:
//!
//! - Code segments. They tell the CPU to run 64-bit code, and in which ring:
//!   ring 0, the most privileged level, for the kernel, and ring 3 for programs.
//! - Data segments, for the stack segment register, also one for each ring.
//! - A TSS. In 64-bit mode it holds no task state, only stack addresses. One is
//!   for the change from ring 3 to ring 0 (see [`user_mode`](super::user_mode)). The
//!   Interrupt Stack Table (IST) lists stacks that the CPU switches to before
//!   it runs the handler of a chosen exception, whatever the stack pointer
//!   was. The double fault handler needs this, because a double fault often
//!   happens when the stack itself is broken.
//!
//! Limine's GDT is in bootloader-reclaimable memory, which Ferux reuses later
//! in the boot. So Ferux builds its own GDT and TSS in the kernel image and
//! loads them with [`init`]. It uses no Local Descriptor Table (LDT), a second table of
//! segments.
//!
//! The layout of the GDT:
//!
//! | Selector | Entry |
//! |---|---|
//! | `0x00` | The null descriptor, which the CPU never uses |
//! | `0x08` | [`KERNEL_CODE`]: 64-bit code, ring 0 |
//! | `0x10` | [`KERNEL_DATA`]: data, ring 0 |
//! | `0x18` | [`USER_DATA`]: data, ring 3 |
//! | `0x20` | [`USER_CODE`]: 64-bit code, ring 3 |
//! | `0x28` | [`TSS`]: the TSS, which takes two entries |
//!
//! The `syscall` and `sysret` instructions need this order. `syscall` takes the
//! kernel data segment from the entry after the kernel code segment. `sysret`
//! takes the code segment for 64-bit programs from the entry after the user data
//! segment. Ferux does not use them yet.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::mem::{offset_of, size_of};
#[cfg(target_os = "none")]
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::paging::GuardPage;
use crate::stack::GuardedStack;

/// The selector of the 64-bit kernel code segment.
pub const KERNEL_CODE: u16 = 0x08;

/// The selector of the kernel data segment.
pub const KERNEL_DATA: u16 = 0x10;

/// The ring of programs, as the low two bits of a selector.
const USER_RING: u16 = 3;

/// The selector of the data segment for programs. Its low two bits are 3, the
/// ring that may use it.
pub const USER_DATA: u16 = 0x18 | USER_RING;

/// The selector of the 64-bit code segment for programs. Its low two bits are
/// 3, the ring that the code runs in.
pub const USER_CODE: u16 = 0x20 | USER_RING;

/// The selector of the TSS.
pub const TSS: u16 = 0x28;

/// The number of 8-byte entries in the GDT.
const GDT_ENTRIES: usize = 7;

/// The size of each IST stack.
pub const IST_STACK_SIZE: usize = 16 * 1024;

/// The stacks in the Interrupt Stack Table. The value of each is the number
/// that an IDT entry uses to pick the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IstStack {
    /// For double faults.
    DoubleFault = 1,
    /// For non-maskable interrupts.
    NonMaskableInterrupt = 2,
    /// For machine checks.
    MachineCheck = 3,
}

/// The number of IST stacks, one for each [`IstStack`].
const IST_STACK_COUNT: usize = 3;

/// The code segment descriptor: present, ring 0, code, readable, 64-bit.
/// Base and limit are ignored in 64-bit mode. The accessed bit is already
/// set, so the CPU does not write it.
const KERNEL_CODE_DESCRIPTOR: u64 = 0x00af_9b00_0000_ffff;

/// The data segment descriptor: present, ring 0, data, writable. The
/// accessed bit is already set, so the CPU does not write it.
const KERNEL_DATA_DESCRIPTOR: u64 = 0x00cf_9300_0000_ffff;

/// The data segment descriptor for programs: as [`KERNEL_DATA_DESCRIPTOR`], but
/// ring 3.
const USER_DATA_DESCRIPTOR: u64 = 0x00cf_f300_0000_ffff;

/// The code segment descriptor for programs: as [`KERNEL_CODE_DESCRIPTOR`], but
/// ring 3.
const USER_CODE_DESCRIPTOR: u64 = 0x00af_fb00_0000_ffff;

/// The access byte of the TSS descriptor: present, ring 0, available 64-bit
/// TSS. `ltr` changes it to "busy".
const TSS_ACCESS: u64 = 0x89;

/// The TSS in its 64-bit layout. The CPU reads it at fixed offsets, so it is
/// packed: `rsp` starts at offset 4, which is not 8-byte aligned.
#[repr(C, packed(4))]
struct TaskStateSegment {
    reserved_0: u32,
    /// The stack pointers for a change to rings 0 to 2. Ferux uses only the one for
    /// ring 0, see [`entry_stack_slot`].
    rsp: [u64; 3],
    reserved_1: u64,
    /// The Interrupt Stack Table: the top of IST stacks 1 to 7.
    ist: [u64; 7],
    reserved_2: u64,
    reserved_3: u16,
    /// The offset of the I/O permission bitmap. It is the size of the TSS,
    /// which means that there is no bitmap.
    io_map_base: u16,
}

const TSS_SIZE: usize = size_of::<TaskStateSegment>();
const _: () = assert!(TSS_SIZE == 104);

impl TaskStateSegment {
    const fn new(ist: [u64; 7]) -> Self {
        Self {
            reserved_0: 0,
            rsp: [0; 3],
            reserved_1: 0,
            ist,
            reserved_2: 0,
            reserved_3: 0,
            io_map_base: TSS_SIZE as u16,
        }
    }
}

/// The GDT and the TSS.
#[repr(C, align(16))]
struct Tables {
    gdt: [u64; GDT_ENTRIES],
    tss: TaskStateSegment,
}

struct TablesCell(UnsafeCell<Tables>);

// SAFETY: `init` writes the tables, and `LOADED` lets it run only once. After that,
// only two things change: the CPU writes the TSS descriptor in `ltr`, and
// `user_mode::enter` writes the stack pointer for ring 0, with interrupts off.
// `active`, `memory_in_use` and `entry_stack` read the tables through raw pointers,
// and the first two do not read that stack pointer. Ferux runs on one CPU core, and
// Rust code never creates a reference to the contents. So sharing the cell between
// threads is sound.
unsafe impl Sync for TablesCell {}

static TABLES: TablesCell = TablesCell(UnsafeCell::new(Tables {
    gdt: [0; GDT_ENTRIES],
    tss: TaskStateSegment::new([0; 7]),
}));

/// The IST stacks, in the order of [`IstStack`]. Each one has a guard page.
///
/// Only the CPU and the handler that runs on a stack use it. The handlers of
/// the exceptions that use these stacks never return. So if a second one starts
/// on the same stack, the first one never runs again.
static IST_STACKS: [GuardedStack<IST_STACK_SIZE>; IST_STACK_COUNT] =
    [const { GuardedStack::new() }; IST_STACK_COUNT];

/// Set by the first call to [`init`].
static LOADED: AtomicBool = AtomicBool::new(false);

/// [`init`] was called before. The tables are loaded only once.
#[derive(Debug, PartialEq, Eq)]
pub struct AlreadyLoaded;

/// The operand of `lgdt`, `sgdt` and `lidt`: the size of the table minus 1,
/// and its address.
#[repr(C, packed)]
pub(super) struct DescriptorTablePointer {
    pub(super) limit: u16,
    pub(super) base: u64,
}

/// Whether [`init`] has run.
pub(super) fn is_loaded() -> bool {
    LOADED.load(Ordering::Acquire)
}

/// Returns the guard page below each IST stack, in the order of [`IstStack`].
pub(crate) fn ist_guard_pages() -> [&'static GuardPage; IST_STACK_COUNT] {
    IST_STACKS.each_ref().map(GuardedStack::guard)
}

/// Returns the place in the TSS of the stack pointer for ring 0. The CPU loads it when
/// an exception or an interrupt stops code in ring 3, except if the IDT entry selects an
/// IST stack.
///
/// The address is only 4-byte aligned.
#[cfg_attr(
    not(target_os = "none"),
    allow(dead_code, reason = "host builds never enter ring 3")
)]
pub(super) fn entry_stack_slot() -> *mut u64 {
    let tables = TABLES.0.get().cast::<u8>();
    tables
        .wrapping_add(offset_of!(Tables, tss) + offset_of!(TaskStateSegment, rsp))
        .cast()
}

/// Returns the stack pointer for ring 0 from the TSS.
///
/// # Safety
///
/// Interrupts must be off, so that no other code writes the value during the read.
pub(super) unsafe fn entry_stack() -> u64 {
    // SAFETY: The slot is a field of a static, so it is valid. Only `user_mode::enter`
    // writes it, on the same CPU core and with interrupts off. The caller guarantees that
    // no interrupt lets such code run now. The field need not be 8-byte aligned, so the
    // read is unaligned.
    unsafe { entry_stack_slot().read_unaligned() }
}

/// Builds Ferux's GDT and TSS, loads them, and reloads every segment
/// register and the task register. It also tells the CPU that there is no LDT.
/// Call it once, at boot, on the CPU core that boots.
///
/// A second call changes nothing and returns [`AlreadyLoaded`].
pub fn init() -> Result<(), AlreadyLoaded> {
    if LOADED.swap(true, Ordering::AcqRel) {
        return Err(AlreadyLoaded);
    }

    let mut ist = [0; 7];
    for (entry, stack) in ist.iter_mut().zip(&IST_STACKS) {
        // The stack grows down, so the CPU starts at the end of the memory.
        // The end is page-aligned, so it is 16-byte aligned too, as the CPU
        // and Rust code expect.
        *entry = stack.addresses().end;
    }

    let tables = TABLES.0.get();
    let gdt = tables as u64 + offset_of!(Tables, gdt) as u64;
    let contents = Tables {
        gdt: gdt_entries(tables as u64 + offset_of!(Tables, tss) as u64),
        tss: TaskStateSegment::new(ist),
    };
    // SAFETY: `tables` points to a static, so it is valid. `LOADED` was
    // false, so this is the only call that gets here. The CPU does not use
    // the tables yet, and Rust code never creates a reference to them, so
    // nothing else reads or writes them now.
    unsafe { tables.write(contents) };
    let pointer = DescriptorTablePointer {
        limit: (size_of::<[u64; GDT_ENTRIES]>() - 1) as u16,
        base: gdt,
    };

    // SAFETY:
    // - The GDT and the TSS are in a static, so they stay valid for the rest
    //   of the run. The static is writable memory, as `ltr` needs: it sets
    //   the busy bit in the TSS descriptor.
    // - The entries at `KERNEL_CODE` and `KERNEL_DATA` are a valid 64-bit
    //   code segment and a valid data segment for ring 0, the ring the kernel
    //   runs in. So the code runs on in the same mode after each reload.
    // - The far return pops the new code selector and the address of the
    //   label right after it, so execution continues at the next
    //   instruction. It pops what the two pushes before it pushed, so the
    //   stack ends as it started.
    // - In 64-bit mode, the data segment base is 0 and its limit is not
    //   checked, so memory accesses through SS, DS, ES, FS and GS are
    //   unchanged. Ferux does not use the FS and GS base registers.
    // - `TSS` selects a valid, available 64-bit TSS descriptor. `LOADED`
    //   makes sure `ltr` runs only once, so the descriptor is not busy yet.
    // - `lldt` with the null selector reads no descriptor. It marks the LDT as
    //   invalid, so every use of a selector for the LDT faults (Intel SDM,
    //   Volume 2A, "LLDT"). The kernel uses no such selector. After a reset, the
    //   LDT is in the first 64 KiB, which is in the half for programs, although
    //   nothing is mapped there. Limine loads the null selector too (base
    //   revision 5 and later), but the kernel does not depend on that.
    unsafe {
        asm!(
            "lgdt [{pointer}]",
            "push {code}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ss, {data:x}",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov fs, {data:x}",
            "mov gs, {data:x}",
            "ltr {tss:x}",
            "lldt {no_ldt:x}",
            pointer = in(reg) &raw const pointer,
            code = in(reg) u64::from(KERNEL_CODE),
            data = in(reg) KERNEL_DATA,
            tss = in(reg) TSS,
            no_ldt = in(reg) 0_u16,
            tmp = out(reg) _,
            options(preserves_flags),
        );
    }
    Ok(())
}

/// The descriptor tables that the CPU uses, as the CPU reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    /// The address of the GDT.
    pub gdt: u64,
    /// The address of the TSS, read from its descriptor in the GDT. `None`
    /// if the task register selects no descriptor inside the GDT.
    pub tss: Option<u64>,
    /// The code segment selector (CS).
    pub code_segment: u16,
    /// The stack segment selector (SS).
    pub stack_segment: u16,
    /// The task register (TR).
    pub task_register: u16,
}

/// Returns the descriptor tables and selectors that the CPU uses now.
pub fn active() -> Active {
    let mut pointer = DescriptorTablePointer { limit: 0, base: 0 };
    let (code_segment, stack_segment, task_register): (u16, u16, u16);
    // SAFETY: `sgdt` writes 10 bytes to `pointer`, which is a local of that
    // size. The other instructions only copy registers into registers. None
    // of them changes the CPU state.
    unsafe {
        asm!(
            "sgdt [{pointer}]",
            "mov {cs:x}, cs",
            "mov {ss:x}, ss",
            "str {tr:x}",
            pointer = in(reg) &raw mut pointer,
            cs = out(reg) code_segment,
            ss = out(reg) stack_segment,
            tr = out(reg) task_register,
            options(nostack, preserves_flags),
        );
    }
    let (base, limit) = (pointer.base, u64::from(pointer.limit));

    // A 64-bit TSS descriptor takes 16 bytes. The low 3 bits of a selector
    // are not part of the offset.
    let offset = u64::from(task_register & !0b111);
    let tss = (offset != 0 && offset + 15 <= limit).then(|| {
        let entry = (base + offset) as *const u64;
        // SAFETY: The CPU uses this GDT, so all of it, up to its limit, is
        // mapped, and the check above keeps both entries inside the limit.
        // Nothing writes to it now: only `ltr` in `init` changes a GDT that is
        // in use. The table need not be 8-byte aligned, so the reads are
        // unaligned.
        let (low, high) = unsafe { (entry.read_unaligned(), entry.add(1).read_unaligned()) };
        tss_base(low, high)
    });

    Active {
        gdt: base,
        tss,
        code_segment,
        stack_segment,
        task_register,
    }
}

/// Returns the addresses of the memory that the CPU uses through the GDT: the
/// GDT, the TSS, and the IST stacks. They come from the registers and the
/// tables that the CPU uses, not from this module's statics.
///
/// # Panics
///
/// If [`init`] has not run.
#[cfg(target_os = "none")]
pub(crate) fn memory_in_use() -> [Range<u64>; 2 + IST_STACK_COUNT] {
    assert!(is_loaded(), "the GDT is not loaded");
    let active = active();
    let tss = active.tss.expect("the task register selects a TSS");
    let ist = (tss as *const u8).wrapping_add(offset_of!(TaskStateSegment, ist));
    // SAFETY: The CPU uses this TSS, so it is mapped. `is_loaded` shows that
    // it is the one that `init` built, with seven stack addresses at this
    // offset, and nothing writes them after `ltr`. The fields need not be
    // 8-byte aligned, so the read is unaligned.
    let ist = unsafe { ist.cast::<[u64; IST_STACK_COUNT]>().read_unaligned() };
    let [stack_1, stack_2, stack_3] = ist.map(|top| top - IST_STACK_SIZE as u64..top);
    [
        active.gdt..active.gdt + size_of::<[u64; GDT_ENTRIES]>() as u64,
        tss..tss + TSS_SIZE as u64,
        stack_1,
        stack_2,
        stack_3,
    ]
}

/// Returns the entries of the GDT, with a descriptor for the TSS at `tss_base`.
const fn gdt_entries(tss_base: u64) -> [u64; GDT_ENTRIES] {
    let [tss_low, tss_high] = tss_descriptor(tss_base);
    [
        0,
        KERNEL_CODE_DESCRIPTOR,
        KERNEL_DATA_DESCRIPTOR,
        USER_DATA_DESCRIPTOR,
        USER_CODE_DESCRIPTOR,
        tss_low,
        tss_high,
    ]
}

/// Returns the two GDT entries of a descriptor for the TSS at `base`.
const fn tss_descriptor(base: u64) -> [u64; 2] {
    let limit = (TSS_SIZE - 1) as u64;
    let low = (limit & 0xffff)
        | ((base & 0xff_ffff) << 16)
        | (TSS_ACCESS << 40)
        | (((limit >> 16) & 0xf) << 48)
        | (((base >> 24) & 0xff) << 56);
    [low, base >> 32]
}

/// Returns the base address in the two GDT entries of a TSS descriptor.
const fn tss_base(low: u64, high: u64) -> u64 {
    ((low >> 16) & 0xff_ffff) | (((low >> 56) & 0xff) << 24) | (high << 32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paging::PAGE_SIZE;

    #[test]
    fn a_guard_page_is_right_below_each_ist_stack() {
        for (stack, guard) in IST_STACKS.iter().zip(ist_guard_pages()) {
            let stack = stack.addresses();
            assert_eq!(guard.address() + PAGE_SIZE, stack.start);
            assert_eq!(stack.end - stack.start, 16 * 1024);
            assert_eq!(stack.end % PAGE_SIZE, 0);
        }
    }

    #[test]
    fn tss_descriptor_has_the_base_limit_and_type() {
        let [low, high] = tss_descriptor(0x1122_3344_5566_7788);
        assert_eq!(low, 0x5500_8966_7788_0067);
        assert_eq!(high, 0x1122_3344);
    }

    #[test]
    fn tss_base_reads_back_the_descriptor_base() {
        for base in [0, 0xffff_ffff_8001_7c20, 0x1122_3344_5566_7788, u64::MAX] {
            let [low, high] = tss_descriptor(base);
            assert_eq!(tss_base(low, high), base);
        }
    }

    #[test]
    fn code_descriptors_are_64_bit_code_for_their_ring() {
        for (d, ring) in [(KERNEL_CODE_DESCRIPTOR, 0), (USER_CODE_DESCRIPTOR, 3)] {
            assert_eq!((d >> 47) & 1, 1, "present");
            assert_eq!((d >> 45) & 0b11, ring, "ring");
            assert_eq!((d >> 44) & 1, 1, "not a system segment");
            assert_eq!((d >> 43) & 1, 1, "code");
            assert_eq!(
                (d >> 42) & 1,
                0,
                "only code of the same ring can jump to it"
            );
            assert_eq!((d >> 40) & 1, 1, "accessed");
            assert_eq!((d >> 53) & 1, 1, "64-bit (L)");
            assert_eq!((d >> 54) & 1, 0, "D must be 0 when L is 1");
        }
    }

    #[test]
    fn data_descriptors_are_writable_data_for_their_ring() {
        for (d, ring) in [(KERNEL_DATA_DESCRIPTOR, 0), (USER_DATA_DESCRIPTOR, 3)] {
            assert_eq!((d >> 47) & 1, 1, "present");
            assert_eq!((d >> 45) & 0b11, ring, "ring");
            assert_eq!((d >> 44) & 1, 1, "not a system segment");
            assert_eq!((d >> 43) & 1, 0, "data");
            assert_eq!((d >> 42) & 1, 0, "grows up");
            assert_eq!((d >> 41) & 1, 1, "writable");
            assert_eq!((d >> 40) & 1, 1, "accessed");
        }
    }

    #[test]
    fn selectors_match_the_table_layout() {
        let tss_address = 0xffff_ffff_8001_7c20;
        let entries = gdt_entries(tss_address);
        let entry = |selector: u16| entries[usize::from(selector / 8)];
        assert_eq!(entries[0], 0);
        assert_eq!(entry(KERNEL_CODE), KERNEL_CODE_DESCRIPTOR);
        assert_eq!(entry(KERNEL_DATA), KERNEL_DATA_DESCRIPTOR);
        assert_eq!(entry(USER_DATA), USER_DATA_DESCRIPTOR);
        assert_eq!(entry(USER_CODE), USER_CODE_DESCRIPTOR);
        assert_eq!(entry(TSS), tss_descriptor(tss_address)[0]);
        assert_eq!(entry(TSS + 8), tss_descriptor(tss_address)[1]);
        assert_eq!(usize::from(TSS) + 2 * 8, size_of_val(&entries));
        assert_eq!(IstStack::DoubleFault as usize, 1);
        assert_eq!(IstStack::MachineCheck as usize, IST_STACK_COUNT);
    }

    /// The offsets are from the manuals of Intel and AMD.
    #[test]
    fn tss_has_its_fields_where_the_cpu_reads_them() {
        assert_eq!(offset_of!(TaskStateSegment, rsp), 0x4);
        assert_eq!(offset_of!(TaskStateSegment, ist), 0x24);
        assert_eq!(offset_of!(TaskStateSegment, io_map_base), 0x66);
        let tss = TABLES.0.get() as usize + offset_of!(Tables, tss);
        assert_eq!(entry_stack_slot() as usize, tss + 0x4);
    }

    /// The limit in the descriptor is the last byte of the TSS. A bitmap that starts
    /// after it is no bitmap, so ring 3 cannot use any I/O port.
    #[test]
    fn tss_has_no_io_permission_bitmap() {
        let limit = tss_descriptor(0)[0] & 0xffff;
        let base = TaskStateSegment::new([0; 7]).io_map_base;
        assert!(u64::from(base) > limit);
    }

    #[test]
    fn selectors_have_their_ring_in_the_low_bits() {
        let rings = [KERNEL_CODE, KERNEL_DATA, USER_DATA, USER_CODE, TSS].map(|s| s & 0b11);
        assert_eq!(rings, [0, 0, 3, 3, 0]);
    }

    /// `syscall` and `sysret` compute the selectors from two numbers in a
    /// register: the kernel code selector, and a base for programs.
    #[test]
    fn the_order_fits_syscall_and_sysret() {
        assert_eq!(KERNEL_DATA, KERNEL_CODE + 8);
        let base = USER_DATA - 8;
        assert_eq!(USER_CODE, base + 16);
    }
}
