//! Launches the minimal helper with administrator/root privileges for one flash.
//!
//! The GPUI app itself never requests elevation. On Windows this uses
//! `ShellExecuteExW("runas")`; on Linux `pkexec`; on macOS `osascript` with
//! administrator privileges. The helper reports results through the status file,
//! so no elevated output pipe or shell is trusted.

use std::path::Path;

#[derive(Clone, Debug)]
pub enum ElevationError {
    /// The user dismissed the UAC / polkit / macOS authorization prompt.
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ElevationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "Administrator approval was cancelled."),
            Self::Failed(message) => write!(f, "{message}"),
        }
    }
}

/// Resolves `stickflash-helper` next to the running UI binary (or via
/// `STICKFLASH_HELPER` for development and packaging).
pub fn helper_path() -> Result<std::path::PathBuf, String> {
    if let Some(override_path) = std::env::var_os("STICKFLASH_HELPER") {
        let path = std::path::PathBuf::from(override_path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "STICKFLASH_HELPER points to a file that does not exist: {}",
            path.display()
        ));
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("Could not locate the StickFlash executable: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "Could not locate the StickFlash installation folder.".to_string())?;
    let name = if cfg!(target_os = "windows") {
        "stickflash-helper.exe"
    } else {
        "stickflash-helper"
    };
    let candidate = dir.join(name);
    if candidate.is_file() {
        return Ok(candidate);
    }
    // Packaged Linux installs keep the root-owned helper in libexec so pkexec
    // never elevates a binary from a user-writable directory.
    #[cfg(target_os = "linux")]
    {
        let packaged = Path::new("/usr/libexec/stickflash-helper");
        if packaged.is_file() {
            return Ok(packaged.to_path_buf());
        }
    }
    Err(format!(
        "The helper executable was not found at {}. Build the whole workspace with `cargo build --release` (or install the packaged helper next to StickFlash).",
        candidate.display()
    ))
}

/// What the privileged helper should do for this job.
#[derive(Clone, Copy, Debug)]
pub enum ElevatedTask<'a> {
    RawImage { image: &'a Path },
    WindowsIso { image: &'a Path },
    Restore,
}

/// Blocking: launches the elevated helper and waits for it to exit.
/// Returns the helper's exit code. Always call this from a background thread.
pub fn run_elevated(
    helper: &Path,
    task: ElevatedTask<'_>,
    device_id: &str,
    status: &Path,
    cancel: &Path,
) -> Result<i32, ElevationError> {
    if !helper.is_file() {
        return Err(ElevationError::Failed(format!(
            "The helper executable does not exist at {}.",
            helper.display()
        )));
    }
    imp::run(helper, task, device_id, status, cancel)
}

/// Builds the helper argument list (excluding argv[0]) as OS strings.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn task_arguments(
    task: ElevatedTask<'_>,
    device_id: &str,
    status: &Path,
    cancel: &Path,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let mut args: Vec<OsString> = vec!["--elevated".into()];
    match task {
        ElevatedTask::RawImage { image } => {
            args.push("--device".into());
            args.push(device_id.into());
            args.push("--image".into());
            args.push(image.as_os_str().to_os_string());
        }
        ElevatedTask::WindowsIso { image } => {
            args.push("--windows-iso".into());
            args.push("--device".into());
            args.push(device_id.into());
            args.push("--image".into());
            args.push(image.as_os_str().to_os_string());
        }
        ElevatedTask::Restore => {
            args.push("--restore".into());
            args.push("--device".into());
            args.push(device_id.into());
        }
    }
    args.push("--status".into());
    args.push(status.as_os_str().to_os_string());
    args.push("--cancel".into());
    args.push(cancel.as_os_str().to_os_string());
    args
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HWND};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use super::{ElevatedTask, ElevationError};

    fn wide_null(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Quotes one argument using the CommandLineToArgvW / MSVC rules, as UTF-16.
    pub(super) fn quote_arg(arg: &OsStr) -> Vec<u16> {
        let mut out = Vec::new();
        out.push(b'"' as u16);
        let mut backslashes = 0usize;
        for unit in arg.encode_wide() {
            if unit == b'\\' as u16 {
                backslashes += 1;
                out.push(unit);
            } else if unit == b'"' as u16 {
                for _ in 0..=backslashes {
                    out.push(b'\\' as u16);
                }
                out.push(unit);
                backslashes = 0;
            } else {
                backslashes = 0;
                out.push(unit);
            }
        }
        // Backslashes immediately before the closing quote must be doubled so
        // they are not parsed as escaping that quote.
        for _ in 0..backslashes {
            out.push(b'\\' as u16);
        }
        out.push(b'"' as u16);
        out
    }

    pub(super) fn build_parameters(
        task: ElevatedTask<'_>,
        device_id: &str,
        status: &Path,
        cancel: &Path,
    ) -> Vec<u16> {
        let args: Vec<OsString> = super::task_arguments(task, device_id, status, cancel);
        let mut out = Vec::new();
        for (index, arg) in args.iter().enumerate() {
            if index > 0 {
                out.push(b' ' as u16);
            }
            out.extend(quote_arg(arg.as_os_str()));
        }
        out.push(0);
        out
    }

    pub(super) fn run(
        helper: &Path,
        task: ElevatedTask<'_>,
        device_id: &str,
        status: &Path,
        cancel: &Path,
    ) -> Result<i32, ElevationError> {
        let verb = wide_null(OsStr::new("runas"));
        let file = wide_null(helper.as_os_str());
        let params = build_parameters(task, device_id, status, cancel);

        // SAFETY: SHELLEXECUTEINFOW is a POD struct; zero-initializing it and
        // setting cbSize is the documented initialization pattern.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.hwnd = ptr::null_mut::<std::ffi::c_void>() as HWND;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;

        // SAFETY: all pointers reference live, NUL-terminated UTF-16 buffers.
        let launched = unsafe { ShellExecuteExW(&mut info) };
        if launched == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                return Err(ElevationError::Cancelled);
            }
            return Err(ElevationError::Failed(format!(
                "Windows could not start the elevated helper: {error}"
            )));
        }
        if info.hProcess.is_null() {
            return Err(ElevationError::Failed(
                "Windows started the elevated helper but did not return a process handle.".into(),
            ));
        }

        // SAFETY: hProcess is a live process handle returned by ShellExecuteExW.
        let wait = unsafe { WaitForSingleObject(info.hProcess, u32::MAX) };
        let mut exit_code: u32 = 0;
        // SAFETY: hProcess is still valid and exit_code is a valid out-pointer.
        let got_code = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
        // SAFETY: this module owns the process handle.
        unsafe { CloseHandle(info.hProcess) };
        if wait != 0 {
            // WAIT_FAILED
            return Err(ElevationError::Failed(
                "Waiting for the elevated helper to finish failed.".into(),
            ));
        }
        if got_code == 0 {
            return Err(ElevationError::Failed(
                "Could not read the elevated helper's exit code.".into(),
            ));
        }
        Ok(exit_code as i32)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;
    use std::process::Command;

    use super::{ElevatedTask, ElevationError};

    pub(super) fn run(
        helper: &Path,
        task: ElevatedTask<'_>,
        device_id: &str,
        status: &Path,
        cancel: &Path,
    ) -> Result<i32, ElevationError> {
        let output = Command::new("pkexec")
            .arg(helper)
            .args(super::task_arguments(task, device_id, status, cancel))
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ElevationError::Failed(
                    "pkexec was not found. Install polkit (for example the `policykit-1` or `polkit` package) so StickFlash can request administrator approval for one flash.".into(),
                ));
            }
            Err(error) => {
                return Err(ElevationError::Failed(format!(
                    "Could not launch pkexec: {error}"
                )));
            }
        };
        let code = output.status.code().unwrap_or(1);
        // pkexec: 126 = authentication dialog dismissed, 127 = not authorized.
        if code == 126 || code == 127 {
            return Err(ElevationError::Cancelled);
        }
        if !output.status.success() && code != 2 && code != 1 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(ElevationError::Failed(format!(
                "pkexec could not run the helper{}",
                if stderr.is_empty() {
                    format!(" (exit code {code})")
                } else {
                    format!(": {stderr}")
                }
            )));
        }
        Ok(code)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::process::Command;

    use super::{ElevatedTask, ElevationError};

    fn shell_quote(arg: &OsStr) -> String {
        let bytes = arg.as_bytes();
        let safe = !bytes.is_empty()
            && bytes.iter().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'_' | b'@' | b'%' | b'+' | b'=' | b',' | b'.' | b'/' | b'-'
                    )
            });
        if safe {
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            format!(
                "'{}'",
                String::from_utf8_lossy(bytes).replace('\'', "'\\''")
            )
        }
    }

    fn applescript_escape(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    pub(super) fn run(
        helper: &Path,
        task: ElevatedTask<'_>,
        device_id: &str,
        status: &Path,
        cancel: &Path,
    ) -> Result<i32, ElevationError> {
        let mut parts: Vec<std::ffi::OsString> = vec![helper.as_os_str().to_os_string()];
        parts.extend(super::task_arguments(task, device_id, status, cancel));
        let command = parts
            .iter()
            .map(|part| shell_quote(part.as_os_str()))
            .collect::<Vec<_>>()
            .join(" ");
        let script = format!(
            "do shell script \"{}\" with administrator privileges",
            applescript_escape(&command)
        );
        let output = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .output()
            .map_err(|e| ElevationError::Failed(format!("Could not launch osascript: {e}")))?;
        if output.status.success() {
            return Ok(0);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = format!("{} {}", stderr.trim(), stdout.trim())
            .trim()
            .to_string();
        if detail.contains("User canceled")
            || detail.contains("(-128)")
            || detail.contains("User cancelled")
        {
            return Err(ElevationError::Cancelled);
        }
        // A non-zero helper exit (for example verification failed) also makes
        // osascript fail. In that case the helper's status file is the source of
        // truth and the caller checks it before using this error.
        Err(ElevationError::Failed(if detail.is_empty() {
            "macOS administrator authorization failed.".to_string()
        } else {
            format!("macOS administrator authorization failed: {detail}")
        }))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod imp {
    use std::path::Path;

    use super::{ElevatedTask, ElevationError};

    pub(super) fn run(
        _helper: &Path,
        _task: ElevatedTask<'_>,
        _device_id: &str,
        _status: &Path,
        _cancel: &Path,
    ) -> Result<i32, ElevationError> {
        Err(ElevationError::Failed(
            "Unsupported operating system.".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn builds_helper_arguments_for_every_task() {
        let image = Path::new("/images/My Disk.img");
        let status = Path::new("/tmp/status.json");
        let cancel = Path::new("/tmp/cancel");

        let raw = task_arguments(ElevatedTask::RawImage { image }, "dev-1", status, cancel);
        assert_eq!(
            raw,
            vec![
                OsString::from("--elevated"),
                OsString::from("--device"),
                OsString::from("dev-1"),
                OsString::from("--image"),
                image.as_os_str().to_os_string(),
                OsString::from("--status"),
                status.as_os_str().to_os_string(),
                OsString::from("--cancel"),
                cancel.as_os_str().to_os_string(),
            ]
        );

        let iso = task_arguments(ElevatedTask::WindowsIso { image }, "dev-2", status, cancel);
        assert_eq!(iso[0], OsString::from("--elevated"));
        assert_eq!(iso[1], OsString::from("--windows-iso"));
        assert!(iso.contains(&OsString::from("--image")));
        assert!(iso.contains(&OsString::from("--cancel")));

        let restore = task_arguments(ElevatedTask::Restore, "dev-3", status, cancel);
        assert_eq!(restore[1], OsString::from("--restore"));
        assert!(!restore.contains(&OsString::from("--image")));
        assert!(restore.contains(&OsString::from("--device")));
        assert_eq!(restore.last().unwrap(), cancel.as_os_str());
    }

    #[test]
    fn elevation_errors_have_readable_messages() {
        assert!(ElevationError::Cancelled.to_string().contains("cancelled"));
        assert_eq!(ElevationError::Failed("boom".into()).to_string(), "boom");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn quotes_windows_arguments_per_commandline_rules() {
        use std::ffi::OsStr;
        let decode = |units: &[u16]| String::from_utf16(units).unwrap();
        assert_eq!(
            decode(&imp::quote_arg(OsStr::new(r"C:\Program Files\My Disk.img"))),
            "\"C:\\Program Files\\My Disk.img\""
        );
        // A trailing backslash must be doubled so it does not escape the closing quote.
        assert_eq!(
            decode(&imp::quote_arg(OsStr::new(r"C:\My Folder\"))),
            "\"C:\\My Folder\\\\\""
        );
        // Embedded quotes are backslash-escaped, along with preceding backslashes.
        assert_eq!(decode(&imp::quote_arg(OsStr::new("a\"b"))), "\"a\\\"b\"");
        let params = imp::build_parameters(
            ElevatedTask::RawImage {
                image: Path::new(r"C:\My Images\os.img"),
            },
            "win:4:ABC:1000",
            Path::new(r"C:\Temp\job\status.json"),
            Path::new(r"C:\Temp\job\cancel"),
        );
        let text = String::from_utf16(&params[..params.len() - 1]).unwrap();
        assert!(text.contains("\"--elevated\" \"--device\" \"win:4:ABC:1000\""));
        assert!(text.contains("\"--image\" \"C:\\My Images\\os.img\""));
        assert!(params.last() == Some(&0));
    }
}
