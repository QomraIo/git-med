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
            io::Error::new(
                io::ErrorKind::Unsupported,
                "repository has no working tree",
            )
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

    /// Global user custom converter directory (`~/.config/git-med/custom_convert`).
    pub fn global_custom_convert_dir() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed).join("git-med").join("custom_convert"));
            }
        }
        std::env::var("HOME").ok().map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("git-med")
                .join("custom_convert")
        })
    }

    /// Resolve a custom standard directory: repo-local first, then global `~/.config/git-med/custom_convert/`.
    /// Returns `(path, is_from_global)`.
    pub fn resolve_custom_standard(&self, name: &str) -> Option<(PathBuf, bool)> {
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
        fs::write(self.head_path(), format!("ref: refs/heads/{default_branch}\n"))?;
        fs::write(self.view_path(), format!("{view}\n"))?;
        fs::write(
            self.config_path(),
            "[core]\n\tbare = false\n\tobjectformat = sha256\n\tlfsformat = blake3\n",
        )?;
        fs::write(self.lfs_track_path(), lfs::DEFAULT_LFS_PATTERNS)?;
        fs::write(self.refs_heads_dir().join(default_branch), "")?;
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
        fs::write(self.view_path(), format!("{}\n", view.trim()))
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
            if in_lfs {
                if let Some((k, v)) = trimmed.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("partial") {
                        return matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                    }
                }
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
            if in_lfs {
                if let Some((k, _)) = trimmed.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("partial") {
                        out_lines.push(format!("\tpartial = {partial}"));
                        wrote_key = true;
                        continue;
                    }
                }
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
        fs::write(self.config_path(), final_str)
    }
}
