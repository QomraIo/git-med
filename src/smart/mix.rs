use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;

use crate::smart::meta::read_json_from_tree;
use crate::smart::relations::ExplicitRelations;
use crate::smart::schema::{classify_segmentation_task_file, SegKeyFileKind, SmartManifest};
use crate::smart::segmentation::{SegmentationKeys, SegmentationResolution};
use crate::storage::commit::{
    collect_objects_for_wants, find_multi_merge_base, load_tree_from_commit, Commit,
};
use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::lfs::{
    is_lfs_purged, link_or_copy_lfs_raw, read_lfs_pointer, record_purge_tombstone,
};
use crate::storage::lfs_tree::collect_lfs_tree_hashes;
use crate::storage::object::{read_object, write_object, write_object_checked};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictStrategy {
    Abort,
    Left,
    Right,
}

impl Default for ConflictStrategy {
    fn default() -> Self {
        Self::Abort
    }
}

/// One source repository/branch/commit entering a SMART `mix` operation.
#[derive(Debug, Clone)]
pub struct MixSource {
    pub repo_spec: String,
    pub branch: String,
    pub commit_hash: ObjectHash,
    pub layout: RepoLayout,
}

impl MixSource {
    /// Canonical SMART provenance string: `"repo_spec@branch#commit_sha256"`.
    pub fn provenance(&self) -> String {
        format!("{}@{}#{}", self.repo_spec, self.branch, self.commit_hash.to_hex())
    }

    /// Deterministic 8-hex short ID derived from SHA-256 of provenance.
    pub fn short_id(&self) -> String {
        ObjectHash::hash_raw(self.provenance().as_bytes()).to_hex()[..8].to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MixProvenanceSummary {
    pub origin: String,
    pub files_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MixSegmentationKeyReport {
    pub short_id: String,
    pub key_file: String,
    pub relations_file: Option<String>,
    pub resolution_file: Option<String>,
    pub provenance: Option<String>,
    pub seg_type: String,
    pub keys: BTreeMap<String, String>,
    pub resolved: bool,
}

#[derive(Debug, Clone)]
pub struct CrossRepoLfsRef {
    pub source_repo_spec: String,
    pub source_layout: RepoLayout,
    pub lfs_hash: LfsHash,
}

#[derive(Debug, Clone)]
pub struct MixResult {
    pub commit_hash: ObjectHash,
    pub parents: Vec<ObjectHash>,
    pub tree_hash: ObjectHash,
    pub subjects_aligned: usize,
    pub files_merged: usize,
    pub provenance_sources: Vec<MixProvenanceSummary>,
    pub segmentation_keys: Vec<MixSegmentationKeyReport>,
    pub harmonization_needed: bool,
    pub purged_entries_preserved: usize,
    pub cross_repo_lfs: Vec<CrossRepoLfsRef>,
    pub warnings: Vec<String>,
}

/// Execute a fully automatic SMART v0.1.0-rc multi-source mix (zero human prompts, zero `"confirmed_absent"`).
/// Reusable identically by both `git-med mix` CLI and `git-med-forge`'s `POST /repo/mix`.
pub fn mix_commits(
    sources: &[MixSource],
    target_repo_spec: &str,
    target_layout: &RepoLayout,
    existing_target_commit: Option<ObjectHash>,
    strategy: ConflictStrategy,
    author: &str,
    custom_message: Option<&str>,
) -> Result<MixResult, String> {
    if sources.is_empty() {
        return Err("mix requires at least one source".to_string());
    }

    // 1. Copy all reachable SHA-256 DAG objects from every source into target_layout
    //    and index which source holds each BLAKE3 LFS hash (including LfsTreeNode chunks).
    let mut lfs_source_map: HashMap<LfsHash, (String, RepoLayout)> = HashMap::new();
    let mut purged_preserved: HashSet<LfsHash> = HashSet::new();
    let mut parents: Vec<ObjectHash> = Vec::new();

    if let Some(existing) = existing_target_commit {
        parents.push(existing);
    }

    for src in sources {
        if !parents.contains(&src.commit_hash) {
            parents.push(src.commit_hash);
        }
        let (objs, _) = collect_objects_for_wants(&src.layout, &[src.commit_hash], &[], None)
            .map_err(|e| format!("failed to collect objects from '{}': {e}", src.provenance()))?;

        for (oh, ot, body) in &objs {
            if src.repo_spec != target_repo_spec {
                write_object_checked(target_layout, *ot, body, *oh)
                    .map_err(|e| format!("failed to copy SHA-256 object {oh}: {e}"))?;
            }
            if *ot == ObjectType::Lfs {
                if let Ok(ptr) = crate::storage::lfs::LfsPointer::parse(body) {
                    if ptr.purged || is_lfs_purged(&src.layout, &ptr.hash) {
                        purged_preserved.insert(ptr.hash);
                        let _ = record_purge_tombstone(
                            target_layout,
                            &ptr.hash,
                            Some("preserved_during_mix".to_string()),
                        );
                        continue;
                    }
                    let mut all_hashes = Vec::new();
                    let mut seen = HashSet::new();
                    if ptr.kind == crate::storage::lfs::LfsKind::Tree {
                        let _ = collect_lfs_tree_hashes(&src.layout, &ptr.hash, &mut all_hashes, &mut seen);
                    } else {
                        all_hashes.push(ptr.hash);
                    }
                    for h in all_hashes {
                        lfs_source_map
                            .entry(h)
                            .or_insert_with(|| (src.repo_spec.clone(), src.layout.clone()));
                    }
                }
            }
        }
    }

    // 2. Compute multi-parent merge base across existing + sources (if common history exists)
    let base_tree_opt = if parents.len() >= 2 {
        find_multi_merge_base(target_layout, &parents)
            .ok()
            .flatten()
            .and_then(|mb| load_tree_from_commit(target_layout, &mb).ok())
    } else {
        None
    };

    // 3. Load trees for existing target + each source, tracking provenance per file
    let mut merged_tree = if let Some(existing) = existing_target_commit {
        load_tree_from_commit(target_layout, &existing)
            .map_err(|e| format!("failed to load target tree: {e}"))?
    } else {
        TreeNode::new_root()
    };

    // Collect segmentation_keys across sources to handle schema unification / disambiguation
    struct SourceSegSchema {
        short_id: String,
        provenance: String,
        schema: SegmentationKeys,
        seg_files: Vec<String>,
    }
    let mut discovered_schemas: Vec<SourceSegSchema> = Vec::new();
    let mut provenance_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut warnings: Vec<String> = Vec::new();

    // Check if target already has a primary segmentation_keys.json
    if existing_target_commit.is_some() {
        if let Some(val) = read_json_from_tree(target_layout, &merged_tree, "segmentation/segmentation_keys.json")
            .map_err(|e| e.to_string())?
        {
            if let Ok(sk) = serde_json::from_value::<SegmentationKeys>(val) {
                let target_prov = format!(
                    "{}@target#{}",
                    target_repo_spec,
                    existing_target_commit.unwrap().to_hex()
                );
                let sid = ObjectHash::hash_raw(target_prov.as_bytes()).to_hex()[..8].to_string();
                let seg_files: Vec<String> = merged_tree
                    .flatten()
                    .into_iter()
                    .filter(|e| e.kind != EntryKind::Meta && e.path.starts_with("segmentation/"))
                    .map(|e| e.path)
                    .collect();
                discovered_schemas.push(SourceSegSchema {
                    short_id: sid,
                    provenance: target_prov,
                    schema: sk,
                    seg_files,
                });
            }
        }
    }

    for src in sources {
        let src_tree = load_tree_from_commit(target_layout, &src.commit_hash)
            .map_err(|e| format!("failed to load tree for '{}': {e}", src.provenance()))?;
        let prov = src.provenance();
        let short_id = src.short_id();

        let flat = src_tree.flatten();
        let mut src_seg_files = Vec::new();

        for entry in flat {
            // Defer primary `segmentation/segmentation_keys.json` for schema reconciliation below
            if entry.path == "segmentation/segmentation_keys.json" {
                if let Some(val) = read_json_from_tree(target_layout, &src_tree, &entry.path)
                    .map_err(|e| e.to_string())?
                {
                    if let Ok(sk) = serde_json::from_value::<SegmentationKeys>(val) {
                        discovered_schemas.push(SourceSegSchema {
                            short_id: short_id.clone(),
                            provenance: prov.clone(),
                            schema: sk,
                            seg_files: Vec::new(), // populated below
                        });
                    }
                }
                continue;
            }

            // Preserve `smart.json` cleanly without spurious conflict
            if entry.path == "smart.json" {
                if merged_tree.get_path("smart.json").is_none() {
                    let node = TreeNode::new_leaf(
                        "smart.json",
                        EntryKind::Meta,
                        entry.object_hash,
                        None,
                        entry.byte_size,
                        true,
                    );
                    merged_tree.insert_path("smart.json", node)?;
                }
                continue;
            }

            // Track segmentation payload files contributed by this source
            if entry.kind != EntryKind::Meta && entry.path.starts_with("segmentation/") {
                src_seg_files.push(entry.path.clone());
            }

            // Stamp provenance into LFS pointer objects so every mixed LFS file knows its origin
            let (mut final_obj_hash, final_lfs_hash, final_size) = if entry.kind.is_lfs() {
                let mut ptr = read_lfs_pointer(target_layout, &entry.object_hash)
                    .map_err(|e| format!("failed to parse LFS pointer '{}': {e}", entry.path))?;
                if ptr.origin == "self" || ptr.origin.is_empty() {
                    ptr.origin = prov.clone();
                }
                let new_ptr_hash = write_object(target_layout, ObjectType::Lfs, &ptr.serialize())
                    .map_err(|e| format!("failed to write provenance LFS pointer: {e}"))?;
                (new_ptr_hash, Some(ptr.hash), Some(ptr.size))
            } else {
                (entry.object_hash, entry.lfs_hash, entry.byte_size)
            };

            // 3-way conflict check against merged_tree & base_tree_opt
            if let Some(existing) = merged_tree.get_path(&entry.path).cloned() {
                let existing_oh = existing.object_hash.unwrap_or(ObjectHash::ZERO);
                if existing_oh != final_obj_hash {
                    let base_oh = base_tree_opt
                        .as_ref()
                        .and_then(|bt| bt.get_path(&entry.path))
                        .and_then(|n| n.object_hash);
                    if base_oh == Some(existing_oh) {
                        // Only incoming modified it -> take incoming
                    } else if base_oh == Some(final_obj_hash) {
                        // Only target modified it -> keep existing
                        continue;
                    } else {
                        // True conflict! Check if both are `_meta.json` or resolve per strategy
                        match strategy {
                            ConflictStrategy::Left => continue,
                            ConflictStrategy::Right => {}
                            ConflictStrategy::Abort => {
                                return Err(format!(
                                    "mix conflict at '{}' between existing tree and '{}'",
                                    entry.path, prov
                                ));
                            }
                        }
                    }
                }
            }

            let leaf = TreeNode::new_leaf(
                entry.path.rsplit('/').next().unwrap_or(&entry.path),
                entry.kind,
                final_obj_hash,
                final_lfs_hash,
                final_size,
                true,
            );
            merged_tree.insert_path(&entry.path, leaf)?;

            // Stamp per-file `"origin"` in `<exact_filename>.meta.json` for payload entries
            if entry.kind != EntryKind::Meta {
                *provenance_counts.entry(prov.clone()).or_insert(0) += 1;
                let meta_path = format!("{}.meta.json", entry.path);
                let mut meta_obj = match read_json_from_tree(target_layout, &merged_tree, &meta_path)
                    .map_err(|e| e.to_string())?
                {
                    Some(Value::Object(m)) => m,
                    _ => Map::new(),
                };
                if !meta_obj.contains_key("origin") {
                    meta_obj.insert("origin".to_string(), Value::String(prov.clone()));
                }
                let meta_bytes = serde_json::to_vec_pretty(&Value::Object(meta_obj))
                    .map_err(|e| format!("failed to serialize sidecar meta: {e}"))?;
                final_obj_hash = write_object(target_layout, ObjectType::Meta, &meta_bytes)
                    .map_err(|e| format!("failed to write sidecar meta: {e}"))?;
                let meta_node = TreeNode::new_leaf(
                    meta_path.rsplit('/').next().unwrap_or(&meta_path),
                    EntryKind::Meta,
                    final_obj_hash,
                    None,
                    Some(meta_bytes.len() as u64),
                    true,
                );
                merged_tree.insert_path(&meta_path, meta_node)?;
            }
        }

        // Attach source segmentation files to the schema discovered for this source
        if let Some(last) = discovered_schemas.iter_mut().rev().find(|s| s.provenance == prov) {
            last.seg_files = src_seg_files;
        }
    }

    // Ensure root `smart.json` always exists in the mixed dataset
    if merged_tree.get_path("smart.json").is_none() {
        let bytes = SmartManifest::default()
            .to_pretty_json()
            .map_err(|e| e.to_string())?;
        let mh = write_object(target_layout, ObjectType::Meta, &bytes).map_err(|e| e.to_string())?;
        merged_tree.insert_path(
            "smart.json",
            TreeNode::new_leaf("smart.json", EntryKind::Meta, mh, None, Some(bytes.len() as u64), true),
        )?;
    }

    // 4. Reconcile `segmentation_keys`:
    //    - If all sources share the exact same schema (ignoring provenance), keep unified `segmentation/segmentation_keys.json`.
    //    - If schemas diverge, remove un-scoped `segmentation_keys.json` and emit
    //      `segmentation/segmentation_keys_<short_id>.json` (with `"provenance"` inside JSON)
    //      + `segmentation/segmentation_keys_<short_id>.json.relations.json`.
    let mut seg_reports: Vec<MixSegmentationKeyReport> = Vec::new();
    let mut harmonization_needed = false;

    if discovered_schemas.len() == 1 {
        let only = &discovered_schemas[0];
        let mut sk = only.schema.clone();
        if sk.provenance.is_none() {
            sk.provenance = Some(only.provenance.clone());
        }
        let bytes = serde_json::to_vec_pretty(&sk).map_err(|e| e.to_string())?;
        let h = write_object(target_layout, ObjectType::Meta, &bytes).map_err(|e| e.to_string())?;
        merged_tree.insert_path(
            "segmentation/segmentation_keys.json",
            TreeNode::new_leaf(
                "segmentation_keys.json",
                EntryKind::Meta,
                h,
                None,
                Some(bytes.len() as u64),
                true,
            ),
        )?;
        seg_reports.push(MixSegmentationKeyReport {
            short_id: only.short_id.clone(),
            key_file: "segmentation/segmentation_keys.json".to_string(),
            relations_file: None,
            resolution_file: None,
            provenance: sk.provenance.clone(),
            seg_type: serde_json::to_value(sk.seg_type)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "deterministic".to_string()),
            keys: sk.value.clone(),
            resolved: true,
        });
    } else if discovered_schemas.len() > 1 {
        let all_identical = discovered_schemas.windows(2).all(|w| {
            w[0].schema.seg_type == w[1].schema.seg_type
                && w[0].schema.value == w[1].schema.value
                && w[0].schema.layers == w[1].schema.layers
                && w[0].schema.composite == w[1].schema.composite
        });

        if all_identical {
            let first = &discovered_schemas[0];
            let bytes = serde_json::to_vec_pretty(&first.schema).map_err(|e| e.to_string())?;
            let h = write_object(target_layout, ObjectType::Meta, &bytes).map_err(|e| e.to_string())?;
            merged_tree.insert_path(
                "segmentation/segmentation_keys.json",
                TreeNode::new_leaf(
                    "segmentation_keys.json",
                    EntryKind::Meta,
                    h,
                    None,
                    Some(bytes.len() as u64),
                    true,
                ),
            )?;
            seg_reports.push(MixSegmentationKeyReport {
                short_id: first.short_id.clone(),
                key_file: "segmentation/segmentation_keys.json".to_string(),
                relations_file: None,
                resolution_file: None,
                provenance: first.schema.provenance.clone(),
                seg_type: serde_json::to_value(first.schema.seg_type)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_else(|| "deterministic".to_string()),
                keys: first.schema.value.clone(),
                resolved: true,
            });
        } else {
            merged_tree.remove_path("segmentation/segmentation_keys.json");
            harmonization_needed = true;
            let mut used_ids: HashSet<String> = HashSet::new();

            for item in &discovered_schemas {
                let mut sid = item.short_id.clone();
                let full_hex = ObjectHash::hash_raw(item.provenance.as_bytes()).to_hex();
                let mut len = 8usize;
                while !used_ids.insert(sid.clone()) && len < 64 {
                    len += 4;
                    sid = full_hex[..len.min(64)].to_string();
                }

                let mut sk = item.schema.clone();
                sk.provenance = Some(item.provenance.clone());
                let key_fname = format!("segmentation_keys_{sid}.json");
                let key_path = format!("segmentation/{key_fname}");
                let bytes = serde_json::to_vec_pretty(&sk).map_err(|e| e.to_string())?;
                let kh = write_object(target_layout, ObjectType::Meta, &bytes)
                    .map_err(|e| e.to_string())?;
                merged_tree.insert_path(
                    &key_path,
                    TreeNode::new_leaf(&key_fname, EntryKind::Meta, kh, None, Some(bytes.len() as u64), true),
                )?;

                // Write companion `<exact_filename>.relations.json` scoping this schema to its originating files
                let rel_fname = format!("{key_fname}.relations.json");
                let rel_path = format!("segmentation/{rel_fname}");
                let rel_obj = ExplicitRelations {
                    targets: item.seg_files.clone(),
                    ..Default::default()
                };
                let rbytes = serde_json::to_vec_pretty(&rel_obj).map_err(|e| e.to_string())?;
                let rh = write_object(target_layout, ObjectType::Meta, &rbytes)
                    .map_err(|e| e.to_string())?;
                merged_tree.insert_path(
                    &rel_path,
                    TreeNode::new_leaf(&rel_fname, EntryKind::Meta, rh, None, Some(rbytes.len() as u64), true),
                )?;

                let res_path = format!("segmentation/segmentation_keys_{sid}.resolution.json");
                let has_res = merged_tree.get_path(&res_path).is_some();

                seg_reports.push(MixSegmentationKeyReport {
                    short_id: sid,
                    key_file: key_path,
                    relations_file: Some(rel_path),
                    resolution_file: has_res.then_some(res_path),
                    provenance: sk.provenance.clone(),
                    seg_type: serde_json::to_value(sk.seg_type)
                        .ok()
                        .and_then(|v| v.as_str().map(String::from))
                        .unwrap_or_else(|| "deterministic".to_string()),
                    keys: sk.value.clone(),
                    resolved: has_res,
                });
            }
            warnings.push(
                "Sources contained divergent segmentation_keys schemas; generated per-source segmentation_keys_<short_id>.json files. Author .resolution.json to harmonize labels for your downstream goal.".to_string(),
            );
        }
    }

    // 5. Save merged SHA-256 tree & multi-parent commit
    let tree_hash = merged_tree
        .save_tree(target_layout)
        .map_err(|e| format!("failed to save mixed tree: {e}"))?;

    let default_msg = {
        let labels: Vec<String> = sources.iter().map(|s| s.provenance()).collect();
        format!("Mix {}", labels.join(", "))
    };
    let msg = custom_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_msg);
    let commit = Commit::new(tree_hash, parents.clone(), author, msg);
    let commit_hash = commit
        .write(target_layout)
        .map_err(|e| format!("failed to write mixed commit: {e}"))?;

    // 6. Compute aligned subject count, file count, and cross-repo BLAKE3 LFS copy list
    let final_flat = merged_tree.flatten();
    let mut subjects: BTreeSet<String> = BTreeSet::new();
    let mut files_merged = 0usize;
    let mut cross_repo_lfs = Vec::new();
    let mut seen_cross = HashSet::new();

    for entry in &final_flat {
        if entry.kind != EntryKind::Meta {
            files_merged += 1;
            let segs: Vec<&str> = entry.path.split('/').collect();
            if segs.len() >= 3 {
                subjects.insert(segs[2].to_string());
            }
        }
        if entry.kind.is_lfs() {
            if let Ok(ptr) = read_lfs_pointer(target_layout, &entry.object_hash) {
                if ptr.purged || is_lfs_purged(target_layout, &ptr.hash) {
                    continue;
                }
                let mut hashes = Vec::new();
                let mut seen_local = HashSet::new();
                if ptr.kind == crate::storage::lfs::LfsKind::Tree {
                    if let Some((_, src_layout)) = lfs_source_map.get(&ptr.hash) {
                        let _ = collect_lfs_tree_hashes(src_layout, &ptr.hash, &mut hashes, &mut seen_local);
                    } else {
                        hashes.push(ptr.hash);
                    }
                } else {
                    hashes.push(ptr.hash);
                }
                for h in hashes {
                    if !seen_cross.insert(h) {
                        continue;
                    }
                    if let Some((src_spec, src_layout)) = lfs_source_map.get(&h) {
                        // Link locally if local storage is present
                        let _ = link_or_copy_lfs_raw(src_layout, target_layout, &h);
                        if src_spec != target_repo_spec {
                            cross_repo_lfs.push(CrossRepoLfsRef {
                                source_repo_spec: src_spec.clone(),
                                source_layout: src_layout.clone(),
                                lfs_hash: h,
                            });
                        }
                    }
                }
            }
        }
    }

    let provenance_sources = provenance_counts
        .into_iter()
        .map(|(origin, files_count)| MixProvenanceSummary { origin, files_count })
        .collect();

    Ok(MixResult {
        commit_hash,
        parents,
        tree_hash,
        subjects_aligned: subjects.len(),
        files_merged,
        provenance_sources,
        segmentation_keys: seg_reports,
        harmonization_needed,
        purged_entries_preserved: purged_preserved.len(),
        cross_repo_lfs,
        warnings,
    })
}

/// Summary of all `segmentation_keys*.json` and `.resolution.json` artifacts on a commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoResolutionsSummary {
    pub harmonization_status: String,
    pub schemas: Vec<MixSegmentationKeyReport>,
    pub resolutions: BTreeMap<String, SegmentationResolution>,
}

/// Inspect all segmentation key schemas and existing `.resolution.json` files on `commit_hash`.
pub fn inspect_resolutions(
    layout: &RepoLayout,
    commit_hash: &ObjectHash,
) -> io::Result<RepoResolutionsSummary> {
    let tree = load_tree_from_commit(layout, commit_hash)?;
    let mut schemas = Vec::new();
    let mut resolutions: BTreeMap<String, SegmentationResolution> = BTreeMap::new();
    let mut has_primary = false;

    if let Some(seg_dir) = tree.entries.get("segmentation") {
        // First load all resolution files
        for (fname, node) in &seg_dir.meta {
            if let Some(SegKeyFileKind::Resolution { short_id }) =
                classify_segmentation_task_file(fname)
            {
                if let Some(oh) = node.object_hash {
                    let (_, body) = read_object(layout, &oh)?;
                    if let Ok(res_map) = serde_json::from_slice::<SegmentationResolution>(&body) {
                        resolutions.insert(short_id, res_map);
                    }
                }
            }
        }
        // Next load primary or scoped segmentation_keys files
        for (fname, node) in &seg_dir.meta {
            let Some(kind) = classify_segmentation_task_file(fname) else {
                continue;
            };
            let Some(oh) = node.object_hash else { continue };
            match kind {
                SegKeyFileKind::Primary => {
                    has_primary = true;
                    let (_, body) = read_object(layout, &oh)?;
                    if let Ok(sk) = serde_json::from_slice::<SegmentationKeys>(&body) {
                        schemas.push(MixSegmentationKeyReport {
                            short_id: "default".to_string(),
                            key_file: "segmentation/segmentation_keys.json".to_string(),
                            relations_file: seg_dir
                                .meta
                                .contains_key("segmentation_keys.json.relations.json")
                                .then(|| "segmentation/segmentation_keys.json.relations.json".to_string()),
                            resolution_file: None,
                            provenance: sk.provenance.clone(),
                            seg_type: serde_json::to_value(sk.seg_type)
                                .ok()
                                .and_then(|v| v.as_str().map(String::from))
                                .unwrap_or_else(|| "deterministic".to_string()),
                            keys: sk.value,
                            resolved: true,
                        });
                    }
                }
                SegKeyFileKind::Scoped { short_id } => {
                    let (_, body) = read_object(layout, &oh)?;
                    if let Ok(sk) = serde_json::from_slice::<SegmentationKeys>(&body) {
                        let rel_name = format!("{fname}.relations.json");
                        let res_name = format!("segmentation_keys_{short_id}.resolution.json");
                        let resolved = resolutions.contains_key(&short_id);
                        schemas.push(MixSegmentationKeyReport {
                            short_id: short_id.clone(),
                            key_file: format!("segmentation/{fname}"),
                            relations_file: seg_dir
                                .meta
                                .contains_key(&rel_name)
                                .then(|| format!("segmentation/{rel_name}")),
                            resolution_file: resolved
                                .then(|| format!("segmentation/{res_name}")),
                            provenance: sk.provenance.clone(),
                            seg_type: serde_json::to_value(sk.seg_type)
                                .ok()
                                .and_then(|v| v.as_str().map(String::from))
                                .unwrap_or_else(|| "deterministic".to_string()),
                            keys: sk.value,
                            resolved,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    let harmonization_status = if schemas.is_empty() || (has_primary && schemas.len() == 1) {
        "single_schema".to_string()
    } else if schemas.iter().all(|s| s.resolved) {
        "harmonized".to_string()
    } else {
        "pending_resolution".to_string()
    };

    Ok(RepoResolutionsSummary {
        harmonization_status,
        schemas,
        resolutions,
    })
}

/// Write validated `segmentation/segmentation_keys_<short_id>.resolution.json` files on top of
/// `base_commit`, creating a new SHA-256 commit without modifying any voxel files.
pub fn commit_resolutions(
    layout: &RepoLayout,
    base_commit: &ObjectHash,
    updates: &[(String, SegmentationResolution)],
    author: &str,
    message: Option<&str>,
) -> Result<(ObjectHash, Vec<String>, bool), String> {
    if updates.is_empty() {
        return Err("at least one resolution update is required".to_string());
    }
    let mut tree = load_tree_from_commit(layout, base_commit)
        .map_err(|e| format!("failed to load base tree: {e}"))?;
    let summary = inspect_resolutions(layout, base_commit).map_err(|e| e.to_string())?;
    let schema_by_id: HashMap<String, &MixSegmentationKeyReport> = summary
        .schemas
        .iter()
        .map(|s| (s.short_id.clone(), s))
        .collect();

    let mut written_files = Vec::new();
    for (short_id, mapping) in updates {
        let Some(schema) = schema_by_id.get(short_id) else {
            return Err(format!(
                "unknown segmentation_keys short_id '{short_id}' on base commit"
            ));
        };
        let valid_label_names: HashSet<&str> = schema.keys.values().map(String::as_str).collect();
        for (old_key, new_key) in mapping {
            if !valid_label_names.contains(old_key.as_str()) && !schema.keys.contains_key(old_key) {
                return Err(format!(
                    "resolution for '{short_id}' references unknown old_key '{old_key}'"
                ));
            }
            if new_key.trim().is_empty() || new_key.chars().any(char::is_whitespace) {
                return Err(format!(
                    "resolution new_key '{new_key}' must be non-empty and contain no spaces"
                ));
            }
        }
        let fname = format!("segmentation_keys_{short_id}.resolution.json");
        let path = format!("segmentation/{fname}");
        let mut bytes = serde_json::to_vec_pretty(mapping).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let oh = write_object(layout, ObjectType::Meta, &bytes).map_err(|e| e.to_string())?;
        tree.insert_path(
            &path,
            TreeNode::new_leaf(&fname, EntryKind::Meta, oh, None, Some(bytes.len() as u64), true),
        )?;
        written_files.push(path);
    }

    let tree_hash = tree.save_tree(layout).map_err(|e| e.to_string())?;
    let msg = message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Update segmentation_keys harmonization resolutions");
    let new_commit = Commit::new(tree_hash, vec![*base_commit], author, msg)
        .write(layout)
        .map_err(|e| e.to_string())?;

    let post = inspect_resolutions(layout, &new_commit).map_err(|e| e.to_string())?;
    let all_resolved = post.harmonization_status != "pending_resolution";
    Ok((new_commit, written_files, all_resolved))
}

#[allow(dead_code)]
fn _keep_pathbuf_import(_: PathBuf) {}
