# Releases

Each Ferux release on GitHub has a bootable ISO image for x86-64 and its SHA-256 checksum. Releases follow [Semantic Versioning](https://semver.org/), and the changes in each one are listed in [`CHANGELOG.md`](https://github.com/Diafyx/ferux/blob/main/CHANGELOG.md).

## The release image

The image boots with UEFI firmware. It holds:

```text
EFI/BOOT/BOOTX64.EFI             Limine, for tools that copy the files to a USB drive
LICENSE                          the Ferux license
NOTICE                           the Ferux notices
boot/ferux                       the kernel
boot/limine/limine.conf          the Limine configuration
boot/limine/limine-uefi-cd.bin   the FAT image that UEFI firmware starts Limine from
boot/limine/LICENSE              the Limine license
boot/limine/3RDPARTY.md          the notices of the third-party code in Limine
```

The kernel is a release build, with integer overflow checks and debug assertions kept on.

If `SOURCE_DATE_EPOCH` is set to a time in seconds since 1970, every date in the image is that time. Two builds from the same files on the same computer then give the same image. The release workflow and CI set it to the date of the commit. CI also builds the image a second time and fails if the two files are different.

## Supported platforms

| Platform | Firmware | Status |
|---|---|---|
| x86-64 in QEMU | UEFI | Supported, tested in CI |
| x86-64 hardware | UEFI | Not tested |

The image does not boot with BIOS firmware. Other architectures are not supported.

## Verifying a download

Download the image and its `.sha256` file from the release page, then check the checksum. On Linux:

```sh
sha256sum --check ferux-0.4.0-x86_64.iso.sha256
```

On Windows, in PowerShell, compare the output of this command with the checksum in the `.sha256` file:

```powershell
(Get-FileHash ferux-0.4.0-x86_64.iso -Algorithm SHA256).Hash
```

PowerShell prints the checksum in capital letters. This makes no difference.

A matching checksum shows that the file was not damaged, but not who built it. For that, every release image has a build provenance attestation: a signed record of the repository, commit and workflow that built it. Check it with the [GitHub CLI](https://cli.github.com/):

```sh
gh attestation verify ferux-0.4.0-x86_64.iso --repo Diafyx/ferux --signer-workflow Diafyx/ferux/.github/workflows/release.yml --source-ref refs/tags/v0.4.0
```

The command succeeds only if the file was built by the release workflow of this repository from the tag `v0.4.0`. Replace the version in the file name and the tag with the version you downloaded.

## Booting the image in QEMU

Install QEMU and OVMF as described in [Building and running](building.md), then boot the image from a CD drive. On Debian and Ubuntu:

```sh
qemu-system-x86_64 -machine q35 -m 256M -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd -cdrom ferux-0.4.0-x86_64.iso -serial stdio
```

On other systems, change the `file=` path to the OVMF firmware code file of your QEMU install. The kernel log appears in the QEMU window and on the terminal.

From a checkout of the same version, `cargo xtask check-image <path>` boots an image and checks that Ferux starts. For version 0.4.0, `git switch --detach v0.4.0` gives that checkout. Other versions print other lines, so the check can fail for a good image.

## How a release is made

Release images are built by the release workflow, `.github/workflows/release.yml`, never on a personal computer.

1. A pull request sets the new version in `Cargo.toml` and adds its section to `CHANGELOG.md`.
2. After it is merged and CI passes on `main`, a maintainer creates a signed, annotated tag `vX.Y.Z` on that commit and pushes it. Release tags can only be created by maintainers, and they cannot be moved or deleted.
3. The workflow checks that the tag matches the version in `Cargo.toml` and points to a commit on `main`, and that CI passed on this commit. It builds the image, boots it in QEMU from a CD drive and from a USB drive, and adds the checksum. The build job can only read the repository.
4. A maintainer approves the `release` environment. Only then does the second job start. It creates the attestation and a draft release with the image and its checksum. This is the only job with write permissions, and it does not check out or build any code.
5. The maintainer verifies the image from the draft as described above, then publishes the release.

The workflow can also be started by hand for a branch. Such a run does every step except the release, so the image and its attestation can be checked before a version is tagged. If CI has not passed on `main` for the commit, it shows a warning and goes on. Its image name includes the commit, for example `ferux-0.4.0-0123456789ab-x86_64.iso`.
