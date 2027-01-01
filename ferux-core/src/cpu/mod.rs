//! Instructions that control the CPU, and the CPU's own tables.

use core::arch::asm;
use core::arch::x86_64::__cpuid;

use crate::apic;

pub mod gdt;
pub mod idt;
mod interrupts;
// Only kernel builds can change CR4, and the unit tests check the other functions.
#[cfg(any(target_os = "none", test))]
pub mod protection;
// It reads the active page tables, which only kernel builds can do.
#[cfg(all(feature = "exception-tests", target_os = "none"))]
pub mod target;
#[cfg(feature = "exception-tests")]
pub mod trigger;
pub mod user_mode;

pub(crate) use interrupts::InterruptsOff;
#[cfg(target_os = "none")]
pub(crate) use interrupts::in_interrupt;
pub use interrupts::{EnableError, disable_interrupts, without_interrupts};
#[cfg(target_os = "none")]
pub use interrupts::{enable_interrupts, interrupts_enabled, may_wait, wait_for};

/// The model-specific register (MSR) with the local APIC base address.
const IA32_APIC_BASE: u32 = 0x1b;

/// The MSR with the page attribute table (PAT).
#[cfg(target_os = "none")]
const IA32_PAT: u32 = 0x277;

/// The MSR with the extended feature enable bits, such as no-execute.
const IA32_EFER: u32 = 0xc000_0080;

/// The CR4 bit that turns on the machine check exception.
const CR4_MCE: u32 = 1 << 6;

/// Returns the physical address of the top-level page table, from CR3.
#[cfg(target_os = "none")]
pub(crate) fn page_table_root() -> u64 {
    let cr3: u64;
    // SAFETY: Reading CR3 only copies it into a register. It does not change
    // the CPU state, and the kernel runs in ring 0, where it is allowed. The
    // manual of Intel leaves the status flags undefined after a move from or
    // to a control register, so no such block has the `preserves_flags` option.
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
    // Bits 12 and up hold the address. The low bits are cache flags.
    cr3 & 0x000f_ffff_ffff_f000
}

/// Makes the CPU use the page tables at `root`, and drops the translations
/// that it cached from the old ones.
///
/// # Safety
///
/// - `root` must be the physical address of a top-level page table for 4-level
///   paging. No Rust reference to it or to a table below it may exist, and
///   all of them must stay unchanged, except through `paging`, until the CPU
///   uses other tables.
/// - The tables must map every address that the kernel still uses to the same
///   memory as before, with the rights that each use needs. That includes the
///   code that runs, the stack, the GDT, the TSS and the IDT.
/// - CR4.PGE and CR4.PCIDE must be off. Otherwise old translations can stay.
#[cfg(target_os = "none")]
pub(crate) unsafe fn load_page_tables(root: u64) {
    // SAFETY: The caller guarantees that all memory in use stays mapped as it
    // is, so the code runs on as before. The kernel runs in ring 0, where the
    // instruction is allowed. The block has no `nomem` option, so the
    // compiler finishes every write to the tables before it.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack)) };
}

/// Returns CR0, which holds the main switches of the CPU.
#[cfg(target_os = "none")]
pub(crate) fn cr0() -> u64 {
    let cr0: u64;
    // SAFETY: Reading CR0 only copies it into a register. It does not change
    // the CPU state, and the kernel runs in ring 0, where it is allowed.
    unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack)) };
    cr0
}

/// Returns CR4, which holds switches for CPU extensions.
#[cfg(target_os = "none")]
pub(crate) fn cr4() -> u64 {
    let cr4: u64;
    // SAFETY: Reading CR4 only copies it into a register. It does not change
    // the CPU state, and the kernel runs in ring 0, where it is allowed.
    unsafe { asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack)) };
    cr4
}

/// Whether 5-level paging is on (CR4.LA57).
#[cfg(target_os = "none")]
pub(crate) fn five_level_paging() -> bool {
    cr4() & (1 << 12) != 0
}

/// Returns the stack pointer, as it is inside this function or its caller.
#[cfg(target_os = "none")]
pub(crate) fn stack_pointer() -> u64 {
    let rsp: u64;
    // SAFETY: The instruction only copies RSP into another register.
    unsafe { asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    rsp
}

/// Removes the translation for the page that holds `address` from the TLB,
/// so the CPU reads the page table entry again on the next access.
#[cfg(target_os = "none")]
pub(crate) fn flush_page(address: u64) {
    // SAFETY: `invlpg` only drops a cached translation. The CPU reads the
    // page tables again when it needs it, so no access changes meaning. The
    // kernel runs in ring 0, where it is allowed. It does not access the
    // memory at `address`. The block has no `nomem` option, so the compiler
    // does not move memory accesses across it.
    unsafe { asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags)) };
}

/// Turns on the machine check exception (CR4.MCE), if the CPU has it. While it
/// is off, the CPU shuts down at a machine check, without a report. Call it
/// once the IDT is loaded.
///
/// It does not set up the machine check banks, which choose the errors that
/// raise the exception. They stay as the firmware left them.
///
/// This covers only the CPU core that runs it. Many CPUs send a machine check
/// to every core, and one core with the bit clear can still reset the
/// computer. Once Ferux starts other cores, each must call this too.
fn enable_machine_checks() {
    // CPUID leaf 1, EDX bit 7: the CPU has the exception.
    if __cpuid(1).edx & (1 << 7) == 0 {
        return;
    }
    // SAFETY: CPUID reports the exception, so CR4 has its bit, and the kernel
    // runs in ring 0, where writing CR4 is allowed. All other bits keep their
    // values. The bit only changes what the CPU does at a machine check: it
    // runs the handler instead of shutting down. `idt::init`, the only caller,
    // has loaded the IDT before. The handler can run right after the write, so
    // the block has no `nomem` option.
    unsafe {
        asm!(
            "mov {cr4}, cr4",
            "or {cr4}, {mce}",
            "mov cr4, {cr4}",
            cr4 = out(reg) _,
            mce = const CR4_MCE,
            options(nostack),
        );
    }
}

/// Reads a model-specific register.
///
/// # Safety
///
/// The CPU must have the MSR, or `rdmsr` raises a general protection fault.
unsafe fn read_msr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: The caller guarantees that the MSR exists. `rdmsr` only copies
    // it into EDX:EAX, and the kernel runs in ring 0, where it is allowed.
    unsafe {
        asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// Writes a model-specific register.
///
/// # Safety
///
/// - The CPU must have the MSR, and `value` must be allowed in it. Otherwise `wrmsr`
///   raises a general protection fault.
/// - The new value must not change what the code of the kernel relies on.
unsafe fn write_msr(msr: u32, value: u64) {
    // SAFETY: The caller guarantees that the write is allowed and what it changes. The
    // kernel runs in ring 0, where the instruction is allowed. The block has no `nomem`
    // option, so the compiler finishes earlier memory accesses first.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags),
        );
    }
}

/// Returns the page attribute table, or `None` if the CPU has none.
#[cfg(target_os = "none")]
pub(crate) fn page_attribute_table() -> Option<u64> {
    // CPUID leaf 1, EDX bit 16: the CPU has the PAT.
    if __cpuid(1).edx & (1 << 16) == 0 {
        return None;
    }
    // SAFETY: CPUID reports that the CPU has the PAT, so it has its MSR.
    Some(unsafe { read_msr(IA32_PAT) })
}

/// Returns EFER, the extended feature enable register.
#[cfg(target_os = "none")]
pub(crate) fn efer() -> u64 {
    // SAFETY: Every x86-64 CPU has EFER. Long mode, which the kernel runs
    // in, is turned on through it.
    unsafe { read_msr(IA32_EFER) }
}

/// Whether no-execute page protection is on (EFER.NXE). Without it, bit 63
/// of a page table entry is reserved and must be 0.
#[cfg(target_os = "none")]
pub(crate) fn no_execute_enabled() -> bool {
    efer() & (1 << 11) != 0
}

/// Whether the CPU has no-execute page protection at all.
#[cfg(target_os = "none")]
pub(crate) fn has_no_execute() -> bool {
    // CPUID leaf 0x80000001, EDX bit 20. Every x86-64 CPU has this leaf,
    // because it also reports long mode.
    __cpuid(0x8000_0001).edx & (1 << 20) != 0
}

/// The number of physical address bits that the CPU supports.
pub(crate) fn physical_address_bits() -> u32 {
    // Leaf 0x80000008, EAX bits 0 to 7. Every x86-64 CPU has this leaf.
    __cpuid(0x8000_0008).eax & 0xff
}

/// Returns the physical address of the local APIC registers.
///
/// Fails with [`apic::Error::NoLocalApic`] if the CPU has no local APIC or it
/// is turned off, and with [`apic::Error::X2ApicMode`] if its registers are
/// not in memory.
pub fn local_apic_base() -> Result<u64, apic::Error> {
    // CPUID leaf 1, EDX bit 9: the CPU has a local APIC.
    if __cpuid(1).edx & (1 << 9) == 0 {
        return Err(apic::Error::NoLocalApic);
    }
    // SAFETY: CPUID reports a local APIC, so the CPU has its base MSR.
    let base = unsafe { read_msr(IA32_APIC_BASE) };
    decode_apic_base(base, physical_address_bits())
}

/// Returns the address in `base`, a value of the local APIC base MSR, on a
/// CPU with `address_bits` physical address bits.
fn decode_apic_base(base: u64, address_bits: u32) -> Result<u64, apic::Error> {
    // Bit 11: the local APIC is turned on.
    if base & (1 << 11) == 0 {
        return Err(apic::Error::NoLocalApic);
    }
    // Bit 10: x2APIC mode. The registers are then MSRs, not memory.
    if base & (1 << 10) != 0 {
        return Err(apic::Error::X2ApicMode);
    }
    // Bits 12 and up hold the address, up to the physical address width.
    let mask = (1u64 << address_bits) - 1;
    Ok(base & mask & !0xfff)
}

/// Returns the time stamp counter, which counts up all the time, at a rate
/// that Ferux does not know. It needs no setup and no interrupts.
#[cfg(target_os = "none")]
pub(crate) fn time_stamp() -> u64 {
    // SAFETY: Every x86-64 CPU has the counter. The instruction only copies
    // it into registers, and the kernel runs in ring 0, where it is always
    // allowed.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Lets the CPU core sleep between interrupts, for good. `hlt` waits for
/// the next interrupt, the handler runs, and the core sleeps again.
///
/// Turn interrupts on first with `enable_interrupts`. With interrupts
/// off, the core sleeps until a non-maskable interrupt.
///
/// Other threads still get their turns, but the core also sleeps through each
/// turn of this one. Once threads are started, use `thread::wait_forever` instead.
pub fn idle_forever() -> ! {
    loop {
        wait_for_interrupt();
    }
}

/// Lets the CPU core sleep until the next interrupt has been handled.
///
/// With interrupts off, the core sleeps until a non-maskable interrupt.
pub fn wait_for_interrupt() {
    // SAFETY: `hlt` only waits for the next interrupt, and the kernel runs in
    // ring 0, where it is allowed. Interrupt handlers may change memory while
    // it waits, so the block has no `nomem` option.
    unsafe { asm!("hlt", options(nostack)) };
}

/// Stops the CPU core for good.
///
/// Interrupts are disabled first, so nothing wakes the core up again. The
/// loop only matters for a non-maskable interrupt, after which the core
/// stops again.
///
/// The CPU can hold back writes to the framebuffer in a buffer of its own.
/// They are sent to the screen first, so the end of a panic report is not
/// missing there.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli` clears the interrupt flag, `sfence` finishes earlier
        // writes to memory, and `hlt` waits for the next interrupt. None of
        // them uses the stack or changes the contents of memory. Every x86-64
        // CPU has `sfence`, and the kernel runs in ring 0, where all three
        // are allowed. The screen shows memory that the kernel wrote before,
        // so the block has no `nomem` option, and the compiler finishes those
        // writes before it.
        unsafe { asm!("cli", "sfence", "hlt", options(nostack)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Bit 8 is set on the CPU core that boots.
    #[test]
    fn local_apic_base_is_the_address_without_the_flags() {
        assert_eq!(decode_apic_base(0xfee0_0900, 40), Ok(0xfee0_0000));
        assert_eq!(decode_apic_base(0x12_fee0_0900, 40), Ok(0x12_fee0_0000));
    }

    #[test]
    fn local_apic_without_registers_in_memory_is_refused() {
        assert_eq!(
            decode_apic_base(0xfee0_0100, 40),
            Err(apic::Error::NoLocalApic)
        );
        assert_eq!(
            decode_apic_base(0xfee0_0d00, 40),
            Err(apic::Error::X2ApicMode)
        );
    }
}
