use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tempfile::Builder as TempBuilder;

use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::lfs::{
    LfsPointer, has_lfs_raw, is_lfs_purged, lfs_raw_path, materialize_lfs_file, store_lfs_raw_file,
};
use crate::storage::object::{atomic_write_immutable, write_object};
use crate::storage::{MAX_TREE_DEPTH, ObjectType, RepoLayout, validate_tree_entry_name};

const LFS_TREE_HEADER: &str = "GMEDLFSTREE 1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LfsTreeEntryKind {
    Dir,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsTreeEntry {
    pub name: String,
    pub kind: LfsTreeEntryKind,
    pub size: u64,
    pub hash: LfsHash,
}

/// Recursive BLAKE3 Merkle directory node for atomic directory-backed instances (e.g., `*.ome.zarr/`).
/// Both `LfsTreeNode` manifests and leaf chunk payloads are stored in `.git-med/lfs/objects/`
/// addressed by `LfsHash` (BLAKE3), reusing standard presigned LFS upload/download endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsTreeNode {
    pub entries: BTreeMap<String, LfsTreeEntry>,
}

impl LfsTreeNode {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn total_size(&self) -> u64 {
        self.entries.values().map(|e| e.size).sum()
    }

    /// Deterministic canonical serialization (`GMEDLFSTREE 1`, sorted by UTF-8 name).
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(LFS_TREE_HEADER.as_bytes());
        out.push(b'\n');
        for entry in self.entries.values() {
            let tag = match entry.kind {
                LfsTreeEntryKind::Dir => 'D',
                LfsTreeEntryKind::File => 'F',
            };
            let line = format!(
                "{tag} {} {}\0{}\n",
                entry.size,
                entry.hash.to_hex(),
                entry.name
            );
            out.extend_from_slice(line.as_bytes());
        }
        out
    }

    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let mut lines = bytes.split(|&b| b == b'\n');
        let first = lines
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty LFS tree manifest"))?;
        if first != LFS_TREE_HEADER.as_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid LFS tree header: expected '{}', got '{}'",
                    LFS_TREE_HEADER,
                    String::from_utf8_lossy(first)
                ),
            ));
        }
        let mut entries = BTreeMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let nul = line.iter().position(|&b| b == 0).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing NUL in LFS tree entry")
            })?;
            let meta = std::str::from_utf8(&line[..nul]).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 LFS tree metadata")
            })?;
            let name = std::str::from_utf8(&line[nul + 1..]).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 LFS tree entry name")
            })?;
            validate_tree_entry_name(name)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let mut parts = meta.split_whitespace();
            let tag = parts.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing kind tag in LFS tree")
            })?;
            let size_s = parts.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing size in LFS tree")
            })?;
            let hash_s = parts.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing hash in LFS tree")
            })?;
            let kind = match tag {
                "D" => LfsTreeEntryKind::Dir,
                "F" => LfsTreeEntryKind::File,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown LFS tree tag '{}'", other),
                    ));
                }
            };
            let size = size_s.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid size '{}'", size_s),
                )
            })?;
            let hash = LfsHash::from_hex(hash_s).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid BLAKE3 hash: {}", e),
                )
            })?;
            entries.insert(
                name.to_string(),
                LfsTreeEntry {
                    name: name.to_string(),
                    kind,
                    size,
                    hash,
                },
            );
        }
        Ok(Self { entries })
    }

    /// Domain-separated BLAKE3 digest of this manifest (`"lfs-tree <len>\0" || serialized`).
    pub fn compute_hash(&self) -> LfsHash {
        LfsHash::hash_lfs_tree_manifest(&self.serialize())
    }
}

impl Default for LfsTreeNode {
    fn default() -> Self {
        Self::new()
    }
}

/// Write a manifest node into `.git-med/lfs/objects/{xx}/{yy}` under its domain-separated BLAKE3 hash.
pub fn write_lfs_tree_node(layout: &RepoLayout, node: &LfsTreeNode) -> io::Result<LfsHash> {
    let body = node.serialize();
    let hash = LfsHash::hash_lfs_tree_manifest(&body);
    if is_lfs_purged(layout, &hash) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("LFS tree node {} has been permanently purged", hash),
        ));
    }
    let dst = lfs_raw_path(layout, &hash);
    if dst.is_file() {
        return Ok(hash);
    }
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("invalid path"))?;
    fs::create_dir_all(parent)?;
    atomic_write_immutable(parent, &dst, &body)?;
    Ok(hash)
}

/// Read and BLAKE3-verify an `LfsTreeNode` from `.git-med/lfs/objects/`.
pub fn read_lfs_tree_node(layout: &RepoLayout, hash: &LfsHash) -> io::Result<LfsTreeNode> {
    if is_lfs_purged(layout, hash) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("LFS tree {} is purged (410 Gone)", hash),
        ));
    }
    let path = lfs_raw_path(layout, hash);
    let bytes = fs::read(&path)?;
    let computed = LfsHash::hash_lfs_tree_manifest(&bytes);
    if computed != *hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "BLAKE3 integrity verification failed for LFS tree {}: computed {}",
                hash, computed
            ),
        ));
    }
    LfsTreeNode::parse(&bytes)
}

/// Recursively ingest an atomic directory (e.g., `slide.ome.zarr/`) into the BLAKE3 LFS store.
/// Rejects symlinks to prevent directory escape attacks and caps recursion depth.
pub fn ingest_lfs_directory_tree(
    layout: &RepoLayout,
    dir_path: &Path,
) -> io::Result<(LfsHash, u64)> {
    ingest_lfs_directory_tree_depth(layout, dir_path, 0)
}

fn ingest_lfs_directory_tree_depth(
    layout: &RepoLayout,
    dir_path: &Path,
    depth: usize,
) -> io::Result<(LfsHash, u64)> {
    if depth > MAX_TREE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("atomic LFS directory exceeds maximum depth {MAX_TREE_DEPTH}"),
        ));
    }
    let mut node = LfsTreeNode::new();
    let mut raw_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        raw_entries.push((name, entry.path()));
    }
    raw_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in raw_entries {
        validate_tree_entry_name(&name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let sym_meta = fs::symlink_metadata(&path)?;
        if sym_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "symlinks are not permitted inside atomic LFS directory: {}",
                    path.display()
                ),
            ));
        }
        if sym_meta.is_dir() {
            let (child_hash, child_size) =
                ingest_lfs_directory_tree_depth(layout, &path, depth + 1)?;
            node.entries.insert(
                name.clone(),
                LfsTreeEntry {
                    name,
                    kind: LfsTreeEntryKind::Dir,
                    size: child_size,
                    hash: child_hash,
                },
            );
        } else if sym_meta.is_file() {
            let (file_hash, file_size) = store_lfs_raw_file(layout, &path)?;
            node.entries.insert(
                name.clone(),
                LfsTreeEntry {
                    name,
                    kind: LfsTreeEntryKind::File,
                    size: file_size,
                    hash: file_hash,
                },
            );
        }
    }

    let total_size = node.total_size();
    let root_hash = write_lfs_tree_node(layout, &node)?;
    Ok((root_hash, total_size))
}

/// Ingest an atomic directory into BLAKE3 LFS store AND create its SHA-256 `LfsPointer` (`Kind tree`).
pub fn ingest_lfs_directory(
    layout: &RepoLayout,
    dir_path: &Path,
    origin: Option<&str>,
) -> io::Result<(ObjectHash, LfsHash, u64)> {
    let (root_hash, total_size) = ingest_lfs_directory_tree(layout, dir_path)?;
    let mut ptr = LfsPointer::new_tree(root_hash, total_size);
    if let Some(o) = origin {
        ptr = ptr.with_origin(o);
    }
    let ptr_hash = write_object(layout, ObjectType::Lfs, &ptr.serialize())?;
    Ok((ptr_hash, root_hash, total_size))
}

/// Flat listing entry inside an atomic LFS directory (used by Forge API & `download`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlatLfsTreeFile {
    pub rel_path: String,
    pub hash: LfsHash,
    pub size: u64,
}

/// Walk an `LfsTreeNode` recursively, returning all manifest + leaf BLAKE3 hashes (deduplicated).
pub fn collect_lfs_tree_hashes(
    layout: &RepoLayout,
    root_hash: &LfsHash,
    out_hashes: &mut Vec<LfsHash>,
    seen: &mut HashSet<LfsHash>,
) -> io::Result<()> {
    collect_lfs_tree_hashes_depth(layout, root_hash, out_hashes, seen, 0)
}

fn collect_lfs_tree_hashes_depth(
    layout: &RepoLayout,
    root_hash: &LfsHash,
    out_hashes: &mut Vec<LfsHash>,
    seen: &mut HashSet<LfsHash>,
    depth: usize,
) -> io::Result<()> {
    if depth > MAX_TREE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LFS tree recursion exceeds maximum depth {MAX_TREE_DEPTH}"),
        ));
    }
    if !seen.insert(*root_hash) {
        return Ok(());
    }
    out_hashes.push(*root_hash);
    if !has_lfs_raw(layout, root_hash) || is_lfs_purged(layout, root_hash) {
        return Ok(());
    }
    let node = read_lfs_tree_node(layout, root_hash)?;
    for entry in node.entries.values() {
        match entry.kind {
            LfsTreeEntryKind::Dir => {
                collect_lfs_tree_hashes_depth(layout, &entry.hash, out_hashes, seen, depth + 1)?;
            }
            LfsTreeEntryKind::File => {
                if seen.insert(entry.hash) {
                    out_hashes.push(entry.hash);
                }
            }
        }
    }
    Ok(())
}

/// List all leaf files inside an `LfsTreeNode` (optionally filtered by subpath prefix).
pub fn list_lfs_tree_files(
    layout: &RepoLayout,
    root_hash: &LfsHash,
    prefix: &str,
) -> io::Result<Vec<FlatLfsTreeFile>> {
    let mut out = Vec::new();
    let norm_prefix = prefix.trim_matches('/');
    list_lfs_tree_files_rec(layout, root_hash, "", norm_prefix, &mut out, 0)?;
    Ok(out)
}

fn list_lfs_tree_files_rec(
    layout: &RepoLayout,
    node_hash: &LfsHash,
    cur_rel: &str,
    filter_prefix: &str,
    out: &mut Vec<FlatLfsTreeFile>,
    depth: usize,
) -> io::Result<()> {
    if depth > MAX_TREE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LFS tree recursion exceeds maximum depth {MAX_TREE_DEPTH}"),
        ));
    }
    let node = read_lfs_tree_node(layout, node_hash)?;
    for entry in node.entries.values() {
        let child_rel = if cur_rel.is_empty() {
            entry.name.clone()
        } else {
            format!("{cur_rel}/{}", entry.name)
        };
        let matches = filter_prefix.is_empty()
            || child_rel == filter_prefix
            || child_rel.starts_with(&format!("{filter_prefix}/"))
            || filter_prefix.starts_with(&format!("{child_rel}/"));
        if !matches {
            continue;
        }
        match entry.kind {
            LfsTreeEntryKind::Dir => {
                list_lfs_tree_files_rec(
                    layout,
                    &entry.hash,
                    &child_rel,
                    filter_prefix,
                    out,
                    depth + 1,
                )?;
            }
            LfsTreeEntryKind::File => {
                if filter_prefix.is_empty()
                    || child_rel == filter_prefix
                    || child_rel.starts_with(&format!("{filter_prefix}/"))
                {
                    out.push(FlatLfsTreeFile {
                        rel_path: child_rel,
                        hash: entry.hash,
                        size: entry.size,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Atomically materialize an entire `LfsTreeNode` directory into `dst_dir`
/// (stage into RAII temp dir -> swap with backup rollback so `dst_dir` is never lost on failure).
pub fn materialize_lfs_directory(
    layout: &RepoLayout,
    root_hash: &LfsHash,
    dst_dir: &Path,
) -> io::Result<()> {
    materialize_lfs_directory_subpath(layout, root_hash, dst_dir, "")
}

/// Materialize an `LfsTreeNode` (all entries when `subpath` is empty, or a filtered subpath like `"0"`).
pub fn materialize_lfs_directory_subpath(
    layout: &RepoLayout,
    root_hash: &LfsHash,
    dst_dir: &Path,
    subpath: &str,
) -> io::Result<()> {
    let clean_sub = subpath.trim_matches('/');
    if clean_sub.is_empty() {
        let parent = dst_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let stage_guard = TempBuilder::new()
            .prefix(".zarr-stage.")
            .tempdir_in(parent)?;
        extract_node_rec(layout, root_hash, stage_guard.path(), 0)?;
        let stage_path = stage_guard.keep();

        // Safe swap: if dst_dir already exists, move it to a sibling backup first;
        // restore backup if moving stage_path -> dst_dir fails.
        let backup_path = if dst_dir.exists() {
            let bak = parent.join(format!(
                ".zarr-backup.{}.{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            if let Err(e) = fs::rename(dst_dir, &bak) {
                let _ = fs::remove_dir_all(&stage_path);
                return Err(e);
            }
            Some(bak)
        } else {
            None
        };

        if let Err(e) = fs::rename(&stage_path, dst_dir) {
            let _ = fs::remove_dir_all(&stage_path);
            if let Some(bak) = backup_path {
                let _ = fs::rename(&bak, dst_dir);
            }
            return Err(e);
        }
        if let Some(bak) = backup_path {
            let _ = fs::remove_dir_all(&bak);
        }
        Ok(())
    } else {
        let files = list_lfs_tree_files(layout, root_hash, clean_sub)?;
        if files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("subpath '{clean_sub}' matched no entries inside atomic LFS directory"),
            ));
        }
        for f in files {
            let target = dst_dir.join(&f.rel_path);
            materialize_lfs_file(layout, &f.hash, &target)?;
        }
        Ok(())
    }
}

fn extract_node_rec(
    layout: &RepoLayout,
    node_hash: &LfsHash,
    dst_dir: &Path,
    depth: usize,
) -> io::Result<()> {
    if depth > MAX_TREE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LFS tree extraction exceeds maximum depth {MAX_TREE_DEPTH}"),
        ));
    }
    let node = read_lfs_tree_node(layout, node_hash)?;
    for entry in node.entries.values() {
        let target = dst_dir.join(&entry.name);
        match entry.kind {
            LfsTreeEntryKind::Dir => {
                fs::create_dir_all(&target)?;
                extract_node_rec(layout, &entry.hash, &target, depth + 1)?;
            }
            LfsTreeEntryKind::File => {
                materialize_lfs_file(layout, &entry.hash, &target)?;
            }
        }
    }
    Ok(())
}

/// Returns `true` if a directory name denotes an atomic directory-backed SMART instance (`*.zarr` / `*.ome.zarr`).
pub fn is_atomic_lfs_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".ome.zarr") || lower.ends_with(".zarr")
}
