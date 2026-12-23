# Architecture

StickFlash is a Blood workspace with three packages and a hard privilege boundary.

```
core/    stickflash.core   safety checks, raw I/O, FAT32 builder, restore, hashing,
                           Linux device discovery/session, FFI boundary
helper/  stickflash.helper tiny privileged helper (no UI, no network, no telemetry)
app/     stickflash.app    native desktop UI (pkg/ui), unprivileged
```

## Process model

```
┌──────────────────────────┐         JSON status file         ┌─────────────────────────────┐
│  stickflash (Blood UI)   │ ◄─────────────────────────────── │  stickflash-helper          │
│  unprivileged            │                                  │  elevated for one operation │
│  no raw device access    │ ──────── cancel flag file ─────► │  re-validates device fresh  │
└──────────────────────────┘                                  └──────────────┬──────────────┘
                                                                             │ raw I/O
                                                                             ▼
                                                                     removable USB drive
```

The UI never opens a raw device and never requests elevation for itself. When the user
confirms an operation, the UI creates a private job folder under the OS temp directory,
spawns a detached `pkexec` child, and asks the OS to launch `stickflash-helper` elevated
on Linux (macOS and Windows elevation backends are deferred).

Both processes exchange three files in the job folder: `status.json` (helper → UI snapshot),
`cancel` (UI → helper cooperative cancel flag), and the temporary split-WIM directory when
needed. No network sockets, pipes, or shell command strings carry user data on Linux.

The helper reports live telemetry inside `status.json`: phase (`preparing`, `writing`,
`verifying`), bytes done/total, elapsed time, throughput in bytes/second, ETA in milliseconds,
error code, and optional BLAKE3 digests. The UI polls this file every ~65 ms and draws the
progress view directly from the measured values.

## Device policy (strict removable-only)

The UI never sends a raw path, drive letter, or disk number to the helper. It sends an opaque
ID returned by `list_removable_devices()`. The helper enumerates devices again from scratch and
accepts the ID only if it matches a fresh, strictly validated candidate.

### Linux

- Only `/sys/block/sdX` disks with `removable == 1` and a USB ancestor in their sysfs path.
- Disks with a critical mount (`/`, `/boot`, `/usr`, `/var`, `/home`, etc.) or an active swap
  partition are excluded.
- At open time the helper re-validates identity/capacity, refuses critical mounts/swaps, unmounts
  every remaining automount with plain `umount2(..., 0)` (no lazy unmount), opens the block
  device with `O_EXCL`, calls `BLKFLSBUF` after `fsync`, and verifies with `O_DIRECT` (buffered
  fallback only if a bridge rejects direct I/O).

In every backend, verification is mandatory and byte-for-byte, and a source file located on the
target drive is rejected before any raw handle is opened.

## Flash engine

`core/flash.blood` implements the shared write + verify loop in 4 MiB chunks:

1. Read a chunk from the image, feed it to BLAKE3, write it at the same offset on the target.
2. Flush the target (`fsync` + `BLKFLSBUF` on Linux).
3. Reopen the verification handle with `O_DIRECT` where the platform allows it, using a
   4 KiB-aligned buffer.
4. Read every byte back, compare it with the source, and hash it again.
5. Succeed only when written, read-back, and re-read source digests all match. A mismatch
   reports the absolute offset of the first differing byte.

## FAT32 builder

`core/fat32.blood` is a deterministic MBR + FAT32 writer used by **Restore** and the future
Windows ISO mode:

- MBR with one active partition type `0x0C`, starting at LBA 2048 (1 MiB alignment), ending
  before the last 1 MiB so stale backup GPT headers can be wiped.
- FAT32 reserved region (32 sectors): VBR, FSInfo, backup VBR (sector 6), backup FSInfo
  (sector 7).
- Two FATs, zeroed in full; only cluster chains for allocated files/directories are non-zero.
- 8.3 short names plus VFAT long-file-name (LFN) entries for every child, with unique aliases
  (`NAME~1.EXT`) when needed.

## Drive Restore

`core/restore.blood` builds an empty FAT32 volume at 64 MiB–2 TiB capacity, writes it in six
regions (first MiB, tail MiB, reserved sectors, FAT 1, FAT 2, root directory), flushes, and
verifies every written byte. It leaves data clusters unallocated and does not zero them; this
is a quick format, not a secure erase.

## Hashing and checksum sidecars

The UI hashes a selected image once with BLAKE3 and SHA-256 in 1 MiB chunks on timer ticks. It
auto-loads `<image>.blake3` and `<image>.sha256` sidecars (GNU coreutils and BSD styles) and
accepts an optional manual digest. Any mismatch or malformed expected digest blocks flashing
before elevation. For raw flash jobs the helper's final source digest is compared with the
preflight digest; the drive is only reported as successful if they match.

## UI

The Blood UI (`app/main.blood`) is a centered single-column window with a light paper palette:
header with logo and Flash/Restore tabs, one primary ink button, card sections for image and
removable-drive selection, a confirmation dialog with explicit checkbox, a progress page with
live telemetry, and a result page. On Linux, `ui.desktop.open_files` is unsupported, so images
are chosen via a path field inside the Choose image section.

## Windows ISO pipeline (Phase 5)

Not yet implemented in the Blood port. The helper parses `--windows-iso` for CLI compatibility
but refuses the job in preflight with `windows_iso_error`; the future pipeline will reuse the
FAT32 builder and add a pure-Blood UDF / ISO 9660/Joliet reader and WIM splitting.
