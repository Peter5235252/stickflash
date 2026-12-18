use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;

use plist::Value;

use crate::aligned::AlignedBuffer;
use crate::error::{FlashError, Result};
use crate::flash::{CHUNK_SIZE, RawDisk};
use crate::model::RemovableDevice;

const DISKUTIL: &str = "/usr/sbin/diskutil";
const CRITICAL_MOUNT_PREFIXES: &[&str] = &[
    "/System",
    "/Library",
    "/Applications",
    "/Users",
    "/private",
    "/usr",
    "/bin",
    "/sbin",
    "/var",
    "/etc",
    "/cores",
    "/opt",
    "/home",
];

/// Opaque, re-validated platform record. Never serialized or accepted from input.
pub(crate) struct PlatformDevice {
    disk_identifier: String,
    size_bytes: u64,
    identity: String,
}

fn run_diskutil(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(DISKUTIL)
        .args(args)
        .output()
        .map_err(|e| FlashError::io("running diskutil", e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(FlashError::Platform(format!(
            "diskutil {} failed: {}",
            args.join(" "),
            if detail.is_empty() {
                "unknown error".to_string()
            } else {
                detail
            }
        )));
    }
    Ok(output.stdout)
}

fn parse_plist(bytes: &[u8]) -> Result<Value> {
    let cursor = io::Cursor::new(bytes);
    Value::from_reader(cursor)
        .map_err(|e| FlashError::Platform(format!("could not parse diskutil output: {e}")))
}

fn get_string(dict: &plist::Dictionary, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(Value::as_string)
        .map(|s| s.trim().to_string())
}

fn get_bool(dict: &plist::Dictionary, key: &str) -> Option<bool> {
    dict.get(key).and_then(Value::as_boolean)
}

fn get_u64(dict: &plist::Dictionary, key: &str) -> Option<u64> {
    let value = dict.get(key)?;
    value
        .as_unsigned_integer()
        .or_else(|| {
            value
                .as_signed_integer()
                .and_then(|v| u64::try_from(v).ok())
        })
        .or_else(|| {
            value
                .as_real()
                .filter(|v| *v >= 0.0 && v.is_finite())
                .map(|v| v as u64)
        })
}

/// Recursively collects every `MountPoint` string in a diskutil plist.
fn collect_mounts(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Dictionary(dict) => {
            for (key, child) in dict {
                if key == "MountPoint" {
                    if let Some(mount) = child.as_string()
                        && !mount.is_empty()
                    {
                        out.push(mount.to_string());
                    }
                } else {
                    collect_mounts(child, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_mounts(item, out);
            }
        }
        _ => {}
    }
}

fn valid_disk_identifier(identifier: &str) -> bool {
    identifier.strip_prefix("disk").is_some_and(|digits| {
        !digits.is_empty() && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn is_critical_mount(mount: &str) -> bool {
    if mount == "/" {
        return true;
    }
    CRITICAL_MOUNT_PREFIXES.iter().any(|prefix| {
        mount == *prefix
            || mount
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn sanitize_identity(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn identity_from_info(dict: &plist::Dictionary, disk_identifier: &str) -> String {
    for key in ["DiskUUID", "MediaUUID", "VolumeUUID"] {
        if let Some(value) = get_string(dict, key) {
            let cleaned = sanitize_identity(&value);
            if !cleaned.is_empty() && !cleaned.chars().all(|c| c == '0') {
                return cleaned.chars().take(32).collect();
            }
        }
    }
    let digits = disk_identifier.trim_start_matches("disk");
    format!("DISK{digits}")
}

fn fingerprint(identity: &str) -> String {
    if identity.starts_with("DISK") {
        identity.to_string()
    } else if identity.len() > 6 {
        format!("…{}", &identity[identity.len() - 6..])
    } else {
        identity.to_string()
    }
}

#[derive(Debug)]
struct DiskInfo {
    name: String,
    size_bytes: u64,
    identity: String,
    removable_media: bool,
    ejectable: bool,
    internal: bool,
    bus_protocol: String,
}

fn query_info(disk_identifier: &str) -> Result<DiskInfo> {
    let node = format!("/dev/{disk_identifier}");
    let bytes = run_diskutil(&["info", "-plist", &node])?;
    let value = parse_plist(&bytes)?;
    let dict = value.as_dictionary().ok_or_else(|| {
        FlashError::Platform("diskutil info returned an unexpected structure".into())
    })?;

    let name = ["MediaName", "IORegistryEntryName", "DeviceIdentifier"]
        .iter()
        .find_map(|key| get_string(dict, key))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "USB Flash Drive".to_string());
    let size_bytes = get_u64(dict, "TotalSize")
        .or_else(|| get_u64(dict, "Size"))
        .unwrap_or(0);
    let identity = identity_from_info(dict, disk_identifier);

    Ok(DiskInfo {
        name,
        size_bytes,
        identity,
        removable_media: get_bool(dict, "RemovableMedia").unwrap_or(false),
        ejectable: get_bool(dict, "Ejectable").unwrap_or(true),
        internal: get_bool(dict, "Internal").unwrap_or(true),
        bus_protocol: get_string(dict, "BusProtocol").unwrap_or_default(),
    })
}

fn eligible(info: &DiskInfo) -> bool {
    !info.internal
        && info.removable_media
        && info.ejectable
        && info.bus_protocol.eq_ignore_ascii_case("USB")
        && info.size_bytes > 0
}

fn list_whole_disks() -> Result<Vec<(String, u64, Vec<String>)>> {
    let bytes = run_diskutil(&["list", "-plist", "external", "physical"])?;
    let value = parse_plist(&bytes)?;
    let dict = value.as_dictionary().ok_or_else(|| {
        FlashError::Platform("diskutil list returned an unexpected structure".into())
    })?;
    let array = dict
        .get("AllDisksAndPartitions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut disks = Vec::new();
    for item in array {
        let Some(item_dict) = item.as_dictionary() else {
            continue;
        };
        let Some(identifier) = get_string(item_dict, "DeviceIdentifier") else {
            continue;
        };
        if !valid_disk_identifier(&identifier) {
            continue;
        }
        let size = get_u64(item_dict, "Size").unwrap_or(0);
        let mut mounts = Vec::new();
        collect_mounts(&item, &mut mounts);
        mounts.sort();
        mounts.dedup();
        disks.push((identifier, size, mounts));
    }
    Ok(disks)
}

/// Enumerates strictly removable USB flash media via diskutil.
///
/// Requires all of: `Internal == false`, `BusProtocol == USB`,
/// `RemovableMedia == true`, `Ejectable == true`, and no critical system mount.
/// External USB SSDs/HDDs report `RemovableMedia == false` and are excluded.
pub(crate) fn enumerate() -> Result<Vec<(RemovableDevice, PlatformDevice)>> {
    let listed = list_whole_disks()?;
    let mut result = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (identifier, listed_size, mounts) in listed {
        if !seen.insert(identifier.clone()) {
            continue;
        }
        if mounts.iter().any(|mount| is_critical_mount(mount)) {
            continue;
        }
        let Ok(info) = query_info(&identifier) else {
            continue;
        };
        if !eligible(&info) {
            continue;
        }
        let size_bytes = if info.size_bytes > 0 {
            info.size_bytes
        } else {
            listed_size
        };
        if size_bytes == 0 {
            continue;
        }
        let id = format!("macos:{identifier}:{}:{}", info.identity, size_bytes);
        let name = if info.name.is_empty() {
            "USB Flash Drive".to_string()
        } else {
            info.name.clone()
        };
        let device = RemovableDevice {
            id,
            name,
            size_bytes,
            bus: "USB".to_string(),
            mounts,
            fingerprint: fingerprint(&info.identity),
        };
        result.push((
            device,
            PlatformDevice {
                disk_identifier: identifier,
                size_bytes,
                identity: info.identity,
            },
        ));
    }
    Ok(result)
}

fn unmount_disk(disk_identifier: &str) -> Result<()> {
    let node = format!("/dev/{disk_identifier}");
    if run_diskutil(&["unmountDisk", &node]).is_ok() {
        return Ok(());
    }
    run_diskutil(&["unmountDisk", "force", &node]).map_err(|error| {
        FlashError::UnmountFailed(format!(
            "macOS could not unmount {node}: {error}. Close programs using the drive and try again."
        ))
    })?;
    Ok(())
}

fn open_raw(disk_identifier: &str, read_only: bool, exclusive: bool) -> io::Result<File> {
    let path = format!("/dev/r{disk_identifier}");
    let mut flags = libc::O_CLOEXEC;
    if exclusive {
        flags |= libc::O_EXCL;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(!read_only).custom_flags(flags);
    options.open(path)
}

/// Re-validates the disk, unmounts it through Disk Arbitration, and opens the
/// raw character device for writing.
pub(crate) fn open_for_write(raw: PlatformDevice) -> Result<Box<dyn RawDisk>> {
    if !valid_disk_identifier(&raw.disk_identifier) {
        return Err(FlashError::IneligibleDevice);
    }
    // Re-validate identity, size, bus, and removability at write time.
    let info = query_info(&raw.disk_identifier)?;
    if !eligible(&info) || info.size_bytes != raw.size_bytes || info.identity != raw.identity {
        return Err(FlashError::DeviceNotFound);
    }
    let listed = list_whole_disks()?;
    let Some((_, _, mounts)) = listed
        .into_iter()
        .find(|(id, _, _)| id == &raw.disk_identifier)
    else {
        return Err(FlashError::DeviceNotFound);
    };
    if mounts.iter().any(|mount| is_critical_mount(mount)) {
        return Err(FlashError::IneligibleDevice);
    }

    unmount_disk(&raw.disk_identifier)?;

    let write_file = match open_raw(&raw.disk_identifier, false, true) {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
            // Some USB bridges do not accept O_EXCL on raw character devices.
            open_raw(&raw.disk_identifier, false, false)
                .map_err(|e| map_open_error(&raw.disk_identifier, e))?
        }
        Err(error) => return Err(map_open_error(&raw.disk_identifier, error)),
    };

    Ok(Box::new(MacRawDisk {
        disk_identifier: raw.disk_identifier,
        write_file: Some(write_file),
        read_file: None,
        verify_buffer: None,
    }))
}

fn map_open_error(disk_identifier: &str, error: io::Error) -> FlashError {
    if error.raw_os_error() == Some(libc::EBUSY) {
        FlashError::UnmountFailed(format!(
            "The raw device /dev/r{disk_identifier} is still busy after unmounting. Close programs using it and try again."
        ))
    } else {
        FlashError::io(
            format!("opening /dev/r{disk_identifier} for raw writing"),
            error,
        )
    }
}

struct MacRawDisk {
    disk_identifier: String,
    write_file: Option<File>,
    read_file: Option<File>,
    verify_buffer: Option<AlignedBuffer>,
}

impl MacRawDisk {
    fn write_handle(&self) -> Result<&File> {
        self.write_file
            .as_ref()
            .ok_or_else(|| FlashError::Platform("the raw write handle is already closed".into()))
    }
}

impl RawDisk for MacRawDisk {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let file = self
            .write_file
            .as_mut()
            .ok_or_else(|| FlashError::Platform("the raw write handle is already closed".into()))?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.write_all(data))
            .map_err(|e| FlashError::io(format!("writing at byte offset {offset}"), e))
    }

    fn sync(&mut self) -> Result<()> {
        let file = self.write_handle()?;
        file.sync_all()
            .map_err(|e| FlashError::io("flushing writes to the USB drive", e))?;
        // SAFETY: valid descriptor. F_FULLFSYNC asks the drive to flush its own
        // volatile write cache, which fsync alone does not guarantee on macOS.
        let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
        if result == -1 {
            let error = io::Error::last_os_error();
            // Some third-party USB bridges do not support F_FULLFSYNC; fsync
            // above plus uncached read-back remains the fallback.
            if !matches!(
                error.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOTTY)
            ) {
                return Err(FlashError::io(
                    "flushing the USB drive's hardware cache",
                    error,
                ));
            }
        }
        Ok(())
    }

    fn begin_verify(&mut self) -> Result<()> {
        self.write_file = None;
        let read_file = open_raw(&self.disk_identifier, true, false).map_err(|e| {
            FlashError::io(
                format!("re-opening /dev/r{} for verification", self.disk_identifier),
                e,
            )
        })?;
        // Disable the unified buffer cache for this descriptor so the read-back
        // comes from the device rather than from recently written cache lines.
        // SAFETY: valid descriptor; F_NOCACHE takes an int argument.
        unsafe {
            libc::fcntl(read_file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
        self.read_file = Some(read_file);
        self.verify_buffer = Some(AlignedBuffer::new(CHUNK_SIZE + AlignedBuffer::ALIGN));
        Ok(())
    }

    fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let aligned_len = (out.len() + AlignedBuffer::ALIGN - 1) & !(AlignedBuffer::ALIGN - 1);
        let read_file = self
            .read_file
            .as_mut()
            .ok_or_else(|| FlashError::Platform("verification handle is not open".into()))?;
        let buffer = self
            .verify_buffer
            .as_mut()
            .ok_or_else(|| FlashError::Platform("verification buffer is missing".into()))?;
        if aligned_len > buffer.len() {
            return Err(FlashError::Platform(format!(
                "internal error: verification read of {aligned_len} bytes exceeds buffer"
            )));
        }
        read_file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| FlashError::io(format!("seeking to byte offset {offset}"), e))?;
        let mut total = 0usize;
        while total < aligned_len {
            match read_file.read(&mut buffer.as_mut_slice()[total..aligned_len]) {
                Ok(0) => {
                    return Err(FlashError::Platform(format!(
                        "unexpected end of USB drive at byte offset {}",
                        offset + total as u64
                    )));
                }
                Ok(read) => total += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(FlashError::io(
                        format!("reading back byte offset {}", offset + total as u64),
                        error,
                    ));
                }
            }
        }
        out.copy_from_slice(&buffer.as_slice()[..out.len()]);
        Ok(())
    }
}

/// Returns true when the process runs as root.
pub fn is_process_elevated() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}
