use flate2::read::MultiGzDecoder;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::smart::meta::is_under_data_open;
use crate::smart::relations::{ExplicitRelations, SourcePattern};
use crate::smart::schema::{
    allows_global_assets, classify_segmentation_task_file, is_dicom_file, is_lowercase_uuid_v4,
    is_nifti_gz, is_uncompressed_nifti, is_valid_lower_seg, is_valid_segment, looks_like_any_uuid,
    SegKeyFileKind, SmartManifest, SMART_VERSION,
};
use crate::smart::segmentation::SegmentationKeys;
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::lfs_tree::is_atomic_lfs_dir_name;

/// Validate a working-tree SMART v0.1.0-rc repository cleanly without mutating any files.
/// Checks every normative rule in SMART v0.1.0-rc and returns ALL violations at once.
pub fn validate_smart_workspace(
    workspace_root: &Path,
    candidate_files: &[PathBuf],
) -> ComplianceReport {
    let mut violations = Vec::new();
    let warnings = Vec::new();

    // Normalize relative paths & collapse atomic `*.ome.zarr/` / `*.zarr/` directories
    let mut rel_items: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut seen_atomic_dirs: HashSet<String> = HashSet::new();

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

        // Collapse anything inside an atomic `*.zarr/` directory to the atomic dir itself
        if let Some(atomic_rel) = find_atomic_dir_prefix(&rel_str) {
            if seen_atomic_dirs.insert(atomic_rel.clone()) {
                rel_items.push((atomic_rel.clone(), workspace_root.join(&atomic_rel), true));
            }
            continue;
        }
        if abs.is_dir() && is_atomic_lfs_dir_name(abs.file_name().and_then(|s| s.to_str()).unwrap_or("")) {
            if seen_atomic_dirs.insert(rel_str.clone()) {
                rel_items.push((rel_str, abs, true));
            }
            continue;
        }
        if abs.is_file() {
            rel_items.push((rel_str, abs, false));
        }
    }

    rel_items.sort_by(|a, b| a.0.cmp(&b.0));
    let all_item_paths: HashSet<String> = rel_items.iter().map(|(r, _, _)| r.clone()).collect();

    // 1. Root `smart.json` check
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
    } else {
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
                        .with_hint(format!("Set \"smart_version\": \"{SMART_VERSION}\" in smart.json")),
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

    // 2. Validate every item (file or atomic zarr dir)
    for (rel_str, abs_path, is_atomic_dir) in &rel_items {
        let segs: Vec<&str> = rel_str.split('/').collect();
        let fname = *segs.last().unwrap();

        // Root-level files allowed: smart.json, _meta.json, _restricted_meta.json, README.md, LICENSE
        if segs.len() == 1 {
            if fname == "smart.json" {
                continue;
            }
            if fname == "_meta.json" || fname == "_restricted_meta.json" {
                validate_dir_meta_file(rel_str, abs_path, &mut violations);
                continue;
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
                continue;
            }
            if matches!(fname, "README.md" | "LICENSE" | ".gitignore") {
                continue;
            }
            violations.push(
                ComplianceViolation::new(
                    "SMART_ROOT_FILE",
                    rel_str,
                    "SMART §1",
                    format!("unexpected file '{fname}' at repository root (L0)"),
                )
                .with_hint("Place datasets under {task}/{source}/{subject_uuid}/... or use a custom view"),
            );
            continue;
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
            continue;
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
                .with_hint("Use lowercase task names like 'data', 'segmentation', 'classification', 'report'"),
            );
            continue;
        }

        // L1 directory files (`{task}/_meta.json`, `{task}/_restricted_meta.json`, `segmentation/segmentation_keys*.json`)
        if segs.len() == 2 {
            if fname == "_meta.json" || fname == "_restricted_meta.json" {
                validate_dir_meta_file(rel_str, abs_path, &mut violations);
                continue;
            }
            if task == "segmentation" {
                if let Some(kind) = classify_segmentation_task_file(fname) {
                    validate_seg_task_file(rel_str, abs_path, kind, &mut violations);
                    continue;
                }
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
            continue;
        }

        // Validate L2 source segment
        let source = segs[1];
        if !is_valid_lower_seg(source) {
            violations.push(
                ComplianceViolation::new(
                    "SMART_INVALID_SOURCE",
                    rel_str,
                    "SMART §1",
                    format!("invalid L2 source folder '{source}': must match [a-z0-9][a-z0-9._-]*"),
                ),
            );
            continue;
        }

        // Check `_meta.json` / `_restricted_meta.json` at L2..L5
        if fname == "_meta.json" || fname == "_restricted_meta.json" {
            if segs.len() > 6 {
                violations.push(ComplianceViolation::new(
                    "SMART_DEPTH_EXCEEDED",
                    rel_str,
                    "SMART §1",
                    "directory metadata exceeds SMART 6-level depth cap",
                ));
                continue;
            }
            if fname == "_restricted_meta.json" && is_under_data_open(rel_str) {
                violations.push(ComplianceViolation::new(
                    "SMART_RESTRICTED_IN_OPEN",
                    rel_str,
                    "SMART §2",
                    "'_restricted_meta.json' is forbidden inside 'data/open/'",
                ));
                continue;
            }
            validate_dir_meta_file(rel_str, abs_path, &mut violations);
            continue;
        }

        // Check L3 (subject_uuid or global asset under data/atlas | data/stimuli)
        let l3 = segs[2];
        let is_global_branch = allows_global_assets(task, source) && !looks_like_any_uuid(l3);
        if is_global_branch {
            // Global asset under data/atlas/<non_uuid>/... or data/stimuli/<non_uuid>/...
            if segs.len() < 4 {
                violations.push(ComplianceViolation::new(
                    "SMART_GLOBAL_ASSET_PATH",
                    rel_str,
                    "SMART §1",
                    format!("global assets under {task}/{source}/ must reside inside a non-UUID folder"),
                ));
                continue;
            }
            if !segs[2..].iter().all(|s| is_valid_segment(s)) {
                violations.push(ComplianceViolation::new(
                    "SMART_INVALID_SEGMENT",
                    rel_str,
                    "SMART §1",
                    "path contains invalid characters or whitespace",
                ));
                continue;
            }
        } else {
            // Subject-scoped path: L3 MUST be lowercase UUIDv4
            if !is_lowercase_uuid_v4(l3) {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_INVALID_SUBJECT_UUID",
                        rel_str,
                        "SMART §1",
                        format!("L3 subject '{l3}' must be a lowercase UUIDv4 (e.g. '550e8400-e29b-41d4-a716-446655440000')"),
                    )
                    .with_hint("Use lowercase UUIDv4 subject directories (only data/atlas and data/stimuli allow non-UUID global folders)"),
                );
                continue;
            }
            // Depth check: L3 file (4 segs), L4 file (5 segs), L5/L6 file (6 segs)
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
                    .with_hint("Keep files at L3–L6 ({task}/{source}/{subject_uuid}[/{study}[/{series}]]/{instance})"),
                );
                continue;
            }
            if !segs[3..].iter().all(|s| is_valid_segment(s)) {
                violations.push(ComplianceViolation::new(
                    "SMART_INVALID_SEGMENT",
                    rel_str,
                    "SMART §1",
                    "study/series/instance segment contains invalid characters or whitespace",
                ));
                continue;
            }
        }

        // Exact-filename sidecars (`.meta.json` & `.relations.json`)
        if let Some(target_rel) = rel_str.strip_suffix(".meta.json") {
            if !all_item_paths.contains(target_rel) {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_ORPHAN_SIDECAR",
                        rel_str,
                        "SMART §2",
                        format!("metadata sidecar target '{target_rel}' does not exist"),
                    )
                    .with_hint("Append '.meta.json' to the exact payload filename (including '.nii.gz' or '.ome.zarr')"),
                );
            }
            validate_json_file(rel_str, abs_path, &mut violations);
            continue;
        }
        if let Some(target_rel) = rel_str.strip_suffix(".relations.json") {
            if !all_item_paths.contains(target_rel) {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_ORPHAN_SIDECAR",
                        rel_str,
                        "SMART §2",
                        format!("relations sidecar target '{target_rel}' does not exist"),
                    ),
                );
            }
            validate_relations_file(rel_str, abs_path, &mut violations);
            continue;
        }

        // Atomic `*.ome.zarr/` / `*.zarr/` directory validation
        if *is_atomic_dir {
            if !abs_path.join(".zgroup").is_file() && !abs_path.join("zarr.json").is_file() {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_INVALID_ZARR",
                        rel_str,
                        "SMART §1/§4",
                        "atomic Zarr directory is missing required '.zgroup' or 'zarr.json' root marker",
                    ),
                );
            }
            continue;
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
            continue;
        }

        if is_dicom_file(fname) {
            violations.push(
                ComplianceViolation::new(
                    "SMART_RAW_DICOM",
                    rel_str,
                    "SMART §4",
                    "raw '.dcm' files are not valid volumetric instances in SMART v0.1.0-rc",
                )
                .with_hint("Switch to the 'DICOM' view (`git-med view dicom`) to ingest DICOM into SMART NIfTI '.nii.gz' + lossless metadata"),
            );
            continue;
        }

        if is_nifti_gz(fname) {
            validate_nifti_gz_file(rel_str, abs_path, is_under_data_open(rel_str), &mut violations);
        }
    }

    ComplianceReport::from_violations("SMART", rel_items.len(), violations, warnings)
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

fn validate_dir_meta_file(rel_str: &str, abs_path: &Path, violations: &mut Vec<ComplianceViolation>) {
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
}

fn validate_seg_task_file(
    rel_str: &str,
    abs_path: &Path,
    kind: SegKeyFileKind,
    violations: &mut Vec<ComplianceViolation>,
) {
    match kind {
        SegKeyFileKind::Primary | SegKeyFileKind::Scoped { .. } => {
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
                }
                Err(e) => violations.push(ComplianceViolation::new(
                    "SMART_INVALID_SEG_KEYS",
                    rel_str,
                    "SMART §5",
                    format!("invalid segmentation_keys JSON: {e}"),
                )),
            }
        }
        SegKeyFileKind::PrimaryRelations | SegKeyFileKind::ScopedRelations { .. } => {
            validate_relations_file(rel_str, abs_path, violations);
        }
        SegKeyFileKind::Resolution { .. } => {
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
                    format!("invalid .resolution.json (expected flat {{\"old_key\": \"new_key\"}} map): {e}"),
                ));
            }
        }
    }
}

/// Stream-read only the first 540 bytes of a `.nii.gz` to validate NIfTI-1/NIfTI-2 magic
/// and verify PHI header scrubbing (`descrip`, `aux_file`, `db_name`) for files under `data/open/`.
fn validate_nifti_gz_file(
    rel_str: &str,
    abs_path: &Path,
    in_data_open: bool,
    violations: &mut Vec<ComplianceViolation>,
) {
    let file = match File::open(abs_path) {
        Ok(f) => f,
        Err(e) => {
            violations.push(ComplianceViolation::new(
                "SMART_IO_ERROR",
                rel_str,
                "SMART §4",
                e.to_string(),
            ));
            return;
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
                return;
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
        return;
    }

    let sz_le = i32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let sz_be = i32::from_be_bytes(hdr[0..4].try_into().unwrap());
    if sz_le == 348 || sz_be == 348 {
        if &hdr[344..348] != b"n+1\0" && &hdr[344..348] != b"ni1\0" {
            violations.push(ComplianceViolation::new(
                "SMART_CORRUPT_NIFTI",
                rel_str,
                "SMART §4",
                "invalid NIfTI-1 magic bytes",
            ));
            return;
        }
        if in_data_open {
            let db_name_dirty = hdr[148..166].iter().any(|&b| b != 0);
            let descrip_dirty = hdr[148..228].iter().any(|&b| b != 0);
            let aux_dirty = hdr[228..252].iter().any(|&b| b != 0);
            let legacy_db_dirty = hdr[18..36].iter().any(|&b| b != 0);
            if legacy_db_dirty || db_name_dirty || descrip_dirty || aux_dirty {
                violations.push(
                    ComplianceViolation::new(
                        "SMART_OPEN_NIFTI_PHI",
                        rel_str,
                        "SMART §4",
                        "NIfTI-1 file under 'data/open/' has unscrubbed free-text header fields (descrip/aux_file/db_name)",
                    )
                    .with_hint("Zero NIfTI descrip, aux_file, and db_name bytes before publishing to data/open/"),
                );
            }
        }
    } else if (sz_le == 540 || sz_be == 540) && read_total >= 540 {
        if &hdr[4..8] != b"n+2\0" && &hdr[4..8] != b"ni2\0" {
            violations.push(ComplianceViolation::new(
                "SMART_CORRUPT_NIFTI",
                rel_str,
                "SMART §4",
                "invalid NIfTI-2 magic bytes",
            ));
            return;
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
                    .with_hint("Zero NIfTI descrip and aux_file bytes before publishing to data/open/"),
                );
            }
        }
    } else {
        violations.push(ComplianceViolation::new(
            "SMART_CORRUPT_NIFTI",
            rel_str,
            "SMART §4",
            format!("unrecognized NIfTI sizeof_hdr ({sz_le}/{sz_be})"),
        ));
    }
}
