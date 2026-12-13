//! The local APIC of the CPU core, as far as the legacy PICs need it.
//!
//! Each CPU core has a local APIC, which takes interrupts to that core.
//! Limine turns it on, and masks its local interrupt entries. The legacy
//! PICs reach the core through the entry for the LINT0 pin. So Ferux sets
//! that entry to *ExtINT* delivery and unmasks it: the core then asks the
//! PIC for the vector of each interrupt, as if there were no local APIC.
//!
//! Interrupts that come in this way need no end-of-interrupt at the local
//! APIC, only at the PIC.
//!
//! The local APIC also has a *spurious* vector, for an interrupt that went
//! away before the core took it. Limine sets it to 255. A spurious interrupt
//! needs no end-of-interrupt either.

#[cfg(target_os = "none")]
use crate::paging::{self, DevicePage};

/// The vector that the local APIC uses for spurious interrupts. Limine sets
/// it with base revision 5 or later.
pub const SPURIOUS_VECTOR: u8 = 0xff;

/// The offset of the spurious interrupt vector register.
#[cfg(target_os = "none")]
const SPURIOUS_REGISTER: usize = 0xf0;
/// The bit in the spurious interrupt vector register that enables the local
/// APIC in software.
#[cfg(target_os = "none")]
const SOFTWARE_ENABLE: u32 = 1 << 8;
/// The offset of the local interrupt entry for the LINT0 pin.
#[cfg(target_os = "none")]
const LINT0_ENTRY: usize = 0x350;
/// An unmasked local interrupt entry with ExtINT delivery (`0b111`). The
/// trigger mode bit is ignored for ExtINT, which is always level-triggered.
#[cfg(target_os = "none")]
const LINT0_EXTINT: u32 = 0b111 << 8;

/// Why the legacy PICs could not be routed to the CPU core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The CPU has no local APIC, or it is turned off.
    NoLocalApic,
    /// The local APIC registers could not be mapped.
    #[cfg(target_os = "none")]
    Map(paging::Error),
    /// The local APIC is turned off in software, or its spurious vector is
    /// not 255, so Limine did not set it up as Ferux expects. The value is
    /// the spurious interrupt vector register.
    UnexpectedSetup(u32),
}

/// Routes the legacy PICs to this CPU core through LINT0.
///
/// Call it with interrupts off, after the PICs are set up.
#[cfg(target_os = "none")]
pub(crate) fn route_legacy_interrupts() -> Result<(), Error> {
    let base = crate::cpu::local_apic_base().ok_or(Error::NoLocalApic)?;
    let apic = paging::map_device_page(base).map_err(Error::Map)?;
    check_setup(&apic)?;
    // SAFETY: The entry only decides how the LINT0 pin reaches the core. The
    // local APIC does not access memory because of it.
    unsafe { apic.write_u32(LINT0_ENTRY, LINT0_EXTINT) };
    Ok(())
}

/// Checks that the local APIC is enabled in software, with spurious vector
/// 255.
#[cfg(target_os = "none")]
fn check_setup(apic: &DevicePage) -> Result<(), Error> {
    let spurious = apic.read_u32(SPURIOUS_REGISTER);
    if spurious & SOFTWARE_ENABLE == 0 || spurious & 0xff != u32::from(SPURIOUS_VECTOR) {
        return Err(Error::UnexpectedSetup(spurious));
    }
    Ok(())
}
