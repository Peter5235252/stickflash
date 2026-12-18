//! Minimal, deterministic MBR + FAT32 builder shared by Drive Restore and the
//! Windows ISO installer pipeline.
//!
//! StickFlash writes a classic MBR partition table with one active FAT32 LBA
//! partition (type 0x0C) starting at 1 MiB, and reserves the last 1 MiB so stale
//! GPT backup headers are erased. All structures needed to mount the volume are
//! written and later read back for verification.

use std::collections::HashSet;

use crate::error::{FlashError, Result};

pub(crate) const SECTOR_BYTES: u64 = 512;
pub(crate) const PARTITION_START_LBA: u64 = 2048;
pub(crate) const TAIL_RESERVED_SECTORS: u64 = 2048;
pub(crate) const RESERVED_SECTORS: u16 = 32;
pub(crate) const NUM_FATS: u8 = 2;
pub(crate) const MIN_FAT32_CLUSTERS: u32 = 65_525;
pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const FAT32_MAX_FILE_BYTES: u64 = u32::MAX as u64;

/// Fixed timestamp used for deterministic directory entries (2026-01-01 00:00:00).
const FIXED_DOS_DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;
const FIXED_DOS_TIME: u16 = 0;

#[derive(Clone, Debug)]
pub(crate) struct Fat32Layout {
    pub total_sectors: u64,
    pub partition_start_lba: u64,
    pub partition_sectors: u64,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub num_fats: u8,
    pub fat_size_sectors: u32,
    pub cluster_count: u32,
    pub volume_id: u32,
    pub label: [u8; 11],
}

impl Fat32Layout {
    pub(crate) fn new(capacity_bytes: u64, label: &str) -> Result<Self> {
        if capacity_bytes < 64 * MIB {
            return Err(FlashError::DeviceTooSmall {
                bytes: capacity_bytes,
            });
        }
        let total_sectors = capacity_bytes / SECTOR_BYTES;
        if total_sectors <= PARTITION_START_LBA + TAIL_RESERVED_SECTORS {
            return Err(FlashError::DeviceTooSmall {
                bytes: capacity_bytes,
            });
        }
        let partition_sectors = total_sectors - PARTITION_START_LBA - TAIL_RESERVED_SECTORS;
        if partition_sectors > u32::MAX as u64 {
            return Err(FlashError::Platform(
                "This drive is larger than the 2 TiB MBR limit and cannot be restored as FAT32."
                    .into(),
            ));
        }

        let sectors_per_cluster: u8 = if capacity_bytes <= 512 * MIB {
            1
        } else if capacity_bytes <= 8 * 1024 * MIB {
            8
        } else if capacity_bytes <= 32 * 1024 * MIB {
            16
        } else {
            64
        };

        // Solve FAT size and cluster count together. Each iteration is monotone,
        // so this converges in a handful of steps.
        let fat_bytes_for = |clusters: u64| ((clusters + 2) * 4).div_ceil(SECTOR_BYTES);
        let mut fat_size_sectors = 1u64;
        for _ in 0..32 {
            let data_sectors = partition_sectors
                .checked_sub(u64::from(RESERVED_SECTORS) + u64::from(NUM_FATS) * fat_size_sectors)
                .ok_or(FlashError::DeviceTooSmall {
                    bytes: capacity_bytes,
                })?;
            let clusters = data_sectors / u64::from(sectors_per_cluster);
            let needed = fat_bytes_for(clusters);
            if needed == fat_size_sectors {
                break;
            }
            fat_size_sectors = needed;
        }
        // Final consistency pass with the converged FAT size.
        let data_sectors = partition_sectors
            .checked_sub(u64::from(RESERVED_SECTORS) + u64::from(NUM_FATS) * fat_size_sectors)
            .ok_or(FlashError::DeviceTooSmall {
                bytes: capacity_bytes,
            })?;
        let mut cluster_count = data_sectors / u64::from(sectors_per_cluster);
        if fat_bytes_for(cluster_count) > fat_size_sectors {
            fat_size_sectors = fat_bytes_for(cluster_count);
            cluster_count = partition_sectors.saturating_sub(
                u64::from(RESERVED_SECTORS) + u64::from(NUM_FATS) * fat_size_sectors,
            ) / u64::from(sectors_per_cluster);
        }

        if cluster_count < u64::from(MIN_FAT32_CLUSTERS) || cluster_count > 0x0FFF_FFF5 {
            return Err(FlashError::DeviceTooSmall {
                bytes: capacity_bytes,
            });
        }
        let fat_size_sectors = u32::try_from(fat_size_sectors)
            .map_err(|_| FlashError::Platform("FAT size is out of range for this drive.".into()))?;
        if u64::from(fat_size_sectors) * SECTOR_BYTES < (cluster_count + 2) * 4 {
            return Err(FlashError::Platform(
                "Could not lay out the FAT32 tables on this drive.".into(),
            ));
        }

        let volume_id = 0x5354_464C ^ (capacity_bytes as u32).rotate_left(7);
        Ok(Self {
            total_sectors,
            partition_start_lba: PARTITION_START_LBA,
            partition_sectors,
            sectors_per_cluster,
            reserved_sectors: RESERVED_SECTORS,
            num_fats: NUM_FATS,
            fat_size_sectors,
            cluster_count: cluster_count as u32,
            volume_id,
            label: encode_label(label),
        })
    }

    pub(crate) fn cluster_bytes(&self) -> u64 {
        u64::from(self.sectors_per_cluster) * SECTOR_BYTES
    }

    pub(crate) fn partition_offset(&self) -> u64 {
        self.partition_start_lba * SECTOR_BYTES
    }

    pub(crate) fn reserved_bytes(&self) -> u64 {
        u64::from(self.reserved_sectors) * SECTOR_BYTES
    }

    pub(crate) fn fat_bytes(&self) -> u64 {
        u64::from(self.fat_size_sectors) * SECTOR_BYTES
    }

    pub(crate) fn fat1_offset(&self) -> u64 {
        self.partition_offset() + self.reserved_bytes()
    }

    pub(crate) fn fat2_offset(&self) -> u64 {
        self.fat1_offset() + self.fat_bytes()
    }

    pub(crate) fn data_offset(&self) -> u64 {
        self.fat1_offset() + u64::from(self.num_fats) * self.fat_bytes()
    }

    /// Byte offset of a cluster (cluster numbers start at 2).
    pub(crate) fn cluster_offset(&self, cluster: u32) -> u64 {
        self.data_offset() + u64::from(cluster.saturating_sub(2)) * self.cluster_bytes()
    }

    /// Start of the wiped tail area (last ~1 MiB), aligned down to 4 KiB so it
    /// can be read back with unbuffered/direct I/O.
    pub(crate) fn tail_offset(&self) -> u64 {
        (self.total_sectors * SECTOR_BYTES - TAIL_RESERVED_SECTORS * SECTOR_BYTES) & !4095
    }

    pub(crate) fn tail_bytes(&self) -> u64 {
        self.total_sectors * SECTOR_BYTES - self.tail_offset()
    }

    pub(crate) fn max_cluster(&self) -> u32 {
        self.cluster_count + 1
    }

    /// Classic MBR with one active FAT32 LBA partition. Boot code is zero; this
    /// is a data/restore layout and the Windows installer boots via UEFI.
    pub(crate) fn build_mbr(&self) -> Vec<u8> {
        let mut sector = vec![0u8; SECTOR_BYTES as usize];
        let disk_sig = self.volume_id ^ 0x7A6B_5C4D;
        sector[440..444].copy_from_slice(&disk_sig.to_le_bytes());
        let entry = &mut sector[446..462];
        entry[0] = 0x80; // active
        entry[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // LBA-only CHS start
        entry[4] = 0x0C; // FAT32 LBA
        entry[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // LBA-only CHS end
        entry[8..12].copy_from_slice(&(self.partition_start_lba as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&(self.partition_sectors as u32).to_le_bytes());
        sector[510] = 0x55;
        sector[511] = 0xAA;
        sector
    }

    /// 32 reserved sectors: FAT32 VBR, FSInfo, backup VBR (sector 6), backup
    /// FSInfo (sector 7).
    pub(crate) fn build_reserved(&self, used_clusters: u32, next_free_cluster: u32) -> Vec<u8> {
        let reserved_len = self.reserved_bytes() as usize;
        let mut region = vec![0u8; reserved_len];
        let vbr = self.build_vbr();
        region[..512].copy_from_slice(&vbr);
        region[512..1024].copy_from_slice(&self.build_fsinfo(used_clusters, next_free_cluster));
        region[6 * 512..7 * 512].copy_from_slice(&vbr);
        region[7 * 512..8 * 512]
            .copy_from_slice(&self.build_fsinfo(used_clusters, next_free_cluster));
        region
    }

    fn build_vbr(&self) -> [u8; 512] {
        let mut b = [0u8; 512];
        b[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"MSWIN4.1");
        put_u16(&mut b, 11, SECTOR_BYTES as u16);
        b[13] = self.sectors_per_cluster;
        put_u16(&mut b, 14, self.reserved_sectors);
        b[16] = self.num_fats;
        put_u16(&mut b, 17, 0); // root entry count (FAT32)
        put_u16(&mut b, 19, 0); // small sector count (FAT32)
        b[21] = 0xF8; // media descriptor: fixed disk
        put_u16(&mut b, 22, 0); // FAT16 size (FAT32)
        put_u16(&mut b, 24, 63); // sectors per track
        put_u16(&mut b, 26, 255); // heads
        put_u32(&mut b, 28, self.partition_start_lba as u32);
        put_u32(&mut b, 32, self.partition_sectors as u32);
        put_u32(&mut b, 36, self.fat_size_sectors);
        put_u16(&mut b, 40, 0); // extended flags
        put_u16(&mut b, 42, 0); // filesystem version
        put_u32(&mut b, 44, 2); // root directory cluster
        put_u16(&mut b, 48, 1); // FSInfo sector
        put_u16(&mut b, 50, 6); // backup boot sector
        // Bytes 52..64 are reserved.
        b[64] = 0x80; // drive number
        b[65] = 0; // reserved
        b[66] = 0x29; // extended boot signature
        put_u32(&mut b, 67, self.volume_id);
        b[71..82].copy_from_slice(&self.label);
        b[82..90].copy_from_slice(b"FAT32   ");
        // Boot code region is intentionally empty: this is not a BIOS boot sector.
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }

    fn build_fsinfo(&self, used_clusters: u32, next_free_cluster: u32) -> [u8; 512] {
        let mut b = [0u8; 512];
        put_u32(&mut b, 0, 0x4161_5252);
        put_u32(&mut b, 484, 0x6141_7272);
        let free = self.cluster_count.saturating_sub(used_clusters);
        put_u32(&mut b, 488, free);
        let next = if free == 0 {
            0xFFFF_FFFF
        } else {
            next_free_cluster.clamp(3, self.max_cluster())
        };
        put_u32(&mut b, 492, next);
        put_u32(&mut b, 508, 0xAA55_0000);
        b
    }

    /// FAT32 table header sector plus the chain entries for a contiguous run.
    /// The rest of the table is zero-filled by the writer.
    pub(crate) fn build_fat_prefix(&self, runs: &[(u32, u32)]) -> Vec<u8> {
        // Entries array large enough for every run's chain; callers write it at
        // the corresponding offset, so keep whole-table coordinates by patching
        // the caller's zeroed FAT in memory only when it fits; this helper is used
        // for the first sector (entries 0..128). Chain entries beyond 128 are
        // produced by `chain_entries`.
        let mut prefix = vec![0u8; 512];
        let _ = runs;
        put_u32(&mut prefix, 0, 0x0FFF_FFF8);
        put_u32(&mut prefix, 4, 0x0FFF_FFFF);
        prefix
    }

    /// Bytes to write at `fat_offset + first_cluster * 4` for a contiguous run.
    pub(crate) fn chain_entries(&self, first_cluster: u32, count: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(count as usize * 4);
        for i in 0..count {
            let cluster = first_cluster + i;
            let value = if i + 1 == count {
                0x0FFF_FFFF
            } else {
                (cluster + 1) & 0x0FFF_FFFF
            };
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }
}

pub(crate) fn encode_label(label: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    let cleaned: Vec<u8> = label
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(11)
        .collect::<String>()
        .into_bytes();
    if cleaned.is_empty() {
        out.copy_from_slice(b"STICKFLASH ");
    } else {
        out[..cleaned.len()].copy_from_slice(&cleaned);
    }
    out
}

fn put_u16(buffer: &mut [u8], offset: usize, value: u16) {
    buffer[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buffer: &mut [u8], offset: usize, value: u32) {
    buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

const SHORT_VALID: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789$%'-_@~`!(){}^#&";

fn is_short_char(byte: u8) -> bool {
    SHORT_VALID.contains(&byte)
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index + 1..]),
        _ => (name, ""),
    }
}

/// Produces a unique 8.3 short name for `name` within one directory.
pub(crate) fn make_short_name(name: &str, used: &mut HashSet<[u8; 11]>) -> [u8; 11] {
    let (base, ext) = split_name(name);
    let base_clean: String = base.to_ascii_uppercase();
    let ext_clean: String = ext.to_ascii_uppercase();
    let base_valid =
        !base_clean.is_empty() && base_clean.len() <= 8 && base_clean.bytes().all(is_short_char);
    let ext_valid = ext_clean.len() <= 3 && ext_clean.bytes().all(is_short_char);
    let make = |base_part: &str, ext_part: &str| -> [u8; 11] {
        let mut short = [b' '; 11];
        let b = base_part.as_bytes();
        let e = ext_part.as_bytes();
        short[..b.len().min(8)].copy_from_slice(&b[..b.len().min(8)]);
        short[8..8 + e.len().min(3)].copy_from_slice(&e[..e.len().min(3)]);
        short
    };
    if base_valid && ext_valid {
        let candidate = make(&base_clean, &ext_clean);
        if used.insert(candidate) {
            return candidate;
        }
    }

    let sanitize = |text: &str, limit: usize| -> String {
        let mapped: String = text
            .to_ascii_uppercase()
            .bytes()
            .map(|b| if is_short_char(b) { b as char } else { '_' })
            .collect();
        let trimmed = mapped.trim_matches(|c| c == '_' || c == '.' || c == ' ');
        trimmed.chars().take(limit).collect()
    };
    let base_seed = sanitize(base, 6);
    let base_seed = if base_seed.is_empty() {
        "FILE".to_string()
    } else {
        base_seed
    };
    let ext_seed = sanitize(ext, 3);
    for number in 1u32..=999_999 {
        let suffix = format!("~{number}");
        let keep = 8usize.saturating_sub(suffix.len());
        let seed: String = base_seed.chars().take(keep).collect();
        let candidate_base = format!("{seed}{suffix}");
        let candidate = make(&candidate_base, &ext_seed);
        if used.insert(candidate) {
            return candidate;
        }
    }
    // Practically unreachable.
    let fallback = make("FILE~999", &ext_seed);
    used.insert(fallback);
    fallback
}

pub(crate) fn lfn_checksum(short: &[u8; 11]) -> u8 {
    let mut sum: u8 = 0;
    for &byte in short {
        sum = sum.rotate_right(1).wrapping_add(byte);
    }
    sum
}

/// Encodes the long-file-name entries (in on-disk order, highest sequence first).
pub(crate) fn encode_lfn_entries(name: &str, short: &[u8; 11]) -> Vec<[u8; 32]> {
    let units: Vec<u16> = name.encode_utf16().take(255).collect();
    let count = units.len().div_ceil(13).max(1);
    let checksum = lfn_checksum(short);
    let mut entries = Vec::with_capacity(count);
    for sequence in (1..=count).rev() {
        let mut entry = [0u8; 32];
        entry[0] = sequence as u8 | if sequence == count { 0x40 } else { 0 };
        entry[11] = 0x0F; // long name + read-only/hidden/system
        entry[12] = 0;
        entry[13] = checksum;
        entry[26] = 0;
        entry[27] = 0;
        let start = (sequence - 1) * 13;
        for slot in 0..13 {
            let index = start + slot;
            let unit = if index < units.len() {
                units[index]
            } else if index == units.len() {
                0x0000
            } else {
                0xFFFF
            };
            let offset = match slot {
                0..=4 => 1 + slot * 2,
                5..=10 => 14 + (slot - 5) * 2,
                _ => 28 + (slot - 11) * 2,
            };
            entry[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        }
        entries.push(entry);
    }
    entries
}

/// Standard 8.3 directory entry.
pub(crate) fn encode_entry(short: &[u8; 11], attr: u8, first_cluster: u32, size: u32) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[..11].copy_from_slice(short);
    entry[11] = attr;
    entry[12] = 0; // NT reserved / lowercase flags
    // creation time tenths, creation time/date, access date
    entry[14..16].copy_from_slice(&FIXED_DOS_TIME.to_le_bytes());
    entry[16..18].copy_from_slice(&FIXED_DOS_DATE.to_le_bytes());
    entry[18..20].copy_from_slice(&FIXED_DOS_DATE.to_le_bytes());
    entry[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
    entry[22..24].copy_from_slice(&FIXED_DOS_TIME.to_le_bytes());
    entry[24..26].copy_from_slice(&FIXED_DOS_DATE.to_le_bytes());
    entry[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    entry
}

/// "." or ".." directory entry (cluster may be 0 for ".." pointing at root).
pub(crate) fn encode_dot_entry(name: &[u8; 11], first_cluster: u32) -> [u8; 32] {
    encode_entry(name, 0x10, first_cluster, 0)
}

pub(crate) fn encode_volume_label(label: &[u8; 11]) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[..11].copy_from_slice(label);
    entry[11] = 0x08;
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_valid_geometry_for_common_stick_sizes() {
        let cases = [
            (64 * MIB, 1u8, true),
            (512 * MIB, 1, true),
            (2 * 1024 * MIB, 8, true),
            (16 * 1024 * MIB, 16, true),
            (64 * 1024 * MIB, 64, true),
            (256 * 1024 * MIB, 64, true),
        ];
        for (capacity, expected_spc, should_pass) in cases {
            let result = Fat32Layout::new(capacity, "STICKFLASH");
            if should_pass {
                let layout = result.unwrap_or_else(|e| panic!("capacity {capacity} failed: {e}"));
                assert_eq!(
                    layout.sectors_per_cluster, expected_spc,
                    "capacity {capacity}"
                );
                assert!(layout.cluster_count >= MIN_FAT32_CLUSTERS);
                assert_eq!(layout.num_fats, 2);
                assert!(
                    layout.fat1_offset() + 2 * layout.fat_bytes() + layout.cluster_bytes()
                        <= layout.tail_offset()
                );
                assert_eq!(layout.tail_offset() % 4096, 0);
                assert!(layout.tail_bytes() >= 1024 * 1024);
                assert!(
                    u64::from(layout.fat_size_sectors) * 512
                        >= (u64::from(layout.cluster_count) + 2) * 4
                );
            } else {
                assert!(result.is_err());
            }
        }
        assert!(matches!(
            Fat32Layout::new(32 * MIB, "STICKFLASH"),
            Err(FlashError::DeviceTooSmall { .. })
        ));
    }

    #[test]
    fn builds_mbr_and_vbr_signatures() {
        let layout = Fat32Layout::new(1024 * MIB, "STICKFLASH").unwrap();
        let mbr = layout.build_mbr();
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);
        assert_eq!(mbr[446], 0x80);
        assert_eq!(mbr[450], 0x0C);
        assert_eq!(u32::from_le_bytes(mbr[454..458].try_into().unwrap()), 2048);
        assert_eq!(
            u32::from_le_bytes(mbr[458..462].try_into().unwrap()),
            layout.partition_sectors as u32
        );

        let reserved = layout.build_reserved(1, 3);
        assert_eq!(reserved.len(), 32 * 512);
        assert_eq!(&reserved[510..512], &[0x55, 0xAA]);
        assert_eq!(
            u16::from_le_bytes(reserved[11..13].try_into().unwrap()),
            512
        );
        assert_eq!(reserved[13], layout.sectors_per_cluster);
        assert_eq!(u16::from_le_bytes(reserved[14..16].try_into().unwrap()), 32);
        assert_eq!(reserved[16], 2);
        assert_eq!(
            u32::from_le_bytes(reserved[32..36].try_into().unwrap()),
            layout.partition_sectors as u32
        );
        assert_eq!(
            u32::from_le_bytes(reserved[36..40].try_into().unwrap()),
            layout.fat_size_sectors
        );
        assert_eq!(u32::from_le_bytes(reserved[44..48].try_into().unwrap()), 2);
        assert_eq!(&reserved[71..82], b"STICKFLASH ");
        assert_eq!(&reserved[82..90], b"FAT32   ");
        // Backup boot sector and FSInfo mirror.
        assert_eq!(&reserved[6 * 512..7 * 512], &reserved[..512]);
        assert_eq!(&reserved[7 * 512..8 * 512], &reserved[512..1024]);
        // FSInfo signatures and values.
        assert_eq!(
            u32::from_le_bytes(reserved[512..516].try_into().unwrap()),
            0x4161_5252
        );
        assert_eq!(
            u32::from_le_bytes(reserved[512 + 484..512 + 488].try_into().unwrap()),
            0x6141_7272
        );
        assert_eq!(
            u32::from_le_bytes(reserved[512 + 488..512 + 492].try_into().unwrap()),
            layout.cluster_count - 1
        );
        assert_eq!(
            u32::from_le_bytes(reserved[512 + 492..512 + 496].try_into().unwrap()),
            3
        );
        assert_eq!(
            u32::from_le_bytes(reserved[512 + 508..512 + 512].try_into().unwrap()),
            0xAA55_0000
        );
    }

    #[test]
    fn fat_chain_entries_point_to_next_cluster_and_eoc() {
        let layout = Fat32Layout::new(1024 * MIB, "STICKFLASH").unwrap();
        let chain = layout.chain_entries(10, 4);
        assert_eq!(chain.len(), 16);
        assert_eq!(u32::from_le_bytes(chain[0..4].try_into().unwrap()), 11);
        assert_eq!(u32::from_le_bytes(chain[4..8].try_into().unwrap()), 12);
        assert_eq!(u32::from_le_bytes(chain[8..12].try_into().unwrap()), 13);
        assert_eq!(
            u32::from_le_bytes(chain[12..16].try_into().unwrap()),
            0x0FFF_FFFF
        );
        let prefix = layout.build_fat_prefix(&[]);
        assert_eq!(
            u32::from_le_bytes(prefix[0..4].try_into().unwrap()),
            0x0FFF_FFF8
        );
        assert_eq!(
            u32::from_le_bytes(prefix[4..8].try_into().unwrap()),
            0x0FFF_FFFF
        );
    }

    #[test]
    fn generates_unique_short_names_and_lfn_checksums() {
        let mut used = HashSet::new();
        assert_eq!(&make_short_name("bootmgr", &mut used), b"BOOTMGR    ");
        assert_eq!(&make_short_name("install.wim", &mut used), b"INSTALL WIM");
        let a = make_short_name("Very Long File Name One.txt", &mut used);
        let b = make_short_name("Very Long File Name Two.txt", &mut used);
        assert_ne!(a, b);
        assert_eq!(&a[8..], b"TXT");
        assert!(a[..8].contains(&b'~'));
        assert_eq!(used.len(), 4);

        let short = *b"INSTALL WIM";
        let entries = encode_lfn_entries("install.wim", &short);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0][0], 0x40 | 1);
        assert_eq!(entries[0][11], 0x0F);
        assert_eq!(entries[0][13], lfn_checksum(&short));
        let long = encode_lfn_entries("Long installer name.swm", &short);
        assert_eq!(long.len(), 2);
        assert_eq!(long[0][0], 0x40 | 2);
        assert_eq!(long[1][0], 1);

        let dot = encode_dot_entry(b".          ", 2);
        assert_eq!(dot[11], 0x10);
        assert_eq!(u16::from_le_bytes(dot[26..28].try_into().unwrap()), 2);
        let label = encode_volume_label(b"STICKFLASH ");
        assert_eq!(label[11], 0x08);
    }
}
