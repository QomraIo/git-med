use std::path::Path;

use crate::core::remote::get_remote_in;
use crate::remote::{GitHttpClient, PullResult};
use crate::storage::RepoLayout;
use crate::storage::commit::resolve_head;

pub fn pull_in(
    repo_root: &Path,
    remote_name: &str,
    branch_override: Option<&str>,
) -> Result<PullResult, String> {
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
                .unwrap_or_else(|| "main".to_string())
        }
    };

    #[cfg(feature = "cli")]
    let client = GitHttpClient::for_url(&remote.url);
    #[cfg(not(feature = "cli"))]
    let client = GitHttpClient::new(None);

    crate::core::block_on(client.pull_branch(&remote.url, &layout, remote_name, &branch))
        .map_err(|e| e.to_string())
}

#[cfg(feature = "cli")]
pub fn pull_cli(args: &[String]) {
    let remote = args.get(2).map(String::as_str).unwrap_or("origin");
    let branch = args.get(3).map(String::as_str);
    match pull_in(Path::new("."), remote, branch) {
        Ok(res) if res.already_up_to_date => println!("Already up to date on '{}'.", res.branch),
        Ok(res) => println!(
            "Pulled '{}' from '{}' ({} object(s), HEAD now {}).",
            res.branch,
            remote,
            res.objects_unpacked,
            res.new_hash.to_hex()
        ),
        Err(e) => {
            eprintln!("git-med pull failed: {e}");
            std::process::exit(1);
        }
    }
}
