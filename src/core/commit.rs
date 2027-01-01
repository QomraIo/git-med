use std::path::Path;

use crate::storage::commit::{
    load_shallow_boundaries, read_commit, resolve_head, write_branch_ref, Commit,
};
use crate::storage::hash::ObjectHash;
use crate::storage::lfs::is_lfs_purged;
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::RepoLayout;

/// Create a SHA-256 commit from the current `.git-med/index` and advance HEAD / active branch ref.
pub fn commit_in(
    repo_root: &Path,
    message: &str,
    author: Option<&str>,
) -> Result<ObjectHash, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    let clean_msg = message.trim();
    if clean_msg.is_empty() {
        return Err("commit message cannot be empty".to_string());
    }

    let mut tree = TreeNode::load_index(&layout.index_path())
        .map_err(|e| format!("failed to load index: {e}"))?;
    let tree_hash = tree
        .save_tree(&layout)
        .map_err(|e| format!("failed to persist SHA-256 tree objects: {e}"))?;
    tree.save_index(&layout.index_path())
        .map_err(|e| format!("failed to update index: {e}"))?;

    let (symref_opt, parent_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let parents: Vec<ObjectHash> = parent_opt.into_iter().collect();
    let author_str = author
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| std::env::var("GIT_MED_AUTHOR").ok())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "git-med".to_string());

    let commit = Commit::new(tree_hash, parents, author_str, clean_msg);
    let commit_hash = commit
        .write(&layout)
        .map_err(|e| format!("failed to write commit object: {e}"))?;

    if let Some(ref_name) = symref_opt {
        let short = ref_name.strip_prefix("refs/heads/").unwrap_or(&ref_name);
        write_branch_ref(&layout, short, &commit_hash).map_err(|e| e.to_string())?;
    } else {
        std::fs::write(layout.head_path(), format!("{}\n", commit_hash.to_hex()))
            .map_err(|e| e.to_string())?;
    }

    Ok(commit_hash)
}

/// Inspect repository status (active view, branch, materialized vs dehydrated vs purged LFS entries).
pub fn status_in(repo_root: &Path) -> Result<String, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    let (symref, head) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let view = layout.read_view_name().map_err(|e| e.to_string())?;
    let tree = TreeNode::load_index(&layout.index_path()).map_err(|e| e.to_string())?;
    let flat = tree.flatten();

    let mut hydrated = 0usize;
    let mut dehydrated = Vec::new();
    let mut purged = Vec::new();
    for e in &flat {
        if e.kind.is_lfs() {
            if e.lfs_hash.is_some_and(|h| is_lfs_purged(&layout, &h)) {
                purged.push(e.path.clone());
            } else if e.materialized {
                hydrated += 1;
            } else {
                dehydrated.push(e.path.clone());
            }
        }
    }

    let branch_label = symref
        .as_deref()
        .map(|s| s.strip_prefix("refs/heads/").unwrap_or(s))
        .unwrap_or("DETACHED");
    let mut out = format!(
        "On branch {branch_label} (view: {view}, partial-lfs: {})\nHEAD: {}\nIndexed entries: {} (LFS hydrated: {}, dehydrated: {}, purged: {})\n",
        layout.is_partial_lfs(),
        head.map(|h| h.to_hex()).unwrap_or_else(|| "<unborn>".to_string()),
        flat.len(),
        hydrated,
        dehydrated.len(),
        purged.len()
    );
    if !dehydrated.is_empty() {
        out.push_str("\nDehydrated LFS entries (use `git-med download <path>`):\n");
        for p in dehydrated.iter().take(20) {
            out.push_str(&format!("  [not downloaded] {p}\n"));
        }
    }
    if !purged.is_empty() {
        out.push_str("\nPurged LFS entries (410 Gone):\n");
        for p in &purged {
            out.push_str(&format!("  [purged] {p}\n"));
        }
    }
    Ok(out)
}

/// Format commit log walking backward from HEAD (terminates cleanly at shallow boundaries).
pub fn log_in(repo_root: &Path, limit: usize) -> Result<String, String> {
    let layout = RepoLayout::worktree(repo_root);
    let (_, head_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let Some(mut cur) = head_opt else {
        return Ok("No commits yet.\n".to_string());
    };
    let shallows = load_shallow_boundaries(&layout).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for _ in 0..limit.max(1) {
        let c = read_commit(&layout, &cur).map_err(|e| e.to_string())?;
        let shallow_tag = if shallows.contains(&cur) {
            " (shallow)"
        } else {
            ""
        };
        out.push_str(&format!(
            "commit {}{}\nAuthor: {}\nDate:   {}\n\n    {}\n\n",
            cur.to_hex(),
            shallow_tag,
            c.author,
            c.timestamp,
            c.message
        ));
        if shallows.contains(&cur) {
            break;
        }
        match c.parents.first() {
            Some(&p) if crate::storage::object::object_exists(&layout, &p) => cur = p,
            _ => break,
        }
    }
    Ok(out)
}

#[cfg(feature = "cli")]
pub fn commit_cli(args: &[String]) {
    let mut msg: Option<String> = None;
    let mut author: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--message" if i + 1 < args.len() => {
                msg = Some(args[i + 1].clone());
                i += 2;
            }
            "--author" if i + 1 < args.len() => {
                author = Some(args[i + 1].clone());
                i += 2;
            }
            other if !other.starts_with('-') && msg.is_none() => {
                msg = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }
    let Some(message) = msg else {
        eprintln!("Usage: git-med commit -m <message>");
        std::process::exit(1);
    };
    match commit_in(Path::new("."), &message, author.as_deref()) {
        Ok(h) => println!("Committed {}", h.to_hex()),
        Err(e) => {
            eprintln!("git-med commit failed: {e}");
            std::process::exit(1);
        }
    }
}

#[allow(dead_code)]
fn _keep_kind(_: EntryKind) {}
