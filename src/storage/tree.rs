use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tempfile::NamedTempFile;

use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::lfs::read_lfs_pointer;
use crate::storage::object::{read_object, write_object};
use crate::storage::{
    MAX_TREE_DEPTH, MAX_TREE_ENTRY_NAME_BYTES, ObjectType, RepoLayout, validate_tree_entry_name,
};

const INDEX_MAGIC: &[u8; 8] = b"GMEDTR02";
const MAX_TREE_CHILDREN: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum EntryKind {
    Dir = 0,
    Blob = 1,
    Meta = 2,
    LfsFile = 3,
    LfsTree = 4,
}

impl EntryKind {
    fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            0 => Ok(Self::Dir),
            1 => Ok(Self::Blob),
            2 => Ok(Self::Meta),
            3 => Ok(Self::LfsFile),
            4 => Ok(Self::LfsTree),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown EntryKind byte {other}"),
            )),
        }
    }

    fn tag_char(self) -> char {
        match self {
            Self::Dir => 'D',
            Self::Blob => 'B',
            Self::Meta => 'M',
            Self::LfsFile => 'L',
            Self::LfsTree => 'T',
        }
    }

    fn from_tag(tag: &str) -> io::Result<Self> {
        match tag {
            "D" => Ok(Self::Dir),
            "B" => Ok(Self::Blob),
            "M" => Ok(Self::Meta),
            "L" => Ok(Self::LfsFile),
            "T" => Ok(Self::LfsTree),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown tree entry tag '{other}'"),
            )),
        }
    }

    pub fn is_lfs(self) -> bool {
        matches!(self, Self::LfsFile | Self::LfsTree)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStatCache {
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
}

impl FileStatCache {
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        let dur = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        Ok(Self {
            size: meta.len(),
            mtime_secs: dur.as_secs() as i64,
            mtime_nanos: dur.subsec_nanos(),
        })
    }
}

/// Thread-safe (`Send + Sync`) generalized SMART v0.1.0-rc tree node.
/// Supports BOTH subdirectories and data files (`Blob`, `LfsFile`, `LfsTree`) plus `Meta`
/// sidecars at ANY level (L0–L6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub name: String,
    pub kind: EntryKind,
    pub object_hash: Option<ObjectHash>,
    pub lfs_hash: Option<LfsHash>,
    pub byte_size: Option<u64>,
    pub materialized: bool,
    pub stat: FileStatCache,
    pub meta: BTreeMap<String, TreeNode>,
    pub entries: BTreeMap<String, TreeNode>,
}

/// Flat descriptor of a leaf entry in a `TreeNode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatTreeEntry {
    pub path: String,
    pub kind: EntryKind,
    pub object_hash: ObjectHash,
    pub lfs_hash: Option<LfsHash>,
    pub byte_size: Option<u64>,
    pub materialized: bool,
}

impl TreeNode {
    pub fn new_root() -> Self {
        Self::new_dir("")
    }

    pub fn new_dir(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: EntryKind::Dir,
            object_hash: None,
            lfs_hash: None,
            byte_size: None,
            materialized: true,
            stat: FileStatCache::default(),
            meta: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    pub fn new_leaf(
        name: impl Into<String>,
        kind: EntryKind,
        object_hash: ObjectHash,
        lfs_hash: Option<LfsHash>,
        byte_size: Option<u64>,
        materialized: bool,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            object_hash: Some(object_hash),
            lfs_hash,
            byte_size,
            materialized,
            stat: FileStatCache::default(),
            meta: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    pub fn is_empty_dir(&self) -> bool {
        self.kind == EntryKind::Dir && self.meta.is_empty() && self.entries.is_empty()
    }

    /// Returns `true` if `filename` is a reserved SMART v0.1.0-rc metadata file (routed to `ObjectType::Meta`).
    pub fn is_smart_meta_filename(filename: &str, depth: usize) -> bool {
        if depth == 0 && filename == "smart.json" {
            return true;
        }
        if filename == "_meta.json"
            || filename == "_restricted_meta.json"
            || filename.ends_with(".meta.json")
            || filename.ends_with(".relations.json")
        {
            return true;
        }
        if depth == 1 && filename.starts_with("segmentation_keys") && filename.ends_with(".json") {
            return true;
        }
        false
    }

    /// Insert a leaf at a normalized forward-slash relative path (e.g. `"data/open/<uuid>/s1/se1/img.nii.gz"`).
    pub fn insert_path(&mut self, rel_path: &str, leaf: TreeNode) -> Result<(), String> {
        let segs: Vec<&str> = rel_path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segs.is_empty() {
            return Err("cannot insert empty path".to_string());
        }
        if segs.len() > MAX_TREE_DEPTH {
            return Err(format!("tree path exceeds maximum depth {MAX_TREE_DEPTH}"));
        }
        for &seg in &segs {
            validate_tree_entry_name(seg)?;
        }
        self.insert_segments(&segs, leaf);
        Ok(())
    }

    fn insert_segments(&mut self, segs: &[&str], mut leaf: TreeNode) {
        self.object_hash = None; // invalidate cached tree hash along modified path
        if segs.len() == 1 {
            let fname = segs[0].to_string();
            leaf.name = fname.clone();
            if leaf.kind == EntryKind::Meta {
                self.meta.insert(fname, leaf);
            } else {
                self.entries.insert(fname, leaf);
            }
            return;
        }
        let dir_name = segs[0].to_string();
        let child = self
            .entries
            .entry(dir_name.clone())
            .or_insert_with(|| TreeNode::new_dir(dir_name));
        child.insert_segments(&segs[1..], leaf);
    }

    /// Remove a leaf by relative path, pruning now-empty intermediate directories.
    pub fn remove_path(&mut self, rel_path: &str) -> bool {
        let segs: Vec<&str> = rel_path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segs.is_empty() {
            return false;
        }
        self.remove_segments(&segs)
    }

    fn remove_segments(&mut self, segs: &[&str]) -> bool {
        if segs.len() == 1 {
            let removed =
                self.meta.remove(segs[0]).is_some() || self.entries.remove(segs[0]).is_some();
            if removed {
                self.object_hash = None;
            }
            return removed;
        }
        let removed = if let Some(child) = self.entries.get_mut(segs[0]) {
            child.remove_segments(&segs[1..])
        } else {
            false
        };
        if removed {
            self.object_hash = None;
            if let Some(child) = self.entries.get(segs[0])
                && child.is_empty_dir()
            {
                self.entries.remove(segs[0]);
            }
        }
        removed
    }

    /// Look up any node (dir or leaf) by normalized relative path.
    pub fn get_path(&self, rel_path: &str) -> Option<&TreeNode> {
        let segs: Vec<&str> = rel_path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segs.is_empty() {
            return Some(self);
        }
        let mut cur = self;
        for (i, seg) in segs.iter().enumerate() {
            if i + 1 == segs.len() {
                if let Some(m) = cur.meta.get(*seg) {
                    return Some(m);
                }
                if let Some(e) = cur.entries.get(*seg) {
                    return Some(e);
                }
                return None;
            }
            cur = cur.entries.get(*seg)?;
            if cur.kind != EntryKind::Dir {
                return None;
            }
        }
        Some(cur)
    }

    /// Mutable lookup by normalized relative path.
    pub fn get_path_mut(&mut self, rel_path: &str) -> Option<&mut TreeNode> {
        let segs: Vec<&str> = rel_path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segs.is_empty() {
            return Some(self);
        }
        self.get_segments_mut(&segs)
    }

    fn get_segments_mut(&mut self, segs: &[&str]) -> Option<&mut TreeNode> {
        if segs.len() == 1 {
            if self.meta.contains_key(segs[0]) {
                return self.meta.get_mut(segs[0]);
            }
            return self.entries.get_mut(segs[0]);
        }
        let child = self.entries.get_mut(segs[0])?;
        if child.kind != EntryKind::Dir {
            return None;
        }
        child.get_segments_mut(&segs[1..])
    }

    /// Collect all leaves (meta + data) sorted deterministically by normalized POSIX path.
    pub fn flatten(&self) -> Vec<FlatTreeEntry> {
        let mut out = Vec::new();
        self.flatten_rec("", &mut out);
        out
    }

    fn flatten_rec(&self, prefix: &str, out: &mut Vec<FlatTreeEntry>) {
        for (name, m) in &self.meta {
            let p = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if let Some(oh) = m.object_hash {
                out.push(FlatTreeEntry {
                    path: p,
                    kind: m.kind,
                    object_hash: oh,
                    lfs_hash: m.lfs_hash,
                    byte_size: m.byte_size,
                    materialized: m.materialized,
                });
            }
        }
        for (name, e) in &self.entries {
            let p = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if e.kind == EntryKind::Dir {
                e.flatten_rec(&p, out);
            } else if let Some(oh) = e.object_hash {
                out.push(FlatTreeEntry {
                    path: p,
                    kind: e.kind,
                    object_hash: oh,
                    lfs_hash: e.lfs_hash,
                    byte_size: e.byte_size,
                    materialized: e.materialized,
                });
            }
        }
    }

    /// Build canonical `ObjectType::Tree` body (v2 format) and compute/persist SHA-256 tree objects recursively.
    pub fn save_tree(&mut self, layout: &RepoLayout) -> io::Result<ObjectHash> {
        if self.kind != EntryKind::Dir {
            return self.object_hash.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("leaf '{}' missing SHA-256 object hash", self.name),
                )
            });
        }
        let mut body = Vec::new();
        for (name, m) in &self.meta {
            let h = m.object_hash.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("meta '{}' missing hash", name),
                )
            })?;
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(h.to_hex().as_bytes());
            body.push(b'\n');
        }
        body.extend_from_slice(b"\0\0\nmixed\n");
        for (name, child) in &mut self.entries {
            let h = if child.kind == EntryKind::Dir {
                child.save_tree(layout)?
            } else {
                child.object_hash.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("entry '{}' missing hash", name),
                    )
                })?
            };
            body.push(child.kind.tag_char() as u8);
            body.push(b' ');
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(h.to_hex().as_bytes());
            body.push(b'\n');
        }
        let hash = write_object(layout, ObjectType::Tree, &body)?;
        self.object_hash = Some(hash);
        Ok(hash)
    }

    /// Compute SHA-256 tree hashes in memory without writing loose objects.
    pub fn compute_tree_hash(&mut self) -> io::Result<ObjectHash> {
        if self.kind != EntryKind::Dir {
            return self.object_hash.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("leaf '{}' missing object hash", self.name),
                )
            });
        }
        let mut body = Vec::new();
        for (name, m) in &self.meta {
            let h = m.object_hash.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("meta '{}' missing hash", name),
                )
            })?;
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(h.to_hex().as_bytes());
            body.push(b'\n');
        }
        body.extend_from_slice(b"\0\0\nmixed\n");
        for (name, child) in &mut self.entries {
            let h = if child.kind == EntryKind::Dir {
                child.compute_tree_hash()?
            } else {
                child.object_hash.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("entry '{}' missing hash", name),
                    )
                })?
            };
            body.push(child.kind.tag_char() as u8);
            body.push(b' ');
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(h.to_hex().as_bytes());
            body.push(b'\n');
        }
        let hash = ObjectHash::hash_object(ObjectType::Tree, &body);
        self.object_hash = Some(hash);
        Ok(hash)
    }

    /// Load a `TreeNode` recursively from a SHA-256 `ObjectType::Tree` hash, validating every
    /// entry name against path traversal and capping recursion depth.
    pub fn load_tree(layout: &RepoLayout, tree_hash: &ObjectHash) -> io::Result<Self> {
        Self::load_tree_named(layout, "", tree_hash, 0)
    }

    fn load_tree_named(
        layout: &RepoLayout,
        name: &str,
        tree_hash: &ObjectHash,
        depth: usize,
    ) -> io::Result<Self> {
        if depth > MAX_TREE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("tree object {tree_hash} exceeds maximum depth {MAX_TREE_DEPTH}"),
            ));
        }
        let (obj_type, body) = read_object(layout, tree_hash)?;
        if obj_type != ObjectType::Tree {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("object {} is {}, expected tree", tree_hash, obj_type),
            ));
        }

        let sep = b"\0\0\n";
        let sep_pos = body
            .windows(sep.len())
            .position(|w| w == sep)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("malformed tree object {}: missing delimiter", tree_hash),
                )
            })?;

        let meta_section = &body[..sep_pos];
        let rest = &body[sep_pos + sep.len()..];

        let mut node = TreeNode::new_dir(name);
        node.object_hash = Some(*tree_hash);

        // Parse meta lines: `<name>\0<sha256>\n`
        for line in meta_section.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let nul = line.iter().position(|&b| b == 0).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "malformed meta line in tree")
            })?;
            let mname = std::str::from_utf8(&line[..nul])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 meta name"))?;
            validate_tree_entry_name(mname)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let hstr = std::str::from_utf8(&line[nul + 1..])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 meta hash"))?;
            let mh = ObjectHash::from_hex(hstr)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            node.meta.insert(
                mname.to_string(),
                TreeNode::new_leaf(mname, EntryKind::Meta, mh, None, None, true),
            );
        }

        // Expect `mixed\n` header in v2 tree
        let entries_section = rest.strip_prefix(b"mixed\n").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported tree format in {} (expected SMART v2 'mixed' tree)",
                    tree_hash
                ),
            )
        })?;

        for line in entries_section.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            if line.len() < 3 || line[1] != b' ' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed entry prefix in tree",
                ));
            }
            let tag = std::str::from_utf8(&line[..1])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid tag"))?;
            let kind = EntryKind::from_tag(tag)?;
            let tail = &line[2..];
            let nul = tail.iter().position(|&b| b == 0).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "malformed entry line in tree")
            })?;
            let ename = std::str::from_utf8(&tail[..nul])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 entry name"))?;
            validate_tree_entry_name(ename)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let hstr = std::str::from_utf8(&tail[nul + 1..])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 entry hash"))?;
            let eh = ObjectHash::from_hex(hstr)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            let child = match kind {
                EntryKind::Dir => Self::load_tree_named(layout, ename, &eh, depth + 1)?,
                EntryKind::LfsFile | EntryKind::LfsTree => {
                    let (lfs_hash, byte_size) = match read_lfs_pointer(layout, &eh) {
                        Ok(ptr) => (Some(ptr.hash), Some(ptr.size)),
                        Err(_) => (None, None),
                    };
                    TreeNode::new_leaf(ename, kind, eh, lfs_hash, byte_size, true)
                }
                EntryKind::Blob | EntryKind::Meta => {
                    TreeNode::new_leaf(ename, kind, eh, None, None, true)
                }
            };
            node.entries.insert(ename.to_string(), child);
        }

        Ok(node)
    }

    /// Mark all LFS leaves `materialized = value`.
    pub fn set_all_lfs_materialized(&mut self, value: bool) {
        for child in self.entries.values_mut() {
            if child.kind == EntryKind::Dir {
                child.set_all_lfs_materialized(value);
            } else if child.kind.is_lfs() {
                child.materialized = value;
            }
        }
    }

    /// Persist `TreeNode` to `.git-med/index` in `GMEDTR02` format atomically via cross-platform
    /// `NamedTempFile::persist` + `sync_all`.
    pub fn save_index(&self, index_path: &Path) -> io::Result<()> {
        let parent = index_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = NamedTempFile::new_in(parent)?;
        {
            let mut w = BufWriter::new(tmp.as_file());
            w.write_all(INDEX_MAGIC)?;
            self.write_bin(&mut w)?;
            w.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(index_path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Load `TreeNode` from `.git-med/index` (`GMEDTR02`). Returns empty root if file is empty or absent.
    pub fn load_index(index_path: &Path) -> io::Result<Self> {
        if !index_path.is_file() {
            return Ok(TreeNode::new_root());
        }
        let meta = fs::metadata(index_path)?;
        if meta.len() == 0 {
            return Ok(TreeNode::new_root());
        }
        let mut r = BufReader::new(File::open(index_path)?);
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != INDEX_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported index format (expected GMEDTR02)",
            ));
        }
        Self::read_bin(&mut r, 0)
    }

    fn write_bin<W: Write>(&self, w: &mut W) -> io::Result<()> {
        let nb = self.name.as_bytes();
        let nlen = u32::try_from(nb.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tree entry name too long"))?;
        w.write_all(&nlen.to_le_bytes())?;
        w.write_all(nb)?;
        w.write_all(&[self.kind as u8])?;
        write_opt_bytes32(w, self.object_hash.map(|h| *h.as_bytes()))?;
        write_opt_bytes32(w, self.lfs_hash.map(|h| *h.as_bytes()))?;
        match self.byte_size {
            Some(sz) => {
                w.write_all(&[1])?;
                w.write_all(&sz.to_le_bytes())?;
            }
            None => w.write_all(&[0])?,
        }
        w.write_all(&[u8::from(self.materialized)])?;
        w.write_all(&self.stat.size.to_le_bytes())?;
        w.write_all(&self.stat.mtime_secs.to_le_bytes())?;
        w.write_all(&self.stat.mtime_nanos.to_le_bytes())?;

        let mcount = u32::try_from(self.meta.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "meta entry count overflow")
        })?;
        w.write_all(&mcount.to_le_bytes())?;
        for m in self.meta.values() {
            m.write_bin(w)?;
        }
        let ecount = u32::try_from(self.entries.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "tree entry count overflow")
        })?;
        w.write_all(&ecount.to_le_bytes())?;
        for e in self.entries.values() {
            e.write_bin(w)?;
        }
        Ok(())
    }

    fn read_bin<R: Read>(r: &mut R, depth: usize) -> io::Result<Self> {
        if depth > MAX_TREE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("index tree exceeds maximum depth {MAX_TREE_DEPTH}"),
            ));
        }
        let mut u32b = [0u8; 4];
        r.read_exact(&mut u32b)?;
        let nlen = u32::from_le_bytes(u32b) as usize;
        if nlen > MAX_TREE_ENTRY_NAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "index tree entry name length {nlen} exceeds maximum {MAX_TREE_ENTRY_NAME_BYTES}"
                ),
            ));
        }
        let mut nb = vec![0u8; nlen];
        r.read_exact(&mut nb)?;
        let name = String::from_utf8(nb)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 name"))?;
        if depth > 0 {
            validate_tree_entry_name(&name)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }

        let mut b1 = [0u8; 1];
        r.read_exact(&mut b1)?;
        let kind = EntryKind::from_u8(b1[0])?;

        let object_hash = read_opt_bytes32(r)?.map(ObjectHash::from_bytes);
        let lfs_hash = read_opt_bytes32(r)?.map(LfsHash::from_bytes);

        r.read_exact(&mut b1)?;
        let byte_size = if b1[0] != 0 {
            let mut u8b = [0u8; 8];
            r.read_exact(&mut u8b)?;
            Some(u64::from_le_bytes(u8b))
        } else {
            None
        };

        r.read_exact(&mut b1)?;
        let materialized = b1[0] != 0;

        let mut u8b = [0u8; 8];
        r.read_exact(&mut u8b)?;
        let stat_size = u64::from_le_bytes(u8b);
        r.read_exact(&mut u8b)?;
        let mtime_secs = i64::from_le_bytes(u8b);
        r.read_exact(&mut u32b)?;
        let mtime_nanos = u32::from_le_bytes(u32b);

        r.read_exact(&mut u32b)?;
        let mcount = u32::from_le_bytes(u32b) as usize;
        if mcount > MAX_TREE_CHILDREN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("index meta count {mcount} exceeds maximum {MAX_TREE_CHILDREN}"),
            ));
        }
        let mut meta = BTreeMap::new();
        for _ in 0..mcount {
            let child = Self::read_bin(r, depth + 1)?;
            meta.insert(child.name.clone(), child);
        }

        r.read_exact(&mut u32b)?;
        let ecount = u32::from_le_bytes(u32b) as usize;
        if ecount > MAX_TREE_CHILDREN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("index entry count {ecount} exceeds maximum {MAX_TREE_CHILDREN}"),
            ));
        }
        let mut entries = BTreeMap::new();
        for _ in 0..ecount {
            let child = Self::read_bin(r, depth + 1)?;
            entries.insert(child.name.clone(), child);
        }

        Ok(Self {
            name,
            kind,
            object_hash,
            lfs_hash,
            byte_size,
            materialized,
            stat: FileStatCache {
                size: stat_size,
                mtime_secs,
                mtime_nanos,
            },
            meta,
            entries,
        })
    }
}

fn write_opt_bytes32<W: Write>(w: &mut W, opt: Option<[u8; 32]>) -> io::Result<()> {
    match opt {
        Some(b) => {
            w.write_all(&[1])?;
            w.write_all(&b)
        }
        None => w.write_all(&[0]),
    }
}

fn read_opt_bytes32<R: Read>(r: &mut R) -> io::Result<Option<[u8; 32]>> {
    let mut flag = [0u8; 1];
    r.read_exact(&mut flag)?;
    if flag[0] == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 32];
    r.read_exact(&mut b)?;
    Ok(Some(b))
}

/// Exclusive RAII lock on `.git-med/index.lock` guaranteeing atomic rollback on error or panic.
pub struct IndexLock {
    lock_path: PathBuf,
    index_path: PathBuf,
}

impl IndexLock {
    pub fn acquire(layout: &RepoLayout) -> io::Result<Self> {
        let lock_path = layout.index_lock_path();
        if let Some(p) = lock_path.parent() {
            fs::create_dir_all(p)?;
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "index is locked by another process ({})",
                            lock_path.display()
                        ),
                    )
                } else {
                    e
                }
            })?;
        Ok(Self {
            lock_path,
            index_path: layout.index_path(),
        })
    }

    /// Atomically persist `tree` to `.git-med/index` via cross-platform `NamedTempFile::persist`
    /// while holding the exclusive lock, then release `.git-med/index.lock` on drop.
    pub fn commit(self, tree: &TreeNode) -> io::Result<()> {
        tree.save_index(&self.index_path)
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_tree_rejects_traversal_entry_names() {
        let dir = TempDir::new().unwrap();
        let layout = RepoLayout::worktree(dir.path());
        layout.scaffold("SMART", "main").unwrap();

        let blob_h = write_object(&layout, ObjectType::Blob, b"evil").unwrap();
        let body = format!("\0\0\nmixed\nB ../../etc/passwd\0{}\n", blob_h.to_hex());
        let tree_h = write_object(&layout, ObjectType::Tree, body.as_bytes()).unwrap();

        let err = TreeNode::load_tree(&layout, &tree_h).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("unsafe tree entry name"));
    }

    #[test]
    fn read_bin_rejects_oversized_name_length() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_TREE_ENTRY_NAME_BYTES as u32) + 1).to_le_bytes());
        let mut cursor = io::Cursor::new(buf);
        let err = TreeNode::read_bin(&mut cursor, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum"));
    }
}
