# StickFlash

A small, offline USB toolkit for **Windows, macOS, and Linux**, written in Rust with GPUI.

- **Flash** raw images byte-for-byte, with mandatory read-back verification.
- **Windows ISO mode**: build a UEFI-bootable Windows installer USB from a Windows ISO (auto-detected).
- **One-click Un-brick / Restore**: rebuild a removable drive as a clean MBR + FAT32 volume.
- **Live hardware telemetry**: measured write/verify speed, ETA, elapsed time, and bytes processed.
- **No network, no telemetry, no ads.** The UI runs unprivileged; a tiny helper is elevated only for one operation.

![StickFlash](docs/screenshot.png)

## Using it

1. **Flash** tab: choose a raw image (`.img`, `.iso`, `.raw`, `.bin`) or a Windows installer ISO.
   - Raw images are written exactly as-is; read-back is always verified and BLAKE3 digests are shown.
   - Linux/BSD hybrid ISOs and other raw `.iso` files are written raw, not extracted.
   - Optional checksum: paste `blake3:<hex>` or `sha256:<hex>`, or place an
     `<image>.blake3` / `<image>.sha256` sidecar next to the image. A mismatch blocks flashing
     before any drive is touched.
   - A detected Windows ISO switches the action to **Build Windows USB** (see below).
2. **Restore** tab: select a removable USB drive and click **Restore drive**. StickFlash wipes
   stale boot/GPT headers, writes a fresh MBR + FAT32 filesystem (label `STICKFLASH`), and reads
   every written structure back. Reconnect the drive afterwards to see the clean volume.
3. Only **removable USB drives** are listed. Select one, click the primary action, then tick the
   confirmation checkbox in the dialog. Approve the OS administrator prompt. Progress, live
   telemetry, and the final verified result follow.

> **Everything on the selected drive is erased.** The confirmation dialog names the exact
> target drive and mount point.

## Windows ISO support

Windows installer ISOs cannot simply be raw-written to a USB stick: UEFI firmware expects
FAT32, and FAT32 files cannot exceed 4 GiB. StickFlash handles this directly:

| Step | What StickFlash does |
| --- | --- |
| Detect | Mounts the ISO read-only in-process using pure-Rust **UDF** (Windows 8/10/11) with an **ISO 9660/Joliet** fallback (older/custom Windows ISOs). No OS mounting, no 7-Zip. |
| Verify layout | Requires `sources/boot.wim`, an install image (`sources/install.wim`, `install.esd`, or `install*.swm`), and UEFI boot files. |
| Boot fallback | If the ISO only has `EFI/Microsoft/Boot/bootmgfw.efi`, StickFlash adds `EFI/BOOT/BOOTX64.EFI` as a copy so UEFI removable-media boot works. |
| Split oversized WIM | `install.wim` larger than 3.8 GB is extracted and split into `install.swm`, `install2.swm`, … using **wimlib-imagex** (all platforms) or **DISM** (Windows fallback). This happens **before the USB drive is opened**. |
| Format | Writes an MBR with one active FAT32 partition (type `0x0C`, 1 MiB aligned, label `STICKFLASH`), FAT32 VBR/FSInfo/backup sectors, two FATs, and long-file-name directory entries. |
| Copy | Streams every file from the ISO (or split SWM files) directly onto the FAT32 volume. |
| Verify | Reads back all metadata and every file byte and compares them with the source; reports a BLAKE3 digest of the written and read-back content. |

### Requirements and limits

- **Firmware:** UEFI boot (including Secure Boot, because the copied Microsoft boot files are
  unmodified and signed). **Legacy BIOS/CSM boot is not installed** for Windows USB media.
- **Splitter:** `wimlib-imagex` only matters when `install.wim` is larger than 3.8 GB. On Windows,
  `dism.exe` is used automatically if wimlib is absent. If neither is available, StickFlash
  refuses the job in preflight and the drive is untouched.
- **Files:** any single file other than `install.wim` larger than 4 GiB is rejected before any
  write. Windows 11 hardware requirements (TPM 2.0, Secure Boot, supported CPU) are enforced by
  Windows Setup on the target PC, not by StickFlash.
- **Not a customization tool:** StickFlash does not remove hardware checks, inject drivers,
  create `autounattend.xml`, or build Windows To Go. It builds standard installation media.

## Drive Restore ("Un-brick")

For a USB stick that shows up as RAW, will not mount, or has a broken partition table:

- Erases the first 1 MiB (MBR/old boot sectors) and last 1 MiB (possible backup GPT).
- Builds a fresh MBR + FAT32 filesystem deterministically in memory:
  - 32 reserved sectors: VBR, FSInfo, backup VBR, backup FSInfo
  - two zeroed FATs with valid chain entries for the root directory
  - root directory with volume label `STICKFLASH`
  - 64 MiB minimum capacity, 2 TiB maximum (MBR limit)
- Reads every written byte back from the verification handle and compares it.

Limits: Restore repairs software-level corruption only. It cannot fix physically failing flash,
counterfeit "fake capacity" controllers, or hardware write-protect switches. It is a quick
format: old data clusters are left unallocated and are not securely erased.

## Safety model

- **Strict removable-only:** the UI never sends raw paths or disk numbers. The elevated helper
  re-enumerates devices and re-validates bus type, removability, identity, capacity, and
  system-disk exclusions immediately before opening anything. See [docs/safety.md](docs/safety.md)
  and [docs/architecture.md](docs/architecture.md).
- **Per-operation elevation:** the GPUI app stays unprivileged. A separate minimal helper is
  launched with UAC (`ShellExecuteExW("runas")`) on Windows, `pkexec` on Linux, and
  `osascript ... with administrator privileges` on macOS.
- **Locked/dismounted volumes:** Windows uses `FSCTL_LOCK_VOLUME` + `FSCTL_DISMOUNT_VOLUME`;
  Linux unmounts every target mount and opens with `O_EXCL`; macOS unmounts through Disk
  Arbitration and opens `/dev/rdiskN`.
- **Source on target refused:** an image stored on the selected drive is rejected before opening
  the raw device.
- **Mandatory verification, no skip switch.** A first mismatch reports the exact byte offset.
  Cancellation is cooperative, leaves the drive incomplete, and the UI says so.
- **Window-close guard:** the UI stays open while a helper job is running.

## Live hardware telemetry

While a job runs, the progress page shows values measured by the helper from the actual
transfer:

- throughput of the current phase (e.g. `42.1 MB/s`) with a small sparkline,
- elapsed time,
- estimated time remaining (based on the current phase rate),
- bytes written / read back / prepared in the current phase.

Everything is computed locally from the helper's byte counter and phase clock and is never
transmitted. USB flash drives generally do not expose temperature or SMART health, so
StickFlash does not invent or fake those values.

## Privacy

- No accounts, ads, analytics, update checks, or telemetry uploads.
- StickFlash crates contain no networking code. Files are read and written locally only.
- The UI and helper exchange data through a small JSON status file and a cancel flag in a private
  per-job temp folder, which is deleted when the job ends.

## Supported platforms

| Platform | Backend | Elevation |
| --- | --- | --- |
| Windows 10/11 | Drive letters (`DRIVE_REMOVABLE`), disk extents, `IOCTL_STORAGE_QUERY_PROPERTY`, physical-disk raw I/O | UAC via `ShellExecuteExW` |
| Linux | `/sys/block` removable + USB ancestry, `/proc/self/mountinfo`, `/proc/swaps`, raw block device | `pkexec` (polkit) |
| macOS | `diskutil` plists (`Internal=false`, `BusProtocol=USB`, `RemovableMedia=true`, `Ejectable=true`), `/dev/rdiskN` | `osascript` administrator prompt |

Linux packages install the helper root-owned at `/usr/libexec/stickflash-helper` with
`packaging/linux/io.stickflash.helper.policy`; the UI falls back to that path when no sibling
helper exists. For development and Windows/macOS use, keep `stickflash-helper` (or
`stickflash-helper.exe`) next to the UI executable, or set `STICKFLASH_HELPER`.

## Build

Requirements:

- Rust 1.92+ (latest stable recommended; GPUI evolves quickly)
- Windows: Visual Studio Build Tools (C++ workload) + Windows SDK
- macOS: Xcode command line tools
- Linux: X11/Wayland development headers, `pkg-config`, and polkit's `pkexec` at runtime
  (CI installs the exact packages)

```sh
cargo build --release --workspace
```

This produces the UI and helper in `target/release/`:

- `stickflash` / `stickflash.exe`
- `stickflash-helper` / `stickflash-helper.exe`

Run from the build tree:

```sh
cargo run --release -p stickflash
```

The helper must exist next to the UI executable (a workspace build does this automatically).

### Packaging notes

- **Linux:** install the UI to `/usr/bin/stickflash`, the helper to
  `/usr/libexec/stickflash-helper`, the policy to
  `/usr/share/polkit-1/actions/io.stickflash.helper.policy`, and the desktop entry to
  `/usr/share/applications/`.
- **Windows:** ship both `.exe` files in the same folder. The helper is a console-subsystem binary
  launched hidden by the UI; it must be Authenticode-signed alongside the UI for release builds.
- **macOS:** ship both binaries in the same `StickFlash.app/Contents/MacOS/` directory and
  notarize the bundle; `osascript` requests administrator rights for the helper only.

## Size and startup (Windows 11 x64, measured release build)

| Artifact | Size |
| --- | --- |
| `stickflash.exe` (GPUI UI) | 7,138,304 bytes · **6.81 MiB** |
| `stickflash-helper.exe` (privileged helper) | 572,416 bytes · **0.55 MiB** |

- **Warm launch to first window:** 293 ms and 299 ms across two consecutive runs.
- **First launch immediately after building:** 12.6 s on this machine (cold file cache and
  Microsoft Defender scanning the fresh unsigned executable). Signing releases and shipping an
  installer should remove most of that first-run penalty.
- **UI working set after first frame:** about 63 MB (includes GPUI's GPU/render resources).

Measurements were taken on 2026-12-18 with the release profile in this repository
(`opt-level = "z"`, fat LTO, panic abort, strip, GPUI crates at `opt-level = 2`).

## Verification status

Tested in this repository's development environment (Windows 11 x64):

- `cargo test --workspace` — **39 tests pass**: 31 core + 5 helper + 3 UI argument/quoting tests.
  - Raw engine: success, trailing-bytes preservation, cancellation before/mid-write, exact
    first-mismatch offsets, image constraints.
  - Hashing and sidecars: manual digest parsing, GNU/BSD sidecar parsing, file hashing, mismatch
    rejection.
  - Restore: MBR/FAT32 structure checks, read-back corruption detection, cancellation.
  - Windows ISO: synthetic UDF and ISO 9660/Joliet Windows fixtures are scanned, rebuilt on
    FAT32, written to a file-backed raw target, parsed back by an independent test FAT reader,
    and verified byte-for-byte; EFI fallback, cancellation, undersized targets, and WIM-part
    replacement are covered.
  - Core safety: arbitrary device IDs are rejected without touching disks.
  - Helper: CLI parsing for raw/Windows ISO/restore modes; non-elevated write attempts fail with
    `permission_denied`; `--list` works; status/cancel paths outside a private temp job folder
    are rejected.
  - Telemetry: transfer-rate formatting and status JSON round-trip/backward compatibility.
- `cargo check` and `cargo clippy -- -D warnings` for `stickflash-core` + `stickflash-helper`
  pass for `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` targets.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass
  on the Windows host.
- `cargo build --release --workspace` — passes; release binaries and sizes are listed above.
- The GPUI UI was built and launched on Windows 11 x64; all setup, modal, progress, success, and
  failure states were visually inspected during development. Linux/macOS UI builds are verified
  by the GitHub Actions matrix (`.github/workflows/ci.yml`) on native runners, because cross-
  compiling GPUI needs platform toolchains (Wayland C headers / Metal shader compiler).

Not exercised against physical removable USB hardware in this environment (no USB flash drive
was attached): the Windows/macOS/Linux raw-device open paths are implemented and unit-tested via
file-backed raw targets and OS-level validation, but real-hardware flashing should be smoke-tested
on a spare USB stick before a release. The >3.8 GB WIM-splitting path is implemented and
preflight-safe but requires `wimlib-imagex`/DISM plus a large Windows ISO to exercise end to end.

## Repository layout

```
crates/stickflash-core/     safety-critical core (no UI, no network)
crates/stickflash-helper/   privileged helper binary
crates/stickflash/          GPUI desktop app
docs/                       screenshot, architecture, safety model
packaging/linux/            polkit policy and desktop entry
.github/workflows/ci.yml    Windows/macOS/Linux CI
```

## License

MIT. See [LICENSE](LICENSE).
