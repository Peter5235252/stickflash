use serde::{Deserialize, Serialize};

/// A removable USB drive that passed the strict safety checks.
///
/// This is the only device representation the UI ever sees. Raw paths and disk
/// numbers stay private to the core so a caller cannot ask the helper to write
/// an arbitrary fixed disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovableDevice {
    /// Opaque, freshly resolved identifier. The helper re-enumerates devices
    /// and re-validates every property before writing.
    pub id: String,
    /// Friendly product name, for example "SanDisk Ultra USB 3.0".
    pub name: String,
    /// Total capacity in bytes.
    pub size_bytes: u64,
    /// Human-readable bus description (always a USB transport).
    pub bus: String,
    /// Mount points / drive letters currently exposed by the operating system.
    pub mounts: Vec<String>,
    /// A short, non-secret identifier suffix shown in the review step.
    pub fingerprint: String,
}

impl RemovableDevice {
    pub fn mount_summary(&self) -> String {
        if self.mounts.is_empty() {
            "Not mounted".to_string()
        } else {
            self.mounts.join(" · ")
        }
    }
}

/// Formats a byte count using decimal storage units (as drive vendors do).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Formats a duration in milliseconds for the UI.
pub fn format_duration_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        format!("{}.{}s", seconds, (ms % 1000) / 100)
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_storage_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1000), "1.00 KB");
        assert_eq!(format_bytes(16_000_000_000), "16.0 GB");
        assert_eq!(format_bytes(512_000_000_000), "512 GB");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration_ms(0), "0.0s");
        assert_eq!(format_duration_ms(12_345), "12.3s");
        assert_eq!(format_duration_ms(65_000), "1m 05s");
    }
}
