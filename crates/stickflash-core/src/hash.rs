use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{FlashError, Result};
use crate::flash::CHUNK_SIZE;
use crate::protocol::hex_encode;

/// Hash algorithms understood by StickFlash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HashAlgorithm {
    Blake3,
    Sha256,
}

impl HashAlgorithm {
    pub fn label(self) -> &'static str {
        match self {
            Self::Blake3 => "BLAKE3",
            Self::Sha256 => "SHA-256",
        }
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Self::Blake3 => "blake3",
            Self::Sha256 => "sha256",
        }
    }

    pub fn from_scheme(scheme: &str) -> Option<Self> {
        match scheme.trim().to_ascii_lowercase().as_str() {
            "blake3" | "b3" => Some(Self::Blake3),
            "sha256" | "sha-256" | "sha2-256" => Some(Self::Sha256),
            _ => None,
        }
    }
}

/// A 32-byte digest that an image is expected to match before flashing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedDigest {
    pub algorithm: HashAlgorithm,
    pub bytes: [u8; 32],
}

impl ExpectedDigest {
    pub fn hex(&self) -> String {
        hex_encode(&self.bytes)
    }

    pub fn short_hex(&self) -> String {
        let hex = self.hex();
        format!("{}…{}", &hex[..10], &hex[hex.len() - 6..])
    }
}

/// One parsed sidecar checksum file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSidecar {
    pub path: PathBuf,
    pub expected: ExpectedDigest,
}

/// Digests of a complete image file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDigests {
    pub size_bytes: u64,
    pub blake3: [u8; 32],
    pub sha256: [u8; 32],
}

impl FileDigests {
    pub fn digest(&self, algorithm: HashAlgorithm) -> &[u8; 32] {
        match algorithm {
            HashAlgorithm::Blake3 => &self.blake3,
            HashAlgorithm::Sha256 => &self.sha256,
        }
    }

    pub fn blake3_hex(&self) -> String {
        hex_encode(&self.blake3)
    }

    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }

    pub fn matches(&self, expected: &ExpectedDigest) -> bool {
        self.digest(expected.algorithm) == &expected.bytes
    }
}

/// Parses user-entered text such as `blake3:<64 hex>`, `sha256:<64 hex>`, or
/// a bare 64-character hex digest (which defaults to BLAKE3).
pub fn parse_manual_expected(input: &str) -> std::result::Result<ExpectedDigest, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(
            "Enter a 64-character hex digest (optionally prefixed with blake3: or sha256:).".into(),
        );
    }
    let (algorithm, digest_text) = match trimmed.split_once(':') {
        Some((scheme, rest)) => {
            let algorithm = HashAlgorithm::from_scheme(scheme).ok_or_else(|| {
                format!("Unknown hash algorithm '{scheme}'. Use blake3: or sha256:.")
            })?;
            (algorithm, rest.trim())
        }
        None => (HashAlgorithm::Blake3, trimmed),
    };
    if digest_text.len() != 64 {
        return Err(format!(
            "{} digest must be exactly 64 hex characters (got {}).",
            algorithm.label(),
            digest_text.len()
        ));
    }
    let bytes = decode_hex_32(digest_text).ok_or_else(|| {
        format!(
            "{} digest contains characters that are not hex.",
            algorithm.label()
        )
    })?;
    Ok(ExpectedDigest { algorithm, bytes })
}

fn decode_hex_32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_digest_token(
    token: &str,
    hint: Option<HashAlgorithm>,
) -> std::result::Result<ExpectedDigest, String> {
    let (algorithm, hex) = match token.split_once(':') {
        Some((scheme, rest)) => {
            let algorithm = HashAlgorithm::from_scheme(scheme)
                .ok_or_else(|| format!("unknown hash algorithm '{scheme}'"))?;
            (algorithm, rest)
        }
        None => (
            hint.ok_or_else(|| "no algorithm specified".to_string())?,
            token,
        ),
    };
    let bytes = decode_hex_32(hex)
        .ok_or_else(|| format!("'{}' is not a 64-character hex digest", token))?;
    Ok(ExpectedDigest { algorithm, bytes })
}

struct ParsedEntry {
    expected: ExpectedDigest,
    filename: Option<String>,
}

fn parse_checksum_line(
    line: &str,
    hint: HashAlgorithm,
) -> std::result::Result<Option<ParsedEntry>, String> {
    let line = line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return Ok(None);
    }

    // BSD style: "BLAKE3 (name.iso) = <hex>" or "SHA256 (name.iso) = <hex>".
    if let Some((left, right)) = line.rsplit_once('=') {
        let token = right.split_whitespace().next().unwrap_or("");
        let algorithm = match left.split_whitespace().next() {
            Some(word) => HashAlgorithm::from_scheme(word).unwrap_or(hint),
            None => hint,
        };
        let filename = left
            .split_once('(')
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map(|(name, _)| name.trim().to_string())
            .filter(|name| !name.is_empty());
        let expected = parse_digest_token(token, Some(algorithm))?;
        return Ok(Some(ParsedEntry { expected, filename }));
    }

    // GNU coreutils style: "<hex>  name.iso" or "<hex> *name.iso".
    let mut parts = line.split_whitespace();
    let token = parts.next().ok_or_else(|| "missing digest".to_string())?;
    let expected = parse_digest_token(token, Some(hint))?;
    let filename = parts
        .next()
        .map(|name| name.trim_start_matches('*').to_string())
        .filter(|name| !name.is_empty());
    Ok(Some(ParsedEntry { expected, filename }))
}

/// Parses a `.blake3` or `.sha256` sidecar. If the file lists several images,
/// the entry matching `image_name` is selected.
pub fn parse_sidecar_text(
    text: &str,
    hint: HashAlgorithm,
    image_name: Option<&str>,
) -> std::result::Result<ExpectedDigest, String> {
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        match parse_checksum_line(line, hint) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(error) => return Err(format!("line {}: {error}", index + 1)),
        }
    }
    if entries.is_empty() {
        return Err("no checksum entries found".into());
    }
    if let Some(image_name) = image_name {
        let image_name_lower = image_name.to_ascii_lowercase();
        if let Some(entry) = entries.iter().find(|entry| {
            entry.filename.as_deref().is_some_and(|name| {
                let base = name
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(name)
                    .to_ascii_lowercase();
                base == image_name_lower
            })
        }) {
            return Ok(entry.expected.clone());
        }
    }
    if entries.len() == 1 {
        return Ok(entries.remove(0).expected);
    }
    Err(format!(
        "the checksum file lists {} images and none matches this image's filename",
        entries.len()
    ))
}

fn sidecar_path(image_path: &Path, suffix: &str) -> PathBuf {
    let mut raw = image_path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Loads `<image>.blake3` and `<image>.sha256` if they exist next to the image.
pub fn load_sidecars(image_path: &Path) -> std::result::Result<Vec<LoadedSidecar>, String> {
    let image_name = image_path.file_name().and_then(|name| name.to_str());
    let candidates = [
        (".blake3", HashAlgorithm::Blake3, "BLAKE3"),
        (".sha256", HashAlgorithm::Sha256, "SHA-256"),
    ];
    let mut loaded = Vec::new();
    for (suffix, hint, label) in candidates {
        let path = sidecar_path(image_path, suffix);
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|error| {
            format!("Could not read {label} sidecar {}: {error}", path.display())
        })?;
        let expected = parse_sidecar_text(&text, hint, image_name)
            .map_err(|error| format!("Invalid {label} sidecar {}: {error}", path.display()))?;
        loaded.push(LoadedSidecar { path, expected });
    }
    Ok(loaded)
}

/// Streams a file once through BLAKE3 and SHA-256, reporting progress.
pub fn hash_file(
    path: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<FileDigests> {
    let mut file =
        File::open(path).map_err(|e| FlashError::io("opening the image for hashing", e))?;
    let metadata = file
        .metadata()
        .map_err(|e| FlashError::io("reading image metadata", e))?;
    if !metadata.is_file() {
        return Err(FlashError::InvalidImage(path.display().to_string()));
    }
    let total = metadata.len();
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut blake3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256::new();
    let mut done = 0u64;

    progress(0, total);
    loop {
        if cancelled() {
            return Err(FlashError::Cancelled);
        }
        let remaining = (total - done) as usize;
        if remaining == 0 {
            break;
        }
        let wanted = remaining.min(buffer.len());
        let read = file
            .read(&mut buffer[..wanted])
            .map_err(|e| FlashError::io("hashing the image", e))?;
        if read == 0 {
            break;
        }
        blake3_hasher.update(&buffer[..read]);
        sha256_hasher.update(&buffer[..read]);
        done += read as u64;
        progress(done, total);
    }
    // The file may have been truncated while hashing; fail rather than report
    // a digest for a partial image.
    if done != total {
        return Err(FlashError::Platform(
            "The image file changed size while it was being read.".into(),
        ));
    }

    Ok(FileDigests {
        size_bytes: total,
        blake3: *blake3_hasher.finalize().as_bytes(),
        sha256: sha256_hasher.finalize().into(),
    })
}

/// SHA-256 of a byte slice. Used by tests and callers that already hold data.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stickflash-hash-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_manual_digest_forms() {
        let hex = "ab".repeat(32);
        let bare = parse_manual_expected(&hex).unwrap();
        assert_eq!(bare.algorithm, HashAlgorithm::Blake3);
        assert_eq!(bare.hex(), hex);

        let sha = parse_manual_expected(&format!("  SHA256: {}  ", hex.to_uppercase())).unwrap();
        assert_eq!(sha.algorithm, HashAlgorithm::Sha256);
        assert_eq!(sha.hex(), hex);

        let b3 = parse_manual_expected(&format!("blake3:{hex}")).unwrap();
        assert_eq!(b3.algorithm, HashAlgorithm::Blake3);

        assert!(parse_manual_expected("").is_err());
        assert!(parse_manual_expected("xyz").is_err());
        assert!(parse_manual_expected(&"zz".repeat(32)).is_err());
        assert!(parse_manual_expected(&format!("md5:{hex}")).is_err());
        assert!(parse_manual_expected(&"ab".repeat(31)).is_err());
    }

    #[test]
    fn parses_gnu_and_bsd_sidecar_lines() {
        let hex = "0123456789abcdef".repeat(4);
        let gnu = format!("{hex}  my-image.iso\n");
        let expected =
            parse_sidecar_text(&gnu, HashAlgorithm::Blake3, Some("my-image.iso")).unwrap();
        assert_eq!(expected.algorithm, HashAlgorithm::Blake3);
        assert_eq!(expected.hex(), hex);

        let star = format!("{hex} *other.iso\n");
        let expected = parse_sidecar_text(&star, HashAlgorithm::Sha256, Some("other.iso")).unwrap();
        assert_eq!(expected.algorithm, HashAlgorithm::Sha256);

        let bsd = format!("SHA256 (my-image.iso) = {hex}\n");
        let expected =
            parse_sidecar_text(&bsd, HashAlgorithm::Sha256, Some("my-image.iso")).unwrap();
        assert_eq!(expected.algorithm, HashAlgorithm::Sha256);
        assert_eq!(expected.hex(), hex);

        let multi = format!("{hex}  first.iso\n{}  second.iso\n", "11".repeat(32));
        let expected =
            parse_sidecar_text(&multi, HashAlgorithm::Blake3, Some("second.iso")).unwrap();
        assert_eq!(expected.hex(), "11".repeat(32));
        assert!(parse_sidecar_text(&multi, HashAlgorithm::Blake3, Some("missing.iso")).is_err());
        assert!(parse_sidecar_text("not a checksum", HashAlgorithm::Blake3, None).is_err());
    }

    #[test]
    fn hashes_files_and_loads_sidecars() {
        let dir = temp_path("files");
        let image = dir.join("image.img");
        let data = b"stickflash bit-perfect test payload".repeat(10_000);
        fs::write(&image, &data).unwrap();

        let mut ticks = 0;
        let digests = hash_file(&image, &mut |_, _| ticks += 1, &|| false).unwrap();
        assert!(ticks >= 2);
        assert_eq!(digests.size_bytes, data.len() as u64);
        assert_eq!(digests.blake3, *blake3::hash(&data).as_bytes());
        assert_eq!(digests.sha256, sha256_bytes(&data));

        let expected_b3 = digests.blake3_hex();
        fs::write(
            format!("{}.blake3", image.display()),
            format!("{expected_b3}  image.img\n"),
        )
        .unwrap();
        let loaded = load_sidecars(&image).unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(digests.matches(&loaded[0].expected));

        let expected_sha = digests.sha256_hex();
        fs::write(
            format!("{}.sha256", image.display()),
            format!("{expected_sha}  image.img\n"),
        )
        .unwrap();
        let loaded = load_sidecars(&image).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(digests.matches(&loaded[1].expected));

        // A multi-entry checksum file that lists only other filenames must not
        // silently fall back to one of them.
        fs::write(
            format!("{}.blake3", image.display()),
            format!("{expected_b3}  first.img\n{expected_b3}  other.img\n"),
        )
        .unwrap();
        assert!(load_sidecars(&image).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashing_honours_cancellation() {
        let dir = temp_path("cancel");
        let image = dir.join("image.img");
        let mut file = File::create(&image).unwrap();
        file.write_all(&vec![7u8; 1024]).unwrap();
        drop(file);
        let result = hash_file(&image, &mut |_, _| {}, &|| true);
        assert!(matches!(result, Err(FlashError::Cancelled)));
        let _ = fs::remove_dir_all(&dir);
    }
}
