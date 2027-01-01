use std::fs;
use std::path::Path;

use crate::storage::hash::LfsHash;
use crate::storage::lfs::{read_lfs_pointer, record_purge_tombstone};
use crate::storage::object::write_object;
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout};

/// Mark an LFS entry purged locally (erases local raw BLAKE3 payload, records `.git-med/purged/<blake3>`,
/// and updates its `LfsPointer` with `Purged true` in `.git-med/index` so pushing via `receive-pack`
/// propagates the tombstone to `git-med-forge`).
pub fn purge_path_in(
    repo_root: &Path,
    target_path: &str,
    reason: Option<String>,
) -> Result<LfsHash, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    let clean = target_path.trim().trim_start_matches("./").trim_matches('/');
    let mut tree = TreeNode::load_index(&layout.index_path()).map_err(|e| e.to_string())?;
    let node = tree
        .get_path_mut(clean)
        .ok_or_else(|| format!("path '{clean}' not found in index"))?;
    if !node.kind.is_lfs() {
        return Err(format!("path '{clean}' is not an LFS-tracked payload"));
    }
    let oh = node
        .object_hash
        .ok_or_else(|| format!("path '{clean}' missing pointer hash"))?;
    let mut ptr = read_lfs_pointer(&layout, &oh).map_err(|e| e.to_string())?;
    let lfs_hash = ptr.hash;

    record_purge_tombstone(&layout, &lfs_hash, reason).map_err(|e| e.to_string())?;
    ptr.purged = true;
    let new_ptr_hash = write_object(&layout, ObjectType::Lfs, &ptr.serialize())
        .map_err(|e| e.to_string())?;

    node.object_hash = Some(new_ptr_hash);
    node.materialized = false;
    tree.compute_tree_hash().map_err(|e| e.to_string())?;
    tree.save_index(&layout.index_path()).map_err(|e| e.to_string())?;

    let wt_file = repo_root.join(clean);
    if wt_file.is_file() {
        let _ = fs::remove_file(&wt_file);
    } else if wt_file.is_dir() {
        let _ = fs::remove_dir_all(&wt_file);
    }

    Ok(lfs_hash)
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

    match purge_path_in(Path::new("."), &target, reason.clone()) {
        Ok(hash) => {
            println!("Purged '{target}' locally (blake3: {}).", hash.to_hex());
            if remote_sync {
                if let Ok(Some(rem)) = crate::core::remote::get_remote_in(Path::new("."), &remote_name) {
                    let client = crate::remote::GitHttpClient::for_url(&rem.url);
                    if let Err(e) = crate::core::block_on(crate::remote::lfs_client::purge_remote_lfs(
                        &client.client,
                        client.auth_token.as_deref(),
                        &rem.url,
                        &[hash],
                        reason,
                    )) {
                        eprintln!("warning: remote purge call failed: {e}");
                        std::process::exit(1);
                    }
                    println!("Purged {} on remote '{}'.", hash.to_hex(), remote_name);
                }
            }
        }
        Err(e) => {
            eprintln!("git-med purge failed: {e}");
            std::process::exit(1);
        }
    }
}

#[allow(dead_code)]
fn _keep_kind(_: EntryKind) {}
