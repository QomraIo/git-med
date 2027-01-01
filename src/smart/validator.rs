use flate2::read::MultiGzDecoder;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::codecs::nifti::NiftiVolume;
use crate::smart::meta::is_under_data_open;
use crate::smart::relations::{ExplicitRelations, SourcePattern, explicit_relations_matches_path};
use crate::smart::schema::{
    SMART_VERSION, SegKeyFileKind, SmartManifest, allows_global_assets,
    classify_segmentation_task_file, is_dicom_file, is_lowercase_uuid_v4, is_nifti_gz,
    is_uncompressed_nifti, is_valid_lower_seg, is_valid_provenance, is_valid_segment,
    looks_like_any_uuid,
};
use crate::smart::segmentation::{SegmentationKeys, SegmentationType};
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::RepoLayout;
use crate::storage::lfs::is_lfs_purged;
use crate::storage::lfs_tree::is_atomic_lfs_dir_name;
use crate::storage::tree::TreeNode;

struct NormalizedItem {
    rel_str: String,
    abs_path: PathBuf,
    is_atomic_dir: bool,
}

struct LoadedSegSchemas {
    primary: Option<SegmentationKeys>,
    scoped: BTreeMap<String, SegmentationKeys>,
    scoped_relations: BTreeMap<String, ExplicitRelations>,
    any_schema_file_present: bool,
}

/// Validate a working-tree SMART v0.1.0-rc repository cleanly without mutating any files.
/// Automatically recognizes dehydrated/purged LFS paths present in `.git-med/index` (when inside
/// a git-med repository) so `--without-lfs` and purged clones do not fail with false orphan sidecars.
pub fn validate_smart_workspace(
    workspace_root: &Path,
    candidate_files: &[PathBuf],
) -> ComplianceReport {
    validate_smart_workspace_with_indexed(workspace_root, candidate_files, None)
}

/// Validate a working-tree SMART v0.1.0-rc workspace, optionally supplying known indexed paths
/// (e.g. during incremental `git-med add <pathspec>` or partial clones).
pub fn validate_smart_workspace_with_indexed(
    workspace_root: &Path,
    candidate_files: &[PathBuf],
    indexed_paths: Option<&HashSet<String>>,
) -> ComplianceReport {
    let mut violations = Vec::new();
    let warnings = Vec::new();

    let rel_items = collect_normalized_items(workspace_root, candidate_files);

    // Build set of known valid sidecar targets:
    // workspace candidates ∪ explicitly passed indexed_paths ∪ dehydrated/purged LFS entries in `.git-med/index`
    let mut known_item_paths: HashSet<String> =
        rel_items.iter().map(|it| it.rel_str.clone()).collect();
    if let Some(extra) = indexed_paths {
        known_item_paths.extend(extra.iter().cloned());
    }
    collect_dehydrated_or_purged_index_paths(workspace_root, &mut known_item_paths);

    // 1. Root `smart.json` manifest check
    validate_root_manifest(workspace_root, &mut violations);

    // 2. Load any `segmentation/segmentation_keys*.json` & companion `.relations.json` on disk
    let seg_schemas = load_workspace_seg_schemas(workspace_root, &known_item_paths);

    // 3. Validate every item (grammar, depth, UUIDv4, metadata, sidecars, Zarr, NIfTI headers)
    let mut seg_niftis: Vec<&NormalizedItem> = Vec::new();
    for item in &rel_items {
        validate_single_item(item, &known_item_paths, &mut seg_niftis, &mut violations);
    }

    // 4. Validate `+1D` tensor dimensions & deterministic/probabilistic values for every `segmentation/**/*.nii.gz`
    validate_segmentation_masks(&seg_niftis, &seg_schemas, &mut violations);

    ComplianceReport::from_violations("SMART", rel_items.len(), violations, warnings)
}

fn collect_normalized_items(
    workspace_root: &Path,
    candidate_files: &[PathBuf],
) -> Vec<NormalizedItem> {
    let mut rel_items: Vec<NormalizedItem> = Vec::new();
    let mut seen_atomic_dirs: HashSet<String> = HashSet::new();
    let mut seen_files: HashSet<String> = HashSet::new();

    for path in candidate_files {
        let abs = if path.is_absolute() {
            path.clone()
        } else {
            workspace_root.join(path)
        };
        let Ok(rel) = abs.strip_prefix(workspace_root) else {
            continue;
        };
        let rel_str = normalize_rel(rel);
        if rel_str.is_empty()
            || rel_str == ".git-med"
            || rel_str.starts_with(".git-med/")
            || rel_str == ".git"
            || rel_str.starts_with(".git/")
        {
            continue;
        }

        if let Some(atomic_rel) = find_atomic_dir_prefix(&rel_str) {
            if seen_atomic_dirs.insert(atomic_rel.clone()) {
                rel_items.push(NormalizedItem {
                    abs_path: workspace_root.join(&atomic_rel),
                    rel_str: atomic_rel,
                    is_atomic_dir: true,
                });
            }
            continue;
        }
        if abs.is_dir()
            && is_atomic_lfs_dir_name(abs.file_name().and_then(|s| s.to_str()).unwrap_or(""))
        {
            if seen_atomic_dirs.insert(rel_str.clone()) {
                rel_items.push(NormalizedItem {
                    rel_str,
                    abs_path: abs,
                    is_atomic_dir: true,
                });
            }
            continue;
        }
        if abs.is_file() && seen_files.insert(rel_str.clone()) {
            rel_items.push(NormalizedItem {
                rel_str,
                abs_path: abs,
                is_atomic_dir: false,
            });
        }
    }

    rel_items.sort_by(|a, b| a.rel_str.cmp(&b.rel_str));
    rel_items
}

fn collect_dehydrated_or_purged_index_paths(
    workspace_root: &Path,
    known_paths: &mut HashSet<String>,
) {
    let layout = RepoLayout::worktree(workspace_root);
    let idx_path = layout.index_path();
    if !idx_path.is_file() {
        return;
    }
    let Ok(tree) = TreeNode::load_index(&idx_path) else {
        return;
    };
    for entry in tree.flatten() {
        if entry.kind.is_lfs() {
            let purged = entry.lfs_hash.is_some_and(|h| is_lfs_purged(&layout, &h));
            if !entry.materialized || purged {
                known_paths.insert(entry.path);
            }
        }
    }
}

fn validate_root_manifest(workspace_root: &Path, violations: &mut Vec<ComplianceViolation>) {
    let smart_json_path = workspace_root.join("smart.json");
    if !smart_json_path.is_file() {
        violations.push(
            ComplianceViolation::new(
                "SMART_MISSING_MANIFEST",
                "smart.json",
                "SMART §1/§2",
                "missing required root manifest 'smart.json'",
            )
            .with_hint(format!(
                "Create smart.json at repository root with {{\"smart_version\": \"{SMART_VERSION}\"}}"
            )),
        );
        return;
    }

    match fs::read(&smart_json_path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<SmartManifest>(&b).map_err(|e| e.to_string()))
    {
        Ok(m) => {
            if m.smart_version != SMART_VERSION {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_BAD_VERSION",
                        "smart.json",
                        "SMART §2",
                        format!(
                            "unsupported smart_version '{}' (expected '{SMART_VERSION}')",
                            m.smart_version
                        ),
                    )
                    .with_hint(format!(
                        "Set \"smart_version\": \"{SMART_VERSION}\" in smart.json"
                    )),
                );
            }
        }
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_MANIFEST",
                "smart.json",
                "SMART §2",
                format!("invalid smart.json: {e}"),
            ));
        }
    }
}

fn load_workspace_seg_schemas(
    workspace_root: &Path,
    known_item_paths: &HashSet<String>,
) -> LoadedSegSchemas {
    let mut loaded = LoadedSegSchemas {
        primary: None,
        scoped: BTreeMap::new(),
        scoped_relations: BTreeMap::new(),
        any_schema_file_present: false,
    };

    let seg_dir = workspace_root.join("segmentation");
    if let Ok(rd) = fs::read_dir(&seg_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            let Some(kind) = classify_segmentation_task_file(&fname) else {
                continue;
            };
            match kind {
                SegKeyFileKind::Primary => {
                    loaded.any_schema_file_present = true;
                    if let Ok(bytes) = fs::read(&path)
                        && let Ok(sk) = serde_json::from_slice::<SegmentationKeys>(&bytes)
                        && sk.validate().is_ok()
                    {
                        loaded.primary = Some(sk);
                    }
                }
                SegKeyFileKind::Scoped { short_id } => {
                    loaded.any_schema_file_present = true;
                    if let Ok(bytes) = fs::read(&path)
                        && let Ok(sk) = serde_json::from_slice::<SegmentationKeys>(&bytes)
                        && sk.validate().is_ok()
                    {
                        loaded.scoped.insert(short_id, sk);
                    }
                }
                SegKeyFileKind::ScopedRelations { short_id } => {
                    if let Ok(bytes) = fs::read(&path)
                        && let Ok(rel) = serde_json::from_slice::<ExplicitRelations>(&bytes)
                    {
                        loaded.scoped_relations.insert(short_id, rel);
                    }
                }
                SegKeyFileKind::PrimaryRelations | SegKeyFileKind::Resolution { .. } => {}
            }
        }
    }

    // Also detect already-indexed schema files during partial pathspec adds
    if !loaded.any_schema_file_present {
        for p in known_item_paths {
            if let Some(fname) = p.strip_prefix("segmentation/")
                && !fname.contains('/')
                && matches!(
                    classify_segmentation_task_file(fname),
                    Some(SegKeyFileKind::Primary | SegKeyFileKind::Scoped { .. })
                )
            {
                loaded.any_schema_file_present = true;
            }
        }
    }

    loaded
}

fn validate_single_item<'a>(
    item: &'a NormalizedItem,
    known_item_paths: &HashSet<String>,
    seg_niftis: &mut Vec<&'a NormalizedItem>,
    violations: &mut Vec<ComplianceViolation>,
) {
    let rel_str = &item.rel_str;
    let abs_path = &item.abs_path;
    let segs: Vec<&str> = rel_str.split('/').collect();
    let Some(&fname) = segs.last() else {
        return;
    };

    // Root-level files allowed: smart.json, _meta.json, _restricted_meta.json, README.md, LICENSE, .gitignore
    if segs.len() == 1 {
        if fname == "smart.json" {
            return;
        }
        if fname == "_meta.json" || fname == "_restricted_meta.json" {
            validate_dir_meta_file(rel_str, abs_path, violations);
            return;
        }
        if fname == "._meta.json" {
            violations.push(
                ComplianceViolation::new(
                    "SMART_HIDDEN_META",
                    rel_str,
                    "SMART §2",
                    "hidden '._meta.json' is forbidden; use visible '_meta.json'",
                )
                .with_hint("Rename '._meta.json' to '_meta.json'"),
            );
            return;
        }
        if matches!(fname, "README.md" | "LICENSE" | ".gitignore") {
            return;
        }
        violations.push(
            ComplianceViolation::new(
                "SMART_ROOT_FILE",
                rel_str,
                "SMART §1",
                format!("unexpected file '{fname}' at repository root (L0)"),
            )
            .with_hint(
                "Place datasets under {task}/{source}/{subject_uuid}/... or use a custom view",
            ),
        );
        return;
    }

    // Reject hidden `._meta.json` at any level
    if fname == "._meta.json" {
        violations.push(
            ComplianceViolation::new(
                "SMART_HIDDEN_META",
                rel_str,
                "SMART §2",
                "hidden '._meta.json' is forbidden; use visible '_meta.json'",
            )
            .with_hint("Rename to '_meta.json'"),
        );
        return;
    }

    // Validate L1 task segment
    let task = segs[0];
    if !is_valid_lower_seg(task) {
        violations.push(
            ComplianceViolation::new(
                "SMART_INVALID_TASK",
                rel_str,
                "SMART §1",
                format!("invalid L1 task folder '{task}': must match [a-z0-9][a-z0-9._-]*"),
            )
            .with_hint(
                "Use lowercase task names like 'data', 'segmentation', 'classification', 'report'",
            ),
        );
        return;
    }

    // L1 directory files (`{task}/_meta.json`, `{task}/_restricted_meta.json`, `segmentation/segmentation_keys*.json`)
    if segs.len() == 2 {
        if fname == "_meta.json" || fname == "_restricted_meta.json" {
            validate_dir_meta_file(rel_str, abs_path, violations);
            return;
        }
        if task == "segmentation"
            && let Some(kind) = classify_segmentation_task_file(fname)
        {
            validate_seg_task_file(rel_str, abs_path, kind, known_item_paths, violations);
            return;
        }
        violations.push(
            ComplianceViolation::new(
                "SMART_INVALID_L1_FILE",
                rel_str,
                "SMART §1",
                format!("unexpected file '{fname}' directly under task '{task}'"),
            )
            .with_hint("Place data files under {task}/{source}/{subject_uuid}/..."),
        );
        return;
    }

    // Validate L2 source segment
    let source = segs[1];
    if !is_valid_lower_seg(source) {
        violations.push(ComplianceViolation::new(
            "SMART_INVALID_SOURCE",
            rel_str,
            "SMART §1",
            format!("invalid L2 source folder '{source}': must match [a-z0-9][a-z0-9._-]*"),
        ));
        return;
    }

    // Check `_meta.json` / `_restricted_meta.json` at L2..L5 (validating L3 UUIDv4 & intermediate segments!)
    if fname == "_meta.json" || fname == "_restricted_meta.json" {
        if fname == "_restricted_meta.json" && is_under_data_open(rel_str) {
            violations.push(ComplianceViolation::new(
                "SMART_RESTRICTED_IN_OPEN",
                rel_str,
                "SMART §2",
                "'_restricted_meta.json' is forbidden inside 'data/open/'",
            ));
            return;
        }
        if segs.len() >= 4 {
            let l3 = segs[2];
            let is_global_branch = allows_global_assets(task, source) && !looks_like_any_uuid(l3);
            if is_global_branch {
                // Global `data/atlas/<non_uuid>/.../_meta.json` and `data/stimuli/<non_uuid>/.../_meta.json`
                // are exempt from the 6-level depth cap (L-02), but all intermediate segments must be valid!
                if !segs[2..segs.len() - 1].iter().all(|s| is_valid_segment(s)) {
                    violations.push(ComplianceViolation::new(
                        "SMART_INVALID_SEGMENT",
                        rel_str,
                        "SMART §1",
                        "directory metadata path contains invalid characters or whitespace",
                    ));
                    return;
                }
            } else {
                // Subject-scoped directory metadata: MUST have lowercase UUIDv4 at L3 and <= 6 segments (H-03)
                if !is_lowercase_uuid_v4(l3) {
                    violations.push(
                        ComplianceViolation::new(
                            "SMART_INVALID_SUBJECT_UUID",
                            rel_str,
                            "SMART §1",
                            format!("L3 subject '{l3}' must be a lowercase UUIDv4"),
                        )
                        .with_hint(
                            "Use lowercase UUIDv4 subject directories (only data/atlas and data/stimuli allow non-UUID global folders)",
                        ),
                    );
                    return;
                }
                if segs.len() > 6 {
                    violations.push(ComplianceViolation::new(
                        "SMART_DEPTH_EXCEEDED",
                        rel_str,
                        "SMART §1",
                        "directory metadata exceeds SMART 6-level depth cap",
                    ));
                    return;
                }
                if !segs[3..segs.len() - 1].iter().all(|s| is_valid_segment(s)) {
                    violations.push(ComplianceViolation::new(
                        "SMART_INVALID_SEGMENT",
                        rel_str,
                        "SMART §1",
                        "study/series segment contains invalid characters or whitespace",
                    ));
                    return;
                }
            }
        }
        validate_dir_meta_file(rel_str, abs_path, violations);
        return;
    }

    // Check L3 (subject_uuid or global asset under data/atlas | data/stimuli)
    let l3 = segs[2];
    let is_global_branch = allows_global_assets(task, source) && !looks_like_any_uuid(l3);
    if is_global_branch {
        if segs.len() < 4 {
            violations.push(ComplianceViolation::new(
                "SMART_GLOBAL_ASSET_PATH",
                rel_str,
                "SMART §1",
                format!(
                    "global assets under {task}/{source}/ must reside inside a non-UUID folder"
                ),
            ));
            return;
        }
        if !segs[2..].iter().all(|s| is_valid_segment(s)) {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_SEGMENT",
                rel_str,
                "SMART §1",
                "path contains invalid characters or whitespace",
            ));
            return;
        }
    } else {
        if !is_lowercase_uuid_v4(l3) {
            violations.push(
                ComplianceViolation::new(
                    "SMART_INVALID_SUBJECT_UUID",
                    rel_str,
                    "SMART §1",
                    format!(
                        "L3 subject '{l3}' must be a lowercase UUIDv4 (e.g. '550e8400-e29b-41d4-a716-446655440000')"
                    ),
                )
                .with_hint(
                    "Use lowercase UUIDv4 subject directories (only data/atlas and data/stimuli allow non-UUID global folders)",
                ),
            );
            return;
        }
        if segs.len() < 4 || segs.len() > 6 {
            violations.push(
                ComplianceViolation::new(
                    "SMART_DEPTH_EXCEEDED",
                    rel_str,
                    "SMART §1",
                    format!(
                        "path has {} segments (SMART requires 4..=6 segments for subject-scoped payloads)",
                        segs.len()
                    ),
                )
                .with_hint(
                    "Keep files at L3–L6 ({task}/{source}/{subject_uuid}[/{study}[/{series}]]/{instance})",
                ),
            );
            return;
        }
        if !segs[3..].iter().all(|s| is_valid_segment(s)) {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_SEGMENT",
                rel_str,
                "SMART §1",
                "study/series/instance segment contains invalid characters or whitespace",
            ));
            return;
        }
    }

    // Exact-filename sidecars (`.meta.json` & `.relations.json`)
    if let Some(target_rel) = rel_str.strip_suffix(".meta.json") {
        if !known_item_paths.contains(target_rel) {
            violations.push(
                ComplianceViolation::new(
                    "SMART_ORPHAN_SIDECAR",
                    rel_str,
                    "SMART §2",
                    format!("metadata sidecar target '{target_rel}' does not exist"),
                )
                .with_hint(
                    "Append '.meta.json' to the exact payload filename (including '.nii.gz' or '.ome.zarr')",
                ),
            );
        }
        validate_json_file(rel_str, abs_path, violations);
        return;
    }
    if let Some(target_rel) = rel_str.strip_suffix(".relations.json") {
        if !known_item_paths.contains(target_rel) {
            violations.push(ComplianceViolation::new(
                "SMART_ORPHAN_SIDECAR",
                rel_str,
                "SMART §2",
                format!("relations sidecar target '{target_rel}' does not exist"),
            ));
        }
        validate_relations_file(rel_str, abs_path, known_item_paths, violations);
        return;
    }

    // Atomic `*.ome.zarr/` / `*.zarr/` directory validation
    if item.is_atomic_dir {
        if !abs_path.join(".zgroup").is_file() && !abs_path.join("zarr.json").is_file() {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_ZARR",
                rel_str,
                "SMART §1/§4",
                "atomic Zarr directory is missing required '.zgroup' or 'zarr.json' root marker",
            ));
        }
        return;
    }

    // Volumetric format policy: `.nii.gz` only (no uncompressed `.nii`, no raw `.dcm` in SMART)
    if is_uncompressed_nifti(fname) {
        violations.push(
            ComplianceViolation::new(
                "SMART_UNCOMPRESSED_NIFTI",
                rel_str,
                "SMART §4",
                "uncompressed '.nii' files are not supported in SMART v0.1.0-rc; use '.nii.gz'",
            )
            .with_hint("Compress the volume to '.nii.gz' (or import via BIDS/BraTS/DICOM view)"),
        );
        return;
    }

    if is_dicom_file(fname) {
        violations.push(
            ComplianceViolation::new(
                "SMART_RAW_DICOM",
                rel_str,
                "SMART §4",
                "raw '.dcm' files are not valid volumetric instances in SMART v0.1.0-rc",
            )
            .with_hint(
                "Switch to the 'DICOM' view (`git-med view dicom`) to ingest DICOM into SMART NIfTI '.nii.gz' + lossless metadata",
            ),
        );
        return;
    }

    if is_nifti_gz(fname) {
        let header_ok =
            validate_nifti_gz_file(rel_str, abs_path, is_under_data_open(rel_str), violations);
        if header_ok && task == "segmentation" {
            seg_niftis.push(item);
        }
    }
}

fn validate_segmentation_masks(
    seg_niftis: &[&NormalizedItem],
    schemas: &LoadedSegSchemas,
    violations: &mut Vec<ComplianceViolation>,
) {
    if seg_niftis.is_empty() {
        return;
    }

    if !schemas.any_schema_file_present {
        violations.push(
            ComplianceViolation::new(
                "SMART_MISSING_SEG_KEYS",
                "segmentation/segmentation_keys.json",
                "SMART §5",
                "segmentation NIfTI masks exist under 'segmentation/' without any 'segmentation_keys*.json' schema",
            )
            .with_hint("Add segmentation/segmentation_keys.json defining 'type' and 'value' classes"),
        );
        return;
    }

    for item in seg_niftis {
        // Resolve governing schema: scoped `.relations.json` match first, else primary `segmentation_keys.json`
        let mut matched_scoped: Vec<(&String, &SegmentationKeys)> = Vec::new();
        for (sid, sk) in &schemas.scoped {
            if let Some(rel) = schemas.scoped_relations.get(sid) {
                let src = format!("segmentation/segmentation_keys_{sid}.json");
                if explicit_relations_matches_path(rel, &src, &item.rel_str).unwrap_or(false) {
                    matched_scoped.push((sid, sk));
                }
            }
        }

        let governing: Option<&SegmentationKeys> = if matched_scoped.len() == 1 {
            Some(matched_scoped[0].1)
        } else if matched_scoped.len() > 1 {
            let ids: Vec<&str> = matched_scoped.iter().map(|(id, _)| id.as_str()).collect();
            violations.push(ComplianceViolation::new(
                "SMART_AMBIGUOUS_SEG_SCHEMA",
                &item.rel_str,
                "SMART §5",
                format!(
                    "segmentation mask matches multiple scoped segmentation_keys schemas: {}",
                    ids.join(", ")
                ),
            ));
            continue;
        } else if let Some(ref primary) = schemas.primary {
            Some(primary)
        } else if !schemas.scoped.is_empty() {
            violations.push(
                ComplianceViolation::new(
                    "SMART_UNBOUND_SEG_MASK",
                    &item.rel_str,
                    "SMART §5",
                    "segmentation mask is not bound to any scoped segmentation_keys_<short_id>.json.relations.json and no primary segmentation_keys.json exists",
                )
                .with_hint("Add this mask to the appropriate segmentation_keys_<short_id>.json.relations.json"),
            );
            continue;
        } else {
            // A schema file exists on disk but failed its own JSON/schema validation (already reported)
            continue;
        };

        let Some(sk) = governing else {
            continue;
        };

        let vol = match NiftiVolume::read_from_path(&item.abs_path) {
            Ok(v) => v,
            Err(e) => {
                violations.push(ComplianceViolation::new(
                    "SMART_CORRUPT_NIFTI",
                    &item.rel_str,
                    "SMART §4/§5",
                    format!("failed to decode segmentation NIfTI volume: {e}"),
                ));
                continue;
            }
        };

        let base_ndim = if vol.dims.len() == 5 { 4 } else { 3 };
        if let Err(msg) = sk.validate_tensor_dims(&vol.dims, base_ndim) {
            violations.push(
                ComplianceViolation::new(
                    "SMART_SEG_TENSOR_DIMS",
                    &item.rel_str,
                    "SMART §5",
                    msg,
                )
                .with_hint(
                    "Single-layer deterministic masks keep native 3D/4D shape; multi-layer deterministic and probabilistic masks add +1D on axis=-1",
                ),
            );
            continue;
        }

        let vals = vol.to_f64_voxels(true);
        match sk.seg_type {
            SegmentationType::Deterministic => {
                let bad = vals.iter().find(|&&v| {
                    !v.is_finite()
                        || (v - v.round()).abs() > 1e-4
                        || (v < 0.0 && Some(v.round() as i64) != sk.ignore)
                });
                if let Some(&v) = bad {
                    violations.push(ComplianceViolation::new(
                        "SMART_SEG_INVALID_VALUES",
                        &item.rel_str,
                        "SMART §5",
                        format!(
                            "deterministic segmentation mask contains invalid non-integer/negative voxel value {v}"
                        ),
                    ));
                }
            }
            SegmentationType::Probabilistic => {
                let bad = vals
                    .iter()
                    .find(|&&v| !v.is_finite() || !(0.0..=1.0).contains(&v));
                if let Some(&v) = bad {
                    violations.push(ComplianceViolation::new(
                        "SMART_SEG_INVALID_PROBABILITY",
                        &item.rel_str,
                        "SMART §5",
                        format!(
                            "probabilistic segmentation mask contains invalid probability value {v} (must be finite in [0.0, 1.0])"
                        ),
                    ));
                }
            }
        }
    }
}

fn normalize_rel(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn find_atomic_dir_prefix(rel_str: &str) -> Option<String> {
    let segs: Vec<&str> = rel_str.split('/').collect();
    for (idx, seg) in segs.iter().enumerate() {
        if is_atomic_lfs_dir_name(seg) && idx + 1 < segs.len() {
            return Some(segs[..=idx].join("/"));
        }
    }
    None
}

fn validate_json_file(rel_str: &str, abs_path: &Path, violations: &mut Vec<ComplianceViolation>) {
    match fs::read(abs_path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).map_err(|e| e.to_string()))
    {
        Ok(serde_json::Value::Object(_)) => {}
        Ok(_) => violations.push(ComplianceViolation::new(
            "SMART_JSON_NOT_OBJECT",
            rel_str,
            "SMART §2",
            "metadata JSON file must be a JSON object",
        )),
        Err(e) => violations.push(ComplianceViolation::new(
            "SMART_INVALID_JSON",
            rel_str,
            "SMART §2",
            format!("invalid JSON: {e}"),
        )),
    }
}

fn validate_dir_meta_file(
    rel_str: &str,
    abs_path: &Path,
    violations: &mut Vec<ComplianceViolation>,
) {
    let bytes = match fs::read(abs_path) {
        Ok(b) => b,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_IO_ERROR",
                rel_str,
                "SMART §2",
                e.to_string(),
            ));
            return;
        }
    };
    let val: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_JSON",
                rel_str,
                "SMART §2",
                format!("invalid JSON: {e}"),
            ));
            return;
        }
    };
    let Some(obj) = val.as_object() else {
        violations.push(ComplianceViolation::new(
            "SMART_JSON_NOT_OBJECT",
            rel_str,
            "SMART §2",
            "_meta.json must be a JSON object",
        ));
        return;
    };
    for key in ["target_sources", "exclude_sources"] {
        if let Some(arr_val) = obj.get(key) {
            let Some(arr) = arr_val.as_array() else {
                violations.push(ComplianceViolation::new(
                    "SMART_INVALID_SOURCE_FILTER",
                    rel_str,
                    "SMART §3",
                    format!("'{key}' must be an array of source patterns"),
                ));
                continue;
            };
            for item in arr {
                match item.as_str() {
                    Some(s) => {
                        if let Err(e) = SourcePattern::parse(s) {
                            violations.push(ComplianceViolation::new(
                                "SMART_INVALID_SOURCE_FILTER",
                                rel_str,
                                "SMART §3",
                                e,
                            ));
                        }
                    }
                    None => violations.push(ComplianceViolation::new(
                        "SMART_INVALID_SOURCE_FILTER",
                        rel_str,
                        "SMART §3",
                        format!("'{key}' entries must be strings"),
                    )),
                }
            }
        }
    }
}

fn validate_relations_file(
    rel_str: &str,
    abs_path: &Path,
    known_item_paths: &HashSet<String>,
    violations: &mut Vec<ComplianceViolation>,
) {
    let bytes = match fs::read(abs_path) {
        Ok(b) => b,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_IO_ERROR",
                rel_str,
                "SMART §3",
                e.to_string(),
            ));
            return;
        }
    };
    let rel: ExplicitRelations = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_RELATIONS",
                rel_str,
                "SMART §3",
                format!("invalid .relations.json: {e}"),
            ));
            return;
        }
    };
    for pat in rel
        .targets
        .iter()
        .chain(rel.include.iter())
        .chain(rel.exclude.iter())
        .chain(rel.target_sources.iter().flatten())
        .chain(rel.exclude_sources.iter().flatten())
    {
        if let Err(e) = SourcePattern::parse(pat) {
            violations.push(ComplianceViolation::new(
                "SMART_INVALID_RELATIONS",
                rel_str,
                "SMART §3",
                e,
            ));
        }
    }

    // Verify explicit exact-file target entries actually match at least one known workspace/indexed path
    for target in &rel.targets {
        if let Ok(pat) = SourcePattern::parse(target) {
            let matched = known_item_paths.iter().any(|p| pat.matches_path(p));
            if !matched {
                violations.push(ComplianceViolation::new(
                    "SMART_ORPHAN_RELATION_TARGET",
                    rel_str,
                    "SMART §3",
                    format!("relations target '{target}' does not match any existing asset"),
                ));
            }
        }
    }
}

fn validate_seg_task_file(
    rel_str: &str,
    abs_path: &Path,
    kind: SegKeyFileKind,
    known_item_paths: &HashSet<String>,
    violations: &mut Vec<ComplianceViolation>,
) {
    match kind {
        SegKeyFileKind::Primary | SegKeyFileKind::Scoped { .. } => {
            let is_scoped = matches!(kind, SegKeyFileKind::Scoped { .. });
            let bytes = match fs::read(abs_path) {
                Ok(b) => b,
                Err(e) => {
                    violations.push(ComplianceViolation::new(
                        "SMART_IO_ERROR",
                        rel_str,
                        "SMART §5",
                        e.to_string(),
                    ));
                    return;
                }
            };
            match serde_json::from_slice::<SegmentationKeys>(&bytes) {
                Ok(sk) => {
                    if let Err(errs) = sk.validate() {
                        for err in errs {
                            violations.push(ComplianceViolation::new(
                                "SMART_INVALID_SEG_KEYS",
                                rel_str,
                                "SMART §5",
                                err,
                            ));
                        }
                    }
                    if is_scoped {
                        match sk.provenance.as_deref() {
                            Some(p) if is_valid_provenance(p) => {}
                            Some(bad) => violations.push(
                                ComplianceViolation::new(
                                    "SMART_SEG_INVALID_PROVENANCE",
                                    rel_str,
                                    "SMART §5/§6",
                                    format!(
                                        "scoped segmentation_keys provenance '{bad}' must match 'repo_spec@branch#commit'"
                                    ),
                                )
                                .with_hint("Set \"provenance\": \"<repo_spec>@<branch>#<commit>\""),
                            ),
                            None => violations.push(
                                ComplianceViolation::new(
                                    "SMART_SEG_MISSING_PROVENANCE",
                                    rel_str,
                                    "SMART §5/§6",
                                    "scoped segmentation_keys_<short_id>.json requires non-empty 'provenance' formatted as 'repo_spec@branch#commit'",
                                )
                                .with_hint("Set \"provenance\": \"<repo_spec>@<branch>#<commit>\""),
                            ),
                        }
                    }
                }
                Err(e) => violations.push(ComplianceViolation::new(
                    "SMART_INVALID_SEG_KEYS",
                    rel_str,
                    "SMART §5",
                    format!("invalid segmentation_keys JSON: {e}"),
                )),
            }
        }
        SegKeyFileKind::PrimaryRelations => {
            if !known_item_paths.contains("segmentation/segmentation_keys.json") {
                violations.push(ComplianceViolation::new(
                    "SMART_ORPHAN_SIDECAR",
                    rel_str,
                    "SMART §2/§5",
                    "segmentation_keys.json.relations.json target 'segmentation/segmentation_keys.json' does not exist",
                ));
            }
            validate_relations_file(rel_str, abs_path, known_item_paths, violations);
        }
        SegKeyFileKind::ScopedRelations { short_id } => {
            let expected_key = format!("segmentation/segmentation_keys_{short_id}.json");
            if !known_item_paths.contains(&expected_key) {
                violations.push(ComplianceViolation::new(
                    "SMART_ORPHAN_SIDECAR",
                    rel_str,
                    "SMART §2/§5",
                    format!("scoped relations target '{expected_key}' does not exist"),
                ));
            }
            validate_relations_file(rel_str, abs_path, known_item_paths, violations);
        }
        SegKeyFileKind::Resolution { short_id } => {
            let expected_key = format!("segmentation/segmentation_keys_{short_id}.json");
            if !known_item_paths.contains(&expected_key) {
                violations.push(ComplianceViolation::new(
                    "SMART_ORPHAN_SIDECAR",
                    rel_str,
                    "SMART §6",
                    format!("resolution target '{expected_key}' does not exist"),
                ));
            }
            let bytes = match fs::read(abs_path) {
                Ok(b) => b,
                Err(e) => {
                    violations.push(ComplianceViolation::new(
                        "SMART_IO_ERROR",
                        rel_str,
                        "SMART §6",
                        e.to_string(),
                    ));
                    return;
                }
            };
            if let Err(e) =
                serde_json::from_slice::<crate::smart::segmentation::SegmentationResolution>(&bytes)
            {
                violations.push(ComplianceViolation::new(
                    "SMART_INVALID_RESOLUTION",
                    rel_str,
                    "SMART §6",
                    format!(
                        "invalid .resolution.json (expected flat {{\"old_key\": \"new_key\"}} map): {e}"
                    ),
                ));
            }
        }
    }
}

/// Stream-read only the first 540 bytes of a `.nii.gz` to validate NIfTI-1/NIfTI-2 magic
/// and verify PHI header scrubbing (`db_name` at `14..32`, `descrip` at `148..228`, `aux_file` at `228..252`)
/// for files under `data/open/`. Returns `true` if the NIfTI header itself is structurally valid.
fn validate_nifti_gz_file(
    rel_str: &str,
    abs_path: &Path,
    in_data_open: bool,
    violations: &mut Vec<ComplianceViolation>,
) -> bool {
    let file = match File::open(abs_path) {
        Ok(f) => f,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_IO_ERROR",
                rel_str,
                "SMART §4",
                e.to_string(),
            ));
            return false;
        }
    };
    let mut dec = MultiGzDecoder::new(file);
    let mut hdr = vec![0u8; 540];
    let mut read_total = 0usize;
    while read_total < hdr.len() {
        match dec.read(&mut hdr[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) => {
                violations.push(ComplianceViolation::new(
                    "SMART_CORRUPT_NIFTI",
                    rel_str,
                    "SMART §4",
                    format!("corrupt gzip stream in .nii.gz: {e}"),
                ));
                return false;
            }
        }
    }
    if read_total < 348 {
        violations.push(ComplianceViolation::new(
            "SMART_CORRUPT_NIFTI",
            rel_str,
            "SMART §4",
            format!("truncated NIfTI header ({read_total} bytes < 348)"),
        ));
        return false;
    }

    let b4 = [hdr[0], hdr[1], hdr[2], hdr[3]];
    let sz_le = i32::from_le_bytes(b4);
    let sz_be = i32::from_be_bytes(b4);
    if sz_le == 348 || sz_be == 348 {
        if &hdr[344..348] != b"n+1\0" && &hdr[344..348] != b"ni1\0" {
            violations.push(ComplianceViolation::new(
                "SMART_CORRUPT_NIFTI",
                rel_str,
                "SMART §4",
                "invalid NIfTI-1 magic bytes",
            ));
            return false;
        }
        if in_data_open {
            // Official nifti1.h offsets: db_name[18] = 14..32, descrip[80] = 148..228, aux_file[24] = 228..252
            let db_name_dirty = hdr[14..32].iter().any(|&b| b != 0);
            let descrip_dirty = hdr[148..228].iter().any(|&b| b != 0);
            let aux_dirty = hdr[228..252].iter().any(|&b| b != 0);
            if db_name_dirty || descrip_dirty || aux_dirty {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_OPEN_NIFTI_PHI",
                        rel_str,
                        "SMART §4",
                        "NIfTI-1 file under 'data/open/' has unscrubbed free-text header fields (descrip/aux_file/db_name)",
                    )
                    .with_hint(
                        "Zero NIfTI descrip, aux_file, and db_name bytes before publishing to data/open/",
                    ),
                );
            }
        }
        true
    } else if (sz_le == 540 || sz_be == 540) && read_total >= 540 {
        if &hdr[4..8] != b"n+2\0" && &hdr[4..8] != b"ni2\0" {
            violations.push(ComplianceViolation::new(
                "SMART_CORRUPT_NIFTI",
                rel_str,
                "SMART §4",
                "invalid NIfTI-2 magic bytes",
            ));
            return false;
        }
        if in_data_open {
            let descrip_dirty = hdr[240..320].iter().any(|&b| b != 0);
            let aux_dirty = hdr[320..344].iter().any(|&b| b != 0);
            if descrip_dirty || aux_dirty {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_OPEN_NIFTI_PHI",
                        rel_str,
                        "SMART §4",
                        "NIfTI-2 file under 'data/open/' has unscrubbed free-text header fields (descrip/aux_file)",
                    )
                    .with_hint(
                        "Zero NIfTI descrip and aux_file bytes before publishing to data/open/",
                    ),
                );
            }
        }
        true
    } else {
        violations.push(ComplianceViolation::new(
            "SMART_CORRUPT_NIFTI",
            rel_str,
            "SMART §4",
            format!("unrecognized NIfTI sizeof_hdr ({sz_le}/{sz_be})"),
        ));
        false
    }
}
