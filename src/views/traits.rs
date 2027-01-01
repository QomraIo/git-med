use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::smart::ComplianceReport;
use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::RepoLayout;

/// Built-in internal medical imaging standards supported by the full 4x4 conversion matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InternalStandard {
    Smart,
    Dicom,
    Bids,
    Brats,
}

impl InternalStandard {
    pub const ALL: [InternalStandard; 4] = [
        Self::Smart,
        Self::Dicom,
        Self::Bids,
        Self::Brats,
    ];

    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Smart => "SMART",
            Self::Dicom => "DICOM",
            Self::Bids => "BIDS",
            Self::Brats => "BraTS",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Smart => "smart",
            Self::Dicom => "dicom",
            Self::Bids => "bids",
            Self::Brats => "brats",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "smart" => Some(Self::Smart),
            "dicom" | "dcm" => Some(Self::Dicom),
            "bids" => Some(Self::Bids),
            "brats" => Some(Self::Brats),
            _ => None,
        }
    }
}

impl fmt::Display for InternalStandard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical_name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StandardId {
    Internal(InternalStandard),
    Custom(String),
}

impl StandardId {
    pub fn parse(name: &str) -> Result<Self, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("standard/view name cannot be empty".to_string());
        }
        if let Some(internal) = InternalStandard::parse(trimmed) {
            return Ok(Self::Internal(internal));
        }
        if !is_valid_custom_standard_name(trimmed) {
            return Err(format!(
                "invalid custom standard name '{trimmed}': must match ^[a-zA-Z0-9][a-zA-Z0-9_-]{{0,63}}$"
            ));
        }
        Ok(Self::Custom(trimmed.to_string()))
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::Internal(i) => i.canonical_name().to_string(),
            Self::Custom(c) => c.clone(),
        }
    }

    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

pub fn is_valid_custom_standard_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return false;
    }
    if !b[0].is_ascii_alphanumeric() {
        return false;
    }
    b.iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Runtime context supplied to conversion & materialization methods.
pub struct ConvertContext<'a> {
    pub layout: Option<&'a RepoLayout>,
    pub origin_commit: Option<ObjectHash>,
    pub deid_salt: Option<&'a [u8]>,
    pub allow_missing_lfs: bool,
}

impl<'a> ConvertContext<'a> {
    pub fn standalone() -> Self {
        Self {
            layout: None,
            origin_commit: None,
            deid_salt: None,
            allow_missing_lfs: false,
        }
    }

    pub fn for_repo(layout: &'a RepoLayout, origin_commit: Option<ObjectHash>) -> Self {
        Self {
            layout: Some(layout),
            origin_commit,
            deid_salt: None,
            allow_missing_lfs: layout.is_partial_lfs(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversionReport {
    pub from_standard: String,
    pub to_standard: String,
    pub files_written: usize,
    pub skipped_unmaterialized: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MaterializeReport {
    pub view: String,
    pub materialized_files: usize,
    pub skipped_dehydrated_lfs: usize,
    pub skipped_purged_lfs: usize,
}

/// Metadata-only projected path entry mapping a view-native path back to its canonical SMART path & hashes.
/// Used by BOTH `git-med download <paths...>` and `git-med-forge` server-side 4-view browsing!
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectedEntry {
    pub view_path: String,
    pub smart_path: String,
    pub kind: EntryKind,
    pub object_hash: ObjectHash,
    pub lfs_hash: Option<LfsHash>,
    pub byte_size: Option<u64>,
    pub purged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
}

/// `.git-med/view_map.json` — replaces hidden working-tree `.view.*` dotfiles so exported
/// DICOM, BIDS, and BraTS working trees remain 100% clean for external validators.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewMap {
    pub view: String,
    /// `view_relative_path -> smart_relative_path`
    pub view_to_smart: BTreeMap<String, String>,
    /// `smart_relative_path -> Vec<view_relative_path>`
    pub smart_to_view: BTreeMap<String, Vec<String>>,
}

impl ViewMap {
    pub fn from_projected(view: impl Into<String>, entries: &[ProjectedEntry]) -> Self {
        let mut map = Self {
            view: view.into(),
            view_to_smart: BTreeMap::new(),
            smart_to_view: BTreeMap::new(),
        };
        for e in entries {
            map.view_to_smart
                .insert(e.view_path.clone(), e.smart_path.clone());
            map.smart_to_view
                .entry(e.smart_path.clone())
                .or_default()
                .push(e.view_path.clone());
        }
        map
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        fs::write(path, bytes)
    }

    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        let m = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Some(m))
    }
}

/// Core contract implemented by **every** standard (all 4 internal views AND all Python custom standards).
pub trait Standard: Send + Sync {
    fn id(&self) -> StandardId;
    fn name(&self) -> &str;

    /// Pure read-only validation of candidate files against this standard.
    /// Must never mutate the workspace or `.git-med/`.
    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String>;

    /// Convert a compliant working tree in THIS standard into a SMART v0.1.0-rc directory.
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String>;

    /// Convert a SMART v0.1.0-rc directory into THIS standard's working-tree layout.
    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String>;

    /// Metadata-only projection of a canonical SMART `TreeNode` into this view's paths
    /// (zero LFS binary reads; used by `git-med download` and `git-med-forge`).
    fn project_paths(
        &self,
        layout: &RepoLayout,
        smart_tree: &TreeNode,
    ) -> Result<Vec<ProjectedEntry>, String>;
}

/// Extended contract implemented by **all 4 internal views** (`SMART`, `DICOM`, `BIDS`, `BraTS`),
/// guaranteeing direct `to_{all other supported views}` across the full 4x4 matrix.
pub trait InternalViewStandard: Standard {
    fn to_dicom(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String>;

    fn to_bids(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String>;

    fn to_brats(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String>;

    fn convert_to(
        &self,
        target: InternalStandard,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        match target {
            InternalStandard::Smart => self.to_smart(src_dir, dst_dir, ctx),
            InternalStandard::Dicom => self.to_dicom(src_dir, dst_dir, ctx),
            InternalStandard::Bids => self.to_bids(src_dir, dst_dir, ctx),
            InternalStandard::Brats => self.to_brats(src_dir, dst_dir, ctx),
        }
    }
}

/// Utility: recursively list all files under `root`, ignoring `.git-med/`, `.git/`, and dotfiles like `.DS_Store`.
pub fn collect_workspace_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_rec(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_rec(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git-med" || name == ".git" || name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            // Treat atomic `*.zarr` / `*.ome.zarr` as single leaf items
            if crate::storage::lfs_tree::is_atomic_lfs_dir_name(&name) {
                out.push(path);
            } else {
                collect_rec(root, &path, out)?;
            }
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// Copy a directory recursively (preserving files and subdirectories verbatim, skipping `.git-med`/`.git`).
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<usize> {
    fs::create_dir_all(dst)?;
    let mut count = 0usize;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git-med" || name == ".git" {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        if sp.is_dir() {
            count += copy_dir_recursive(&sp, &dp)?;
        } else if sp.is_file() {
            if let Some(p) = dp.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&sp, &dp)?;
            count += 1;
        }
    }
    Ok(count)
}
