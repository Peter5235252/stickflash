use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{Context, FocusHandle, KeyDownEvent, Window};
use stickflash_core::hash::{
    ExpectedDigest, FileDigests, LoadedSidecar, hash_file, load_sidecars, parse_manual_expected,
};
use stickflash_core::model::{RemovableDevice, format_bytes};
use stickflash_core::protocol::{JobState, JobStatus};
use stickflash_core::{FlashError, WindowsIsoInfo, find_wim_splitter, probe_windows_iso};

use crate::elevation::{self, ElevatedTask, ElevationError};

/// The two top-level workflows in the setup screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupMode {
    Flash,
    Restore,
}

/// What an active or finished job was asked to do.
#[derive(Clone, Debug)]
pub(crate) enum JobKind {
    RawFlash,
    WindowsIso,
    Restore,
}

impl JobKind {
    pub(crate) fn is_restore(&self) -> bool {
        matches!(self, Self::Restore)
    }

    pub(crate) fn is_windows_iso(&self) -> bool {
        matches!(self, Self::WindowsIso)
    }
}

pub(crate) enum ScanState {
    Scanning { done: u64, total: u64 },
    Ready(FileDigests),
    Failed(String),
}

pub(crate) struct ScanOutcome {
    pub digests: FileDigests,
    pub sidecars: Result<Vec<LoadedSidecar>, String>,
    pub windows_iso: Option<WindowsIsoInfo>,
    pub iso_probe_error: Option<String>,
    pub wim_splitter_available: bool,
}

pub(crate) struct ImageSelection {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub scan_id: u64,
    pub scan: ScanState,
    pub sidecars: Result<Vec<LoadedSidecar>, String>,
    pub windows_iso: Option<WindowsIsoInfo>,
    pub iso_probe_error: Option<String>,
    pub wim_splitter_available: bool,
}

pub(crate) enum AppEvent {
    Devices(Result<Vec<RemovableDevice>, String>),
    ImagePicked(Option<PathBuf>),
    ScanProgress {
        scan_id: u64,
        done: u64,
        total: u64,
    },
    ScanFinished {
        scan_id: u64,
        result: Result<ScanOutcome, String>,
    },
    ElevationDone {
        job_id: u64,
        result: Result<i32, ElevationError>,
    },
}

pub(crate) struct ActiveJob {
    pub id: u64,
    pub kind: JobKind,
    pub device: RemovableDevice,
    pub display_name: String,
    pub image_path: Option<PathBuf>,
    pub image_size: u64,
    pub scanned_blake3: Option<String>,
    pub expected: Vec<(String, ExpectedDigest)>,
    pub temp_dir: PathBuf,
    pub status_path: PathBuf,
    pub cancel_path: PathBuf,
    pub started: Instant,
    pub last_poll: Instant,
    pub status: Option<JobStatus>,
    pub cancel_requested: bool,
    pub close_notice: bool,
    pub speed_samples: Vec<u64>,
}

/// Everything needed to launch or report a failed job, grouped so call sites
/// stay small and audit-friendly.
struct JobSpec {
    kind: JobKind,
    device: RemovableDevice,
    display_name: String,
    image_path: Option<PathBuf>,
    image_size: u64,
    scanned_blake3: Option<String>,
    expected: Vec<(String, ExpectedDigest)>,
}

pub(crate) struct FinishedJob {
    pub kind: JobKind,
    pub device: RemovableDevice,
    pub display_name: String,
    pub image_path: Option<PathBuf>,
    pub image_size: u64,
    pub final_status: JobStatus,
    pub expected: Vec<(String, ExpectedDigest)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpectedRowState {
    Unknown,
    Match,
    Mismatch,
    Error,
}

pub(crate) struct ExpectedRow {
    pub label: String,
    pub detail: String,
    pub state: ExpectedRowState,
}

pub(crate) struct ExpectedSummary {
    pub rows: Vec<ExpectedRow>,
    pub has_issues: bool,
    pub snapshots: Vec<(String, ExpectedDigest)>,
}

pub(crate) struct StickFlashApp {
    pub mode: SetupMode,
    pub devices: Vec<RemovableDevice>,
    pub devices_loading: bool,
    pub devices_error: Option<String>,
    pub selected_device: Option<String>,
    pub image: Option<ImageSelection>,
    pub choosing_image: bool,
    pub expected_input: String,
    pub hash_focus: FocusHandle,
    pub confirm_open: bool,
    pub confirm_checked: bool,
    pub job: Option<ActiveJob>,
    pub outcome: Option<FinishedJob>,
    events_tx: Sender<AppEvent>,
    events_rx: Arc<Mutex<Receiver<AppEvent>>>,
    scan_cancel: Option<Arc<AtomicBool>>,
    next_scan_id: u64,
    next_job_id: u64,
    pub devices_in_flight: bool,
    last_devices_refresh: Instant,
}

fn read_status(path: &Path) -> Option<JobStatus> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 64 MiB is the smallest capacity the FAT32 formatter accepts.
pub(crate) const MIN_RESTORE_BYTES: u64 = 64 * 1024 * 1024;
/// Extra space required on top of the Windows ISO's files for FAT32 structures.
pub(crate) const WINDOWS_ISO_OVERHEAD_ESTIMATE: u64 = 64 * 1024 * 1024;

impl StickFlashApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (events_tx, events_rx) = mpsc::channel();
        let events_rx = Arc::new(Mutex::new(events_rx));
        let mut app = Self {
            mode: SetupMode::Flash,
            devices: Vec::new(),
            devices_loading: true,
            devices_error: None,
            selected_device: None,
            image: None,
            choosing_image: false,
            expected_input: String::new(),
            hash_focus: cx.focus_handle(),
            confirm_open: false,
            confirm_checked: false,
            job: None,
            outcome: None,
            events_tx,
            events_rx,
            scan_cancel: None,
            next_scan_id: 1,
            next_job_id: 1,
            devices_in_flight: false,
            last_devices_refresh: Instant::now() - Duration::from_secs(10),
        };
        app.start_event_loop(cx);
        app.request_device_refresh();

        // The write happens in a separate elevated helper. Closing the UI while
        // it runs would hide progress and leave the drive in an unknown state,
        // so the window stays open until the job finishes or is cancelled.
        let entity = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_window, cx| {
            let mut allow = true;
            let _ = entity.update(cx, |app, cx| {
                if let Some(job) = app.job.as_mut() {
                    job.close_notice = true;
                    allow = false;
                    cx.notify();
                }
            });
            allow
        });
        app
    }

    fn start_event_loop(&mut self, cx: &mut Context<Self>) {
        let rx = self.events_rx.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                let events: Vec<AppEvent> = {
                    let guard = match rx.lock() {
                        Ok(guard) => guard,
                        Err(_) => break,
                    };
                    guard.try_iter().collect()
                };
                if this
                    .update(cx, |app, cx| {
                        app.tick(events, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn tick(&mut self, events: Vec<AppEvent>, cx: &mut Context<Self>) {
        let mut changed = false;
        for event in events {
            changed |= self.handle_event(event, cx);
        }

        // Poll the helper's status file while a flash is active.
        if self.job.is_some() {
            let due = self
                .job
                .as_ref()
                .is_some_and(|job| job.last_poll.elapsed() >= Duration::from_millis(65));
            if due {
                if let Some(job) = self.job.as_mut() {
                    job.last_poll = Instant::now();
                }
                let status = self
                    .job
                    .as_ref()
                    .and_then(|job| read_status(&job.status_path));
                if let Some(status) = status {
                    changed |= self.apply_status(status);
                }
            }
        }

        // In the setup view, quietly re-scan for USB drives every 2 seconds.
        if self.job.is_none()
            && self.outcome.is_none()
            && !self.devices_in_flight
            && self.last_devices_refresh.elapsed() >= Duration::from_millis(2000)
        {
            self.request_device_refresh();
        }

        if changed {
            cx.notify();
        }
    }

    fn handle_event(&mut self, event: AppEvent, cx: &mut Context<Self>) -> bool {
        match event {
            AppEvent::Devices(result) => {
                self.devices_in_flight = false;
                if self.job.is_some() {
                    // A scan started just before flashing is stale now.
                    return false;
                }
                match result {
                    Ok(devices) => {
                        self.devices_loading = false;
                        self.devices_error = None;
                        if let Some(selected) = self.selected_device.clone() {
                            let still_present = devices.iter().any(|device| device.id == selected);
                            if !still_present {
                                self.selected_device = None;
                                self.confirm_open = false;
                                self.confirm_checked = false;
                            }
                        }
                        self.devices = devices;
                        true
                    }
                    Err(error) => {
                        self.devices_loading = false;
                        self.devices_error = Some(error);
                        true
                    }
                }
            }
            AppEvent::ImagePicked(picked) => {
                self.choosing_image = false;
                if self.job.is_none()
                    && self.outcome.is_none()
                    && let Some(path) = picked
                {
                    self.set_image(path);
                }
                true
            }
            AppEvent::ScanProgress {
                scan_id,
                done,
                total,
            } => {
                let Some(image) = self.image.as_mut() else {
                    return false;
                };
                if image.scan_id != scan_id {
                    return false;
                }
                if let ScanState::Scanning {
                    done: old_done,
                    total: old_total,
                } = &mut image.scan
                {
                    if *old_total == 0 && total > 0 {
                        *old_total = total;
                    }
                    if done > *old_done {
                        *old_done = done;
                        return true;
                    }
                }
                false
            }
            AppEvent::ScanFinished { scan_id, result } => {
                let Some(image) = self.image.as_mut() else {
                    return false;
                };
                if image.scan_id != scan_id {
                    return false;
                }
                match result {
                    Ok(outcome) => {
                        image.size_bytes = outcome.digests.size_bytes;
                        image.scan = ScanState::Ready(outcome.digests);
                        image.sidecars = outcome.sidecars;
                        image.windows_iso = outcome.windows_iso;
                        image.iso_probe_error = outcome.iso_probe_error;
                        image.wim_splitter_available = outcome.wim_splitter_available;
                    }
                    Err(error) => {
                        image.scan = ScanState::Failed(error);
                    }
                }
                true
            }
            AppEvent::ElevationDone { job_id, result } => {
                if self.job.as_ref().is_none_or(|job| job.id != job_id) {
                    return false;
                }
                // The helper writes a terminal status even when it exits non-zero.
                // Always prefer that richer record if it is already on disk.
                let status = self
                    .job
                    .as_ref()
                    .and_then(|job| read_status(&job.status_path));
                if let Some(status) = status
                    && status.state.is_terminal()
                {
                    return self.apply_status(status);
                }
                let elapsed_ms = self
                    .job
                    .as_ref()
                    .map(|job| job.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
                    .unwrap_or(0);
                match result {
                    Err(ElevationError::Cancelled) => {
                        self.finish_with_synthetic_error(
                            "elevation_cancelled",
                            "Administrator approval was cancelled. Nothing was written to the drive.",
                            elapsed_ms,
                        );
                    }
                    Err(ElevationError::Failed(message)) => {
                        self.finish_with_synthetic_error("elevation_failed", &message, elapsed_ms);
                    }
                    Ok(code) => {
                        let message = format!(
                            "The helper exited unexpectedly (exit code {code}) without reporting a result. The state of the drive is unknown; run the operation again to be safe."
                        );
                        self.finish_with_synthetic_error("helper_exited", &message, elapsed_ms);
                    }
                }
                let _ = cx;
                true
            }
        }
    }

    fn apply_status(&mut self, status: JobStatus) -> bool {
        let Some(job) = self.job.as_mut() else {
            return false;
        };
        let terminal = status.state.is_terminal();
        let previous_stamp = job.status.as_ref().map(|old| old.updated_at_ms);
        let is_new_sample = previous_stamp != Some(status.updated_at_ms);
        if is_new_sample && status.bytes_per_second > 0 && !terminal {
            job.speed_samples.push(status.bytes_per_second);
            if job.speed_samples.len() > 48 {
                let excess = job.speed_samples.len() - 48;
                job.speed_samples.drain(..excess);
            }
        }
        job.status = Some(status.clone());
        if terminal {
            self.finish_job(status);
        }
        true
    }

    fn finish_with_synthetic_error(&mut self, code: &str, message: &str, elapsed_ms: u64) {
        let Some(job) = self.job.as_ref() else {
            return;
        };
        let cancelled = code == "cancelled";
        let status = JobStatus {
            state: if cancelled {
                JobState::Cancelled
            } else {
                JobState::Failed
            },
            done_bytes: 0,
            total_bytes: job.image_size,
            elapsed_ms,
            message: Some(message.to_string()),
            error_code: Some(code.to_string()),
            error_offset: None,
            source_blake3: None,
            verified_blake3: None,
            bytes_per_second: 0,
            eta_ms: 0,
            updated_at_ms: 0,
        };
        self.finish_job(status);
    }

    fn finish_job(&mut self, mut final_status: JobStatus) {
        let Some(job) = self.job.take() else {
            return;
        };

        if final_status.state == JobState::Success {
            match &job.kind {
                JobKind::RawFlash => {
                    // Guard against the image changing between the pre-flash
                    // hash scan and the write itself. The helper proves the
                    // drive matches what it wrote; this proves what it wrote
                    // matches what the user reviewed.
                    let source = final_status.source_blake3.as_deref();
                    let verified = final_status.verified_blake3.as_deref();
                    if source != job.scanned_blake3.as_deref() {
                        final_status.state = JobState::Failed;
                        final_status.error_code = Some("expected_changed".into());
                        final_status.message = Some(
                            "The image changed after it was scanned, so the flash no longer matches the checksum you reviewed. The drive does not contain the reviewed image. Flash it again using a stable copy of the file."
                                .into(),
                        );
                    } else if source.is_none() || verified != source {
                        final_status.state = JobState::Failed;
                        final_status.error_code = Some("verification_mismatch".into());
                        final_status.message = Some(
                            "The helper did not report matching source and read-back digests. The drive is NOT verified; flash it again or try another drive."
                                .into(),
                        );
                    }
                }
                JobKind::WindowsIso => {
                    let source = final_status.source_blake3.as_deref();
                    let verified = final_status.verified_blake3.as_deref();
                    if source.is_none() || verified != source {
                        final_status.state = JobState::Failed;
                        final_status.error_code = Some("verification_mismatch".into());
                        final_status.message = Some(
                            "The helper did not report matching content and read-back digests for the Windows installer. The drive is NOT verified; run the operation again."
                                .into(),
                        );
                    }
                }
                JobKind::Restore => {
                    // Restore reports success only after every written FAT32
                    // structure was read back inside the core.
                }
            }
        }

        let _ = fs::remove_dir_all(&job.temp_dir);
        self.outcome = Some(FinishedJob {
            kind: job.kind,
            device: job.device,
            display_name: job.display_name,
            image_path: job.image_path,
            image_size: job.image_size,
            final_status,
            expected: job.expected,
        });
    }

    // ------------------------------------------------------------------
    // Device refresh
    // ------------------------------------------------------------------

    pub(crate) fn request_device_refresh(&mut self) {
        if self.devices_in_flight {
            return;
        }
        self.devices_in_flight = true;
        self.last_devices_refresh = Instant::now();
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            let result =
                stickflash_core::list_removable_devices().map_err(|error| error.to_string());
            let _ = tx.send(AppEvent::Devices(result));
        });
    }

    pub(crate) fn refresh_clicked(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_device_refresh();
        cx.notify();
    }

    // ------------------------------------------------------------------
    // Mode and image selection
    // ------------------------------------------------------------------

    pub(crate) fn set_mode(&mut self, mode: SetupMode, cx: &mut Context<Self>) {
        if self.job.is_some() || self.outcome.is_some() || self.mode == mode {
            return;
        }
        self.mode = mode;
        self.confirm_open = false;
        self.confirm_checked = false;
        cx.notify();
    }

    pub(crate) fn choose_flash_mode(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_mode(SetupMode::Flash, cx);
    }

    pub(crate) fn choose_restore_mode(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_mode(SetupMode::Restore, cx);
    }

    pub(crate) fn choose_image(
        &mut self,
        _: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_image {
            return;
        }
        self.choosing_image = true;

        // Never run a native file dialog inside a GPUI click listener: its
        // nested message loop re-enters GPUI while the App is still borrowed
        // and panics. `AsyncFileDialog` runs the dialog off the UI thread on
        // Windows/Linux and as a non-blocking sheet on macOS; the result comes
        // back through the event channel on a later tick.
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Choose a disk image or Windows ISO")
            .add_filter("Disk images and ISOs", &["img", "iso", "raw", "bin", "dd"])
            .add_filter("All files", &["*"])
            .set_parent(window);
        let tx = self.events_tx.clone();
        cx.spawn(async move |_this, _cx| {
            let picked = dialog
                .pick_file()
                .await
                .map(|handle| handle.path().to_path_buf());
            let _ = tx.send(AppEvent::ImagePicked(picked));
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn clear_image(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(flag) = self.scan_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.image = None;
        self.expected_input.clear();
        self.confirm_open = false;
        self.confirm_checked = false;
        cx.notify();
    }

    fn failed_image_selection(&mut self, path: PathBuf, name: String, scan_id: u64, error: String) {
        self.image = Some(ImageSelection {
            path,
            name,
            size_bytes: 0,
            scan_id,
            scan: ScanState::Failed(error),
            sidecars: Ok(Vec::new()),
            windows_iso: None,
            iso_probe_error: None,
            wim_splitter_available: false,
        });
    }

    fn set_image(&mut self, path: PathBuf) {
        if let Some(flag) = self.scan_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.expected_input.clear();
        self.confirm_open = false;
        self.confirm_checked = false;
        // Choosing a new image starts in the Flash workflow.
        self.mode = SetupMode::Flash;

        let scan_id = self.next_scan_id;
        self.next_scan_id += 1;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".to_string());

        let metadata = fs::metadata(&path);
        let (size_bytes, size_error) = match &metadata {
            Ok(meta) if meta.is_file() => (meta.len(), None),
            Ok(_) => (
                0,
                Some("The selected path is not a regular file.".to_string()),
            ),
            Err(error) => (0, Some(format!("Could not read the image: {error}"))),
        };
        if let Some(error) = size_error {
            self.failed_image_selection(path, name, scan_id, error);
            return;
        }
        if size_bytes == 0 {
            self.failed_image_selection(path, name, scan_id, "The image is empty.".to_string());
            return;
        }

        self.image = Some(ImageSelection {
            path: path.clone(),
            name,
            size_bytes,
            scan_id,
            scan: ScanState::Scanning {
                done: 0,
                total: size_bytes,
            },
            sidecars: Ok(Vec::new()),
            windows_iso: None,
            iso_probe_error: None,
            wim_splitter_available: true,
        });

        let cancel = Arc::new(AtomicBool::new(false));
        self.scan_cancel = Some(cancel.clone());
        let tx = self.events_tx.clone();
        let scan_path = path.clone();
        std::thread::spawn(move || {
            let mut last_sent = Instant::now() - Duration::from_millis(200);
            let progress_tx = tx.clone();
            let mut progress = |done: u64, total: u64| {
                if last_sent.elapsed() >= Duration::from_millis(60) || done == total {
                    last_sent = Instant::now();
                    let _ = progress_tx.send(AppEvent::ScanProgress {
                        scan_id,
                        done,
                        total,
                    });
                }
            };
            let result = hash_file(&scan_path, &mut progress, &|| {
                cancel.load(Ordering::Relaxed)
            });
            let event = match result {
                Ok(digests) => {
                    let sidecars = load_sidecars(&scan_path);
                    let (windows_iso, iso_probe_error) = match probe_windows_iso(&scan_path) {
                        Ok(info) => (info, None),
                        Err(error) => (None, Some(error)),
                    };
                    let wim_splitter_available = find_wim_splitter().is_some();
                    AppEvent::ScanFinished {
                        scan_id,
                        result: Ok(ScanOutcome {
                            digests,
                            sidecars,
                            windows_iso,
                            iso_probe_error,
                            wim_splitter_available,
                        }),
                    }
                }
                Err(FlashError::Cancelled) => return,
                Err(error) => AppEvent::ScanFinished {
                    scan_id,
                    result: Err(error.to_string()),
                },
            };
            let _ = tx.send(event);
        });
    }

    // ------------------------------------------------------------------
    // Manual expected hash input
    // ------------------------------------------------------------------

    pub(crate) fn focus_hash_input(
        &mut self,
        _: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.hash_focus, cx);
        cx.notify();
    }

    pub(crate) fn on_hash_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        let command = keystroke.modifiers.control || keystroke.modifiers.platform;

        if command && keystroke.key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let cleaned: String = text
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii_hexdigit() || *c == ':')
                    .map(|c| c.to_ascii_lowercase())
                    .take(80)
                    .collect();
                if !cleaned.is_empty() {
                    self.expected_input = cleaned;
                    self.confirm_checked = false;
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if command || keystroke.modifiers.alt {
            return;
        }

        match keystroke.key.as_str() {
            "backspace" => {
                if self.expected_input.pop().is_some() {
                    self.confirm_checked = false;
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "escape" | "enter" => {
                window.blur(cx);
                cx.notify();
            }
            _ => {
                if let Some(text) = &keystroke.key_char {
                    let mut changed = false;
                    for ch in text.chars() {
                        if (ch.is_ascii_hexdigit() || ch == ':') && self.expected_input.len() < 80 {
                            self.expected_input.push(ch.to_ascii_lowercase());
                            changed = true;
                        }
                    }
                    if changed {
                        self.confirm_checked = false;
                        cx.notify();
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Device selection, confirmation modal, and starting jobs
    // ------------------------------------------------------------------

    pub(crate) fn select_device(&mut self, id: String, cx: &mut Context<Self>) {
        if self.job.is_some() || self.outcome.is_some() {
            return;
        }
        if self.selected_device.as_deref() == Some(id.as_str()) {
            return;
        }
        self.selected_device = Some(id);
        self.confirm_open = false;
        self.confirm_checked = false;
        cx.notify();
    }

    pub(crate) fn open_confirm(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.can_start() {
            self.confirm_open = true;
            self.confirm_checked = false;
            cx.notify();
        }
    }

    pub(crate) fn close_confirm(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_open = false;
        self.confirm_checked = false;
        cx.notify();
    }

    pub(crate) fn toggle_confirm_check(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm_open {
            self.confirm_checked = !self.confirm_checked;
            cx.notify();
        }
    }

    pub(crate) fn confirm_action(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.confirm_open || !self.confirm_checked || !self.can_start() {
            return;
        }
        match self.mode {
            SetupMode::Flash => self.start_flash_job(cx),
            SetupMode::Restore => self.start_restore_job(cx),
        }
    }

    fn job_failure_outcome(&self, spec: &JobSpec, code: &str, message: &str) -> FinishedJob {
        FinishedJob {
            kind: spec.kind.clone(),
            device: spec.device.clone(),
            display_name: spec.display_name.clone(),
            image_path: spec.image_path.clone(),
            image_size: spec.image_size,
            final_status: JobStatus {
                state: JobState::Failed,
                done_bytes: 0,
                total_bytes: spec.image_size,
                elapsed_ms: 0,
                message: Some(message.to_string()),
                error_code: Some(code.to_string()),
                error_offset: None,
                source_blake3: None,
                verified_blake3: None,
                bytes_per_second: 0,
                eta_ms: 0,
                updated_at_ms: 0,
            },
            expected: spec.expected.clone(),
        }
    }

    fn launch_job(&mut self, spec: JobSpec, cx: &mut Context<Self>) {
        self.confirm_open = false;
        self.confirm_checked = false;

        let helper = match elevation::helper_path() {
            Ok(path) => path,
            Err(message) => {
                self.outcome = Some(self.job_failure_outcome(&spec, "helper_missing", &message));
                cx.notify();
                return;
            }
        };

        let job_id = self.next_job_id;
        self.next_job_id += 1;
        let temp_dir =
            std::env::temp_dir().join(format!("stickflash-job-{job_id}-{}", unix_millis()));
        if let Err(error) = fs::create_dir_all(&temp_dir) {
            let message = format!(
                "Could not create a temporary job folder: {error}. Nothing was written to the drive."
            );
            self.outcome = Some(self.job_failure_outcome(&spec, "temp_dir_failed", &message));
            cx.notify();
            return;
        }
        let status_path = temp_dir.join("status.json");
        let cancel_path = temp_dir.join("cancel");

        let tx = self.events_tx.clone();
        let thread_device = spec.device.id.clone();
        let thread_image = spec.image_path.clone();
        let thread_status = status_path.clone();
        let thread_cancel = cancel_path.clone();
        let thread_kind = spec.kind.clone();
        std::thread::spawn(move || {
            let result = match &thread_kind {
                JobKind::RawFlash => {
                    let image = thread_image.as_deref();
                    match image {
                        Some(image) => elevation::run_elevated(
                            &helper,
                            ElevatedTask::RawImage { image },
                            &thread_device,
                            &thread_status,
                            &thread_cancel,
                        ),
                        None => Err(ElevationError::Failed(
                            "No image path was recorded for this job.".into(),
                        )),
                    }
                }
                JobKind::WindowsIso => {
                    let image = thread_image.as_deref();
                    match image {
                        Some(image) => elevation::run_elevated(
                            &helper,
                            ElevatedTask::WindowsIso { image },
                            &thread_device,
                            &thread_status,
                            &thread_cancel,
                        ),
                        None => Err(ElevationError::Failed(
                            "No ISO path was recorded for this job.".into(),
                        )),
                    }
                }
                JobKind::Restore => elevation::run_elevated(
                    &helper,
                    ElevatedTask::Restore,
                    &thread_device,
                    &thread_status,
                    &thread_cancel,
                ),
            };
            let _ = tx.send(AppEvent::ElevationDone { job_id, result });
        });

        self.outcome = None;
        self.job = Some(ActiveJob {
            id: job_id,
            kind: spec.kind,
            device: spec.device,
            display_name: spec.display_name,
            image_path: spec.image_path,
            image_size: spec.image_size,
            scanned_blake3: spec.scanned_blake3,
            expected: spec.expected,
            temp_dir,
            status_path,
            cancel_path,
            started: Instant::now(),
            last_poll: Instant::now() - Duration::from_secs(1),
            status: None,
            cancel_requested: false,
            close_notice: false,
            speed_samples: Vec::new(),
        });
        cx.notify();
    }

    fn start_flash_job(&mut self, cx: &mut Context<Self>) {
        let Some(device) = self.selected_device().cloned() else {
            return;
        };
        let Some(image) = self.image.as_ref() else {
            return;
        };
        let ScanState::Ready(digests) = &image.scan else {
            return;
        };
        let expected = self.expected_summary().snapshots;
        let kind = match &image.windows_iso {
            Some(_) => JobKind::WindowsIso,
            None => JobKind::RawFlash,
        };
        let image_path = image.path.clone();
        let image_size = image.size_bytes;
        let display_name = image.name.clone();
        let scanned_blake3 = match kind {
            JobKind::RawFlash => Some(digests.blake3_hex()),
            _ => None,
        };
        let spec = JobSpec {
            kind,
            device,
            display_name,
            image_path: Some(image_path),
            image_size,
            scanned_blake3,
            expected,
        };
        self.launch_job(spec, cx);
    }

    fn start_restore_job(&mut self, cx: &mut Context<Self>) {
        let Some(device) = self.selected_device().cloned() else {
            return;
        };
        let spec = JobSpec {
            kind: JobKind::Restore,
            device,
            display_name: "Clean FAT32 volume".to_string(),
            image_path: None,
            image_size: 0,
            scanned_blake3: None,
            expected: Vec::new(),
        };
        self.launch_job(spec, cx);
    }

    pub(crate) fn cancel_job(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.job.as_mut() else {
            return;
        };
        if job.cancel_requested {
            return;
        }
        job.cancel_requested = true;
        job.close_notice = false;
        // Presence of the flag file is the cooperative cancel signal the helper
        // polls between chunks. The helper exits cleanly and reports cancellation.
        let _ = fs::write(&job.cancel_path, b"cancel");
        cx.notify();
    }

    pub(crate) fn reset_to_setup(
        &mut self,
        mode: SetupMode,
        keep_image: bool,
        cx: &mut Context<Self>,
    ) {
        if self.job.is_some() {
            return;
        }
        self.mode = mode;
        self.outcome = None;
        self.selected_device = None;
        self.confirm_open = false;
        self.confirm_checked = false;
        if !keep_image {
            if let Some(flag) = self.scan_cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
            self.image = None;
            self.expected_input.clear();
        }
        self.last_devices_refresh = Instant::now() - Duration::from_secs(10);
        self.request_device_refresh();
        cx.notify();
    }

    fn outcome_followup(&self) -> (SetupMode, bool) {
        match &self.outcome {
            Some(finished) => {
                let success = finished.final_status.state == JobState::Success;
                let mode = if finished.kind.is_restore() {
                    SetupMode::Restore
                } else {
                    SetupMode::Flash
                };
                (mode, !success)
            }
            None => (SetupMode::Flash, false),
        }
    }

    /// Primary action on the outcome screen: start over, clearing the image on success.
    pub(crate) fn start_over_clicked(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mode, keep_image) = self.outcome_followup();
        self.reset_to_setup(mode, keep_image, cx);
    }

    /// Secondary action on a failed job: keep the image (and restore mode) and retry.
    pub(crate) fn retry_clicked(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mode, _) = self.outcome_followup();
        self.reset_to_setup(mode, true, cx);
    }

    /// Secondary action after success: flash the same image again.
    pub(crate) fn same_image_clicked(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_to_setup(SetupMode::Flash, true, cx);
    }

    /// Secondary action after a restore: switch to the Flash workflow.
    pub(crate) fn go_flash_clicked(
        &mut self,
        _: &gpui::ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_to_setup(SetupMode::Flash, true, cx);
    }

    // ------------------------------------------------------------------
    // Derived state
    // ------------------------------------------------------------------

    pub(crate) fn selected_device(&self) -> Option<&RemovableDevice> {
        let id = self.selected_device.as_deref()?;
        self.devices.iter().find(|device| device.id == id)
    }

    pub(crate) fn digests(&self) -> Option<&FileDigests> {
        match &self.image.as_ref()?.scan {
            ScanState::Ready(digests) => Some(digests),
            _ => None,
        }
    }

    pub(crate) fn expected_summary(&self) -> ExpectedSummary {
        let digests = self.digests();
        let mut rows = Vec::new();
        let mut snapshots = Vec::new();

        if let Some(image) = &self.image {
            match &image.sidecars {
                Ok(sidecars) => {
                    for sidecar in sidecars {
                        let state = match digests {
                            Some(digests) if digests.matches(&sidecar.expected) => {
                                ExpectedRowState::Match
                            }
                            Some(_) => ExpectedRowState::Mismatch,
                            None => ExpectedRowState::Unknown,
                        };
                        let file_name = sidecar
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "checksum sidecar".to_string());
                        rows.push(ExpectedRow {
                            label: file_name.clone(),
                            detail: format!(
                                "{} {}",
                                sidecar.expected.algorithm.label(),
                                sidecar.expected.short_hex()
                            ),
                            state,
                        });
                        snapshots.push((file_name, sidecar.expected.clone()));
                    }
                }
                Err(error) => {
                    rows.push(ExpectedRow {
                        label: "Checksum sidecar".to_string(),
                        detail: error.clone(),
                        state: ExpectedRowState::Error,
                    });
                }
            }
        }

        if !self.expected_input.trim().is_empty() {
            match parse_manual_expected(&self.expected_input) {
                Ok(expected) => {
                    let state = match digests {
                        Some(digests) if digests.matches(&expected) => ExpectedRowState::Match,
                        Some(_) => ExpectedRowState::Mismatch,
                        None => ExpectedRowState::Unknown,
                    };
                    rows.push(ExpectedRow {
                        label: "Manual digest".to_string(),
                        detail: format!("{} {}", expected.algorithm.label(), expected.short_hex()),
                        state,
                    });
                    snapshots.push(("Manual digest".to_string(), expected));
                }
                Err(error) => {
                    rows.push(ExpectedRow {
                        label: "Manual digest".to_string(),
                        detail: error,
                        state: ExpectedRowState::Error,
                    });
                }
            }
        }

        let has_issues = rows.iter().any(|row| {
            matches!(
                row.state,
                ExpectedRowState::Mismatch | ExpectedRowState::Error
            )
        });
        ExpectedSummary {
            rows,
            has_issues,
            snapshots,
        }
    }

    /// Explains why the primary action is unavailable. The reason depends on
    /// the active workflow (Flash vs Restore).
    pub(crate) fn blocking_reason(&self) -> Option<String> {
        if self.job.is_some() {
            return Some("Operation in progress.".to_string());
        }

        // Restore workflow needs only a removable USB drive of 64 MiB or more.
        if self.mode == SetupMode::Restore {
            let Some(device) = self.selected_device() else {
                if let Some(error) = &self.devices_error {
                    return Some(format!("Drive scan failed: {error}"));
                }
                return Some("Select a USB drive.".to_string());
            };
            if device.size_bytes < MIN_RESTORE_BYTES {
                return Some("Drive is too small (64 MiB minimum).".to_string());
            }
            return None;
        }

        // Flash workflow: raw image or Windows installer ISO.
        let Some(image) = &self.image else {
            return Some("Choose an image or Windows ISO.".to_string());
        };
        match &image.scan {
            ScanState::Scanning { .. } => return Some("Reading image…".to_string()),
            ScanState::Failed(error) => return Some(format!("Can't use this image: {error}")),
            ScanState::Ready(_) => {}
        }
        if let Some(error) = &image.iso_probe_error {
            return Some(format!("Can't inspect this ISO reliably: {error}"));
        }
        if image.size_bytes == 0 {
            return Some("Image is empty.".to_string());
        }
        if self.expected_summary().has_issues {
            return Some("Fix the checksum problem first.".to_string());
        }
        let Some(device) = self.selected_device() else {
            if let Some(error) = &self.devices_error {
                return Some(format!("Drive scan failed: {error}"));
            }
            return Some("Select a USB drive.".to_string());
        };

        if let Some(info) = &image.windows_iso {
            if let Some(path) = &info.other_oversized_file {
                return Some(format!("{path} is larger than the 4 GiB FAT32 limit."));
            }
            if info.needs_wim_split && !image.wim_splitter_available {
                return Some("install.wim must be split. Install wimlib-imagex.".to_string());
            }
            let required = info
                .content_bytes
                .saturating_add(WINDOWS_ISO_OVERHEAD_ESTIMATE);
            if required > device.size_bytes {
                return Some(format!(
                    "Not enough space: needs about {}, drive has {}.",
                    format_bytes(required),
                    format_bytes(device.size_bytes)
                ));
            }
        } else if image.size_bytes > device.size_bytes {
            return Some("Image is larger than this drive.".to_string());
        }

        if stickflash_core::image_path_is_on_device(&image.path, device) {
            return Some("Move the image off this drive first.".to_string());
        }
        None
    }

    pub(crate) fn can_start(&self) -> bool {
        self.job.is_none() && self.outcome.is_none() && self.blocking_reason().is_none()
    }
}
