use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::Path;

use crate::storage::RepoLayout;
use crate::storage::object::read_object;
use crate::storage::tree::TreeNode;

/// Deep-merge `overlay` into `base` (deeper overrides shallower; nested objects merge recursively;
/// arrays and primitives replace).
pub fn deep_merge_json(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(bmap), Value::Object(omap)) => {
            for (k, v) in omap {
                match bmap.get_mut(&k) {
                    Some(existing) if existing.is_object() && v.is_object() => {
                        deep_merge_json(existing, v);
                    }
                    _ => {
                        bmap.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

/// Returns `true` if `rel_path` sits inside `data/open` (which MUST NEVER inherit `_restricted_meta.json`
/// from any level and MUST NEVER inherit `_meta.json` from sibling `data/*` folders).
pub fn is_under_data_open(rel_path: &str) -> bool {
    let segs: Vec<&str> = rel_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    segs.len() >= 2 && segs[0] == "data" && segs[1] == "open"
}

/// Compute ancestor directory prefixes from root `""` down to the parent directory of `target_path`.
fn ancestor_dirs(target_path: &str) -> Vec<String> {
    let clean = target_path.trim_matches('/');
    if clean.is_empty() {
        return vec![String::new()];
    }
    let segs: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    let dir_count = segs.len().saturating_sub(1);
    let mut dirs = Vec::with_capacity(dir_count + 1);
    dirs.push(String::new());
    let mut acc = String::new();
    for seg in &segs[..dir_count] {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        dirs.push(acc.clone());
    }
    dirs
}

/// Resolve effective metadata for `target_rel_path` from a committed/indexed `TreeNode`.
///
/// Normative SMART v0.1.0-rc rules:
/// - Inherit open `_meta.json` shallow-to-deep from `L0` down to target's parent dir.
/// - If `include_restricted == true` AND target is NOT under `data/open/`, also inherit
///   `_restricted_meta.json` shallow-to-deep.
/// - `data/open/` inherits open `_meta.json` from `L0` and `data/`, NEVER `_restricted_meta.json`
///   from any level, and NEVER sibling `data/*` `_meta.json`.
/// - Finally overlay exact-filename `<exact_filename>.meta.json` if present.
pub fn resolve_effective_meta_in_tree(
    layout: &RepoLayout,
    root: &TreeNode,
    target_rel_path: &str,
    include_restricted: bool,
) -> io::Result<Value> {
    let clean = target_rel_path.trim_matches('/');
    let allow_restricted = include_restricted && !is_under_data_open(clean);
    let mut merged = Value::Object(Map::new());

    for dir in ancestor_dirs(clean) {
        let meta_path = if dir.is_empty() {
            "_meta.json".to_string()
        } else {
            format!("{dir}/_meta.json")
        };
        if let Some(val) = read_json_from_tree(layout, root, &meta_path)? {
            deep_merge_json(&mut merged, val);
        }
        if allow_restricted {
            let restr_path = if dir.is_empty() {
                "_restricted_meta.json".to_string()
            } else {
                format!("{dir}/_restricted_meta.json")
            };
            if let Some(val) = read_json_from_tree(layout, root, &restr_path)? {
                deep_merge_json(&mut merged, val);
            }
        }
    }

    if !clean.is_empty() {
        let sidecar = format!("{clean}.meta.json");
        if let Some(val) = read_json_from_tree(layout, root, &sidecar)? {
            deep_merge_json(&mut merged, val);
        }
    }

    Ok(merged)
}

/// Resolve effective metadata for `target_rel_path` directly on a working-tree directory.
pub fn resolve_effective_meta_on_disk(
    worktree_root: &Path,
    target_rel_path: &str,
    include_restricted: bool,
) -> io::Result<Value> {
    let clean = target_rel_path.trim_matches('/');
    let allow_restricted = include_restricted && !is_under_data_open(clean);
    let mut merged = Value::Object(Map::new());

    for dir in ancestor_dirs(clean) {
        let meta_path = if dir.is_empty() {
            worktree_root.join("_meta.json")
        } else {
            worktree_root.join(&dir).join("_meta.json")
        };
        if let Some(val) = read_json_from_disk(&meta_path)? {
            deep_merge_json(&mut merged, val);
        }
        if allow_restricted {
            let restr_path = if dir.is_empty() {
                worktree_root.join("_restricted_meta.json")
            } else {
                worktree_root.join(&dir).join("_restricted_meta.json")
            };
            if let Some(val) = read_json_from_disk(&restr_path)? {
                deep_merge_json(&mut merged, val);
            }
        }
    }

    if !clean.is_empty() {
        let sidecar = worktree_root.join(format!("{clean}.meta.json"));
        if let Some(val) = read_json_from_disk(&sidecar)? {
            deep_merge_json(&mut merged, val);
        }
    }

    Ok(merged)
}

pub fn read_json_from_tree(
    layout: &RepoLayout,
    root: &TreeNode,
    rel_path: &str,
) -> io::Result<Option<Value>> {
    let Some(node) = root.get_path(rel_path) else {
        return Ok(None);
    };
    let Some(oh) = node.object_hash else {
        return Ok(None);
    };
    let (_, body) = read_object(layout, &oh)?;
    let val: Value = serde_json::from_slice(&body).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON in '{}': {e}", rel_path),
        )
    })?;
    Ok(Some(val))
}

fn read_json_from_disk(path: &Path) -> io::Result<Option<Value>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON in '{}': {e}", path.display()),
        )
    })?;
    Ok(Some(val))
}
