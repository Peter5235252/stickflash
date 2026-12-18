# Safety model

StickFlash performs destructive raw writes. Its safety design assumes the UI can be buggy or
misused and places the enforceable checks in the privileged helper and core.

## Guarantees

1. **No raw path API.** The only device input accepted from the UI is an opaque ID produced by
   enumeration. Strings such as `\\.\PhysicalDrive0`, `/dev/sda`, `/dev/disk0`, drive letters, or
   disk numbers are rejected because they never appear in the eligible device list.
2. **Fresh validation in the elevated process.** The helper re-enumerates devices and re-checks
   identity (serial/volume UUID where the OS exposes one), capacity, bus type, removability, and
   system-disk exclusions before opening anything. A drive swapped between selection and write
   fails validation.
3. **Strict removable-only filter.**
   - Fixed disks, NVMe/SATA/SAS/MMC/virtual disks, optical media, network shares, and
     USB-attached SSDs/HDDs that report themselves as fixed are never listed.
   - The disk backing the running OS is excluded on Windows (system drive disk number), Linux
     (critical mounts and active swap), and macOS (internal/critical mounts).
   - Linux additionally requires the kernel's `removable` flag and a USB ancestor in sysfs.
   - macOS additionally requires `Internal == false`, `RemovableMedia == true`,
     `Ejectable == true`, and `BusProtocol == USB`.
4. **Volumes are locked and dismounted.** Windows uses `FSCTL_LOCK_VOLUME` and
   `FSCTL_DISMOUNT_VOLUME` on every mounted volume of the target. Linux unmounts every automount
   of its partitions and opens the raw block device with `O_EXCL`; busy mounts fail the job.
   macOS unmounts through Disk Arbitration before opening the raw device.
5. **Image on the target is refused.** If the selected image resolves to a path on one of the
   target's mounted volumes, the job fails before writing. Otherwise the raw write would
   overwrite the source bytes it still needs to read.
6. **Read-back is mandatory.** There is no "skip verification" switch. A job succeeds only after
   every written byte is read back and compared, and the digests match. Raw flash compares
   each 4 MiB chunk directly; Windows ISO compares every metadata region and every file; Restore
   compares every written FAT32 structure.
7. **Preflight failures leave the drive untouched.** Checksum mismatches, unsupported or
   oversized ISOs, missing `wimlib-imagex`/DISM, WIM split failures, and preflight validation
   happen before the raw device is opened. The result screen states explicitly when nothing was
   written.
8. **Confirmation requires an explicit checkbox.** The destructive button is disabled until the
   user ticks "I understand that everything on ... will be erased." Selecting a different drive
   or changing the image checksum resets the acknowledgement.
9. **Cancel is cooperative.** The UI writes a flag file; the helper checks it before every
   chunk and before opening/verifying. Cancellation never leaves handles or locks dangling in a
   killed process, but it does leave the drive incomplete. The UI says so and never reports a
   cancelled job as successful. Closing the window is blocked while the helper is running.
10. **Source drift is detected.** For raw flash, the preflight BLAKE3 digest must equal the
    helper's written-stream digest. For Windows ISO, the helper computes the digest of the
    content it writes and the content it reads back; those must match. Expected checksums are
    checked against the image file in preflight.

## What StickFlash cannot guarantee

- **Hardware lying.** A counterfeit "fake capacity" controller or a failing flash chip can
  acknowledge writes and return cached or wrong data. Read-back makes such failures much more
  likely to be caught, but no software can prove physical media beyond what the device reports.
- **Filesystem-level verification after OS formatting.** Raw images may contain filesystems
  StickFlash does not parse; verification is byte-level, not `chkdsk`.
- **Windows Setup success.** The Windows ISO pipeline writes the installer files and UEFI boot
  files correctly, but Windows 11 installation still depends on target hardware requirements
  (TPM 2.0, Secure Boot, supported CPU, disk size) and on Microsoft's unmodified setup logic.
- **Legacy BIOS boot for Windows ISOs.** StickFlash does not install BIOS/CSM boot code for
  Windows installer media; UEFI boot is required.
- **Physical repair.** Restore fixes software-level corruption (partition tables, boot sectors,
  FAT32 metadata). It cannot repair dead flash, controller failures, or hardware write-protect
  switches. It is a quick format: unallocated data clusters are not overwritten.
- **Sector size edge cases.** The FAT32 builder uses 512-byte logical sectors and 4 KiB-aligned
  direct I/O. USB flash media with 4Kn-only logical sectors are not supported by this builder.

## Reporting a vulnerability

See [SECURITY.md](../SECURITY.md).
