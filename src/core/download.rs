use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use tempfile::Builder as TempBuilder;

use crate::core::env_config::lfs_concurrency;
use crate::core::remote::get_remote_in;
use crate::remote::GitHttpClient;
use crate::remote::lfs_client::LfsDownloadTarget;
use crate::storage::RepoLayout;
use crate::storage::commit::resolve_head;
use crate::storage::hash::LfsHash;
use crate::storage::lfs::{
    LfsKind, has_lfs_raw, is_lfs_purged, materialize_lfs_file, read_lfs_pointer,
};
use crate::storage::lfs_tree::materialize_lfs_directory_subpath;
use crate::storage::tree::{EntryKind, TreeNode};
use crate::views::traits::{ConvertContext, InternalStandard, StandardId, ViewMap};
use crate::views::{materialize_smart_dir, overlay_dir_contents, resolve_standard_for_repo};

struct MatchedLfsEntry {
    view_path: String,
    smart_path: String,
    lfs_hash: LfsHash,
    kind: LfsKind,
    subpaths: Option<Vec<String>>,
}

/// Structured report returned by `download_paths_in`.
#[derive(Debug, Clone)]
pub struct DownloadReport {
    pub matched_paths: Vec<String>,
    pub downloaded_hashes: usize,
    pub cached_hashes: usize,
    pub purged_paths: Vec<(String, LfsHash)>,
}

/// Selectively download LFS files and directories (`git-med download file1 dir2 ...`)
/// resolving requested paths in the **current active view** (`SMART`, `DICOM`, `BIDS`, `BraTS`, or custom),
/// fetching only missing BLAKE3 objects (including recursive or subpath-filtered `*.ome.zarr/` manifests & chunks),
/// verifying BLAKE3 integrity, incrementally materializing into the active view WITHOUT wiping unstaged
/// local worktree edits (`M-07`), and reporting any `"purged"` (`410 Gone`) root or descendant paths (`H-10`).
pub fn download_paths_in(
    repo_root: &Path,
    requested_paths: &[String],
    download_all: bool,
    remote_name: &str,
    concurrency: usize,
) -> Result<DownloadReport, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    if !download_all && requested_paths.is_empty() {
        return Err("specify one or more files/directories to download, or pass --all".to_string());
    }

    let remote = get_remote_in(repo_root, remote_name)?
        .ok_or_else(|| format!("remote '{remote_name}' is not configured"))?;

    let mut tree = TreeNode::load_index(&layout.index_path())
        .map_err(|e| format!("failed loading index: {e}"))?;
    let view_name = layout.read_view_name().map_err(|e| e.to_string())?;
    let standard = resolve_standard_for_repo(&layout, &view_name)?;
    let projected = standard.project_paths(&layout, &tree)?;

    // Resolve requested view-paths (or SMART paths) -> matching projected LFS entries
    // Map `smart_path -> Option<Vec<String>>` where `None` means full file/tree download and
    // `Some(subpaths)` means only those subpaths inside an `LfsTree` (e.g. `slide.ome.zarr/0`).
    let mut matched_subpaths: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    let mut matched_view_paths: Vec<String> = Vec::new();

    if download_all {
        for p in &projected {
            if p.kind.is_lfs() {
                matched_subpaths.insert(p.smart_path.clone(), None);
                matched_view_paths.push(p.view_path.clone());
            }
        }
    } else {
        for raw_req in requested_paths {
            let norm = raw_req
                .trim()
                .trim_start_matches("./")
                .trim_matches('/')
                .replace('\\', "/");
            let mut hit_any = false;
            for p in &projected {
                let view_sub = norm
                    .strip_prefix(&format!("{}/", p.view_path))
                    .map(str::to_string);
                let smart_sub = if !norm.is_empty() {
                    norm.strip_prefix(&format!("{}/", p.smart_path))
                        .map(str::to_string)
                } else {
                    None
                };

                let matches_view = norm.is_empty()
                    || p.view_path == norm
                    || p.view_path.starts_with(&format!("{norm}/"))
                    || view_sub.is_some();
                let matches_smart = !norm.is_empty()
                    && (p.smart_path == norm
                        || p.smart_path.starts_with(&format!("{norm}/"))
                        || smart_sub.is_some());
                if matches_view || matches_smart {
                    hit_any = true;
                    if p.kind.is_lfs() {
                        let sub_opt = if p.kind == EntryKind::LfsTree {
                            view_sub.or(smart_sub).filter(|s| !s.is_empty())
                        } else {
                            None
                        };
                        match matched_subpaths.get_mut(&p.smart_path) {
                            None => {
                                matched_subpaths
                                    .insert(p.smart_path.clone(), sub_opt.map(|s| vec![s]));
                            }
                            Some(existing) => {
                                if let (Some(list), Some(sub)) = (existing.as_mut(), sub_opt) {
                                    if !list.contains(&sub) {
                                        list.push(sub);
                                    }
                                } else {
                                    // Full download overrides any partial subpath filter
                                    *existing = None;
                                }
                            }
                        }
                        matched_view_paths.push(p.view_path.clone());
                    }
                }
            }
            if !hit_any {
                return Err(format!(
                    "pathspec '{raw_req}' did not match any files or directories in view '{view_name}'"
                ));
            }
        }
    }

    let mut targets: Vec<LfsDownloadTarget> = Vec::new();
    let mut smart_to_lfs: Vec<MatchedLfsEntry> = Vec::new();

    for (smart_p, subpaths_opt) in &matched_subpaths {
        if let Some(node) = tree.get_path(smart_p)
            && (node.kind == EntryKind::LfsFile || node.kind == EntryKind::LfsTree)
            && let Some(oh) = node.object_hash
        {
            let ptr = read_lfs_pointer(&layout, &oh)
                .map_err(|e| format!("failed reading LFS pointer '{smart_p}': {e}"))?;
            match subpaths_opt {
                Some(subs) if ptr.kind == LfsKind::Tree && !subs.is_empty() => {
                    for sub in subs {
                        targets.push(LfsDownloadTarget {
                            hash: ptr.hash,
                            kind: ptr.kind,
                            subpath: Some(sub.clone()),
                        });
                    }
                }
                _ => {
                    targets.push(LfsDownloadTarget {
                        hash: ptr.hash,
                        kind: ptr.kind,
                        subpath: None,
                    });
                }
            }
            let display_view = projected
                .iter()
                .find(|p| &p.smart_path == smart_p)
                .map(|p| p.view_path.clone())
                .unwrap_or_else(|| smart_p.clone());
            smart_to_lfs.push(MatchedLfsEntry {
                view_path: display_view,
                smart_path: smart_p.clone(),
                lfs_hash: ptr.hash,
                kind: ptr.kind,
                subpaths: subpaths_opt.clone(),
            });
        }
    }

    #[cfg(feature = "cli")]
    let client = GitHttpClient::for_url(&remote.url);
    #[cfg(not(feature = "cli"))]
    let client = GitHttpClient::new(None);

    let outcome = crate::core::block_on(client.download_lfs_targets_with_subpaths(
        &remote.url,
        &layout,
        &targets,
        concurrency.max(1),
    ))
    .map_err(|e| e.to_string())?;

    let purged_set: HashSet<LfsHash> = outcome.purged.iter().copied().collect();
    let mut purged_paths = Vec::new();
    let mut healthy_entries: Vec<&MatchedLfsEntry> = Vec::new();

    for entry in &smart_to_lfs {
        let is_purged = purged_set.contains(&entry.lfs_hash)
            || outcome.purged_tree_roots.contains(&entry.lfs_hash)
            || is_lfs_purged(&layout, &entry.lfs_hash);
        if is_purged {
            purged_paths.push((entry.view_path.clone(), entry.lfs_hash));
            if let Some(n) = tree.get_path_mut(&entry.smart_path) {
                n.materialized = false;
            }
        } else {
            healthy_entries.push(entry);
        }
    }

    // Materialize downloaded targets incrementally WITHOUT calling `clear_worktree` so
    // unstaged local user files in the workspace are never wiped (M-07)!
    if standard.id() == StandardId::Internal(InternalStandard::Smart) {
        for entry in &healthy_entries {
            if !has_lfs_raw(&layout, &entry.lfs_hash) {
                continue;
            }
            let sp = &entry.smart_path;
            let lh = &entry.lfs_hash;
            let dst_path = repo_root.join(sp);
            match entry.kind {
                LfsKind::Blob => {
                    materialize_lfs_file(&layout, lh, &dst_path)
                        .map_err(|e| format!("failed materializing '{sp}': {e}"))?;
                    if let Some(n) = tree.get_path_mut(sp) {
                        n.materialized = true;
                    }
                }
                LfsKind::Tree => {
                    match &entry.subpaths {
                        Some(subs) if !subs.is_empty() => {
                            for sub in subs {
                                materialize_lfs_directory_subpath(&layout, lh, &dst_path, sub)
                                    .map_err(|e| {
                                        format!("failed materializing '{sp}/{sub}': {e}")
                                    })?;
                            }
                            // Partial subpath download keeps full-tree `materialized` conservative
                            // unless all chunks of the tree are already present locally.
                            if let Some(n) = tree.get_path_mut(sp)
                                && all_tree_objects_cached(&layout, lh)
                            {
                                n.materialized = true;
                            }
                        }
                        _ => {
                            materialize_lfs_directory_subpath(&layout, lh, &dst_path, "")
                                .map_err(|e| format!("failed materializing '{sp}': {e}"))?;
                            if let Some(n) = tree.get_path_mut(sp) {
                                n.materialized = true;
                            }
                        }
                    }
                }
            }
        }
        let vmap = ViewMap::from_projected("SMART", &projected);
        vmap.save(&layout.view_map_path())
            .map_err(|e| format!("failed writing view_map.json: {e}"))?;
    } else {
        // Non-SMART view: stage hydrated SMART tree into temp dir, convert via `from_smart` into
        // a second temp dir, then overlay ONLY the newly generated view files onto `repo_root`
        // without deleting unrelated unstaged local files (M-07).
        for entry in &healthy_entries {
            if entry.subpaths.is_none()
                && let Some(n) = tree.get_path_mut(&entry.smart_path)
            {
                n.materialized = true;
            }
        }
        let tmp_root = layout.tmp_dir();
        fs::create_dir_all(&tmp_root).map_err(|e| format!("failed creating .git-med/tmp: {e}"))?;
        let smart_stage = TempBuilder::new()
            .prefix("dl_smart_")
            .tempdir_in(&tmp_root)
            .map_err(|e| format!("failed creating SMART download stage: {e}"))?;
        let view_stage = TempBuilder::new()
            .prefix("dl_view_")
            .tempdir_in(&tmp_root)
            .map_err(|e| format!("failed creating view download stage: {e}"))?;

        let (_, head_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
        let mut ctx = ConvertContext::for_repo(&layout, head_opt);
        ctx.allow_missing_lfs = true;
        materialize_smart_dir(&layout, &mut tree, smart_stage.path(), &ctx)?;
        standard.from_smart(smart_stage.path(), view_stage.path(), &ctx)?;
        overlay_dir_contents(view_stage.path(), repo_root)
            .map_err(|e| format!("failed overlaying downloaded view files: {e}"))?;
        let vmap = ViewMap::from_projected(standard.name(), &projected);
        vmap.save(&layout.view_map_path())
            .map_err(|e| format!("failed writing view_map.json: {e}"))?;
    }

    tree.save_index(&layout.index_path())
        .map_err(|e| format!("failed saving index: {e}"))?;

    matched_view_paths.sort();
    matched_view_paths.dedup();
    purged_paths.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(DownloadReport {
        matched_paths: matched_view_paths,
        downloaded_hashes: outcome.downloaded.len(),
        cached_hashes: outcome.skipped_cached.len(),
        purged_paths,
    })
}

fn all_tree_objects_cached(layout: &RepoLayout, root_hash: &LfsHash) -> bool {
    let mut hashes = Vec::new();
    let mut seen = HashSet::new();
    if crate::storage::lfs_tree::collect_lfs_tree_hashes(layout, root_hash, &mut hashes, &mut seen)
        .is_err()
    {
        return false;
    }
    !hashes.is_empty() && hashes.iter().all(|h| has_lfs_raw(layout, h))
}

/// CLI handler for `git-med download <file1> [dir2 ...] [--all] [--remote <name>] [--concurrency <n>]`.
/// On mixed batches hitting `"purged"` (`410 Gone`), downloads all healthy files, prints every purged path,
/// and exits with dedicated status code `3`.
#[cfg(feature = "cli")]
pub fn download_cli(args: &[String]) {
    let mut all = false;
    let mut remote = "origin".to_string();
    let mut concurrency = lfs_concurrency();
    let mut paths: Vec<String> = Vec::new();

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--all" | "-a" => {
                all = true;
                i += 1;
            }
            "--remote" | "-r" if i + 1 < args.len() => {
                remote = args[i + 1].clone();
                i += 2;
            }
            "--concurrency" | "-j" if i + 1 < args.len() => {
                concurrency = args[i + 1].parse().unwrap_or_else(|_| lfs_concurrency());
                i += 2;
            }
            other if !other.starts_with('-') => {
                paths.push(other.to_string());
                i += 1;
            }
            other => {
                eprintln!("git-med download failed: unknown option '{other}'");
                std::process::exit(1);
            }
        }
    }

    match download_paths_in(Path::new("."), &paths, all, &remote, concurrency) {
        Ok(rep) => {
            println!(
                "Downloaded {} new BLAKE3 LFS object(s) ({} already cached) for {} matched path(s).",
                rep.downloaded_hashes,
                rep.cached_hashes,
                rep.matched_paths.len()
            );
            if !rep.purged_paths.is_empty() {
                eprintln!(
                    "Warning: {} requested path(s) have been permanently purged (410 Gone):",
                    rep.purged_paths.len()
                );
                for (p, h) in &rep.purged_paths {
                    eprintln!("  [purged 410] {p} (blake3: {})", h.to_hex());
                }
                std::process::exit(3);
            }
        }
        Err(e) => {
            eprintln!("git-med download failed: {e}");
            std::process::exit(1);
        }
    }
}
