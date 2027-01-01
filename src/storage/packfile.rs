use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use std::io::{self, Write};

use crate::storage::hash::ObjectHash;
use crate::storage::object::write_object;
use crate::storage::{ObjectType, RepoLayout};

/// Maximum single decompressed Git DAG object size (256 MiB guard against zip bombs; large binaries live in LFS).
const MAX_PACK_OBJECT_BYTES: usize = 256 * 1024 * 1024;

/// Maximum object count permitted in a single packfile (DoS / OOM guard).
pub const MAX_PACK_OBJECTS: usize = 1_000_000;

/// Maximum cumulative decompressed bytes across all objects in a single packfile (2 GiB guard).
pub const MAX_TOTAL_PACK_DECOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Encode a Git Packfile v2 stream ("PACK" v2) with a **32-byte SHA-256 trailer**
/// computed over all preceding packfile bytes. Shared by both `git-med` CLI and `git-med-forge`.
pub fn create_packfile_bytes(objects: &[(ObjectType, &[u8])]) -> io::Result<Vec<u8>> {
    if objects.is_empty() {
        return Ok(Vec::new());
    }
    let count = u32::try_from(objects.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "packfile object count exceeds u32::MAX",
        )
    })?;

    let mut buf = Vec::new();
    buf.extend_from_slice(b"PACK");
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&count.to_be_bytes());

    for (obj_type, body) in objects {
        let type_id = obj_type.packfile_type_id();
        let mut size = body.len();
        let type_bits = (type_id & 0x07) << 4;
        let size_bits = (size & 0x0F) as u8;
        size >>= 4;
        let cont = if size > 0 { 0x80 } else { 0x00 };
        buf.push(cont | type_bits | size_bits);

        while size > 0 {
            let next_byte = (size & 0x7F) as u8;
            size >>= 7;
            let c = if size > 0 { 0x80 } else { 0x00 };
            buf.push(c | next_byte);
        }

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(body)?;
        buf.extend_from_slice(&encoder.finish()?);
    }

    // 32-byte SHA-256 trailer over all preceding bytes
    let trailer = ObjectHash::hash_raw(&buf);
    buf.extend_from_slice(trailer.as_bytes());
    Ok(buf)
}

/// Verify the 32-byte SHA-256 packfile trailer AND unpack all base objects atomically into `layout`.
/// Rejects corrupted trailers, truncated/extra bytes, delta objects, excessive object counts,
/// and oversized single/cumulative entries BEFORE writing any object into `.git-med/objects/`.
pub fn unpack_packfile_into(pack_bytes: &[u8], layout: &RepoLayout) -> io::Result<Vec<ObjectHash>> {
    if pack_bytes.is_empty() {
        return Ok(Vec::new());
    }
    if pack_bytes.len() < 44 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "packfile payload too short (must be >= 44 bytes including SHA-256 trailer)",
        ));
    }

    // 1. Verify header magic & version
    if &pack_bytes[0..4] != b"PACK" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid packfile magic: {:?}", &pack_bytes[0..4]),
        ));
    }
    let version = u32::from_be_bytes([pack_bytes[4], pack_bytes[5], pack_bytes[6], pack_bytes[7]]);
    if version != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported packfile version {version} (expected 2)"),
        ));
    }

    // 2. Verify trailing 32-byte SHA-256 checksum BEFORE writing any object!
    let data_end = pack_bytes.len() - 32;
    let expected_trailer = ObjectHash::from_slice(&pack_bytes[data_end..])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid trailer: {e}")))?;
    let computed_trailer = ObjectHash::hash_raw(&pack_bytes[..data_end]);
    if computed_trailer != expected_trailer {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "packfile SHA-256 trailer mismatch: expected {}, computed {}",
                expected_trailer, computed_trailer
            ),
        ));
    }

    // 3. Parse and decompress ALL entries into memory first for all-or-nothing atomicity
    let num_objects =
        u32::from_be_bytes([pack_bytes[8], pack_bytes[9], pack_bytes[10], pack_bytes[11]]) as usize;
    if num_objects > MAX_PACK_OBJECTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("packfile object count {num_objects} exceeds maximum {MAX_PACK_OBJECTS}"),
        ));
    }
    let available_entry_bytes = data_end.saturating_sub(12);
    if num_objects > available_entry_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "packfile claims {num_objects} objects but only {available_entry_bytes} payload bytes exist"
            ),
        ));
    }

    let mut offset = 12usize;
    let mut decoded: Vec<(ObjectType, Vec<u8>)> = Vec::with_capacity(num_objects.min(1024));
    let mut total_decompressed: u64 = 0;

    for _ in 0..num_objects {
        if offset >= data_end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading packfile entry header",
            ));
        }

        let first = pack_bytes[offset];
        offset += 1;
        let obj_type_raw = (first >> 4) & 0x07;
        let mut size = (first & 0x0F) as usize;
        let mut shift = 4usize;
        let mut cont = (first & 0x80) != 0;

        while cont {
            if offset >= data_end || shift >= 63 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated or overflowing varint size in packfile",
                ));
            }
            let next = pack_bytes[offset];
            offset += 1;
            size |= ((next & 0x7F) as usize) << shift;
            shift += 7;
            cont = (next & 0x80) != 0;
        }

        if size > MAX_PACK_OBJECT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("packfile object size {size} exceeds maximum {MAX_PACK_OBJECT_BYTES}"),
            ));
        }
        let next_total = total_decompressed.checked_add(size as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "cumulative packfile decompressed size overflow",
            )
        })?;
        if next_total > MAX_TOTAL_PACK_DECOMPRESSED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cumulative packfile decompressed size {next_total} exceeds maximum {MAX_TOTAL_PACK_DECOMPRESSED_BYTES}"
                ),
            ));
        }

        let obj_type = match obj_type_raw {
            6 | 7 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "delta objects (OBJ_OFS_DELTA / OBJ_REF_DELTA) are not supported",
                ));
            }
            other => ObjectType::from_packfile_type_id(other).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown packfile object type {other}"),
                )
            })?,
        };

        let mut decompress = Decompress::new(true);
        let mut out = Vec::with_capacity(size.min(64 * 1024));
        let mut chunk = [0u8; 64 * 1024];

        loop {
            let before_in = decompress.total_in() as usize;
            let before_out = decompress.total_out();
            if offset + before_in > data_end {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during packfile zlib decompression",
                ));
            }
            let status = decompress
                .decompress(
                    &pack_bytes[offset + before_in..data_end],
                    &mut chunk,
                    FlushDecompress::None,
                )
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("zlib error: {e}"))
                })?;
            let written = (decompress.total_out() - before_out) as usize;
            if out.len().saturating_add(written) > size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed payload exceeds declared object size",
                ));
            }
            out.extend_from_slice(&chunk[..written]);
            match status {
                Status::StreamEnd => break,
                Status::Ok | Status::BufError => {
                    if decompress.total_in() as usize == before_in && written == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "stalled zlib decompression in packfile",
                        ));
                    }
                }
            }
        }

        offset += decompress.total_in() as usize;
        if out.len() != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "decompressed size mismatch: expected {size}, got {}",
                    out.len()
                ),
            ));
        }
        total_decompressed = next_total;
        decoded.push((obj_type, out));
    }

    if offset != data_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "trailing unconsumed bytes before packfile trailer (consumed {offset}, expected {data_end})"
            ),
        ));
    }

    // 4. Commit all verified objects into `.git-med/objects/`
    let mut hashes = Vec::with_capacity(decoded.len());
    for (obj_type, body) in decoded {
        hashes.push(write_object(layout, obj_type, &body)?);
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rejects_oom_num_objects_without_allocating() {
        let dir = TempDir::new().unwrap();
        let layout = RepoLayout::worktree(dir.path());
        layout.scaffold("SMART", "main").unwrap();

        // Craft a 44-byte valid-trailer packfile claiming 0xFFFF_FFFF objects
        let mut crafted = Vec::new();
        crafted.extend_from_slice(b"PACK");
        crafted.extend_from_slice(&2u32.to_be_bytes());
        crafted.extend_from_slice(&u32::MAX.to_be_bytes());
        let trailer = ObjectHash::hash_raw(&crafted);
        crafted.extend_from_slice(trailer.as_bytes());
        assert_eq!(crafted.len(), 44);

        let err = unpack_packfile_into(&crafted, &layout).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum"));
    }

    #[test]
    fn rejects_num_objects_exceeding_payload_bytes() {
        let dir = TempDir::new().unwrap();
        let layout = RepoLayout::worktree(dir.path());
        layout.scaffold("SMART", "main").unwrap();

        let mut crafted = Vec::new();
        crafted.extend_from_slice(b"PACK");
        crafted.extend_from_slice(&2u32.to_be_bytes());
        crafted.extend_from_slice(&500u32.to_be_bytes());
        let trailer = ObjectHash::hash_raw(&crafted);
        crafted.extend_from_slice(trailer.as_bytes());

        let err = unpack_packfile_into(&crafted, &layout).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("payload bytes exist"));
    }
}
