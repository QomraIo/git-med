use std::path::Path;

use crate::storage::commit::resolve_head;
use crate::storage::tree::TreeNode;
use crate::storage::RepoLayout;
use crate::views::{convert_between_standards, materialize_tree_into_view, resolve_standard_for_repo};
use crate::views::traits::{ConversionReport, ConvertContext};

/// Switch a repository's working-tree view (`SMART`, `DICOM`, `BIDS`, `BraTS`, or custom Python standard).
/// Writes `.git-med/VIEW` and `.git-med/view_map.json` (zero `.view.*` dotfiles in working tree!).
pub fn switch_view_in(repo_root: &Path, target_view: &str) -> Result<String, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }

    // Validate & snapshot custom converter (if global) BEFORE mutating VIEW or working tree!
    let standard = resolve_standard_for_repo(&layout, target_view)?;
    let canonical = standard.name().to_string();

    let mut tree = TreeNode::load_index(&layout.index_path())
        .map_err(|e| format!("failed loading index: {e}"))?;
    let (_, head_opt) = resolve_head(&layout).map_err(|e| e.to_string())?;
    let ctx = ConvertContext::for_repo(&layout, head_opt);

    if !tree.is_empty_dir() {
        materialize_tree_into_view(&layout, &mut tree, &canonical, repo_root, &ctx)?;
        tree.save_index(&layout.index_path())
            .map_err(|e| format!("failed updating index: {e}"))?;
    }

    layout
        .write_view_name(&canonical)
        .map_err(|e| format!("failed updating VIEW: {e}"))?;
    Ok(canonical)
}

/// Standalone conversion between any two standards (`git-med convert --from <std> --to <std> <src> <dst>`).
pub fn convert_dirs(
    from_std: &str,
    to_std: &str,
    src_dir: &Path,
    dst_dir: &Path,
    repo_root: Option<&Path>,
) -> Result<ConversionReport, String> {
    let layout_opt = repo_root.map(RepoLayout::worktree).filter(|l| l.exists());
    let ctx = match &layout_opt {
        Some(l) => {
            let head = resolve_head(l).ok().and_then(|(_, h)| h);
            ConvertContext::for_repo(l, head)
        }
        None => ConvertContext::standalone(),
    };
    convert_between_standards(from_std, to_std, src_dir, dst_dir, &ctx)
}

#[cfg(feature = "cli")]
pub fn view_cli(args: &[String]) {
    let repo_root = Path::new(".");
    let layout = RepoLayout::worktree(repo_root);
    if args.len() < 3 {
        match layout.read_view_name() {
            Ok(v) => println!("{v}"),
            Err(e) => {
                eprintln!("git-med view failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    match switch_view_in(repo_root, &args[2]) {
        Ok(canonical) => println!("Switched view to '{canonical}'."),
        Err(e) => {
            eprintln!("git-med view failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(feature = "cli")]
pub fn convert_cli(args: &[String]) {
    let mut from_std: Option<String> = None;
    let mut to_std: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--from" if i + 1 < args.len() => {
                from_std = Some(args[i + 1].clone());
                i += 2;
            }
            "--to" if i + 1 < args.len() => {
                to_std = Some(args[i + 1].clone());
                i += 2;
            }
            s if s.starts_with("--from=") => {
                from_std = Some(s.strip_prefix("--from=").unwrap().to_string());
                i += 1;
            }
            s if s.starts_with("--to=") => {
                to_std = Some(s.strip_prefix("--to=").unwrap().to_string());
                i += 1;
            }
            other if !other.starts_with('-') => {
                positionals.push(other.to_string());
                i += 1;
            }
            other => {
                eprintln!("git-med convert failed: unknown option '{other}'");
                std::process::exit(1);
            }
        }
    }

    let (Some(from_s), Some(to_s), Some(src), Some(dst)) = (
        from_std,
        to_std,
        positionals.first(),
        positionals.get(1),
    ) else {
        eprintln!("Usage: git-med convert --from <std> --to <std> <src_dir> <dst_dir>");
        std::process::exit(1);
    };

    let repo_opt = RepoLayout::discover(Path::new("."))
        .ok()
        .and_then(|l| l.worktree);
    match convert_dirs(
        &from_s,
        &to_s,
        Path::new(src),
        Path::new(dst),
        repo_opt.as_deref(),
    ) {
        Ok(rep) => println!(
            "Converted {} -> {} ({} file(s) written to {}).",
            rep.from_standard, rep.to_standard, rep.files_written, dst
        ),
        Err(e) => {
            eprintln!("git-med convert failed: {e}");
            std::process::exit(1);
        }
    }
}
