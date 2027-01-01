//! Dual-hash content-addressed storage engine for `git-med`.
//!
//! - SHA-256 (`ObjectHash`): Git DAG objects (`commit`, `tree`, `blob`, `meta`, `lfs` pointers)
//! - BLAKE3 (`LfsHash`): raw binary LFS payloads and recursive `GMEDLFSTREE 1` directory manifests
//! - Strict path/ref/component validation helpers shared with `git-med-forge`.

pub mod commit;
pub mod hash;
pub mod lfs;
pub mod lfs_tree;
pub mod object;
pub mod packfile;
pub mod tree;

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::storage::object::atomic_write_replace;

/// Maximum allowed byte length of a single tree entry name (4 KiB).
pub const MAX_TREE_ENTRY_NAME_BYTES: usize = 4096;

/// Maximum allowed recursion depth for Git trees and `LfsTreeNode`s.
pub const MAX_TREE_DEPTH: usize = 64;

/// Validate a Git branch name (stripping an optional single leading `"refs/heads/"` prefix).
/// Rejects empty strings, leading/trailing `/`, `//`, `\`, `.`, `..`, NUL, control chars,
/// whitespace, `.lock` segments, and Git ref meta-characters (`:`, `?`, `*`, `[`, `~`, `^`, `@{`).
pub fn validate_branch_name(branch: &str) -> Result<String, String> {
    let trimmed = branch.trim();
    let short = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
    validate_ref_tail(short, branch)?;
    Ok(short.to_string())
}

/// Validate a full Git ref name (`refs/heads/<branch>`, `refs/tags/<tag>`, or `refs/remotes/<remote>/<branch>`).
/// Rejects path traversal (`..`, `.`, `\`, leading `/`), control characters, NUL, and whitespace.
pub fn validate_ref_name(ref_name: &str) -> Result<String, String> {
    let trimmed = ref_name.trim();
    if trimmed.is_empty() {
        return Err("ref name cannot be empty".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("refs/heads/") {
        validate_ref_tail(rest, ref_name)?;
        return Ok(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("refs/tags/") {
        validate_ref_tail(rest, ref_name)?;
        return Ok(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("refs/remotes/") {
        let Some((remote, branch)) = rest.split_once('/') else {
            return Err(format!("invalid remote ref name '{ref_name}'"));
        };
        validate_repo_component(remote)?;
        validate_ref_tail(branch, ref_name)?;
        return Ok(trimmed.to_string());
    }
    Err(format!(
        "invalid ref name '{ref_name}': must start with refs/heads/, refs/tags/, or refs/remotes/"
    ))
}

fn validate_ref_tail(tail: &str, original: &str) -> Result<(), String> {
    if tail.is_empty()
        || tail.starts_with('/')
        || tail.ends_with('/')
        || tail.contains("//")
        || tail.contains('\\')
        || tail.contains("..")
        || tail.contains("@{")
        || tail == "@"
    {
        return Err(format!("invalid branch/ref name '{original}'"));
    }
    if tail.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '\0' | ':' | '?' | '*' | '[' | '~' | '^')
    }) {
        return Err(format!("invalid character in branch/ref name '{original}'"));
    }
    for seg in tail.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with(".lock")
            || seg.len() > 255
        {
            return Err(format!(
                "invalid path segment '{seg}' in branch/ref name '{original}'"
            ));
        }
    }
    Ok(())
}

/// Validate a single tree entry filename (no `/`, `\`, `..`, `.`, NUL, or control chars; <= 4 KiB).
pub fn validate_tree_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > MAX_TREE_ENTRY_NAME_BYTES
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(|c| c == '\0' || c.is_control())
    {
        return Err(format!("unsafe tree entry name '{name}'"));
    }
    Ok(())
}

/// Validate a safe relative POSIX path (no leading `/`, no `\`, no `..`, no `.`, no NUL, no control chars,
/// and no Windows drive prefix like `C:`).
pub fn validate_safe_rel_path(rel_path: &str) -> Result<String, String> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
        || rel_path.chars().any(|c| c == '\0' || c.is_control())
    {
        return Err(format!("unsafe relative path '{rel_path}'"));
    }
    let bytes = rel_path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "unsafe relative path with drive prefix '{rel_path}'"
        ));
    }
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.len() > MAX_TREE_ENTRY_NAME_BYTES {
            return Err(format!(
                "unsafe path segment '{seg}' in relative path '{rel_path}'"
            ));
        }
    }
    Ok(rel_path.to_string())
}

/// Validate a single repository/owner/remote/user path component (strictly single-segment, safe on all OSes).
pub fn validate_repo_component(component: &str) -> Result<String, String> {
    let clean = component.trim();
    if clean.is_empty()
        || clean == "."
        || clean == ".."
        || clean.starts_with('.')
        || clean.len() > 128
        || clean.contains("..")
        || clean.contains('/')
        || clean.contains('\\')
        || clean.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\0' | ':' | '?' | '*' | '[' | '~' | '^' | '@' | '{')
        })
    {
        return Err(format!("invalid repository path component '{component}'"));
    }
    Ok(clean.to_string())
}

/// Git-med DAG object types (all stored in `.git-med/objects/` under SHA-256 `ObjectHash`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Commit,
    Tree,
    Blob,
    Meta,
    Lfs,
}

impl ObjectType {
    pub fn header_prefix(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Meta => "meta",
            Self::Lfs => "lfs",
        }
    }

    pub fn from_header_prefix(s: &str) -> Option<Self> {
        match s {
            "commit" => Some(Self::Commit),
            "tree" => Some(Self::Tree),
            "blob" => Some(Self::Blob),
            "meta" => Some(Self::Meta),
            "lfs" => Some(Self::Lfs),
            _ => None,
        }
    }

    pub fn packfile_type_id(self) -> u8 {
        match self {
            Self::Commit => 1,
            Self::Tree => 2,
            Self::Blob => 3,
            Self::Meta => 4,
            Self::Lfs => 5,
        }
    }

    pub fn from_packfile_type_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            4 => Some(Self::Meta),
            5 => Some(Self::Lfs),
            _ => None,
        }
    }
}

impl fmt::Display for ObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.header_prefix())
    }
}

/// Unified repository filesystem layout supporting both worktree repos (`<root>/.git-med`)
/// and bare/forge repository directories (`<git_med_dir>` directly).
#[derive(Debug, Clone)]
pub struct RepoLayout {
    pub worktree: Option<PathBuf>,
    pub git_med_dir: PathBuf,
}

impl RepoLayout {
    /// Open a worktree repository at `repo_root` (expects `<repo_root>/.git-med`).
    pub fn worktree(repo_root: impl AsRef<Path>) -> Self {
        let root = repo_root.as_ref().to_path_buf();
        let git_med_dir = root.join(".git-med");
        Self {
            worktree: Some(root),
            git_med_dir,
        }
    }

    /// Open directly from a `.git-med` directory (used by `git-med-forge`).
    pub fn from_git_med_dir(git_med_dir: impl AsRef<Path>) -> Self {
        let gmd = git_med_dir.as_ref().to_path_buf();
        let worktree = gmd.parent().map(|p| p.to_path_buf());
        Self {
            worktree,
            git_med_dir: gmd,
        }
    }

    /// Discover the nearest `.git-med` repository walking upward from `start`.
    pub fn discover(start: impl AsRef<Path>) -> io::Result<Self> {
        let mut cur = start.as_ref().to_path_buf();
        loop {
            if cur.join(".git-med").is_dir() {
                return Ok(Self::worktree(cur));
            }
            if !cur.pop() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "not a git-med repository (no .git-med directory found)",
                ));
            }
        }
    }

    pub fn exists(&self) -> bool {
        self.git_med_dir.is_dir()
    }

    pub fn worktree_root(&self) -> io::Result<&Path> {
        self.worktree.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "repository has no working tree")
        })
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.git_med_dir.join("objects")
    }

    pub fn lfs_objects_dir(&self) -> PathBuf {
        self.git_med_dir.join("lfs").join("objects")
    }

    pub fn lfs_tmp_dir(&self) -> PathBuf {
        self.git_med_dir.join("lfs").join("tmp")
    }

    pub fn purged_dir(&self) -> PathBuf {
        self.git_med_dir.join("purged")
    }

    pub fn refs_heads_dir(&self) -> PathBuf {
        self.git_med_dir.join("refs").join("heads")
    }

    pub fn refs_remotes_dir(&self) -> PathBuf {
        self.git_med_dir.join("refs").join("remotes")
    }

    pub fn refs_tags_dir(&self) -> PathBuf {
        self.git_med_dir.join("refs").join("tags")
    }

    pub fn head_path(&self) -> PathBuf {
        self.git_med_dir.join("HEAD")
    }

    pub fn view_path(&self) -> PathBuf {
        self.git_med_dir.join("VIEW")
    }

    pub fn view_map_path(&self) -> PathBuf {
        self.git_med_dir.join("view_map.json")
    }

    pub fn index_path(&self) -> PathBuf {
        self.git_med_dir.join("index")
    }

    pub fn index_lock_path(&self) -> PathBuf {
        self.git_med_dir.join("index.lock")
    }

    pub fn config_path(&self) -> PathBuf {
        self.git_med_dir.join("config")
    }

    pub fn lfs_track_path(&self) -> PathBuf {
        self.git_med_dir.join("lfs_track")
    }

    pub fn shallow_path(&self) -> PathBuf {
        self.git_med_dir.join("shallow")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.git_med_dir.join("tmp")
    }

    pub fn custom_convert_dir(&self) -> PathBuf {
        self.git_med_dir.join("custom_convert")
    }

    /// Global user custom converter directory (`$XDG_CONFIG_HOME/git-med/custom_convert`
    /// or platform config dir via `dirs::config_dir()` / `~/.config/git-med/custom_convert`).
    pub fn global_custom_convert_dir() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join("git-med")
                        .join("custom_convert"),
                );
            }
        }
        if let Some(cfg) = dirs::config_dir() {
            return Some(cfg.join("git-med").join("custom_convert"));
        }
        dirs::home_dir().map(|h| h.join(".config").join("git-med").join("custom_convert"))
    }

    /// Resolve a custom standard directory: repo-local first, then global config dir.
    /// Returns `(path, is_from_global)`.
    pub fn resolve_custom_standard(&self, name: &str) -> Option<(PathBuf, bool)> {
        if validate_repo_component(name).is_err() {
            return None;
        }
        let local = self.custom_convert_dir().join(name);
        if local.is_dir() {
            return Some((local, false));
        }
        if let Some(global_root) = Self::global_custom_convert_dir() {
            let global = global_root.join(name);
            if global.is_dir() {
                return Some((global, true));
            }
        }
        None
    }

    /// Scaffold a fresh `.git-med` repository directory structure.
    pub fn scaffold(&self, view: &str, default_branch: &str) -> io::Result<()> {
        let clean_branch = validate_branch_name(default_branch)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let dirs = [
            self.refs_heads_dir(),
            self.refs_remotes_dir().join("origin"),
            self.refs_tags_dir(),
            self.objects_dir(),
            self.lfs_objects_dir(),
            self.purged_dir(),
            self.custom_convert_dir(),
        ];
        for d in &dirs {
            fs::create_dir_all(d)?;
        }
        atomic_write_replace(
            &self.head_path(),
            format!("ref: refs/heads/{clean_branch}\n").as_bytes(),
        )?;
        atomic_write_replace(&self.view_path(), format!("{view}\n").as_bytes())?;
        atomic_write_replace(
            &self.config_path(),
            b"[core]\n\tbare = false\n\tobjectformat = sha256\n\tlfsformat = blake3\n",
        )?;
        atomic_write_replace(&self.lfs_track_path(), lfs::DEFAULT_LFS_PATTERNS.as_bytes())?;
        let branch_ref_path = self.refs_heads_dir().join(&clean_branch);
        if let Some(parent) = branch_ref_path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_replace(&branch_ref_path, b"")?;
        let empty = tree::TreeNode::new_root();
        empty.save_index(&self.index_path())?;
        Ok(())
    }

    /// Read configured view name (trimmed, defaulting to `"SMART"`).
    pub fn read_view_name(&self) -> io::Result<String> {
        match fs::read_to_string(self.view_path()) {
            Ok(s) => {
                let t = s.trim();
                Ok(if t.is_empty() {
                    "SMART".to_string()
                } else {
                    t.to_string()
                })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("SMART".to_string()),
            Err(e) => Err(e),
        }
    }

    pub fn write_view_name(&self, view: &str) -> io::Result<()> {
        atomic_write_replace(&self.view_path(), format!("{}\n", view.trim()).as_bytes())
    }

    /// Read whether `[lfs] partial = true` is set in `.git-med/config`.
    pub fn is_partial_lfs(&self) -> bool {
        let Ok(content) = fs::read_to_string(self.config_path()) else {
            return false;
        };
        let mut in_lfs = false;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_lfs = trimmed.eq_ignore_ascii_case("[lfs]");
                continue;
            }
            if in_lfs
                && let Some((k, v)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("partial")
            {
                return matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes");
            }
        }
        false
    }

    /// Set or clear `[lfs] partial = <bool>` in `.git-med/config`.
    pub fn set_partial_lfs(&self, partial: bool) -> io::Result<()> {
        let existing = fs::read_to_string(self.config_path()).unwrap_or_default();
        let mut out_lines: Vec<String> = Vec::new();
        let mut in_lfs = false;
        let mut saw_lfs = false;
        let mut wrote_key = false;

        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                if in_lfs && !wrote_key {
                    out_lines.push(format!("\tpartial = {partial}"));
                    wrote_key = true;
                }
                in_lfs = trimmed.eq_ignore_ascii_case("[lfs]");
                if in_lfs {
                    saw_lfs = true;
                }
                out_lines.push(line.to_string());
                continue;
            }
            if in_lfs
                && let Some((k, _)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("partial")
            {
                out_lines.push(format!("\tpartial = {partial}"));
                wrote_key = true;
                continue;
            }
            out_lines.push(line.to_string());
        }
        if in_lfs && !wrote_key {
            out_lines.push(format!("\tpartial = {partial}"));
        } else if !saw_lfs {
            out_lines.push("[lfs]".to_string());
            out_lines.push(format!("\tpartial = {partial}"));
        }
        let mut final_str = out_lines.join("\n");
        final_str.push('\n');
        atomic_write_replace(&self.config_path(), final_str.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_branch_and_ref_names_strictly() {
        assert_eq!(validate_branch_name("main").unwrap(), "main");
        assert_eq!(
            validate_branch_name("refs/heads/feat/smart-v1").unwrap(),
            "feat/smart-v1"
        );
        for bad in [
            "",
            "../HEAD",
            "refs/heads/../../HEAD",
            "/leading",
            "trailing/",
            "a//b",
            "a\\b",
            "has space",
            "bad\0nul",
            "bad\nline",
            ".hidden",
            "branch.lock",
            "a/./b",
            "a@{0}",
        ] {
            assert!(
                validate_branch_name(bad).is_err(),
                "expected invalid branch: {bad:?}"
            );
        }

        assert!(validate_ref_name("refs/heads/main").is_ok());
        assert!(validate_ref_name("refs/tags/v0.1.0").is_ok());
        assert!(validate_ref_name("refs/remotes/origin/main").is_ok());
        assert!(validate_ref_name("refs/heads/../../tmp/pwn").is_err());
        assert!(validate_ref_name("HEAD").is_err());
    }

    #[test]
    fn validates_tree_entry_rel_path_and_repo_component() {
        assert!(validate_tree_entry_name("scan.nii.gz").is_ok());
        for bad in ["", ".", "..", "a/b", "a\\b", "bad\0", "ctrl\x1b"] {
            assert!(validate_tree_entry_name(bad).is_err(), "entry: {bad:?}");
        }

        assert!(validate_safe_rel_path("sub/converter.py").is_ok());
        for bad in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../../b",
            "a\\b",
            "a/./b",
            "C:/windows/pwn",
            "bad\0path",
        ] {
            assert!(validate_safe_rel_path(bad).is_err(), "rel: {bad:?}");
        }

        assert!(validate_repo_component("alice_01").is_ok());
        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "a/b",
            "a\\b",
            ".hidden",
            "has space",
        ] {
            assert!(validate_repo_component(bad).is_err(), "comp: {bad:?}");
        }
    }
}
