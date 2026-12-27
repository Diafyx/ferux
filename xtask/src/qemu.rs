//! Boots Ferux in QEMU with UEFI firmware.

use std::env;
use std::ffi::OsString;
use std::path::{self, Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::Layout;

/// Where OVMF, the UEFI firmware for QEMU, is installed on common systems.
/// `FERUX_OVMF` overrides the search.
const FIRMWARE_PATHS: &[&str] = &[
    // Debian and Ubuntu, package `ovmf`
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    // Fedora, package `edk2-ovmf`
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    // Arch Linux, package `edk2-ovmf`
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    // macOS, QEMU from Homebrew
    "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
    "/usr/local/share/qemu/edk2-x86_64-code.fd",
    // Windows, QEMU from qemu.org
    r"C:\Program Files\qemu\share\edk2-x86_64-code.fd",
];

/// The address where Limine loads the kernel. The addresses in the kernel file
/// start at 0, so GDB needs this as the offset of the symbols.
const KERNEL_BASE: u64 = 0xffff_ffff_8000_0000;

/// The options of `cargo xtask run`.
pub struct RunOptions {
    /// Wait for GDB before the CPU starts.
    gdb: bool,
    /// Extra arguments for QEMU, given after `--`.
    qemu_args: Vec<String>,
}

impl RunOptions {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self {
            gdb: false,
            qemu_args: Vec::new(),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--gdb" => options.gdb = true,
                "--" => {
                    options.qemu_args = args.cloned().collect();
                    break;
                }
                other => return Err(format!("unexpected argument `{other}` for `run`")),
            }
        }
        Ok(options)
    }
}

/// Starts QEMU with the boot directory as a FAT drive and returns QEMU's exit
/// code.
pub fn run(layout: &Layout, options: &RunOptions) -> Result<ExitCode, String> {
    let (mut command, firmware) = command(layout, &Drive::BootDir("boot"))?;
    if options.gdb {
        command.args(["-s", "-S"]);
        println!("QEMU waits for GDB on localhost:1234. Connect from the repository root with:");
        println!("  {}", gdb_command());
    }
    command.args(&options.qemu_args);

    println!("Starting QEMU with firmware {}", firmware.display());
    let status = command.status().map_err(|e| start_error(&command, &e))?;
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

/// The command that connects GDB to QEMU and loads the kernel's symbols. The
/// path has forward slashes on every system, because GDB can read a
/// backslash as an escape character.
fn gdb_command() -> String {
    format!(
        "gdb -ex \"target remote localhost:1234\" \
         -ex \"symbol-file target/{}/debug/kernel -o {KERNEL_BASE:#x}\"",
        crate::KERNEL_TARGET
    )
}

/// What QEMU boots from.
pub enum Drive<'a> {
    /// A boot directory, as a path relative to the target directory.
    BootDir(&'a str),
    /// An ISO image, as a CD.
    Cdrom(&'a Path),
    /// An ISO image, as a read-only USB drive.
    Usb(&'a Path),
}

/// Returns the QEMU command that boots `drive`, and the firmware file it
/// uses. The serial port is on QEMU's standard output.
pub fn command(layout: &Layout, drive: &Drive<'_>) -> Result<(Command, PathBuf), String> {
    let firmware = find_firmware()?;
    let qemu = match env::var_os("FERUX_QEMU") {
        Some(program) => qemu_program(PathBuf::from(program))?,
        None => PathBuf::from("qemu-system-x86_64"),
    };

    let mut pflash = OsString::from("if=pflash,format=raw,readonly=on,file=");
    pflash.push(escape_option(&firmware)?);

    let mut command = Command::new(&qemu);
    command
        .current_dir(&layout.target)
        .args(["-machine", "q35", "-m", "256M"])
        .arg("-drive")
        .arg(pflash)
        .arg("-drive")
        .arg(drive_option(drive)?)
        .args(["-serial", "stdio", "-no-reboot"]);
    if matches!(drive, Drive::Usb(_)) {
        // The machine has no USB controller of its own.
        command.args(["-device", "qemu-xhci"]);
        command.args(["-device", "usb-storage,drive=usb"]);
    }
    Ok((command, firmware))
}

/// Returns the value of the QEMU `-drive` option for `drive`.
fn drive_option(drive: &Drive<'_>) -> Result<String, String> {
    Ok(match drive {
        // QEMU runs in the target directory, so the boot directory is a short
        // relative path such as `boot`. The QEMU `fat:` syntax cannot express
        // every absolute path, such as a Windows path with a drive letter.
        //
        // The firmware saves its variables on the drive, so the drive must be
        // writable. With `snapshot=on`, QEMU keeps these changes in a
        // temporary file. With `fat:rw:`, QEMU would write them to the boot
        // directory instead. Some versions, such as 8.2.2, then damage other
        // files there, such as `BOOTX64.EFI`, and the firmware cannot boot.
        Drive::BootDir(dir) => {
            let dir = dir.replace(',', ",,");
            format!("format=raw,snapshot=on,file=fat:{dir}")
        }
        // The same drive that `-cdrom` adds, with the format given so QEMU
        // does not have to guess it.
        Drive::Cdrom(image) => format!(
            "format=raw,media=cdrom,index=2,file={}",
            escape_option(&absolute(image)?)?
        ),
        // `if=none` leaves the drive for the `usb-storage` device.
        Drive::Usb(image) => format!(
            "if=none,id=usb,format=raw,readonly=on,file={}",
            escape_option(&absolute(image)?)?
        ),
    })
}

/// The error message for a QEMU command that could not start.
pub fn start_error(command: &Command, error: &std::io::Error) -> String {
    format!(
        "could not start QEMU ({}): {error}. Install QEMU, or set FERUX_QEMU to the QEMU program.",
        command.get_program().to_string_lossy()
    )
}

/// Finds the OVMF firmware file: `FERUX_OVMF` if set, otherwise the first of
/// `FIRMWARE_PATHS` that exists.
fn find_firmware() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("FERUX_OVMF") {
        return chosen_firmware(Path::new(&path));
    }
    FIRMWARE_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .ok_or_else(|| {
            "could not find the OVMF UEFI firmware. Install it (on Debian and Ubuntu: \
             `sudo apt install ovmf`), or set FERUX_OVMF to the firmware code file."
                .to_string()
        })
}

/// Checks the firmware file that `FERUX_OVMF` names and returns its absolute
/// path.
fn chosen_firmware(path: &Path) -> Result<PathBuf, String> {
    if path.is_file() {
        return absolute(path);
    }
    Err(format!(
        "FERUX_OVMF is set to {}, but that file does not exist",
        path.display()
    ))
}

/// Returns the program to start for the value of `FERUX_QEMU`. A path becomes
/// absolute. A plain name stays as it is, so the system searches the `PATH`.
fn qemu_program(program: PathBuf) -> Result<PathBuf, String> {
    if program.components().count() > 1 {
        absolute(&program)
    } else {
        Ok(program)
    }
}

/// Makes a path that the user gave absolute. It is relative to the current
/// folder, but QEMU runs in the target directory.
fn absolute(path: &Path) -> Result<PathBuf, String> {
    path::absolute(path).map_err(|e| format!("could not find {}: {e}", path.display()))
}

/// Escapes a path for a QEMU `-drive` option value, where a comma separates
/// options and a doubled comma stands for one comma.
fn escape_option(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("the path {} is not valid UTF-8", path.display()))?;
    Ok(text.replace(',', ",,"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_no_options() {
        let options = RunOptions::parse(&[]).unwrap();
        assert!(!options.gdb);
        assert!(options.qemu_args.is_empty());
    }

    #[test]
    fn parse_gdb_and_qemu_args() {
        let options = RunOptions::parse(&args(&["--gdb", "--", "-display", "none"])).unwrap();
        assert!(options.gdb);
        assert_eq!(options.qemu_args, args(&["-display", "none"]));
    }

    #[test]
    fn parse_rejects_unknown_options() {
        assert!(RunOptions::parse(&args(&["--fast"])).is_err());
    }

    #[test]
    fn gdb_gets_the_load_address() {
        assert_eq!(
            gdb_command(),
            "gdb -ex \"target remote localhost:1234\" -ex \"symbol-file \
             target/x86_64-unknown-none/debug/kernel -o 0xffffffff80000000\""
        );
    }

    #[test]
    fn a_relative_firmware_path_becomes_absolute() {
        // Cargo runs the tests in the folder of the package.
        let path = chosen_firmware(Path::new("Cargo.toml")).unwrap();
        assert!(path.is_absolute());
        assert!(path.is_file());
        assert!(chosen_firmware(Path::new("no-such-file.fd")).is_err());
    }

    #[test]
    fn a_relative_qemu_path_becomes_absolute() {
        for relative in ["tools/qemu-system-x86_64", "./qemu-system-x86_64"] {
            let program = qemu_program(PathBuf::from(relative)).unwrap();
            assert!(program.is_absolute());
            assert!(program.ends_with("qemu-system-x86_64"));
        }
        let name = PathBuf::from("qemu-system-x86_64");
        assert_eq!(qemu_program(name.clone()).unwrap(), name);
    }

    #[test]
    fn the_guest_cannot_change_the_boot_directory() {
        assert_eq!(
            drive_option(&Drive::BootDir("test-boot/a,b")).unwrap(),
            "format=raw,snapshot=on,file=fat:test-boot/a,,b"
        );
    }

    #[test]
    fn a_usb_drive_is_read_only() {
        let option = drive_option(&Drive::Usb(Path::new("ferux.iso"))).unwrap();
        assert!(option.starts_with("if=none,id=usb,format=raw,readonly=on,file="));
    }

    #[test]
    fn escape_doubles_commas() {
        assert_eq!(escape_option(Path::new("/a,b/c d")).unwrap(), "/a,,b/c d");
    }
}
