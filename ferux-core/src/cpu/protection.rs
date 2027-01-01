//! Protections of the CPU for the border between the kernel and programs.
//!
//! In ring 0, the CPU allows access to every mapped page, also to the pages of a
//! program. The kernel never needs that: [`UserSpace`](crate::paging::user_space::UserSpace)
//! copies data through the kernel's own mapping of the memory. If a mistake leads the
//! kernel to an address that a program chose, two bits in CR4 turn it into a page fault,
//! and a third one hides addresses of the kernel from programs:
//!
//! - **SMEP** (supervisor-mode execution prevention): the kernel cannot run code in pages
//!   that are open to user mode.
//! - **SMAP** (supervisor-mode access prevention): the kernel cannot read or write such
//!   pages. The alignment check flag turns this off, and a program can set that flag. So
//!   the entry routine of [`idt`](super::idt) clears it before any Rust code runs, and
//!   nothing else in the kernel sets it.
//! - **UMIP** (user-mode instruction prevention): `sgdt`, `sidt`, `sldt`, `str` and
//!   `smsw` cause a general protection fault in user mode.
//!
//! Older CPUs do not have them. There, the kernel works the same, without this net.
//!
//! [`paging::init`](crate::paging::init) turns them on at its end. No program can run
//! before that, because an address space needs Ferux's own page tables.

#[cfg(target_os = "none")]
use core::arch::asm;
#[cfg(target_os = "none")]
use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::fmt;

/// The CR4 bit for UMIP.
const CR4_UMIP: u64 = 1 << 11;

/// The CR4 bit for SMEP.
const CR4_SMEP: u64 = 1 << 20;

/// The CR4 bit for SMAP.
const CR4_SMAP: u64 = 1 << 21;

/// The MSR with bits for errors that the CPU does not have.
#[cfg(target_os = "none")]
const IA32_ARCH_CAPABILITIES: u32 = 0x10a;

/// The maker in CPUID leaf 0, as EBX, EDX and ECX have it, for CPUs of AMD.
const AMD: [u8; 12] = *b"AuthenticAMD";

/// Which of the protections are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Protections {
    /// The kernel cannot run code in pages of a program.
    pub smep: bool,
    /// The kernel cannot read or write pages of a program.
    pub smap: bool,
    /// A program cannot read the addresses of the CPU's tables.
    pub umip: bool,
}

impl Protections {
    /// Decodes a value of CR4.
    const fn from_cr4(cr4: u64) -> Self {
        Self {
            smep: cr4 & CR4_SMEP != 0,
            smap: cr4 & CR4_SMAP != 0,
            umip: cr4 & CR4_UMIP != 0,
        }
    }
}

impl fmt::Display for Protections {
    /// Writes one line without a line break, for example `SMEP on, SMAP on, UMIP off`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = |on| if on { "on" } else { "off" };
        write!(
            f,
            "SMEP {}, SMAP {}, UMIP {}",
            state(self.smep),
            state(self.smap),
            state(self.umip)
        )
    }
}

/// Returns the protections that are on now.
#[cfg(target_os = "none")]
pub fn active() -> Protections {
    Protections::from_cr4(super::cr4())
}

/// Turns on each protection that the CPU has. `paging::init` calls it once, when the CPU
/// uses Ferux's own page tables.
///
/// This is for the CPU core that runs it. Once Ferux starts other cores, each must call
/// this too.
#[cfg(target_os = "none")]
pub(crate) fn init() {
    let (ebx, ecx, _) = features();
    let bits = cr4_bits(ebx, ecx);
    // SAFETY: CPUID reports the protections, so CR4 has their bits, and the kernel runs in
    // ring 0, where writing CR4 is allowed. All other bits keep their values. The bits only
    // forbid accesses to pages that are open to user mode, and five instructions in ring 3.
    // The kernel's own page tables have no such page, so nothing that the kernel uses
    // changes. The block has no `nomem` option, so the compiler finishes earlier memory
    // accesses first.
    unsafe {
        asm!(
            "mov {cr4}, cr4",
            "or {cr4}, {bits}",
            "mov cr4, {cr4}",
            cr4 = out(reg) _,
            bits = in(reg) bits,
            options(nostack),
        );
    }
}

/// Returns the CR4 bits of the protections that a CPU has, from EBX and ECX of CPUID
/// leaf 7.
const fn cr4_bits(ebx: u32, ecx: u32) -> u64 {
    let mut bits = 0;
    if ebx & (1 << 7) != 0 {
        bits |= CR4_SMEP;
    }
    if ebx & (1 << 20) != 0 {
        bits |= CR4_SMAP;
    }
    if ecx & (1 << 2) != 0 {
        bits |= CR4_UMIP;
    }
    bits
}

/// Returns EBX, ECX and EDX of CPUID leaf 7, or zeros if the CPU does not have it. For a
/// leaf that is too high, CPUs of Intel return the values of another one.
#[cfg(target_os = "none")]
fn features() -> (u32, u32, u32) {
    if __cpuid(0).eax < 7 {
        return (0, 0, 0);
    }
    let leaf = __cpuid_count(7, 0);
    (leaf.ebx, leaf.ecx, leaf.edx)
}

/// Whether the CPU may have the error behind the Meltdown attack, with which a program
/// can read memory of the kernel. Ferux has no protection against it.
///
/// The answer is `false` only if the CPU is from AMD, or if it reports itself that it does
/// not have the error. So it can be `true` for a CPU without the error: some older ones
/// do not have it, but cannot report that.
#[cfg(target_os = "none")]
pub fn meltdown_possible() -> bool {
    let (_, _, edx) = features();
    // EDX bit 29: the CPU has the MSR.
    let capabilities = (edx & (1 << 29) != 0).then(|| {
        // SAFETY: CPUID reports that the CPU has the MSR.
        unsafe { super::read_msr(IA32_ARCH_CAPABILITIES) }
    });
    may_have_meltdown(maker(), capabilities)
}

/// Returns the name of the maker of the CPU.
#[cfg(target_os = "none")]
fn maker() -> [u8; 12] {
    let leaf = __cpuid(0);
    let mut name = [0; 12];
    name[..4].copy_from_slice(&leaf.ebx.to_le_bytes());
    name[4..8].copy_from_slice(&leaf.edx.to_le_bytes());
    name[8..].copy_from_slice(&leaf.ecx.to_le_bytes());
    name
}

/// As [`meltdown_possible`], for a CPU of `maker` with this value of
/// `IA32_ARCH_CAPABILITIES`, if it has that MSR.
fn may_have_meltdown(maker: [u8; 12], capabilities: Option<u64>) -> bool {
    // Bit 0, RDCL_NO: the CPU does not have the error.
    let reports_safe = capabilities.is_some_and(|bits| bits & 1 != 0);
    maker != AMD && !reports_safe
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_protections_that_the_cpu_has_are_turned_on() {
        assert_eq!(cr4_bits(0, 0), 0);
        assert_eq!(cr4_bits(1 << 7, 0), 1 << 20);
        assert_eq!(cr4_bits(1 << 20, 0), 1 << 21);
        assert_eq!(cr4_bits(0, 1 << 2), 1 << 11);
        // All other bits mean other features.
        assert_eq!(cr4_bits(!(1 << 7 | 1 << 20), !(1 << 2)), 0);
        assert_eq!(cr4_bits(u32::MAX, u32::MAX), 1 << 11 | 1 << 20 | 1 << 21);
    }

    #[test]
    fn the_state_is_read_from_cr4() {
        let state = |cr4| {
            let Protections { smep, smap, umip } = Protections::from_cr4(cr4);
            (smep, smap, umip)
        };
        assert_eq!(state(!(1 << 11 | 1 << 20 | 1 << 21)), (false, false, false));
        assert_eq!(state(1 << 20), (true, false, false));
        assert_eq!(state(1 << 21), (false, true, false));
        assert_eq!(state(1 << 11), (false, false, true));
        assert_eq!(
            Protections::from_cr4(1 << 20 | 1 << 11).to_string(),
            "SMEP on, SMAP off, UMIP on"
        );
    }

    #[test]
    fn a_cpu_is_safe_from_meltdown_only_by_its_maker_or_its_own_report() {
        let intel = *b"GenuineIntel";
        assert!(!may_have_meltdown(AMD, None));
        assert!(!may_have_meltdown(AMD, Some(0)));
        assert!(may_have_meltdown(intel, None));
        // Every other bit stands for something else.
        assert!(may_have_meltdown(intel, Some(!1)));
        assert!(!may_have_meltdown(intel, Some(1)));
        assert!(may_have_meltdown(*b"Another name", None));
        assert!(!may_have_meltdown(*b"Another name", Some(1)));
    }
}
