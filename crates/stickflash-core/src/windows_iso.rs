//! True Windows installer ISO support for Windows, macOS, and Linux hosts.
//!
//! Windows install media cannot be produced by raw-writing a UDF ISO: UEFI
//! firmware expects a FAT32 filesystem, and a 32-bit FAT directory entry limits
//! files to 4 GiB. This module therefore:
//!
//! 1. reads the ISO's UDF filesystem directly (pure Rust, no mounted drive),
//! 2. verifies it is a Windows installer (sources/boot.wim + install image),
//! 3. adds the UEFI fallback loader path when the ISO only ships bootmgfw.efi,
//! 4. splits `sources/install.wim` into `.swm` parts when it exceeds 3.8 GB
//!    (wimlib-imagex, or DISM on Windows),
//! 5. builds an MBR + FAT32 filesystem containing the installer, and
//! 6. reads every written byte (metadata and files) back and compares it with
//!    the ISO content.
//!
//! The result boots on UEFI systems (including Secure Boot, because the copied
//! boot manager and boot image are Microsoft-signed). Legacy BIOS boot code is
//! intentionally not installed; see README for firmware requirements.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hadris_fs::sync::Volume;
use hadris_fs::{MountOptions, OpenOptions};
use hadris_iso::sync::IsoFs;
use hadris_storage::host::FileDevice;
use hadris_udf::sync::UdfFs;
use serde::{Deserialize, Serialize};

use crate::error::{FlashError, Result};
use crate::fat32::{
    FAT32_MAX_FILE_BYTES, Fat32Layout, MIB, encode_dot_entry, encode_entry, encode_lfn_entries,
    encode_volume_label, make_short_name,
};
use crate::flash::{CHUNK_SIZE, FlashPhase, FlashProgress, RawDisk};
use crate::restore::{verify_region, write_region};

type UdfVolume = Volume<UdfFs<FileDevice>>;
type IsoVolume = Volume<IsoFs<FileDevice>>;

/// A read-only optical volume, mounted as UDF when present (Windows 8/10/11)
/// or ISO 9660/Joliet otherwise (older Windows installers and Linux ISOs).
enum OpticalVolume {
    Udf(UdfVolume),
    Iso(IsoVolume),
}

struct OwnedEntry {
    name: Vec<u8>,
    is_dir: bool,
    is_file: bool,
    size: u64,
}

impl OpticalVolume {
    fn open(path: &Path) -> Option<Self> {
        if let Some(volume) = open_udf_volume(path) {
            return Some(Self::Udf(volume));
        }
        let device = FileDevice::open(path).ok()?;
        let iso = IsoFs::mount(device, MountOptions::new()).ok()?;
        Some(Self::Iso(Volume::new(iso)))
    }

    fn list(&self, path: &str) -> std::result::Result<Vec<OwnedEntry>, String> {
        match self {
            Self::Udf(volume) => {
                let listing = volume
                    .read_dir(path.as_bytes())
                    .map_err(|error| error.to_string())?;
                let mut entries = Vec::new();
                for entry in listing {
                    let entry = entry.map_err(|error| error.to_string())?;
                    entries.push(OwnedEntry {
                        name: entry.name().as_bytes().to_vec(),
                        is_dir: entry.file_type().is_dir(),
                        is_file: entry.file_type().is_file(),
                        size: entry.metadata().len(),
                    });
                }
                Ok(entries)
            }
            Self::Iso(volume) => {
                let listing = volume
                    .read_dir(path.as_bytes())
                    .map_err(|error| error.to_string())?;
                let mut entries = Vec::new();
                for entry in listing {
                    let entry = entry.map_err(|error| error.to_string())?;
                    entries.push(OwnedEntry {
                        name: entry.name().as_bytes().to_vec(),
                        is_dir: entry.file_type().is_dir(),
                        is_file: entry.file_type().is_file(),
                        size: entry.metadata().len(),
                    });
                }
                Ok(entries)
            }
        }
    }

    fn open_file(&self, path: &str) -> std::result::Result<Box<dyn Read + '_>, String> {
        match self {
            Self::Udf(volume) => {
                let file = volume
                    .open(path.as_bytes(), OpenOptions::new().read())
                    .map_err(|error| error.to_string())?;
                Ok(Box::new(file))
            }
            Self::Iso(volume) => {
                let file = volume
                    .open(path.as_bytes(), OpenOptions::new().read())
                    .map_err(|error| error.to_string())?;
                Ok(Box::new(file))
            }
        }
    }
}

/// `wimlib split` / DISM `/FileSize` target. Kept comfortably below 4 GiB so
/// each part fits a FAT32 file even with filesystem overhead.
pub const WIM_PART_SIZE_MIB: u32 = 3800;
const WIM_SPLIT_THRESHOLD: u64 = 3_800_000_000;
const MAX_TREE_DEPTH: usize = 32;

/// A summary of a detected Windows installer ISO.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsIsoInfo {
    /// "wim", "esd", or "swm" depending on the install image(s) in the ISO.
    pub install_kind: String,
    /// Size of the install image (or sum of all `.swm` parts).
    pub install_image_bytes: u64,
    /// True when `sources/install.wim` is larger than 3.8 GB and must be split.
    pub needs_wim_split: bool,
    /// Total bytes of all files that will be copied to the USB drive.
    pub content_bytes: u64,
    pub file_count: u64,
    pub directory_count: u64,
    /// First non-install.wim file that exceeds the FAT32 4 GiB file limit, if any.
    pub other_oversized_file: Option<String>,
}

#[derive(Clone, Debug)]
enum IsoNode {
    Dir {
        name: String,
        children: Vec<IsoNode>,
    },
    File {
        name: String,
        size: u64,
        iso_path: String,
    },
}

impl IsoNode {
    fn name(&self) -> &str {
        match self {
            IsoNode::Dir { name, .. } | IsoNode::File { name, .. } => name,
        }
    }
}

#[derive(Clone, Debug)]
enum FileSource {
    Iso { iso_path: String },
    Disk { path: PathBuf },
}

#[derive(Clone, Debug)]
struct FatFile {
    name: String,
    size: u64,
    source: FileSource,
    first_cluster: u32,
    clusters: u32,
}

#[derive(Clone, Debug)]
struct FatDir {
    name: String,
    first_cluster: u32,
    clusters: u32,
    dirs: Vec<FatDir>,
    files: Vec<FatFile>,
}

impl FatDir {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            first_cluster: 0,
            clusters: 0,
            dirs: Vec::new(),
            files: Vec::new(),
        }
    }
}

struct FileRun {
    offset: u64,
    size: u64,
    source: FileSource,
    iso_path: String,
}

/// Removes the temporary extraction folder when dropped.
struct TempDir {
    path: PathBuf,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_temp_dir() -> Result<TempDir> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = env::temp_dir().join(format!("stickflash-wim-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&path)
        .map_err(|e| FlashError::io("creating a temporary folder for install.wim", e))?;
    Ok(TempDir { path })
}

fn iso_error(context: impl Into<String>, detail: impl std::fmt::Display) -> FlashError {
    FlashError::Iso(format!("{}: {detail}", context.into()))
}

fn open_udf_volume(path: &Path) -> Option<UdfVolume> {
    let device = FileDevice::open(path).ok()?;
    let udf = UdfFs::mount(device, MountOptions::new()).ok()?;
    Some(Volume::new(udf))
}

fn sanitize_name(raw: &[u8]) -> String {
    let decoded = String::from_utf8_lossy(raw);
    let cleaned: String = decoded
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();
    let cleaned = cleaned.trim_end_matches(['.', ' ']).trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_".to_string()
    } else {
        cleaned.chars().take(255).collect()
    }
}

fn scan_directory(volume: &OpticalVolume, path: &str, depth: usize) -> Result<Vec<IsoNode>> {
    if depth > MAX_TREE_DEPTH {
        return Err(FlashError::Iso(format!(
            "ISO directory nesting exceeds {MAX_TREE_DEPTH} levels"
        )));
    }
    let listing = volume
        .list(path)
        .map_err(|error| iso_error(format!("reading ISO directory {path}"), error))?;
    let mut children = Vec::new();
    for entry in listing {
        let name = sanitize_name(&entry.name);
        if name == "_" && (entry.name == b"." || entry.name == b"..") {
            continue;
        }
        let child_path = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        if entry.is_dir {
            let nested = scan_directory(volume, &child_path, depth + 1)?;
            children.push(IsoNode::Dir {
                name,
                children: nested,
            });
        } else if entry.is_file {
            children.push(IsoNode::File {
                name,
                size: entry.size,
                iso_path: child_path,
            });
        }
        // Symlinks and special files do not exist in Windows install ISOs and
        // cannot be represented meaningfully on FAT32; skip them.
    }
    children.sort_by(|a, b| {
        a.name()
            .to_ascii_lowercase()
            .cmp(&b.name().to_ascii_lowercase())
            .then_with(|| a.name().cmp(b.name()))
    });
    Ok(children)
}

fn find_child<'a>(nodes: &'a [IsoNode], name: &str) -> Option<&'a IsoNode> {
    nodes
        .iter()
        .find(|node| node.name().eq_ignore_ascii_case(name))
}

fn path_parts(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn find_file<'a>(nodes: &'a [IsoNode], path: &str) -> Option<&'a IsoNode> {
    let mut parts = path_parts(path).peekable();
    let mut current = nodes;
    while let Some(part) = parts.next() {
        let node = find_child(current, part)?;
        if parts.peek().is_none() {
            return matches!(node, IsoNode::File { .. }).then_some(node);
        }
        match node {
            IsoNode::Dir { children, .. } => current = children,
            IsoNode::File { .. } => return None,
        }
    }
    None
}

fn ensure_dir<'a>(nodes: &'a mut Vec<IsoNode>, name: &str) -> &'a mut Vec<IsoNode> {
    if let Some(index) = nodes.iter().position(|node| {
        node.name().eq_ignore_ascii_case(name) && matches!(node, IsoNode::Dir { .. })
    }) {
        return match &mut nodes[index] {
            IsoNode::Dir { children, .. } => children,
            _ => unreachable!(),
        };
    }
    nodes.push(IsoNode::Dir {
        name: name.to_string(),
        children: Vec::new(),
    });
    let index = nodes.len() - 1;
    match &mut nodes[index] {
        IsoNode::Dir { children, .. } => children,
        _ => unreachable!(),
    }
}

fn sort_tree(nodes: &mut [IsoNode]) {
    nodes.sort_by(|a, b| {
        a.name()
            .to_ascii_lowercase()
            .cmp(&b.name().to_ascii_lowercase())
            .then_with(|| a.name().cmp(b.name()))
    });
    for node in nodes.iter_mut() {
        if let IsoNode::Dir { children, .. } = node {
            sort_tree(children);
        }
    }
}

fn efi_fallback_target(nodes: &[IsoNode]) -> Option<&'static str> {
    let has_x64 = find_file(nodes, "efi/boot/bootx64.efi").is_some();
    let has_arm64 = find_file(nodes, "efi/boot/bootaa64.efi").is_some();
    if has_x64 || has_arm64 {
        return None;
    }
    let has_bootmgfw = find_file(nodes, "efi/microsoft/boot/bootmgfw.efi").is_some();
    has_bootmgfw.then_some("bootx64.efi")
}

/// Adds EFI/BOOT/BOOTX64.EFI (a copy of the Microsoft-signed boot manager) when
/// an ISO only ships EFI/Microsoft/Boot/bootmgfw.efi. UEFI firmware looks for
/// the fallback path on removable media.
fn ensure_efi_fallback(nodes: &mut Vec<IsoNode>) -> Result<()> {
    if efi_fallback_target(nodes).is_none() {
        return Ok(());
    }
    let size = match find_file(nodes, "efi/microsoft/boot/bootmgfw.efi") {
        Some(IsoNode::File { size, .. }) => *size,
        _ => return Ok(()),
    };
    let efi = ensure_dir(nodes, "efi");
    let boot = ensure_dir(efi, "boot");
    if find_child(boot, "bootx64.efi").is_none() {
        boot.push(IsoNode::File {
            name: "bootx64.efi".to_string(),
            size,
            iso_path: "/efi/microsoft/boot/bootmgfw.efi".to_string(),
        });
    }
    sort_tree(nodes);
    Ok(())
}

struct TreeStats {
    content_bytes: u64,
    file_count: u64,
    directory_count: u64,
    oversized: Vec<(String, u64)>,
}

fn tree_stats(nodes: &[IsoNode], prefix: &str, stats: &mut TreeStats) {
    for node in nodes {
        match node {
            IsoNode::Dir { name, children } => {
                stats.directory_count += 1;
                let next = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                tree_stats(children, &next, stats);
            }
            IsoNode::File { name, size, .. } => {
                stats.file_count += 1;
                stats.content_bytes = stats.content_bytes.saturating_add(*size);
                if *size > FAT32_MAX_FILE_BYTES {
                    let path = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    stats.oversized.push((path, *size));
                }
            }
        }
    }
}

struct Markers {
    install_kind: String,
    install_bytes: u64,
    install_path: String,
    needs_split: bool,
}

fn detect_windows_markers(nodes: &[IsoNode]) -> Option<Markers> {
    // A Windows installer always has sources/boot.wim plus an install image.
    let boot_wim = find_file(nodes, "sources/boot.wim")?;
    if !matches!(boot_wim, IsoNode::File { .. }) {
        return None;
    }
    let has_uefi = find_file(nodes, "efi/microsoft/boot/bootmgfw.efi").is_some()
        || find_file(nodes, "efi/boot/bootx64.efi").is_some()
        || find_file(nodes, "efi/boot/bootaa64.efi").is_some();
    if !has_uefi {
        return None;
    }

    if let Some(IsoNode::File { size, .. }) = find_file(nodes, "sources/install.wim") {
        return Some(Markers {
            install_kind: "wim".to_string(),
            install_bytes: *size,
            install_path: "sources/install.wim".to_string(),
            needs_split: *size > WIM_SPLIT_THRESHOLD,
        });
    }
    if let Some(IsoNode::File { size, .. }) = find_file(nodes, "sources/install.esd") {
        return Some(Markers {
            install_kind: "esd".to_string(),
            install_bytes: *size,
            install_path: "sources/install.esd".to_string(),
            needs_split: false,
        });
    }
    // Already-split install media (install.swm, install2.swm, ...).
    let sources = match find_child(nodes, "sources")? {
        IsoNode::Dir { children, .. } => children,
        _ => return None,
    };
    let mut swm_bytes = 0u64;
    let mut found_swm = false;
    for node in sources {
        if let IsoNode::File { name, size, .. } = node {
            let lower = name.to_ascii_lowercase();
            if lower == "install.swm" || (lower.starts_with("install") && lower.ends_with(".swm")) {
                found_swm = true;
                swm_bytes = swm_bytes.saturating_add(*size);
            }
        }
    }
    if found_swm {
        return Some(Markers {
            install_kind: "swm".to_string(),
            install_bytes: swm_bytes,
            install_path: "sources/install.swm".to_string(),
            needs_split: false,
        });
    }
    None
}

fn analyze_tree(nodes: &[IsoNode]) -> Option<WindowsIsoInfo> {
    let markers = detect_windows_markers(nodes)?;
    let mut stats = TreeStats {
        content_bytes: 0,
        file_count: 0,
        directory_count: 0,
        oversized: Vec::new(),
    };
    tree_stats(nodes, "", &mut stats);
    // install.wim is handled via splitting; anything else over 4 GiB is fatal.
    let install_lower = markers.install_path.to_ascii_lowercase();
    let other_oversized_file = stats
        .oversized
        .iter()
        .find(|(path, _)| path.to_ascii_lowercase() != install_lower)
        .map(|(path, _)| path.clone());
    Some(WindowsIsoInfo {
        install_kind: markers.install_kind,
        install_image_bytes: markers.install_bytes,
        needs_wim_split: markers.needs_split,
        content_bytes: stats.content_bytes,
        file_count: stats.file_count,
        directory_count: stats.directory_count,
        other_oversized_file,
    })
}

/// Scans `path` as a UDF or ISO 9660/Joliet image and reports whether it is a
/// supported Windows installer. Files that mount as neither (for example raw
/// `.img` files or Linux hybrid ISOs) return `Ok(None)` so they can still be
/// flashed raw. `Err` means an optical filesystem mounted but could not be read
/// reliably.
pub fn probe_windows_iso(path: &Path) -> std::result::Result<Option<WindowsIsoInfo>, String> {
    let Some(volume) = OpticalVolume::open(path) else {
        return Ok(None);
    };
    let mut nodes = scan_directory(&volume, "/", 0).map_err(|e| e.to_string())?;
    let Some(markers) = detect_windows_markers(&nodes) else {
        return Ok(None);
    };
    if efi_fallback_target(&nodes).is_some() {
        ensure_efi_fallback(&mut nodes).map_err(|e| e.to_string())?;
    }
    let _ = markers;
    Ok(analyze_tree(&nodes))
}

// ---------------------------------------------------------------------------
// WIM splitting (wimlib-imagex cross-platform, DISM fallback on Windows)
// ---------------------------------------------------------------------------

fn executable_in_path(names: &[&str]) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Returns the tool StickFlash will use to split oversized install.wim files.
/// `wimlib-imagex` works on all three platforms; `dism.exe` is the Windows fallback.
pub fn find_wim_splitter() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("STICKFLASH_WIMLIB") {
        let candidate = PathBuf::from(explicit);
        if candidate.is_file() {
            return Some(candidate);
        }
        return None;
    }
    if let Some(found) = executable_in_path(&["wimlib-imagex.exe", "wimlib-imagex"]) {
        return Some(found);
    }
    for candidate in [
        "/usr/bin/wimlib-imagex",
        "/usr/local/bin/wimlib-imagex",
        "/opt/homebrew/bin/wimlib-imagex",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    #[cfg(target_os = "windows")]
    {
        let system_root = env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let dism = PathBuf::from(system_root).join("System32").join("dism.exe");
        if dism.is_file() {
            return Some(dism);
        }
    }
    None
}

fn extract_iso_file(
    volume: &OpticalVolume,
    iso_path: &str,
    destination: &Path,
    progress: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<u64> {
    let mut source = volume
        .open_file(iso_path)
        .map_err(|error| iso_error(format!("opening {iso_path} in the ISO"), error))?;
    let mut output = File::create(destination)
        .map_err(|e| FlashError::io(format!("creating {}", destination.display()), e))?;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut copied = 0u64;
    loop {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let read = source
            .read(&mut buffer)
            .map_err(|e| FlashError::Iso(format!("reading {iso_path} from the ISO: {e}")))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| FlashError::io(format!("writing {}", destination.display()), e))?;
        copied += read as u64;
        progress(read as u64);
    }
    output
        .sync_all()
        .map_err(|e| FlashError::io(format!("flushing {}", destination.display()), e))?;
    Ok(copied)
}

fn split_wim(
    splitter: &Path,
    input: &Path,
    output_prefix: &Path,
) -> Result<Vec<(String, PathBuf, u64)>> {
    let file_name = splitter
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let is_dism = file_name.starts_with("dism");
    let output = if is_dism {
        Command::new(splitter)
            .arg("/English")
            .arg("/Split-Image")
            .arg(format!("/ImageFile:{}", input.display()))
            .arg(format!("/SWMFile:{}", output_prefix.display()))
            .arg(format!("/FileSize:{WIM_PART_SIZE_MIB}"))
            .output()
    } else {
        Command::new(splitter)
            .arg("split")
            .arg(input)
            .arg(output_prefix)
            .arg(WIM_PART_SIZE_MIB.to_string())
            .output()
    }
    .map_err(|e| {
        FlashError::WimSplitFailed(format!("could not run {}: {e}", splitter.display()))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit code {:?}", output.status.code())
        };
        return Err(FlashError::WimSplitFailed(
            detail.chars().take(600).collect(),
        ));
    }

    let directory = output_prefix
        .parent()
        .ok_or_else(|| FlashError::WimSplitFailed("invalid split output path".into()))?;
    let mut parts: BTreeMap<u32, PathBuf> = BTreeMap::new();
    let entries =
        fs::read_dir(directory).map_err(|e| FlashError::io("listing split WIM output", e))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("install") || !lower.ends_with(".swm") {
            continue;
        }
        let number = if lower == "install.swm" {
            1
        } else {
            lower
                .trim_start_matches("install")
                .trim_end_matches(".swm")
                .parse::<u32>()
                .unwrap_or(0)
        };
        if number > 0 {
            parts.insert(number, entry.path());
        }
    }
    if parts.is_empty() {
        return Err(FlashError::WimSplitFailed(
            "the splitter reported success but produced no install*.swm files".into(),
        ));
    }
    let mut result = Vec::new();
    for (number, path) in parts {
        let size = fs::metadata(&path)
            .map_err(|e| FlashError::io("reading split WIM part size", e))?
            .len();
        if size == 0 || size > FAT32_MAX_FILE_BYTES {
            return Err(FlashError::WimSplitFailed(format!(
                "split part {} has an unusable size of {size} bytes",
                path.display()
            )));
        }
        let name = if number == 1 {
            "install.swm".to_string()
        } else {
            format!("install{number}.swm")
        };
        result.push((name, path, size));
    }
    Ok(result)
}

fn replace_install_wim_with_parts(
    nodes: &mut [IsoNode],
    parts: Vec<(String, PathBuf, u64)>,
) -> Result<()> {
    let sources = match nodes.iter_mut().find(|node| {
        node.name().eq_ignore_ascii_case("sources") && matches!(node, IsoNode::Dir { .. })
    }) {
        Some(IsoNode::Dir { children, .. }) => children,
        _ => {
            return Err(FlashError::WindowsIso(
                "the ISO has no sources directory".into(),
            ));
        }
    };
    sources.retain(|node| {
        !(node.name().eq_ignore_ascii_case("install.wim") && matches!(node, IsoNode::File { .. }))
    });
    // Remove any pre-existing install*.swm to avoid name collisions.
    sources.retain(|node| {
        let lower = node.name().to_ascii_lowercase();
        !(matches!(node, IsoNode::File { .. })
            && lower.starts_with("install")
            && lower.ends_with(".swm"))
    });
    for (name, path, size) in parts {
        // "disk:" marks a local temporary file (split SWM part) rather than an
        // ISO path; ISO paths always begin with '/'.
        let disk_reference = format!("disk:{}", path.to_string_lossy());
        sources.push(IsoNode::File {
            name,
            size,
            iso_path: disk_reference,
        });
    }
    sort_tree(nodes);
    Ok(())
}

// ---------------------------------------------------------------------------
// FAT tree allocation and encoding
// ---------------------------------------------------------------------------

fn to_fat_dir(name: &str, children: &[IsoNode]) -> Result<FatDir> {
    let mut dir = FatDir::new(name);
    let mut seen: HashSet<String> = HashSet::new();
    for node in children {
        let lower = node.name().to_lowercase();
        if !seen.insert(lower) {
            return Err(FlashError::Iso(format!(
                "the ISO contains duplicate names in one directory: {}",
                node.name()
            )));
        }
        match node {
            IsoNode::Dir { name, children } => {
                dir.dirs.push(to_fat_dir(name, children)?);
            }
            IsoNode::File {
                name,
                size,
                iso_path,
            } => {
                if *size > FAT32_MAX_FILE_BYTES {
                    return Err(FlashError::WindowsIso(format!(
                        "file '{name}' is {size} bytes, larger than the 4 GiB FAT32 file limit"
                    )));
                }
                let source = if let Some(disk_path) = iso_path.strip_prefix("disk:") {
                    FileSource::Disk {
                        path: PathBuf::from(disk_path),
                    }
                } else {
                    FileSource::Iso {
                        iso_path: iso_path.clone(),
                    }
                };
                dir.files.push(FatFile {
                    name: name.clone(),
                    size: *size,
                    source,
                    first_cluster: 0,
                    clusters: 0,
                });
            }
        }
    }
    dir.dirs.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    dir.files.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    Ok(dir)
}

fn lfn_slots(name: &str) -> usize {
    name.encode_utf16().count().div_ceil(13).max(1)
}

fn dir_required_clusters(dir: &FatDir, is_root: bool, cluster_bytes: u64) -> u64 {
    let mut entries = if is_root { 1usize } else { 2usize }; // volume label or "." + ".."
    for child in &dir.dirs {
        entries += lfn_slots(&child.name) + 1;
    }
    for child in &dir.files {
        entries += lfn_slots(&child.name) + 1;
    }
    let bytes = entries as u64 * 32;
    bytes.div_ceil(cluster_bytes).max(1)
}

struct Allocation {
    next_cluster: u32,
    runs: Vec<(u32, u32)>,
    total_clusters: u64,
}

fn allocate_dir(
    dir: &mut FatDir,
    is_root: bool,
    layout: &Fat32Layout,
    alloc: &mut Allocation,
) -> Result<()> {
    let cluster_bytes = layout.cluster_bytes();
    let clusters = dir_required_clusters(dir, is_root, cluster_bytes);
    let clusters_u32 =
        u32::try_from(clusters).map_err(|_| FlashError::Iso("directory is too large".into()))?;
    let first = alloc.next_cluster;
    let last = first as u64 + clusters - 1;
    if last > u64::from(layout.max_cluster()) {
        return Err(FlashError::IsoTooLarge {
            required: layout.total_sectors * 512,
            capacity: layout.total_sectors * 512,
        });
    }
    alloc.next_cluster = (last + 1) as u32;
    alloc.total_clusters += clusters;
    alloc.runs.push((first, clusters_u32));
    dir.first_cluster = first;
    dir.clusters = clusters_u32;

    for sub in &mut dir.dirs {
        allocate_dir(sub, false, layout, alloc)?;
    }
    for file in &mut dir.files {
        if file.size == 0 {
            file.first_cluster = 0;
            file.clusters = 0;
            continue;
        }
        let file_clusters = file.size.div_ceil(cluster_bytes);
        let file_clusters_u32 = u32::try_from(file_clusters)
            .map_err(|_| FlashError::Iso("file is too large for FAT32".into()))?;
        let first = alloc.next_cluster;
        let last = first as u64 + file_clusters - 1;
        if last > u64::from(layout.max_cluster()) {
            return Err(FlashError::IsoTooLarge {
                required: layout.total_sectors * 512,
                capacity: layout.total_sectors * 512,
            });
        }
        alloc.next_cluster = (last + 1) as u32;
        alloc.total_clusters += file_clusters;
        alloc.runs.push((first, file_clusters_u32));
        file.first_cluster = first;
        file.clusters = file_clusters_u32;
    }
    Ok(())
}

fn encode_directory(
    layout: &Fat32Layout,
    dir: &FatDir,
    parent_cluster: u32,
    is_root: bool,
) -> Result<Vec<u8>> {
    let total_bytes = dir.clusters as usize * layout.cluster_bytes() as usize;
    let mut entries: Vec<[u8; 32]> = Vec::new();
    if is_root {
        entries.push(encode_volume_label(&layout.label));
    } else {
        entries.push(encode_dot_entry(b".          ", dir.first_cluster));
        let parent = if parent_cluster == 2 {
            0
        } else {
            parent_cluster
        };
        entries.push(encode_dot_entry(b"..         ", parent));
    }

    let mut used = HashSet::new();
    for sub in &dir.dirs {
        let short = make_short_name(&sub.name, &mut used);
        entries.extend(encode_lfn_entries(&sub.name, &short));
        entries.push(encode_entry(&short, 0x10, sub.first_cluster, 0));
    }
    for file in &dir.files {
        let short = make_short_name(&file.name, &mut used);
        entries.extend(encode_lfn_entries(&file.name, &short));
        entries.push(encode_entry(
            &short,
            0x20,
            file.first_cluster,
            file.size as u32,
        ));
    }

    if entries.len() * 32 > total_bytes {
        return Err(FlashError::Platform(
            "Internal error: directory entries exceed allocated clusters.".into(),
        ));
    }
    let mut buffer = vec![0u8; total_bytes];
    for (index, entry) in entries.iter().enumerate() {
        buffer[index * 32..(index + 1) * 32].copy_from_slice(entry);
    }
    Ok(buffer)
}

fn collect_directories(
    layout: &Fat32Layout,
    dir: &FatDir,
    parent_cluster: u32,
    is_root: bool,
    out: &mut Vec<(u64, Vec<u8>)>,
) -> Result<()> {
    let buffer = encode_directory(layout, dir, parent_cluster, is_root)?;
    out.push((layout.cluster_offset(dir.first_cluster), buffer));
    for sub in &dir.dirs {
        collect_directories(layout, sub, dir.first_cluster, false, out)?;
    }
    Ok(())
}

fn collect_file_runs(layout: &Fat32Layout, dir: &FatDir, out: &mut Vec<FileRun>) {
    for file in &dir.files {
        if file.size == 0 {
            continue;
        }
        let iso_path = match &file.source {
            FileSource::Iso { iso_path } => iso_path.clone(),
            FileSource::Disk { path } => path.to_string_lossy().into_owned(),
        };
        out.push(FileRun {
            offset: layout.cluster_offset(file.first_cluster),
            size: file.size,
            source: file.source.clone(),
            iso_path,
        });
    }
    for sub in &dir.dirs {
        collect_file_runs(layout, sub, out);
    }
}

// ---------------------------------------------------------------------------
// Prepared installer
// ---------------------------------------------------------------------------

pub(crate) struct PreparedIso {
    volume: OpticalVolume,
    info: WindowsIsoInfo,
    layout: Fat32Layout,
    first_mib: Vec<u8>,
    tail: Vec<u8>,
    reserved: Vec<u8>,
    fat: Vec<u8>,
    directories: Vec<(u64, Vec<u8>)>,
    file_runs: Vec<FileRun>,
    metadata_bytes: u64,
    total_work: u64,
    _temp: Option<TempDir>,
}

/// Result of writing a Windows installer ISO to a USB drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsIsoResult {
    pub content_bytes: u64,
    pub metadata_bytes: u64,
    pub source_blake3: [u8; 32],
    pub verified_blake3: [u8; 32],
    pub elapsed: Duration,
    pub info: WindowsIsoInfo,
}

impl PreparedIso {
    fn for_each_metadata_region(
        &self,
        mut callback: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        callback(0, &self.first_mib)?;
        callback(self.layout.tail_offset(), &self.tail)?;
        callback(self.layout.partition_offset(), &self.reserved)?;
        callback(self.layout.fat1_offset(), &self.fat)?;
        callback(self.layout.fat2_offset(), &self.fat)?;
        for (offset, buffer) in &self.directories {
            callback(*offset, buffer)?;
        }
        Ok(())
    }

    fn open_run_reader(&self, run: &FileRun) -> Result<Box<dyn Read + '_>> {
        match &run.source {
            FileSource::Iso { iso_path } => {
                let file = self
                    .volume
                    .open_file(iso_path)
                    .map_err(|error| iso_error(format!("opening {iso_path} in the ISO"), error))?;
                Ok(file)
            }
            FileSource::Disk { path } => {
                let file = File::open(path)
                    .map_err(|e| FlashError::io(format!("opening {}", path.display()), e))?;
                Ok(Box::new(file))
            }
        }
    }

    /// Writes the prepared installer and reads every written metadata byte and
    /// file byte back from the uncached verification path.
    pub(crate) fn write_and_verify(
        self,
        raw: &mut dyn RawDisk,
        progress: &mut dyn FnMut(FlashProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<WindowsIsoResult> {
        let started = Instant::now();
        let total_work = self.total_work;

        // ---------------- Write phase ----------------
        let mut written = 0u64;
        let mut write_progress = |delta: u64| {
            written = (written + delta).min(total_work);
            progress(FlashProgress {
                phase: FlashPhase::Writing,
                done_bytes: written,
                total_bytes: total_work,
            });
        };
        self.for_each_metadata_region(|offset, bytes| {
            write_region(raw, offset, bytes, &mut write_progress, cancelled)
        })?;

        let mut write_hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; CHUNK_SIZE];
        for run in &self.file_runs {
            let mut reader = self.open_run_reader(run)?;
            let mut remaining = run.size;
            let mut position = 0u64;
            while remaining > 0 {
                if cancelled() {
                    return Err(FlashError::Cancelled);
                }
                let len = remaining.min(CHUNK_SIZE as u64) as usize;
                reader.read_exact(&mut buffer[..len]).map_err(|e| {
                    FlashError::Iso(format!("reading {} from the image: {e}", run.iso_path))
                })?;
                write_hasher.update(&buffer[..len]);
                raw.write_all_at(run.offset + position, &buffer[..len])?;
                position += len as u64;
                remaining -= len as u64;
                write_progress(len as u64);
            }
        }

        raw.sync()?;
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        raw.begin_verify()?;

        // ---------------- Verify phase ----------------
        let mut verified = 0u64;
        let mut verify_progress = |delta: u64| {
            verified = (verified + delta).min(total_work);
            progress(FlashProgress {
                phase: FlashPhase::Verifying,
                done_bytes: verified,
                total_bytes: total_work,
            });
        };
        self.for_each_metadata_region(|offset, bytes| {
            verify_region(raw, offset, bytes, &mut verify_progress, cancelled)
        })?;

        let mut verify_hasher = blake3::Hasher::new();
        for run in &self.file_runs {
            let mut reader = self.open_run_reader(run)?;
            let mut remaining = run.size;
            let mut position = 0u64;
            while remaining > 0 {
                if cancelled() {
                    return Err(FlashError::Cancelled);
                }
                let len = remaining.min(CHUNK_SIZE as u64) as usize;
                reader.read_exact(&mut buffer[..len]).map_err(|e| {
                    FlashError::Iso(format!("re-reading {} from the image: {e}", run.iso_path))
                })?;
                verify_hasher.update(&buffer[..len]);
                verify_region(
                    raw,
                    run.offset + position,
                    &buffer[..len],
                    &mut verify_progress,
                    cancelled,
                )?;
                position += len as u64;
                remaining -= len as u64;
            }
        }

        let source_blake3 = *write_hasher.finalize().as_bytes();
        let verified_blake3 = *verify_hasher.finalize().as_bytes();
        if source_blake3 != verified_blake3 {
            return Err(FlashError::SourceChanged);
        }

        Ok(WindowsIsoResult {
            content_bytes: self.info.content_bytes,
            metadata_bytes: self.metadata_bytes,
            source_blake3,
            verified_blake3,
            elapsed: started.elapsed(),
            info: self.info,
        })
    }
}

/// Reads the ISO, optionally extracts and splits install.wim, lays out FAT32 in
/// memory, and validates that everything fits. Nothing is written to the USB
/// drive until this function succeeds.
pub(crate) fn prepare_windows_iso(
    iso_path: &Path,
    capacity_bytes: u64,
    progress: &mut dyn FnMut(FlashProgress),
    cancelled: &dyn Fn() -> bool,
) -> Result<PreparedIso> {
    let volume = OpticalVolume::open(iso_path).ok_or_else(|| {
        FlashError::NotWindowsIso("the file is not a readable UDF or ISO 9660 image".into())
    })?;
    if cancelled() {
        return Err(FlashError::Cancelled);
    }
    let mut nodes = scan_directory(&volume, "/", 0)?;
    let Some(markers) = detect_windows_markers(&nodes) else {
        return Err(FlashError::NotWindowsIso(
            "sources/boot.wim, a Windows install image, or UEFI boot files are missing".into(),
        ));
    };
    ensure_efi_fallback(&mut nodes)?;
    let mut info = analyze_tree(&nodes).ok_or_else(|| {
        FlashError::NotWindowsIso(
            "sources/boot.wim, a Windows install image, or UEFI boot files are missing".into(),
        )
    })?;

    let mut temp_guard: Option<TempDir> = None;

    if markers.needs_split {
        let splitter = find_wim_splitter().ok_or(FlashError::MissingWimSplitter {
            image_bytes: markers.install_bytes,
        })?;
        let temp = make_temp_dir()?;
        let input = temp.path.join("install.wim");
        let output_prefix = temp.path.join("install.swm");

        // Show the extraction as a Preparing phase on a stable total.
        let prepare_total = info.content_bytes.max(1);
        let mut prepared = 0u64;
        let written = extract_iso_file(
            &volume,
            "/sources/install.wim",
            &input,
            &mut |delta| {
                prepared = (prepared + delta).min(prepare_total);
                progress(FlashProgress {
                    phase: FlashPhase::Preparing,
                    done_bytes: prepared,
                    total_bytes: prepare_total,
                });
            },
            cancelled,
        )?;
        if written != markers.install_bytes {
            return Err(FlashError::WimSplitFailed(format!(
                "install.wim extracted to {written} bytes but the directory recorded {} bytes",
                markers.install_bytes
            )));
        }
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let parts = split_wim(&splitter, &input, &output_prefix)?;
        let _ = fs::remove_file(&input);
        replace_install_wim_with_parts(&mut nodes, parts)?;
        info = analyze_tree(&nodes).ok_or_else(|| {
            FlashError::WimSplitFailed("split parts could not be added to the install tree".into())
        })?;
        info.needs_wim_split = false;
        temp_guard = Some(temp);
    }

    if let Some(path) = &info.other_oversized_file {
        return Err(FlashError::WindowsIso(format!(
            "'{path}' is larger than 4 GiB and cannot be stored on FAT32; this ISO layout is not supported"
        )));
    }
    if cancelled() {
        return Err(FlashError::Cancelled);
    }

    let layout = Fat32Layout::new(capacity_bytes, "STICKFLASH")?;
    if !matches!(find_child(&nodes, "sources"), Some(IsoNode::Dir { .. })) {
        return Err(FlashError::WindowsIso("missing sources directory".into()));
    }
    let mut root = FatDir::new("");
    // Build the FAT tree from the ISO nodes, then sort by original dirs/files.
    let mut converted = to_fat_dir("", &nodes)?;
    root.first_cluster = 0;
    root.clusters = 0;
    root.dirs = std::mem::take(&mut converted.dirs);
    root.files = std::mem::take(&mut converted.files);

    // ---- Allocate clusters ----
    let mut alloc = Allocation {
        next_cluster: 2,
        runs: Vec::new(),
        total_clusters: 0,
    };
    let allocation_result = allocate_dir(&mut root, true, &layout, &mut alloc);
    if let Err(FlashError::IsoTooLarge { .. }) = allocation_result {
        return Err(FlashError::IsoTooLarge {
            required: info.content_bytes.saturating_add(64 * MIB),
            capacity: layout.total_sectors * 512,
        });
    }
    allocation_result?;
    let used_clusters = u32::try_from(alloc.total_clusters)
        .map_err(|_| FlashError::Iso("too many clusters allocated".into()))?;
    if used_clusters > layout.cluster_count {
        return Err(FlashError::IsoTooLarge {
            required: info.content_bytes.saturating_add(64 * MIB),
            capacity: layout.total_sectors * 512,
        });
    }

    // ---- Metadata buffers ----
    let mut first_mib = vec![0u8; MIB as usize];
    first_mib[..512].copy_from_slice(&layout.build_mbr());
    let tail = vec![0u8; layout.tail_bytes() as usize];
    let reserved = layout.build_reserved(used_clusters, alloc.next_cluster);

    let mut fat = vec![0u8; layout.fat_bytes() as usize];
    fat[..512].copy_from_slice(&layout.build_fat_prefix(&[]));
    for (first, count) in &alloc.runs {
        let chain = layout.chain_entries(*first, *count);
        let offset = *first as usize * 4;
        let end = offset + chain.len();
        if end > fat.len() {
            return Err(FlashError::Platform(
                "Internal error: FAT chain exceeds the FAT table.".into(),
            ));
        }
        fat[offset..end].copy_from_slice(&chain);
    }

    let mut directories = Vec::new();
    collect_directories(&layout, &root, 0, true, &mut directories)?;
    let mut file_runs = Vec::new();
    collect_file_runs(&layout, &root, &mut file_runs);

    let directory_bytes: u64 = directories
        .iter()
        .map(|(_, buffer)| buffer.len() as u64)
        .sum();
    let metadata_bytes =
        MIB + tail.len() as u64 + reserved.len() as u64 + 2 * fat.len() as u64 + directory_bytes;
    let content_bytes: u64 = file_runs.iter().map(|run| run.size).sum();
    if content_bytes != info.content_bytes {
        return Err(FlashError::Iso(format!(
            "Windows ISO file tree changed between analysis ({}) and layout ({content_bytes}) bytes",
            info.content_bytes
        )));
    }
    let total_work = metadata_bytes
        .checked_add(content_bytes)
        .ok_or_else(|| FlashError::Iso("Windows ISO is too large".into()))?;

    Ok(PreparedIso {
        volume,
        info,
        layout,
        first_mib,
        tail,
        reserved,
        fat,
        directories,
        file_runs,
        metadata_bytes,
        total_work,
        _temp: temp_guard,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::{FileRawDisk, FlashPhase};
    use hadris_fs::{Content, Node, Tree};
    use std::fs::OpenOptions;

    const TEST_CAPACITY: u64 = 128 * 1024 * 1024;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stickflash-winisotest-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        (0..len as u32)
            .map(|i| (i.wrapping_mul(37).wrapping_add(seed) % 251) as u8)
            .collect()
    }

    fn make_udf_iso(path: &Path, tree: &Tree) {
        let file = File::create(path).unwrap();
        let device = hadris_storage::host::FileDevice::new(file).unwrap();
        let options = hadris_udf::UdfOptions::default().with_min_blocks(1200);
        hadris_udf::sync::write(device, tree, &options).unwrap();
    }

    fn make_iso9660_iso(path: &Path, tree: &Tree) {
        let options = hadris_iso::IsoOptions::default().with_joliet();
        let size = hadris_iso::plan(tree, &options).unwrap().size();
        let file = File::create(path).unwrap();
        file.set_len(size).unwrap();
        let device = hadris_storage::host::FileDevice::new(file).unwrap();
        hadris_iso::sync::write(device, tree, &options).unwrap();
    }

    #[test]
    fn supports_iso9660_joliet_windows_installers_too() {
        // Older Windows installer ISOs (and many custom builds) are ISO 9660 +
        // Joliet without UDF. They must be detected and built just like UDF ISOs.
        let dir = temp_dir("iso9660");
        let fake = fake_windows_tree();
        let iso = dir.join("win7.iso");
        make_iso9660_iso(&iso, &fake.tree);
        assert!(
            open_udf_volume(&iso).is_none(),
            "fixture must not contain UDF"
        );
        let info = probe_windows_iso(&iso)
            .unwrap()
            .expect("ISO 9660 Windows ISO detected");
        assert_eq!(info.install_kind, "wim");
        assert!(!info.needs_wim_split);
        assert_eq!(info.file_count, 8);

        let prepared = prepare_windows_iso(&iso, TEST_CAPACITY, &mut |_| {}, &|| false).unwrap();
        let target_path = dir.join("target.bin");
        let target = File::create(&target_path).unwrap();
        target.set_len(TEST_CAPACITY).unwrap();
        drop(target);
        let mut disk = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );
        let result = prepared
            .write_and_verify(&mut disk, &mut |_| {}, &|| false)
            .unwrap();
        assert_eq!(result.source_blake3, result.verified_blake3);
        drop(disk);
        let bytes = fs::read(&target_path).unwrap();
        let fat = TestFat::from_disk(&bytes);
        assert_eq!(fat.file_bytes("sources/install.wim"), fake.install_wim);
        assert_eq!(fat.file_bytes("efi/boot/bootx64.efi"), fake.bootmgfw);
        let _ = fs::remove_dir_all(&dir);
    }

    struct FakeIso {
        tree: Tree,
        boot_wim: Vec<u8>,
        install_wim: Vec<u8>,
        bootmgfw: Vec<u8>,
        setup: Vec<u8>,
        long_file: Vec<u8>,
    }

    fn fake_windows_tree() -> FakeIso {
        let mut tree = Tree::new();
        let boot_wim = pattern(180_000, 1);
        let install_wim = pattern(3_200_000, 2); // spans multiple 32 KiB clusters
        let bootmgfw = pattern(70_000, 3);
        let setup = pattern(55_000, 4);
        let long_file = pattern(9_000, 5);
        tree.insert(
            "sources/boot.wim",
            Node::file(Content::bytes(boot_wim.clone())),
        )
        .unwrap();
        tree.insert(
            "sources/install.wim",
            Node::file(Content::bytes(install_wim.clone())),
        )
        .unwrap();
        tree.insert(
            "efi/microsoft/boot/bootmgfw.efi",
            Node::file(Content::bytes(bootmgfw.clone())),
        )
        .unwrap();
        tree.insert("bootmgr", Node::file(Content::bytes(pattern(4000, 6))))
            .unwrap();
        tree.insert("setup.exe", Node::file(Content::bytes(setup.clone())))
            .unwrap();
        tree.insert(
            "sources/This Is A Very Long Resource File Name.dat",
            Node::file(Content::bytes(long_file.clone())),
        )
        .unwrap();
        tree.insert("sources/empty.txt", Node::file(Content::bytes(Vec::new())))
            .unwrap();
        FakeIso {
            tree,
            boot_wim,
            install_wim,
            bootmgfw,
            setup,
            long_file,
        }
    }

    #[test]
    fn probes_non_udf_and_non_windows_udf_as_none() {
        let dir = temp_dir("probe-none");
        let random = dir.join("random.iso");
        fs::write(&random, vec![0xABu8; 400_000]).unwrap();
        assert!(probe_windows_iso(&random).unwrap().is_none());

        let mut tree = Tree::new();
        tree.insert("README.txt", Node::file(Content::bytes("hello")))
            .unwrap();
        let plain = dir.join("linux.iso");
        make_udf_iso(&plain, &tree);
        assert!(probe_windows_iso(&plain).unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_windows_iso_and_adds_efi_fallback() {
        let dir = temp_dir("probe-windows");
        let fake = fake_windows_tree();
        let iso = dir.join("win.iso");
        make_udf_iso(&iso, &fake.tree);

        let info = probe_windows_iso(&iso)
            .unwrap()
            .expect("Windows ISO detected");
        assert_eq!(info.install_kind, "wim");
        assert_eq!(info.install_image_bytes, fake.install_wim.len() as u64);
        assert!(!info.needs_wim_split);
        assert_eq!(info.file_count, 8); // 7 fixtures + EFI/BOOT/BOOTX64.EFI fallback
        let expected_content = fake.boot_wim.len() as u64
            + fake.install_wim.len() as u64
            + 2 * fake.bootmgfw.len() as u64
            + 4000
            + fake.setup.len() as u64
            + fake.long_file.len() as u64;
        assert_eq!(info.content_bytes, expected_content);
        assert!(info.other_oversized_file.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- Minimal FAT32 reader used only by the tests ----

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
    }
    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    struct TestFat<'a> {
        disk: &'a [u8],
        part_lba: u64,
        spc: u64,
        fat_offset: u64,
        fat_size: u64,
        data_offset: u64,
    }

    impl<'a> TestFat<'a> {
        fn from_disk(disk: &'a [u8]) -> Self {
            assert_eq!(&disk[510..512], &[0x55, 0xAA]);
            let part_lba = u32_at(disk, 454) as u64;
            let part_sectors = u32_at(disk, 458) as u64;
            let vbr = &disk[part_lba as usize * 512..];
            assert_eq!(u16_at(vbr, 11), 512);
            let spc = u64::from(vbr[13]);
            let reserved = u64::from(u16_at(vbr, 14));
            let num_fats = u64::from(vbr[16]);
            let fat_size = u64::from(u32_at(vbr, 36));
            let total_sectors = u64::from(u32_at(vbr, 32));
            assert_eq!(total_sectors, part_sectors);
            let fat_offset = part_lba + reserved;
            let data_offset = fat_offset + num_fats * fat_size;
            Self {
                disk,
                part_lba,
                spc,
                fat_offset,
                fat_size,
                data_offset,
            }
        }

        fn cluster_bytes(&self) -> usize {
            (self.spc * 512) as usize
        }

        fn cluster_offset(&self, cluster: u32) -> usize {
            ((self.data_offset + u64::from(cluster - 2) * self.spc) * 512) as usize
        }

        fn fat_entry(&self, cluster: u32) -> u32 {
            let offset = (self.fat_offset * 512) as usize + cluster as usize * 4;
            u32_at(self.disk, offset) & 0x0FFF_FFFF
        }

        fn cluster_chain(&self, start: u32) -> Vec<u32> {
            let mut chain = Vec::new();
            let mut current = start;
            while (2..0x0FFF_FFF7).contains(&current) && chain.len() < 100_000 {
                chain.push(current);
                current = self.fat_entry(current);
            }
            chain
        }

        fn read_chain(&self, start: u32, size: usize) -> Vec<u8> {
            let mut out = Vec::new();
            for cluster in self.cluster_chain(start) {
                let offset = self.cluster_offset(cluster);
                out.extend_from_slice(&self.disk[offset..offset + self.cluster_bytes()]);
            }
            out.truncate(size);
            out
        }

        fn fat_mirror_matches(&self) -> bool {
            let start = self.fat_offset * 512;
            let len = self.fat_size * 512;
            let start = start as usize;
            let end = start + len as usize;
            self.disk[start..end] == self.disk[end..end + len as usize]
        }

        fn list_dir(&self, dir_cluster: u32) -> Vec<(String, u32, usize, bool)> {
            let raw = self.read_chain(dir_cluster, usize::MAX.clamp(0, 10_000_000));
            let mut out = Vec::new();
            let mut lfn_units: Vec<u16> = Vec::new();
            for entry in raw.as_chunks::<32>().0 {
                if entry[0] == 0x00 {
                    break;
                }
                if entry[0] == 0xE5 {
                    lfn_units.clear();
                    continue;
                }
                let attr = entry[11];
                if attr == 0x0F {
                    let sequence = entry[0] & 0x1F;
                    let mut chars = Vec::new();
                    for &slot in &[1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
                        chars.push(u16_at(entry, slot));
                    }
                    // Entries arrive highest sequence first, so each newly seen
                    // chunk belongs before the chunks already collected.
                    let _ = sequence;
                    let mut chunk = chars;
                    chunk.extend_from_slice(&lfn_units);
                    lfn_units = chunk;
                    continue;
                }
                let name = if !lfn_units.is_empty() {
                    let end = lfn_units
                        .iter()
                        .position(|&u| u == 0 || u == 0xFFFF)
                        .unwrap_or(lfn_units.len());
                    let decoded = String::from_utf16_lossy(&lfn_units[..end]);
                    lfn_units.clear();
                    decoded
                } else {
                    let base = String::from_utf8_lossy(&entry[..8]).trim().to_string();
                    let ext = String::from_utf8_lossy(&entry[8..11]).trim().to_string();
                    if ext.is_empty() {
                        base
                    } else {
                        format!("{base}.{ext}")
                    }
                };
                if attr & 0x08 != 0 && name.to_ascii_uppercase().starts_with("STICKFLASH") {
                    continue;
                }
                if name == "." || name == ".." {
                    continue;
                }
                let first = (u32::from(u16_at(entry, 20)) << 16) | u32::from(u16_at(entry, 26));
                let size = u32_at(entry, 28) as usize;
                out.push((name, first, size, attr & 0x10 != 0));
            }
            out
        }

        fn lookup(&self, path: &str) -> (u32, usize, bool) {
            let mut dir_cluster = 2u32;
            let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            let last = parts.pop().unwrap();
            for part in parts {
                let entries = self.list_dir(dir_cluster);
                let (_, first, _, _) = entries
                    .into_iter()
                    .find(|(name, ..)| name.eq_ignore_ascii_case(part))
                    .unwrap_or_else(|| panic!("missing directory {part} while looking up {path}"));
                dir_cluster = first;
            }
            let entries = self.list_dir(dir_cluster);
            let (_, first, size, dir) = entries
                .into_iter()
                .find(|(name, ..)| name.eq_ignore_ascii_case(last))
                .unwrap_or_else(|| panic!("missing file or directory {last} in {path}"));
            (first, size, dir)
        }

        fn file_bytes(&self, path: &str) -> Vec<u8> {
            let (first, size, is_dir) = self.lookup(path);
            assert!(!is_dir, "{path} should be a file");
            if size == 0 {
                return Vec::new();
            }
            self.read_chain(first, size)
        }
    }

    #[test]
    fn writes_complete_bootable_fat32_tree_and_verifies_it() {
        let dir = temp_dir("write");
        let fake = fake_windows_tree();
        let iso_path = dir.join("win.iso");
        make_udf_iso(&iso_path, &fake.tree);

        let mut events = Vec::new();
        let prepared =
            prepare_windows_iso(&iso_path, TEST_CAPACITY, &mut |p| events.push(p), &|| false)
                .unwrap();
        assert!(
            events.is_empty(),
            "small ISOs should not need a Preparing phase"
        );

        let target_path = dir.join("target.bin");
        let target_file = File::create(&target_path).unwrap();
        target_file.set_len(TEST_CAPACITY).unwrap();
        drop(target_file);
        let mut disk = FileRawDisk::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target_path)
                .unwrap(),
        );
        let result = prepared
            .write_and_verify(&mut disk, &mut |p| events.push(p), &|| false)
            .unwrap();
        assert_eq!(result.source_blake3, result.verified_blake3);
        assert!(events.iter().any(|e| e.phase == FlashPhase::Writing));
        assert!(events.iter().any(|e| e.phase == FlashPhase::Verifying));
        assert!(
            events
                .iter()
                .any(|e| e.phase == FlashPhase::Verifying && e.done_bytes == e.total_bytes)
        );
        drop(disk);

        let bytes = fs::read(&target_path).unwrap();
        let fat = TestFat::from_disk(&bytes);
        assert!(fat.fat_mirror_matches());
        assert_eq!(fat.fat_entry(0), 0x0FFF_FFF8);
        assert_eq!(fat.fat_entry(1), 0x0FFF_FFFF);
        // Root contains the volume label entry before children.
        assert_eq!(
            &bytes[fat.cluster_offset(2)..fat.cluster_offset(2) + 11],
            b"STICKFLASH "
        );
        // VBR backup copies match.
        let vbr = fat.part_lba as usize * 512;
        assert_eq!(&bytes[vbr..vbr + 512], &bytes[vbr + 6 * 512..vbr + 7 * 512]);
        assert_eq!(
            &bytes[vbr + 512..vbr + 1024],
            &bytes[vbr + 7 * 512..vbr + 8 * 512]
        );

        // Every file is present under its long name and reads back identically.
        assert_eq!(fat.file_bytes("sources/boot.wim"), fake.boot_wim);
        assert_eq!(fat.file_bytes("sources/install.wim"), fake.install_wim);
        assert_eq!(
            fat.file_bytes("efi/microsoft/boot/bootmgfw.efi"),
            fake.bootmgfw
        );
        assert_eq!(fat.file_bytes("efi/boot/bootx64.efi"), fake.bootmgfw);
        assert_eq!(fat.file_bytes("setup.exe"), fake.setup);
        assert_eq!(
            fat.file_bytes("sources/This Is A Very Long Resource File Name.dat"),
            fake.long_file
        );
        assert_eq!(fat.file_bytes("sources/empty.txt"), Vec::<u8>::new());
        assert!(fat.lookup("sources").2);
        assert!(fat.lookup("efi/boot").2);
        // The sources directory contains exactly the files we wrote.
        let source_names: Vec<String> = fat
            .list_dir(fat.lookup("sources").0)
            .into_iter()
            .map(|(name, ..)| name.to_ascii_lowercase())
            .collect();
        assert!(source_names.contains(&"install.wim".to_string()));
        assert!(source_names.contains(&"boot.wim".to_string()));
        // Stale bytes beyond the written metadata (first MiB) were replaced by the MBR.
        assert_eq!(bytes[510], 0x55);
        assert_eq!(bytes[511], 0xAA);
        // Written work equals metadata + every content byte.
        assert_eq!(
            result.content_bytes,
            fake.boot_wim.len() as u64
                + fake.install_wim.len() as u64
                + 2 * fake.bootmgfw.len() as u64
                + 4000
                + fake.setup.len() as u64
                + fake.long_file.len() as u64
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_rejects_non_windows_iso_and_cancellation() {
        let dir = temp_dir("reject");
        let mut tree = Tree::new();
        tree.insert("hello.txt", Node::file(Content::bytes("hi")))
            .unwrap();
        let iso = dir.join("plain.iso");
        make_udf_iso(&iso, &tree);
        let error = prepare_windows_iso(&iso, TEST_CAPACITY, &mut |_| {}, &|| false)
            .err()
            .expect("non-Windows ISO must fail preparation");
        assert!(matches!(error, FlashError::NotWindowsIso(_)));

        let fake = fake_windows_tree();
        let win = dir.join("win.iso");
        make_udf_iso(&win, &fake.tree);
        let error = prepare_windows_iso(&win, TEST_CAPACITY, &mut |_| {}, &|| true)
            .err()
            .expect("cancelled preparation must fail");
        assert!(matches!(error, FlashError::Cancelled));

        // Capacities below 64 MiB are rejected before any layout or write.
        let error = prepare_windows_iso(&win, 32 * 1024 * 1024, &mut |_| {}, &|| false)
            .err()
            .expect("undersized target must fail");
        assert!(
            matches!(error, FlashError::DeviceTooSmall { .. }),
            "unexpected error: {error:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn allocation_reports_iso_too_large_without_touching_disk() {
        let layout = Fat32Layout::new(TEST_CAPACITY, "STICKFLASH").unwrap();
        let mut root = FatDir::new("");
        root.files.push(FatFile {
            name: "huge.bin".into(),
            size: 500 * 1024 * 1024,
            source: FileSource::Iso {
                iso_path: "/huge.bin".into(),
            },
            first_cluster: 0,
            clusters: 0,
        });
        let mut alloc = Allocation {
            next_cluster: 2,
            runs: Vec::new(),
            total_clusters: 0,
        };
        let error = allocate_dir(&mut root, true, &layout, &mut alloc).unwrap_err();
        assert!(
            matches!(error, FlashError::IsoTooLarge { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn disk_sources_replace_install_wim_in_fat_tree() {
        // Simulate what happens after wimlib-imagex split by replacing install.wim
        // with two disk-backed parts and checking the FAT tree carries the right
        // names, sizes, and file sources.
        let dir = temp_dir("split-tree");
        let fake = fake_windows_tree();
        let iso = dir.join("win.iso");
        make_udf_iso(&iso, &fake.tree);
        let volume = OpticalVolume::open(&iso).unwrap();
        let mut nodes = scan_directory(&volume, "/", 0).unwrap();
        ensure_efi_fallback(&mut nodes).unwrap();
        let part1 = dir.join("install.swm");
        let part2 = dir.join("install2.swm");
        fs::write(&part1, vec![1u8; 4096]).unwrap();
        fs::write(&part2, vec![2u8; 2048]).unwrap();
        replace_install_wim_with_parts(
            &mut nodes,
            vec![
                ("install.swm".into(), part1.clone(), 4096),
                ("install2.swm".into(), part2.clone(), 2048),
            ],
        )
        .unwrap();
        let info = analyze_tree(&nodes).unwrap();
        assert_eq!(info.install_kind, "swm");
        assert_eq!(info.install_image_bytes, 4096 + 2048);
        assert!(!info.needs_wim_split);
        assert!(info.other_oversized_file.is_none());
        let fat = to_fat_dir("", &nodes).unwrap();
        let sources = fat.dirs.iter().find(|d| d.name == "sources").unwrap();
        let names: Vec<&str> = sources.files.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"install.swm"));
        assert!(names.contains(&"install2.swm"));
        assert!(!names.contains(&"install.wim"));
        let swm = sources
            .files
            .iter()
            .find(|f| f.name == "install2.swm")
            .unwrap();
        assert!(matches!(swm.source, FileSource::Disk { .. }));
        assert!(
            sources
                .files
                .iter()
                .filter(|f| f.name.starts_with("boot"))
                .all(|f| matches!(f.source, FileSource::Iso { .. }))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
