use std::io;

/// Every failure mode StickFlash can report.
///
/// Errors carry stable machine-readable codes (`code`) so the elevated helper
/// and the UI can communicate without parsing human-readable text.
#[derive(Debug, thiserror::Error)]
pub enum FlashError {
    #[error("I/O error while {context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    #[error(
        "Access was denied while {context}. Administrator or root privileges are required to write a raw USB drive."
    )]
    AccessDenied { context: String },

    #[error("The selected image is empty.")]
    EmptyImage,

    #[error("The selected image is not a regular file: {0}")]
    InvalidImage(String),

    #[error(
        "The image ({image_bytes} bytes) does not fit on the selected drive ({device_bytes} bytes)."
    )]
    ImageTooLarge { image_bytes: u64, device_bytes: u64 },

    #[error("The selected drive is no longer connected. Refresh the drive list and try again.")]
    DeviceNotFound,

    #[error(
        "The selected drive did not pass StickFlash's strict removable-USB check. Only removable USB drives can be written."
    )]
    IneligibleDevice,

    #[error("The image file is stored on the drive being flashed. Move it to another drive first.")]
    SourceOnTarget,

    #[error("Could not prepare the drive: {0}")]
    UnmountFailed(String),

    #[error(
        "Read-back verification failed at byte offset {offset}: the data on the drive does not match the image. The drive is NOT safe to use."
    )]
    VerificationMismatch { offset: u64 },

    #[error(
        "The source image changed while it was being flashed. The drive is incomplete; use a stable image and flash again."
    )]
    SourceChanged,

    #[error("Flashing was cancelled. The drive is incomplete.")]
    Cancelled,

    #[error(
        "This drive is too small to restore (capacity {bytes} bytes). At least 64 MiB is required for a clean FAT32 filesystem."
    )]
    DeviceTooSmall { bytes: u64 },

    #[error("This ISO is not a supported Windows installer image: {0}")]
    NotWindowsIso(String),

    #[error(
        "This Windows ISO contains an install.wim larger than 4 GiB ({image_bytes} bytes). Install wimlib (wimlib-imagex) or use an ISO whose install image is already under 4 GiB."
    )]
    MissingWimSplitter { image_bytes: u64 },

    #[error(
        "The Windows installation files need {required} bytes but the selected drive only has {capacity} bytes."
    )]
    IsoTooLarge { required: u64, capacity: u64 },

    #[error("Splitting install.wim failed: {0}")]
    WimSplitFailed(String),

    #[error("Could not read the ISO image: {0}")]
    Iso(String),

    #[error("The Windows installer ISO could not be written: {0}")]
    WindowsIso(String),

    #[error("StickFlash does not support this operating system.")]
    UnsupportedPlatform,

    #[error("{0}")]
    Platform(String),
}

impl FlashError {
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        let context = context.into();
        if source.kind() == io::ErrorKind::PermissionDenied {
            return Self::AccessDenied { context };
        }
        // Windows returns ERROR_ACCESS_DENIED (5) for raw disk handles without elevation.
        #[cfg(target_os = "windows")]
        if source.raw_os_error() == Some(5) {
            return Self::AccessDenied { context };
        }
        Self::Io { context, source }
    }

    /// Stable code consumed by the UI and by status files.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "io_error",
            Self::AccessDenied { .. } => "permission_denied",
            Self::EmptyImage => "empty_image",
            Self::InvalidImage(_) => "invalid_image",
            Self::ImageTooLarge { .. } => "image_too_large",
            Self::DeviceNotFound => "device_missing",
            Self::IneligibleDevice => "ineligible_device",
            Self::SourceOnTarget => "source_on_target",
            Self::UnmountFailed(_) => "unmount_failed",
            Self::VerificationMismatch { .. } => "verification_mismatch",
            Self::SourceChanged => "source_changed",
            Self::Cancelled => "cancelled",
            Self::DeviceTooSmall { .. } => "device_too_small",
            Self::NotWindowsIso(_) => "not_windows_iso",
            Self::MissingWimSplitter { .. } => "missing_wim_splitter",
            Self::IsoTooLarge { .. } => "iso_too_large",
            Self::WimSplitFailed(_) => "wim_split_failed",
            Self::Iso(_) => "iso_error",
            Self::WindowsIso(_) => "windows_iso_error",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::Platform(_) => "platform_error",
        }
    }

    pub fn verification_offset(&self) -> Option<u64> {
        match self {
            Self::VerificationMismatch { offset } => Some(*offset),
            _ => None,
        }
    }
}

pub type Result<T, E = FlashError> = std::result::Result<T, E>;
