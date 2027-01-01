use std::path::Path;

use crate::core::remote::get_remote_in;
use crate::remote::{GitHttpClient, PushResult};
use crate::storage::RepoLayout;
use crate::storage::commit::resolve_head;

pub fn push_in(
    repo_root: &Path,
    remote_name: &str,
    branch_override: Option<&str>,
) -> Result<PushResult, String> {
    let layout = RepoLayout::worktree(repo_root);
    let remote = get_remote_in(repo_root, remote_name)?
        .ok_or_else(|| format!("remote '{remote_name}' not found"))?;
    let branch = match branch_override {
        Some(b) => b.to_string(),
        None => {
            let (symref, _) = resolve_head(&layout).map_err(|e| e.to_string())?;
            symref
                .as_deref()
                .map(|s| s.strip_prefix("refs/heads/").unwrap_or(s).to_string())
                .ok_or_else(|| "HEAD is detached; specify branch to push".to_string())?
        }
    };

    #[cfg(feature = "cli")]
    let client = GitHttpClient::for_url(&remote.url);
    #[cfg(not(feature = "cli"))]
    let client = GitHttpClient::new(None);

    crate::core::block_on(client.push_branch(&remote.url, &layout, remote_name, &branch))
        .map_err(|e| e.to_string())
}

#[cfg(feature = "cli")]
pub fn push_cli(args: &[String]) {
    let remote = args.get(2).map(String::as_str).unwrap_or("origin");
    let branch = args.get(3).map(String::as_str);
    match push_in(Path::new("."), remote, branch) {
        Ok(res) => println!(
            "Pushed '{}' to '{}' ({} object(s), commit {}).",
            res.branch,
            remote,
            res.objects_pushed,
            res.new_hash.to_hex()
        ),
        Err(e) => {
            eprintln!("git-med push failed: {e}");
            std::process::exit(1);
        }
    }
}
