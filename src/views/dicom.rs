use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::codecs::dicom::{read_dicom_slice, validate_dicom_file, ParsedDicomSlice};
use crate::codecs::dicom_nifti::{dicom_series_to_nifti, nifti_to_dicom_series};
use crate::smart::meta::{is_under_data_open, resolve_effective_meta_on_disk};
use crate::smart::schema::{is_nifti_gz, parse_payload_coordinates, subject_label_to_uuid_v4, SmartManifest};
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::commit::find_introducing_commit;
use crate::storage::hash::ObjectHash;
use crate::storage::tree::TreeNode;
use crate::storage::RepoLayout;
use crate::views::bids::BidsStandard;
use crate::views::brats::BratsStandard;
use crate::views::projection::project_dicom_tree;
use crate::views::traits::{
    collect_workspace_files, ConversionReport, ConvertContext, InternalStandard,
    InternalViewStandard, ProjectedEntry, Standard, StandardId,
};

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
        // Track (series_uid -> set of sop_uids) and (parent_dir -> set of series_uids)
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
            if matches!(fname, "README.md" | "LICENSE" | ".gitignore") || fname.ends_with(".meta.json") {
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
                    .with_hint("Use valid Part 10 '.dcm' files or switch to SMART/BIDS/BraTS or a custom view"),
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
                        if !series_sops.entry(series_uid.clone()).or_default().insert(sop_uid.clone()) {
                            violations.push(ComplianceViolation::new(
                                "DICOM_DUPLICATE_SOP_UID",
                                rel,
                                "DICOM PS3.5",
                                format!("duplicate SOPInstanceUID '{sop_uid}' inside series '{series_uid}'"),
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
    /// Groups Part 10 slices by `(PatientID, StudyInstanceUID, SeriesInstanceUID)`, stacks each
    /// series into a geometrically exact 3D NIfTI `.nii.gz` (**NIfTI-1 if dims fit, else NIfTI-2**),
    /// writes `smart.json`, subject/study/series `_meta.json`, and exact-filename `.meta.json`
    /// carrying lossless DICOM tags + clinical `SOPInstanceUID` provenance.
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let files = collect_workspace_files(src_dir)
            .map_err(|e| format!("failed scanning DICOM dir: {e}"))?;

        let mut grouped: BTreeMap<(String, String, String), Vec<ParsedDicomSlice>> = BTreeMap::new();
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
        let mut series_counters: HashMap<(String, String), BTreeMap<String, String>> = HashMap::new();

        for ((patient_id, study_uid, series_uid), slices) in grouped {
            let stacked = dicom_series_to_nifti(slices)?;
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

            let base_dir = dst_smart_dir
                .join("data")
                .join("raw")
                .join(&subject_uuid)
                .join(&study_slug)
                .join(&series_slug);
            fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;

            // Subject-level `_meta.json` preserving original clinical PatientID
            let subj_meta_path = dst_smart_dir
                .join("data")
                .join("raw")
                .join(&subject_uuid)
                .join("_meta.json");
            if !subj_meta_path.is_file() {
                let mut sm = Map::new();
                sm.insert("PatientID".to_string(), Value::String(patient_id.clone()));
                fs::write(
                    &subj_meta_path,
                    serde_json::to_vec_pretty(&Value::Object(sm)).unwrap(),
                )
                .map_err(|e| e.to_string())?;
                written += 1;
            }

            // Instance `.nii.gz` (already sized to NIfTI-1 when dims fit, else NIfTI-2!)
            let inst_name = format!("{}.nii.gz", sanitize_slug(&stacked.modality).to_ascii_lowercase());
            let inst_path = base_dir.join(&inst_name);
            stacked
                .volume
                .write_nii_gz(&inst_path, Some(stacked.volume.version))
                .map_err(|e| format!("failed writing NIfTI '{}': {e}", inst_path.display()))?;
            written += 1;

            // Exact-filename `<inst>.meta.json` with lossless DICOM tags + SOP UID provenance
            let meta_path = base_dir.join(format!("{inst_name}.meta.json"));
            let meta_bytes = serde_json::to_vec_pretty(&Value::Object(stacked.sidecar_meta))
                .map_err(|e| e.to_string())?;
            fs::write(&meta_path, meta_bytes).map_err(|e| e.to_string())?;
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
    /// under `<source_or_task>/<subject>/<study>/<series>/slice_NNNN.dcm`, preserving original
    /// clinical `SOPInstanceUID`s for unmodified scans and minting deterministic `2.25.<uint128>`
    /// UIDs for modified or research scans.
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
            let study_dir = coords.study.clone().unwrap_or_else(|| "study_001".to_string());
            let series_base = coords.series.clone().unwrap_or_else(|| {
                fname
                    .strip_suffix(".nii.gz")
                    .unwrap_or(fname)
                    .to_string()
            });
            // Isolate multiple sources/tasks so two sources never collide on the same series dir
            let series_dir_name = if coords.task == "data" && coords.source == "raw" {
                series_base
            } else {
                format!("{}_{}_{}", coords.task, coords.source, series_base)
            };

            let target_series_dir = dst_dir
                .join(&subject_dir)
                .join(&study_dir)
                .join(&series_dir_name);

            // Resolve cycle-free introducing commit when repo layout + tip commit are available
            let effective_commit = resolve_effective_commit(ctx, &rel_str, default_commit);
            let effective_salt = if is_under_data_open(&rel_str) {
                ctx.deid_salt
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
        let res = (|| {
            self.to_smart(src_dir, &tmp, ctx)?;
            let mut r = BidsStandard.from_smart(&tmp, dst_dir, ctx)?;
            r.from_standard = "DICOM".to_string();
            Ok(r)
        })();
        let _ = fs::remove_dir_all(&tmp);
        res
    }

    fn to_brats(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("dicom_to_brats")?;
        let res = (|| {
            self.to_smart(src_dir, &tmp, ctx)?;
            let mut r = BratsStandard.from_smart(&tmp, dst_dir, ctx)?;
            r.from_standard = "DICOM".to_string();
            Ok(r)
        })();
        let _ = fs::remove_dir_all(&tmp);
        res
    }
}

fn resolve_effective_commit(
    ctx: &ConvertContext<'_>,
    smart_path: &str,
    fallback: ObjectHash,
) -> ObjectHash {
    if let (Some(layout), Some(tip)) = (ctx.layout, ctx.origin_commit) {
        if let Ok(tree) = crate::storage::commit::load_tree_from_commit(layout, &tip) {
            if let Some(oh) = tree.get_path(smart_path).and_then(|n| n.object_hash) {
                if let Ok(intro) = find_introducing_commit(layout, &tip, smart_path, &oh) {
                    return intro;
                }
            }
        }
    }
    fallback
}

pub(crate) fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            out.push(ch);
        } else if ch.is_whitespace() || ch == '/' || ch == '\\' {
            if !out.ends_with('_') {
                out.push('_');
            }
        }
    }
    out.trim_matches('_').to_string()
}

pub(crate) fn make_ephemeral_stage(tag: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "git_med_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("failed creating stage dir: {e}"))?;
    Ok(dir)
}
