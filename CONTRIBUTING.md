# Contributing to StickFlash

Thanks for helping make a small, careful USB tool.

## Ground rules for destructive-I/O changes

Pull requests that touch `stickflash-core/src/device/*`, `restore.rs`, `fat32.rs`, or
`windows_iso.rs` must:

1. Keep the strict removable-only policy. Never add a flag or API that accepts a raw device path,
   drive letter, or disk number from the UI.
2. Keep verification mandatory and byte-for-byte. Do not add a "skip verify" option.
3. Re-validate device identity inside the elevated helper immediately before opening it.
4. Add or update a file-backed test with a deliberately corrupted read-back path, not only a
   happy-path test.
5. Avoid adding network dependencies, telemetry, ads, auto-updaters, or bundled binaries.
6. Keep UI copy short and functional; the interface is intentionally a quiet single column.

If you cannot test on real removable hardware, say so in the PR. Synthetic tests are valuable
but they are not a substitute for a real USB drive test.

## Development setup

Prerequisites:

- Rust 1.92 or newer (latest stable recommended; GPUI tracks recent Rust)
- Windows: Visual Studio Build Tools with the C++ workload and a Windows SDK
- macOS: Xcode command line tools
- Linux: a working GUI stack for GPUI plus `pkexec` (polkit) for elevation

Build everything, including the helper next to the UI binary:

```sh
cargo build --release --workspace
```

Run the UI (the helper must exist next to the executable):

```sh
cargo run --release -p stickflash
```

Run tests and checks:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Run the helper without a GUI:

```sh
stickflash-helper --list
stickflash-helper --version
```

## Pull request checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Safety-relevant changes have tests for both success and failure/corruption paths
- [ ] No new network, telemetry, or bundled third-party executable
- [ ] UI changes keep the minimal, no-fluff single-column design
- [ ] Commits have clear messages and a DCO-style `Signed-off-by` line is welcome (not required)

## License

By contributing you agree that your contributions are licensed under the MIT License.
