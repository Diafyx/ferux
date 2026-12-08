//! Downloads the Limine bootloader and checks it.
//!
//! Limine is downloaded from an exact release, checked against a pinned
//! SHA-256 checksum, and cached under `target/limine/<version>/`. The download
//! and unpacking use the `curl` and `tar` programs that Windows, Linux and
//! macOS provide.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

/// The Limine release. Update the version and both checksums together.
const VERSION: &str = "12.11.3";

/// The release file with the prebuilt Limine binaries.
const ARCHIVE: &str = "limine-binary.tar.gz";

/// SHA-256 of `ARCHIVE` in this release.
const ARCHIVE_SHA256: &str = "1bd3116e73f58024abd4b288e6045aa5b2b74a3be5326820c7b06a0a9a6d30e6";

/// SHA-256 of `BOOTX64.EFI` in `ARCHIVE`, to check the cached copy.
const BOOTX64_SHA256: &str = "fd626947031dda41f0c2f972c17d0efa8d703a4ca8098dbf10b9af55da564c68";

/// Returns the path of Limine's x86-64 UEFI executable, `BOOTX64.EFI`.
/// Downloads and checks it first if there is no valid cached copy.
pub fn fetch(target: &Path) -> Result<PathBuf, String> {
    let dir = target.join("limine").join(VERSION);
    let efi = dir.join("BOOTX64.EFI");
    if efi.is_file() && sha256_file(&efi)? == BOOTX64_SHA256 {
        return Ok(efi);
    }

    println!("Downloading Limine {VERSION}");
    fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let url = format!(
        "https://github.com/limine-bootloader/limine/releases/download/v{VERSION}/{ARCHIVE}"
    );

    // curl and tar run inside the cache folder and get only relative file
    // names. Some tar programs read a Windows path such as `C:\...` as a
    // remote host name.
    let mut curl = Command::new("curl");
    curl.current_dir(&dir)
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "--fail",
            "--silent",
            "--show-error",
        ])
        .args(["--location", "--retry", "3", "--output", ARCHIVE])
        // Fail instead of waiting forever on a stalled connection.
        .args(["--connect-timeout", "30", "--max-time", "300"])
        .arg(&url);
    crate::run(&mut curl, "curl")?;

    let archive = dir.join(ARCHIVE);
    verify(&archive, ARCHIVE_SHA256)?;

    let mut tar = Command::new("tar");
    tar.current_dir(&dir).args([
        "-xzf",
        ARCHIVE,
        "--strip-components=1",
        "limine-binary/BOOTX64.EFI",
        "limine-binary/LICENSE",
    ]);
    crate::run(&mut tar, "tar")?;
    verify(&efi, BOOTX64_SHA256)?;

    fs::remove_file(&archive)
        .map_err(|e| format!("could not remove {}: {e}", archive.display()))?;
    Ok(efi)
}

/// Checks the SHA-256 of a file. On a mismatch, deletes the file and fails.
fn verify(path: &Path, expected: &str) -> Result<(), String> {
    let actual = sha256_file(path)?;
    if actual == expected {
        return Ok(());
    }
    // A file that fails the check must never be used, not even by a later run.
    let removed = match fs::remove_file(path) {
        Ok(()) => "The file was deleted.".to_string(),
        Err(e) => format!("The file could not be deleted ({e}). Delete it before the next build."),
    };
    Err(format!(
        "SHA-256 mismatch for {}\n  expected: {expected}\n  actual:   {actual}\n{removed}\n\
         If Limine was updated on purpose, update the version and both checksums in xtask/src/limine.rs.",
        path.display()
    ))
}

/// Returns the SHA-256 of a file as lowercase hexadecimal.
fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    Ok(to_hex(&Sha256::digest(&bytes)))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(hex, "{byte:02x}").expect("writing to a String does not fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in a fresh folder under the target directory, for one test.
    fn test_file(name: &str, contents: &[u8]) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("xtask-tests")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn sha256_matches_known_value() {
        // The SHA-256 of "abc" from FIPS 180-2.
        let path = test_file("known-value", b"abc");
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_accepts_a_matching_file() {
        let path = test_file("match", b"abc");
        verify(
            &path,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        assert!(path.exists());
    }

    #[test]
    fn verify_rejects_and_deletes_a_wrong_file() {
        let path = test_file("mismatch", b"not limine");
        let error = verify(&path, BOOTX64_SHA256).unwrap_err();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert!(error.contains(BOOTX64_SHA256), "{error}");
        assert!(!path.exists(), "the file must be deleted");
    }
}
