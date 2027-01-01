//! Bidirectional view conversion matrix (`SMART`, `DICOM`, `BIDS`, `BraTS`, and custom Python standards)
//! plus metadata-only tree projection and worktree materialization.

pub mod bids;
pub mod brats;
pub mod custom_python;
pub mod dicom;
pub mod projection;
pub mod smart;
pub mod traits;

use std::fs;
use std::io;
use std::path::Path;
use tempfile::Builder as TempBuilder;

use crate::storage::RepoLayout;
use crate::storage::lfs::{has_lfs_raw, is_lfs_purged, materialize_lfs_file, read_lfs_pointer};
use crate::storage::lfs_tree::materialize_lfs_directory;
use crate::storage::object::read_object;
use crate::storage::tree::{EntryKind, TreeNode};
use crate::views::bids::BidsStandard;
use crate::views::brats::BratsStandard;
use crate::views::custom_python::PythonCustomStandard;
use crate::views::dicom::{DicomStandard, make_ephemeral_stage};
use crate::views::smart::SmartStandard;
use crate::views::traits::{
    ConversionReport, ConvertContext, InternalStandard, InternalViewStandard, MaterializeReport,
    Standard, StandardId, ViewMap, copy_dir_recursive,
};

/// Resolve an internal standard into a boxed `InternalViewStandard`.
pub fn get_internal_standard(std_kind: InternalStandard) -> Box<dyn InternalViewStandard> {
    match std_kind {
        InternalStandard::Smart => Box::new(SmartStandard),
        InternalStandard::Dicom => Box::new(DicomStandard),
        InternalStandard::Bids => Box::new(BidsStandard),
        InternalStandard::Brats => Box::new(BratsStandard),
    }
}

/// Resolve any standard (internal OR Python custom standard) for a repository.
pub fn resolve_standard_for_repo(
    layout: &RepoLayout,
    name: &str,
) -> Result<Box<dyn Standard>, String> {
    match StandardId::parse(name)? {
        StandardId::Internal(i) => Ok(match i {
            InternalStandard::Smart => Box::new(SmartStandard),
            InternalStandard::Dicom => Box::new(DicomStandard),
            InternalStandard::Bids => Box::new(BidsStandard),
            InternalStandard::Brats => Box::new(BratsStandard),
        }),
        StandardId::Custom(custom_name) => {
            let py = PythonCustomStandard::load_for_repo(layout, &custom_name)?;
            Ok(Box::new(py))
        }
    }
}

/// Convert directly between ANY two supported standards (all 4x4 internal pairs + custom Python standards).
pub fn convert_between_standards(
    from_name: &str,
    to_name: &str,
    src_dir: &Path,
    dst_dir: &Path,
    ctx: &ConvertContext<'_>,
) -> Result<ConversionReport, String> {
    let from_id = StandardId::parse(from_name)?;
    let to_id = StandardId::parse(to_name)?;

    match (&from_id, &to_id) {
        (StandardId::Internal(f), StandardId::Internal(t)) => {
            let src_std = get_internal_standard(*f);
            src_std.convert_to(*t, src_dir, dst_dir, ctx)
        }
        _ => {
            let from_std = resolve_standard_standalone(ctx.layout, from_name)?;
            let to_std = resolve_standard_standalone(ctx.layout, to_name)?;

            match (&from_id, &to_id) {
                (_, StandardId::Internal(InternalStandard::Smart)) => {
                    from_std.to_smart(src_dir, dst_dir, ctx)
                }
                (StandardId::Internal(InternalStandard::Smart), _) => {
                    to_std.from_smart(src_dir, dst_dir, ctx)
                }
                _ => {
                    let tmp = make_ephemeral_stage("custom_convert_hub")?;
                    from_std.to_smart(src_dir, tmp.path(), ctx)?;
                    let mut rep = to_std.from_smart(tmp.path(), dst_dir, ctx)?;
                    rep.from_standard = from_std.name().to_string();
                    Ok(rep)
                }
            }
        }
    }
}

fn resolve_standard_standalone(
    layout_opt: Option<&RepoLayout>,
    name: &str,
) -> Result<Box<dyn Standard>, String> {
    if let Some(layout) = layout_opt {
        return resolve_standard_for_repo(layout, name);
    }
    match StandardId::parse(name)? {
        StandardId::Internal(i) => Ok(match i {
            InternalStandard::Smart => Box::new(SmartStandard),
            InternalStandard::Dicom => Box::new(DicomStandard),
            InternalStandard::Bids => Box::new(BidsStandard),
            InternalStandard::Brats => Box::new(BratsStandard),
        }),
        StandardId::Custom(custom_name) => {
            let global_root = RepoLayout::global_custom_convert_dir().ok_or_else(|| {
                format!("custom standard '{custom_name}' requires a repository or ~/.config/git-med/custom_convert")
            })?;
            let dir = global_root.join(&custom_name);
            let py = PythonCustomStandard::load_from_dir(&custom_name, &dir, true)?;
            Ok(Box::new(py))
        }
    }
}

/// Materialize a canonical SMART `TreeNode` into `dst_worktree` in the specified view.
/// Stages the complete materialized/converted output into an isolated temp directory FIRST
/// before clearing/swapping `dst_worktree`, so a failed conversion or missing LFS object NEVER
/// wipes the user's working tree (`M-12`). Writes `.git-med/view_map.json` (zero `.view.*` dotfiles!).
pub fn materialize_tree_into_view(
    layout: &RepoLayout,
    tree: &mut TreeNode,
    view_name: &str,
    dst_worktree: &Path,
    ctx: &ConvertContext<'_>,
) -> Result<MaterializeReport, String> {
    let standard = resolve_standard_for_repo(layout, view_name)?;
    let projected = standard.project_paths(layout, tree)?;

    fs::create_dir_all(dst_worktree).map_err(|e| format!("failed creating worktree: {e}"))?;
    let tmp_root = layout.tmp_dir();
    fs::create_dir_all(&tmp_root).map_err(|e| format!("failed creating .git-med/tmp: {e}"))?;

    // 1. Stage complete target view output BEFORE touching `dst_worktree`
    if standard.id() == StandardId::Internal(InternalStandard::Smart) {
        let view_stage = TempBuilder::new()
            .prefix("view_smart_")
            .tempdir_in(&tmp_root)
            .map_err(|e| format!("failed creating staging dir: {e}"))?;
        let report = materialize_smart_dir(layout, tree, view_stage.path(), ctx)?;

        clear_worktree(dst_worktree).map_err(|e| format!("failed clearing worktree: {e}"))?;
        move_dir_contents(view_stage.path(), dst_worktree)
            .map_err(|e| format!("failed installing SMART worktree: {e}"))?;

        let vmap = ViewMap::from_projected("SMART", &projected);
        vmap.save(&layout.view_map_path())
            .map_err(|e| format!("failed writing view_map.json: {e}"))?;
        return Ok(report);
    }

    // 2. For non-SMART views (DICOM, BIDS, BraTS, custom Python):
    //    Stage SMART -> run `standard.from_smart` into `view_stage` -> ONLY swap on 100% success!
    let smart_stage = TempBuilder::new()
        .prefix("smart_src_")
        .tempdir_in(&tmp_root)
        .map_err(|e| format!("failed creating SMART stage dir: {e}"))?;
    let view_stage = TempBuilder::new()
        .prefix("view_out_")
        .tempdir_in(&tmp_root)
        .map_err(|e| format!("failed creating view stage dir: {e}"))?;

    let mut smart_rep = materialize_smart_dir(layout, tree, smart_stage.path(), ctx)?;
    let conv = standard.from_smart(smart_stage.path(), view_stage.path(), ctx)?;
    smart_rep.view = standard.name().to_string();
    smart_rep.materialized_files = conv.files_written;

    clear_worktree(dst_worktree).map_err(|e| format!("failed clearing worktree: {e}"))?;
    move_dir_contents(view_stage.path(), dst_worktree)
        .map_err(|e| format!("failed installing '{}' worktree: {e}", standard.name()))?;

    let vmap = ViewMap::from_projected(standard.name(), &projected);
    vmap.save(&layout.view_map_path())
        .map_err(|e| format!("failed writing view_map.json: {e}"))?;
    Ok(smart_rep)
}

/// Move all top-level entries from `src_dir` into `dst_dir` (rename first, copy fallback if cross-device).
pub(crate) fn move_dir_contents(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dst_dir)?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let sp = entry.path();
        let dp = dst_dir.join(&name);
        if dp.exists() {
            if dp.is_dir() {
                fs::remove_dir_all(&dp)?;
            } else {
                fs::remove_file(&dp)?;
            }
        }
        if fs::rename(&sp, &dp).is_err() {
            if sp.is_dir() {
                copy_dir_recursive(&sp, &dp)?;
            } else {
                if let Some(p) = dp.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::copy(&sp, &dp)?;
            }
        }
    }
    Ok(())
}

/// Merge all files from `src_dir` into `dst_dir` without deleting unrelated existing files in `dst_dir`.
#[cfg_attr(not(feature = "remote"), allow(dead_code))]
pub(crate) fn overlay_dir_contents(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dst_dir)?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git-med" || name == ".git" {
            continue;
        }
        let sp = entry.path();
        let dp = dst_dir.join(&name);
        if sp.is_dir() {
            overlay_dir_contents(&sp, &dp)?;
        } else if sp.is_file() {
            if let Some(p) = dp.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

/// Materialize canonical SMART `TreeNode` entries into `dst_dir`, updating `node.materialized` flags.
pub fn materialize_smart_dir(
    layout: &RepoLayout,
    tree: &mut TreeNode,
    dst_dir: &Path,
    ctx: &ConvertContext<'_>,
) -> Result<MaterializeReport, String> {
    fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;
    let mut rep = MaterializeReport {
        view: "SMART".to_string(),
        materialized_files: 0,
        skipped_dehydrated_lfs: 0,
        skipped_purged_lfs: 0,
    };
    materialize_node_rec(layout, tree, dst_dir, "", ctx, &mut rep)?;
    Ok(rep)
}

fn materialize_node_rec(
    layout: &RepoLayout,
    node: &mut TreeNode,
    dst_root: &Path,
    prefix: &str,
    ctx: &ConvertContext<'_>,
    rep: &mut MaterializeReport,
) -> Result<(), String> {
    for (name, m) in &mut node.meta {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if let Some(oh) = m.object_hash {
            let (_, body) = read_object(layout, &oh)
                .map_err(|e| format!("failed reading meta '{rel}': {e}"))?;
            let out_path = dst_root.join(&rel);
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            fs::write(&out_path, body).map_err(|e| e.to_string())?;
            m.materialized = true;
            rep.materialized_files += 1;
        }
    }

    for (name, e) in &mut node.entries {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match e.kind {
            EntryKind::Dir => {
                materialize_node_rec(layout, e, dst_root, &rel, ctx, rep)?;
            }
            EntryKind::Blob | EntryKind::Meta => {
                if let Some(oh) = e.object_hash {
                    let (_, body) = read_object(layout, &oh)
                        .map_err(|err| format!("failed reading blob '{rel}': {err}"))?;
                    let out_path = dst_root.join(&rel);
                    if let Some(p) = out_path.parent() {
                        fs::create_dir_all(p).map_err(|e| e.to_string())?;
                    }
                    fs::write(&out_path, body).map_err(|e| e.to_string())?;
                    e.materialized = true;
                    rep.materialized_files += 1;
                }
            }
            EntryKind::LfsFile | EntryKind::LfsTree => {
                let Some(oh) = e.object_hash else { continue };
                let ptr = read_lfs_pointer(layout, &oh)
                    .map_err(|err| format!("failed reading LFS pointer '{rel}': {err}"))?;
                e.lfs_hash = Some(ptr.hash);
                e.byte_size = Some(ptr.size);

                if ptr.purged || is_lfs_purged(layout, &ptr.hash) {
                    e.materialized = false;
                    rep.skipped_purged_lfs += 1;
                    continue;
                }

                if !has_lfs_raw(layout, &ptr.hash) {
                    if ctx.allow_missing_lfs {
                        e.materialized = false;
                        rep.skipped_dehydrated_lfs += 1;
                        continue;
                    }
                    return Err(format!(
                        "missing local LFS object {} for '{}' (run `git-med download {}`)",
                        ptr.hash, rel, rel
                    ));
                }

                let out_path = dst_root.join(&rel);
                if e.kind == EntryKind::LfsTree {
                    materialize_lfs_directory(layout, &ptr.hash, &out_path).map_err(|err| {
                        format!("failed materializing LFS directory '{rel}': {err}")
                    })?;
                } else {
                    materialize_lfs_file(layout, &ptr.hash, &out_path)
                        .map_err(|err| format!("failed materializing LFS file '{rel}': {err}"))?;
                }
                e.materialized = true;
                rep.materialized_files += 1;
            }
        }
    }
    Ok(())
}

pub fn clear_worktree(worktree_root: &Path) -> io::Result<()> {
    if !worktree_root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(worktree_root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git-med" || name == ".git" || name == ".gitignore" {
            continue;
        }
        let p = entry.path();
        if p.is_dir() {
            fs::remove_dir_all(p)?;
        } else {
            fs::remove_file(p)?;
        }
    }
    Ok(())
}
