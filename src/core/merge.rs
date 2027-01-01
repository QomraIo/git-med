use std::collections::BTreeSet;
use std::path::Path;

use crate::core::env_config::resolve_author;
use crate::smart::mix::ConflictStrategy;
use crate::storage::RepoLayout;
use crate::storage::commit::{
    Commit, find_merge_base, is_ancestor, load_tree_from_commit, read_branch_ref, resolve_head,
    write_branch_ref,
};
use crate::storage::hash::ObjectHash;
use crate::storage::object::atomic_write_replace;
use crate::storage::tree::TreeNode;
use crate::views::materialize_tree_into_view;
use crate::views::traits::ConvertContext;

/// Perform a 3-way merge of `source_branch` into current HEAD.
pub fn merge_in(
    repo_root: &Path,
    source_branch: &str,
    strategy: ConflictStrategy,
) -> Result<ObjectHash, String> {
    let layout = RepoLayout::worktree(repo_root);
    let (symref_opt, head_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let head_commit = head_opt.ok_or_else(|| "cannot merge into unborn branch".to_string())?;
    let incoming_commit = read_branch_ref(&layout, source_branch)
        .map_err(|e| e.to_string())?
        .or_else(|| ObjectHash::from_hex(source_branch).ok())
        .ok_or_else(|| format!("branch or commit '{source_branch}' not found"))?;

    if head_commit == incoming_commit
        || is_ancestor(&layout, &incoming_commit, &head_commit).unwrap_or(false)
    {
        return Ok(head_commit);
    }

    // Fast-forward check
    if is_ancestor(&layout, &head_commit, &incoming_commit).unwrap_or(false) {
        if let Some(ref sym) = symref_opt {
            let short = sym.strip_prefix("refs/heads/").unwrap_or(sym);
            write_branch_ref(&layout, short, &incoming_commit).map_err(|e| e.to_string())?;
        } else {
            let head_path = layout.head_path();
            atomic_write_replace(
                &head_path,
                format!("{}\n", incoming_commit.to_hex()).as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        }
        let mut tree =
            load_tree_from_commit(&layout, &incoming_commit).map_err(|e| e.to_string())?;
        let view_name = layout.read_view_name().map_err(|e| e.to_string())?;
        let ctx = ConvertContext::for_repo(&layout, Some(incoming_commit));
        materialize_tree_into_view(&layout, &mut tree, &view_name, repo_root, &ctx)?;
        tree.save_index(&layout.index_path())
            .map_err(|e| e.to_string())?;
        return Ok(incoming_commit);
    }

    // 3-way merge via LCA
    let base_tree = find_merge_base(&layout, &head_commit, &incoming_commit)
        .map_err(|e| e.to_string())?
        .and_then(|mb| load_tree_from_commit(&layout, &mb).ok());
    let left_tree = load_tree_from_commit(&layout, &head_commit).map_err(|e| e.to_string())?;
    let right_tree = load_tree_from_commit(&layout, &incoming_commit).map_err(|e| e.to_string())?;

    let mut merged = merge_trees_3way(base_tree.as_ref(), &left_tree, &right_tree, strategy)?;
    let tree_hash = merged.save_tree(&layout).map_err(|e| e.to_string())?;
    let commit = Commit::new(
        tree_hash,
        vec![head_commit, incoming_commit],
        resolve_author(None),
        format!("Merge '{source_branch}'"),
    );
    let new_commit = commit.write(&layout).map_err(|e| e.to_string())?;

    if let Some(ref sym) = symref_opt {
        let short = sym.strip_prefix("refs/heads/").unwrap_or(sym);
        write_branch_ref(&layout, short, &new_commit).map_err(|e| e.to_string())?;
    } else {
        let head_path = layout.head_path();
        atomic_write_replace(&head_path, format!("{}\n", new_commit.to_hex()).as_bytes())
            .map_err(|e| e.to_string())?;
    }

    let view_name = layout.read_view_name().map_err(|e| e.to_string())?;
    let ctx = ConvertContext::for_repo(&layout, Some(new_commit));
    materialize_tree_into_view(&layout, &mut merged, &view_name, repo_root, &ctx)?;
    merged
        .save_index(&layout.index_path())
        .map_err(|e| e.to_string())?;
    Ok(new_commit)
}

/// Pure 3-way leaf merge on generalized `TreeNode`s (supports mixed files/dirs & meta at L0–L6).
pub fn merge_trees_3way(
    base: Option<&TreeNode>,
    left: &TreeNode,
    right: &TreeNode,
    strategy: ConflictStrategy,
) -> Result<TreeNode, String> {
    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    if let Some(b) = base {
        for e in b.flatten() {
            all_paths.insert(e.path);
        }
    }
    for e in left.flatten() {
        all_paths.insert(e.path);
    }
    for e in right.flatten() {
        all_paths.insert(e.path);
    }

    let mut out = TreeNode::new_root();
    for path in all_paths {
        let bn = base.and_then(|t| t.get_path(&path));
        let ln = left.get_path(&path);
        let rn = right.get_path(&path);

        let bh = bn.and_then(|n| n.object_hash);
        let lh = ln.and_then(|n| n.object_hash);
        let rh = rn.and_then(|n| n.object_hash);

        let chosen = if lh == rh {
            ln
        } else if lh == bh {
            rn
        } else if rh == bh {
            ln
        } else {
            match strategy {
                ConflictStrategy::Left => ln,
                ConflictStrategy::Right => rn,
                ConflictStrategy::Abort => {
                    return Err(format!(
                        "merge conflict at '{path}' (re-run with --left or --right to resolve)"
                    ));
                }
            }
        };

        if let Some(node) = chosen {
            out.insert_path(&path, node.clone())?;
        }
    }
    Ok(out)
}

#[cfg(feature = "cli")]
pub fn merge_cli(args: &[String]) {
    let mut strategy = ConflictStrategy::Abort;
    let mut branch: Option<String> = None;
    for a in &args[2..] {
        match a.as_str() {
            "--left" => strategy = ConflictStrategy::Left,
            "--right" => strategy = ConflictStrategy::Right,
            other if !other.starts_with('-') && branch.is_none() => {
                branch = Some(other.to_string())
            }
            _ => {}
        }
    }
    let Some(b) = branch else {
        eprintln!("Usage: git-med merge <branch> [--left|--right]");
        std::process::exit(1);
    };
    match merge_in(Path::new("."), &b, strategy) {
        Ok(h) => println!("Merged '{b}' -> {}", h.to_hex()),
        Err(e) => {
            eprintln!("git-med merge failed: {e}");
            std::process::exit(1);
        }
    }
}
