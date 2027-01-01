use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use crate::storage::ObjectType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashError {
    InvalidLength { expected: usize, actual: usize },
    InvalidHex(String),
}

impl fmt::Display for HashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { expected, actual } => {
                write!(
                    f,
                    "invalid digest length: expected {expected} bytes, got {actual}"
                )
            }
            Self::InvalidHex(msg) => write!(f, "invalid hex digest: {msg}"),
        }
    }
}

impl std::error::Error for HashError {}

fn bytes_to_hex(bytes: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for &b in bytes {
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_to_bytes(hex: &str) -> Result<[u8; 32], HashError> {
    let trimmed = hex.trim();
    let raw = trimmed.as_bytes();
    if raw.len() != 64 {
        return Err(HashError::InvalidLength {
            expected: 32,
            actual: raw.len() / 2,
        });
    }
    if !trimmed.is_ascii() {
        return Err(HashError::InvalidHex(format!(
            "non-ASCII characters in hex digest: '{trimmed}'"
        )));
    }
    let mut out = [0u8; 32];
    let (pairs, _) = raw.as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(pair[0])
            .ok_or_else(|| HashError::InvalidHex(format!("invalid hex digit in '{trimmed}'")))?;
        let lo = hex_nibble(pair[1])
            .ok_or_else(|| HashError::InvalidHex(format!("invalid hex digit in '{trimmed}'")))?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

pub fn object_header(obj_type: ObjectType, byte_len: u64) -> Vec<u8> {
    format!("{} {}\0", obj_type.header_prefix(), byte_len).into_bytes()
}

/// SHA-256 digest used exclusively for Git-med DAG objects
/// (`commit`, `tree`, `blob`, `meta`, `lfs` pointers, refs, packfile trailer).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ObjectHash([u8; 32]);

impl ObjectHash {
    pub const ZERO: Self = Self([0u8; 32]);
    pub const DIGEST_LEN: usize = 32;

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, HashError> {
        let arr: [u8; 32] = slice.try_into().map_err(|_| HashError::InvalidLength {
            expected: 32,
            actual: slice.len(),
        })?;
        Ok(Self(arr))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|&b| b == 0)
    }

    pub fn to_hex(&self) -> String {
        bytes_to_hex(&self.0)
    }

    pub fn from_hex(hex: &str) -> Result<Self, HashError> {
        hex_to_bytes(hex).map(Self)
    }

    /// Compute raw SHA-256 over arbitrary bytes (e.g. packfile trailer, provenance short IDs).
    pub fn hash_raw(bytes: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(bytes);
        let out: [u8; 32] = h.finalize().into();
        Self(out)
    }

    /// Compute canonical Git-med SHA-256 object ID: `SHA256("<type> <len>\0" || payload)`.
    pub fn hash_object(obj_type: ObjectType, payload: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(object_header(obj_type, payload.len() as u64));
        h.update(payload);
        let out: [u8; 32] = h.finalize().into();
        Self(out)
    }

    /// Stream-hash a file on disk as a Git-med SHA-256 object.
    pub fn hash_file(path: &Path, obj_type: ObjectType) -> io::Result<Self> {
        let len = std::fs::metadata(path)?.len();
        let mut h = Sha256::new();
        h.update(object_header(obj_type, len));
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let out: [u8; 32] = h.finalize().into();
        Ok(Self(out))
    }
}

impl fmt::Display for ObjectHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ObjectHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectHash({})", self.to_hex())
    }
}

impl Serialize for ObjectHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ObjectHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// BLAKE3 digest used exclusively for raw LFS binary payloads and recursive LFS Merkle trees (`*.ome.zarr/`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct LfsHash([u8; 32]);

impl LfsHash {
    pub const ZERO: Self = Self([0u8; 32]);
    pub const DIGEST_LEN: usize = 32;

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, HashError> {
        let arr: [u8; 32] = slice.try_into().map_err(|_| HashError::InvalidLength {
            expected: 32,
            actual: slice.len(),
        })?;
        Ok(Self(arr))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|&b| b == 0)
    }

    pub fn to_hex(&self) -> String {
        bytes_to_hex(&self.0)
    }

    pub fn from_hex(hex: &str) -> Result<Self, HashError> {
        hex_to_bytes(hex).map(Self)
    }

    /// Hash raw LFS payload bytes with BLAKE3.
    pub fn hash_bytes(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Domain-separated BLAKE3 hash for an `LfsTreeNode` manifest (`"lfs-tree <len>\0" || body`).
    pub fn hash_lfs_tree_manifest(body: &[u8]) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(format!("lfs-tree {}\0", body.len()).as_bytes());
        h.update(body);
        Self(*h.finalize().as_bytes())
    }

    /// Hash a file on disk using BLAKE3 (mmap + rayon fast path with streaming fallback).
    pub fn hash_file(path: &Path) -> io::Result<Self> {
        let mut h = blake3::Hasher::new();
        if h.update_mmap_rayon(path).is_ok() {
            return Ok(Self(*h.finalize().as_bytes()));
        }
        let mut h = blake3::Hasher::new();
        let mut reader = BufReader::with_capacity(128 * 1024, File::open(path)?);
        let mut buf = [0u8; 128 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(Self(*h.finalize().as_bytes()))
    }
}

impl fmt::Display for LfsHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for LfsHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LfsHash({})", self.to_hex())
    }
}

impl Serialize for LfsHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for LfsHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_ascii_64_byte_strings_without_panicking() {
        // 32 two-byte UTF-8 chars == 64 UTF-8 bytes; previously panicked on char-boundary slice!
        let multi_2 = "é".repeat(32);
        assert_eq!(multi_2.len(), 64);
        assert!(ObjectHash::from_hex(&multi_2).is_err());
        assert!(LfsHash::from_hex(&multi_2).is_err());

        // 16 four-byte emoji chars == 64 UTF-8 bytes
        let multi_4 = "🔥".repeat(16);
        assert_eq!(multi_4.len(), 64);
        assert!(ObjectHash::from_hex(&multi_4).is_err());

        // 1 ASCII char + multibyte char landing mid-char on byte index 2
        let mixed = format!("aé{}", "0".repeat(61));
        assert_eq!(mixed.len(), 64);
        assert!(ObjectHash::from_hex(&mixed).is_err());

        // Valid uppercase & lowercase hex round-trips cleanly
        let valid = "aB".repeat(32);
        let parsed = ObjectHash::from_hex(&valid).unwrap();
        assert_eq!(parsed.to_hex(), "ab".repeat(32));
    }
}
