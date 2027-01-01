use std::path::Path;

use crate::remote::{FetchResult, GitHttpClient};

/// Clone a remote repository into `target_dir`.
/// Downloads LFS by default; pass `without_lfs = true` (`--without-lfs`) to skip LFS payloads.
pub fn clone_repo_in(
    url: &str,
    target_dir: &Path,
    without_lfs: bool,
    depth: Option<usize>,
) -> Result<FetchResult, String> {
    #[cfg(feature = "cli")]
    let client = GitHttpClient::for_url(url);
    #[cfg(not(feature = "cli"))]
    let client = GitHttpClient::new(None);

    crate::core::block_on(client.clone_repo(url, target_dir, without_lfs, depth))
        .map_err(|e| e.to_string())
}

pub fn default_clone_dir_name(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or("repo");
    let stripped = last.strip_suffix(".git").unwrap_or(last);
    if stripped.is_empty() {
        "repo".to_string()
    } else {
        stripped.to_string()
    }
}

#[cfg(feature = "cli")]
pub fn clone_cli(args: &[String]) {
    let mut without_lfs = false;
    let mut depth: Option<usize> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--without-lfs" | "--no-lfs" => {
                without_lfs = true;
                i += 1;
            }
            "--depth" if i + 1 < args.len() => {
                match args[i + 1].parse::<usize>() {
                    Ok(d) if d > 0 => depth = Some(d),
                    _ => {
                        eprintln!("git-med clone failed: --depth must be a positive integer");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            s if s.starts_with("--depth=") => {
                let raw = s.strip_prefix("--depth=").unwrap_or("");
                match raw.parse::<usize>() {
                    Ok(d) if d > 0 => depth = Some(d),
                    _ => {
                        eprintln!("git-med clone failed: --depth must be a positive integer");
                        std::process::exit(1);
                    }
                }
                i += 1;
            }
            other if !other.starts_with('-') => {
                positionals.push(other.to_string());
                i += 1;
            }
            other => {
                eprintln!("git-med clone failed: unknown option '{other}'");
                std::process::exit(1);
            }
        }
    }

    let Some(url) = positionals.first() else {
        eprintln!("Usage: git-med clone [--without-lfs] [--depth <n>] <url> [target_dir]");
        std::process::exit(1);
    };
    let dir_name = positionals
        .get(1)
        .cloned()
        .unwrap_or_else(|| default_clone_dir_name(url));

    match clone_repo_in(url, Path::new(&dir_name), without_lfs, depth) {
        Ok(res) => {
            println!(
                "Cloned {} into '{}' ({} SHA-256 object(s), lfs={}).",
                url,
                dir_name,
                res.objects_unpacked,
                if without_lfs {
                    "skipped (--without-lfs)"
                } else {
                    "downloaded"
                }
            );
        }
        Err(e) => {
            eprintln!("git-med clone failed: {e}");
            std::process::exit(1);
        }
    }
}
