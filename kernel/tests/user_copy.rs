//! Test kernel: copy data between the kernel and the memory of a program.
//!
//! Copies in both directions across a page border, for an address space that the
//! CPU does not use, and lets the CPU read the result at the addresses of the
//! program. Then uses addresses that a program must not name: each is an error,
//! and the kernel goes on. Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt};
use ferux_core::paging::pages::{self, Guards, Pages};
use ferux_core::paging::user_space::{Access, CopyError, UserSpace};
use ferux_core::paging::{self, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, stack};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Two writable pages, then a read-only one. The page after it is missing.
const WRITABLE: u64 = 0x40_0000;
const READ_ONLY: u64 = WRITABLE + 2 * PAGE_SIZE;
const MISSING: u64 = READ_ONLY + PAGE_SIZE;

/// The border between the two writable pages.
const BORDER: u64 = WRITABLE + PAGE_SIZE;

/// Memory of the kernel, which no program may read or change.
static SECRET: AtomicU64 = AtomicU64::new(0x5ec2_e700_5ec2_e700);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");

    let mut passed = true;
    let mut check = |name: &str, ok: bool| {
        if ok {
            info!("ok: {name}");
        } else {
            error!("failed: {name}");
            passed = false;
        }
    };

    let mut space = new_space();
    let other = new_space();
    let start = BORDER - 0x800;
    let mut data = buffer();
    for (index, byte) in data.bytes_mut().iter_mut().enumerate() {
        *byte = (index % 251) as u8 + 1;
    }
    let data = data.bytes();
    let first_8: [u8; 8] = data[..8].try_into().expect("8 bytes are 8 bytes");
    let at_border: [u8; 8] = data[0x800..0x808].try_into().expect("8 bytes are 8 bytes");

    check(
        "data is written across a page border",
        space.write(start, data) == Ok(()),
    );
    check(
        "the CPU reads it at the addresses of the program",
        space.activate(|active| {
            active.read(start) == u64::from_le_bytes(first_8)
                && active.read(BORDER) == u64::from_le_bytes(at_border)
                && active.read(start - 8) == 0
                && active.read(start + data.len() as u64) == 0
        }),
    );
    let mut copy = buffer();
    check(
        "the same data is read back across the border",
        space.read(start, copy.bytes_mut()) == Ok(()) && copy.bytes() == data,
    );
    copy.bytes_mut().fill(0);
    check(
        "it is also read while the CPU uses the address space",
        space.activate(|_| space.read(start, copy.bytes_mut())) == Ok(()) && copy.bytes() == data,
    );
    check(
        "a number is read across the border",
        space.read_u32(BORDER - 2)
            == Ok(u32::from_le_bytes(
                data[0x7fe..0x802].try_into().expect("4 bytes are 4 bytes"),
            )),
    );
    check(
        "another address space has its own data there",
        other.read(start, copy.bytes_mut()) == Ok(()) && is_filled(copy.bytes(), 0),
    );

    // Addresses of the kernel: a variable, code, and the start of the upper half.
    let secret = &raw const SECRET as u64;
    let code = main as *const () as u64;
    let outside = [secret, code, 0xffff_8000_0000_0000, 0, 0x7fff_ffff_f000];
    let before = SECRET.load(Ordering::Relaxed);
    let refused = Err(CopyError::OutsideRange);
    let mut bytes = [0xee; 8];
    check(
        "addresses of the kernel and other wrong ones cannot be read",
        outside
            .iter()
            .all(|&address| space.read(address, &mut bytes) == refused)
            && bytes == [0xee; 8],
    );
    check(
        "nothing can be written there",
        outside
            .iter()
            .all(|&address| space.write(address, &bytes) == refused)
            && SECRET.load(Ordering::Relaxed) == before,
    );
    check(
        "a length that wraps around is refused",
        space.read(u64::MAX - 3, &mut bytes) == refused
            && space.write(u64::MAX - 3, &bytes) == refused,
    );
    check(
        "a read-only page can be read, but not written",
        space.write(READ_ONLY, &bytes) == Err(CopyError::NotWritable)
            && space.read_u64(READ_ONLY) == Ok(0),
    );
    check(
        "a write that fails has written the pages before the wrong one",
        space.write(READ_ONLY - 4, &bytes) == Err(CopyError::NotWritable)
            && space.read_u32(READ_ONLY - 4) == Ok(0xeeee_eeee)
            && space.read_u64(READ_ONLY) == Ok(0),
    );
    check(
        "a page that is not mapped is an error",
        space.read(MISSING - 4, &mut bytes) == Err(CopyError::NotMapped)
            && space.write(MISSING, &bytes) == Err(CopyError::NotMapped),
    );
    check(
        "nothing can be copied at any address",
        space.read(secret, &mut []) == Ok(()) && space.write(1, &[]) == Ok(()),
    );

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// An address space with two writable pages and a read-only one.
fn new_space() -> UserSpace {
    let mut space = UserSpace::new().expect("there is enough memory");
    // The second page gets its frame first. So the frames are not in the order of
    // the pages, and a copy that does not look up each page goes wrong.
    for (address, access) in [
        (BORDER, Access::Writable),
        (WRITABLE, Access::Writable),
        (READ_ONLY, Access::ReadOnly),
    ] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    space
}

/// One page of kernel memory.
fn buffer() -> Pages {
    pages::allocate(1, Guards::Around).expect("there is enough memory")
}

fn is_filled(bytes: &[u8], value: u8) -> bool {
    bytes.iter().all(|&byte| byte == value)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
