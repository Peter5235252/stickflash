//! StickFlash's minimal privileged helper.
//!
//! The unprivileged GPUI app invokes this binary with an opaque device ID, an
//! image path, a status file, and a cancel-flag path. The helper re-enumerates
//! devices, enforces the strict removable-USB policy, writes, verifies, and
//! reports progress through a tiny JSON status file. It contains no UI code
//! and makes no network calls.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use stickflash_core::protocol::{JobState, JobStatus, hex_encode, now_unix_ms};
use stickflash_core::{
    FlashError, FlashPhase, FlashProgress, flash_device, is_process_elevated,
    list_removable_devices, restore_device, write_windows_iso,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXIT_OK: u8 = 0;
const EXIT_ERROR: u8 = 1;
const EXIT_CANCELLED: u8 = 2;
const EXIT_USAGE: u8 = 64;

const HELP: &str = "\
stickflash-helper — minimal privileged helper for StickFlash

USAGE:
    stickflash-helper --list
    stickflash-helper --version
    stickflash-helper --elevated --device <id> --image <path> --status <path> [--cancel <path>]
    stickflash-helper --elevated --windows-iso --device <id> --image <iso> --status <path> [--cancel <path>]
    stickflash-helper --elevated --restore --device <id> --status <path> [--cancel <path>]

The helper only accepts device IDs produced by StickFlash's strict removable-USB
enumeration. Raw device paths and disk numbers are rejected. Status is written
as a JSON snapshot to --status for the unprivileged UI to read; it includes live
throughput, ETA, and phase progress measured from the actual transfer.

EXIT CODES:
    0  success
    1  failure (details in the status file)
    2  cancelled
    64 usage error
";

#[derive(Debug, Default)]
struct FlashArgs {
    elevated: bool,
    restore: bool,
    windows_iso: bool,
    device: Option<String>,
    image: Option<PathBuf>,
    status: Option<PathBuf>,
    cancel: Option<PathBuf>,
}

enum Command {
    Help,
    Version,
    List,
    Flash(FlashArgs),
}

fn parse_args<I: Iterator<Item = OsString>>(mut args: I) -> Result<Command, String> {
    let mut flash = FlashArgs::default();
    let mut saw_any = false;
    let mut list = false;
    let mut version = false;
    let mut help = false;

    while let Some(arg) = args.next() {
        saw_any = true;
        let flag = arg.to_string_lossy().into_owned();
        match flag.as_str() {
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--list" => list = true,
            "--elevated" => flash.elevated = true,
            "--restore" => flash.restore = true,
            "--windows-iso" => flash.windows_iso = true,
            "--device" => {
                let value = args.next().ok_or("--device requires a value")?;
                flash.device = Some(
                    value
                        .into_string()
                        .map_err(|_| "--device must be valid UTF-8".to_string())?,
                );
            }
            "--image" => {
                flash.image = Some(PathBuf::from(args.next().ok_or("--image requires a path")?))
            }
            "--status" => {
                flash.status = Some(PathBuf::from(
                    args.next().ok_or("--status requires a path")?,
                ))
            }
            "--cancel" => {
                flash.cancel = Some(PathBuf::from(
                    args.next().ok_or("--cancel requires a path")?,
                ))
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if !saw_any || help {
        return Ok(Command::Help);
    }
    if version {
        return Ok(Command::Version);
    }
    if list {
        return Ok(Command::List);
    }
    if flash.restore && flash.windows_iso {
        return Err("--restore and --windows-iso cannot be combined".into());
    }
    if flash.restore && flash.image.is_some() {
        return Err("--restore does not take --image".into());
    }
    if flash.device.is_none() || flash.status.is_none() {
        return Err("write mode requires --device and --status".into());
    }
    if !flash.restore && flash.image.is_none() {
        return Err("flashing an image requires --image".into());
    }
    Ok(Command::Flash(flash))
}

/// Writes complete JSON snapshots atomically (temp file + replace) and
/// throttles high-frequency progress updates.
struct Reporter {
    path: PathBuf,
    started: Instant,
    total_bytes: u64,
    last_write: Instant,
    last_state: Option<JobState>,
    last_done: u64,
    phase_state: Option<JobState>,
    phase_started: Instant,
}

fn is_measured_phase(state: JobState) -> bool {
    matches!(
        state,
        JobState::Preparing | JobState::Writing | JobState::Verifying
    )
}

impl Reporter {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            started: Instant::now(),
            total_bytes: 0,
            last_write: Instant::now() - Duration::from_secs(1),
            last_state: None,
            last_done: 0,
            phase_state: None,
            phase_started: Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn publish(&mut self, mut status: JobStatus, force: bool) {
        let elapsed = self.elapsed_ms();
        status.elapsed_ms = elapsed;
        status.updated_at_ms = now_unix_ms();
        if status.total_bytes > 0 {
            self.total_bytes = status.total_bytes;
        } else if status.total_bytes == 0 && self.total_bytes > 0 {
            status.total_bytes = self.total_bytes;
        }

        // Live hardware telemetry: throughput and ETA are measured from the
        // helper's actual phase clock and byte counter, not estimated from the
        // nominal USB link speed.
        if is_measured_phase(status.state) {
            if self.phase_state != Some(status.state) {
                self.phase_state = Some(status.state);
                self.phase_started = Instant::now();
            }
            let phase_seconds = self.phase_started.elapsed().as_secs_f64();
            if phase_seconds >= 0.02 && status.done_bytes > 0 {
                let speed = (status.done_bytes as f64 / phase_seconds).max(0.0);
                status.bytes_per_second = speed.min(u64::MAX as f64) as u64;
                let remaining = status.total_bytes.saturating_sub(status.done_bytes);
                status.eta_ms = if speed > 0.5 && remaining > 0 && status.total_bytes > 0 {
                    ((remaining as f64 / speed) * 1000.0).min(u64::MAX as f64) as u64
                } else {
                    0
                };
            }
        } else {
            self.phase_state = None;
            status.bytes_per_second = 0;
            status.eta_ms = 0;
        }

        if !force {
            let terminal = status.state.is_terminal();
            let changed_phase = self.last_state != Some(status.state);
            let time_due = self.last_write.elapsed() >= Duration::from_millis(80);
            let finished_chunk =
                status.done_bytes == status.total_bytes && status.done_bytes != self.last_done;
            if !terminal && !changed_phase && !time_due && !finished_chunk {
                return;
            }
        }

        self.last_state = Some(status.state);
        self.last_done = status.done_bytes;
        self.last_write = Instant::now();

        let Ok(json) = serde_json::to_vec(&status) else {
            return;
        };
        let tmp = self.path.with_extension("tmp");
        let written = fs::write(&tmp, &json).and_then(|_| fs::rename(&tmp, &self.path));
        if written.is_err() {
            // Fallback for filesystems where replace-by-rename is restricted.
            let _ = fs::write(&self.path, &json);
        }
    }

    fn finish_error(&mut self, error: &FlashError) {
        let status = JobStatus::failed(error, self.elapsed_ms(), self.total_bytes);
        self.publish(status, true);
    }
}

fn cancel_requested(path: Option<&Path>) -> bool {
    path.is_some_and(|p| p.exists())
}

enum Task {
    RawImage,
    WindowsIso,
    RestoreDrive,
}

struct Success {
    bytes: u64,
    source_blake3: Option<String>,
    verified_blake3: Option<String>,
    message: String,
}

fn run_flash(args: FlashArgs) -> u8 {
    let status_path = args.status.expect("validated by parse_args");
    if let Err(error) = validate_job_folder(&status_path, args.cancel.as_deref()) {
        eprintln!("stickflash-helper: {error}");
        return EXIT_USAGE;
    }
    let device = args.device.expect("validated by parse_args");
    let task = if args.restore {
        Task::RestoreDrive
    } else if args.windows_iso {
        Task::WindowsIso
    } else {
        Task::RawImage
    };
    let mut reporter = Reporter::new(status_path);
    reporter.total_bytes = if task_uses_image(&task) {
        args.image
            .as_ref()
            .and_then(|image| fs::metadata(image).ok())
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
            .unwrap_or(0)
    } else {
        0
    };

    let initial = JobStatus::starting(reporter.total_bytes);
    reporter.publish(initial, true);

    if !args.elevated {
        reporter.finish_error(&FlashError::AccessDenied {
            context: "starting the privileged helper without --elevated".into(),
        });
        return EXIT_ERROR;
    }
    if !is_process_elevated() {
        reporter.finish_error(&FlashError::AccessDenied {
            context: "opening a raw USB device".into(),
        });
        return EXIT_ERROR;
    }
    if cancel_requested(args.cancel.as_deref()) {
        reporter.finish_error(&FlashError::Cancelled);
        return EXIT_CANCELLED;
    }

    let cancel_path = args.cancel.clone();
    let mut progress = |update: FlashProgress| {
        let state = match update.phase {
            FlashPhase::Preparing => JobState::Preparing,
            FlashPhase::Writing => JobState::Writing,
            FlashPhase::Verifying => JobState::Verifying,
        };
        let status = JobStatus {
            state,
            done_bytes: update.done_bytes,
            total_bytes: update.total_bytes,
            elapsed_ms: 0,
            message: None,
            error_code: None,
            error_offset: None,
            source_blake3: None,
            verified_blake3: None,
            bytes_per_second: 0,
            eta_ms: 0,
            updated_at_ms: 0,
        };
        reporter.publish(status, false);
    };
    let is_cancelled = || cancel_requested(cancel_path.as_deref());

    let result: Result<Success, FlashError> = match task {
        Task::RawImage => {
            let image = args.image.expect("validated by parse_args");
            flash_device(&device, &image, &mut progress, &is_cancelled).map(|outcome| Success {
                bytes: outcome.bytes_written,
                source_blake3: Some(hex_encode(&outcome.source_blake3)),
                verified_blake3: Some(hex_encode(&outcome.verified_blake3)),
                message: "Every byte was written and read back identically.".into(),
            })
        }
        Task::WindowsIso => {
            let image = args.image.expect("validated by parse_args");
            write_windows_iso(&device, &image, &mut progress, &is_cancelled).map(|outcome| Success {
                bytes: outcome.content_bytes + outcome.metadata_bytes,
                source_blake3: Some(hex_encode(&outcome.source_blake3)),
                verified_blake3: Some(hex_encode(&outcome.verified_blake3)),
                message: format!(
                    "The Windows installer ({} files, {} install image) was written to FAT32 and every byte was read back identically.",
                    outcome.info.file_count,
                    outcome.info.install_kind.to_ascii_uppercase()
                ),
            })
        }
        Task::RestoreDrive => restore_device(&device, &mut progress, &is_cancelled).map(|outcome| Success {
            bytes: outcome.metadata_bytes_written,
            source_blake3: None,
            verified_blake3: None,
            message: "The drive was rebuilt with a clean MBR + FAT32 filesystem. Every metadata byte was read back identically.".into(),
        }),
    };

    match result {
        Ok(outcome) => {
            let status = JobStatus {
                state: JobState::Success,
                done_bytes: outcome.bytes,
                total_bytes: outcome.bytes,
                elapsed_ms: 0,
                message: Some(outcome.message),
                error_code: None,
                error_offset: None,
                source_blake3: outcome.source_blake3,
                verified_blake3: outcome.verified_blake3,
                bytes_per_second: 0,
                eta_ms: 0,
                updated_at_ms: 0,
            };
            reporter.publish(status, true);
            EXIT_OK
        }
        Err(error) => {
            reporter.finish_error(&error);
            eprintln!("stickflash-helper: {error}");
            if matches!(error, FlashError::Cancelled) {
                EXIT_CANCELLED
            } else {
                EXIT_ERROR
            }
        }
    }
}

fn task_uses_image(task: &Task) -> bool {
    !matches!(task, Task::RestoreDrive)
}

/// The elevated helper writes only into a private job folder created by the UI
/// under the OS temp directory. Reject arbitrary output paths so the helper
/// cannot be pointed at a system or user file to overwrite it with status JSON.
fn validate_job_folder(status: &Path, cancel: Option<&Path>) -> Result<(), String> {
    if status.file_name().and_then(|name| name.to_str()) != Some("status.json") {
        return Err("--status must name a status.json file".into());
    }
    let parent = status
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or("--status has no parent folder")?;
    let canonical_parent =
        fs::canonicalize(parent).map_err(|e| format!("--status folder is not accessible: {e}"))?;
    let canonical_temp = fs::canonicalize(env::temp_dir())
        .map_err(|e| format!("temp folder is not accessible: {e}"))?;
    if canonical_parent == canonical_temp || !canonical_parent.starts_with(&canonical_temp) {
        return Err(
            "--status must be inside a private job folder under the system temp directory".into(),
        );
    }
    if let Some(cancel) = cancel {
        if cancel.file_name().and_then(|name| name.to_str()) != Some("cancel") {
            return Err("--cancel must name a 'cancel' file in the job folder".into());
        }
        let cancel_parent = cancel
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .ok_or("--cancel folder is not accessible")?;
        if cancel_parent != canonical_parent {
            return Err("--cancel must be in the same job folder as --status".into());
        }
    }
    Ok(())
}

fn run_list() -> u8 {
    match list_removable_devices() {
        Ok(devices) => match serde_json::to_string_pretty(&devices) {
            Ok(json) => {
                println!("{json}");
                EXIT_OK
            }
            Err(error) => {
                eprintln!("stickflash-helper: could not encode device list: {error}");
                EXIT_ERROR
            }
        },
        Err(error) => {
            eprintln!("stickflash-helper: {error}");
            EXIT_ERROR
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let command = match parse_args(args.into_iter()) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("stickflash-helper: {error}\n\n{HELP}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let code = match command {
        Command::Help => {
            print!("{HELP}");
            EXIT_OK
        }
        Command::Version => {
            println!("stickflash-helper {VERSION}");
            EXIT_OK
        }
        Command::List => run_list(),
        Command::Flash(args) => run_flash(args),
    };
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_and_help() {
        assert!(matches!(
            parse_args([OsString::from("--list")].into_iter()),
            Ok(Command::List)
        ));
        assert!(matches!(parse_args(std::iter::empty()), Ok(Command::Help)));
        assert!(matches!(
            parse_args([OsString::from("--help")].into_iter()),
            Ok(Command::Help)
        ));
    }

    #[test]
    fn parses_flash_arguments() {
        let args = [
            "--elevated",
            "--device",
            "win:4:ABC:1000",
            "--image",
            "C:\\images\\test.img",
            "--status",
            "C:\\temp\\status.json",
            "--cancel",
            "C:\\temp\\cancel",
        ]
        .into_iter()
        .map(OsString::from);
        let Ok(Command::Flash(flash)) = parse_args(args) else {
            panic!("expected flash command");
        };
        assert!(flash.elevated);
        assert_eq!(flash.device.as_deref(), Some("win:4:ABC:1000"));
        assert_eq!(flash.image.unwrap(), PathBuf::from("C:\\images\\test.img"));
        assert_eq!(
            flash.status.unwrap(),
            PathBuf::from("C:\\temp\\status.json")
        );
        assert_eq!(flash.cancel.unwrap(), PathBuf::from("C:\\temp\\cancel"));
    }

    fn args(items: &[&str]) -> impl Iterator<Item = OsString> + use<> {
        items
            .iter()
            .map(|item| OsString::from(*item))
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_restore_and_windows_iso_modes() {
        let Ok(Command::Flash(restore)) = parse_args(args(&[
            "--elevated",
            "--restore",
            "--device",
            "linux:sdb:ABC:1000",
            "--status",
            "/tmp/status.json",
        ])) else {
            panic!("expected restore command");
        };
        assert!(restore.restore && restore.elevated && !restore.windows_iso);
        assert!(restore.image.is_none());

        let Ok(Command::Flash(iso)) = parse_args(args(&[
            "--elevated",
            "--windows-iso",
            "--device",
            "macos:disk4:ABC:1000",
            "--image",
            "/tmp/Win11.iso",
            "--status",
            "/tmp/status.json",
        ])) else {
            panic!("expected windows ISO command");
        };
        assert!(iso.windows_iso && !iso.restore);
        assert_eq!(iso.image.unwrap(), PathBuf::from("/tmp/Win11.iso"));

        // Invalid combinations must be refused before any work starts.
        assert!(
            parse_args(args(&[
                "--elevated",
                "--restore",
                "--windows-iso",
                "--device",
                "x",
                "--status",
                "y"
            ]))
            .is_err()
        );
        assert!(
            parse_args(args(&[
                "--elevated",
                "--restore",
                "--image",
                "y",
                "--device",
                "x",
                "--status",
                "z"
            ]))
            .is_err()
        );
        assert!(
            parse_args(args(&[
                "--elevated",
                "--windows-iso",
                "--device",
                "x",
                "--status",
                "z"
            ]))
            .is_err()
        );
        assert!(parse_args(args(&["--elevated", "--device", "x", "--status", "z"])).is_err());
    }

    #[test]
    fn only_writes_status_inside_a_temp_job_folder() {
        let base = env::temp_dir().join(format!(
            "stickflash-helper-path-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let job = base.join("job");
        let other = base.join("other");
        fs::create_dir_all(&job).unwrap();
        fs::create_dir_all(&other).unwrap();
        let status = job.join("status.json");
        let cancel = job.join("cancel");
        assert!(validate_job_folder(&status, Some(&cancel)).is_ok());
        // A cancel flag in a different folder could let the UI cancel someone else's job.
        assert!(validate_job_folder(&status, Some(&other.join("cancel"))).is_err());
        // Arbitrary file names and folders outside temp are rejected.
        assert!(validate_job_folder(&job.join("important.json"), Some(&cancel)).is_err());
        assert!(validate_job_folder(Path::new("status.json"), None).is_err());
        let outside = env::current_exe().unwrap();
        assert!(validate_job_folder(&outside, None).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_unknown_or_incomplete_arguments() {
        assert!(parse_args([OsString::from("--bogus")].into_iter()).is_err());
        assert!(parse_args([OsString::from("--elevated")].into_iter()).is_err());
        assert!(parse_args([OsString::from("--device")].into_iter()).is_err());
        assert!(
            parse_args(
                [
                    OsString::from("--device"),
                    OsString::from("x"),
                    OsString::from("--image"),
                    OsString::from("y"),
                    OsString::from("--status")
                ]
                .into_iter()
            )
            .is_err()
        );
    }
}
