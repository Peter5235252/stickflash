//! One-click "Un-brick / Restore Drive" implementation.
//!
//! Rebuilds a clean, mountable MBR + FAT32 filesystem directly on a removable
//! USB drive: wipes stale MBR/GPT headers, writes a fresh partition table,
//! FAT32 VBR/FSInfo/backup sectors, zeroed FATs, and an empty root directory.
//! Every structure written is read back and compared before success is reported.

use std::time::{Duration, Instant};

use crate::error::{FlashError, Result};
use crate::fat32::{Fat32Layout, MIB, encode_volume_label};
use crate::flash::{CHUNK_SIZE, FlashPhase, FlashProgress, RawDisk};

pub const RESTORE_LABEL: &str = "STICKFLASH";
const ALIGN: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreResult {
    pub metadata_bytes_written: u64,
    pub elapsed: Duration,
    pub capacity_bytes: u64,
    pub cluster_bytes: u64,
    pub partition_bytes: u64,
}

/// Writes a byte slice in chunks of at most 4 MiB, reporting progress and
/// honoring cancellation between chunks.
pub(crate) fn write_region(
    raw: &mut dyn RawDisk,
    offset: u64,
    bytes: &[u8],
    counter: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut written = 0usize;
    while written < bytes.len() {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let len = (bytes.len() - written).min(CHUNK_SIZE);
        raw.write_all_at(offset + written as u64, &bytes[written..written + len])?;
        written += len;
        counter(len as u64);
    }
    Ok(())
}

/// Reads back a byte region with 4 KiB-aligned unbuffered reads and compares
/// it byte-for-byte with `expected`. Reports the absolute offset of the first
/// differing byte.
pub(crate) fn verify_region(
    raw: &mut dyn RawDisk,
    offset: u64,
    expected: &[u8],
    counter: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut consumed = 0usize;
    while consumed < expected.len() {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let position = offset + consumed as u64;
        let aligned_start = position & !(ALIGN - 1);
        let delta = (position - aligned_start) as usize;
        let max_take = CHUNK_SIZE - delta;
        let take = (expected.len() - consumed).min(max_take);
        let read_len = (delta + take).div_ceil(ALIGN as usize) * ALIGN as usize;
        let mut buffer = vec![0u8; read_len];
        raw.read_exact_at(aligned_start, &mut buffer)?;
        let got = &buffer[delta..delta + take];
        let want = &expected[consumed..consumed + take];
        if let Some(index) = got.iter().zip(want).position(|(a, b)| a != b) {
            return Err(FlashError::VerificationMismatch {
                offset: position + index as u64,
            });
        }
        consumed += take;
        counter(take as u64);
    }
    Ok(())
}

/// Internal helper to share the exact metadata layout between restore and the
/// Windows ISO pipeline.
pub(crate) struct EmptyFat32Metadata {
    pub layout: Fat32Layout,
    pub first_mib: Vec<u8>,
    pub tail: Vec<u8>,
    pub reserved: Vec<u8>,
    pub fat: Vec<u8>,
    pub root: Vec<u8>,
}

pub(crate) fn build_empty_fat32_metadata(
    capacity_bytes: u64,
    label: &str,
) -> Result<EmptyFat32Metadata> {
    let layout = Fat32Layout::new(capacity_bytes, label)?;

    let mut first_mib = vec![0u8; MIB as usize];
    first_mib[..512].copy_from_slice(&layout.build_mbr());

    let tail = vec![0u8; layout.tail_bytes() as usize];
    let reserved = layout.build_reserved(1, 3);

    // FAT[0] = media/EOC, FAT[1] = clean-shutdown EOC, FAT[2] = EOC (root dir).
    let mut fat = vec![0u8; layout.fat_bytes() as usize];
    fat[..512].copy_from_slice(&layout.build_fat_prefix(&[]));
    fat[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());

    let mut root = vec![0u8; layout.cluster_bytes() as usize];
    root[..32].copy_from_slice(&encode_volume_label(&layout.label));

    Ok(EmptyFat32Metadata {
        layout,
        first_mib,
        tail,
        reserved,
        fat,
        root,
    })
}

/// Writes and verifies a clean, empty MBR/FAT32 filesystem on `raw`.
pub(crate) fn write_clean_fat32(
    raw: &mut dyn RawDisk,
    capacity_bytes: u64,
    label: &str,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<RestoreResult> {
    let started = Instant::now();
    let meta = build_empty_fat32_metadata(capacity_bytes, label)?;
    let layout = &meta.layout;

    let total_work = meta.first_mib.len() as u64
        + meta.tail.len() as u64
        + meta.reserved.len() as u64
        + 2 * meta.fat.len() as u64
        + meta.root.len() as u64;

    // Writing phase.
    let mut done_write = 0u64;
    {
        let mut counter = |delta: u64| {
            done_write += delta;
            progress(FlashProgress {
                phase: FlashPhase::Writing,
                done_bytes: done_write,
                total_bytes: total_work,
            });
        };
        write_region(raw, 0, &meta.first_mib, &mut counter, cancelled)?;
        write_region(
            raw,
            layout.tail_offset(),
            &meta.tail,
            &mut counter,
            cancelled,
        )?;
        write_region(
            raw,
            layout.partition_offset(),
            &meta.reserved,
            &mut counter,
            cancelled,
        )?;
        write_region(
            raw,
            layout.fat1_offset(),
            &meta.fat,
            &mut counter,
            cancelled,
        )?;
        write_region(
            raw,
            layout.fat2_offset(),
            &meta.fat,
            &mut counter,
            cancelled,
        )?;
        write_region(
            raw,
            layout.cluster_offset(2),
            &meta.root,
            &mut counter,
            cancelled,
        )?;
    }

    raw.sync()?;
    if cancelled() {
        return Err(FlashError::Cancelled);
    }
    raw.begin_verify()?;

    // Verification phase: uncached read-back of every byte written above.
    let mut done_verify = 0u64;
    {
        let mut counter = |delta: u64| {
            done_verify += delta;
            progress(FlashProgress {
                phase: FlashPhase::Verifying,
                done_bytes: done_verify,
                total_bytes: total_work,
            });
        };
        verify_region(raw, 0, &meta.first_mib, &mut counter, cancelled)?;
        verify_region(
            raw,
            layout.tail_offset(),
            &meta.tail,
            &mut counter,
            cancelled,
        )?;
        verify_region(
            raw,
            layout.partition_offset(),
            &meta.reserved,
            &mut counter,
            cancelled,
        )?;
        verify_region(
            raw,
            layout.fat1_offset(),
            &meta.fat,
            &mut counter,
            cancelled,
        )?;
        verify_region(
            raw,
            layout.fat2_offset(),
            &meta.fat,
            &mut counter,
            cancelled,
        )?;
        verify_region(
            raw,
            layout.cluster_offset(2),
            &meta.root,
            &mut counter,
            cancelled,
        )?;
    }

    Ok(RestoreResult {
        metadata_bytes_written: total_work,
        elapsed: started.elapsed(),
        capacity_bytes,
        cluster_bytes: layout.cluster_bytes(),
        partition_bytes: layout.partition_sectors * 512,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::FileRawDisk;
    use std::fs::{self, File, OpenOptions};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    const TEST_CAPACITY: u64 = 128 * 1024 * 1024;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stickflash-restore-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_target(dir: &std::path::Path) -> (PathBuf, FileRawDisk) {
        let path = dir.join("target.bin");
        let file = File::create(&path).unwrap();
        file.set_len(TEST_CAPACITY).unwrap();
        drop(file);
        let disk = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
        );
        (path, disk)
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
                out[(self.corrupt_at - offset) as usize] ^= 0x01;
            }
            Ok(())
        }
    }

    #[test]
    fn restores_clean_mbr_and_fat32_metadata() {
        let dir = temp_dir("success");
        let (path, mut disk) = make_target(&dir);
        let mut events = Vec::new();
        let result = write_clean_fat32(
            &mut disk,
            TEST_CAPACITY,
            RESTORE_LABEL,
            &mut |p| events.push(p),
            &|| false,
        )
        .unwrap();
        assert_eq!(result.capacity_bytes, TEST_CAPACITY);
        assert!(events.iter().any(|e| e.phase == FlashPhase::Writing));
        assert!(events.iter().any(|e| e.phase == FlashPhase::Verifying));

        let layout = Fat32Layout::new(TEST_CAPACITY, RESTORE_LABEL).unwrap();
        let bytes = fs::read(&path).unwrap();
        // MBR partition entry.
        assert_eq!(&bytes[510..512], &[0x55, 0xAA]);
        assert_eq!(bytes[446], 0x80);
        assert_eq!(bytes[450], 0x0C);
        let part_start = u32::from_le_bytes(bytes[454..458].try_into().unwrap()) as u64;
        let part_sectors = u32::from_le_bytes(bytes[458..462].try_into().unwrap()) as u64;
        assert_eq!(part_start, 2048);
        assert_eq!(part_sectors * 512, result.partition_bytes);
        // Old boot code area wiped.
        assert!(bytes[512..2048].iter().all(|&b| b == 0));
        // VBR.
        let vbr = layout.partition_offset() as usize;
        assert_eq!(&bytes[vbr..vbr + 3], &[0xEB, 0x58, 0x90]);
        assert_eq!(&bytes[vbr + 71..vbr + 82], b"STICKFLASH ");
        assert_eq!(&bytes[vbr + 82..vbr + 90], b"FAT32   ");
        assert_eq!(&bytes[vbr + 510..vbr + 512], &[0x55, 0xAA]);
        // Backup VBR.
        assert_eq!(&bytes[vbr..vbr + 512], &bytes[vbr + 6 * 512..vbr + 7 * 512]);
        // FAT1 and FAT2 headers and root cluster EOC.
        for fat_offset in [layout.fat1_offset() as usize, layout.fat2_offset() as usize] {
            assert_eq!(
                u32::from_le_bytes(bytes[fat_offset..fat_offset + 4].try_into().unwrap()),
                0x0FFF_FFF8
            );
            assert_eq!(
                u32::from_le_bytes(bytes[fat_offset + 4..fat_offset + 8].try_into().unwrap()),
                0x0FFF_FFFF
            );
            assert_eq!(
                u32::from_le_bytes(bytes[fat_offset + 8..fat_offset + 12].try_into().unwrap()),
                0x0FFF_FFFF
            );
            assert_eq!(
                u32::from_le_bytes(bytes[fat_offset + 12..fat_offset + 16].try_into().unwrap()),
                0
            );
        }
        // Root cluster holds the volume label entry.
        let root = layout.cluster_offset(2) as usize;
        assert_eq!(&bytes[root..root + 11], b"STICKFLASH ");
        assert_eq!(bytes[root + 11], 0x08);
        // Stale tail (potential backup GPT) is zeroed.
        let tail = layout.tail_offset() as usize;
        assert!(bytes[tail..].iter().all(|&b| b == 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_readback_corruption_during_restore() {
        let dir = temp_dir("mismatch");
        let (path, inner) = make_target(&dir);
        let layout = Fat32Layout::new(TEST_CAPACITY, RESTORE_LABEL).unwrap();
        let corrupt_at = layout.partition_offset() + 510;
        let mut disk = CorruptingDisk { inner, corrupt_at };
        let error = write_clean_fat32(
            &mut disk,
            TEST_CAPACITY,
            RESTORE_LABEL,
            &mut |_| {},
            &|| false,
        )
        .unwrap_err();
        assert!(
            matches!(error, FlashError::VerificationMismatch { offset } if offset == corrupt_at)
        );
        drop(disk);
        let _ = fs::remove_dir_all(&dir);
        let _ = path;
    }

    #[test]
    fn restore_honours_cancellation() {
        let dir = temp_dir("cancel");
        let (_path, mut disk) = make_target(&dir);
        let cancel = AtomicBool::new(true);
        let error = write_clean_fat32(
            &mut disk,
            TEST_CAPACITY,
            RESTORE_LABEL,
            &mut |_| {},
            &|| cancel.load(Ordering::Relaxed),
        )
        .unwrap_err();
        assert!(matches!(error, FlashError::Cancelled));
        let _ = fs::remove_dir_all(&dir);
    }
}
