# Contributing to StickFlash

Thanks for helping make a small, careful USB tool.

## Ground rules for destructive-I/O changes

Pull requests that touch `core/device_linux.blood`, `core/restore.blood`, `core/fat32.blood`, or
`core/flash.blood` must:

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

- [Blood](https://github.com/anomalyco/blood) 0.0.19 and Clang 16+
- Linux x86-64 (glibc 2.27+, x86-64-v3) for the current backend
- Native window: Vulkan, Wayland/XCB/xkbcommon/FreeType/HarfBuzz/Fontconfig and `wgpu-native` v29

Build everything, including the helper next to the UI binary:

```sh
export PATH="$HOME/.blood/bin:$PATH"
BLOOD_CC="$PWD/tools/clang-wrap" blood check
BLOOD_CC="$PWD/tools/clang-wrap" blood test
mkdir -p bin
BLOOD_CC="$PWD/tools/clang-wrap" blood build stickflash.helper.main -o bin/stickflash-helper
BLOOD_CC="$PWD/tools/clang-wrap" blood build stickflash.app.main -o bin/stickflash
```

Run the UI (the helper must exist next to the executable):

```sh
./bin/stickflash
```

Run the helper without a GUI:

```sh
./bin/stickflash-helper --list
./bin/stickflash-helper --version
```

## Pull request checklist

- [ ] `blood check`
- [ ] `blood test`
- [ ] Safety-relevant changes have tests for both success and failure/corruption paths
- [ ] No new network, telemetry, or bundled third-party executable
- [ ] UI changes keep the minimal, no-fluff single-column design
- [ ] Commits have clear messages

## License

By contributing you agree that your contributions are licensed under the MIT License.
