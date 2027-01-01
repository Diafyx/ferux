//! `cargo xtask image`: builds a bootable ISO image of Ferux.
//!
//! The image boots with UEFI firmware, from a CD or a USB drive. It holds a
//! release build of the kernel, Limine, and the license files of both:
//!
//! ```text
//! EFI/BOOT/BOOTX64.EFI             Limine, for tools that copy the files to a USB drive
//! LICENSE                          the Ferux license
//! NOTICE                           the Ferux notices
//! boot/ferux                       the kernel
//! boot/modules/                    the modules, if there are any
//! boot/limine/limine.conf          the Limine configuration
//! boot/limine/limine-uefi-cd.bin   the FAT image that UEFI firmware starts Limine from
//! boot/limine/LICENSE              the Limine license
//! boot/limine/3RDPARTY.md          the notices of the third-party code in Limine
//! ```
//!
//! `xorriso` writes the image. It adds the FAT image as the El Torito boot
//! image for UEFI and as a partition, so firmware finds it both on a CD and
//! on a USB drive.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Layout, cargo, copy, io_error, limine, modules, requests, run};

/// The image file, relative to the target directory.
pub const IMAGE: &str = "image/ferux-x86_64.iso";

/// The folder that becomes the image, relative to the target directory.
const ROOT: &str = "iso-root";

/// The path of `limine-uefi-cd.bin` in the image.
const UEFI_CD: &str = "boot/limine/limine-uefi-cd.bin";

/// Builds a release kernel and the image. Returns the path of the image.
pub fn build(layout: &Layout) -> Result<PathBuf, String> {
    println!("Building the kernel (release)");
    let mut command = cargo(layout, &["build", "--package", "kernel", "--release"]);
    run(&mut command, "cargo build")?;
    requests::check(&layout.kernel(true))?;

    let limine = limine::fetch(&layout.target)?;
    let root = layout.target.join(ROOT);
    if root.exists() {
        fs::remove_dir_all(&root).map_err(|e| io_error("remove", &root, &e))?;
    }
    let limine_dir = root.join("boot").join("limine");
    let efi_boot = root.join("EFI").join("BOOT");
    for dir in [&limine_dir, &efi_boot] {
        fs::create_dir_all(dir).map_err(|e| io_error("create", dir, &e))?;
    }

    copy(&layout.kernel(true), &root.join("boot").join("ferux"))?;
    modules::add(&root, &limine_dir.join("limine.conf"), modules::KERNEL)?;
    copy(&limine.uefi_cd(), &root.join(UEFI_CD))?;
    copy(&limine.efi(), &efi_boot.join("BOOTX64.EFI"))?;
    for notice in limine.notices() {
        let name = notice.file_name().expect("a notice file has a name");
        copy(&notice, &limine_dir.join(name))?;
    }
    for name in ["LICENSE", "NOTICE"] {
        copy(&layout.root.join(name), &root.join(name))?;
    }

    let image = layout.target.join(IMAGE);
    let image_dir = image.parent().expect("the image is in a folder");
    fs::create_dir_all(image_dir).map_err(|e| io_error("create", image_dir, &e))?;
    if image.exists() {
        fs::remove_file(&image).map_err(|e| io_error("remove", &image, &e))?;
    }
    xorriso(&layout.target)?;
    println!("Image: {}", image.display());
    Ok(image)
}

/// Runs `xorriso` in the target directory to turn `ROOT` into `IMAGE`.
///
/// The options follow the ISO recipe in the Limine documentation, without
/// the parts for BIOS boot.
///
/// If `SOURCE_DATE_EPOCH` is set to a time in seconds since 1970, every date
/// in the image is that time, so the same files always give the same image.
/// `xorriso` reads the variable itself for the image dates and IDs. The file
/// dates are set here, because `xorriso` would otherwise take them from the
/// copies in `ROOT`, which every build writes again.
fn xorriso(target: &Path) -> Result<(), String> {
    let mut command = Command::new("xorriso");
    command
        .current_dir(target)
        .args(["-as", "mkisofs"])
        // Rock Ridge and Joliet names, so long file names work everywhere.
        .args(["-R", "-r", "-J"])
        .args(["-V", "FERUX"])
        // The UEFI boot image, also added as a partition for USB drives.
        .args(["--efi-boot", UEFI_CD, "-efi-boot-part", "--efi-boot-image"])
        .arg("--protective-msdos-label");
    if let Some(epoch) = source_date_epoch()? {
        command.args(["--set_all_file_dates", &format!("={epoch}")]);
    }
    command.args(["-o", IMAGE, ROOT]);
    let status = command.status().map_err(|e| {
        format!(
            "could not start `xorriso`: {e}. Install it (on Debian and Ubuntu: \
             `sudo apt install xorriso`)."
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`xorriso` failed ({status})"))
    }
}

/// Reads `SOURCE_DATE_EPOCH`. Returns `None` if it is not set.
fn source_date_epoch() -> Result<Option<u64>, String> {
    match env::var("SOURCE_DATE_EPOCH") {
        Ok(text) => parse_epoch(&text).map(Some),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err("SOURCE_DATE_EPOCH must be a number of seconds".to_string())
        }
    }
}

/// Parses a time in seconds since 1970, as `SOURCE_DATE_EPOCH` holds it.
fn parse_epoch(text: &str) -> Result<u64, String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "SOURCE_DATE_EPOCH must be a number of seconds, not `{text}`"
        ));
    }
    text.parse()
        .map_err(|_| format!("SOURCE_DATE_EPOCH is too large: `{text}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_epoch_accepts_seconds() {
        assert_eq!(parse_epoch("1700000000"), Ok(1_700_000_000));
        assert_eq!(parse_epoch("0"), Ok(0));
    }

    #[test]
    fn parse_epoch_rejects_other_text() {
        for text in ["", "-1", "+5", "1.5", " 1", "1h", "99999999999999999999999"] {
            assert!(parse_epoch(text).is_err(), "{text}");
        }
    }
}
