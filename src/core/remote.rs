use std::fs;
use std::path::Path;

use crate::core::env_config::{DEFAULT_BASE_URL, default_base_url};
use crate::storage::object::atomic_write_replace;
use crate::storage::{RepoLayout, validate_repo_component};

pub const DEFAULT_REMOTE_SERVER: &str = DEFAULT_BASE_URL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub url: String,
    pub fetch: Option<String>,
}

fn validate_remote_name(name: &str) -> Result<(), String> {
    let clean = name.trim();
    validate_repo_component(clean).map_err(|_| format!("invalid remote name '{name}'"))?;
    if clean
        .chars()
        .any(|c| matches!(c, ':' | '?' | '*' | '[' | '~' | '^' | '@' | '{'))
    {
        return Err(format!("invalid remote name '{name}'"));
    }
    Ok(())
}

pub fn parse_remotes_from_ini(content: &str) -> Vec<RemoteEntry> {
    let mut remotes = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_url: Option<String> = None;
    let mut cur_fetch: Option<String> = None;

    let flush = |n: &mut Option<String>,
                 u: &mut Option<String>,
                 f: &mut Option<String>,
                 out: &mut Vec<RemoteEntry>| {
        if let (Some(name), Some(url)) = (n.take(), u.take()) {
            out.push(RemoteEntry {
                name,
                url,
                fetch: f.take(),
            });
        }
        *n = None;
        *u = None;
        *f = None;
    };

    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            flush(&mut cur_name, &mut cur_url, &mut cur_fetch, &mut remotes);
            let sec = t[1..t.len() - 1].trim();
            if let Some(rest) = sec.strip_prefix("remote") {
                let r = rest.trim();
                if r.starts_with('"') && r.ends_with('"') && r.len() >= 2 {
                    cur_name = Some(r[1..r.len() - 1].to_string());
                }
            }
            continue;
        }
        if cur_name.is_some()
            && let Some((k, v)) = t.split_once('=')
        {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').to_string();
            if key == "url" {
                cur_url = Some(val);
            } else if key == "fetch" {
                cur_fetch = Some(val);
            }
        }
    }
    flush(&mut cur_name, &mut cur_url, &mut cur_fetch, &mut remotes);
    remotes
}

pub fn list_remotes_in(repo_root: &Path) -> Result<Vec<RemoteEntry>, String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    if !layout.config_path().is_file() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(layout.config_path()).map_err(|e| e.to_string())?;
    Ok(parse_remotes_from_ini(&content))
}

pub fn get_remote_in(repo_root: &Path, name: &str) -> Result<Option<RemoteEntry>, String> {
    Ok(list_remotes_in(repo_root)?
        .into_iter()
        .find(|r| r.name == name))
}

pub fn remote_add_in(repo_root: &Path, name: &str, url: &str) -> Result<(), String> {
    let layout = RepoLayout::worktree(repo_root);
    if !layout.exists() {
        return Err(format!("not a git-med repository: {}", repo_root.display()));
    }
    validate_remote_name(name)?;
    let clean_url = url.trim();
    if clean_url.is_empty() {
        return Err("remote url cannot be empty".to_string());
    }
    let existing = list_remotes_in(repo_root)?;
    if existing.iter().any(|r| r.name == name.trim()) {
        return Err(format!("remote '{}' already exists", name.trim()));
    }

    let mut content = fs::read_to_string(layout.config_path()).unwrap_or_default();
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!(
        "[remote \"{}\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/{}/*\n",
        name.trim(),
        clean_url,
        name.trim()
    ));
    let cfg_path = layout.config_path();
    atomic_write_replace(&cfg_path, content.as_bytes()).map_err(|e| e.to_string())?;
    fs::create_dir_all(layout.refs_remotes_dir().join(name.trim())).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn extract_server_origin(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(pos) = trimmed.find("://") {
        let after = &trimmed[pos + 3..];
        let host = after.split('/').next().unwrap_or(after);
        format!("{}://{host}", &trimmed[..pos])
    } else {
        trimmed.split('/').next().unwrap_or(trimmed).to_string()
    }
}

pub fn parse_remote_create_target(
    target: &str,
    server_override: Option<&str>,
) -> Result<(String, String), String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("repository URL or name cannot be empty".to_string());
    }
    if t.contains("://") {
        let origin = extract_server_origin(t);
        let rest = t.strip_prefix(&origin).unwrap_or("").trim_matches('/');
        let clean = rest.strip_suffix(".git").unwrap_or(rest).trim_matches('/');
        if clean.is_empty() {
            return Err(format!("missing repository path in URL '{t}'"));
        }
        return Ok((origin, clean.to_string()));
    }
    let clean = t
        .trim_matches('/')
        .strip_suffix(".git")
        .unwrap_or(t.trim_matches('/'))
        .trim_matches('/');
    let origin = server_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(extract_server_origin)
        .unwrap_or_else(default_base_url);
    Ok((origin, clean.to_string()))
}

#[cfg(feature = "cli")]
pub fn remote_cli(args: &[String]) {
    if args.len() == 2 {
        match list_remotes_in(Path::new(".")) {
            Ok(rs) => {
                for r in rs {
                    println!("{}", r.name);
                }
            }
            Err(e) => {
                eprintln!("git-med remote failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    match args[2].as_str() {
        "-v" | "--verbose" => match list_remotes_in(Path::new(".")) {
            Ok(rs) => {
                for r in rs {
                    println!("{}\t{} (fetch)", r.name, r.url);
                    println!("{}\t{} (push)", r.name, r.url);
                }
            }
            Err(e) => {
                eprintln!("git-med remote failed: {e}");
                std::process::exit(1);
            }
        },
        "add" => {
            if args.len() < 5 {
                eprintln!("Usage: git-med remote add <name> <url>");
                std::process::exit(1);
            }
            if let Err(e) = remote_add_in(Path::new("."), &args[3], &args[4]) {
                eprintln!("git-med remote add failed: {e}");
                std::process::exit(1);
            }
        }
        "create" => {
            let mut target: Option<String> = None;
            let mut server: Option<String> = None;
            let mut desc: Option<String> = None;
            let mut view: Option<String> = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--server" | "-s" if i + 1 < args.len() => {
                        server = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--description" | "-d" if i + 1 < args.len() => {
                        desc = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--view" if i + 1 < args.len() => {
                        view = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other if !other.starts_with('-') && target.is_none() => {
                        target = Some(other.to_string());
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            let Some(t) = target else {
                eprintln!(
                    "Usage: git-med remote create <url_or_name> [--server <url>] [--view <view>] [--description <text>]"
                );
                std::process::exit(1);
            };
            let (origin, repo_name) = match parse_remote_create_target(&t, server.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("git-med remote create failed: {e}");
                    std::process::exit(1);
                }
            };
            let client = crate::remote::GitHttpClient::for_url(&origin);
            match crate::core::block_on(client.create_repo(
                &origin,
                &repo_name,
                desc.as_deref(),
                view.as_deref(),
            )) {
                Ok(res) => {
                    println!(
                        "Created remote repository '{}' at {}",
                        res.full_spec, origin
                    );
                    println!("Remote URL: {}{}", origin, res.clone_url);
                }
                Err(e) => {
                    eprintln!("git-med remote create failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!("git-med remote failed: unknown subcommand '{other}'");
            std::process::exit(1);
        }
    }
}
