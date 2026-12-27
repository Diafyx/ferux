//! Test kernel: map a page of device registers.
//!
//! Switches to Ferux's own page tables, maps the local APIC registers twice,
//! reads the version register, and checks how the page is mapped. Also checks
//! that a page before the switch, pages that the memory map lists as memory,
//! and addresses that are not page-aligned or too high are refused. Logs each
//! check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::ops::Range;
use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames;
use ferux_core::paging::{self, DevicePage, Error, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The addresses for kernel memory and device registers.
const KERNEL_MEMORY: Range<u64> = 0xffff_ff00_0000_0000..0xffff_ff00_4000_0000;

/// The offset of the local APIC version register.
const APIC_VERSION: usize = 0x30;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    let apic = cpu::local_apic_base().expect("the CPU has a local APIC");
    let early = paging::map_device_page(apic);
    paging::init().expect("the page tables are switched only once, here");

    let usable = boot::memory_map()
        .expect("Limine provides a memory map")
        .find(|region| region.kind == MemoryKind::Usable && region.length >= PAGE_SIZE)
        .map(|region| region.base.next_multiple_of(PAGE_SIZE))
        .expect("the memory map has usable memory");
    info!("usable page: {usable:#x}, local APIC: {apic:#x}");

    let not_aligned = paging::map_device_page(apic + 4);
    // No x86-64 CPU has more than 52 physical address bits.
    let too_high = paging::map_device_page(1 << 52);
    let memory = paging::map_device_page(usable);
    let first = paging::map_device_page(apic);
    let second = paging::map_device_page(apic);

    let read_version = |page: &Result<DevicePage, Error>| {
        page.as_ref().map_or(0, |page| page.read_u32(APIC_VERSION))
    };
    let version = read_version(&first);
    let second_version = read_version(&second);
    info!("first: {first:x?}, second: {second:x?}, version: {version:#x}");
    let lookup = |address| paging::lookup(address).ok().flatten();
    let mapped = first.as_ref().ok().and_then(|page| lookup(page.address()));
    info!("mapped: {mapped:x?}");

    let checks = [
        (
            "a device page before the switch is refused",
            matches!(early, Err(Error::NotReady)),
        ),
        (
            "an address that is not page-aligned is refused",
            matches!(not_aligned, Err(Error::NotAligned)),
        ),
        (
            "an address that the CPU cannot have is refused",
            matches!(too_high, Err(Error::AddressTooHigh)),
        ),
        (
            "a usable memory page is refused",
            matches!(memory, Err(Error::NotDeviceMemory)),
        ),
        (
            "the local APIC page is in the range for kernel memory",
            first
                .as_ref()
                .is_ok_and(|page| KERNEL_MEMORY.contains(&page.address())),
        ),
        (
            "it has a guard page on each side",
            first.as_ref().is_ok_and(|page| {
                lookup(page.address() - PAGE_SIZE).is_none()
                    && lookup(page.address() + PAGE_SIZE).is_none()
            }),
        ),
        (
            "a second mapping has another address and the same registers",
            matches!((&first, &second), (Ok(a), Ok(b)) if a.address() != b.address())
                && version == second_version,
        ),
        // PAT entry 3 is uncached.
        (
            "the local APIC page is uncached, writable and not executable",
            mapped.is_some_and(|page| {
                page.physical == apic && page.pat_entry == 3 && page.writable && !page.executable
            }),
        ),
        // The version register: bits 0 to 7 are the version, 0x10 to 0x15
        // for an integrated local APIC. Bits 16 to 23 are the number of
        // local vector table entries minus 1, at least 3.
        (
            "the local APIC version register reads as an integrated APIC",
            (0x10..=0x15).contains(&(version & 0xff)) && (version >> 16) & 0xff >= 3,
        ),
    ];

    let mut passed = true;
    for (check, ok) in checks {
        if ok {
            info!("ok: {check}");
        } else {
            error!("failed: {check}");
            passed = false;
        }
    }
    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
