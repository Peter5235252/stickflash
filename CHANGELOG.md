# Changelog

All notable changes to StickFlash are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-18

First public release.

### Added

- **Raw image flashing** with strict removable-USB-only device discovery on Windows, macOS, and
  Linux, per-operation elevation (UAC / pkexec / osascript), mandatory read-back verification,
  first-mismatch byte offsets, and BLAKE3 + SHA-256 image fingerprints.
- **Checksum sidecars and manual digests**: auto-loads `<image>.blake3` / `<image>.sha256`
  (GNU and BSD formats) and accepts optional manual `blake3:` / `sha256:` digests; mismatches
  block flashing before elevation.
- **One-click Un-brick / Restore drive** mode that wipes stale MBR/GPT headers and rebuilds a
  clean MBR + FAT32 filesystem (label `STICKFLASH`), verifying every written structure.
- **Windows installer ISO support** across Windows, macOS, and Linux hosts: pure-Rust UDF and
  ISO 9660/Joliet extraction, automatic Windows-installer detection, UEFI fallback boot file,
  FAT32 layout, automatic `install.wim` splitting with `wimlib-imagex` (DISM fallback on
  Windows), and byte-for-byte read-back of metadata and every file.
- **Live hardware telemetry** on the progress page: measured throughput, ETA, elapsed time,
  bytes processed in the current phase, and a small speed sparkline; all computed locally by
  the helper and never transmitted.
- **Minimal GPUI interface**: quiet single-column layout with a light paper palette, one accent
  color, no sidebars, badges, ads, or marketing copy.
- Minimal privileged helper with a JSON status-file protocol and cooperative cancel flag.

### Fixed

- Opening the native "Choose image" picker no longer panics or freezes the app. The picker now
  runs asynchronously (`rfd::AsyncFileDialog`) and returns its result through the app event
  loop, so its modal message loop can no longer re-enter GPUI while the app state is borrowed.

### Security

- The GPUI app runs unprivileged and never opens raw devices; the helper re-enumerates and
  re-validates devices before any write.
- Closing the window is blocked while an operation is running.
- Image/source files located on the target drive are refused.

[0.1.0]: https://github.com/Peter5235252/stickflash/releases/tag/v0.1.0
