use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

use crate::storage::hash::{ObjectHash, object_header};
use crate::storage::{ObjectType, RepoLayout};

/// Maximum decompressed size of a single loose Git DAG object (256 MiB guard against zlib bombs).
pub const MAX_OBJECT_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// Path to a loose SHA-256 object: `<git_med_dir>/objects/{xx}/{yy}`.
pub fn loose_object_path(layout: &RepoLayout, hash: &ObjectHash) -> PathBuf {
    let hex = hash.to_hex();
    layout.objects_dir().join(&hex[..2]).join(&hex[2..])
}

/// Returns `true` if the loose SHA-256 object exists on disk.
pub fn object_exists(layout: &RepoLayout, hash: &ObjectHash) -> bool {
    loose_object_path(layout, hash).is_file()
}

/// Write a Git-med loose object atomically (zlib-compressed `"<type> <len>\0" || payload`)
/// and return its verified SHA-256 `ObjectHash`.
pub fn write_object(
    layout: &RepoLayout,
    obj_type: ObjectType,
    payload: &[u8],
) -> io::Result<ObjectHash> {
    let hash = ObjectHash::hash_object(obj_type, payload);
    write_object_checked(layout, obj_type, payload, hash)?;
    Ok(hash)
}

/// Write a loose object while asserting its SHA-256 hash matches `expected`.
pub fn write_object_checked(
    layout: &RepoLayout,
    obj_type: ObjectType,
    payload: &[u8],
    expected: ObjectHash,
) -> io::Result<()> {
    let computed = ObjectHash::hash_object(obj_type, payload);
    if computed != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SHA-256 object hash mismatch for {}: expected {}, computed {}",
                obj_type, expected, computed
            ),
        ));
    }

    let final_path = loose_object_path(layout, &expected);
    if final_path.is_file() {
        return Ok(());
    }

    let parent = final_path
        .parent()
        .ok_or_else(|| io::Error::other("invalid loose object path"))?;
    fs::create_dir_all(parent)?;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&object_header(obj_type, payload.len() as u64))?;
    encoder.write_all(payload)?;
    let compressed = encoder.finish()?;

    atomic_write_immutable(parent, &final_path, &compressed)
}

/// Read a disk file into memory and store it in the SHA-256 loose object store.
pub fn write_object_from_file(
    layout: &RepoLayout,
    path: &Path,
    obj_type: ObjectType,
) -> io::Result<ObjectHash> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_OBJECT_DECOMPRESSED_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "object file '{}' ({} bytes) exceeds maximum loose DAG object size ({} bytes); track large files in LFS",
                path.display(),
                meta.len(),
                MAX_OBJECT_DECOMPRESSED_BYTES
            ),
        ));
    }
    let bytes = fs::read(path)?;
    write_object(layout, obj_type, &bytes)
}

/// Read, decompress (bounded at `MAX_OBJECT_DECOMPRESSED_BYTES`), parse header, and
/// **cryptographically verify** SHA-256 integrity of a loose object.
pub fn read_object(layout: &RepoLayout, hash: &ObjectHash) -> io::Result<(ObjectType, Vec<u8>)> {
    let path = loose_object_path(layout, hash);
    let file = File::open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("missing SHA-256 object {}: {}", hash, e)))?;

    let decoder = ZlibDecoder::new(file);
    let mut raw = Vec::new();
    decoder
        .take(MAX_OBJECT_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt zlib stream in object {}: {}", hash, e),
            )
        })?;
    if (raw.len() as u64) > MAX_OBJECT_DECOMPRESSED_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "decompressed object {} exceeds maximum {} bytes",
                hash, MAX_OBJECT_DECOMPRESSED_BYTES
            ),
        ));
    }

    let nul = raw.iter().position(|&b| b == 0).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt object {}: missing NUL header delimiter", hash),
        )
    })?;

    let header_str = std::str::from_utf8(&raw[..nul]).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt object {}: non-UTF8 header", hash),
        )
    })?;

    let (kind_str, len_str) = header_str.split_once(' ').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt object {}: malformed header '{}'", hash, header_str),
        )
    })?;

    let obj_type = ObjectType::from_header_prefix(kind_str).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown object type '{}' in {}", kind_str, hash),
        )
    })?;

    let declared_len: usize = len_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid length '{}' in object {}", len_str, hash),
        )
    })?;

    let body = raw[nul + 1..].to_vec();
    if body.len() != declared_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "corrupt object {}: declared length {}, actual {}",
                hash,
                declared_len,
                body.len()
            ),
        ));
    }

    let computed = ObjectHash::hash_object(obj_type, &body);
    if computed != *hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SHA-256 integrity verification failed for {}: computed {}",
                hash, computed
            ),
        ));
    }

    Ok((obj_type, body))
}

/// Atomically write an **immutable, content-addressed** file into `final_path` via an RAII temp file
/// in `dir` + `sync_all` + `persist_noclobber`. If another writer created the identical immutable
/// content first (`AlreadyExists`), succeeds cleanly without leaking the temp file.
pub fn atomic_write_immutable(dir: &Path, final_path: &Path, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(final_path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

/// Atomically write or **replace** a mutable file (index, refs, tombstones, configs, credentials,
/// materialized files) using cross-platform `NamedTempFile::persist` (atomic rename on Unix,
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on Windows) with RAII cleanup on error.
pub fn atomic_write_replace(final_path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = final_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(final_path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn atomic_write_replace_overwrites_existing_and_leaves_no_temp_files() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("mutable.txt");
        atomic_write_replace(&target, b"v1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        atomic_write_replace(&target, b"v2-longer").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2-longer");
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn atomic_write_immutable_preserves_existing_content() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("immutable.obj");
        atomic_write_immutable(dir.path(), &target, b"first").unwrap();
        atomic_write_immutable(dir.path(), &target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
    }
}
