use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crate::aligned::AlignedBuffer;
use crate::error::{FlashError, Result};
use crate::flash::{CHUNK_SIZE, RawDisk};
use crate::model::RemovableDevice;

const BLKFLSBUF: libc::c_ulong = 0x1261;
const CRITICAL_MOUNT_PREFIXES: &[&str] = &[
    "/boot", "/usr", "/var", "/home", "/nix", "/snap", "/opt", "/srv", "/etc", "/lib", "/bin",
    "/sbin", "/root",
];

/// Opaque, re-validated platform record. Never serialized or accepted from input.
pub(crate) struct PlatformDevice {
    disk_name: String,
    size_bytes: u64,
    serial_key: String,
}

struct SysDisk {
    device: RemovableDevice,
    disk_name: String,
    partitions: Vec<String>,
    size_bytes: u64,
    serial_key: String,
}

fn sysfs(path: &str) -> PathBuf {
    Path::new("/sys").join(path.trim_start_matches('/'))
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn serial_key(serial: &str, wwid: &str, disk_name: &str) -> String {
    let pick = |text: &str| -> String {
        text.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };
    let serial_clean = pick(serial);
    let wwid_clean = pick(wwid);
    if !serial_clean.is_empty() && !serial_clean.chars().all(|c| c == '0') {
        serial_clean.chars().take(32).collect()
    } else if !wwid_clean.is_empty() {
        wwid_clean.chars().take(32).collect()
    } else {
        format!("DISK{}", disk_name.to_ascii_uppercase())
    }
}

fn fingerprint(key: &str) -> String {
    if key.starts_with("DISK") {
        key.to_string()
    } else if key.len() > 6 {
        format!("…{}", &key[key.len() - 6..])
    } else {
        key.to_string()
    }
}

fn is_usb_disk(disk_name: &str) -> bool {
    let link = sysfs(&format!("block/{disk_name}"));
    let Ok(canonical) = fs::canonicalize(link) else {
        return false;
    };
    canonical.components().any(|component| {
        if let Component::Normal(part) = component {
            part.to_string_lossy().starts_with("usb")
        } else {
            false
        }
    })
}

fn read_removable(disk_name: &str) -> bool {
    read_trimmed(&sysfs(&format!("block/{disk_name}/removable"))) == "1"
}

fn read_disk_size(disk_name: &str) -> Option<u64> {
    let sectors: u64 = read_trimmed(&sysfs(&format!("block/{disk_name}/size")))
        .parse()
        .ok()?;
    (sectors > 0).then(|| sectors.saturating_mul(512))
}

/// Lists partitions that belong to `disk_name` using sysfs (for example sdb1, sdb2).
fn list_partitions(disk_name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let Ok(entries) = fs::read_dir(sysfs(&format!("block/{disk_name}"))) else {
        return parts;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if name == disk_name || !name.starts_with(disk_name) {
            continue;
        }
        if sysfs(&format!("class/block/{name}/partition")).exists() {
            parts.push(name);
        }
    }
    parts.sort_by_key(|name| {
        let suffix = name.trim_start_matches(disk_name);
        suffix.parse::<u32>().unwrap_or(u32::MAX)
    });
    parts
}

fn device_number(partition: &str) -> Option<String> {
    let dev = read_trimmed(&sysfs(&format!("class/block/{partition}/dev")));
    (!dev.is_empty()).then_some(dev)
}

fn unescape_mountinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let octal = &text[i + 1..i + 4];
            if let Ok(value) = u8::from_str_radix(octal, 8) {
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Returns (device number, mount point) for every mount in /proc/self/mountinfo.
fn current_mounts() -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    for line in text.lines() {
        let Some((left, _right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = left.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        mounts.push((fields[2].to_string(), unescape_mountinfo(fields[4])));
    }
    mounts
}

/// Parses /proc/swaps and returns active swap device paths (for example /dev/sdb2).
fn current_swaps() -> HashSet<String> {
    let mut swaps = HashSet::new();
    let Ok(text) = fs::read_to_string("/proc/swaps") else {
        return swaps;
    };
    for line in text.lines().skip(1) {
        if let Some(first) = line.split_whitespace().next() {
            swaps.insert(first.to_string());
        }
    }
    swaps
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

fn partition_mounts(partitions: &[String], mounts: &[(String, String)]) -> Vec<String> {
    let numbers: HashMap<String, String> = partitions
        .iter()
        .filter_map(|part| device_number(part).map(|number| (part.clone(), number)))
        .collect();
    let target_numbers: HashSet<&str> = numbers.values().map(String::as_str).collect();
    let mut result: Vec<String> = mounts
        .iter()
        .filter(|(number, _)| target_numbers.contains(number.as_str()))
        .map(|(_, mount)| mount.clone())
        .collect();
    result.sort();
    result.dedup();
    result
}

fn active_swap_partitions(partitions: &[String], swaps: &HashSet<String>) -> Vec<String> {
    partitions
        .iter()
        .filter(|part| swaps.contains(&format!("/dev/{part}")))
        .cloned()
        .collect()
}

fn describe_disk(disk_name: &str) -> (String, String, Vec<String>) {
    let device_dir = sysfs(&format!("block/{disk_name}/device"));
    let vendor = read_trimmed(&device_dir.join("vendor"));
    let model = read_trimmed(&device_dir.join("model"));
    let serial = read_trimmed(&device_dir.join("serial"));
    let wwid = read_trimmed(&device_dir.join("wwid"));
    let name = {
        let vendor = collapse_spaces(&vendor);
        let model = collapse_spaces(&model);
        match (vendor.is_empty(), model.is_empty()) {
            (true, true) => "USB Flash Drive".to_string(),
            (false, true) => vendor,
            (true, false) => model,
            (false, false) => {
                if model
                    .to_ascii_lowercase()
                    .starts_with(&vendor.to_ascii_lowercase())
                {
                    model
                } else {
                    format!("{vendor} {model}")
                }
            }
        }
    };
    let key = serial_key(&serial, &wwid, disk_name);
    let partitions = list_partitions(disk_name);
    (name, key, partitions)
}

fn disk_from_sysfs(disk_name: &str) -> Option<SysDisk> {
    let suffix = disk_name.strip_prefix("sd")?;
    if suffix.is_empty() || suffix.len() > 4 || !suffix.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if !read_removable(disk_name) || !is_usb_disk(disk_name) {
        return None;
    }
    let size_bytes = read_disk_size(disk_name)?;
    let (name, key, partitions) = describe_disk(disk_name);
    let device = RemovableDevice {
        id: format!("linux:{disk_name}:{key}:{size_bytes}"),
        name,
        size_bytes,
        bus: "USB".to_string(),
        mounts: Vec::new(),
        fingerprint: fingerprint(&key),
    };
    Some(SysDisk {
        device,
        disk_name: disk_name.to_string(),
        partitions,
        size_bytes,
        serial_key: key,
    })
}

/// Enumerates strictly removable USB disks from sysfs.
///
/// Requires `/sys/block/sdX/removable == 1`, a USB ancestor in the sysfs path,
/// no critical system mount, and no active swap partition. Fixed USB SSDs/HDDs
/// (removable == 0) and all internal SATA/NVMe/MMC/virtual disks are excluded.
pub(crate) fn enumerate() -> Result<Vec<(RemovableDevice, PlatformDevice)>> {
    let mounts = current_mounts();
    let swaps = current_swaps();
    let mut disks = Vec::new();
    let entries = match fs::read_dir("/sys/block") {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(disks);
            }
            return Err(FlashError::io("reading /sys/block", error));
        }
    };
    for entry in entries.flatten() {
        let Some(disk_name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        let Some(mut disk) = disk_from_sysfs(&disk_name) else {
            continue;
        };
        let disk_mounts = partition_mounts(&disk.partitions, &mounts);
        if disk_mounts.iter().any(|mount| is_critical_mount(mount))
            || !active_swap_partitions(&disk.partitions, &swaps).is_empty()
        {
            // Never expose the disk that backs the running system or active swap.
            continue;
        }
        disk.device.mounts = disk_mounts;
        let platform_device = PlatformDevice {
            disk_name: disk.disk_name.clone(),
            size_bytes: disk.size_bytes,
            serial_key: disk.serial_key.clone(),
        };
        disks.push((disk.device, platform_device));
    }
    Ok(disks)
}

fn unmount_mount_point(mount: &str) -> Result<()> {
    let c_path = CString::new(mount.as_bytes()).map_err(|_| {
        FlashError::UnmountFailed(format!("mount point contains a NUL byte: {mount}"))
    })?;
    // SAFETY: c_path is a valid NUL-terminated path. A plain umount (no lazy
    // flag) fails if anything is still using the mount, which is what we want.
    let result = unsafe { libc::umount2(c_path.as_ptr(), 0) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EINVAL) | Some(libc::ENOENT) => Ok(()),
        _ => Err(FlashError::UnmountFailed(format!(
            "Could not unmount {mount}: {error}. Close any files or programs using the drive and try again."
        ))),
    }
}

/// Re-validates the sysfs identity, rejects system/swap disks, unmounts every
/// non-critical mount on the target, and opens the raw block device exclusively.
pub(crate) fn open_for_write(raw: PlatformDevice) -> Result<Box<dyn RawDisk>> {
    let Some(mut disk) = disk_from_sysfs(&raw.disk_name) else {
        return Err(FlashError::DeviceNotFound);
    };
    if disk.size_bytes != raw.size_bytes || disk.serial_key != raw.serial_key {
        return Err(FlashError::DeviceNotFound);
    }

    let mounts = current_mounts();
    let swaps = current_swaps();
    let disk_mounts = partition_mounts(&disk.partitions, &mounts);
    if disk_mounts.iter().any(|mount| is_critical_mount(mount)) {
        return Err(FlashError::IneligibleDevice);
    }
    if !active_swap_partitions(&disk.partitions, &swaps).is_empty() {
        return Err(FlashError::IneligibleDevice);
    }

    // Unmount non-critical automounts (for example /run/media/user/LABEL or /media/user/LABEL).
    for mount in &disk_mounts {
        unmount_mount_point(mount)?;
    }
    // Refresh so we notice a remount race before opening.
    let mounts_after = current_mounts();
    if !partition_mounts(&disk.partitions, &mounts_after).is_empty() {
        return Err(FlashError::UnmountFailed(
            "The drive remounted while StickFlash was preparing it. Close programs using it and try again.".into(),
        ));
    }
    disk.device.mounts = Vec::new();

    let disk_path = PathBuf::from(format!("/dev/{}", raw.disk_name));
    let write_file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_EXCL)
        .open(&disk_path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::EBUSY) {
                FlashError::UnmountFailed(format!(
                    "The raw device {} is still busy after unmounting. Close programs using it and try again.",
                    disk_path.display()
                ))
            } else {
                FlashError::io(format!("opening {} for raw writing", disk_path.display()), error)
            }
        })?;

    Ok(Box::new(LinuxRawDisk {
        disk_path,
        write_file: Some(write_file),
        read_file: None,
        verify_buffer: None,
    }))
}

struct LinuxRawDisk {
    disk_path: PathBuf,
    write_file: Option<File>,
    read_file: Option<File>,
    verify_buffer: Option<AlignedBuffer>,
}

impl LinuxRawDisk {
    fn write_handle(&self) -> Result<&File> {
        self.write_file
            .as_ref()
            .ok_or_else(|| FlashError::Platform("the raw write handle is already closed".into()))
    }
}

impl RawDisk for LinuxRawDisk {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let file = self.write_handle()?;
        file.write_all_at(data, offset)
            .map_err(|e| FlashError::io(format!("writing at byte offset {offset}"), e))
    }

    fn sync(&mut self) -> Result<()> {
        let file = self.write_handle()?;
        file.sync_all()
            .map_err(|e| FlashError::io("flushing writes to the USB drive", e))
    }

    fn begin_verify(&mut self) -> Result<()> {
        // Flush the kernel block-device page cache before switching handles.
        if let Some(file) = self.write_file.as_ref() {
            // SAFETY: valid block-device file descriptor. Some drivers do not
            // implement BLKFLSBUF; fsync above already flushed the drive itself.
            unsafe {
                libc::ioctl(file.as_raw_fd(), BLKFLSBUF, 0);
            }
        }
        self.write_file = None;

        // O_DIRECT bypasses the page cache for a genuine read-back from the device.
        let direct = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_DIRECT)
            .open(&self.disk_path);
        let read_file = match direct {
            Ok(file) => file,
            Err(direct_error) => {
                // A few unusual USB bridges reject O_DIRECT. BLKFLSBUF above
                // invalidated the cache, so buffered reads are the best fallback.
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_CLOEXEC)
                    .open(&self.disk_path)
                    .map_err(|error| {
                        FlashError::io(
                            format!(
                                "re-opening {} for verification (direct I/O failed: {direct_error})",
                                self.disk_path.display()
                            ),
                            error,
                        )
                    })?;
                // SAFETY: valid descriptor; request cache invalidation again.
                unsafe {
                    libc::ioctl(file.as_raw_fd(), BLKFLSBUF, 0);
                }
                file
            }
        };
        self.read_file = Some(read_file);
        self.verify_buffer = Some(AlignedBuffer::new(CHUNK_SIZE + AlignedBuffer::ALIGN));
        Ok(())
    }

    fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        if !offset.is_multiple_of(AlignedBuffer::ALIGN as u64) {
            return Err(FlashError::Platform(format!(
                "internal error: unaligned verification offset {offset}"
            )));
        }
        let aligned_len = (out.len() + AlignedBuffer::ALIGN - 1) & !(AlignedBuffer::ALIGN - 1);
        let read_file = self
            .read_file
            .as_ref()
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

        let mut total = 0usize;
        while total < aligned_len {
            // SAFETY: buffer is 4096-byte aligned and total stays sector-aligned.
            let target_slice = &mut buffer.as_mut_slice()[total..aligned_len];
            match read_file.read_at(target_slice, offset + total as u64) {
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
