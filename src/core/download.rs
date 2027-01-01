use std::collections::HashSet;
use std::path::Path;

use crate::core::remote::get_remote_in;
use crate::remote::GitHttpClient;
use crate::storage::commit::resolve_head;
use crate::storage::hash::LfsHash;
use crate::storage::lfs::{is_lfs_purged, read_lfs_pointer, LfsKind};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::RepoLayout;
use crate::views::{materialize_tree_into_view, resolve_standard_for_repo};
use crate::views::traits::ConvertContext;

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
/// fetching only missing BLAKE3 objects (including recursive `*.ome.zarr/` manifests & chunks),
/// verifying BLAKE3 integrity, materializing into the active view, and reporting any `"purged"` (`410 Gone`) paths.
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
    let mut matched_smart_paths: HashSet<String> = HashSet::new();
    let mut matched_view_paths: Vec<String> = Vec::new();
    let mut targets: Vec<(LfsHash, LfsKind)> = Vec::new();
    let mut smart_to_lfs: Vec<(String, String, LfsHash)> = Vec::new();

    if download_all {
        for p in &projected {
            if p.kind.is_lfs() {
                matched_smart_paths.insert(p.smart_path.clone());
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
                let matches_view = norm.is_empty()
                    || p.view_path == norm
                    || p.view_path.starts_with(&format!("{norm}/"))
                    || norm.starts_with(&format!("{}/", p.view_path)); // e.g., `.../slide.ome.zarr/0`
                let matches_smart = !norm.is_empty()
                    && (p.smart_path == norm
                        || p.smart_path.starts_with(&format!("{norm}/"))
                        || norm.starts_with(&format!("{}/", p.smart_path)));
                if matches_view || matches_smart {
                    hit_any = true;
                    if p.kind.is_lfs() {
                        matched_smart_paths.insert(p.smart_path.clone());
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

    for smart_p in &matched_smart_paths {
        if let Some(node) = tree.get_path(smart_p) {
            if node.kind == EntryKind::LfsFile || node.kind == EntryKind::LfsTree {
                if let Some(oh) = node.object_hash {
                    let ptr = read_lfs_pointer(&layout, &oh)
                        .map_err(|e| format!("failed reading LFS pointer '{smart_p}': {e}"))?;
                    targets.push((ptr.hash, ptr.kind));
                    let display_view = projected
                        .iter()
                        .find(|p| &p.smart_path == smart_p)
                        .map(|p| p.view_path.clone())
                        .unwrap_or_else(|| smart_p.clone());
                    smart_to_lfs.push((display_view, smart_p.clone(), ptr.hash));
                }
            }
        }
    }

    #[cfg(feature = "cli")]
    let client = GitHttpClient::for_url(&remote.url);
    #[cfg(not(feature = "cli"))]
    let client = GitHttpClient::new(None);

    let outcome = crate::core::block_on(client.download_lfs_targets(
        &remote.url,
        &layout,
        &targets,
        concurrency.max(1),
    ))
    .map_err(|e| e.to_string())?;

    let purged_set: HashSet<LfsHash> = outcome.purged.iter().copied().collect();
    let mut purged_paths = Vec::new();
    for (vp, sp, lh) in &smart_to_lfs {
        if purged_set.contains(lh) || is_lfs_purged(&layout, lh) {
            purged_paths.push((vp.clone(), *lh));
        } else if let Some(n) = tree.get_path_mut(sp) {
            n.materialized = true;
        }
    }

    // Materialize hydrated files cleanly into the active view (preserving sparse un-downloaded entries!)
    let (_, head_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let mut ctx = ConvertContext::for_repo(&layout, head_opt);
    ctx.allow_missing_lfs = true;
    materialize_tree_into_view(&layout, &mut tree, &view_name, repo_root, &ctx)?;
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

/// CLI handler for `git-med download <file1> [dir2 ...] [--all] [--remote <name>] [--concurrency <n>]`.
/// On mixed batches hitting `"purged"` (`410 Gone`), downloads all healthy files, prints every purged path,
/// and exits with dedicated status code `3`.
#[cfg(feature = "cli")]
pub fn download_cli(args: &[String]) {
    let mut all = false;
    let mut remote = "origin".to_string();
    let mut concurrency = 8usize;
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
                concurrency = args[i + 1].parse().unwrap_or(8);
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
