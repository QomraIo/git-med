use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashSet};

use crate::smart::meta::{read_json_from_tree, resolve_effective_meta_in_tree};
use crate::smart::schema::{is_nifti_gz, parse_payload_coordinates};
use crate::storage::RepoLayout;
use crate::storage::lfs::{is_lfs_purged, read_lfs_pointer};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::views::bids::{derive_bids_filename, is_bids_label};
use crate::views::brats::{derive_brats_filename, read_brats_convention};
use crate::views::dicom::{disambiguate_series_dir, sanitize_slug};
use crate::views::traits::{InternalStandard, ProjectedEntry};

/// Shared metadata-only tree projector used by BOTH `git-med download` and `git-med-forge`
/// to serve all 4 internal views (`SMART`, `DICOM`, `BIDS`, `BraTS`) with zero LFS reads!
pub fn project_tree_for_view(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
    view: InternalStandard,
) -> Result<Vec<ProjectedEntry>, String> {
    match view {
        InternalStandard::Smart => project_smart_tree(layout, smart_tree),
        InternalStandard::Dicom => project_dicom_tree(layout, smart_tree),
        InternalStandard::Bids => project_bids_tree(layout, smart_tree),
        InternalStandard::Brats => project_brats_tree(layout, smart_tree),
    }
}

fn inspect_leaf_flags(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
    entry: &crate::storage::tree::FlatTreeEntry,
) -> (bool, Option<String>) {
    let mut purged = false;
    let mut provenance = None;

    if entry.kind.is_lfs() {
        if let Ok(ptr) = read_lfs_pointer(layout, &entry.object_hash) {
            purged = ptr.purged || is_lfs_purged(layout, &ptr.hash);
            if ptr.origin != "self" && !ptr.origin.is_empty() {
                provenance = Some(ptr.origin);
            }
        } else if let Some(lh) = entry.lfs_hash {
            purged = is_lfs_purged(layout, &lh);
        }
    }

    if provenance.is_none() && entry.kind != EntryKind::Meta {
        let sidecar = format!("{}.meta.json", entry.path);
        if let Ok(Some(Value::Object(m))) = read_json_from_tree(layout, smart_tree, &sidecar)
            && let Some(o) = m.get("origin").and_then(|v| v.as_str())
        {
            provenance = Some(o.to_string());
        }
    }

    (purged, provenance)
}

pub fn project_smart_tree(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
) -> Result<Vec<ProjectedEntry>, String> {
    let flat = smart_tree.flatten();
    let mut out = Vec::with_capacity(flat.len());
    for e in flat {
        let (purged, provenance) = inspect_leaf_flags(layout, smart_tree, &e);
        out.push(ProjectedEntry {
            view_path: e.path.clone(),
            smart_path: e.path,
            kind: e.kind,
            object_hash: e.object_hash,
            lfs_hash: e.lfs_hash,
            byte_size: e.byte_size,
            purged,
            provenance,
        });
    }
    Ok(out)
}

pub fn project_dicom_tree(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
) -> Result<Vec<ProjectedEntry>, String> {
    let mut out = Vec::new();
    let mut used_series_dirs: HashSet<(String, String, String)> = HashSet::new();

    for e in smart_tree.flatten() {
        if e.kind == EntryKind::Meta || e.kind == EntryKind::LfsTree {
            continue;
        }
        let fname = e.path.rsplit('/').next().unwrap_or(&e.path);
        if !is_nifti_gz(fname) {
            continue;
        }
        let Some(coords) = parse_payload_coordinates(&e.path) else {
            continue;
        };
        let eff_val = resolve_effective_meta_in_tree(layout, smart_tree, &e.path, true)
            .unwrap_or(Value::Object(Map::new()));
        let eff_meta = eff_val.as_object();

        let subject_dir = eff_meta
            .and_then(|m| m.get("PatientID").and_then(|v| v.as_str()))
            .map(sanitize_slug)
            .filter(|s| !s.is_empty())
            .or_else(|| coords.subject.clone())
            .unwrap_or_else(|| "global".to_string());
        let study_dir = coords
            .study
            .clone()
            .unwrap_or_else(|| "study_001".to_string());
        let inst_stem = sanitize_slug(fname.strip_suffix(".nii.gz").unwrap_or(fname));
        let series_base = coords.series.clone().unwrap_or_else(|| inst_stem.clone());
        let base_series_dir = if coords.task == "data" && coords.source == "raw" {
            series_base
        } else {
            format!("{}_{}_{}", coords.task, coords.source, series_base)
        };
        let series_dir = disambiguate_series_dir(
            &mut used_series_dirs,
            &subject_dir,
            &study_dir,
            &base_series_dir,
            &inst_stem,
        );

        let (purged, provenance) = inspect_leaf_flags(layout, smart_tree, &e);
        let slice_count = eff_meta
            .and_then(|m| m.get("dicom_uid_provenance"))
            .and_then(|p| p.get("original_sop_instance_uids"))
            .and_then(|a| a.as_array())
            .map(|a| a.len().max(1))
            .unwrap_or(1);

        for idx in 1..=slice_count {
            out.push(ProjectedEntry {
                view_path: format!("{subject_dir}/{study_dir}/{series_dir}/slice_{idx:04}.dcm"),
                smart_path: e.path.clone(),
                kind: e.kind,
                object_hash: e.object_hash,
                lfs_hash: e.lfs_hash,
                byte_size: e.byte_size,
                purged,
                provenance: provenance.clone(),
            });
        }
    }
    Ok(out)
}

pub fn project_bids_tree(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
) -> Result<Vec<ProjectedEntry>, String> {
    let mut out = Vec::new();
    let mut used: BTreeSet<String> = BTreeSet::new();

    if let Some(node) = smart_tree.get_path("smart.json")
        && let Some(oh) = node.object_hash
    {
        out.push(ProjectedEntry {
            view_path: "dataset_description.json".to_string(),
            smart_path: "smart.json".to_string(),
            kind: EntryKind::Meta,
            object_hash: oh,
            lfs_hash: None,
            byte_size: node.byte_size,
            purged: false,
            provenance: None,
        });
    }

    for e in smart_tree.flatten() {
        if e.kind == EntryKind::Meta || e.kind == EntryKind::LfsTree {
            continue;
        }
        let fname = e.path.rsplit('/').next().unwrap_or(&e.path);
        let Some(coords) = parse_payload_coordinates(&e.path) else {
            continue;
        };
        let Some(ref subject_uuid) = coords.subject else {
            continue;
        };
        let eff_val = resolve_effective_meta_in_tree(layout, smart_tree, &e.path, false)
            .unwrap_or(Value::Object(Map::new()));
        let eff_meta = eff_val.as_object();

        let bids_sub_label = eff_meta
            .and_then(|m| m.get("bids_subject_id").and_then(|v| v.as_str()))
            .filter(|s| is_bids_label(s))
            .map(String::from)
            .unwrap_or_else(|| subject_uuid.replace('-', ""));
        let sub_folder = format!("sub-{bids_sub_label}");

        let sessionless = eff_meta
            .and_then(|m| m.get("bids_sessionless").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let ses_label = if sessionless {
            None
        } else {
            coords.study.as_deref().map(|s| {
                let stripped = s.strip_prefix("ses-").unwrap_or(s);
                let clean: String = stripped
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect();
                if clean.is_empty() {
                    "01".to_string()
                } else {
                    clean
                }
            })
        };

        let datatype = eff_meta
            .and_then(|m| m.get("bids_datatype").and_then(|v| v.as_str()))
            .unwrap_or("anat");

        let bids_fname = derive_bids_filename(
            &sub_folder,
            ses_label.as_deref(),
            &coords.task,
            coords.series.as_deref(),
            fname,
            eff_meta,
        );

        let prefix = if coords.task == "segmentation" || coords.task != "data" {
            let pipeline = sanitize_slug(&coords.source);
            match ses_label {
                Some(ref ses) => {
                    format!("derivatives/{pipeline}/{sub_folder}/ses-{ses}/{datatype}")
                }
                None => format!("derivatives/{pipeline}/{sub_folder}/{datatype}"),
            }
        } else {
            match ses_label {
                Some(ref ses) => format!("{sub_folder}/ses-{ses}/{datatype}"),
                None => format!("{sub_folder}/{datatype}"),
            }
        };

        let mut vp = format!("{prefix}/{bids_fname}");
        if !used.insert(vp.clone()) {
            vp = format!("{prefix}/{}_{}", coords.source, bids_fname);
            used.insert(vp.clone());
        }

        let (purged, provenance) = inspect_leaf_flags(layout, smart_tree, &e);
        out.push(ProjectedEntry {
            view_path: vp,
            smart_path: e.path,
            kind: e.kind,
            object_hash: e.object_hash,
            lfs_hash: e.lfs_hash,
            byte_size: e.byte_size,
            purged,
            provenance,
        });
    }
    Ok(out)
}

pub fn project_brats_tree(
    layout: &RepoLayout,
    smart_tree: &TreeNode,
) -> Result<Vec<ProjectedEntry>, String> {
    let mut out = Vec::new();
    let mut used: BTreeSet<String> = BTreeSet::new();

    for e in smart_tree.flatten() {
        if e.kind == EntryKind::Meta || e.kind == EntryKind::LfsTree {
            continue;
        }
        let fname = e.path.rsplit('/').next().unwrap_or(&e.path);
        if !is_nifti_gz(fname) {
            continue;
        }
        let Some(coords) = parse_payload_coordinates(&e.path) else {
            continue;
        };
        let Some(ref subject_uuid) = coords.subject else {
            continue;
        };
        let eff_val = resolve_effective_meta_in_tree(layout, smart_tree, &e.path, false)
            .unwrap_or(Value::Object(Map::new()));
        let eff_meta = eff_val.as_object();

        let (legacy_naming, sep) = read_brats_convention(eff_meta);
        let subj_dir = eff_meta
            .and_then(|m| m.get("brats_subject_id").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| subject_uuid.clone());
        let has_study_dir = eff_meta
            .and_then(|m| m.get("brats_has_study_dir").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        let dir_prefix = if has_study_dir {
            format!(
                "{subj_dir}/{}",
                coords.study.as_deref().unwrap_or("study_001")
            )
        } else {
            subj_dir.clone()
        };

        let out_fname = derive_brats_filename(
            &subj_dir,
            &coords.task,
            coords.series.as_deref(),
            fname,
            eff_meta,
            legacy_naming,
            sep,
        );

        let mut vp = format!("{dir_prefix}/{out_fname}");
        if !used.insert(vp.clone()) {
            vp = format!("{dir_prefix}/{}_{}", coords.source, out_fname);
            used.insert(vp.clone());
        }

        let (purged, provenance) = inspect_leaf_flags(layout, smart_tree, &e);
        out.push(ProjectedEntry {
            view_path: vp,
            smart_path: e.path,
            kind: e.kind,
            object_hash: e.object_hash,
            lfs_hash: e.lfs_hash,
            byte_size: e.byte_size,
            purged,
            provenance,
        });
    }
    Ok(out)
}
