use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::storage::hash::LfsHash;
use crate::storage::lfs::{LfsKind, read_lfs_pointer, record_purge_tombstone};
use crate::storage::lfs_tree::collect_lfs_tree_hashes;
use crate::storage::object::write_object;
use crate::storage::tree::TreeNode;
use crate::storage::{ObjectType, RepoLayout};
use crate::views::traits::ViewMap;

/// Mark an LFS entry purged locally (erases local raw BLAKE3 payload — expanding all descendant
/// manifest & chunk hashes for `LfsKind::Tree` directories — records `.git-med/purged/<blake3>`,
/// updates its `LfsPointer` with `Purged true` in `.git-med/index`, and removes materialized
/// worktree paths across both SMART and non-SMART views via `.git-med/view_map.json`).
/// Returns the root `LfsHash` (for backwards compatibility).
pub fn purge_path_in(
    repo_root: &Path,
    target_path: &str,
    reason: Option<String>,
) -> Result<LfsHash, String> {
    let hashes = purge_path_with_hashes_in(repo_root, target_path, reason)?;
    hashes
        .into_iter()
        .next()
        .ok_or_else(|| "no hashes purged".to_string())
}

/// Same as [`purge_path_in`], returning ALL locally purged BLAKE3 hashes (root first, followed
/// by every expanded descendant manifest/chunk hash for `LfsKind::Tree`, `H-10`).
pub fn purge_path_with_hashes_in(
    repo_root: &Path,
    target_path: &str,
    reason: Option<String>,
) -> Result<Vec<LfsHash>, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    let clean = target_path
        .trim()
        .trim_start_matches("./")
        .trim_matches('/')
        .replace('\\', "/");
    let mut tree = TreeNode::load_index(&layout.index_path()).map_err(|e| e.to_string())?;
    let vmap = ViewMap::load(&layout.view_map_path()).ok().flatten();

    // Resolve either a canonical SMART path OR a projected non-SMART view path via `ViewMap` (H-10)
    let smart_path = if tree.get_path(&clean).is_some() {
        clean.clone()
    } else if let Some(ref vm) = vmap {
        if let Some(sp) = vm.view_to_smart.get(&clean) {
            sp.clone()
        } else {
            let prefix = format!("{clean}/");
            let matches: HashSet<String> = vm
                .view_to_smart
                .iter()
                .filter(|(vp, _)| vp.starts_with(&prefix))
                .map(|(_, sp)| sp.clone())
                .collect();
            if matches.len() == 1 {
                matches.into_iter().next().unwrap_or_else(|| clean.clone())
            } else {
                return Err(format!("path '{clean}' not found in index"));
            }
        }
    } else {
        return Err(format!("path '{clean}' not found in index"));
    };

    let node = tree
        .get_path_mut(&smart_path)
        .ok_or_else(|| format!("path '{smart_path}' not found in index"))?;
    if !node.kind.is_lfs() {
        return Err(format!("path '{smart_path}' is not an LFS-tracked payload"));
    }
    let oh = node
        .object_hash
        .ok_or_else(|| format!("path '{smart_path}' missing pointer hash"))?;
    let mut ptr = read_lfs_pointer(&layout, &oh).map_err(|e| e.to_string())?;
    let root_hash = ptr.hash;

    // Expand `LfsKind::Tree` hashes BEFORE writing tombstones (otherwise reading manifests fails!)
    let mut all_hashes: Vec<LfsHash> = Vec::new();
    let mut seen: HashSet<LfsHash> = HashSet::new();
    if ptr.kind == LfsKind::Tree {
        collect_lfs_tree_hashes(&layout, &root_hash, &mut all_hashes, &mut seen)
            .map_err(|e| format!("failed expanding LFS tree '{smart_path}': {e}"))?;
    } else {
        all_hashes.push(root_hash);
    }

    for h in &all_hashes {
        record_purge_tombstone(&layout, h, reason.clone()).map_err(|e| e.to_string())?;
    }

    ptr.purged = true;
    let new_ptr_hash =
        write_object(&layout, ObjectType::Lfs, &ptr.serialize()).map_err(|e| e.to_string())?;

    node.object_hash = Some(new_ptr_hash);
    node.materialized = false;
    tree.compute_tree_hash().map_err(|e| e.to_string())?;
    tree.save_index(&layout.index_path())
        .map_err(|e| e.to_string())?;

    // Remove materialized file/dir at SMART path AND any projected non-SMART view paths (H-10)
    let mut paths_to_remove: HashSet<String> = HashSet::new();
    paths_to_remove.insert(smart_path.clone());
    if let Some(ref vm) = vmap
        && let Some(view_paths) = vm.smart_to_view.get(&smart_path)
    {
        for vp in view_paths {
            paths_to_remove.insert(vp.clone());
        }
    }
    for rel in paths_to_remove {
        let wt_path = repo_root.join(&rel);
        if wt_path.is_file() {
            let _ = fs::remove_file(&wt_path);
        } else if wt_path.is_dir() {
            let _ = fs::remove_dir_all(&wt_path);
        }
    }

    Ok(all_hashes)
}

#[cfg(feature = "cli")]
pub fn purge_cli(args: &[String]) {
    let mut path: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut remote_sync = false;
    let mut remote_name = "origin".to_string();

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--reason" if i + 1 < args.len() => {
                reason = Some(args[i + 1].clone());
                i += 2;
            }
            "--remote" => {
                remote_sync = true;
                if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    remote_name = args[i + 1].clone();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            other if !other.starts_with('-') && path.is_none() => {
                path = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    let Some(target) = path else {
        eprintln!("Usage: git-med purge <smart_path> [--reason <text>] [--remote [name]]");
        std::process::exit(1);
    };

    match purge_path_with_hashes_in(Path::new("."), &target, reason.clone()) {
        Ok(hashes) => {
            let root_hex = hashes.first().map(|h| h.to_hex()).unwrap_or_default();
            println!(
                "Purged '{target}' locally (blake3: {}, {} object(s)).",
                root_hex,
                hashes.len()
            );
            if remote_sync
                && let Ok(Some(rem)) =
                    crate::core::remote::get_remote_in(Path::new("."), &remote_name)
            {
                let client = crate::remote::GitHttpClient::for_url(&rem.url);
                if let Err(e) = crate::core::block_on(crate::remote::lfs_client::purge_remote_lfs(
                    &client.client,
                    client.auth_token.as_deref(),
                    &rem.url,
                    &hashes,
                    reason,
                )) {
                    eprintln!("warning: remote purge call failed: {e}");
                    std::process::exit(1);
                }
                println!(
                    "Purged {} object(s) (root {}) on remote '{}'.",
                    hashes.len(),
                    root_hex,
                    remote_name
                );
            }
        }
        Err(e) => {
            eprintln!("git-med purge failed: {e}");
            std::process::exit(1);
        }
    }
}
