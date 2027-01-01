use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;

use crate::smart::meta::{read_json_from_tree, resolve_effective_meta_in_tree};
use crate::smart::schema::parse_payload_coordinates;
use crate::storage::RepoLayout;
use crate::storage::tree::{EntryKind, TreeNode};

/// Path-segment prefix selector supporting optional trailing `/*` ONLY (e.g. `"data/*"`, `"data/raw"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePattern {
    pub raw: String,
    pub segments: Vec<String>,
    pub wildcard_tail: bool,
}

impl SourcePattern {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') {
            return Err(format!(
                "invalid source pattern '{raw}': must be a relative path"
            ));
        }
        if trimmed.contains("..") || trimmed.contains('?') || trimmed.contains("**") {
            return Err(format!(
                "invalid source pattern '{raw}': forbidden glob token"
            ));
        }
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.iter().any(|s| s.is_empty()) {
            return Err(format!(
                "invalid source pattern '{raw}': empty path segment"
            ));
        }
        let mut wildcard_tail = false;
        let mut segments = Vec::new();
        for (idx, seg) in parts.iter().enumerate() {
            if *seg == "*" {
                if idx + 1 != parts.len() {
                    return Err(format!(
                        "invalid source pattern '{raw}': '*' is only allowed as the trailing segment"
                    ));
                }
                wildcard_tail = true;
            } else if seg.contains('*') {
                return Err(format!(
                    "invalid source pattern '{raw}': partial-segment wildcard '{seg}' is not allowed"
                ));
            } else {
                segments.push((*seg).to_string());
            }
        }
        Ok(Self {
            raw: trimmed.to_string(),
            segments,
            wildcard_tail,
        })
    }

    /// Segment-prefix match on normalized `/` path (`data/raw` matches `data/raw/...`, NOT `data/raw2`).
    pub fn matches_path(&self, rel_path: &str) -> bool {
        let path_segs: Vec<&str> = rel_path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if self.segments.is_empty() {
            return self.wildcard_tail;
        }
        if path_segs.len() < self.segments.len() {
            return false;
        }
        for (a, b) in self.segments.iter().zip(path_segs.iter()) {
            if a != b {
                return false;
            }
        }
        if self.wildcard_tail {
            path_segs.len() >= self.segments.len()
        } else {
            true
        }
    }
}

/// Explicit `<exact_filename>.relations.json` schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExplicitRelations {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_sources: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRelations {
    pub explicit: bool,
    pub target_paths: Vec<String>,
}

/// Check if `candidate_path` is targeted by an `ExplicitRelations` document (used for binding
/// scoped `segmentation_keys_<short_id>.json.relations.json` schemas during validation).
pub fn explicit_relations_matches_path(
    rel: &ExplicitRelations,
    src_path: &str,
    candidate_path: &str,
) -> io::Result<bool> {
    let resolved = evaluate_explicit(rel, src_path, &[candidate_path.to_string()])?;
    Ok(resolved.target_paths.iter().any(|p| p == candidate_path))
}

/// Resolve all payload files related to `file_rel_path` in `root` according to SMART v0.1.0-rc Section 3:
/// - If `<exact_filename>.relations.json` exists, it overrides implicit scoping.
/// - Otherwise, uses effective `_meta.json` `target_sources` (default `["data/*"]`) minus
///   `exclude_sources` (default `[]`, exclude strictly overrides target), matching
///   `subject[/study[/series]]` at level `>= L`.
pub fn resolve_relations_in_tree(
    layout: &RepoLayout,
    root: &TreeNode,
    file_rel_path: &str,
) -> io::Result<ResolvedRelations> {
    let clean = file_rel_path.trim_matches('/');
    let all_payloads: Vec<String> = root
        .flatten()
        .into_iter()
        .filter(|e| e.kind != EntryKind::Meta && e.path != clean)
        .map(|e| e.path)
        .collect();

    // 1. Explicit `.relations.json` override
    let sidecar = format!("{clean}.relations.json");
    if let Some(val) = read_json_from_tree(layout, root, &sidecar)? {
        let rel: ExplicitRelations = serde_json::from_value(val).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid relations JSON in '{sidecar}': {e}"),
            )
        })?;
        return evaluate_explicit(&rel, clean, &all_payloads);
    }

    // 2. Implicit scoping via effective `_meta.json`
    let eff_meta = resolve_effective_meta_in_tree(layout, root, clean, false)?;
    let target_patterns = extract_patterns(&eff_meta, "target_sources", &["data/*"])?;
    let exclude_patterns = extract_patterns(&eff_meta, "exclude_sources", &[])?;

    let Some(src_coords) = parse_payload_coordinates(clean) else {
        return Ok(ResolvedRelations {
            explicit: false,
            target_paths: Vec::new(),
        });
    };

    let mut matched = Vec::new();
    for cand in &all_payloads {
        if !matches_source_filters(cand, &target_patterns, &exclude_patterns) {
            continue;
        }
        let Some(cand_coords) = parse_payload_coordinates(cand) else {
            continue;
        };
        if coordinates_match_implicit(&src_coords, &cand_coords) {
            matched.push(cand.clone());
        }
    }
    matched.sort();
    Ok(ResolvedRelations {
        explicit: false,
        target_paths: matched,
    })
}

fn evaluate_explicit(
    rel: &ExplicitRelations,
    src_path: &str,
    all_payloads: &[String],
) -> io::Result<ResolvedRelations> {
    let mut selected: BTreeSet<String> = BTreeSet::new();

    if !rel.targets.is_empty() || !rel.include.is_empty() {
        let mut inc_patterns = Vec::new();
        for p in rel.targets.iter().chain(rel.include.iter()) {
            inc_patterns.push(
                SourcePattern::parse(p)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            );
        }
        for cand in all_payloads {
            if inc_patterns.iter().any(|pat| pat.matches_path(cand)) {
                selected.insert(cand.clone());
            }
        }
    } else if rel.target_sources.is_some() || rel.exclude_sources.is_some() {
        let t_raw = rel
            .target_sources
            .clone()
            .unwrap_or_else(|| vec!["data/*".to_string()]);
        let e_raw = rel.exclude_sources.clone().unwrap_or_default();
        let t_pats = parse_pattern_list(&t_raw)?;
        let e_pats = parse_pattern_list(&e_raw)?;
        let src_coords = parse_payload_coordinates(src_path);
        for cand in all_payloads {
            if !matches_source_filters(cand, &t_pats, &e_pats) {
                continue;
            }
            if let (Some(sc), Some(cc)) = (&src_coords, parse_payload_coordinates(cand)) {
                if coordinates_match_implicit(sc, &cc) {
                    selected.insert(cand.clone());
                }
            } else {
                selected.insert(cand.clone());
            }
        }
    }

    // Apply `exclude` AND `exclude_sources` strictly AFTER `targets`/`include` so exclusions always win!
    if !rel.exclude.is_empty() {
        let exc_pats = parse_pattern_list(&rel.exclude)?;
        selected.retain(|cand| !exc_pats.iter().any(|p| p.matches_path(cand)));
    }
    if let Some(ref exc_srcs) = rel.exclude_sources
        && !exc_srcs.is_empty()
    {
        let exc_pats = parse_pattern_list(exc_srcs)?;
        selected.retain(|cand| !exc_pats.iter().any(|p| p.matches_path(cand)));
    }

    Ok(ResolvedRelations {
        explicit: true,
        target_paths: selected.into_iter().collect(),
    })
}

fn extract_patterns(
    meta: &serde_json::Value,
    key: &str,
    default: &[&str],
) -> io::Result<Vec<SourcePattern>> {
    match meta.get(key) {
        Some(serde_json::Value::Array(arr)) => {
            let mut raw = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("'{key}' entries must be strings"),
                    )
                })?;
                raw.push(s.to_string());
            }
            parse_pattern_list(&raw)
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("'{key}' in _meta.json must be an array of strings"),
        )),
        None => {
            let raw: Vec<String> = default.iter().map(|s| (*s).to_string()).collect();
            parse_pattern_list(&raw)
        }
    }
}

fn parse_pattern_list(raw: &[String]) -> io::Result<Vec<SourcePattern>> {
    raw.iter()
        .map(|s| SourcePattern::parse(s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)))
        .collect()
}

pub fn matches_source_filters(
    cand_path: &str,
    target_sources: &[SourcePattern],
    exclude_sources: &[SourcePattern],
) -> bool {
    let targeted = target_sources.iter().any(|p| p.matches_path(cand_path));
    if !targeted {
        return false;
    }
    !exclude_sources.iter().any(|p| p.matches_path(cand_path))
}

/// Implicit entity scope matching: file at level `L` matches candidate at level `>= L`
/// sharing identical `(subject[, study[, series]])` coordinates.
fn coordinates_match_implicit(
    src: &crate::smart::schema::SmartCoordinates,
    cand: &crate::smart::schema::SmartCoordinates,
) -> bool {
    if src.is_global_asset || cand.is_global_asset {
        return false;
    }
    if cand.level < src.level {
        return false;
    }
    if src.subject != cand.subject {
        return false;
    }
    if let Some(ref st) = src.study
        && cand.study.as_ref() != Some(st)
    {
        return false;
    }
    if let Some(ref se) = src.series
        && cand.series.as_ref() != Some(se)
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_relations_applies_exclude_sources_after_include() {
        let rel = ExplicitRelations {
            include: vec!["data/*".to_string()],
            exclude_sources: Some(vec!["data/open".to_string()]),
            ..Default::default()
        };
        let payloads = vec![
            "data/raw/sub/s1/a.nii.gz".to_string(),
            "data/open/sub/s1/b.nii.gz".to_string(),
        ];
        let res = evaluate_explicit(&rel, "segmentation/src/sub/s1/m.nii.gz", &payloads).unwrap();
        assert_eq!(res.target_paths, vec!["data/raw/sub/s1/a.nii.gz"]);
    }
}
