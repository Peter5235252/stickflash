# Architecture

StickFlash is a Cargo workspace with three crates and a hard privilege boundary.

```
crates/
  stickflash-core/     safety checks, raw I/O, FAT32 builder, ISO extraction, hashing
  stickflash-helper/   tiny privileged helper (no UI, no HTTP client, no telemetry)
  stickflash/          GPUI desktop app (unprivileged)
```

## Process model

```
┌──────────────────────────┐         JSON status file         ┌─────────────────────────────┐
│  stickflash (GPUI UI)    │ ◄─────────────────────────────── │  stickflash-helper          │
│  unprivileged            │                                  │  elevated for one operation │
│  no raw device access    │ ──────── cancel flag file ─────► │  re-validates device fresh  │
└──────────────────────────┘                                  └──────────────┬──────────────┘
                                                                             │ raw I/O
                                                                             ▼
                                                                     removable USB drive
```

The UI never opens a raw device and never requests elevation for itself. When the user
confirms an operation, the UI creates a private job folder under the OS temp directory,
spawns a background thread, and asks the OS to launch `stickflash-helper` elevated:

| Platform | Elevation mechanism |
| --- | --- |
| Windows | `ShellExecuteExW` with the `runas` verb (UAC) |
| Linux | `pkexec` |
| macOS | `osascript` `do shell script ... with administrator privileges` |

Both processes exchange three files in the job folder: `status.json` (helper → UI snapshot),
`cancel` (UI → helper cooperative cancel flag), and the temporary split-WIM directory when
needed. No network sockets, pipes, or shell command strings carry user data on Windows/Linux;
macOS quotes every argument for `/bin/sh` before handing the script to `osascript`.

The helper reports live telemetry inside `status.json`: phase (`preparing`, `writing`,
`verifying`), bytes done/total, elapsed time, throughput in bytes/second, ETA in milliseconds,
error code, and optional BLAKE3 digests. The UI polls this file every ~65 ms and draws the
progress view and sparkline directly from the measured values.

## Device policy (strict removable-only)

The UI never sends a raw path, drive letter, or disk number to the helper. It sends an opaque
ID returned by `list_removable_devices()`. The helper enumerates devices again from scratch and
accepts the ID only if it matches a fresh, strictly validated candidate.

### Windows

- Drive letters must report `DRIVE_REMOVABLE`.
- `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` must map the volume to exactly one disk.
- That disk must not be the disk hosting `%SystemDrive%`.
- `IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceProperty)` must report bus type `Usb` **and**
  `RemovableMedia = true`.
- At open time the helper re-checks bus type, removability, serial-derived identity, and
  capacity, then locks and dismounts every mounted volume with `FSCTL_LOCK_VOLUME` /
  `FSCTL_DISMOUNT_VOLUME` and opens `\\.\PhysicalDriveN` read/write.
- Verification reopens the disk with `FILE_FLAG_NO_BUFFERING`, 4 KiB-aligned, rounded reads.

### Linux

- Only `/sys/block/sdX` disks with `removable == 1` and a USB ancestor in their sysfs path.
- Disks with a critical mount (`/`, `/boot`, `/usr`, `/var`, `/home`, etc.) or an active swap
  partition are excluded.
- At open time the helper re-validates identity/capacity, refuses critical mounts/swaps, unmounts
  every remaining automount with plain `umount2(..., 0)` (no lazy unmount), opens the block
  device with `O_EXCL`, calls `BLKFLSBUF` after fsync, and verifies with `O_DIRECT` (buffered
  fallback only if a bridge rejects direct I/O).

### macOS

- `diskutil list -plist external physical` candidates are confirmed with `diskutil info -plist`:
  `Internal == false`, `BusProtocol == USB`, `RemovableMedia == true`, `Ejectable == true`, and
  no critical system mount.
- At open time the helper re-validates identity, capacity, and mounts, unmounts through Disk
  Arbitration (`diskutil unmountDisk`), opens `/dev/rdiskN` (with `O_EXCL`), flushes with
  `F_FULLFSYNC`, and verifies with `F_NOCACHE`.

In every backend, verification is mandatory and byte-for-byte, and a source file located on the
target drive is rejected before any raw handle is opened.

## Flash engine

`crates/stickflash-core/src/flash.rs` implements the shared write + verify loop in 4 MiB chunks:

1. Read a chunk from the image, feed it to BLAKE3, write it at the same offset on the target.
2. Flush the target (`FlushFileBuffers` / `fsync`+`BLKFLSBUF` / `fsync`+`F_FULLFSYNC`).
3. Reopen the verification handle without OS read caching where the platform allows it.
4. Read every byte back, compare it with the source, and hash it again.
5. Succeed only when written, read-back, and re-read source digests all match. A mismatch
   reports the absolute offset of the first differing byte.

## FAT32 builder

`crates/stickflash-core/src/fat32.rs` is a deterministic MBR + FAT32 writer used by both
**Restore** and **Windows ISO** mode:

- MBR with one active partition type `0x0C`, starting at LBA 2048 (1 MiB alignment), ending
  before the last 1 MiB so stale backup GPT headers can be wiped.
- FAT32 reserved region (32 sectors): VBR, FSInfo, backup VBR (sector 6), backup FSInfo
  (sector 7).
- Two FATs, zeroed in full; only cluster chains for allocated files/directories are non-zero.
- 8.3 short names plus VFAT long-file-name (LFN) entries for every child, with unique aliases
  (`NAME~1.EXT`) when needed.
- 4 KiB-aligned uncached metadata verification; for Windows ISO mode, every file byte is also
  read back and compared with the source.

## Drive Restore

`restore.rs` builds an empty FAT32 volume at 64 MiB–2 TiB capacity, writes it in six regions
(first MiB, tail MiB, reserved sectors, FAT 1, FAT 2, root directory), flushes, and verifies
every written byte. It leaves data clusters unallocated and does not zero them; this is a quick
format, not a secure erase.

## Windows ISO pipeline

`windows_iso.rs`:

1. Mounts the image read-only as UDF (`hadris-udf`), falling back to ISO 9660/Joliet
   (`hadris-iso`). Nothing is mounted by the OS and no external extractor is used.
2. Detects Windows installers by `sources/boot.wim`, an install image
   (`install.wim`, `install.esd`, or `install*.swm`), and UEFI boot files.
3. Adds `EFI/BOOT/BOOTX64.EFI` as a copy of `EFI/Microsoft/Boot/bootmgfw.efi` when the ISO only
   ships the latter, so UEFI removable-media fallback works.
4. If `install.wim` exceeds 3.8 GB, it is extracted to a private temp directory and split with
   `wimlib-imagex split ... 3800` (or `dism /Split-Image /FileSize:3800` on Windows) into
   `install.swm`, `install2.swm`, … The temp directory is removed when the job ends. This step
   happens **before** the USB drive is opened; a missing splitter or a failed split leaves the
   drive untouched.
5. Builds the complete directory tree in memory, allocates contiguous cluster runs, writes MBR,
   FAT32 metadata, and every file streamed directly from the ISO (or split SWM files), then
   reads back all metadata and file content for comparison.
6. The helper reports the BLAKE3 digest of the written file stream and of the read-back stream.

The result is an MBR + FAT32 USB drive that boots on UEFI systems, including Secure Boot,
because it contains the original Microsoft-signed boot files. Legacy BIOS/CSM boot code is not
installed. Windows 11 setup hardware requirements (TPM 2.0, Secure Boot, supported CPU) still
apply to the target machine.

## Hashing and checksum sidecars

The UI hashes a selected image once with BLAKE3 and SHA-256 while scanning. It auto-loads
`<image>.blake3` and `<image>.sha256` sidecars (GNU coreutils and BSD styles) and accepts an
optional manual digest (`blake3:<64 hex>`, `sha256:<64 hex>`, or a bare 64-char BLAKE3). Any
mismatch or malformed expected digest blocks flashing before elevation. For raw flash jobs the
helper's final source digest is compared with the preflight digest; the drive is only reported
as successful if they match.

## UI

The GPUI app is a single centered column with a paper-light theme: quiet tabs, one primary ink
button, a native file picker (`rfd`), a plain confirmation dialog, an open progress page with
live telemetry, and a plain result page. It contains no embedded web view, update checker, or
analytics SDK.

The file picker uses `rfd::AsyncFileDialog`, spawned onto the GPUI foreground executor and
returning its result as an `AppEvent::ImagePicked`. A synchronous native dialog must never run
inside a click listener: its nested Windows message loop would re-enter GPUI while the `App` is
still mutably borrowed and panic with `RefCell already borrowed`. The async dialog runs off the
UI thread on Windows/Linux and as a non-blocking sheet on macOS, so UI ticks and redraws keep
flowing while it is open.
