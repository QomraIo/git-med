use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(feature = "cli")]
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::smart::ComplianceReport;
use crate::storage::commit::resolve_head;
use crate::storage::lfs::{ingest_lfs_file, is_lfs_tracked, load_lfs_patterns};
use crate::storage::lfs_tree::{ingest_lfs_directory, is_atomic_lfs_dir_name};
use crate::storage::object::{read_object, write_object_from_file};
use crate::storage::tree::{EntryKind, FileStatCache, IndexLock, TreeNode};
use crate::storage::{ObjectType, RepoLayout};
#[cfg(feature = "cli")]
use crate::views::custom_python::{list_custom_standards, scaffold_custom_standard};
use crate::views::dicom::make_ephemeral_stage;
use crate::views::resolve_standard_for_repo;
use crate::views::traits::{ConvertContext, InternalStandard, StandardId, collect_workspace_files};

#[derive(Debug)]
pub enum AddError {
    /// Strict atomic compliance failure: 0 objects written, index bit-for-bit untouched.
    NonCompliant(ComplianceReport),
    Other(String),
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonCompliant(rep) => write!(f, "{}", rep.format_human()),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for AddError {}

#[derive(Debug, Clone)]
pub struct AddSummary {
    pub standard: String,
    pub staged_files: usize,
    pub preserved_dehydrated_lfs: usize,
}

/// Atomically validate and stage the working tree of `repo_root` against the active standard.
///
/// Guarantees:
/// 1. Runs `active_standard.is_on_standard(...)` strictly read-only BEFORE touching `.git-med/objects/`,
///    `.git-med/lfs/objects/`, or `.git-med/index`.
/// 2. If non-compliant, returns `Err(AddError::NonCompliant(report))` with **zero objects written**
///    and `.git-med/index` bit-for-bit untouched!
/// 3. In SMART view with explicit `target_paths`, stages ONLY those validated paths overlaid onto
///    `existing_tree` (preventing unvalidated files from sneaking into the index, `B-02`).
/// 4. In non-SMART views (`DICOM`, `BIDS`, `BraTS`, custom), validates the full workspace before
///    `to_smart(...)` and deep-merges generated JSON onto existing SMART metadata (`H-09`, `B-03`).
/// 5. Preserves unmaterialized (`materialized == false`) LFS entries from partial clones (`--without-lfs`)
///    so editing metadata or adding new files never deletes dehydrated remote data.
pub fn add_in(repo_root: &Path, target_paths: &[PathBuf]) -> Result<AddSummary, AddError> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(AddError::Other(format!(
            "not a git-med repository: {}",
            repo_root.display()
        )));
    }

    // 1. Acquire exclusive RAII index lock (auto-deleted on any failure/panic)
    let index_lock = IndexLock::acquire(&layout).map_err(|e| AddError::Other(e.to_string()))?;

    // 2. Resolve active standard from `.git-med/VIEW`
    let view_name = layout
        .read_view_name()
        .map_err(|e| AddError::Other(format!("failed reading VIEW: {e}")))?;
    let standard = resolve_standard_for_repo(&layout, &view_name).map_err(AddError::Other)?;

    // 3. Load existing index read-only (needed for incremental sidecar target checks, stat cache,
    //    metadata deep-merge, and preserving unmaterialized partial-clone LFS entries).
    let existing_tree = TreeNode::load_index(&layout.index_path())
        .map_err(|e| AddError::Other(format!("failed loading index: {e}")))?;

    let is_smart = standard.id() == StandardId::Internal(InternalStandard::Smart);
    let patterns = load_lfs_patterns(&layout);
    let mut new_tree: TreeNode;
    let staged_count: usize;

    if is_smart {
        if target_paths.is_empty() {
            // Full SMART workspace staging
            let all_items = collect_workspace_files(repo_root)
                .map_err(|e| AddError::Other(format!("failed scanning files: {e}")))?;
            let report = standard
                .is_on_standard(repo_root, &all_items)
                .map_err(AddError::Other)?;
            if !report.compliant {
                return Err(AddError::NonCompliant(report));
            }
            new_tree = TreeNode::new_root();
            staged_count = index_smart_directory(
                &layout,
                repo_root,
                &all_items,
                &existing_tree,
                &patterns,
                &mut new_tree,
            )
            .map_err(AddError::Other)?;
        } else {
            // Incremental SMART pathspec staging (B-02): validate ONLY `candidates` (using
            // existing indexed paths as valid targets for sidecars/relations) and overlay
            // ONLY `candidates` onto `existing_tree` so unvalidated workspace files are never staged.
            let candidates = collect_target_candidates(repo_root, target_paths)
                .map_err(|e| AddError::Other(format!("failed scanning files: {e}")))?;
            let indexed_paths: HashSet<String> = existing_tree
                .flatten()
                .into_iter()
                .map(|e| e.path)
                .collect();
            let report = crate::smart::validator::validate_smart_workspace_with_indexed(
                repo_root,
                &candidates,
                Some(&indexed_paths),
            );
            if !report.compliant {
                return Err(AddError::NonCompliant(report));
            }
            new_tree = existing_tree.clone();
            staged_count = index_smart_directory(
                &layout,
                repo_root,
                &candidates,
                &existing_tree,
                &patterns,
                &mut new_tree,
            )
            .map_err(AddError::Other)?;
        }
    } else {
        // Non-SMART views convert the entire worktree via `standard.to_smart(repo_root, ...)`.
        // Verify any explicit pathspecs exist, then ALWAYS validate the full workspace read-only
        // before conversion so no unvalidated file can ever bypass `is_on_standard` (B-02).
        if !target_paths.is_empty() {
            let _ = collect_target_candidates(repo_root, target_paths)
                .map_err(|e| AddError::Other(format!("failed scanning files: {e}")))?;
        }
        let all_files = collect_workspace_files(repo_root)
            .map_err(|e| AddError::Other(format!("failed scanning files: {e}")))?;
        let report = standard
            .is_on_standard(repo_root, &all_files)
            .map_err(AddError::Other)?;
        if !report.compliant {
            return Err(AddError::NonCompliant(report));
        }

        new_tree = TreeNode::new_root();
        let stage_dir = make_ephemeral_stage("add_stage").map_err(AddError::Other)?;
        let (_, head_opt) = resolve_head(&layout).map_err(|e| AddError::Other(e.to_string()))?;
        let ctx = ConvertContext::for_repo(&layout, head_opt);
        standard
            .to_smart(repo_root, stage_dir.path(), &ctx)
            .map_err(AddError::Other)?;

        // H-09 & B-03: Deep-merge newly generated JSON metadata onto existing SMART JSON objects
        // from `existing_tree` so rich SMART fields (`codes`, `target_sources`, `exclude_sources`,
        // `composite`, custom fields, and prior `original_content_blake3`) are never silently dropped.
        merge_existing_smart_metadata(&layout, &existing_tree, stage_dir.path())
            .map_err(AddError::Other)?;

        // Defense-in-depth: validate converted SMART tree before indexing a single byte.
        // Pass existing indexed paths so sidecars referencing preserved/dehydrated assets validate.
        let smart_items = collect_workspace_files(stage_dir.path())
            .map_err(|e| AddError::Other(e.to_string()))?;
        let indexed_paths: HashSet<String> = existing_tree
            .flatten()
            .into_iter()
            .map(|e| e.path)
            .collect();
        let smart_rep = crate::smart::validator::validate_smart_workspace_with_indexed(
            stage_dir.path(),
            &smart_items,
            Some(&indexed_paths),
        );
        if !smart_rep.compliant {
            return Err(AddError::Other(format!(
                "internal/custom conversion from '{}' produced invalid SMART output:\n{}",
                standard.name(),
                smart_rep.format_human()
            )));
        }
        staged_count = index_smart_directory(
            &layout,
            stage_dir.path(),
            &smart_items,
            &existing_tree,
            &patterns,
            &mut new_tree,
        )
        .map_err(AddError::Other)?;

        // Also preserve SMART-only non-view assets (e.g. `*.ome.zarr/`, `data/stimuli`, `_meta.json`)
        // that cannot be represented in lossy/subset views like DICOM/BIDS/BraTS!
        preserve_non_projected_smart_assets(
            &layout,
            standard.as_ref(),
            &existing_tree,
            &mut new_tree,
        );
    }

    // 7. Preserve unmaterialized (`materialized == false`) LFS entries from partial clones
    let preserved_dehydrated = preserve_unmaterialized_lfs(&existing_tree, &mut new_tree);

    // 8. Compute SHA-256 tree hashes & atomically commit `.git-med/index`
    new_tree
        .compute_tree_hash()
        .map_err(|e| AddError::Other(format!("failed computing tree hash: {e}")))?;
    index_lock
        .commit(&new_tree)
        .map_err(|e| AddError::Other(format!("failed committing index: {e}")))?;

    Ok(AddSummary {
        standard: standard.name().to_string(),
        staged_files: staged_count,
        preserved_dehydrated_lfs: preserved_dehydrated,
    })
}

/// Deep-merge newly converted SMART JSON metadata in `stage_root` onto any matching JSON
/// metadata object already indexed in `existing_tree` (`H-09`, `B-03`).
fn merge_existing_smart_metadata(
    layout: &RepoLayout,
    existing_tree: &TreeNode,
    stage_root: &Path,
) -> Result<(), String> {
    let staged_files = collect_workspace_files(stage_root).map_err(|e| e.to_string())?;
    for abs in staged_files {
        if !abs.is_file() {
            continue;
        }
        let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !fname.ends_with(".json") {
            continue;
        }
        let rel = abs
            .strip_prefix(stage_root)
            .map_err(|e| format!("staged path outside root: {e}"))?;
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let Some(prev_node) = existing_tree.get_path(&rel_str) else {
            continue;
        };
        let Some(prev_hash) = prev_node.object_hash else {
            continue;
        };
        if !matches!(prev_node.kind, EntryKind::Meta | EntryKind::Blob) {
            continue;
        }
        let Ok((_, prev_bytes)) = read_object(layout, &prev_hash) else {
            continue;
        };
        let Ok(mut prev_val) = serde_json::from_slice::<Value>(&prev_bytes) else {
            continue;
        };
        let Ok(new_bytes) = fs::read(&abs) else {
            continue;
        };
        let Ok(new_val) = serde_json::from_slice::<Value>(&new_bytes) else {
            continue;
        };
        if prev_val.is_object() && new_val.is_object() {
            merge_smart_json_object(&mut prev_val, new_val);
            let merged_bytes = serde_json::to_vec_pretty(&prev_val).map_err(|e| e.to_string())?;
            fs::write(&abs, merged_bytes).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn merge_smart_json_object(base: &mut Value, overlay: Value) {
    let (Some(bmap), Value::Object(omap)) = (base.as_object_mut(), overlay) else {
        return;
    };

    // Preserve mutually exclusive `keys` vs `layers` in segmentation_keys*.json
    if omap.contains_key("keys") {
        bmap.remove("layers");
    } else if omap.contains_key("layers") {
        bmap.remove("keys");
    }

    for (k, v) in omap {
        if k == "dicom_uid_provenance" {
            // Belt-and-suspenders guard for B-03: preserve prior `original_content_blake3`
            // whenever `original_sop_instance_uids` match.
            let merged_prov = match (bmap.get(&k), v) {
                (Some(Value::Object(prev_prov)), Value::Object(mut new_prov)) => {
                    let same_sops = prev_prov
                        .get("original_sop_instance_uids")
                        .and_then(|s| s.as_array())
                        .filter(|a| !a.is_empty())
                        == new_prov
                            .get("original_sop_instance_uids")
                            .and_then(|s| s.as_array())
                            .filter(|a| !a.is_empty());
                    if same_sops
                        && let Some(prev_b3) = prev_prov
                            .get("original_content_blake3")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                    {
                        new_prov.insert(
                            "original_content_blake3".to_string(),
                            Value::String(prev_b3.to_string()),
                        );
                    }
                    Value::Object(new_prov)
                }
                (_, other) => other,
            };
            bmap.insert(k, merged_prov);
            continue;
        }
        match (bmap.get_mut(&k), v) {
            (Some(existing), new_v @ Value::Object(_)) if existing.is_object() => {
                merge_smart_json_object(existing, new_v);
            }
            (_, new_v) => {
                bmap.insert(k, new_v);
            }
        }
    }
}

fn collect_target_candidates(
    repo_root: &Path,
    target_paths: &[PathBuf],
) -> io::Result<Vec<PathBuf>> {
    if target_paths.is_empty() {
        return collect_workspace_files(repo_root);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in target_paths {
        let abs = if raw.is_absolute() {
            raw.clone()
        } else {
            repo_root.join(raw)
        };
        if !abs.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("pathspec '{}' did not match any files", raw.display()),
            ));
        }
        if abs.is_dir() {
            let name = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if is_atomic_lfs_dir_name(name) {
                if seen.insert(abs.clone()) {
                    out.push(abs);
                }
            } else {
                for f in collect_workspace_files(&abs)? {
                    if seen.insert(f.clone()) {
                        out.push(f);
                    }
                }
            }
        } else if abs.is_file() && seen.insert(abs.clone()) {
            out.push(abs);
        }
    }
    out.sort();
    Ok(out)
}

fn index_smart_directory(
    layout: &RepoLayout,
    smart_root: &Path,
    items: &[PathBuf],
    existing_tree: &TreeNode,
    lfs_patterns: &[String],
    out_tree: &mut TreeNode,
) -> Result<usize, String> {
    let mut count = 0usize;
    for abs in items {
        let rel = abs
            .strip_prefix(smart_root)
            .map_err(|e| format!("path outside root: {e}"))?;
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if rel_str.is_empty() || rel_str.starts_with(".git-med") || rel_str.starts_with(".git") {
            continue;
        }
        let segs: Vec<&str> = rel_str.split('/').collect();
        let depth = segs.len().saturating_sub(1);
        let Some(&fname) = segs.last() else {
            continue;
        };

        let leaf = if abs.is_dir() && is_atomic_lfs_dir_name(fname) {
            let (obj_h, lfs_h, total_sz) = ingest_lfs_directory(layout, abs, None)
                .map_err(|e| format!("failed ingesting atomic directory '{rel_str}': {e}"))?;
            TreeNode::new_leaf(
                fname,
                EntryKind::LfsTree,
                obj_h,
                Some(lfs_h),
                Some(total_sz),
                true,
            )
        } else if TreeNode::is_smart_meta_filename(fname, depth) {
            let size = fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
            let obj_h = write_object_from_file(layout, abs, ObjectType::Meta)
                .map_err(|e| format!("failed writing meta '{rel_str}': {e}"))?;
            let mut node =
                TreeNode::new_leaf(fname, EntryKind::Meta, obj_h, None, Some(size), true);
            if let Ok(st) = FileStatCache::from_path(abs) {
                node.stat = st;
            }
            node
        } else if is_lfs_tracked(Path::new(&rel_str), lfs_patterns) {
            // Fast stat-cache check against existing index
            let stat = FileStatCache::from_path(abs).ok();
            let reused = stat.and_then(|st| {
                existing_tree.get_path(&rel_str).and_then(|prev| {
                    if prev.kind == EntryKind::LfsFile
                        && prev.materialized
                        && prev.stat == st
                        && prev.object_hash.is_some()
                    {
                        Some(prev.clone())
                    } else {
                        None
                    }
                })
            });
            if let Some(prev) = reused {
                prev
            } else {
                let (obj_h, lfs_h, size) = ingest_lfs_file(layout, abs, None)
                    .map_err(|e| format!("failed ingesting LFS file '{rel_str}': {e}"))?;
                let mut node = TreeNode::new_leaf(
                    fname,
                    EntryKind::LfsFile,
                    obj_h,
                    Some(lfs_h),
                    Some(size),
                    true,
                );
                if let Some(st) = stat {
                    node.stat = st;
                }
                node
            }
        } else {
            let size = fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
            let obj_h = write_object_from_file(layout, abs, ObjectType::Blob)
                .map_err(|e| format!("failed writing blob '{rel_str}': {e}"))?;
            let mut node =
                TreeNode::new_leaf(fname, EntryKind::Blob, obj_h, None, Some(size), true);
            if let Ok(st) = FileStatCache::from_path(abs) {
                node.stat = st;
            }
            node
        };

        out_tree.insert_path(&rel_str, leaf)?;
        count += 1;
    }
    Ok(count)
}

fn preserve_non_projected_smart_assets(
    layout: &RepoLayout,
    standard: &dyn crate::views::traits::Standard,
    existing_tree: &TreeNode,
    new_tree: &mut TreeNode,
) {
    let projected_smart_paths: HashSet<String> = standard
        .project_paths(layout, existing_tree)
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.smart_path)
        .collect();

    for entry in existing_tree.flatten() {
        if !projected_smart_paths.contains(&entry.path)
            && new_tree.get_path(&entry.path).is_none()
            && let Some(orig) = existing_tree.get_path(&entry.path)
        {
            let _ = new_tree.insert_path(&entry.path, orig.clone());
        }
    }
}

fn preserve_unmaterialized_lfs(existing_tree: &TreeNode, new_tree: &mut TreeNode) -> usize {
    let mut preserved = 0usize;
    for entry in existing_tree.flatten() {
        if !entry.materialized
            && entry.kind.is_lfs()
            && new_tree.get_path(&entry.path).is_none()
            && let Some(orig) = existing_tree.get_path(&entry.path)
            && new_tree.insert_path(&entry.path, orig.clone()).is_ok()
        {
            preserved += 1;
        }
    }
    preserved
}

/// Interactive/non-interactive CLI handler for `git-med add [paths...] [--non-interactive]`.
#[cfg(feature = "cli")]
pub fn add_cli(args: &[String]) {
    let mut non_interactive = false;
    let mut paths: Vec<PathBuf> = Vec::new();
    for a in &args[2..] {
        if a == "--non-interactive" || a == "-n" {
            non_interactive = true;
        } else if a == "." || a == "--all" || a == "-A" {
            paths.clear();
        } else if !a.starts_with('-') {
            paths.push(PathBuf::from(a));
        }
    }

    let repo_root = Path::new(".");
    match add_in(repo_root, &paths) {
        Ok(summary) => {
            println!(
                "Staged {} file(s) using standard '{}'.",
                summary.staged_files, summary.standard
            );
            if summary.preserved_dehydrated_lfs > 0 {
                println!(
                    "Preserved {} unmaterialized partial-clone LFS entry(ies).",
                    summary.preserved_dehydrated_lfs
                );
            }
        }
        Err(AddError::NonCompliant(report)) => {
            eprintln!("{}", report.format_human());
            eprintln!("Nothing was staged (.git-med/index is unchanged).");

            let interactive = !non_interactive && io::stdin().is_terminal();
            if !interactive {
                eprintln!(
                    "Options:\n  1. Fix the compliance issue(s) above and re-run `git-med add`\n  2. Or switch to a custom view: place converter.py in .git-med/custom_convert/<name>/ and run `git-med view <name>`"
                );
                std::process::exit(2);
            }

            let layout = RepoLayout::worktree(repo_root);
            let existing_customs = list_custom_standards(&layout);
            eprintln!("\nHow would you like to proceed?");
            eprintln!("  [1] Use or create a custom view (optionally name it)");
            eprintln!("  [2] Abort and fix the issue(s)");
            eprint!("Select [1/2]: ");
            let _ = io::stderr().flush();

            let mut choice = String::new();
            if io::stdin().read_line(&mut choice).is_err() || choice.trim() != "1" {
                eprintln!("Aborted. Fix the reported issue(s) and run `git-med add` again.");
                std::process::exit(2);
            }

            if !existing_customs.is_empty() {
                let names: Vec<String> = existing_customs
                    .iter()
                    .map(|(n, is_g)| {
                        if *is_g {
                            format!("{n} (global)")
                        } else {
                            n.clone()
                        }
                    })
                    .collect();
                eprintln!("Available custom standards: {}", names.join(", "));
            }
            eprint!("Enter custom view name [default: custom]: ");
            let _ = io::stderr().flush();
            let mut cname_in = String::new();
            let _ = io::stdin().read_line(&mut cname_in);
            let cname = if cname_in.trim().is_empty() {
                "custom".to_string()
            } else {
                cname_in.trim().to_string()
            };

            if layout.resolve_custom_standard(&cname).is_some() {
                // Existing custom view (local or global): switch to it and retry `add`!
                if let Err(e) = layout.write_view_name(&cname) {
                    eprintln!("failed to switch view to '{cname}': {e}");
                    std::process::exit(1);
                }
                match add_in(repo_root, &paths) {
                    Ok(summary) => {
                        println!(
                            "Switched view to '{}' and staged {} file(s).",
                            summary.standard, summary.staged_files
                        );
                    }
                    Err(e) => {
                        eprintln!("git-med add failed under custom view '{cname}': {e}");
                        std::process::exit(2);
                    }
                }
            } else {
                match scaffold_custom_standard(&layout, &cname) {
                    Ok(dir) => {
                        let _ = layout.write_view_name(&cname);
                        println!(
                            "Scaffolded custom standard '{}' at {}",
                            cname,
                            dir.display()
                        );
                        println!(
                            "Implement is_on_standard, to_SMART, and from_SMART in {}/converter.py, then re-run `git-med add`.",
                            dir.display()
                        );
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("failed to scaffold custom standard '{cname}': {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        Err(AddError::Other(msg)) => {
            eprintln!("git-med add failed: {msg}");
            std::process::exit(1);
        }
    }
}
