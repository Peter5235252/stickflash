//! Safety-critical core for StickFlash.
//!
//! This crate knows how to find removable USB drives, reject everything else,
//! write a raw image, and prove the result byte-for-byte. It has no UI, no
//! network code, and no telemetry.

mod aligned;
mod device;
mod error;
mod fat32;
pub mod flash;
pub mod hash;
pub mod model;
pub mod protocol;
mod restore;
mod windows_iso;

pub use device::{
    flash_device, image_path_is_on_device, list_removable_devices, restore_device,
    write_windows_iso,
};
pub use error::{FlashError, Result};
pub use flash::{FlashPhase, FlashProgress, FlashResult, RawDisk, write_and_verify};
pub use hash::{ExpectedDigest, FileDigests, HashAlgorithm};
pub use model::RemovableDevice;
pub use restore::RestoreResult;
pub use windows_iso::{WindowsIsoInfo, WindowsIsoResult, find_wim_splitter, probe_windows_iso};

/// True when the current process can open raw disk devices for writing.
pub fn is_process_elevated() -> bool {
    if !cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        return false;
    }
    device::is_process_elevated()
}

/// Short platform label used in status messages.
pub fn platform_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "Unsupported OS"
    }
}

/// True when this build targets an operating system with a raw-device backend.
pub const fn is_supported_platform() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    ))
}
