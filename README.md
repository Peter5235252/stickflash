# StickFlash

A small, offline USB toolkit for **Windows, macOS, and Linux** — now written in
[Blood](https://blood-lang.org), Anomaly's new memory-safe systems language with typed
effects and a native UI toolkit.

- **Flash** raw images byte-for-byte, with mandatory read-back verification.
- **One-click Un-brick / Restore**: rebuild a removable drive as a clean MBR + FAT32 volume.
- **Live hardware telemetry**: measured write/verify speed, ETA, elapsed time, and bytes processed.
- **No network, no telemetry, no ads.** The UI runs unprivileged; a tiny helper is elevated only for one operation.
- **Native Blood UI** (`pkg/ui`) with a quiet light paper theme.

This repository was ported from Rust/GPUI to Blood; the Rust workspace is gone. The
`stickflash.core` package is pure Blood and uses `ffi` only for the Linux raw-device boundary.

> **Status:** Linux x86-64 is the completed backend. Raw image flashing, drive restore, the
> strict removable-USB policy, the helper CLI/status protocol and the native UI are implemented.
> Windows ISO writing is explicitly refused in preflight for now (Phase 5), and macOS/Windows
> device backends are deferred.

## Repository layout

```
workspace.blood       Blood workspace (toolchain pinned to 0.0.19)
core/                 stickflash.core   — model, errors, protocol, hashing, sidecars,
                      write/verify engine, FAT32, restore, Linux device discovery/session, FFI
helper/               stickflash.helper — privileged helper CLI (same flags, status JSON
                      and exit codes as before)
app/                  stickflash.app    — native desktop UI built with pkg/ui
tools/clang-wrap      Clang wrapper for pkg/ui's C `.deplibs` emission on Clang 23
docs/                 architecture, safety model, screenshot
packaging/linux/      polkit policy and desktop entry
```

## Build

Requirements:

- [Blood](https://github.com/anomalyco/blood) 0.0.19 and Clang 16+
- Linux x86-64: glibc 2.27+, an Intel Haswell/AMD Zen CPU or newer (x86-64-v3)
- Native window: Clang 19+, Vulkan driver, Wayland/XCB/xkbcommon/FreeType/HarfBuzz/Fontconfig
  development packages, and `wgpu-native` v29 (`~/.local/wgpu-native` or `/usr/local`).

`tools/clang-wrap` strips Blood's `-fno-gnu-inline-asm` for `pkg/ui`'s C sources (Clang 23
otherwise refuses their `.deplibs` section emission):

```sh
export PATH="$HOME/.blood/bin:$PATH"
BLOOD_CC="$PWD/tools/clang-wrap" blood check
BLOOD_CC="$PWD/tools/clang-wrap" blood test
BLOOD_CC="$PWD/tools/clang-wrap" blood build stickflash.helper.main -o bin/stickflash-helper
BLOOD_CC="$PWD/tools/clang-wrap" blood build stickflash.app.main -o bin/stickflash
```

Keep `stickflash-helper` next to `stickflash` (or set `STICKFLASH_HELPER=/path/to/helper`).
The UI launches it elevated via `pkexec`.

If the UI is built without the WebGPU headers it still builds and runs all headless tests, but
prints `ui linux: built without webgpu headers; wgpu renderer unavailable` and exits 2 instead
of opening a window.

## Usage

1. **Flash** tab: type/paste an image path (`.img`, `.iso`, `.raw`, `.bin`) and press **Load**.
   - Raw images are written exactly as-is; read-back is always verified and BLAKE3 digests are shown.
   - Optional checksum: paste `blake3:<hex>` or `sha256:<hex>`, or place an
     `<image>.blake3` / `<image>.sha256` sidecar next to the image. A mismatch blocks flashing
     before any drive is touched.
   - A detected Windows ISO switches the action to **Build Windows USB** (Phase 5; currently
     the helper reports an explicit preflight refusal).
2. **Restore** tab: select a removable USB drive and click **Restore drive**. StickFlash wipes
   stale boot/GPT headers, writes a fresh MBR + FAT32 filesystem (label `STICKFLASH`), and reads
   every written structure back. Reconnect the drive afterwards to see the clean volume.
3. Only **removable USB drives** are listed. Select one, click the primary action, then tick
   the confirmation checkbox in the dialog. Approve the OS administrator prompt. Progress,
   live telemetry, and the final verified result follow.

> **Everything on the selected drive is erased.** The confirmation dialog names the exact
> target drive and mount point.

## Safety model

- **Strict removable-only:** the UI never sends raw paths or disk numbers. The elevated helper
  re-enumerates devices and re-validates bus type, removability, identity, capacity, and
  system-disk exclusions immediately before opening anything. See [docs/safety.md](docs/safety.md)
  and [docs/architecture.md](docs/architecture.md).
- **Per-operation elevation:** the UI stays unprivileged. The helper is launched with `pkexec` on
  Linux (macOS/Windows elevation is deferred).
- **Locked/dismounted volumes:** Linux unmounts every target mount and opens with `O_EXCL`.
- **Source on target refused:** an image stored on the selected drive is rejected before opening
  the raw device.
- **Mandatory verification, no skip switch.** A first mismatch reports the exact byte offset.
  Cancellation is cooperative, leaves the drive incomplete, and the UI says so.

## Testing

`blood check`, `blood test` (29 tests) and `blood lint` are part of the loop. Tests cover:
formatting, error codes, JSON protocol/legacy defaults, digest/sidecar parsing, FAT32
geometry/LFN, restore MBR/FAT32 layout, corruption and cancellation, the write-and-verify
engine, Linux source-on-target checks, helper argument/job-folder validation, UI scan
progress/digests and headless UI rendering (setup, confirmation dialog, outcome).

Tested on Linux x86-64; real-hardware flashing should be smoke-tested on a spare USB stick.

## License

MIT. See [LICENSE](LICENSE).
