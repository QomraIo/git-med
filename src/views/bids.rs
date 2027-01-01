use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::codecs::nifti::{NiftiVersion, NiftiVolume};
use crate::smart::meta::resolve_effective_meta_on_disk;
use crate::smart::schema::{
    is_nifti_gz, is_uncompressed_nifti, parse_payload_coordinates, subject_label_to_uuid_v4,
    SmartManifest,
};
use crate::smart::segmentation::{SegmentationKeys, SegmentationType};
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::tree::TreeNode;
use crate::storage::RepoLayout;
use crate::views::brats::BratsStandard;
use crate::views::dicom::{make_ephemeral_stage, sanitize_slug, DicomStandard};
use crate::views::projection::project_bids_tree;
use crate::views::traits::{
    collect_workspace_files, copy_dir_recursive, ConversionReport, ConvertContext,
    InternalStandard, InternalViewStandard, ProjectedEntry, Standard, StandardId,
};

const BIDS_DATATYPES: &[&str] = &["anat", "dwi", "func", "fmap", "perf", "meg", "eeg", "ieeg", "beh", "micr"];

pub struct BidsStandard;

impl Standard for BidsStandard {
    fn id(&self) -> StandardId {
        StandardId::Internal(InternalStandard::Bids)
    }

    fn name(&self) -> &str {
        "BIDS"
    }

    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String> {
        let mut violations = Vec::new();

        // 1. Root `dataset_description.json` is mandatory in BIDS
        let dd_path = workspace_root.join("dataset_description.json");
        if !dd_path.is_file() {
            violations.push(
                ComplianceViolation::new(
                    "BIDS_MISSING_DATASET_DESCRIPTION",
                    "dataset_description.json",
                    "BIDS §3.1",
                    "missing required root 'dataset_description.json'",
                )
                .with_hint("Create dataset_description.json with \"Name\" and \"BIDSVersion\""),
            );
        } else {
            match fs::read(&dd_path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()))
            {
                Ok(Value::Object(obj)) => {
                    if obj.get("Name").and_then(|v| v.as_str()).is_none() {
                        violations.push(ComplianceViolation::new(
                            "BIDS_INVALID_DATASET_DESCRIPTION",
                            "dataset_description.json",
                            "BIDS §3.1",
                            "dataset_description.json missing required string field 'Name'",
                        ));
                    }
                    if obj.get("BIDSVersion").and_then(|v| v.as_str()).is_none() {
                        violations.push(ComplianceViolation::new(
                            "BIDS_INVALID_DATASET_DESCRIPTION",
                            "dataset_description.json",
                            "BIDS §3.1",
                            "dataset_description.json missing required string field 'BIDSVersion'",
                        ));
                    }
                }
                Ok(_) => violations.push(ComplianceViolation::new(
                    "BIDS_INVALID_DATASET_DESCRIPTION",
                    "dataset_description.json",
                    "BIDS §3.1",
                    "dataset_description.json must be a JSON object",
                )),
                Err(e) => violations.push(ComplianceViolation::new(
                    "BIDS_INVALID_JSON",
                    "dataset_description.json",
                    "BIDS §3.1",
                    format!("invalid JSON: {e}"),
                )),
            }
        }

        let mut dwi_stems: BTreeSet<PathBuf> = BTreeSet::new();

        for path in candidate_files {
            let abs = if path.is_absolute() {
                path.clone()
            } else {
                workspace_root.join(path)
            };
            let rel = abs.strip_prefix(workspace_root).unwrap_or(&abs);
            let rel_s = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if rel_s.starts_with(".git-med") || rel_s.starts_with(".git") {
                continue;
            }
            let segs: Vec<&str> = rel_s.split('/').collect();
            let fname = *segs.last().unwrap_or(&"");

            if segs.len() == 1 {
                if matches!(
                    fname,
                    "dataset_description.json"
                        | "participants.tsv"
                        | "participants.json"
                        | "README"
                        | "README.md"
                        | "CHANGES"
                        | "LICENSE"
                        | ".bidsignore"
                        | ".gitignore"
                ) {
                    if fname.ends_with(".json") {
                        validate_json(rel, &abs, &mut violations);
                    }
                    continue;
                }
                violations.push(
                    ComplianceViolation::new(
                        "BIDS_UNEXPECTED_ROOT_FILE",
                        rel,
                        "BIDS §3",
                        format!("unexpected top-level file '{fname}' in BIDS root"),
                    )
                    .with_hint("Place subject data under 'sub-<label>/' or derivatives under 'derivatives/<pipeline>/'"),
                );
                continue;
            }

            // Check uncompressed `.nii` (disallowed in SMART v0.1.0-rc conformance)
            if is_uncompressed_nifti(fname) {
                violations.push(
                    ComplianceViolation::new(
                        "BIDS_UNCOMPRESSED_NIFTI",
                        rel,
                        "BIDS + SMART §4",
                        "uncompressed '.nii' is not supported; use compressed '.nii.gz'",
                    )
                    .with_hint("Gzip the file to '.nii.gz'"),
                );
                continue;
            }

            // Derivatives tree: `derivatives/<pipeline>/...`
            if segs[0] == "derivatives" {
                if segs.len() < 3 {
                    violations.push(ComplianceViolation::new(
                        "BIDS_INVALID_DERIVATIVE_PATH",
                        rel,
                        "BIDS Derivatives",
                        "files under derivatives/ must reside inside a pipeline folder derivatives/<pipeline>/",
                    ));
                    continue;
                }
                if fname.ends_with(".json") {
                    validate_json(rel, &abs, &mut violations);
                } else if is_nifti_gz(fname) {
                    validate_nifti_readable(rel, &abs, &mut violations);
                }
                continue;
            }

            // Raw BIDS subject folder: MUST start with `sub-<alnum>`
            if !segs[0].starts_with("sub-") || segs[0].len() <= 4 || !is_bids_label(&segs[0][4..]) {
                violations.push(
                    ComplianceViolation::new(
                        "BIDS_INVALID_SUBJECT_DIR",
                        rel,
                        "BIDS §3.2",
                        format!(
                            "top-level folder '{}' must match 'sub-<alphanumeric>' (no hyphens/underscores in label)",
                            segs[0]
                        ),
                    ),
                );
                continue;
            }

            let mut idx = 1usize;
            if idx < segs.len().saturating_sub(1) && segs[idx].starts_with("ses-") {
                if segs[idx].len() <= 4 || !is_bids_label(&segs[idx][4..]) {
                    violations.push(ComplianceViolation::new(
                        "BIDS_INVALID_SESSION_DIR",
                        rel,
                        "BIDS §3.2",
                        format!("invalid session folder '{}'", segs[idx]),
                    ));
                    continue;
                }
                idx += 1;
            }

            // Allow subject/session-level metadata files like `sub-01_scans.tsv`
            if idx == segs.len() - 1 {
                if fname.ends_with(".json") {
                    validate_json(rel, &abs, &mut violations);
                }
                continue;
            }

            let datatype = segs[idx];
            if !BIDS_DATATYPES.contains(&datatype) {
                violations.push(ComplianceViolation::new(
                    "BIDS_INVALID_DATATYPE",
                    rel,
                    "BIDS §3.3",
                    format!("unrecognized BIDS datatype folder '{datatype}'"),
                ));
                continue;
            }

            if !fname.starts_with(segs[0]) {
                violations.push(ComplianceViolation::new(
                    "BIDS_FILENAME_SUBJECT_MISMATCH",
                    rel,
                    "BIDS §3.4",
                    format!("filename '{fname}' must start with subject entity '{}'", segs[0]),
                ));
            }

            if fname.ends_with(".json") {
                validate_json(rel, &abs, &mut violations);
            } else if is_nifti_gz(fname) {
                validate_nifti_readable(rel, &abs, &mut violations);
                if datatype == "dwi" && fname.ends_with("_dwi.nii.gz") {
                    let stem = abs.with_file_name(fname.strip_suffix(".nii.gz").unwrap());
                    dwi_stems.insert(stem);
                }
            }
        }

        // Verify required `bval`/`bvec` sidecars for DWI volumes
        for stem in dwi_stems {
            let bval = stem.with_extension("bval");
            let bvec = stem.with_extension("bvec");
            if !bval.is_file() || !bvec.is_file() {
                let rel = stem.strip_prefix(workspace_root).unwrap_or(&stem);
                violations.push(
                    ComplianceViolation::new(
                        "BIDS_MISSING_DWI_GRADIENTS",
                        rel,
                        "BIDS §4.3",
                        "DWI volume is missing required '.bval' and/or '.bvec' gradient sidecar files",
                    )
                    .with_hint("Provide matching <stem>.bval and <stem>.bvec alongside *_dwi.nii.gz"),
                );
            }
        }

        Ok(ComplianceReport::from_violations(
            "BIDS",
            candidate_files.len(),
            violations,
            Vec::new(),
        ))
    }

    /// BIDS -> SMART v0.1.0-rc:
    /// - Maps `dataset_description.json` -> `smart.json` + root `_meta.json`.
    /// - Maps `participants.tsv` attributes + original `bids_subject_id` into subject `_meta.json`.
    /// - Maps `sub-<label>/[ses-<label>/]<datatype>/<file>` -> `data/open/<uuid>/<study>/<datatype>/<file>`
    ///   (preserving original NIfTI version; scrubbing PHI headers under `data/open/`).
    /// - Maps `derivatives/<pipeline>/.../*_{dseg,probseg}.nii.gz` -> `segmentation/<pipeline>/<uuid>/<study>/<datatype>/<file>`
    ///   and synthesizes `segmentation/segmentation_keys.json` if labels exist.
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_smart_dir).map_err(|e| e.to_string())?;
        let mut written = 0usize;

        // 1. Root `smart.json` + `_meta.json` from `dataset_description.json`
        let mut smart_manifest = SmartManifest::default();
        let mut root_meta = Map::new();
        if let Ok(dd_bytes) = fs::read(src_dir.join("dataset_description.json")) {
            if let Ok(Value::Object(dd_obj)) = serde_json::from_slice::<Value>(&dd_bytes) {
                smart_manifest.name = dd_obj.get("Name").and_then(|v| v.as_str()).map(String::from);
                root_meta.insert("bids_dataset_description".to_string(), Value::Object(dd_obj));
            }
        }
        fs::write(
            dst_smart_dir.join("smart.json"),
            smart_manifest.to_pretty_json().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        written += 1;

        if !root_meta.is_empty() {
            fs::write(
                dst_smart_dir.join("_meta.json"),
                serde_json::to_vec_pretty(&Value::Object(root_meta)).unwrap(),
            )
            .map_err(|e| e.to_string())?;
            written += 1;
        }

        // Parse `participants.tsv` per-subject attributes
        let participant_attrs = parse_participants_tsv(&src_dir.join("participants.tsv"));

        let files = collect_workspace_files(src_dir).map_err(|e| e.to_string())?;
        let mut wrote_subject_meta: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut has_seg = false;
        let mut seg_is_prob = false;

        for abs in &files {
            let Ok(rel) = abs.strip_prefix(src_dir) else { continue };
            let rel_s = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let segs: Vec<&str> = rel_s.split('/').collect();
            let fname = *segs.last().unwrap_or(&"");

            if segs.len() == 1 {
                continue;
            }

            // Skip standalone BIDS `.json` sidecars during main pass; they are attached to their paired payload
            if fname.ends_with(".json") {
                continue;
            }

            let (task, source, sub_seg, ses_opt, datatype, inst_name) = if segs[0] == "derivatives" {
                if segs.len() < 4 {
                    continue;
                }
                let pipeline = sanitize_slug(segs[1]).to_ascii_lowercase();
                let sub = segs[2];
                if !sub.starts_with("sub-") {
                    continue;
                }
                let (ses, dt) = extract_ses_and_datatype(&segs[3..segs.len() - 1]);
                let is_mask = fname.contains("_dseg") || fname.contains("_probseg") || fname.contains("_seg");
                if is_mask {
                    has_seg = true;
                    if fname.contains("_probseg") {
                        seg_is_prob = true;
                    }
                }
                let t = if is_mask { "segmentation" } else { "data" };
                (t.to_string(), pipeline, sub.to_string(), ses, dt, fname.to_string())
            } else if segs[0].starts_with("sub-") {
                let (ses, dt) = extract_ses_and_datatype(&segs[1..segs.len() - 1]);
                (
                    "data".to_string(),
                    "open".to_string(),
                    segs[0].to_string(),
                    ses,
                    dt,
                    fname.to_string(),
                )
            } else {
                continue;
            };

            let bids_label = sub_seg.strip_prefix("sub-").unwrap_or(&sub_seg).to_string();
            let subject_uuid = subject_label_to_uuid_v4(&bids_label);
            let sessionless = ses_opt.is_none();
            let study_seg = ses_opt.unwrap_or_else(|| "ses-default".to_string());
            let series_seg = datatype.unwrap_or_else(|| "misc".to_string());

            let subj_dir = dst_smart_dir.join(&task).join(&source).join(&subject_uuid);
            let series_dir = subj_dir.join(&study_seg).join(&series_seg);
            fs::create_dir_all(&series_dir).map_err(|e| e.to_string())?;

            // Subject `_meta.json`
            if wrote_subject_meta.insert((task.clone(), source.clone(), subject_uuid.clone())) {
                let mut sm = Map::new();
                sm.insert("bids_subject_id".to_string(), Value::String(bids_label.clone()));
                sm.insert("bids_sessionless".to_string(), Value::Bool(sessionless));
                if let Some(attrs) = participant_attrs.get(&sub_seg) {
                    sm.insert("participants".to_string(), Value::Object(attrs.clone()));
                }
                fs::write(
                    subj_dir.join("_meta.json"),
                    serde_json::to_vec_pretty(&Value::Object(sm)).unwrap(),
                )
                .map_err(|e| e.to_string())?;
                written += 1;
            }

            let dst_file = series_dir.join(&inst_name);
            if is_nifti_gz(&inst_name) {
                // SMART keeps uploaded NIfTI in its original version! Scrub PHI headers if `data/open/`.
                let mut vol = NiftiVolume::read_from_path(abs).map_err(|e| e.to_string())?;
                if task == "data" && source == "open" {
                    vol.scrub_phi_headers();
                }
                vol.write_nii_gz(&dst_file, Some(vol.version))
                    .map_err(|e| e.to_string())?;
            } else {
                fs::copy(abs, &dst_file).map_err(|e| e.to_string())?;
            }
            written += 1;

            // Attach matching BIDS `.json` sidecar (if any) into `<exact_filename>.meta.json`
            let stem = inst_name
                .strip_suffix(".nii.gz")
                .or_else(|| inst_name.rsplit_once('.').map(|(s, _)| s))
                .unwrap_or(&inst_name);
            let bids_sidecar = abs.with_file_name(format!("{stem}.json"));
            let mut sidecar_map = if bids_sidecar.is_file() {
                fs::read(&bids_sidecar)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default()
            } else {
                Map::new()
            };
            sidecar_map.insert("bids_datatype".to_string(), Value::String(series_seg.clone()));
            sidecar_map.insert("bids_original_filename".to_string(), Value::String(inst_name.clone()));
            sidecar_map.insert("bids_sessionless".to_string(), Value::Bool(sessionless));
            if let Some(suffix) = extract_bids_suffix(stem) {
                sidecar_map.insert("bids_suffix".to_string(), Value::String(suffix));
            }
            let meta_dst = series_dir.join(format!("{inst_name}.meta.json"));
            fs::write(
                &meta_dst,
                serde_json::to_vec_pretty(&Value::Object(sidecar_map)).unwrap(),
            )
            .map_err(|e| e.to_string())?;
            written += 1;
        }

        // Synthesize `segmentation/segmentation_keys.json` if derivatives masks were imported
        if has_seg && !dst_smart_dir.join("segmentation/segmentation_keys.json").is_file() {
            let mut value = BTreeMap::new();
            value.insert("0".to_string(), "background".to_string());
            value.insert("1".to_string(), "roi".to_string());
            let sk = SegmentationKeys {
                seg_type: if seg_is_prob {
                    SegmentationType::Probabilistic
                } else {
                    SegmentationType::Deterministic
                },
                value,
                layers: None,
                composite: None,
                provenance: None,
                ignore: None,
                codes: None,
            };
            fs::create_dir_all(dst_smart_dir.join("segmentation")).map_err(|e| e.to_string())?;
            fs::write(
                dst_smart_dir.join("segmentation/segmentation_keys.json"),
                serde_json::to_vec_pretty(&sk).unwrap(),
            )
            .map_err(|e| e.to_string())?;
            written += 1;
        }

        Ok(ConversionReport {
            from_standard: "BIDS".to_string(),
            to_standard: "SMART".to_string(),
            files_written: written,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    /// SMART -> BIDS:
    /// - Synthesizes `dataset_description.json` and `participants.tsv`.
    /// - Emits NIfTI-1 `.nii.gz` whenever dimensions fit `i16::MAX`, otherwise NIfTI-2 (per user's rule).
    /// - Projects `data/*` -> `sub-<label>/[ses-<label>/]<datatype>/<sub_ses_suffix>.nii.gz` + `.json`.
    /// - Projects `segmentation/<source>/*` -> `derivatives/<source>/sub-<label>/[ses-<label>/]<datatype>/..._dseg.nii.gz` + `.json`.
    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;
        let mut written = 0usize;

        // 1. Write `dataset_description.json`
        let root_meta = resolve_effective_meta_on_disk(src_smart_dir, "", false)
            .unwrap_or(Value::Object(Map::new()));
        let dd_val = if let Some(existing) = root_meta.get("bids_dataset_description") {
            existing.clone()
        } else {
            let smart_name = fs::read(src_smart_dir.join("smart.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<SmartManifest>(&b).ok())
                .and_then(|m| m.name)
                .unwrap_or_else(|| "SMART Dataset".to_string());
            serde_json::json!({
                "Name": smart_name,
                "BIDSVersion": "1.9.0",
                "DatasetType": "raw"
            })
        };
        fs::write(
            dst_dir.join("dataset_description.json"),
            serde_json::to_vec_pretty(&dd_val).unwrap(),
        )
        .map_err(|e| e.to_string())?;
        written += 1;

        let files = collect_workspace_files(src_smart_dir).map_err(|e| e.to_string())?;
        let mut participants: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut created_deriv_dd: BTreeSet<String> = BTreeSet::new();

        for abs in &files {
            if abs.is_dir() {
                continue; // Atomic OME-Zarr not representable inside standard volumetric BIDS
            }
            let Ok(rel) = abs.strip_prefix(src_smart_dir) else { continue };
            let rel_s = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if fname.ends_with(".json") || matches!(fname, "README.md" | "LICENSE" | ".gitignore") {
                continue;
            }
            let Some(coords) = parse_payload_coordinates(&rel_s) else {
                continue;
            };
            let Some(ref subject_uuid) = coords.subject else {
                continue;
            };

            let eff_meta_val = resolve_effective_meta_on_disk(src_smart_dir, &rel_s, false)
                .unwrap_or(Value::Object(Map::new()));
            let eff_meta = eff_meta_val.as_object();

            let bids_sub_label = eff_meta
                .and_then(|m| m.get("bids_subject_id").and_then(|v| v.as_str()))
                .filter(|s| is_bids_label(s))
                .map(String::from)
                .unwrap_or_else(|| subject_uuid.replace('-', ""));
            let sub_folder = format!("sub-{bids_sub_label}");

            let p_entry = participants.entry(sub_folder.clone()).or_default();
            if let Some(Value::Object(pattrs)) = eff_meta.and_then(|m| m.get("participants")) {
                for (k, v) in pattrs {
                    p_entry.insert(k.clone(), v.clone());
                }
            }

            let sessionless = eff_meta
                .and_then(|m| m.get("bids_sessionless").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let ses_label = if sessionless {
                None
            } else {
                coords.study.as_deref().map(|s| {
                    let stripped = s.strip_prefix("ses-").unwrap_or(s);
                    let clean: String = stripped
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if clean.is_empty() { "01".to_string() } else { clean }
                })
            };

            let datatype = eff_meta
                .and_then(|m| m.get("bids_datatype").and_then(|v| v.as_str()))
                .filter(|dt| BIDS_DATATYPES.contains(dt))
                .or_else(|| {
                    coords
                        .series
                        .as_deref()
                        .filter(|s| BIDS_DATATYPES.contains(s))
                })
                .unwrap_or("anat");

            let out_dir = if coords.task == "segmentation" || coords.task != "data" {
                let pipeline = sanitize_slug(&coords.source);
                if created_deriv_dd.insert(pipeline.clone()) {
                    let pdir = dst_dir.join("derivatives").join(&pipeline);
                    fs::create_dir_all(&pdir).map_err(|e| e.to_string())?;
                    fs::write(
                        pdir.join("dataset_description.json"),
                        serde_json::to_vec_pretty(&serde_json::json!({
                            "Name": format!("SMART derivative {pipeline}"),
                            "BIDSVersion": "1.9.0",
                            "DatasetType": "derivative",
                            "GeneratedBy": [{"Name": pipeline}]
                        }))
                        .unwrap(),
                    )
                    .map_err(|e| e.to_string())?;
                    written += 1;
                }
                let mut d = dst_dir
                    .join("derivatives")
                    .join(&pipeline)
                    .join(&sub_folder);
                if let Some(ref ses) = ses_label {
                    d = d.join(format!("ses-{ses}"));
                }
                d.join(datatype)
            } else {
                let mut d = dst_dir.join(&sub_folder);
                if let Some(ref ses) = ses_label {
                    d = d.join(format!("ses-{ses}"));
                }
                d.join(datatype)
            };
            fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

            let bids_fname = derive_bids_filename(
                &sub_folder,
                ses_label.as_deref(),
                &coords.task,
                coords.series.as_deref(),
                fname,
                eff_meta,
            );
            let dst_file = out_dir.join(&bids_fname);

            if is_nifti_gz(fname) {
                // User's locked rule: BIDS gets NIfTI-1 if dims fit, otherwise NIfTI-2!
                let vol = NiftiVolume::read_from_path(abs).map_err(|e| e.to_string())?;
                let target_ver = if vol.fits_nifti1() {
                    NiftiVersion::Nifti1
                } else {
                    NiftiVersion::Nifti2
                };
                vol.write_nii_gz(&dst_file, Some(target_ver))
                    .map_err(|e| e.to_string())?;
                written += 1;

                // Emit clean BIDS JSON sidecar with TR/TE in seconds
                let sidecar = build_bids_sidecar_json(eff_meta);
                let sidecar_name = format!(
                    "{}.json",
                    bids_fname.strip_suffix(".nii.gz").unwrap_or(&bids_fname)
                );
                fs::write(
                    out_dir.join(sidecar_name),
                    serde_json::to_vec_pretty(&Value::Object(sidecar)).unwrap(),
                )
                .map_err(|e| e.to_string())?;
                written += 1;
            } else {
                fs::copy(abs, &dst_file).map_err(|e| e.to_string())?;
                written += 1;
            }
        }

        // Write `participants.tsv`
        if !participants.is_empty() {
            let mut extra_cols: BTreeSet<String> = BTreeSet::new();
            for attrs in participants.values() {
                for k in attrs.keys() {
                    if k != "participant_id" {
                        extra_cols.insert(k.clone());
                    }
                }
            }
            let cols: Vec<String> = extra_cols.into_iter().collect();
            let mut tsv = String::from("participant_id");
            for c in &cols {
                tsv.push('\t');
                tsv.push_str(c);
            }
            tsv.push('\n');
            for (pid, attrs) in &participants {
                tsv.push_str(pid);
                for c in &cols {
                    tsv.push('\t');
                    let val = attrs
                        .get(c)
                        .and_then(|v| v.as_str())
                        .unwrap_or("n/a");
                    tsv.push_str(val);
                }
                tsv.push('\n');
            }
            fs::write(dst_dir.join("participants.tsv"), tsv).map_err(|e| e.to_string())?;
            written += 1;
        }

        Ok(ConversionReport {
            from_standard: "SMART".to_string(),
            to_standard: "BIDS".to_string(),
            files_written: written,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn project_paths(
        &self,
        layout: &RepoLayout,
        smart_tree: &TreeNode,
    ) -> Result<Vec<ProjectedEntry>, String> {
        project_bids_tree(layout, smart_tree)
    }
}

impl InternalViewStandard for BidsStandard {
    fn to_dicom(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("bids_to_dicom")?;
        let res = (|| {
            self.to_smart(src_dir, &tmp, ctx)?;
            let mut r = DicomStandard.from_smart(&tmp, dst_dir, ctx)?;
            r.from_standard = "BIDS".to_string();
            Ok(r)
        })();
        let _ = fs::remove_dir_all(&tmp);
        res
    }

    fn to_bids(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let count = if src_dir == dst_dir {
            0
        } else {
            copy_dir_recursive(src_dir, dst_dir).map_err(|e| e.to_string())?
        };
        Ok(ConversionReport {
            from_standard: "BIDS".to_string(),
            to_standard: "BIDS".to_string(),
            files_written: count,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn to_brats(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("bids_to_brats")?;
        let res = (|| {
            self.to_smart(src_dir, &tmp, ctx)?;
            let mut r = BratsStandard.from_smart(&tmp, dst_dir, ctx)?;
            r.from_standard = "BIDS".to_string();
            Ok(r)
        })();
        let _ = fs::remove_dir_all(&tmp);
        res
    }
}

pub(crate) fn is_bids_label(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn validate_json(rel: &Path, abs: &Path, violations: &mut Vec<ComplianceViolation>) {
    match fs::read(abs)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()))
    {
        Ok(_) => {}
        Err(e) => violations.push(ComplianceViolation::new(
            "BIDS_INVALID_JSON",
            rel,
            "BIDS JSON",
            format!("invalid JSON sidecar: {e}"),
        )),
    }
}

fn validate_nifti_readable(rel: &Path, abs: &Path, violations: &mut Vec<ComplianceViolation>) {
    if let Err(e) = crate::codecs::nifti::detect_nifti_gz_version(abs) {
        violations.push(ComplianceViolation::new(
            "BIDS_CORRUPT_NIFTI",
            rel,
            "BIDS NIfTI",
            format!("invalid .nii.gz file: {e}"),
        ));
    }
}

fn extract_ses_and_datatype(mid_segs: &[&str]) -> (Option<String>, Option<String>) {
    let mut ses = None;
    let mut dt = None;
    for &s in mid_segs {
        if s.starts_with("ses-") {
            ses = Some(s.to_string());
        } else if BIDS_DATATYPES.contains(&s) {
            dt = Some(s.to_string());
        }
    }
    (ses, dt)
}

fn extract_bids_suffix(stem: &str) -> Option<String> {
    stem.rsplit('_').next().map(String::from)
}

fn parse_participants_tsv(path: &Path) -> BTreeMap<String, Map<String, Value>> {
    let mut out = BTreeMap::new();
    let Ok(content) = fs::read_to_string(path) else {
        return out;
    };
    let mut lines = content.lines();
    let Some(header_line) = lines.next() else {
        return out;
    };
    let headers: Vec<&str> = header_line.split('\t').collect();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let vals: Vec<&str> = line.split('\t').collect();
        let Some(pid) = vals.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut row = Map::new();
        for (h, v) in headers.iter().zip(vals.iter()).skip(1) {
            row.insert((*h).to_string(), Value::String((*v).trim().to_string()));
        }
        out.insert(pid.to_string(), row);
    }
    out
}

pub(crate) fn derive_bids_filename(
    sub_folder: &str,
    ses_label: Option<&str>,
    task: &str,
    series: Option<&str>,
    orig_fname: &str,
    eff_meta: Option<&Map<String, Value>>,
) -> String {
    if let Some(orig) = eff_meta.and_then(|m| m.get("bids_original_filename").and_then(|v| v.as_str())) {
        if orig.starts_with(sub_folder) {
            return orig.to_string();
        }
    }
    let ext = if orig_fname.ends_with(".nii.gz") {
        ".nii.gz"
    } else if orig_fname.contains('.') {
        // preserve `.bval`, `.bvec`, `.tsv`, etc.
        return match ses_label {
            Some(ses) => format!("{sub_folder}_ses-{ses}_{orig_fname}"),
            None => format!("{sub_folder}_{orig_fname}"),
        };
    } else {
        ""
    };

    let suffix = if task == "segmentation" {
        "dseg".to_string()
    } else if let Some(s) = eff_meta.and_then(|m| m.get("bids_suffix").and_then(|v| v.as_str())) {
        s.to_string()
    } else {
        infer_bids_suffix(orig_fname, series, eff_meta)
    };

    match ses_label {
        Some(ses) => format!("{sub_folder}_ses-{ses}_{suffix}{ext}"),
        None => format!("{sub_folder}_{suffix}{ext}"),
    }
}

fn infer_bids_suffix(
    fname: &str,
    series: Option<&str>,
    eff_meta: Option<&Map<String, Value>>,
) -> String {
    let hint = format!(
        "{} {} {}",
        fname,
        series.unwrap_or(""),
        eff_meta
            .and_then(|m| m.get("SeriesDescription").and_then(|v| v.as_str()))
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    if hint.contains("flair") || hint.contains("t2f") {
        "FLAIR".to_string()
    } else if hint.contains("t1c") || hint.contains("t1ce") {
        "ce-gd_T1w".to_string()
    } else if hint.contains("t1") {
        "T1w".to_string()
    } else if hint.contains("t2") {
        "T2w".to_string()
    } else if hint.contains("dwi") {
        "dwi".to_string()
    } else if hint.contains("bold") {
        "bold".to_string()
    } else if hint.contains("ct") {
        "ct".to_string()
    } else {
        "T1w".to_string()
    }
}

fn build_bids_sidecar_json(eff_meta: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(m) = eff_meta else {
        return out;
    };
    for key in [
        "Manufacturer",
        "ManufacturersModelName",
        "MagneticFieldStrength",
        "FlipAngle",
        "RepetitionTime",
        "EchoTime",
        "InversionTime",
        "PhaseEncodingDirection",
        "SliceTiming",
        "TaskName",
        "SeriesDescription",
        "Modality",
    ] {
        if let Some(v) = m.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if !out.contains_key("RepetitionTime") {
        if let Some(tr_ms) = m.get("RepetitionTimeMs").and_then(|v| v.as_f64()) {
            if let Some(n) = serde_json::Number::from_f64(tr_ms / 1000.0) {
                out.insert("RepetitionTime".to_string(), Value::Number(n));
            }
        }
    }
    if !out.contains_key("EchoTime") {
        if let Some(te_ms) = m.get("EchoTimeMs").and_then(|v| v.as_f64()) {
            if let Some(n) = serde_json::Number::from_f64(te_ms / 1000.0) {
                out.insert("EchoTime".to_string(), Value::Number(n));
            }
        }
    }
    out
}
