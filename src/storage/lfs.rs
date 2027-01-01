use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::{Builder as TempBuilder, NamedTempFile};

use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::object::{
    atomic_write_immutable, atomic_write_replace, read_object, write_object,
};
use crate::storage::{ObjectType, RepoLayout};

/// Default LFS tracking patterns for SMART v0.1.0-rc repositories.
/// Metadata files (`*.json`) are NEVER tracked as LFS.
pub const DEFAULT_LFS_PATTERNS: &str = "\
*.nii.gz\n\
*.dcm\n\
*.ome.zarr\n\
*.zarr\n\
*.tif\n\
*.tiff\n\
*.svs\n\
*.ndpi\n\
*.png\n\
*.jpg\n\
*.jpeg\n\
*.webp\n\
*.parquet\n\
*.h5\n\
*.hdf5\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LfsKind {
    Blob,
    Tree,
}

impl LfsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "blob" | "file" => Some(Self::Blob),
            "tree" | "directory" | "dir" => Some(Self::Tree),
            _ => None,
        }
    }
}

impl FromStr for LfsKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("invalid LFS kind '{s}'"))
    }
}

/// Canonical LFS pointer stored as a SHA-256 `ObjectType::Lfs` loose object.
/// Its `hash` field is ALWAYS a **BLAKE3** `LfsHash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsPointer {
    pub origin: String,
    pub parent: String,
    pub local_path: String,
    pub remote_path: String,
    pub kind: LfsKind,
    pub size: u64,
    pub purged: bool,
    pub hash: LfsHash,
}

impl LfsPointer {
    pub fn new_file(hash: LfsHash, size: u64) -> Self {
        Self {
            origin: "self".to_string(),
            parent: "self".to_string(),
            local_path: "self".to_string(),
            remote_path: format!("lfs/{}", hash.to_hex()),
            kind: LfsKind::Blob,
            size,
            purged: false,
            hash,
        }
    }

    pub fn new_tree(root_hash: LfsHash, total_size: u64) -> Self {
        Self {
            origin: "self".to_string(),
            parent: "self".to_string(),
            local_path: "self".to_string(),
            remote_path: format!("lfs/{}", root_hash.to_hex()),
            kind: LfsKind::Tree,
            size: total_size,
            purged: false,
            hash: root_hash,
        }
    }

    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = origin.into();
        self
    }

    pub fn serialize(&self) -> Vec<u8> {
        format!(
            "Origin {}\nParent {}\nLocal Path {}\nRemote Path {}\nKind {}\nSize {}\nPurged {}\nHash {}\n",
            self.origin,
            self.parent,
            self.local_path,
            self.remote_path,
            self.kind.as_str(),
            self.size,
            self.purged,
            self.hash.to_hex()
        )
        .into_bytes()
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "LFS pointer payload is not valid UTF-8".to_string())?;
        let mut origin = "self".to_string();
        let mut parent = "self".to_string();
        let mut local_path = "self".to_string();
        let mut remote_path = String::new();
        let mut kind = LfsKind::Blob;
        let mut size = 0u64;
        let mut purged = false;
        let mut hash: Option<LfsHash> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(v) = trimmed.strip_prefix("Origin ") {
                origin = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("Parent ") {
                parent = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("Local Path ") {
                local_path = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("Remote Path ") {
                remote_path = v.trim().to_string();
            } else if let Some(v) = trimmed.strip_prefix("Kind ") {
                kind =
                    LfsKind::parse(v).ok_or_else(|| format!("invalid LFS pointer Kind '{}'", v))?;
            } else if let Some(v) = trimmed.strip_prefix("Size ") {
                size = v
                    .trim()
                    .parse::<u64>()
                    .map_err(|e| format!("invalid LFS pointer Size '{}': {}", v, e))?;
            } else if let Some(v) = trimmed.strip_prefix("Purged ") {
                purged = matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1");
            } else if let Some(v) = trimmed.strip_prefix("Hash ") {
                hash = Some(
                    LfsHash::from_hex(v.trim())
                        .map_err(|e| format!("invalid BLAKE3 hash in LFS pointer: {}", e))?,
                );
            }
        }

        let hash = hash.ok_or_else(|| "missing Hash field in LFS pointer".to_string())?;
        if remote_path.is_empty() {
            remote_path = format!("lfs/{}", hash.to_hex());
        }
        Ok(Self {
            origin,
            parent,
            local_path,
            remote_path,
            kind,
            size,
            purged,
            hash,
        })
    }
}

/// Tombstone written to `.git-med/purged/<blake3_hex>` when raw LFS payloads are erased (GDPR / 410 Gone).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PurgeTombstone {
    pub hash: LfsHash,
    pub purged_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Path to a raw BLAKE3 LFS object: `<git_med_dir>/lfs/objects/{xx}/{yy}`.
pub fn lfs_raw_path(layout: &RepoLayout, hash: &LfsHash) -> PathBuf {
    let hex = hash.to_hex();
    layout.lfs_objects_dir().join(&hex[..2]).join(&hex[2..])
}

/// Path to a purge tombstone: `<git_med_dir>/purged/<blake3_hex>`.
pub fn purge_tombstone_path(layout: &RepoLayout, hash: &LfsHash) -> PathBuf {
    layout.purged_dir().join(hash.to_hex())
}

pub fn has_lfs_raw(layout: &RepoLayout, hash: &LfsHash) -> bool {
    lfs_raw_path(layout, hash).is_file()
}

pub fn is_lfs_purged(layout: &RepoLayout, hash: &LfsHash) -> bool {
    purge_tombstone_path(layout, hash).is_file()
}

pub fn read_purge_tombstone(
    layout: &RepoLayout,
    hash: &LfsHash,
) -> io::Result<Option<PurgeTombstone>> {
    let p = purge_tombstone_path(layout, hash);
    if !p.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(p)?;
    let t: PurgeTombstone = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(t))
}

/// Record a purge tombstone locally (atomically replacing any prior tombstone) and remove the raw
/// BLAKE3 payload from local disk if present.
pub fn record_purge_tombstone(
    layout: &RepoLayout,
    hash: &LfsHash,
    reason: Option<String>,
) -> io::Result<PurgeTombstone> {
    fs::create_dir_all(layout.purged_dir())?;
    let raw = lfs_raw_path(layout, hash);
    if raw.is_file() {
        fs::remove_file(&raw)?;
    }
    let tombstone = PurgeTombstone {
        hash: *hash,
        purged_at: chrono::Utc::now().to_rfc3339(),
        reason,
    };
    let bytes = serde_json::to_vec_pretty(&tombstone).map_err(io::Error::other)?;
    let dst = purge_tombstone_path(layout, hash);
    atomic_write_replace(&dst, &bytes)?;
    Ok(tombstone)
}

/// List all purged BLAKE3 hashes recorded in `.git-med/purged/`.
pub fn list_purged_hashes(layout: &RepoLayout) -> io::Result<Vec<LfsHash>> {
    let dir = layout.purged_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Ok(h) = LfsHash::from_hex(&entry.file_name().to_string_lossy()) {
            out.push(h);
        }
    }
    out.sort();
    Ok(out)
}

/// Store raw bytes in `.git-med/lfs/objects/` after verifying BLAKE3 integrity.
pub fn write_lfs_raw_bytes(
    layout: &RepoLayout,
    bytes: &[u8],
    expected: Option<LfsHash>,
) -> io::Result<LfsHash> {
    let computed = LfsHash::hash_bytes(bytes);
    if let Some(exp) = expected
        && computed != exp
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "BLAKE3 integrity mismatch for LFS object: expected {}, computed {}",
                exp, computed
            ),
        ));
    }
    if is_lfs_purged(layout, &computed) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("LFS object {} has been permanently purged", computed),
        ));
    }
    let dst = lfs_raw_path(layout, &computed);
    if dst.is_file() {
        return Ok(computed);
    }
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("invalid path"))?;
    fs::create_dir_all(parent)?;
    atomic_write_immutable(parent, &dst, bytes)?;
    Ok(computed)
}

/// Stream a disk file into `.git-med/lfs/objects/` while computing BLAKE3 (constant RAM)
/// with RAII temp cleanup and cross-platform immutable persistence.
pub fn store_lfs_raw_file(layout: &RepoLayout, src_path: &Path) -> io::Result<(LfsHash, u64)> {
    let meta = fs::metadata(src_path)?;
    let size = meta.len();
    let hash = LfsHash::hash_file(src_path)?;
    if is_lfs_purged(layout, &hash) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("LFS object {} has been permanently purged", hash),
        ));
    }
    let dst = lfs_raw_path(layout, &hash);
    if dst.is_file() {
        return Ok((hash, size));
    }
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("invalid path"))?;
    fs::create_dir_all(parent)?;

    let mut tmp = NamedTempFile::new_in(parent)?;
    let mut reader = BufReader::with_capacity(128 * 1024, File::open(src_path)?);
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
    }
    tmp.as_file().sync_all()?;
    let verified = LfsHash::from_bytes(*hasher.finalize().as_bytes());
    if verified != hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "file changed while hashing: expected {}, got {}",
                hash, verified
            ),
        ));
    }
    match tmp.persist_noclobber(&dst) {
        Ok(_) => Ok((hash, size)),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok((hash, size)),
        Err(e) => Err(e.error),
    }
}

/// Read raw LFS bytes from disk and verify its BLAKE3 hash.
pub fn read_lfs_raw_bytes(layout: &RepoLayout, hash: &LfsHash) -> io::Result<Vec<u8>> {
    if is_lfs_purged(layout, hash) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("LFS object {} is purged (410 Gone)", hash),
        ));
    }
    let path = lfs_raw_path(layout, hash);
    let bytes = fs::read(&path)?;
    let computed = LfsHash::hash_bytes(&bytes);
    if computed != *hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "BLAKE3 integrity verification failed for LFS object {}: computed {}",
                hash, computed
            ),
        ));
    }
    Ok(bytes)
}

/// Materialize a verified raw LFS file into `dst_path` (verifying BLAKE3 while streaming),
/// using a dot-prefixed temp file in the parent directory (preserving compound extensions like
/// `foo.nii.gz` -> `.foo.nii.gz.tmp.XXXXXX`) and cross-platform atomic replacement.
pub fn materialize_lfs_file(
    layout: &RepoLayout,
    hash: &LfsHash,
    dst_path: &Path,
) -> io::Result<()> {
    if is_lfs_purged(layout, hash) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("LFS object {} is purged (410 Gone)", hash),
        ));
    }
    let src = lfs_raw_path(layout, hash);
    let parent = dst_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let fname = dst_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("lfs");
    let prefix = format!(".{fname}.tmp.");
    let mut tmp = TempBuilder::new().prefix(&prefix).tempfile_in(parent)?;

    let mut reader = BufReader::with_capacity(128 * 1024, File::open(&src)?);
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
    }
    tmp.as_file().sync_all()?;
    let computed = LfsHash::from_bytes(*hasher.finalize().as_bytes());
    if computed != *hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "BLAKE3 verification failed for LFS object {}: computed {}",
                hash, computed
            ),
        ));
    }
    tmp.persist(dst_path).map_err(|e| e.error)?;
    Ok(())
}

/// Write a single-file LFS pointer object into `.git-med/objects/` (SHA-256) and raw payload into `.git-med/lfs/objects/` (BLAKE3).
pub fn ingest_lfs_file(
    layout: &RepoLayout,
    src_path: &Path,
    origin: Option<&str>,
) -> io::Result<(ObjectHash, LfsHash, u64)> {
    let (lfs_hash, size) = store_lfs_raw_file(layout, src_path)?;
    let mut ptr = LfsPointer::new_file(lfs_hash, size);
    if let Some(o) = origin {
        ptr = ptr.with_origin(o);
    }
    let ptr_hash = write_object(layout, ObjectType::Lfs, &ptr.serialize())?;
    Ok((ptr_hash, lfs_hash, size))
}

/// Read and parse an `LfsPointer` from a SHA-256 `ObjectHash`.
pub fn read_lfs_pointer(layout: &RepoLayout, obj_hash: &ObjectHash) -> io::Result<LfsPointer> {
    let (obj_type, body) = read_object(layout, obj_hash)?;
    if obj_type != ObjectType::Lfs {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("object {} is {}, expected lfs", obj_hash, obj_type),
        ));
    }
    LfsPointer::parse(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Load LFS tracking glob patterns from `.git-med/lfs_track` (falling back to SMART defaults).
pub fn load_lfs_patterns(layout: &RepoLayout) -> Vec<String> {
    let raw = fs::read_to_string(layout.lfs_track_path())
        .unwrap_or_else(|_| DEFAULT_LFS_PATTERNS.to_string());
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Check if a relative path or filename matches `.git-med/lfs_track` patterns.
/// JSON metadata/manifest files are NEVER treated as LFS.
pub fn is_lfs_tracked(path: &Path, patterns: &[String]) -> bool {
    let name = match path.file_name().and_then(|s| s.to_str()) {
        Some(n) => n,
        None => return false,
    };
    if name.ends_with(".json") {
        return false;
    }
    let rel = path.to_string_lossy();
    patterns
        .iter()
        .any(|p| glob_match(p, name) || glob_match(p, &rel))
}

/// Minimal deterministic glob matcher (`*` and `?`) with zero regex overhead.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Link or copy a raw BLAKE3 LFS object from `src_layout` to `dst_layout` (zero-copy hardlink first).
pub fn link_or_copy_lfs_raw(
    src_layout: &RepoLayout,
    dst_layout: &RepoLayout,
    hash: &LfsHash,
) -> io::Result<bool> {
    let src = lfs_raw_path(src_layout, hash);
    let dst = lfs_raw_path(dst_layout, hash);
    if dst.is_file() || !src.is_file() {
        return Ok(false);
    }
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("invalid destination LFS path"))?;
    fs::create_dir_all(parent)?;
    if fs::hard_link(&src, &dst).is_ok() {
        return Ok(true);
    }
    let mut tmp = NamedTempFile::new_in(parent)?;
    let mut reader = File::open(&src)?;
    io::copy(&mut reader, &mut tmp)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&dst) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error),
    }
}
