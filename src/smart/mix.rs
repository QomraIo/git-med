use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io;

use crate::smart::meta::read_json_from_tree;
use crate::smart::relations::ExplicitRelations;
use crate::smart::schema::{SegKeyFileKind, SmartManifest, classify_segmentation_task_file};
use crate::smart::segmentation::{SegmentationKeys, SegmentationResolution};
use crate::storage::commit::{
    Commit, collect_objects_for_wants, find_multi_merge_base, load_tree_from_commit,
};
use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::lfs::{
    LfsKind, LfsPointer, is_lfs_purged, link_or_copy_lfs_raw, read_lfs_pointer,
    record_purge_tombstone,
};
use crate::storage::lfs_tree::collect_lfs_tree_hashes;
use crate::storage::object::{read_object, write_object, write_object_checked};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictStrategy {
    #[default]
    Abort,
    Left,
    Right,
}

/// Typed error returned by `mix_commits` so callers (including `git-med-forge`) can distinguish
/// merge conflicts from I/O or invalid-input errors without string matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MixError {
    InvalidInput(String),
    Conflict {
        path: String,
        source: String,
        message: String,
    },
    Io(String),
    Other(String),
}

impl MixError {
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict { .. })
    }
}

impl fmt::Display for MixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::Io(msg) | Self::Other(msg) => f.write_str(msg),
            Self::Conflict { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for MixError {}

impl From<io::Error> for MixError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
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
        format!(
            "{}@{}#{}",
            self.repo_spec,
            self.branch,
            self.commit_hash.to_hex()
        )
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
    /// `LfsKind::Tree` for `GMEDLFSTREE 1` manifests, `LfsKind::Blob` for leaf payloads.
    pub kind: LfsKind,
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

#[derive(Clone)]
struct SourceSegSchema {
    short_id: String,
    provenance: String,
    schema: SegmentationKeys,
    seg_files: Vec<String>,
}

type LfsSourceMap = HashMap<LfsHash, (String, RepoLayout, LfsKind)>;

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
) -> Result<MixResult, MixError> {
    if sources.is_empty() {
        return Err(MixError::InvalidInput(
            "mix requires at least one source".to_string(),
        ));
    }

    // 1. Copy all reachable SHA-256 DAG objects & index BLAKE3 LFS origins (with LfsKind!)
    let (parents, lfs_source_map, purged_preserved) = collect_source_objects_and_lfs(
        sources,
        target_repo_spec,
        target_layout,
        existing_target_commit,
    )?;

    // 2. Compute multi-parent merge base across existing + sources (if common history exists)
    let base_tree_opt = if parents.len() >= 2 {
        find_multi_merge_base(target_layout, &parents)
            .ok()
            .flatten()
            .and_then(|mb| load_tree_from_commit(target_layout, &mb).ok())
    } else {
        None
    };

    // 3. Load target tree & merge every source (collecting Primary + Scoped schemas, checking conflicts BEFORE rewriting origin!)
    let mut merged_tree = if let Some(existing) = existing_target_commit {
        load_tree_from_commit(target_layout, &existing)
            .map_err(|e| MixError::Io(format!("failed to load target tree: {e}")))?
    } else {
        TreeNode::new_root()
    };

    let mut discovered_schemas: Vec<SourceSegSchema> = Vec::new();
    let mut provenance_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut warnings: Vec<String> = Vec::new();

    if let Some(existing_ch) = existing_target_commit {
        let target_prov = format!("{target_repo_spec}@target#{}", existing_ch.to_hex());
        let target_sid = ObjectHash::hash_raw(target_prov.as_bytes()).to_hex()[..8].to_string();
        collect_schemas_from_tree(
            target_layout,
            &merged_tree,
            &target_prov,
            &target_sid,
            &mut discovered_schemas,
        )?;
    }

    for src in sources {
        merge_source_into_tree(
            target_layout,
            src,
            base_tree_opt.as_ref(),
            strategy,
            &mut merged_tree,
            &mut discovered_schemas,
            &mut provenance_counts,
        )?;
    }

    // Ensure root `smart.json` always exists in the mixed dataset
    if merged_tree.get_path("smart.json").is_none() {
        let bytes = SmartManifest::default()
            .to_pretty_json()
            .map_err(|e| MixError::Other(e.to_string()))?;
        let mh = write_object(target_layout, ObjectType::Meta, &bytes)
            .map_err(|e| MixError::Io(e.to_string()))?;
        merged_tree
            .insert_path(
                "smart.json",
                TreeNode::new_leaf(
                    "smart.json",
                    EntryKind::Meta,
                    mh,
                    None,
                    Some(bytes.len() as u64),
                    true,
                ),
            )
            .map_err(MixError::Other)?;
    }

    // 4. Reconcile all discovered segmentation schemas (both Primary and previously-Scoped!)
    let (seg_reports, harmonization_needed) = reconcile_segmentation_schemas(
        target_layout,
        &mut merged_tree,
        &discovered_schemas,
        &mut warnings,
    )?;

    // 5. Save merged SHA-256 tree & multi-parent commit
    let tree_hash = merged_tree
        .save_tree(target_layout)
        .map_err(|e| MixError::Io(format!("failed to save mixed tree: {e}")))?;

    let default_msg = {
        let labels: Vec<String> = sources.iter().map(MixSource::provenance).collect();
        format!("Mix {}", labels.join(", "))
    };
    let msg = custom_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_msg);
    let commit = Commit::new(tree_hash, parents.clone(), author, msg);
    let commit_hash = commit
        .write(target_layout)
        .map_err(|e| MixError::Io(format!("failed to write mixed commit: {e}")))?;

    // 6. Compute aligned subject count, file count, and cross-repo BLAKE3 LFS copy list
    let (subjects_aligned, files_merged, cross_repo_lfs) =
        collect_final_summary_and_cross_repo_lfs(
            target_repo_spec,
            target_layout,
            &merged_tree,
            &lfs_source_map,
        )?;

    let provenance_sources = provenance_counts
        .into_iter()
        .map(|(origin, files_count)| MixProvenanceSummary {
            origin,
            files_count,
        })
        .collect();

    Ok(MixResult {
        commit_hash,
        parents,
        tree_hash,
        subjects_aligned,
        files_merged,
        provenance_sources,
        segmentation_keys: seg_reports,
        harmonization_needed,
        purged_entries_preserved: purged_preserved.len(),
        cross_repo_lfs,
        warnings,
    })
}

fn collect_source_objects_and_lfs(
    sources: &[MixSource],
    target_repo_spec: &str,
    target_layout: &RepoLayout,
    existing_target_commit: Option<ObjectHash>,
) -> Result<(Vec<ObjectHash>, LfsSourceMap, HashSet<LfsHash>), MixError> {
    let mut lfs_source_map: LfsSourceMap = HashMap::new();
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
            .map_err(|e| {
                MixError::Io(format!(
                    "failed to collect objects from '{}': {e}",
                    src.provenance()
                ))
            })?;

        for (oh, ot, body) in &objs {
            if src.repo_spec != target_repo_spec {
                write_object_checked(target_layout, *ot, body, *oh).map_err(|e| {
                    MixError::Io(format!("failed to copy SHA-256 object {oh}: {e}"))
                })?;
            }
            if *ot == ObjectType::Lfs
                && let Ok(ptr) = LfsPointer::parse(body)
            {
                if ptr.purged || is_lfs_purged(&src.layout, &ptr.hash) {
                    purged_preserved.insert(ptr.hash);
                    record_purge_tombstone(
                        target_layout,
                        &ptr.hash,
                        Some("preserved_during_mix".to_string()),
                    )
                    .map_err(|e| {
                        MixError::Io(format!(
                            "failed preserving purge tombstone {}: {e}",
                            ptr.hash
                        ))
                    })?;
                    continue;
                }
                if ptr.kind == LfsKind::Tree {
                    // Always record the root manifest as LfsKind::Tree
                    lfs_source_map.entry(ptr.hash).or_insert_with(|| {
                        (src.repo_spec.clone(), src.layout.clone(), LfsKind::Tree)
                    });
                    let mut all_hashes = Vec::new();
                    let mut seen = HashSet::new();
                    collect_lfs_tree_hashes(&src.layout, &ptr.hash, &mut all_hashes, &mut seen)
                        .map_err(|e| {
                            MixError::Io(format!(
                                "failed traversing LFS tree {} in '{}': {e}",
                                ptr.hash, src.repo_spec
                            ))
                        })?;
                    for h in all_hashes {
                        let kind = if h == ptr.hash {
                            LfsKind::Tree
                        } else {
                            // Local child manifests also parse as LfsTreeNode; fallback Blob when S3-only
                            if crate::storage::lfs_tree::read_lfs_tree_node(&src.layout, &h).is_ok()
                            {
                                LfsKind::Tree
                            } else {
                                LfsKind::Blob
                            }
                        };
                        lfs_source_map
                            .entry(h)
                            .or_insert_with(|| (src.repo_spec.clone(), src.layout.clone(), kind));
                    }
                } else {
                    lfs_source_map.entry(ptr.hash).or_insert_with(|| {
                        (src.repo_spec.clone(), src.layout.clone(), LfsKind::Blob)
                    });
                }
            }
        }
    }

    Ok((parents, lfs_source_map, purged_preserved))
}

/// Collect BOTH `Primary` (`segmentation_keys.json`) and `Scoped` (`segmentation_keys_<short_id>.json`)
/// schemas plus their associated segmentation file lists from `tree`.
fn collect_schemas_from_tree(
    layout: &RepoLayout,
    tree: &TreeNode,
    default_prov: &str,
    default_short_id: &str,
    out: &mut Vec<SourceSegSchema>,
) -> Result<(), MixError> {
    let Some(seg_dir) = tree.entries.get("segmentation") else {
        return Ok(());
    };
    let all_seg_files: Vec<String> = tree
        .flatten()
        .into_iter()
        .filter(|e| e.kind != EntryKind::Meta && e.path.starts_with("segmentation/"))
        .map(|e| e.path)
        .collect();

    let mut claimed_by_scoped: HashSet<String> = HashSet::new();

    // First inspect scoped schemas + their `.relations.json` targets (for re-mixing already-mixed repos!)
    for (fname, node) in &seg_dir.meta {
        if let Some(SegKeyFileKind::Scoped { short_id }) = classify_segmentation_task_file(fname)
            && let Some(oh) = node.object_hash
        {
            let (_, body) = read_object(layout, &oh).map_err(|e| MixError::Io(e.to_string()))?;
            if let Ok(sk) = serde_json::from_slice::<SegmentationKeys>(&body) {
                let rel_path = format!("segmentation/{fname}.relations.json");
                let seg_files = match read_json_from_tree(layout, tree, &rel_path)
                    .map_err(|e| MixError::Io(e.to_string()))?
                {
                    Some(v) => serde_json::from_value::<ExplicitRelations>(v)
                        .map(|r| r.targets)
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                for f in &seg_files {
                    claimed_by_scoped.insert(f.clone());
                }
                let prov = sk
                    .provenance
                    .clone()
                    .unwrap_or_else(|| default_prov.to_string());
                out.push(SourceSegSchema {
                    short_id,
                    provenance: prov,
                    schema: sk,
                    seg_files,
                });
            }
        }
    }

    // Next inspect primary `segmentation_keys.json` if present
    if let Some(val) = read_json_from_tree(layout, tree, "segmentation/segmentation_keys.json")
        .map_err(|e| MixError::Io(e.to_string()))?
        && let Ok(sk) = serde_json::from_value::<SegmentationKeys>(val)
    {
        let remaining: Vec<String> = all_seg_files
            .into_iter()
            .filter(|f| !claimed_by_scoped.contains(f))
            .collect();
        let prov = sk
            .provenance
            .clone()
            .unwrap_or_else(|| default_prov.to_string());
        out.push(SourceSegSchema {
            short_id: default_short_id.to_string(),
            provenance: prov,
            schema: sk,
            seg_files: remaining,
        });
    }

    Ok(())
}

/// Content-equivalent identity for 3-way conflict comparison BEFORE provenance rewriting (`H-06`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContentIdentity {
    Object(ObjectHash),
    Lfs {
        hash: LfsHash,
        kind: LfsKind,
        purged: bool,
    },
}

fn entry_content_identity(
    layout: &RepoLayout,
    kind: EntryKind,
    obj_hash: ObjectHash,
    cached_lfs: Option<LfsHash>,
) -> ContentIdentity {
    if kind.is_lfs() {
        if let Ok(ptr) = read_lfs_pointer(layout, &obj_hash) {
            return ContentIdentity::Lfs {
                hash: ptr.hash,
                kind: ptr.kind,
                purged: ptr.purged,
            };
        }
        if let Some(lh) = cached_lfs {
            return ContentIdentity::Lfs {
                hash: lh,
                kind: if kind == EntryKind::LfsTree {
                    LfsKind::Tree
                } else {
                    LfsKind::Blob
                },
                purged: is_lfs_purged(layout, &lh),
            };
        }
    }
    ContentIdentity::Object(obj_hash)
}

#[allow(clippy::too_many_arguments)]
fn merge_source_into_tree(
    target_layout: &RepoLayout,
    src: &MixSource,
    base_tree_opt: Option<&TreeNode>,
    strategy: ConflictStrategy,
    merged_tree: &mut TreeNode,
    discovered_schemas: &mut Vec<SourceSegSchema>,
    provenance_counts: &mut BTreeMap<String, usize>,
) -> Result<(), MixError> {
    let src_tree = load_tree_from_commit(target_layout, &src.commit_hash).map_err(|e| {
        MixError::Io(format!(
            "failed to load tree for '{}': {e}",
            src.provenance()
        ))
    })?;
    let prov = src.provenance();
    let short_id = src.short_id();

    // Collect BOTH primary and scoped schemas from this source upfront
    collect_schemas_from_tree(
        target_layout,
        &src_tree,
        &prov,
        &short_id,
        discovered_schemas,
    )?;

    for entry in src_tree.flatten() {
        // Defer all `segmentation/segmentation_keys*.json` and their `.relations.json` for Step 4 reconciliation
        if let Some(fname) = entry.path.strip_prefix("segmentation/")
            && !fname.contains('/')
            && matches!(
                classify_segmentation_task_file(fname),
                Some(
                    SegKeyFileKind::Primary
                        | SegKeyFileKind::Scoped { .. }
                        | SegKeyFileKind::PrimaryRelations
                        | SegKeyFileKind::ScopedRelations { .. }
                )
            )
        {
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
                merged_tree
                    .insert_path("smart.json", node)
                    .map_err(MixError::Other)?;
            }
            continue;
        }

        // Automatically combine root `README.md` across mixed datasets so mixing real cohorts
        // never aborts on differing documentation while still keeping genuine scan conflicts strict.
        if entry.path == "README.md"
            && let Some(existing) = merged_tree.get_path("README.md").cloned()
        {
            let existing_oh = existing.object_hash.unwrap_or(ObjectHash::ZERO);
            if existing_oh != entry.object_hash {
                let (_, existing_bytes) = read_object(target_layout, &existing_oh)
                    .map_err(|e| MixError::Io(format!("failed reading existing README.md: {e}")))?;
                let (_, incoming_bytes) = read_object(target_layout, &entry.object_hash)
                    .map_err(|e| MixError::Io(format!("failed reading incoming README.md: {e}")))?;
                let existing_txt = String::from_utf8_lossy(&existing_bytes);
                let incoming_txt = String::from_utf8_lossy(&incoming_bytes);
                let marker = format!("<!-- source: {prov} -->");
                let merged_bytes = if existing_txt.contains(&marker)
                    || existing_txt.trim() == incoming_txt.trim()
                {
                    existing_bytes
                } else {
                    format!(
                        "{}\n\n---\n\n{marker}\n\n{}\n",
                        existing_txt.trim_end(),
                        incoming_txt.trim()
                    )
                    .into_bytes()
                };
                let obj_type = if existing.kind == EntryKind::Meta {
                    ObjectType::Meta
                } else {
                    ObjectType::Blob
                };
                let merged_oh = write_object(target_layout, obj_type, &merged_bytes)
                    .map_err(|e| MixError::Io(format!("failed writing merged README.md: {e}")))?;
                let leaf = TreeNode::new_leaf(
                    "README.md",
                    existing.kind,
                    merged_oh,
                    None,
                    Some(merged_bytes.len() as u64),
                    true,
                );
                merged_tree
                    .insert_path("README.md", leaf)
                    .map_err(MixError::Other)?;
            }
            continue;
        }

        // Deep-merge root `_meta.json` across mixed datasets (unioning array fields like
        // `modality`/`anatomy` and preserving existing scalars) without aborting on doc metadata.
        if entry.path == "_meta.json"
            && let Some(existing) = merged_tree.get_path("_meta.json").cloned()
        {
            let existing_oh = existing.object_hash.unwrap_or(ObjectHash::ZERO);
            if existing_oh != entry.object_hash {
                let (_, existing_bytes) =
                    read_object(target_layout, &existing_oh).map_err(|e| {
                        MixError::Io(format!("failed reading existing _meta.json: {e}"))
                    })?;
                let (_, incoming_bytes) =
                    read_object(target_layout, &entry.object_hash).map_err(|e| {
                        MixError::Io(format!("failed reading incoming _meta.json: {e}"))
                    })?;
                if let (Ok(Value::Object(mut base_obj)), Ok(Value::Object(inc_obj))) = (
                    serde_json::from_slice::<Value>(&existing_bytes),
                    serde_json::from_slice::<Value>(&incoming_bytes),
                ) {
                    merge_json_objects(&mut base_obj, inc_obj);
                    let merged_bytes = serde_json::to_vec_pretty(&Value::Object(base_obj))
                        .map_err(|e| {
                            MixError::Other(format!("failed serializing merged _meta.json: {e}"))
                        })?;
                    let merged_oh = write_object(target_layout, ObjectType::Meta, &merged_bytes)
                        .map_err(|e| {
                            MixError::Io(format!("failed writing merged _meta.json: {e}"))
                        })?;
                    let leaf = TreeNode::new_leaf(
                        "_meta.json",
                        EntryKind::Meta,
                        merged_oh,
                        None,
                        Some(merged_bytes.len() as u64),
                        true,
                    );
                    merged_tree
                        .insert_path("_meta.json", leaf)
                        .map_err(MixError::Other)?;
                    continue;
                }
            } else {
                continue;
            }
        }

        // 3-way conflict check BEFORE rewriting `ptr.origin` so unmodified shared LFS files never trigger spurious conflicts!
        if let Some(existing) = merged_tree.get_path(&entry.path).cloned() {
            let existing_oh = existing.object_hash.unwrap_or(ObjectHash::ZERO);
            let existing_id = entry_content_identity(
                target_layout,
                existing.kind,
                existing_oh,
                existing.lfs_hash,
            );
            let incoming_id = entry_content_identity(
                target_layout,
                entry.kind,
                entry.object_hash,
                entry.lfs_hash,
            );

            if existing_id != incoming_id {
                let base_id = base_tree_opt
                    .and_then(|bt| bt.get_path(&entry.path))
                    .and_then(|n| {
                        n.object_hash
                            .map(|oh| entry_content_identity(target_layout, n.kind, oh, n.lfs_hash))
                    });

                if base_id.as_ref() == Some(&existing_id) {
                    // Only incoming modified it -> accept incoming
                } else if base_id.as_ref() == Some(&incoming_id) {
                    // Only target modified it -> keep existing
                    continue;
                } else {
                    match strategy {
                        ConflictStrategy::Left => continue,
                        ConflictStrategy::Right => {}
                        ConflictStrategy::Abort => {
                            return Err(MixError::Conflict {
                                path: entry.path.clone(),
                                source: prov.clone(),
                                message: format!(
                                    "mix conflict at '{}' between existing tree and '{}'",
                                    entry.path, prov
                                ),
                            });
                        }
                    }
                }
            } else {
                // Content is identical; keep existing entry (with its existing provenance) cleanly!
                continue;
            }
        }

        // Stamp provenance into accepted LFS pointer objects AFTER conflict resolution
        let (final_obj_hash, final_lfs_hash, final_size) = if entry.kind.is_lfs() {
            let mut ptr = read_lfs_pointer(target_layout, &entry.object_hash).map_err(|e| {
                MixError::Io(format!("failed to parse LFS pointer '{}': {e}", entry.path))
            })?;
            if ptr.origin == "self" || ptr.origin.is_empty() {
                ptr.origin = prov.clone();
            }
            let new_ptr_hash = write_object(target_layout, ObjectType::Lfs, &ptr.serialize())
                .map_err(|e| {
                    MixError::Io(format!("failed to write provenance LFS pointer: {e}"))
                })?;
            (new_ptr_hash, Some(ptr.hash), Some(ptr.size))
        } else {
            (entry.object_hash, entry.lfs_hash, entry.byte_size)
        };

        let leaf = TreeNode::new_leaf(
            entry.path.rsplit('/').next().unwrap_or(&entry.path),
            entry.kind,
            final_obj_hash,
            final_lfs_hash,
            final_size,
            true,
        );
        merged_tree
            .insert_path(&entry.path, leaf)
            .map_err(MixError::Other)?;

        // Stamp per-file `"origin"` in `<exact_filename>.meta.json` for payload entries
        if entry.kind != EntryKind::Meta {
            *provenance_counts.entry(prov.clone()).or_insert(0) += 1;
            let meta_path = format!("{}.meta.json", entry.path);
            let mut meta_obj = match read_json_from_tree(target_layout, merged_tree, &meta_path)
                .map_err(|e| MixError::Io(e.to_string()))?
            {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            if !meta_obj.contains_key("origin") {
                meta_obj.insert("origin".to_string(), Value::String(prov.clone()));
            }
            let meta_bytes = serde_json::to_vec_pretty(&Value::Object(meta_obj))
                .map_err(|e| MixError::Other(format!("failed to serialize sidecar meta: {e}")))?;
            let meta_oh = write_object(target_layout, ObjectType::Meta, &meta_bytes)
                .map_err(|e| MixError::Io(format!("failed to write sidecar meta: {e}")))?;
            let meta_node = TreeNode::new_leaf(
                meta_path.rsplit('/').next().unwrap_or(&meta_path),
                EntryKind::Meta,
                meta_oh,
                None,
                Some(meta_bytes.len() as u64),
                true,
            );
            merged_tree
                .insert_path(&meta_path, meta_node)
                .map_err(MixError::Other)?;
        }
    }

    Ok(())
}

fn reconcile_segmentation_schemas(
    target_layout: &RepoLayout,
    merged_tree: &mut TreeNode,
    discovered_schemas: &[SourceSegSchema],
    warnings: &mut Vec<String>,
) -> Result<(Vec<MixSegmentationKeyReport>, bool), MixError> {
    let mut seg_reports: Vec<MixSegmentationKeyReport> = Vec::new();
    let mut harmonization_needed = false;

    if discovered_schemas.is_empty() {
        return Ok((seg_reports, false));
    }

    // Deduplicate schemas with identical `provenance` (e.g. re-mixing an already-mixed source
    // commit into a target that already carries its scoped `segmentation_keys_<id>.json`).
    let mut deduped: Vec<SourceSegSchema> = Vec::with_capacity(discovered_schemas.len());
    for item in discovered_schemas {
        if let Some(existing) = deduped.iter_mut().find(|d| d.provenance == item.provenance) {
            for f in &item.seg_files {
                if !existing.seg_files.contains(f) {
                    existing.seg_files.push(f.clone());
                }
            }
            existing.seg_files.sort();
            existing.schema = item.schema.clone();
        } else {
            let mut copy = item.clone();
            copy.seg_files.sort();
            copy.seg_files.dedup();
            deduped.push(copy);
        }
    }
    let discovered_schemas = &deduped;

    // Clear stale primary/scoped schema files & their `.relations.json` before emitting canonical set
    if let Some(seg_dir) = merged_tree.entries.get("segmentation") {
        let stale: Vec<String> = seg_dir
            .meta
            .keys()
            .filter(|fname| {
                matches!(
                    classify_segmentation_task_file(fname),
                    Some(
                        SegKeyFileKind::Primary
                            | SegKeyFileKind::Scoped { .. }
                            | SegKeyFileKind::PrimaryRelations
                            | SegKeyFileKind::ScopedRelations { .. }
                    )
                )
            })
            .map(|fname| format!("segmentation/{fname}"))
            .collect();
        for p in stale {
            merged_tree.remove_path(&p);
        }
    }

    let all_identical = discovered_schemas.windows(2).all(|w| {
        w[0].schema.seg_type == w[1].schema.seg_type
            && w[0].schema.value == w[1].schema.value
            && w[0].schema.layers == w[1].schema.layers
            && w[0].schema.composite == w[1].schema.composite
    });

    if discovered_schemas.len() == 1 || all_identical {
        let first = &discovered_schemas[0];
        let mut sk = first.schema.clone();
        if discovered_schemas.len() == 1 && sk.provenance.is_none() {
            sk.provenance = Some(first.provenance.clone());
        }
        let bytes = serde_json::to_vec_pretty(&sk).map_err(|e| MixError::Other(e.to_string()))?;
        let h = write_object(target_layout, ObjectType::Meta, &bytes)
            .map_err(|e| MixError::Io(e.to_string()))?;
        merged_tree
            .insert_path(
                "segmentation/segmentation_keys.json",
                TreeNode::new_leaf(
                    "segmentation_keys.json",
                    EntryKind::Meta,
                    h,
                    None,
                    Some(bytes.len() as u64),
                    true,
                ),
            )
            .map_err(MixError::Other)?;
        seg_reports.push(MixSegmentationKeyReport {
            short_id: first.short_id.clone(),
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
    } else {
        harmonization_needed = true;
        let mut used_ids: HashSet<String> = HashSet::new();

        for item in discovered_schemas {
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
            let bytes =
                serde_json::to_vec_pretty(&sk).map_err(|e| MixError::Other(e.to_string()))?;
            let kh = write_object(target_layout, ObjectType::Meta, &bytes)
                .map_err(|e| MixError::Io(e.to_string()))?;
            merged_tree
                .insert_path(
                    &key_path,
                    TreeNode::new_leaf(
                        &key_fname,
                        EntryKind::Meta,
                        kh,
                        None,
                        Some(bytes.len() as u64),
                        true,
                    ),
                )
                .map_err(MixError::Other)?;

            let rel_fname = format!("{key_fname}.relations.json");
            let rel_path = format!("segmentation/{rel_fname}");
            let rel_obj = ExplicitRelations {
                targets: item.seg_files.clone(),
                ..Default::default()
            };
            let rbytes =
                serde_json::to_vec_pretty(&rel_obj).map_err(|e| MixError::Other(e.to_string()))?;
            let rh = write_object(target_layout, ObjectType::Meta, &rbytes)
                .map_err(|e| MixError::Io(e.to_string()))?;
            merged_tree
                .insert_path(
                    &rel_path,
                    TreeNode::new_leaf(
                        &rel_fname,
                        EntryKind::Meta,
                        rh,
                        None,
                        Some(rbytes.len() as u64),
                        true,
                    ),
                )
                .map_err(MixError::Other)?;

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

    Ok((seg_reports, harmonization_needed))
}

fn collect_final_summary_and_cross_repo_lfs(
    target_repo_spec: &str,
    target_layout: &RepoLayout,
    merged_tree: &TreeNode,
    lfs_source_map: &LfsSourceMap,
) -> Result<(usize, usize, Vec<CrossRepoLfsRef>), MixError> {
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
        if entry.kind.is_lfs()
            && let Ok(ptr) = read_lfs_pointer(target_layout, &entry.object_hash)
        {
            if ptr.purged || is_lfs_purged(target_layout, &ptr.hash) {
                continue;
            }
            let mut hashes = Vec::new();
            let mut seen_local = HashSet::new();
            if ptr.kind == LfsKind::Tree {
                if let Some((_, src_layout, _)) = lfs_source_map.get(&ptr.hash) {
                    collect_lfs_tree_hashes(src_layout, &ptr.hash, &mut hashes, &mut seen_local)
                        .map_err(|e| {
                            MixError::Io(format!(
                                "failed expanding LFS tree {} during mix summary: {e}",
                                ptr.hash
                            ))
                        })?;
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
                if let Some((src_spec, src_layout, kind)) = lfs_source_map.get(&h) {
                    link_or_copy_lfs_raw(src_layout, target_layout, &h).map_err(|e| {
                        MixError::Io(format!("failed linking/copying LFS object {h}: {e}"))
                    })?;
                    if src_spec != target_repo_spec {
                        cross_repo_lfs.push(CrossRepoLfsRef {
                            source_repo_spec: src_spec.clone(),
                            source_layout: src_layout.clone(),
                            lfs_hash: h,
                            kind: *kind,
                        });
                    }
                }
            }
        }
    }

    Ok((subjects.len(), files_merged, cross_repo_lfs))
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
                && let Some(oh) = node.object_hash
            {
                let (_, body) = read_object(layout, &oh)?;
                if let Ok(res_map) = serde_json::from_slice::<SegmentationResolution>(&body) {
                    resolutions.insert(short_id, res_map);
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
                                .then(|| {
                                    "segmentation/segmentation_keys.json.relations.json".to_string()
                                }),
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
                            resolution_file: resolved.then(|| format!("segmentation/{res_name}")),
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
            TreeNode::new_leaf(
                &fname,
                EntryKind::Meta,
                oh,
                None,
                Some(bytes.len() as u64),
                true,
            ),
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

fn merge_json_objects(base: &mut Map<String, Value>, incoming: Map<String, Value>) {
    for (k, v) in incoming {
        match (base.get_mut(&k), v) {
            (Some(Value::Array(base_arr)), Value::Array(inc_arr)) => {
                for item in inc_arr {
                    if !base_arr.contains(&item) {
                        base_arr.push(item);
                    }
                }
            }
            (Some(Value::Object(base_map)), Value::Object(inc_map)) => {
                merge_json_objects(base_map, inc_map);
            }
            (None, other) => {
                base.insert(k, other);
            }
            _ => {}
        }
    }
}
