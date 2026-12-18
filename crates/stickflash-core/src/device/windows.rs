use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::ptr;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, GetDriveTypeW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    OPEN_EXISTING, ReadFile, SetFilePointerEx, WriteFile,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_IS_WRITABLE,
    IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOVABLE;

use crate::aligned::AlignedBuffer;
use crate::error::{FlashError, Result};
use crate::flash::{CHUNK_SIZE, RawDisk};
use crate::model::RemovableDevice;

/// `STORAGE_BUS_TYPE::BusTypeUsb`
const BUS_TYPE_USB: i32 = 7;
const STORAGE_DEVICE_PROPERTY: i32 = 0;
const PROPERTY_STANDARD_QUERY: i32 = 0;
const ERROR_INVALID_FUNCTION: i32 = 1;

/// Opaque, re-validated platform record. Never serialized or accepted from input.
pub(crate) struct PlatformDevice {
    disk_number: u32,
    mounts: Vec<String>,
    size_bytes: u64,
    serial_key: String,
}

#[derive(Debug)]
struct StorageInfo {
    vendor: String,
    product: String,
    serial: String,
    removable_media: bool,
    bus_type: i32,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn share_read_write() -> u32 {
    FILE_SHARE_READ | FILE_SHARE_WRITE
}

fn open_handle(path: &str, access: u32, share: u32, flags: u32) -> io::Result<File> {
    let wide_path = wide(path);
    // SAFETY: `wide_path` is NUL-terminated and lives for the call. A successful
    // CreateFileW handle owns its kernel object and is transferred to `File`.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            access,
            share,
            ptr::null(),
            OPEN_EXISTING,
            flags,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: validated as a live handle above.
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

fn ioctl(
    file: &File,
    code: u32,
    input: Option<&[u8]>,
    output: Option<&mut [u8]>,
) -> io::Result<u32> {
    let (input_ptr, input_len) = match input {
        Some(bytes) => (bytes.as_ptr().cast::<c_void>(), bytes.len() as u32),
        None => (ptr::null(), 0),
    };
    let (output_ptr, output_len) = match output {
        Some(bytes) => (bytes.as_mut_ptr().cast::<c_void>(), bytes.len() as u32),
        None => (ptr::null_mut(), 0),
    };
    let mut returned = 0u32;
    // SAFETY: buffers are valid for their stated lengths for the duration of the call.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            code,
            input_ptr,
            input_len,
            output_ptr,
            output_len,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(returned)
    }
}

fn query_disk_number(volume: &File) -> io::Result<u32> {
    // 8-byte aligned storage large enough for several extents.
    let mut raw = [0u64; 128];
    // SAFETY: `raw` is 1024 writable bytes and is not aliased.
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<u8>(), raw.len() * 8) };
    let returned = ioctl(
        volume,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        None,
        Some(bytes),
    )?;
    if returned < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "volume disk extent response was too small",
        ));
    }
    let count = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if count != 1 {
        // A volume spanning several disks is never a simple removable USB stick.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "volume does not map to exactly one disk",
        ));
    }
    // VOLUME_DISK_EXTENTS: u32 count, 4 bytes padding, DISK_EXTENT { u32 DiskNumber, ... }
    Ok(u32::from_ne_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11],
    ]))
}

fn query_storage_info(disk: &File) -> io::Result<StorageInfo> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: STORAGE_DEVICE_PROPERTY,
        QueryType: PROPERTY_STANDARD_QUERY,
        AdditionalParameters: [0],
    };
    // SAFETY: reading the initialized POD struct as bytes.
    let query_bytes = unsafe {
        std::slice::from_raw_parts(
            (&query as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };
    let mut output = vec![0u8; 1024];
    let returned = ioctl(
        disk,
        IOCTL_STORAGE_QUERY_PROPERTY,
        Some(query_bytes),
        Some(&mut output),
    )?;
    let returned = returned as usize;
    // STORAGE_DEVICE_DESCRIPTOR layout up to RawDeviceProperties:
    // 0 Version, 4 Size, 8 DeviceType, 9 Modifier, 10 RemovableMedia,
    // 12 VendorIdOffset, 16 ProductIdOffset, 20 ProductRevisionOffset,
    // 24 SerialNumberOffset, 28 BusType, 32 RawPropertiesLength.
    if returned < 36 || output.len() < 36 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage descriptor response was too small",
        ));
    }
    Ok(StorageInfo {
        vendor: read_ascii(
            &output,
            u32::from_ne_bytes([output[12], output[13], output[14], output[15]]),
        ),
        product: read_ascii(
            &output,
            u32::from_ne_bytes([output[16], output[17], output[18], output[19]]),
        ),
        serial: read_ascii(
            &output,
            u32::from_ne_bytes([output[24], output[25], output[26], output[27]]),
        ),
        removable_media: output[10] != 0,
        bus_type: i32::from_ne_bytes([output[28], output[29], output[30], output[31]]),
    })
}

fn read_ascii(buffer: &[u8], offset: u32) -> String {
    let offset = offset as usize;
    if offset == 0 || offset >= buffer.len() {
        return String::new();
    }
    let tail = &buffer[offset..];
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    let text: String = tail[..end]
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                ' '
            }
        })
        .collect();
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect()
}

fn query_disk_length(disk: &File) -> io::Result<u64> {
    let mut output = [0u8; 8];
    ioctl(disk, IOCTL_DISK_GET_LENGTH_INFO, None, Some(&mut output))?;
    let length = i64::from_ne_bytes(output);
    if length <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "disk reported an invalid length",
        ));
    }
    Ok(length as u64)
}

fn serial_key(serial: &str, disk_number: u32) -> String {
    let cleaned: String = serial
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '0') {
        format!("DISK{disk_number}")
    } else {
        cleaned.chars().take(32).collect()
    }
}

fn fingerprint(serial: &str, disk_number: u32) -> String {
    let key = serial_key(serial, disk_number);
    if key.starts_with("DISK") {
        key
    } else if key.len() > 6 {
        format!("…{}", &key[key.len() - 6..])
    } else {
        key
    }
}

fn friendly_name(info: &StorageInfo) -> String {
    let vendor = info.vendor.trim();
    let product = info.product.trim();
    match (vendor.is_empty(), product.is_empty()) {
        (true, true) => "USB Flash Drive".to_string(),
        (false, true) => vendor.to_string(),
        (true, false) => product.to_string(),
        (false, false) => {
            if product
                .to_ascii_lowercase()
                .starts_with(&vendor.to_ascii_lowercase())
            {
                product.to_string()
            } else {
                format!("{vendor} {product}")
            }
        }
    }
}

struct DiskCandidate {
    device: RemovableDevice,
    disk_number: u32,
    mounts: Vec<String>,
    size_bytes: u64,
    serial_key: String,
}

fn query_system_disk_number() -> Option<u32> {
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let volume_path = format!(r"\\.\{}", system_drive.trim_end_matches('\\'));
    let volume = open_handle(&volume_path, 0, share_read_write(), 0).ok()?;
    query_disk_number(&volume).ok()
}

/// Enumerates removable USB disks only.
///
/// A candidate must satisfy ALL of the following:
/// 1. Windows reports the drive letter as `DRIVE_REMOVABLE`.
/// 2. The volume maps to exactly one physical disk.
/// 3. That disk is not the disk backing `%SystemDrive%`.
/// 4. The storage descriptor reports bus type USB and removable media.
pub(crate) fn enumerate() -> Result<Vec<(RemovableDevice, PlatformDevice)>> {
    let system_disk = query_system_disk_number();
    let mut disks: BTreeMap<u32, DiskCandidate> = BTreeMap::new();

    for letter in b'A'..=b'Z' {
        let letter_char = letter as char;
        let root = format!("{letter_char}:\\");
        let wide_root = wide(&root);
        // SAFETY: `wide_root` is NUL-terminated.
        let drive_type = unsafe { GetDriveTypeW(wide_root.as_ptr()) };
        if drive_type != DRIVE_REMOVABLE {
            continue;
        }

        let volume_path = format!(r"\\.\{letter_char}:");
        let Ok(volume) = open_handle(&volume_path, 0, share_read_write(), 0) else {
            continue;
        };
        let Ok(disk_number) = query_disk_number(&volume) else {
            continue;
        };
        drop(volume);

        // Never consider the disk that hosts the running Windows installation.
        if system_disk == Some(disk_number) {
            continue;
        }

        if let Some(existing) = disks.get_mut(&disk_number) {
            existing.mounts.push(root);
            continue;
        }

        let disk_path = format!(r"\\.\PhysicalDrive{disk_number}");
        let Ok(disk) = open_handle(&disk_path, 0, share_read_write(), 0) else {
            continue;
        };
        let Ok(info) = query_storage_info(&disk) else {
            continue;
        };
        if info.bus_type != BUS_TYPE_USB || !info.removable_media {
            // This excludes USB hard drives/SSDs that present themselves as fixed
            // disks, SATA/NVMe disks, virtual disks, and network-backed devices.
            continue;
        }
        let Ok(size_bytes) = query_disk_length(&disk) else {
            continue;
        };
        drop(disk);

        let name = friendly_name(&info);
        let key = serial_key(&info.serial, disk_number);
        let id = format!("win:{disk_number}:{key}:{size_bytes}");
        let device = RemovableDevice {
            id,
            name,
            size_bytes,
            bus: "USB".to_string(),
            mounts: vec![root.clone()],
            fingerprint: fingerprint(&info.serial, disk_number),
        };
        disks.insert(
            disk_number,
            DiskCandidate {
                device,
                disk_number,
                mounts: vec![root],
                size_bytes,
                serial_key: key,
            },
        );
    }

    Ok(disks
        .into_values()
        .map(|candidate| {
            let mut device = candidate.device;
            let mut mounts = candidate.mounts;
            mounts.sort();
            device.mounts = mounts.clone();
            (
                device,
                PlatformDevice {
                    disk_number: candidate.disk_number,
                    mounts,
                    size_bytes: candidate.size_bytes,
                    serial_key: candidate.serial_key,
                },
            )
        })
        .collect())
}

fn lock_and_dismount_volume(volume: &File, mount: &str) -> Result<()> {
    const ATTEMPTS: usize = 6;
    let mut last_error = None;
    for attempt in 0..ATTEMPTS {
        match ioctl(volume, FSCTL_LOCK_VOLUME, None, None) {
            Ok(_) => {
                if let Err(error) = ioctl(volume, FSCTL_DISMOUNT_VOLUME, None, None) {
                    return Err(FlashError::UnmountFailed(format!(
                        "Windows could not dismount {mount}: {error}. Close programs using the drive and try again."
                    )));
                }
                return Ok(());
            }
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < ATTEMPTS {
                    thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    Err(FlashError::UnmountFailed(format!(
        "Windows could not lock {mount}: {}. Close Explorer windows and any programs using the drive, then try again.",
        last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    )))
}

fn seek_file(file: &File, offset: u64) -> io::Result<()> {
    let mut new_position: i64 = 0;
    // SAFETY: valid handle; FILE_BEGIN with a 64-bit offset.
    let ok = unsafe {
        SetFilePointerEx(
            file.as_raw_handle() as HANDLE,
            offset as i64,
            &mut new_position,
            FILE_BEGIN,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Re-validates the disk, locks and dismounts every mounted volume, and opens
/// an exclusive raw handle for writing.
pub(crate) fn open_for_write(raw: PlatformDevice) -> Result<Box<dyn RawDisk>> {
    let disk_path = format!(r"\\.\PhysicalDrive{}", raw.disk_number);

    // Re-verify identity and strict eligibility at the moment of writing.
    let meta = open_handle(&disk_path, 0, share_read_write(), 0)
        .map_err(|e| FlashError::io("re-opening the USB drive for validation", e))?;
    let info =
        query_storage_info(&meta).map_err(|e| FlashError::io("querying USB device details", e))?;
    if info.bus_type != BUS_TYPE_USB || !info.removable_media {
        return Err(FlashError::IneligibleDevice);
    }
    let key = serial_key(&info.serial, raw.disk_number);
    if key != raw.serial_key {
        return Err(FlashError::DeviceNotFound);
    }
    let current_length =
        query_disk_length(&meta).map_err(|e| FlashError::io("reading USB drive capacity", e))?;
    if current_length != raw.size_bytes {
        return Err(FlashError::DeviceNotFound);
    }
    drop(meta);

    let mut volume_locks = Vec::with_capacity(raw.mounts.len());
    for mount in &raw.mounts {
        let letter = mount
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .ok_or(FlashError::IneligibleDevice)?;
        let volume_path = format!(r"\\.\{}:", letter.to_ascii_uppercase());
        let volume = open_handle(
            &volume_path,
            GENERIC_READ | GENERIC_WRITE,
            share_read_write(),
            0,
        )
        .map_err(|e| FlashError::io(format!("opening volume {mount}"), e))?;
        lock_and_dismount_volume(&volume, mount)?;
        volume_locks.push(volume);
    }

    let write_file = open_handle(
        &disk_path,
        GENERIC_READ | GENERIC_WRITE,
        share_read_write(),
        FILE_ATTRIBUTE_NORMAL,
    )
    .map_err(|e| FlashError::io("opening the USB drive for raw writing", e))?;

    let length = query_disk_length(&write_file)
        .map_err(|e| FlashError::io("re-reading USB drive capacity", e))?;
    if length != raw.size_bytes {
        return Err(FlashError::DeviceNotFound);
    }

    match ioctl(&write_file, IOCTL_DISK_IS_WRITABLE, None, None) {
        Ok(_) => {}
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_FUNCTION) => {
            // A few USB bridges do not implement this query; the read-only flag
            // is still enforced by the write handle itself.
        }
        Err(error) => {
            return Err(FlashError::UnmountFailed(format!(
                "Windows reports that the USB drive is not writable (check the physical write-protect switch): {error}"
            )));
        }
    }

    Ok(Box::new(WindowsRawDisk {
        disk_path,
        write_file: Some(write_file),
        read_file: None,
        verify_buffer: None,
        _volume_locks: volume_locks,
    }))
}

struct WindowsRawDisk {
    disk_path: String,
    write_file: Option<File>,
    read_file: Option<File>,
    verify_buffer: Option<AlignedBuffer>,
    /// Held for the entire session so Windows cannot remount the volumes.
    _volume_locks: Vec<File>,
}

impl WindowsRawDisk {
    fn write_handle(&mut self) -> Result<&File> {
        self.write_file
            .as_ref()
            .ok_or_else(|| FlashError::Platform("the raw write handle is already closed".into()))
    }
}

impl RawDisk for WindowsRawDisk {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let write_file = self.write_handle()?;
        seek_file(write_file, offset)
            .map_err(|e| FlashError::io(format!("seeking to byte offset {offset}"), e))?;
        let mut done = 0usize;
        while done < data.len() {
            let remaining = data.len() - done;
            let mut written = 0u32;
            // SAFETY: handle is valid, buffer is readable for `remaining` bytes,
            // and `written` is a valid out-pointer.
            let ok = unsafe {
                WriteFile(
                    write_file.as_raw_handle() as HANDLE,
                    data[done..].as_ptr(),
                    remaining as u32,
                    &mut written,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(FlashError::io(
                    format!("writing byte offset {}", offset + done as u64),
                    io::Error::last_os_error(),
                ));
            }
            if written == 0 {
                return Err(FlashError::Platform(format!(
                    "the USB drive accepted zero bytes at offset {}",
                    offset + done as u64
                )));
            }
            done += written as usize;
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        let write_file = self.write_handle()?;
        // SAFETY: valid handle; FlushFileBuffers flushes the device write cache.
        let ok = unsafe { FlushFileBuffers(write_file.as_raw_handle() as HANDLE) };
        if ok == 0 {
            return Err(FlashError::io(
                "flushing the USB drive's write cache",
                io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    fn begin_verify(&mut self) -> Result<()> {
        // Close the write handle before reopening for uncached reads.
        self.write_file = None;
        let read_file = open_handle(
            &self.disk_path,
            GENERIC_READ,
            share_read_write(),
            FILE_FLAG_NO_BUFFERING,
        )
        .map_err(|e| FlashError::io("opening the USB drive for uncached verification", e))?;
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

        seek_file(read_file, offset)
            .map_err(|e| FlashError::io(format!("seeking to byte offset {offset}"), e))?;
        let mut total = 0usize;
        while total < aligned_len {
            let mut read = 0u32;
            // SAFETY: handle is valid, aligned buffer has room for the read, and
            // OFFSET/LENGTH are multiples of 4096 as NO_BUFFERING requires.
            let ok = unsafe {
                ReadFile(
                    read_file.as_raw_handle() as HANDLE,
                    buffer.as_mut_ptr().add(total),
                    (aligned_len - total) as u32,
                    &mut read,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(FlashError::io(
                    format!("reading back byte offset {}", offset + total as u64),
                    io::Error::last_os_error(),
                ));
            }
            if read == 0 {
                return Err(FlashError::Platform(format!(
                    "unexpected end of USB drive at byte offset {}",
                    offset + total as u64
                )));
            }
            total += read as usize;
        }
        out.copy_from_slice(&buffer.as_slice()[..out.len()]);
        Ok(())
    }
}

/// Returns true when the current process has an elevated (administrator) token.
pub fn is_process_elevated() -> bool {
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: valid pseudo-handle and token out-pointer; closes the token on success.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    // SAFETY: `elevation` is a correctly sized TOKEN_ELEVATION buffer.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    // SAFETY: token was opened above and is no longer needed.
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}
