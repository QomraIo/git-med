use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::storage::hash::{object_header, ObjectHash};
use crate::storage::{ObjectType, RepoLayout};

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

    let parent = final_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::Other, "invalid loose object path")
    })?;
    fs::create_dir_all(parent)?;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&object_header(obj_type, payload.len() as u64))?;
    encoder.write_all(payload)?;
    let compressed = encoder.finish()?;

    atomic_write_bytes(parent, &final_path, &compressed)
}

/// Stream a disk file directly into the SHA-256 loose object store.
pub fn write_object_from_file(
    layout: &RepoLayout,
    path: &Path,
    obj_type: ObjectType,
) -> io::Result<ObjectHash> {
    let bytes = fs::read(path)?;
    write_object(layout, obj_type, &bytes)
}

/// Read, decompress, parse header, and **cryptographically verify** SHA-256 integrity of a loose object.
pub fn read_object(layout: &RepoLayout, hash: &ObjectHash) -> io::Result<(ObjectType, Vec<u8>)> {
    let path = loose_object_path(layout, hash);
    let file = File::open(&path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("missing SHA-256 object {}: {}", hash, e),
        )
    })?;

    let mut decoder = ZlibDecoder::new(file);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt zlib stream in object {}: {}", hash, e),
        )
    })?;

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

/// Atomically write bytes into `final_path` via temp file in `dir` + `sync_all` + `rename`.
pub(crate) fn atomic_write_bytes(dir: &Path, final_path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp_name = format!(
        ".tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = dir.join(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, final_path) {
        let _ = fs::remove_file(&tmp_path);
        if final_path.is_file() {
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}
