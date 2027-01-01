use std::fs;
use std::path::Path;

use crate::storage::commit::{
    load_tree_from_commit, read_branch_ref, resolve_head, write_branch_ref,
};
use crate::storage::hash::ObjectHash;
use crate::storage::tree::TreeNode;
use crate::storage::RepoLayout;
use crate::views::materialize_tree_into_view;
use crate::views::traits::ConvertContext;

/// Switch to or create `branch_name` in `repo_root` and materialize the working tree in the active view.
pub fn branch_in(repo_root: &Path, branch_name: &str) -> Result<(), String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    let short = branch_name
        .trim()
        .strip_prefix("refs/heads/")
        .unwrap_or(branch_name.trim());
    if short.is_empty() || short.contains(char::is_whitespace) || short.contains(':') {
        return Err(format!("invalid branch name '{branch_name}'"));
    }

    let ref_path = layout.refs_heads_dir().join(short);
    let is_new = !ref_path.is_file();
    let (_, prior_head) = resolve_head(&layout).map_err(|e| e.to_string())?;

    let target_commit: Option<ObjectHash> = if is_new {
        let remote_track = layout.refs_remotes_dir().join("origin").join(short);
        if remote_track.is_file() {
            fs::read_to_string(&remote_track)
                .ok()
                .and_then(|s| ObjectHash::from_hex(s.trim()).ok())
                .or(prior_head)
        } else {
            prior_head
        }
    } else {
        read_branch_ref(&layout, short).map_err(|e| e.to_string())?
    };

    let mut tree = if let Some(ch) = target_commit {
        load_tree_from_commit(&layout, &ch)
            .map_err(|e| format!("failed to load commit {ch}: {e}"))?
    } else {
        TreeNode::new_root()
    };

    // Update HEAD & ref
    fs::write(layout.head_path(), format!("ref: refs/heads/{short}\n"))
        .map_err(|e| format!("failed updating HEAD: {e}"))?;
    if is_new {
        if let Some(ch) = target_commit {
            write_branch_ref(&layout, short, &ch).map_err(|e| e.to_string())?;
        } else {
            if let Some(p) = ref_path.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            fs::write(&ref_path, "").map_err(|e| e.to_string())?;
        }
    }

    let view_name = layout.read_view_name().map_err(|e| e.to_string())?;
    let mut ctx = ConvertContext::for_repo(&layout, target_commit);
    ctx.allow_missing_lfs = layout.is_partial_lfs();
    materialize_tree_into_view(&layout, &mut tree, &view_name, repo_root, &ctx)?;
    tree.save_index(&layout.index_path())
        .map_err(|e| format!("failed saving index: {e}"))?;
    Ok(())
}

/// List local branches under `.git-med/refs/heads/`.
pub fn list_branches_in(repo_root: &Path) -> Result<Vec<String>, String> {
    let layout = RepoLayout::worktree(repo_root);
    let mut out = Vec::new();
    collect_refs(&layout.refs_heads_dir(), "", &mut out).map_err(|e| e.to_string())?;
    out.sort();
    Ok(out)
}

fn collect_refs(dir: &Path, prefix: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if e.path().is_dir() {
            collect_refs(&e.path(), &rel, out)?;
        } else if e.path().is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

#[cfg(feature = "cli")]
pub fn branch_cli(args: &[String]) {
    if args.len() < 3 {
        match list_branches_in(Path::new(".")) {
            Ok(branches) => {
                for b in branches {
                    println!("{b}");
                }
            }
            Err(e) => {
                eprintln!("git-med branch failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Err(e) = branch_in(Path::new("."), &args[2]) {
        eprintln!("git-med branch failed: {e}");
        std::process::exit(1);
    }
}
