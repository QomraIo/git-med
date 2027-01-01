use std::fs;
use std::path::Path;

use crate::smart::schema::SmartManifest;
use crate::storage::RepoLayout;
use crate::storage::object::atomic_write_replace;
use crate::views::traits::StandardId;

/// Initialize a fresh SMART v0.1.0-rc `.git-med` repository at `repo_path`.
pub fn init_at(repo_path: &Path, view: Option<&str>) -> Result<RepoLayout, String> {
    let view_raw = view.unwrap_or("SMART").trim();
    let std_id = StandardId::parse(view_raw)?;
    let canonical_view = std_id.display_name();

    fs::create_dir_all(repo_path).map_err(|e| format!("failed to create directory: {e}"))?;
    let layout = RepoLayout::worktree(repo_path);
    if layout.exists() {
        return Err(format!(
            ".git-med already exists in '{}'",
            repo_path.display()
        ));
    }

    layout
        .scaffold(&canonical_view, "main")
        .map_err(|e| format!("failed to scaffold repository: {e}"))?;

    // Write root `smart.json` when initializing in SMART view
    if canonical_view == "SMART" {
        let manifest_path = repo_path.join("smart.json");
        if !manifest_path.exists() {
            let bytes = SmartManifest::default()
                .to_pretty_json()
                .map_err(|e| e.to_string())?;
            atomic_write_replace(&manifest_path, &bytes).map_err(|e| e.to_string())?;
        }
    }

    Ok(layout)
}

#[cfg(feature = "cli")]
pub fn init_cli(args: &[String]) {
    let mut target: Option<String> = None;
    let mut view: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--view" if i + 1 < args.len() => {
                view = Some(args[i + 1].clone());
                i += 2;
            }
            s if s.starts_with("--view=") => {
                if let Some(v) = s.strip_prefix("--view=") {
                    view = Some(v.to_string());
                }
                i += 1;
            }
            s if !s.starts_with('-') && target.is_none() => {
                target = Some(s.to_string());
                i += 1;
            }
            other => {
                eprintln!("git-med init failed: unknown argument '{other}'");
                std::process::exit(1);
            }
        }
    }
    let dir = target.unwrap_or_else(|| ".".to_string());
    match init_at(Path::new(&dir), view.as_deref()) {
        Ok(layout) => println!(
            "Initialized empty git-med repository in {}",
            layout.git_med_dir.display()
        ),
        Err(e) => {
            eprintln!("git-med init failed: {e}");
            std::process::exit(1);
        }
    }
}
