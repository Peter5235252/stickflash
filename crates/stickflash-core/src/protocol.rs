use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::FlashError;

/// Coarse job state written by the privileged helper and rendered by the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Starting,
    Preparing,
    Writing,
    Verifying,
    Success,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Success | Self::Failed | Self::Cancelled)
    }
}

/// A complete snapshot of the helper's current state.
///
/// The helper rewrites one JSON file containing this struct; the UI polls it.
/// A partial read simply fails to parse and is retried on the next tick.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobStatus {
    pub state: JobState,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
    pub message: Option<String>,
    pub error_code: Option<String>,
    pub error_offset: Option<u64>,
    pub source_blake3: Option<String>,
    pub verified_blake3: Option<String>,
    /// Live throughput of the current phase, in bytes per second.
    #[serde(default)]
    pub bytes_per_second: u64,
    /// Estimated milliseconds remaining in the current phase (0 when unknown).
    #[serde(default)]
    pub eta_ms: u64,
    pub updated_at_ms: u64,
}

impl JobStatus {
    pub fn starting(total_bytes: u64) -> Self {
        Self {
            state: JobState::Starting,
            done_bytes: 0,
            total_bytes,
            elapsed_ms: 0,
            message: None,
            error_code: None,
            error_offset: None,
            source_blake3: None,
            verified_blake3: None,
            bytes_per_second: 0,
            eta_ms: 0,
            updated_at_ms: now_unix_ms(),
        }
    }

    pub fn failed(error: &FlashError, elapsed_ms: u64, total_bytes: u64) -> Self {
        let cancelled = matches!(error, FlashError::Cancelled);
        Self {
            state: if cancelled {
                JobState::Cancelled
            } else {
                JobState::Failed
            },
            done_bytes: 0,
            total_bytes,
            elapsed_ms,
            message: Some(error.to_string()),
            error_code: Some(error.code().to_string()),
            error_offset: error.verification_offset(),
            source_blake3: None,
            verified_blake3: None,
            bytes_per_second: 0,
            eta_ms: 0,
            updated_at_ms: now_unix_ms(),
        }
    }
}

/// Formats a transfer rate using decimal units.
pub fn format_speed(bytes_per_second: u64) -> String {
    if bytes_per_second == 0 {
        return "—".to_string();
    }
    if bytes_per_second >= 1_000_000_000 {
        format!("{:.2} GB/s", bytes_per_second as f64 / 1_000_000_000.0)
    } else if bytes_per_second >= 1_000_000 {
        format!("{:.1} MB/s", bytes_per_second as f64 / 1_000_000.0)
    } else if bytes_per_second >= 1_000 {
        format!("{:.0} KB/s", bytes_per_second as f64 / 1_000.0)
    } else {
        format!("{bytes_per_second} B/s")
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_measured_transfer_rates() {
        assert_eq!(format_speed(0), "—");
        assert_eq!(format_speed(512), "512 B/s");
        assert_eq!(format_speed(12_600), "13 KB/s");
        assert_eq!(format_speed(42_100_000), "42.1 MB/s");
        assert_eq!(format_speed(1_250_000_000), "1.25 GB/s");
    }

    #[test]
    fn serializes_live_telemetry_fields_and_defaults_them_for_old_status_files() {
        let mut status = JobStatus::starting(1000);
        status.state = JobState::Writing;
        status.done_bytes = 250;
        status.bytes_per_second = 42_000_000;
        status.eta_ms = 18;
        let json = serde_json::to_string(&status).unwrap();
        let parsed: JobStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.bytes_per_second, 42_000_000);
        assert_eq!(parsed.eta_ms, 18);

        // Older status snapshots without the telemetry fields still parse.
        let legacy = r#"{"state":"starting","done_bytes":0,"total_bytes":0,"elapsed_ms":0,"message":null,"error_code":null,"error_offset":null,"source_blake3":null,"verified_blake3":null,"updated_at_ms":0}"#;
        let parsed: JobStatus = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.bytes_per_second, 0);
        assert_eq!(parsed.eta_ms, 0);
    }
}
