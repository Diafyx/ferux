//! Test kernel: the CPU can use the address space of a program.
//!
//! Creates two address spaces with different data at the same address, and reads
//! it while the CPU uses each of them. Looks at every page of an address space,
//! uses kernel memory that is mapped later, and creates and drops 1,000 address
//! spaces without losing a frame. Logs each check, then reports the result to
//! QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::paging::pages::{self, Guards, Pages};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::paging::{self, Error, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, stack, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The first address of the upper half, which is the kernel's.
const UPPER_HALF: u64 = 0xffff_8000_0000_0000;

/// An address that both programs have memory at.
const SHARED_ADDRESS: u64 = 0x40_0000;

/// The first and the last page that a program can have.
const FIRST_PAGE: u64 = 0x1_0000;
const LAST_PAGE: u64 = 0x7fff_ffff_e000;

/// How many address spaces are created and dropped.
const ROUNDS: usize = 1_000;

/// How often the breakpoint function ran.
static BREAKPOINTS: AtomicU32 = AtomicU32::new(0);

fn on_breakpoint(frame: &Frame) {
    BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
    log::report_breakpoint(frame);
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    let early = UserSpace::new().err();
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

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
        "an address space is refused before the switch",
        early == Some(Error::NotReady),
    );

    let mut first = new_space();
    let mut second = new_space();
    map(&mut first, SHARED_ADDRESS, 2, Access::Writable);
    map(&mut second, SHARED_ADDRESS, 1, Access::Writable);
    write(&mut first, SHARED_ADDRESS, 0x1111);
    write(&mut first, SHARED_ADDRESS + PAGE_SIZE, 0x1112);
    write(&mut second, SHARED_ADDRESS, 0x2222);
    let read = |space: &UserSpace| space.activate(|active| active.read(SHARED_ADDRESS));
    check(
        "each address space has its own data at the same address",
        [read(&first), read(&second), read(&first)] == [0x1111, 0x2222, 0x1111],
    );
    check(
        "the next page has its own data, and new memory holds zeros",
        first.activate(|active| {
            active.read(SHARED_ADDRESS + PAGE_SIZE) == 0x1112
                && active.read(SHARED_ADDRESS + PAGE_SIZE - 8) == 0
        }),
    );
    let (before, during) = (kernel_sees(), first.activate(|_| kernel_sees()));
    check(
        "the memory of a program is mapped only in its address space",
        !before && during && !kernel_sees(),
    );
    check(
        "interrupts are off meanwhile, and on again after that",
        !first.activate(|_| cpu::interrupts_enabled()) && cpu::interrupts_enabled(),
    );
    let inner = first.activate(|outer| {
        let inner = second.activate(|active| active.read(SHARED_ADDRESS));
        (outer.read(SHARED_ADDRESS), inner)
    });
    check(
        "after an address space inside another one, the outer one is back",
        inner == (0x1111, 0x2222),
    );
    let restored = first.activate(|_| trigger::breakpoint());
    check(
        "a breakpoint is handled while the CPU uses an address space",
        restored && BREAKPOINTS.load(Ordering::Relaxed) == 1,
    );

    // The kernel has used no kernel memory before, except for the local APIC. So
    // these requests also add page tables.
    let later = kernel_memory(600, 0xa5);
    check(
        "kernel memory that is mapped later is in every address space",
        [&first, &second]
            .iter()
            .all(|space| space.activate(|_| holds(&later, 0xa5))),
    );
    let made_inside = first.activate(|_| kernel_memory(3, 0x5a));
    check(
        "kernel memory that is mapped in an address space is in all others",
        holds(&made_inside, 0x5a) && second.activate(|_| holds(&made_inside, 0x5a)),
    );

    map(&mut first, FIRST_PAGE, 1, Access::Executable);
    map(&mut first, LAST_PAGE, 1, Access::ReadOnly);
    let pages = Summary::of(&first);
    info!("{pages:?}");
    let mut kernel_pages = 0;
    paging::for_each_page(|_| kernel_pages += 1).expect("the page tables can be read");
    check(
        "every page below the middle is open to user mode",
        pages.lower == 4 && pages.lower_closed == 0,
    );
    check(
        "every page of the kernel is there, and closed to user mode",
        pages.upper == kernel_pages && pages.upper_open == 0,
    );
    check(
        "no page is both writable and executable",
        pages.writable_code == 0,
    );
    drop((first, second, later, made_inside));

    let mut free = 0;
    for round in 0..ROUNDS {
        let mut space = new_space();
        map(&mut space, FIRST_PAGE, 1 + round % 5, Access::Writable);
        map(&mut space, LAST_PAGE, 1, Access::ReadOnly);
        let value = round as u64;
        write(&mut space, FIRST_PAGE, value);
        if space.activate(|active| active.read(FIRST_PAGE)) != value {
            check("the address space of this round has its own data", false);
        }
        drop(space);
        if round == 0 {
            free = frames::counts().free;
        }
    }
    info!(
        "free frames: {free} after the first, {} after the last",
        frames::counts().free
    );
    check(
        "no frame is lost after 1,000 address spaces",
        frames::counts().free == free,
    );

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// What the page tables of an address space have in total.
#[derive(Debug, Default)]
struct Summary {
    /// The number of pages in the lower half, and of those that are closed to
    /// user mode.
    lower: usize,
    lower_closed: usize,
    /// The number of pages in the upper half, and of those that are open to user
    /// mode.
    upper: usize,
    upper_open: usize,
    /// The number of pages that are both writable and executable.
    writable_code: usize,
}

impl Summary {
    fn of(space: &UserSpace) -> Self {
        let mut summary = Self::default();
        space.for_each_page(|page| {
            if page.address < UPPER_HALF {
                summary.lower += 1;
                summary.lower_closed += usize::from(!page.user);
            } else {
                summary.upper += 1;
                summary.upper_open += usize::from(page.user);
            }
            summary.writable_code += usize::from(page.writable && page.executable);
        });
        summary
    }
}

/// Whether the page tables that the CPU uses now map the shared address.
fn kernel_sees() -> bool {
    paging::lookup(SHARED_ADDRESS)
        .expect("the page tables can be read")
        .is_some()
}

fn new_space() -> UserSpace {
    UserSpace::new().expect("there is enough memory")
}

fn map(space: &mut UserSpace, address: u64, count: usize, access: Access) {
    space
        .map(address, count, access)
        .expect("the pages are free, and there is enough memory");
}

fn write(space: &mut UserSpace, address: u64, value: u64) {
    space
        .write(address, &value.to_le_bytes())
        .expect("the program can write there");
}

/// Kernel memory in which every byte is `value`.
fn kernel_memory(count: usize, value: u8) -> Pages {
    let mut pages = pages::allocate(count, Guards::Around).expect("there is enough memory");
    pages.bytes_mut().fill(value);
    pages
}

fn holds(pages: &Pages, value: u8) -> bool {
    pages.bytes().iter().all(|&byte| byte == value)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
