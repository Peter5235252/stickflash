use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

use crate::error::{FlashError, Result};

/// I/O chunk size for writing, hashing, and verification.
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashPhase {
    /// Preparing content before touching the target (for example extracting and
    /// splitting install.wim for a Windows installer ISO).
    Preparing,
    Writing,
    Verifying,
}

impl FlashPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing installation files",
            Self::Writing => "Writing image",
            Self::Verifying => "Verifying every byte",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashProgress {
    pub phase: FlashPhase,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

impl FlashProgress {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.done_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashResult {
    pub bytes_written: u64,
    pub source_blake3: [u8; 32],
    pub verified_blake3: [u8; 32],
    pub elapsed: Duration,
}

/// A raw byte-addressable target with a separate, uncached verification path.
///
/// Implementations are provided for real USB devices by each platform backend.
/// `FileRawDisk` exists for tests and for exercising the engine without hardware.
pub trait RawDisk {
    /// Writes `data` at absolute byte `offset` on the target.
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()>;

    /// Flushes all buffered writes all the way to the device.
    fn sync(&mut self) -> Result<()>;

    /// Prepares read-back verification (flush caches, reopen without caching).
    fn begin_verify(&mut self) -> Result<()>;

    /// Reads exactly `out.len()` bytes from absolute byte `offset`, bypassing
    /// OS read caches wherever the platform permits it.
    fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()>;
}

/// A regular-file target used by the test-suite.
///
/// Production code never constructs this from a user-selected device: only the
/// platform resolver can create a raw-device session.
pub struct FileRawDisk {
    file: File,
}

impl FileRawDisk {
    pub fn new(file: File) -> Self {
        Self { file }
    }
}

impl RawDisk for FileRawDisk {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.file.write_all(data))
            .map_err(|e| FlashError::io(format!("writing at byte offset {offset}"), e))
    }

    fn sync(&mut self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|e| FlashError::io("flushing writes to the target", e))
    }

    fn begin_verify(&mut self) -> Result<()> {
        self.sync()
    }

    fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        self.file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.file.read_exact(out))
            .map_err(|e| FlashError::io(format!("reading back byte offset {offset}"), e))
    }
}

fn read_source_exact(source: &mut File, offset: u64, out: &mut [u8]) -> Result<()> {
    source
        .seek(SeekFrom::Start(offset))
        .and_then(|_| source.read_exact(out))
        .map_err(|e| FlashError::io(format!("reading the image at byte offset {offset}"), e))
}

/// Writes an image byte-for-byte and proves it by reading the target back.
///
/// The function never reports success unless:
/// 1. every byte written was flushed to the device,
/// 2. every byte read back from the verification path equals the image, and
/// 3. the BLAKE3 digest of what was written, what was read back, and the
///    current source image all match.
///
/// A mismatch reports the absolute offset of the first differing byte.
pub fn write_and_verify<R: RawDisk + ?Sized>(
    source: &mut File,
    image_len: u64,
    target: &mut R,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<FlashResult> {
    if image_len == 0 {
        return Err(FlashError::EmptyImage);
    }

    let started = Instant::now();
    let mut write_buffer = vec![0u8; CHUNK_SIZE];
    let mut verify_buffer = vec![0u8; CHUNK_SIZE];
    let mut write_hasher = blake3::Hasher::new();

    // Phase 1: sequential write, hashing exactly the bytes handed to the device.
    let mut offset = 0u64;
    while offset < image_len {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let len = (image_len - offset).min(CHUNK_SIZE as u64) as usize;
        read_source_exact(source, offset, &mut write_buffer[..len])?;
        write_hasher.update(&write_buffer[..len]);
        target.write_all_at(offset, &write_buffer[..len])?;
        offset += len as u64;
        progress(FlashProgress {
            phase: FlashPhase::Writing,
            done_bytes: offset,
            total_bytes: image_len,
        });
    }

    target.sync()?;

    if cancelled() {
        return Err(FlashError::Cancelled);
    }

    // Phase 2: uncached read-back, compared byte-for-byte against the image.
    target.begin_verify()?;
    let mut target_hasher = blake3::Hasher::new();
    let mut source_verify_hasher = blake3::Hasher::new();
    let mut offset = 0u64;
    while offset < image_len {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let len = (image_len - offset).min(CHUNK_SIZE as u64) as usize;
        target.read_exact_at(offset, &mut verify_buffer[..len])?;
        target_hasher.update(&verify_buffer[..len]);
        read_source_exact(source, offset, &mut write_buffer[..len])?;
        source_verify_hasher.update(&write_buffer[..len]);

        if let Some(index) = verify_buffer[..len]
            .iter()
            .zip(&write_buffer[..len])
            .position(|(on_drive, in_image)| on_drive != in_image)
        {
            return Err(FlashError::VerificationMismatch {
                offset: offset + index as u64,
            });
        }

        offset += len as u64;
        progress(FlashProgress {
            phase: FlashPhase::Verifying,
            done_bytes: offset,
            total_bytes: image_len,
        });
    }

    let source_blake3 = *write_hasher.finalize().as_bytes();
    let verified_blake3 = *target_hasher.finalize().as_bytes();
    let source_verify_blake3 = *source_verify_hasher.finalize().as_bytes();

    // Normally a changed source is caught byte-for-byte above. This digest check
    // also guarantees that the digest reported to the user describes both the
    // bytes originally written and the bytes that survived read-back.
    if verified_blake3 != source_blake3 || source_verify_blake3 != source_blake3 {
        return Err(FlashError::SourceChanged);
    }

    Ok(FlashResult {
        bytes_written: image_len,
        source_blake3,
        verified_blake3,
        elapsed: started.elapsed(),
    })
}

/// Validates that an image can be flashed to a target of `device_bytes`.
pub fn validate_image_for_device(
    image_bytes: u64,
    device_bytes: u64,
    is_regular_file: bool,
) -> Result<()> {
    if !is_regular_file {
        return Err(FlashError::InvalidImage("not a regular file".into()));
    }
    if image_bytes == 0 {
        return Err(FlashError::EmptyImage);
    }
    if image_bytes > device_bytes {
        return Err(FlashError::ImageTooLarge {
            image_bytes,
            device_bytes,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stickflash-engine-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pattern(len: usize) -> Vec<u8> {
        // Deterministic, non-repeating-looking data that crosses 4 MiB chunks.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state >> 24) as u8);
        }
        out
    }

    struct CorruptingDisk {
        inner: FileRawDisk,
        corrupt_at: u64,
    }

    impl RawDisk for CorruptingDisk {
        fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
            self.inner.write_all_at(offset, data)
        }
        fn sync(&mut self) -> Result<()> {
            self.inner.sync()
        }
        fn begin_verify(&mut self) -> Result<()> {
            self.inner.begin_verify()
        }
        fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
            self.inner.read_exact_at(offset, out)?;
            if (offset..offset + out.len() as u64).contains(&self.corrupt_at) {
                out[(self.corrupt_at - offset) as usize] ^= 0x40;
            }
            Ok(())
        }
    }

    #[test]
    fn writes_verifies_and_leaves_bytes_after_image_untouched() {
        let dir = temp_dir("success");
        let image_len = (CHUNK_SIZE * 2 + 12_345) as u64;
        let data = pattern(image_len as usize);
        let image_path = dir.join("image.img");
        fs::write(&image_path, &data).unwrap();

        let target_path = dir.join("target.bin");
        let target_len = image_len + 8192;
        fs::write(&target_path, vec![0xa5u8; target_len as usize]).unwrap();

        let mut source = File::open(&image_path).unwrap();
        let mut target = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );

        let mut events = Vec::new();
        let result = write_and_verify(
            &mut source,
            image_len,
            &mut target,
            &mut |p| events.push(p),
            &|| false,
        )
        .unwrap();

        assert_eq!(result.bytes_written, image_len);
        assert_eq!(result.source_blake3, *blake3::hash(&data).as_bytes());
        assert_eq!(result.verified_blake3, result.source_blake3);

        let on_disk = fs::read(&target_path).unwrap();
        assert_eq!(&on_disk[..image_len as usize], &data[..]);
        assert!(on_disk[image_len as usize..].iter().all(|&b| b == 0xa5));

        assert!(events.iter().any(|e| e.phase == FlashPhase::Writing));
        assert!(events.iter().any(|e| e.phase == FlashPhase::Verifying));
        assert_eq!(events.last().unwrap().phase, FlashPhase::Verifying);
        assert_eq!(events.last().unwrap().done_bytes, image_len);
        assert_eq!(events[0].done_bytes, CHUNK_SIZE as u64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_exact_offset_of_first_readback_mismatch() {
        let dir = temp_dir("mismatch");
        let image_len = (CHUNK_SIZE + 777) as u64;
        let data = pattern(image_len as usize);
        let image_path = dir.join("image.img");
        fs::write(&image_path, &data).unwrap();
        let target_path = dir.join("target.bin");
        fs::write(&target_path, vec![0u8; image_len as usize]).unwrap();

        let corrupt_at = CHUNK_SIZE as u64 + 123;
        let mut source = File::open(&image_path).unwrap();
        let mut target = CorruptingDisk {
            inner: FileRawDisk::new(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&target_path)
                    .unwrap(),
            ),
            corrupt_at,
        };

        let error = write_and_verify(&mut source, image_len, &mut target, &mut |_| {}, &|| false)
            .unwrap_err();
        assert!(
            matches!(error, FlashError::VerificationMismatch { offset } if offset == corrupt_at)
        );
        assert_eq!(error.code(), "verification_mismatch");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mismatch_in_first_chunk_reports_first_bad_byte() {
        let dir = temp_dir("mismatch-first");
        let image_len = 20_000u64;
        let data = pattern(image_len as usize);
        let image_path = dir.join("image.img");
        fs::write(&image_path, &data).unwrap();
        let target_path = dir.join("target.bin");
        fs::write(&target_path, vec![0u8; image_len as usize]).unwrap();

        let mut source = File::open(&image_path).unwrap();
        let mut target = CorruptingDisk {
            inner: FileRawDisk::new(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&target_path)
                    .unwrap(),
            ),
            corrupt_at: 4096,
        };
        let error = write_and_verify(&mut source, image_len, &mut target, &mut |_| {}, &|| false)
            .unwrap_err();
        assert!(matches!(
            error,
            FlashError::VerificationMismatch { offset: 4096 }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_before_writing_leaves_target_untouched() {
        let dir = temp_dir("cancel");
        let image_len = 8192u64;
        let image_path = dir.join("image.img");
        fs::write(&image_path, pattern(image_len as usize)).unwrap();
        let target_path = dir.join("target.bin");
        fs::write(&target_path, vec![0x5au8; image_len as usize]).unwrap();

        let cancel = AtomicBool::new(true);
        let mut source = File::open(&image_path).unwrap();
        let mut target = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );
        let error = write_and_verify(&mut source, image_len, &mut target, &mut |_| {}, &|| {
            cancel.load(Ordering::Relaxed)
        })
        .unwrap_err();
        assert!(matches!(error, FlashError::Cancelled));
        assert!(fs::read(&target_path).unwrap().iter().all(|&b| b == 0x5a));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_mid_write_stops_before_verification() {
        let dir = temp_dir("cancel-mid");
        let image_len = (CHUNK_SIZE * 3) as u64;
        let image_path = dir.join("image.img");
        fs::write(&image_path, pattern(CHUNK_SIZE * 2)).unwrap();
        let target_path = dir.join("target.bin");
        fs::write(&target_path, vec![0u8; image_len as usize]).unwrap();

        let cancel = AtomicBool::new(false);
        let mut source = File::open(&image_path).unwrap();
        let mut target = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );
        let error = write_and_verify(
            &mut source,
            image_len,
            &mut target,
            &mut |p| {
                if p.phase == FlashPhase::Writing && p.done_bytes >= CHUNK_SIZE as u64 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &|| cancel.load(Ordering::Relaxed),
        )
        .unwrap_err();
        assert!(matches!(error, FlashError::Cancelled));
        let on_disk = fs::read(&target_path).unwrap();
        assert!(on_disk[..CHUNK_SIZE].iter().any(|&b| b != 0));
        assert!(on_disk[CHUNK_SIZE * 2..].iter().all(|&b| b == 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_image_constraints() {
        assert!(matches!(
            validate_image_for_device(0, 100, true),
            Err(FlashError::EmptyImage)
        ));
        assert!(matches!(
            validate_image_for_device(50, 100, false),
            Err(FlashError::InvalidImage(_))
        ));
        assert!(matches!(
            validate_image_for_device(101, 100, true),
            Err(FlashError::ImageTooLarge { .. })
        ));
        assert!(validate_image_for_device(100, 100, true).is_ok());
    }

    #[test]
    fn empty_image_is_rejected() {
        let dir = temp_dir("empty");
        let image_path = dir.join("empty.img");
        fs::write(&image_path, b"").unwrap();
        let target_path = dir.join("target.bin");
        fs::write(&target_path, b"1234").unwrap();
        let mut source = File::open(&image_path).unwrap();
        let mut target = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );
        let error =
            write_and_verify(&mut source, 0, &mut target, &mut |_| {}, &|| false).unwrap_err();
        assert!(matches!(error, FlashError::EmptyImage));
        let _ = fs::remove_dir_all(&dir);
    }
}
