//! Test kernel: Ferux's own page tables map what they should, and nothing
//! else.
//!
//! Switches to Ferux's own page tables and starts the timer, which maps the
//! local APIC. Then reads the tables that the CPU uses and checks them. Logs
//! each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::ops::Range;
use core::panic::PanicInfo;
use core::sync::atomic::AtomicU64;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::{self, InitError, MappedPage, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, stack, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The start of the higher half of the address space.
const HIGHER_HALF: u64 = 0xffff_8000_0000_0000;

/// The addresses for kernel memory and device registers.
const KERNEL_MEMORY: Range<u64> = 0xffff_ff00_0000_0000..0xffff_ff00_4000_0000;

/// The number of the PAT entry for each caching type.
const WRITE_BACK: u8 = 0;
const UNCACHED: u8 = 3;
const WRITE_COMBINING: u8 = 5;

/// A constant.
static CONSTANT: u64 = 0x0123_4567_89ab_cdef;

/// A constant with an address in it. The loader writes the address, so the
/// linker puts it in another place than `CONSTANT`.
static CONSTANT_WITH_ADDRESS: &u64 = &CONSTANT;

/// A variable.
static VARIABLE: AtomicU64 = AtomicU64::new(1);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    let early_init = paging::init();
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    let first_init = paging::init();
    let second_init = paging::init();
    info!("init before the IDT is loaded: {early_init:?}");
    info!("first init: {first_init:?}, second init: {second_init:?}");
    timer::init(None).expect("the timer is started only once, here");

    let mut passed = true;
    let mut check = |name: &str, ok: bool| {
        if ok {
            info!("ok: {name}");
        } else {
            error!("failed: {name}");
            passed = false;
        }
    };
    check(
        "init is refused before the IDT is loaded",
        early_init == Err(InitError::IdtNotLoaded),
    );
    check("init succeeds", first_init.is_ok());
    check(
        "a second init is refused",
        second_init == Err(InitError::AlreadyInitialized),
    );

    let summary = Summary::of_all_pages();
    info!("{summary:x?}");
    check(
        "no page is writable and executable",
        summary.writable_code == 0,
    );
    check("no page is for ring 3", summary.user == 0);
    check("some pages are large", summary.large > 0);
    check(
        "every page is in the higher half",
        summary.lowest >= HIGHER_HALF && lookup(0).is_none(),
    );
    check("the last page is not mapped", lookup(u64::MAX).is_none());
    check(
        "every page of the direct map is memory that Ferux uses",
        summary.unexpected == 0,
    );
    check(
        "every other page belongs to the kernel image",
        summary.outside_image == 0,
    );
    check(
        "the only uncached page is the local APIC",
        summary.uncached == 1 && cpu::local_apic_base() == Ok(summary.uncached_physical),
    );
    check(
        "the local APIC is the only page in the range for kernel memory",
        summary.kernel_memory == 1,
    );

    let code = main as *const () as u64;
    let constant = &raw const CONSTANT as u64;
    let constant_with_address = &raw const CONSTANT_WITH_ADDRESS as u64;
    let variable = &raw const VARIABLE as u64;
    // Whether each is writable and executable.
    for (name, address, rights) in [
        ("code", code, (false, true)),
        ("a constant", constant, (false, false)),
        (
            "a constant with an address",
            constant_with_address,
            (false, false),
        ),
        ("a variable", variable, (true, false)),
    ] {
        let page = lookup(address);
        let direct = page.and_then(|page| lookup(direct_map() + page.translate(address)));
        info!("{name}: {page:x?}, direct map: {direct:x?}");
        check(
            "it has the right access",
            page.is_some_and(|page| (page.writable, page.executable) == rights),
        );
        check(
            "the direct map allows the same writes and no execution",
            direct.is_some_and(|page| (page.writable, page.executable) == (rights.0, false)),
        );
    }

    check(
        "the whole kernel stack is writable",
        every_page(stack::kernel_stack(), |page| page.writable),
    );
    for (name, guard) in stack::guard_pages() {
        let guard = guard.address();
        info!("the guard page of the {name} stack: {guard:#x}");
        check("the guard page is not mapped", lookup(guard).is_none());
        let stack = guard + PAGE_SIZE;
        let stack_physical = lookup(stack).map(|page| page.translate(stack));
        check(
            "the guard page is not in the direct map",
            // The image is in one piece, so the guard page is right below.
            stack_physical
                .is_some_and(|physical| lookup(direct_map() + physical - PAGE_SIZE).is_none()),
        );
    }

    let normal = |page: &MappedPage| page.writable && page.pat_entry == WRITE_BACK;
    check(
        "all usable and reclaimable memory is mapped, writable and cached",
        memory(|kind| matches!(kind, MemoryKind::Usable | MemoryKind::BootloaderReclaimable))
            .all(|addresses| every_page(addresses, normal)),
    );
    let mut framebuffers = memory(|kind| kind == MemoryKind::Framebuffer).peekable();
    check(
        "the framebuffer is mapped, writable and write-combining",
        framebuffers.peek().is_some()
            && framebuffers.all(|addresses| {
                every_page(addresses, |page| {
                    page.writable && page.pat_entry == WRITE_COMBINING
                })
            }),
    );

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// What the page tables have in total.
#[derive(Debug)]
struct Summary {
    /// The number of pages that are both writable and executable.
    writable_code: usize,
    /// The number of pages that code in ring 3 can use.
    user: usize,
    /// The number of pages that are larger than 4 KiB.
    large: usize,
    /// The number of uncached pages, and the physical address of the last one.
    uncached: usize,
    uncached_physical: u64,
    /// The number of pages in the range for kernel memory.
    kernel_memory: usize,
    /// The number of pages in the direct map of memory that Ferux does not
    /// use.
    unexpected: usize,
    /// The number of pages above the direct map and outside of the range for
    /// kernel memory that are not the right page of the kernel image.
    outside_image: usize,
    /// The lowest address of a page.
    lowest: u64,
}

impl Summary {
    fn of_all_pages() -> Self {
        let mut summary = Self {
            writable_code: 0,
            user: 0,
            large: 0,
            uncached: 0,
            uncached_physical: 0,
            kernel_memory: 0,
            unexpected: 0,
            outside_image: 0,
            lowest: u64::MAX,
        };
        let image = boot::kernel_image();
        let image_physical = boot::executable_address()
            .expect("Limine reports where the kernel image is")
            .physical_base;
        paging::for_each_page(|page| {
            summary.writable_code += usize::from(page.writable && page.executable);
            summary.user += usize::from(page.user);
            summary.large += usize::from(page.size > PAGE_SIZE);
            if page.pat_entry == UNCACHED {
                summary.uncached += 1;
                summary.uncached_physical = page.physical;
            }
            // Kernel memory and the kernel image are above the direct map.
            if KERNEL_MEMORY.contains(&page.address) {
                summary.kernel_memory += 1;
            } else if page.address < image.start {
                let expected = page.address == direct_map() + page.physical
                    && is_in_use(page.physical..page.physical + page.size);
                summary.unexpected += usize::from(!expected);
            } else {
                let expected = image.contains(&page.address)
                    && page.physical == image_physical + (page.address - image.start);
                summary.outside_image += usize::from(!expected);
            }
            summary.lowest = summary.lowest.min(page.address);
        })
        .expect("the page tables can be read");
        summary
    }
}

/// Whether the memory at these physical addresses is in one region that the
/// direct map should have.
fn is_in_use(addresses: Range<u64>) -> bool {
    boot::memory_map()
        .expect("Limine provides a memory map")
        .any(|region| {
            let used = matches!(
                region.kind,
                MemoryKind::Usable
                    | MemoryKind::BootloaderReclaimable
                    | MemoryKind::ExecutableAndModules
                    | MemoryKind::Framebuffer
            );
            used && region.base <= addresses.start && addresses.end <= region.base + region.length
        })
}

/// The addresses in the direct map of each region whose kind is `wanted`.
fn memory(wanted: impl Fn(MemoryKind) -> bool) -> impl Iterator<Item = Range<u64>> {
    boot::memory_map()
        .expect("Limine provides a memory map")
        .filter(move |region| wanted(region.kind))
        .map(|region| {
            let start = direct_map() + region.base;
            start..start + region.length
        })
}

/// Whether every page in `addresses` is mapped and passes `test`.
fn every_page(addresses: Range<u64>, test: impl Fn(&MappedPage) -> bool) -> bool {
    let mut address = addresses.start;
    while address < addresses.end {
        match lookup(address) {
            Some(page) if test(&page) => address = page.address + page.size,
            _ => {
                error!("wrong page at {address:#x}");
                return false;
            }
        }
    }
    true
}

fn lookup(address: u64) -> Option<MappedPage> {
    paging::lookup(address).expect("the page tables can be read")
}

fn direct_map() -> u64 {
    boot::hhdm_offset().expect("Limine provides a direct map")
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
