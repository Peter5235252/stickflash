//! Strict removable-USB enumeration and raw device sessions.
//!
//! The only public entry points are [`list_removable_devices`] and
//! [`flash_device`]. No API accepts a raw device path, disk number, or drive
//! letter: the target must always be an opaque ID returned by a fresh,
//! platform-specific verification pass over all removable USB candidates.

use std::fs::{self, File};
use std::path::Path;

use crate::error::{FlashError, Result};
use crate::flash::{self, FlashProgress, FlashResult, RawDisk};
use crate::model::RemovableDevice;
use crate::restore::{self, RestoreResult};
use crate::windows_iso::{self, WindowsIsoResult};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// True when the current process has administrator/root privileges.
pub fn is_process_elevated() -> bool {
    platform::is_process_elevated()
}

/// Lists every removable USB drive currently connected.
///
/// Fixed disks, system disks, network shares, optical media, virtual drives,
/// and non-USB removable media are excluded before they ever reach this list.
pub fn list_removable_devices() -> Result<Vec<RemovableDevice>> {
    if !cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        return Err(FlashError::UnsupportedPlatform);
    }
    let mut devices: Vec<RemovableDevice> =
        platform::enumerate()?.into_iter().map(|(d, _)| d).collect();
    devices.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(devices)
}

/// Re-resolves `device_id` from scratch, re-validates the image, prepares the
/// device, writes byte-for-byte, and proves the result by uncached read-back.
pub fn flash_device(
    device_id: &str,
    image_path: &Path,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<FlashResult> {
    if !cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        return Err(FlashError::UnsupportedPlatform);
    }

    let resolved = platform::enumerate()?
        .into_iter()
        .find(|(device, _)| device.id == device_id)
        .ok_or(FlashError::DeviceNotFound)?;
    let (device, raw_device) = resolved;

    flash_resolved(device, raw_device, image_path, progress, cancelled)
}

/// One-click "Un-brick / Restore Drive": rebuilds a clean MBR + FAT32 filesystem
/// on a strictly-verified removable USB drive and reads every written structure
/// back. Existing files and partitions are replaced with an empty volume.
pub fn restore_device(
    device_id: &str,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<RestoreResult> {
    if !cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        return Err(FlashError::UnsupportedPlatform);
    }
    if cancelled() {
        return Err(FlashError::Cancelled);
    }
    let (device, raw_device) = platform::enumerate()?
        .into_iter()
        .find(|(device, _)| device.id == device_id)
        .ok_or(FlashError::DeviceNotFound)?;
    let mut target: Box<dyn RawDisk> = platform::open_for_write(raw_device)?;
    restore::write_clean_fat32(
        target.as_mut(),
        device.size_bytes,
        restore::RESTORE_LABEL,
        progress,
        cancelled,
    )
}

/// Builds a UEFI-bootable FAT32 Windows installer USB drive from a Windows ISO.
///
/// The ISO is parsed, validated, and (when needed) install.wim is extracted and
/// split *before* the USB device is opened, so a missing splitter or an
/// unsupported ISO leaves the drive untouched. Every metadata byte and every
/// file byte written is then read back and compared against the source.
pub fn write_windows_iso(
    device_id: &str,
    iso_path: &Path,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<WindowsIsoResult> {
    if !cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        return Err(FlashError::UnsupportedPlatform);
    }
    let (device, raw_device) = platform::enumerate()?
        .into_iter()
        .find(|(device, _)| device.id == device_id)
        .ok_or(FlashError::DeviceNotFound)?;
    let canonical =
        fs::canonicalize(iso_path).map_err(|e| FlashError::io("locating the Windows ISO", e))?;
    let metadata =
        fs::metadata(&canonical).map_err(|e| FlashError::io("reading Windows ISO metadata", e))?;
    if !metadata.is_file() {
        return Err(FlashError::InvalidImage(canonical.display().to_string()));
    }
    if source_is_on_device(&canonical, &device) {
        return Err(FlashError::SourceOnTarget);
    }

    // Prepare everything that can fail without touching the drive first.
    let prepared =
        windows_iso::prepare_windows_iso(&canonical, device.size_bytes, progress, cancelled)?;
    if cancelled() {
        return Err(FlashError::Cancelled);
    }
    let mut target: Box<dyn RawDisk> = platform::open_for_write(raw_device)?;
    prepared.write_and_verify(target.as_mut(), progress, cancelled)
}

/// Same as [`flash_device`] but takes an already-resolved device from a fresh
/// enumeration pass. Used by helper tests and kept crate-private so raw handles
/// never escape the core.
pub(crate) fn flash_resolved(
    device: RemovableDevice,
    raw_device: platform::PlatformDevice,
    image_path: &Path,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<FlashResult> {
    let canonical =
        fs::canonicalize(image_path).map_err(|e| FlashError::io("locating the image file", e))?;
    let metadata =
        fs::metadata(&canonical).map_err(|e| FlashError::io("reading image metadata", e))?;
    flash::validate_image_for_device(metadata.len(), device.size_bytes, metadata.is_file())?;

    if source_is_on_device(&canonical, &device) {
        return Err(FlashError::SourceOnTarget);
    }

    if cancelled() {
        return Err(FlashError::Cancelled);
    }

    let mut source = File::open(&canonical).map_err(|e| FlashError::io("opening the image", e))?;
    let mut target: Box<dyn RawDisk> = platform::open_for_write(raw_device)?;

    flash::write_and_verify(
        &mut source,
        metadata.len(),
        target.as_mut(),
        progress,
        cancelled,
    )
}

/// True when `image_path` resolves to a file on one of `device`'s mounted
/// volumes. Used by the UI to block unsafe selections before elevation.
pub fn image_path_is_on_device(image_path: &Path, device: &RemovableDevice) -> bool {
    match fs::canonicalize(image_path) {
        Ok(canonical) => source_is_on_device(&canonical, device),
        Err(_) => false,
    }
}

/// Refuses to flash an image that lives on the target drive itself: the raw
/// write would otherwise overwrite the bytes we still need to read.
pub(crate) fn source_is_on_device(canonical_source: &Path, device: &RemovableDevice) -> bool {
    #[cfg(target_os = "windows")]
    {
        let raw = canonical_source.to_string_lossy().replace('/', "\\");
        let raw = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let source = raw.to_ascii_lowercase();
        device.mounts.iter().any(|mount| {
            let mount = mount.trim_end_matches(['\\', '/']).to_ascii_lowercase();
            if mount.is_empty() {
                return false;
            }
            source == mount || source.starts_with(&format!("{mount}\\"))
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let source = canonical_source.to_string_lossy();
        device.mounts.iter().any(|mount| {
            let mount = mount.trim_end_matches('/');
            if mount.is_empty() {
                // A target mounted at "/" backs the running system and every path.
                return true;
            }
            source == mount || source.starts_with(&format!("{mount}/"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_with_mounts(mounts: &[&str]) -> RemovableDevice {
        RemovableDevice {
            id: "test".into(),
            name: "Test USB".into(),
            size_bytes: 1_000_000,
            bus: "USB".into(),
            mounts: mounts.iter().map(|m| m.to_string()).collect(),
            fingerprint: "TEST".into(),
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn detects_source_on_windows_mount() {
        let device = device_with_mounts(&["E:\\"]);
        assert!(source_is_on_device(
            Path::new(r"\\?\E:\images\os.img"),
            &device
        ));
        assert!(source_is_on_device(Path::new(r"e:\os.img"), &device));
        assert!(!source_is_on_device(
            Path::new(r"\\?\C:\images\os.img"),
            &device
        ));
        assert!(!source_is_on_device(Path::new(r"\\?\E2:\os.img"), &device));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn detects_source_on_unix_mount() {
        let device = device_with_mounts(&["/media/user/USB"]);
        assert!(source_is_on_device(
            Path::new("/media/user/USB/os.img"),
            &device
        ));
        assert!(source_is_on_device(Path::new("/media/user/USB"), &device));
        assert!(!source_is_on_device(
            Path::new("/media/user/USB2/os.img"),
            &device
        ));
        assert!(!source_is_on_device(
            Path::new("/home/user/os.img"),
            &device
        ));
    }

    #[test]
    fn rejects_arbitrary_device_ids_without_touching_disks() {
        let result = flash_device(
            r"\\.\PhysicalDrive0",
            Path::new("does-not-matter.img"),
            &mut |_| {},
            &|| false,
        );
        assert!(matches!(result, Err(FlashError::DeviceNotFound)));
    }
}
