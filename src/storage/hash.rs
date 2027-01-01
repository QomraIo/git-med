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
                write!(f, "invalid digest length: expected {expected} bytes, got {actual}")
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

fn hex_to_bytes(hex: &str) -> Result<[u8; 32], HashError> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(HashError::InvalidLength {
            expected: 32,
            actual: trimmed.len() / 2,
        });
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16)
            .map_err(|e| HashError::InvalidHex(format!("{e}: '{trimmed}'")))?;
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
