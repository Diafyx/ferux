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
//! The local APIC also has a *spurious* vector, for an interrupt that was
//! masked just as the core took it. Limine sets it to 255. A spurious
//! interrupt needs no end-of-interrupt either.

#[cfg(target_os = "none")]
use crate::paging;

/// The vector that the local APIC uses for spurious interrupts. Limine sets
/// it with base revision 5 or later.
pub const SPURIOUS_VECTOR: u8 = 0xff;

/// The offset of the spurious interrupt vector register.
#[cfg(target_os = "none")]
const SPURIOUS_REGISTER: usize = 0xf0;
/// The value of the spurious interrupt vector register that Limine sets with
/// base revision 5 or later: the local APIC is enabled in software (bit 8),
/// the spurious vector is 255, and every other bit is 0.
#[cfg(any(target_os = "none", test))]
const EXPECTED_SPURIOUS: u32 = 0x1ff;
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
    /// The local APIC is in x2APIC mode, so its registers cannot be reached
    /// through memory. Limine tries to turn this mode off, but the firmware
    /// can lock it.
    X2ApicMode,
    /// The local APIC registers could not be mapped.
    #[cfg(target_os = "none")]
    Map(paging::Error),
    /// The spurious interrupt vector register has this value instead of
    /// `0x1ff`, so Limine did not set up the local APIC as Ferux expects, or
    /// its registers do not answer.
    UnexpectedSetup(u32),
}

/// Routes the legacy PICs to this CPU core through LINT0.
///
/// Call it with interrupts off, after the PICs are set up.
#[cfg(target_os = "none")]
pub(crate) fn route_legacy_interrupts() -> Result<(), Error> {
    let base = crate::cpu::local_apic_base()?;
    let apic = paging::map_device_page(base).map_err(Error::Map)?;
    check_spurious(apic.read_u32(SPURIOUS_REGISTER))?;
    // SAFETY: The entry only decides how the LINT0 pin reaches the core. The
    // local APIC does not access memory because of it.
    unsafe { apic.write_u32(LINT0_ENTRY, LINT0_EXTINT) };
    Ok(())
}

/// Checks the value of the spurious interrupt vector register. The whole
/// value must match: a read that no device answers can return all ones, which
/// has the right vector and the enable bit set too.
#[cfg(any(target_os = "none", test))]
fn check_spurious(value: u32) -> Result<(), Error> {
    if value == EXPECTED_SPURIOUS {
        Ok(())
    } else {
        Err(Error::UnexpectedSetup(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_setup_from_limine_is_accepted() {
        assert_eq!(check_spurious(0x1ff), Ok(()));
        // The local APIC is off in software.
        assert_eq!(check_spurious(0xff), Err(Error::UnexpectedSetup(0xff)));
        // Another spurious vector.
        assert_eq!(check_spurious(0x1fe), Err(Error::UnexpectedSetup(0x1fe)));
        // No device answers.
        for value in [0, u32::MAX] {
            assert_eq!(check_spurious(value), Err(Error::UnexpectedSetup(value)));
        }
    }

    #[test]
    fn the_expected_setup_has_the_spurious_vector() {
        assert_eq!(EXPECTED_SPURIOUS & 0xff, u32::from(SPURIOUS_VECTOR));
    }
}
