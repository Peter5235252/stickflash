# Security policy

StickFlash runs a privileged helper that can write raw removable USB devices. Security reports
are taken seriously, especially anything that could bypass the removable-only policy, write to
a system disk, or gain code execution through the helper's arguments or status files.

## Supported versions

Only the latest `main` branch and latest tagged release receive fixes.

## Reporting a vulnerability

Please **do not open a public issue** for a vulnerability.

Use GitHub's private vulnerability reporting on the repository:
**Security → Report a vulnerability** (Private Vulnerability Reporting).

Include:

- affected commit or version and operating system,
- a description of the impact and the safety invariant that can be bypassed,
- reproduction steps or a proof of concept,
- any suggested fix.

You can expect an initial acknowledgement within a few days. Please allow time for a fix and
release before public disclosure.

## Scope

In scope:

- bypassing the strict removable-only check or writing an arbitrary raw path/disk,
- command/argument injection through `stickflash-helper` invocation on Windows, Linux, or macOS,
- elevation of the UI process itself, or privilege retention after a job ends,
- path traversal or unsafe file writes by the helper,
- checksum verification being skipped or falsely reported as passed,
- any network access, telemetry, or unexpected persistent state.

Out of scope:

- physical access attacks against the USB drive,
- firmware/hardware defects or counterfeit flash media,
- Windows Setup or third-party `wimlib-imagex`/`dism` vulnerabilities (report those upstream),
- the synthetic "nothing was written" claim when the OS lies about flush semantics.

## Design notes for reviewers

- The UI process never requests elevation and never opens a raw device.
- The helper accepts only opaque device IDs from a fresh enumeration; raw paths are rejected.
- Helper arguments are passed as separate OS arguments (quoted correctly on Windows, argv on
  Linux, single-quoted shell words inside a properly escaped AppleScript on macOS).
- Verification is unconditional and cannot be disabled by a flag.
- There is no networking code in any crate except transitive dependencies of the GUI toolkit
  and file dialog; StickFlash itself never opens a socket.
