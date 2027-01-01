use std::path::Path;

use crate::core::env_config::resolve_author;
use crate::smart::mix::{ConflictStrategy, MixResult, MixSource, mix_commits};
use crate::storage::commit::{
    load_tree_from_commit, read_branch_ref, resolve_head, write_branch_ref,
};
use crate::storage::object::atomic_write_replace;
use crate::storage::{RepoLayout, validate_branch_name};
use crate::views::materialize_tree_into_view;
use crate::views::traits::ConvertContext;

/// Mix one or more `<repo_path_or_url>::<branch>` (or `self::<branch>`) sources into the current repo
/// using the full SMART v0.1.0-rc automatic mixing engine (provenance stamping, UUIDv4 alignment,
/// `segmentation_keys_<short_id>.json` + `.relations.json` generation).
pub fn mix_in(
    repo_root: &Path,
    source_specs: &[String],
    strategy: ConflictStrategy,
    message: Option<&str>,
) -> Result<MixResult, String> {
    let target_layout = RepoLayout::worktree(repo_root);
    if !target_layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    if source_specs.is_empty() {
        return Err("mix requires at least one source (<repo>::<branch>)".to_string());
    }

    let (symref_opt, existing_head) = resolve_head(&target_layout).map_err(|e| e.to_string())?;
    let mut resolved: Vec<MixSource> = Vec::with_capacity(source_specs.len());

    for raw in source_specs {
        let (src_spec, branch) = raw.split_once("::").unwrap_or((raw.as_str(), "main"));
        let src_spec = src_spec.trim();
        let branch = branch.trim();
        validate_branch_name(branch)?;

        if src_spec == "self" || src_spec == "." {
            let ch = read_branch_ref(&target_layout, branch)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("local branch '{branch}' has no commits"))?;
            resolved.push(MixSource {
                repo_spec: "self".to_string(),
                branch: branch.to_string(),
                commit_hash: ch,
                layout: target_layout.clone(),
            });
        } else if src_spec.starts_with("http://") || src_spec.starts_with("https://") {
            #[cfg(feature = "remote")]
            {
                let client = crate::remote::GitHttpClient::new(
                    #[cfg(feature = "cli")]
                    crate::core::auth::get_token_for_url(src_spec),
                    #[cfg(not(feature = "cli"))]
                    None,
                );
                let ch =
                    crate::core::block_on(client.fetch_branch(src_spec, &target_layout, branch))
                        .map_err(|e| format!("failed fetching remote '{raw}': {e}"))?;
                let clean_spec = src_spec
                    .trim_end_matches('/')
                    .strip_suffix(".git")
                    .unwrap_or(src_spec.trim_end_matches('/'))
                    .to_string();
                resolved.push(MixSource {
                    repo_spec: clean_spec,
                    branch: branch.to_string(),
                    commit_hash: ch,
                    layout: target_layout.clone(),
                });
            }
            #[cfg(not(feature = "remote"))]
            {
                return Err("remote mix requires 'remote' feature".to_string());
            }
        } else {
            let local_layout = RepoLayout::worktree(Path::new(src_spec));
            if !local_layout.exists() {
                return Err(format!(
                    "source repository '{src_spec}' is not a git-med repo"
                ));
            }
            let ch = read_branch_ref(&local_layout, branch)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("branch '{branch}' not found in '{src_spec}'"))?;
            let clean_spec = Path::new(src_spec)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(src_spec)
                .to_string();
            resolved.push(MixSource {
                repo_spec: clean_spec,
                branch: branch.to_string(),
                commit_hash: ch,
                layout: local_layout,
            });
        }
    }

    let author = resolve_author(None);
    let result = mix_commits(
        &resolved,
        "self",
        &target_layout,
        existing_head,
        strategy,
        &author,
        message,
    )
    .map_err(|e| e.to_string())?;

    if let Some(ref sym) = symref_opt {
        let short = sym.strip_prefix("refs/heads/").unwrap_or(sym);
        write_branch_ref(&target_layout, short, &result.commit_hash).map_err(|e| e.to_string())?;
    } else {
        let head_path = target_layout.head_path();
        atomic_write_replace(
            &head_path,
            format!("{}\n", result.commit_hash.to_hex()).as_bytes(),
        )
        .map_err(|e| e.to_string())?;
    }

    let mut tree =
        load_tree_from_commit(&target_layout, &result.commit_hash).map_err(|e| e.to_string())?;
    let view_name = target_layout.read_view_name().map_err(|e| e.to_string())?;
    let ctx = ConvertContext::for_repo(&target_layout, Some(result.commit_hash));
    materialize_tree_into_view(&target_layout, &mut tree, &view_name, repo_root, &ctx)?;
    tree.save_index(&target_layout.index_path())
        .map_err(|e| e.to_string())?;

    Ok(result)
}

#[cfg(feature = "cli")]
pub fn mix_cli(args: &[String]) {
    let mut strategy = ConflictStrategy::Abort;
    let mut message: Option<String> = None;
    let mut sources: Vec<String> = Vec::new();

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--left" => {
                strategy = ConflictStrategy::Left;
                i += 1;
            }
            "--right" => {
                strategy = ConflictStrategy::Right;
                i += 1;
            }
            "-m" | "--message" if i + 1 < args.len() => {
                message = Some(args[i + 1].clone());
                i += 2;
            }
            other if !other.starts_with('-') => {
                sources.push(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    match mix_in(Path::new("."), &sources, strategy, message.as_deref()) {
        Ok(res) => {
            println!(
                "Mixed {} file(s) across {} subject(s) -> commit {}",
                res.files_merged,
                res.subjects_aligned,
                res.commit_hash.to_hex()
            );
            if res.harmonization_needed {
                println!(
                    "Generated {} per-source segmentation_keys_<short_id>.json file(s). Author .resolution.json to harmonize labels.",
                    res.segmentation_keys.len()
                );
            }
        }
        Err(e) => {
            eprintln!("git-med mix failed: {e}");
            std::process::exit(1);
        }
    }
}
