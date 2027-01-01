use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::{Builder as TempBuilder, TempDir};

use crate::codecs::dicom::{
    ParsedDicomSlice, read_dicom_slice, split_dicom_metadata_by_level, validate_dicom_file,
};
use crate::codecs::dicom_nifti::{dicom_series_to_nifti, nifti_to_dicom_series};
use crate::smart::meta::{is_under_data_open, read_json_from_tree, resolve_effective_meta_on_disk};
use crate::smart::schema::{
    SmartManifest, is_nifti_gz, parse_payload_coordinates, subject_label_to_uuid_v4,
};
use crate::smart::uid::DicomUidProvenance;
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::RepoLayout;
use crate::storage::commit::{find_introducing_commit, load_tree_from_commit};
use crate::storage::hash::{LfsHash, ObjectHash};
use crate::storage::tree::TreeNode;
use crate::views::bids::BidsStandard;
use crate::views::brats::BratsStandard;
use crate::views::projection::project_dicom_tree;
use crate::views::traits::{
    ConversionReport, ConvertContext, InternalStandard, InternalViewStandard, ProjectedEntry,
    Standard, StandardId, collect_workspace_files,
};

const OPEN_DEID_DEFAULT_SALT: &[u8] = b"smart:data/open:deid";

pub struct DicomStandard;

impl Standard for DicomStandard {
    fn id(&self) -> StandardId {
        StandardId::Internal(InternalStandard::Dicom)
    }

    fn name(&self) -> &str {
        "DICOM"
    }

    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String> {
        let mut violations = Vec::new();
        let mut dcm_count = 0usize;
        let mut series_sops: HashMap<String, HashSet<String>> = HashMap::new();
        let mut dir_series: HashMap<PathBuf, HashSet<String>> = HashMap::new();

        for path in candidate_files {
            let abs = if path.is_absolute() {
                path.clone()
            } else {
                workspace_root.join(path)
            };
            let rel = abs.strip_prefix(workspace_root).unwrap_or(&abs);
            let rel_s = rel.to_string_lossy();
            if rel_s.starts_with(".git-med") || rel_s.starts_with(".git") {
                continue;
            }
            if abs.is_dir() {
                violations.push(ComplianceViolation::new(
                    "DICOM_UNEXPECTED_DIR",
                    rel,
                    "DICOM",
                    "atomic Zarr directories are not valid in DICOM view",
                ));
                continue;
            }
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(fname, "README.md" | "LICENSE" | ".gitignore")
                || fname.ends_with(".meta.json")
            {
                continue;
            }
            if !fname.to_ascii_lowercase().ends_with(".dcm") {
                violations.push(
                    ComplianceViolation::new(
                        "DICOM_NON_DCM_FILE",
                        rel,
                        "DICOM Part 10",
                        format!("unexpected non-DICOM file '{fname}' in DICOM view"),
                    )
                    .with_hint(
                        "Use valid Part 10 '.dcm' files or switch to SMART/BIDS/BraTS or a custom view",
                    ),
                );
                continue;
            }
            dcm_count += 1;
            match validate_dicom_file(&abs) {
                Ok(obj) => {
                    use dicom_dictionary_std::tags;
                    let series_uid = obj
                        .element(tags::SERIES_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    let sop_uid = obj
                        .element(tags::SOP_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    if !series_uid.is_empty() && !sop_uid.is_empty() {
                        if !series_sops
                            .entry(series_uid.clone())
                            .or_default()
                            .insert(sop_uid.clone())
                        {
                            violations.push(ComplianceViolation::new(
                                "DICOM_DUPLICATE_SOP_UID",
                                rel,
                                "DICOM PS3.5",
                                format!(
                                    "duplicate SOPInstanceUID '{sop_uid}' inside series '{series_uid}'"
                                ),
                            ));
                        }
                        if let Some(parent) = rel.parent() {
                            let set = dir_series.entry(parent.to_path_buf()).or_default();
                            set.insert(series_uid.clone());
                            if set.len() > 1 {
                                violations.push(ComplianceViolation::new(
                                    "DICOM_MIXED_SERIES_DIR",
                                    rel,
                                    "DICOM Hierarchy",
                                    format!(
                                        "directory '{}' mixes multiple SeriesInstanceUIDs",
                                        parent.display()
                                    ),
                                ));
                            }
                        }
                    }
                }
                Err(reason) => {
                    violations.push(ComplianceViolation::new(
                        "DICOM_INVALID_PART10",
                        rel,
                        "DICOM Part 10",
                        reason,
                    ));
                }
            }
        }

        if dcm_count == 0 && violations.is_empty() {
            violations.push(ComplianceViolation::new(
                "DICOM_EMPTY_DATASET",
                ".",
                "DICOM",
                "no valid '.dcm' files found to stage in DICOM view",
            ));
        }

        Ok(ComplianceReport::from_violations(
            "DICOM",
            candidate_files.len(),
            violations,
            Vec::new(),
        ))
    }

    /// DICOM -> SMART:
    /// - Groups Part 10 slices by `(PatientID, StudyInstanceUID, SeriesInstanceUID)` and stacks into
    ///   geometrically exact 3D NIfTI `.nii.gz` (**NIfTI-1 if dims fit `i16::MAX`, else NIfTI-2**).
    /// - Splits clinical Patient/Study/Series tags into L3/L4/L5 `_restricted_meta.json`, keeps open-safe
    ///   descriptive acquisition metadata in `_meta.json`, and Instance tags + `dicom_uid_provenance` in
    ///   `<inst>.meta.json` (SMART §2, `H-04`).
    /// - Preserves prior `original_content_blake3` from previously committed/indexed `.meta.json` when
    ///   re-staging a DICOM series with matching `original_sop_instance_uids` so pixel edits mint a fresh
    ///   commit-anchored `SOPInstanceUID` on export (SMART §6, `B-03`).
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let files = collect_workspace_files(src_dir)
            .map_err(|e| format!("failed scanning DICOM dir: {e}"))?;

        // Load previously committed (or indexed) UID provenance map so pixel edits NEVER overwrite
        // `original_content_blake3` (B-03).
        let prior_blake3_by_sops = collect_prior_dicom_provenance(ctx);

        let mut grouped: BTreeMap<(String, String, String), Vec<ParsedDicomSlice>> =
            BTreeMap::new();
        for f in &files {
            let fname = f.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !fname.to_ascii_lowercase().ends_with(".dcm") {
                continue;
            }
            let slice = read_dicom_slice(f)
                .map_err(|e| format!("failed reading DICOM '{}': {e}", f.display()))?;
            let key = (
                slice.patient_id.clone(),
                slice.study_instance_uid.clone(),
                slice.series_instance_uid.clone(),
            );
            grouped.entry(key).or_default().push(slice);
        }

        fs::create_dir_all(dst_smart_dir).map_err(|e| e.to_string())?;
        let manifest = SmartManifest::default()
            .to_pretty_json()
            .map_err(|e| e.to_string())?;
        fs::write(dst_smart_dir.join("smart.json"), manifest).map_err(|e| e.to_string())?;

        let mut written = 1usize; // smart.json
        let mut study_counters: HashMap<String, BTreeMap<String, String>> = HashMap::new();
        let mut series_counters: HashMap<(String, String), BTreeMap<String, String>> =
            HashMap::new();

        for ((patient_id, study_uid, series_uid), slices) in grouped {
            let mut stacked = dicom_series_to_nifti(slices)?;
            let subject_uuid = subject_label_to_uuid_v4(&patient_id);

            let study_map = study_counters.entry(subject_uuid.clone()).or_default();
            let next_st = study_map.len() + 1;
            let study_slug = study_map
                .entry(study_uid.clone())
                .or_insert_with(|| format!("study_{next_st:03}"))
                .clone();

            let ser_map = series_counters
                .entry((subject_uuid.clone(), study_slug.clone()))
                .or_default();
            let next_se = ser_map.len() + 1;
            let desc_slug = stacked
                .series_description
                .as_deref()
                .map(sanitize_slug)
                .filter(|s| !s.is_empty());
            let series_slug = ser_map
                .entry(series_uid.clone())
                .or_insert_with(|| match desc_slug {
                    Some(ref d) => format!("series_{next_se:03}_{d}"),
                    None => format!("series_{next_se:03}"),
                })
                .clone();

            let subj_dir = dst_smart_dir.join("data").join("raw").join(&subject_uuid);
            let study_dir = subj_dir.join(&study_slug);
            let series_dir = study_dir.join(&series_slug);
            fs::create_dir_all(&series_dir).map_err(|e| e.to_string())?;

            // Split extracted tags across L3/L4/L5 `_restricted_meta.json`, open `_meta.json`, and L6 `.meta.json` (H-04)
            let mut split = split_dicom_metadata_by_level(&stacked.sidecar_meta);
            split
                .patient_restricted
                .entry("PatientID".to_string())
                .or_insert_with(|| Value::String(patient_id.clone()));
            split
                .study_restricted
                .entry("StudyInstanceUID".to_string())
                .or_insert_with(|| Value::String(study_uid.clone()));
            split
                .series_restricted
                .entry("SeriesInstanceUID".to_string())
                .or_insert_with(|| Value::String(series_uid.clone()));

            // L3 subject `_restricted_meta.json` (PHI / PatientID) + open-safe `_meta.json`
            let subj_restr_path = subj_dir.join("_restricted_meta.json");
            if !subj_restr_path.is_file() && !split.patient_restricted.is_empty() {
                write_json_map(&subj_restr_path, &split.patient_restricted)?;
                written += 1;
            }
            let subj_open_path = subj_dir.join("_meta.json");
            if !subj_open_path.is_file() {
                let mut open_subj = Map::new();
                open_subj.insert("source_standard".to_string(), Value::String("DICOM".into()));
                write_json_map(&subj_open_path, &open_subj)?;
                written += 1;
            }

            // L4 study `_restricted_meta.json` (StudyInstanceUID / StudyDate / StudyDescription)
            let study_restr_path = study_dir.join("_restricted_meta.json");
            if !study_restr_path.is_file() && !split.study_restricted.is_empty() {
                write_json_map(&study_restr_path, &split.study_restricted)?;
                written += 1;
            }

            // L5 series `_restricted_meta.json` (SeriesInstanceUID / SeriesDescription / ProtocolName / FrameOfReferenceUID)
            // + L5 open `_meta.json` (Modality, Manufacturer, TR/TE, FieldStrength, FlipAngle)
            let series_restr_path = series_dir.join("_restricted_meta.json");
            if !split.series_restricted.is_empty() {
                write_json_map(&series_restr_path, &split.series_restricted)?;
                written += 1;
            }
            if !split.series_open.is_empty() {
                write_json_map(&series_dir.join("_meta.json"), &split.series_open)?;
                written += 1;
            }

            // Instance `.nii.gz` (already sized to NIfTI-1 when dims fit, else NIfTI-2!)
            let inst_name = format!(
                "{}.nii.gz",
                sanitize_slug(&stacked.modality).to_ascii_lowercase()
            );
            let inst_path = series_dir.join(&inst_name);
            stacked
                .volume
                .write_nii_gz(&inst_path, Some(stacked.volume.version))
                .map_err(|e| format!("failed writing NIfTI '{}': {e}", inst_path.display()))?;
            written += 1;

            // Preserve prior `original_content_blake3` if the same clinical `original_sop_instance_uids`
            // were already committed/indexed so pixel edits mint a new commit-anchored SOPInstanceUID (B-03)!
            if !stacked.uid_provenance.original_sop_instance_uids.is_empty()
                && let Some(&prior_blake3) =
                    prior_blake3_by_sops.get(&stacked.uid_provenance.original_sop_instance_uids)
            {
                stacked.uid_provenance.original_content_blake3 = Some(prior_blake3);
            }

            // Store instance-level provenance (Study/Series/FoR live in L4/L5 `_restricted_meta.json`)
            let instance_prov = DicomUidProvenance {
                original_sop_instance_uids: stacked.uid_provenance.original_sop_instance_uids,
                original_content_blake3: stacked.uid_provenance.original_content_blake3,
                origin_commit: stacked.uid_provenance.origin_commit,
                study_instance_uid: None,
                series_instance_uid: None,
                frame_of_reference_uid: None,
            };
            let prov_val = serde_json::to_value(&instance_prov)
                .map_err(|e| format!("failed to serialize DICOM UID provenance: {e}"))?;
            split
                .instance_meta
                .insert("dicom_uid_provenance".to_string(), prov_val);

            let meta_path = series_dir.join(format!("{inst_name}.meta.json"));
            write_json_map(&meta_path, &split.instance_meta)?;
            written += 1;
        }

        Ok(ConversionReport {
            from_standard: "DICOM".to_string(),
            to_standard: "SMART".to_string(),
            files_written: written,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    /// SMART -> DICOM:
    /// Unstacks every `.nii.gz` volume under SMART into a standards-compliant Part 10 DICOM series
    /// under `<subject>/<study>/<series>/slice_NNNN.dcm`, reading `_restricted_meta.json` via
    /// `resolve_effective_meta_on_disk(..., true)` for `data/raw/`, preserving original clinical
    /// `SOPInstanceUID`s for unmodified scans, minting deterministic `2.25.<uint128>` UIDs for
    /// modified or `data/open/` scans, and disambiguating multi-instance series folders (`H-08`).
    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let files = collect_workspace_files(src_smart_dir)
            .map_err(|e| format!("failed scanning SMART dir: {e}"))?;
        fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;

        let mut written = 0usize;
        let mut warnings = Vec::new();
        let default_commit = ctx.origin_commit.unwrap_or(ObjectHash::ZERO);

        // Lift tip tree loading out of the per-file loop (L-03)
        let tip_tree = match (ctx.layout, ctx.origin_commit) {
            (Some(layout), Some(tip)) => load_tree_from_commit(layout, &tip).ok(),
            _ => None,
        };

        let mut used_series_dirs: HashSet<(String, String, String)> = HashSet::new();

        for abs in &files {
            let Ok(rel) = abs.strip_prefix(src_smart_dir) else {
                continue;
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !is_nifti_gz(fname) {
                continue;
            }
            let Some(coords) = parse_payload_coordinates(&rel_str) else {
                continue;
            };
            let eff_meta_val = resolve_effective_meta_on_disk(src_smart_dir, &rel_str, true)
                .unwrap_or(Value::Object(Map::new()));
            let eff_meta = eff_meta_val.as_object();

            let subject_dir = eff_meta
                .and_then(|m| m.get("PatientID").and_then(|v| v.as_str()))
                .map(sanitize_slug)
                .filter(|s| !s.is_empty())
                .or_else(|| coords.subject.clone())
                .unwrap_or_else(|| "global".to_string());
            let study_dir = coords
                .study
                .clone()
                .unwrap_or_else(|| "study_001".to_string());
            let inst_stem = sanitize_slug(fname.strip_suffix(".nii.gz").unwrap_or(fname));
            let series_base = coords.series.clone().unwrap_or_else(|| inst_stem.clone());
            let base_series_dir = if coords.task == "data" && coords.source == "raw" {
                series_base
            } else {
                format!("{}_{}_{}", coords.task, coords.source, series_base)
            };

            let series_dir_name = disambiguate_series_dir(
                &mut used_series_dirs,
                &subject_dir,
                &study_dir,
                &base_series_dir,
                &inst_stem,
            );

            let target_series_dir = dst_dir
                .join(&subject_dir)
                .join(&study_dir)
                .join(&series_dir_name);

            let effective_commit =
                resolve_effective_commit(ctx, tip_tree.as_ref(), &rel_str, default_commit);
            // `data/open/` exports ALWAYS receive a de-identification salt so clinical UIDs are never leaked (L-01)
            let effective_salt = if is_under_data_open(&rel_str) {
                Some(ctx.deid_salt.unwrap_or(OPEN_DEID_DEFAULT_SALT))
            } else {
                ctx.deid_salt
            };

            match nifti_to_dicom_series(
                abs,
                &target_series_dir,
                &rel_str,
                &subject_dir,
                &effective_commit,
                eff_meta,
                effective_salt,
            ) {
                Ok(slices) => written += slices.len(),
                Err(e) => warnings.push(format!("skipped '{rel_str}': {e}")),
            }
        }

        Ok(ConversionReport {
            from_standard: "SMART".to_string(),
            to_standard: "DICOM".to_string(),
            files_written: written,
            skipped_unmaterialized: 0,
            warnings,
        })
    }

    fn project_paths(
        &self,
        layout: &RepoLayout,
        smart_tree: &TreeNode,
    ) -> Result<Vec<ProjectedEntry>, String> {
        project_dicom_tree(layout, smart_tree)
    }
}

impl InternalViewStandard for DicomStandard {
    fn to_dicom(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let count = if src_dir == dst_dir {
            0
        } else {
            crate::views::traits::copy_dir_recursive(src_dir, dst_dir)
                .map_err(|e| format!("DICOM copy failed: {e}"))?
        };
        Ok(ConversionReport {
            from_standard: "DICOM".to_string(),
            to_standard: "DICOM".to_string(),
            files_written: count,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn to_bids(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("dicom_to_bids")?;
        self.to_smart(src_dir, tmp.path(), ctx)?;
        let mut r = BidsStandard.from_smart(tmp.path(), dst_dir, ctx)?;
        r.from_standard = "DICOM".to_string();
        Ok(r)
    }

    fn to_brats(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("dicom_to_brats")?;
        self.to_smart(src_dir, tmp.path(), ctx)?;
        let mut r = BratsStandard.from_smart(tmp.path(), dst_dir, ctx)?;
        r.from_standard = "DICOM".to_string();
        Ok(r)
    }
}

/// Deterministic series directory disambiguator shared by `DicomStandard::from_smart` and
/// `project_dicom_tree` so multi-instance SMART series folders never overwrite each other (`H-08`).
pub(crate) fn disambiguate_series_dir(
    used: &mut HashSet<(String, String, String)>,
    subject_dir: &str,
    study_dir: &str,
    base_series_dir: &str,
    inst_stem: &str,
) -> String {
    let key = (
        subject_dir.to_string(),
        study_dir.to_string(),
        base_series_dir.to_string(),
    );
    if used.insert(key) {
        return base_series_dir.to_string();
    }
    let with_stem = if !inst_stem.is_empty() {
        format!("{base_series_dir}_{inst_stem}")
    } else {
        format!("{base_series_dir}_inst")
    };
    if used.insert((
        subject_dir.to_string(),
        study_dir.to_string(),
        with_stem.clone(),
    )) {
        return with_stem;
    }
    let mut counter = 2usize;
    loop {
        let cand = format!("{with_stem}_{counter}");
        if used.insert((subject_dir.to_string(), study_dir.to_string(), cand.clone())) {
            return cand;
        }
        counter += 1;
    }
}

fn collect_prior_dicom_provenance(ctx: &ConvertContext<'_>) -> HashMap<Vec<String>, LfsHash> {
    let mut map = HashMap::new();
    let Some(layout) = ctx.layout else {
        return map;
    };
    let prior_tree = ctx
        .origin_commit
        .and_then(|c| load_tree_from_commit(layout, &c).ok())
        .or_else(|| TreeNode::load_index(&layout.index_path()).ok());
    let Some(tree) = prior_tree else {
        return map;
    };
    for entry in tree.flatten() {
        if !entry.path.ends_with(".meta.json") {
            continue;
        }
        if let Ok(Some(Value::Object(obj))) = read_json_from_tree(layout, &tree, &entry.path)
            && let Some(prov_val) = obj.get("dicom_uid_provenance")
            && let Ok(prov) = serde_json::from_value::<DicomUidProvenance>(prov_val.clone())
            && !prov.original_sop_instance_uids.is_empty()
            && let Some(b3) = prov.original_content_blake3
        {
            map.entry(prov.original_sop_instance_uids).or_insert(b3);
        }
    }
    map
}

fn write_json_map(path: &Path, map: &Map<String, Value>) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(map.clone()))
        .map_err(|e| format!("failed serializing JSON '{}': {e}", path.display()))?;
    bytes.push(b'\n');
    fs::write(path, bytes).map_err(|e| format!("failed writing '{}': {e}", path.display()))
}

fn resolve_effective_commit(
    ctx: &ConvertContext<'_>,
    tip_tree: Option<&TreeNode>,
    smart_path: &str,
    fallback: ObjectHash,
) -> ObjectHash {
    if let (Some(layout), Some(tip), Some(tree)) = (ctx.layout, ctx.origin_commit, tip_tree)
        && let Some(oh) = tree.get_path(smart_path).and_then(|n| n.object_hash)
        && let Ok(intro) = find_introducing_commit(layout, &tip, smart_path, &oh)
    {
        return intro;
    }
    fallback
}

pub(crate) fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            out.push(ch);
        } else if (ch.is_whitespace() || ch == '/' || ch == '\\') && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

pub(crate) fn make_ephemeral_stage(tag: &str) -> Result<TempDir, String> {
    TempBuilder::new()
        .prefix(&format!("git_med_{tag}_"))
        .tempdir()
        .map_err(|e| format!("failed creating stage dir: {e}"))
}
