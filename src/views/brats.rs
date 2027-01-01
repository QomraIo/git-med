use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::codecs::nifti::{NiftiVersion, NiftiVolume, read_nifti_header};
use crate::smart::meta::resolve_effective_meta_on_disk;
use crate::smart::schema::{
    SmartManifest, is_nifti_gz, is_uncompressed_nifti, parse_payload_coordinates,
    subject_label_to_uuid_v4,
};
use crate::smart::segmentation::SegmentationKeys;
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::RepoLayout;
use crate::storage::tree::TreeNode;
use crate::views::bids::BidsStandard;
use crate::views::dicom::{DicomStandard, make_ephemeral_stage};
use crate::views::projection::project_brats_tree;
use crate::views::traits::{
    ConversionReport, ConvertContext, InternalStandard, InternalViewStandard, ProjectedEntry,
    Standard, StandardId, collect_workspace_files, copy_dir_recursive,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BratsModality {
    T1n,
    T1c,
    T2w,
    T2f,
    Seg,
}

impl BratsModality {
    pub fn parse_token(tok: &str) -> Option<(Self, bool)> {
        match tok.to_ascii_lowercase().as_str() {
            "t1n" => Some((Self::T1n, true)),
            "t1" => Some((Self::T1n, false)),
            "t1c" => Some((Self::T1c, true)),
            "t1ce" => Some((Self::T1c, false)),
            "t2w" => Some((Self::T2w, true)),
            "t2" => Some((Self::T2w, false)),
            "t2f" => Some((Self::T2f, true)),
            "flair" => Some((Self::T2f, false)),
            "seg" => Some((Self::Seg, true)),
            _ => None,
        }
    }

    pub fn token(self, legacy_naming: bool) -> &'static str {
        match (self, legacy_naming) {
            (Self::T1n, false) => "t1n",
            (Self::T1n, true) => "t1",
            (Self::T1c, false) => "t1c",
            (Self::T1c, true) => "t1ce",
            (Self::T2w, false) => "t2w",
            (Self::T2w, true) => "t2",
            (Self::T2f, false) => "t2f",
            (Self::T2f, true) => "flair",
            (Self::Seg, _) => "seg",
        }
    }

    pub fn smart_series_name(self) -> &'static str {
        match self {
            Self::T1n => "t1n",
            Self::T1c => "t1c",
            Self::T2w => "t2w",
            Self::T2f => "t2f",
            Self::Seg => "seg",
        }
    }
}

/// Parse `<case><sep><modality>.nii.gz` -> `(case_id, separator, modality, is_modern_token)`.
pub fn parse_brats_filename(fname: &str) -> Option<(String, char, BratsModality, bool)> {
    let stem = fname.strip_suffix(".nii.gz")?;
    for sep in ['-', '_'] {
        if let Some((prefix, tok)) = stem.rsplit_once(sep)
            && !prefix.is_empty()
            && let Some((m, modern)) = BratsModality::parse_token(tok)
        {
            return Some((prefix.to_string(), sep, m, modern));
        }
    }
    None
}

pub struct BratsStandard;

impl Standard for BratsStandard {
    fn id(&self) -> StandardId {
        StandardId::Internal(InternalStandard::Brats)
    }

    fn name(&self) -> &str {
        "BraTS"
    }

    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String> {
        let mut violations = Vec::new();
        let mut case_dims: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        let mut nifti_count = 0usize;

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
            if abs.is_dir() {
                violations.push(ComplianceViolation::new(
                    "BRATS_UNEXPECTED_DIR",
                    rel,
                    "BraTS",
                    "atomic Zarr directories are not valid in BraTS view",
                ));
                continue;
            }
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(fname, "README.md" | "LICENSE" | ".gitignore")
                || fname.ends_with(".csv")
                || fname.ends_with(".json")
            {
                continue;
            }
            if is_uncompressed_nifti(fname) {
                violations.push(
                    ComplianceViolation::new(
                        "BRATS_UNCOMPRESSED_NIFTI",
                        rel,
                        "BraTS + SMART §4",
                        "uncompressed '.nii' is not supported; BraTS requires compressed '.nii.gz'",
                    )
                    .with_hint("Compress the volume to '.nii.gz'"),
                );
                continue;
            }
            if !is_nifti_gz(fname) {
                violations.push(ComplianceViolation::new(
                    "BRATS_INVALID_EXTENSION",
                    rel,
                    "BraTS",
                    format!("unexpected non-NIfTI file '{fname}' in BraTS view"),
                ));
                continue;
            }
            let segs: Vec<&str> = rel_s.split('/').collect();
            if segs.len() < 2 || segs.len() > 3 {
                violations.push(ComplianceViolation::new(
                    "BRATS_INVALID_DEPTH",
                    rel,
                    "BraTS Hierarchy",
                    "BraTS files must reside at '<case>/<case>[-_]<mod>.nii.gz' or '<subject>/<study>/<case>[-_]<mod>.nii.gz'",
                ));
                continue;
            }
            let Some((_, _, modality, _)) = parse_brats_filename(fname) else {
                violations.push(ComplianceViolation::new(
                    "BRATS_INVALID_SUFFIX",
                    rel,
                    "BraTS Naming",
                    format!(
                        "filename '{fname}' does not end in a valid BraTS modality suffix (t1n/t1c/t2w/t2f/seg or t1/t1ce/t2/flair/seg)"
                    ),
                ));
                continue;
            };

            nifti_count += 1;
            // For non-seg volumes, stream ONLY the 540-byte NIfTI header instead of loading full voxel arrays into RAM (H-11)
            let dims = if modality == BratsModality::Seg {
                match NiftiVolume::read_from_path(&abs) {
                    Ok(vol) => {
                        let vals = vol.to_f64_voxels(true);
                        if vals
                            .iter()
                            .any(|&v| !v.is_finite() || v < 0.0 || (v - v.round()).abs() > 1e-4)
                        {
                            violations.push(ComplianceViolation::new(
                                "BRATS_INVALID_SEG_LABELS",
                                rel,
                                "BraTS Segmentation",
                                "BraTS segmentation mask contains negative or non-integer label values",
                            ));
                        }
                        vol.dims
                    }
                    Err(e) => {
                        violations.push(ComplianceViolation::new(
                            "BRATS_CORRUPT_NIFTI",
                            rel,
                            "BraTS NIfTI",
                            format!("failed to parse NIfTI volume: {e}"),
                        ));
                        continue;
                    }
                }
            } else {
                match read_nifti_header(&abs) {
                    Ok(hdr) => hdr.dims,
                    Err(e) => {
                        violations.push(ComplianceViolation::new(
                            "BRATS_CORRUPT_NIFTI",
                            rel,
                            "BraTS NIfTI",
                            format!("failed to parse NIfTI header: {e}"),
                        ));
                        continue;
                    }
                }
            };

            if dims.len() < 3 {
                violations.push(ComplianceViolation::new(
                    "BRATS_NOT_3D",
                    rel,
                    "BraTS Geometry",
                    format!("BraTS volume must be at least 3D (got {:?})", dims),
                ));
                continue;
            }
            let spatial = dims[..3].to_vec();
            let case_dir = rel.parent().unwrap_or(Path::new("")).to_path_buf();
            if let Some(prev) = case_dims.get(&case_dir) {
                if *prev != spatial {
                    violations.push(ComplianceViolation::new(
                        "BRATS_SHAPE_MISMATCH",
                        rel,
                        "BraTS Geometry",
                        format!(
                            "spatial dimensions {:?} do not match sibling modality dimensions {:?} in case '{}'",
                            spatial,
                            prev,
                            case_dir.display()
                        ),
                    ));
                }
            } else {
                case_dims.insert(case_dir, spatial);
            }
        }

        if nifti_count == 0 && violations.is_empty() {
            violations.push(ComplianceViolation::new(
                "BRATS_EMPTY_DATASET",
                ".",
                "BraTS",
                "no valid BraTS '.nii.gz' volumes found to stage",
            ));
        }

        Ok(ComplianceReport::from_violations(
            "BraTS",
            candidate_files.len(),
            violations,
            Vec::new(),
        ))
    }

    /// BraTS -> SMART v0.1.0-rc:
    /// Preserves original NIfTI version (NIfTI-1 or NIfTI-2), scrubs PHI headers for `data/open/`,
    /// records the exact BraTS convention/separator/case-id in `_meta.json` and `.meta.json`,
    /// and writes `segmentation/segmentation_keys.json` matching the detected ET label (`3` vs `4`).
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_smart_dir).map_err(|e| e.to_string())?;
        let mut written = 0usize;

        let files = collect_workspace_files(src_dir).map_err(|e| e.to_string())?;
        let mut detected_legacy = false;
        let mut detected_sep = '-';
        let mut detected_et_label = 3i64;
        let mut has_seg = false;
        let mut wrote_subject_meta: BTreeSet<(String, String, String)> = BTreeSet::new();

        for abs in &files {
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if let Some((_, sep, modality, modern)) = parse_brats_filename(fname) {
                detected_sep = sep;
                if !modern {
                    detected_legacy = true;
                }
                if modality == BratsModality::Seg {
                    has_seg = true;
                    if let Ok(vol) = NiftiVolume::read_from_path(abs) {
                        let vals = vol.to_f64_voxels(true);
                        if vals.iter().any(|&v| (v - 4.0).abs() < 1e-4) {
                            detected_et_label = 4;
                        }
                    }
                }
            }
        }

        fs::write(
            dst_smart_dir.join("smart.json"),
            SmartManifest::default()
                .to_pretty_json()
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        written += 1;

        let mut root_meta = Map::new();
        root_meta.insert(
            "brats_convention".to_string(),
            serde_json::json!({
                "naming": if detected_legacy { "legacy" } else { "brats2023" },
                "separator": detected_sep.to_string(),
                "enhancing_tumor_label": detected_et_label
            }),
        );
        let root_meta_bytes =
            serde_json::to_vec_pretty(&Value::Object(root_meta)).map_err(|e| e.to_string())?;
        fs::write(dst_smart_dir.join("_meta.json"), root_meta_bytes).map_err(|e| e.to_string())?;
        written += 1;

        for abs in &files {
            let Ok(rel) = abs.strip_prefix(src_dir) else {
                continue;
            };
            let rel_s = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let Some((case_prefix, sep, modality, _)) = parse_brats_filename(fname) else {
                continue;
            };
            let segs: Vec<&str> = rel_s.split('/').collect();
            let (subj_label, study_label) = if segs.len() == 3 {
                (segs[0].to_string(), segs[1].to_string())
            } else {
                (segs[0].to_string(), "study_001".to_string())
            };

            let subject_uuid = subject_label_to_uuid_v4(&subj_label);
            let (task, source) = if modality == BratsModality::Seg {
                ("segmentation", "consensus")
            } else {
                ("data", "open")
            };
            let series_name = modality.smart_series_name();

            let subj_dir = dst_smart_dir.join(task).join(source).join(&subject_uuid);
            let series_dir = subj_dir.join(&study_label).join(series_name);
            fs::create_dir_all(&series_dir).map_err(|e| e.to_string())?;

            if wrote_subject_meta.insert((
                task.to_string(),
                source.to_string(),
                subject_uuid.clone(),
            )) {
                let mut sm = Map::new();
                sm.insert(
                    "brats_subject_id".to_string(),
                    Value::String(subj_label.clone()),
                );
                sm.insert(
                    "brats_case_prefix".to_string(),
                    Value::String(case_prefix.clone()),
                );
                sm.insert(
                    "brats_has_study_dir".to_string(),
                    Value::Bool(segs.len() == 3),
                );
                let sm_bytes =
                    serde_json::to_vec_pretty(&Value::Object(sm)).map_err(|e| e.to_string())?;
                fs::write(subj_dir.join("_meta.json"), sm_bytes).map_err(|e| e.to_string())?;
                written += 1;
            }

            let mut vol = NiftiVolume::read_from_path(abs).map_err(|e| e.to_string())?;
            if task == "data" && source == "open" {
                vol.scrub_phi_headers();
            }
            let dst_file = series_dir.join(fname);
            vol.write_nii_gz(&dst_file, Some(vol.version))
                .map_err(|e| e.to_string())?;
            written += 1;

            let mut fmeta = Map::new();
            fmeta.insert(
                "brats_modality".to_string(),
                Value::String(modality.smart_series_name().to_string()),
            );
            fmeta.insert(
                "brats_original_filename".to_string(),
                Value::String(fname.to_string()),
            );
            fmeta.insert(
                "brats_separator".to_string(),
                Value::String(sep.to_string()),
            );
            fmeta.insert("Modality".to_string(), Value::String("MR".to_string()));
            fmeta.insert(
                "SeriesDescription".to_string(),
                Value::String(modality.smart_series_name().to_uppercase()),
            );
            let fm_bytes =
                serde_json::to_vec_pretty(&Value::Object(fmeta)).map_err(|e| e.to_string())?;
            fs::write(series_dir.join(format!("{fname}.meta.json")), fm_bytes)
                .map_err(|e| e.to_string())?;
            written += 1;
        }

        if has_seg {
            let sk = SegmentationKeys::brats_default(detected_et_label);
            fs::create_dir_all(dst_smart_dir.join("segmentation")).map_err(|e| e.to_string())?;
            let sk_bytes = serde_json::to_vec_pretty(&sk).map_err(|e| e.to_string())?;
            fs::write(
                dst_smart_dir.join("segmentation/segmentation_keys.json"),
                sk_bytes,
            )
            .map_err(|e| e.to_string())?;
            written += 1;
        }

        Ok(ConversionReport {
            from_standard: "BraTS".to_string(),
            to_standard: "SMART".to_string(),
            files_written: written,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    /// SMART -> BraTS:
    /// **NEVER modifies any `_meta.json` / `.meta.json` / `segmentation_keys.json`**.
    /// Emits NIfTI-1 `.nii.gz` whenever dims fit `i16::MAX`, else NIfTI-2.
    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;
        let files = collect_workspace_files(src_smart_dir).map_err(|e| e.to_string())?;
        let mut written = 0usize;

        let mut used_paths: BTreeSet<PathBuf> = BTreeSet::new();

        for abs in &files {
            if abs.is_dir() {
                continue;
            }
            let Ok(rel) = abs.strip_prefix(src_smart_dir) else {
                continue;
            };
            let rel_s = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let fname = abs.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !is_nifti_gz(fname) {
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

            let (legacy_naming, sep) = read_brats_convention(eff_meta);
            let subj_dir = eff_meta
                .and_then(|m| m.get("brats_subject_id").and_then(|v| v.as_str()))
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| subject_uuid.clone());
            let has_study_dir = eff_meta
                .and_then(|m| m.get("brats_has_study_dir").and_then(|v| v.as_bool()))
                .unwrap_or(false);

            let out_case_dir = if has_study_dir {
                let st = coords.study.as_deref().unwrap_or("study_001");
                dst_dir.join(&subj_dir).join(st)
            } else {
                dst_dir.join(&subj_dir)
            };
            fs::create_dir_all(&out_case_dir).map_err(|e| e.to_string())?;

            let out_fname = derive_brats_filename(
                &subj_dir,
                &coords.task,
                coords.series.as_deref(),
                fname,
                eff_meta,
                legacy_naming,
                sep,
            );
            let mut dst_file = out_case_dir.join(&out_fname);
            if !used_paths.insert(dst_file.clone()) {
                let stem = out_fname.strip_suffix(".nii.gz").unwrap_or(&out_fname);
                let disambig = format!("{}_{}.nii.gz", coords.source, stem);
                dst_file = out_case_dir.join(disambig);
                used_paths.insert(dst_file.clone());
            }

            let vol = NiftiVolume::read_from_path(abs).map_err(|e| e.to_string())?;
            let target_ver = if vol.fits_nifti1() {
                NiftiVersion::Nifti1
            } else {
                NiftiVersion::Nifti2
            };
            vol.write_nii_gz(&dst_file, Some(target_ver))
                .map_err(|e| e.to_string())?;
            written += 1;
        }

        Ok(ConversionReport {
            from_standard: "SMART".to_string(),
            to_standard: "BraTS".to_string(),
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
        project_brats_tree(layout, smart_tree)
    }
}

impl InternalViewStandard for BratsStandard {
    fn to_dicom(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("brats_to_dicom")?;
        self.to_smart(src_dir, tmp.path(), ctx)?;
        let mut r = DicomStandard.from_smart(tmp.path(), dst_dir, ctx)?;
        r.from_standard = "BraTS".to_string();
        Ok(r)
    }

    fn to_bids(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let tmp = make_ephemeral_stage("brats_to_bids")?;
        self.to_smart(src_dir, tmp.path(), ctx)?;
        let mut r = BidsStandard.from_smart(tmp.path(), dst_dir, ctx)?;
        r.from_standard = "BraTS".to_string();
        Ok(r)
    }

    fn to_brats(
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
            from_standard: "BraTS".to_string(),
            to_standard: "BraTS".to_string(),
            files_written: count,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }
}

pub(crate) fn read_brats_convention(eff_meta: Option<&Map<String, Value>>) -> (bool, char) {
    let conv = eff_meta
        .and_then(|m| m.get("brats_convention"))
        .and_then(|v| v.as_object());
    let legacy = conv
        .and_then(|c| c.get("naming").and_then(|v| v.as_str()))
        .map(|s| s.eq_ignore_ascii_case("legacy"))
        .unwrap_or(false);
    let sep = eff_meta
        .and_then(|m| m.get("brats_separator").and_then(|v| v.as_str()))
        .or_else(|| conv.and_then(|c| c.get("separator").and_then(|v| v.as_str())))
        .and_then(|s| s.chars().next())
        .filter(|&c| c == '-' || c == '_')
        .unwrap_or('-');
    (legacy, sep)
}

pub(crate) fn derive_brats_filename(
    subj_dir: &str,
    task: &str,
    series: Option<&str>,
    orig_fname: &str,
    eff_meta: Option<&Map<String, Value>>,
    legacy_naming: bool,
    sep: char,
) -> String {
    if let Some(orig) =
        eff_meta.and_then(|m| m.get("brats_original_filename").and_then(|v| v.as_str()))
    {
        return orig.to_string();
    }
    let case_prefix = eff_meta
        .and_then(|m| m.get("brats_case_prefix").and_then(|v| v.as_str()))
        .unwrap_or(subj_dir);
    let modality = infer_brats_modality(task, series, orig_fname, eff_meta);
    format!("{case_prefix}{sep}{}.nii.gz", modality.token(legacy_naming))
}

fn infer_brats_modality(
    task: &str,
    series: Option<&str>,
    fname: &str,
    eff_meta: Option<&Map<String, Value>>,
) -> BratsModality {
    if task == "segmentation" {
        return BratsModality::Seg;
    }
    if let Some(tok) = eff_meta.and_then(|m| m.get("brats_modality").and_then(|v| v.as_str()))
        && let Some((m, _)) = BratsModality::parse_token(tok)
    {
        return m;
    }
    let hint = format!(
        "{} {} {}",
        fname,
        series.unwrap_or(""),
        eff_meta
            .and_then(|m| m.get("SeriesDescription").and_then(|v| v.as_str()))
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    if hint.contains("seg") {
        BratsModality::Seg
    } else if hint.contains("flair") || hint.contains("t2f") {
        BratsModality::T2f
    } else if hint.contains("t1c") || hint.contains("ce-gd") || hint.contains("t1ce") {
        BratsModality::T1c
    } else if hint.contains("t2") {
        BratsModality::T2w
    } else {
        BratsModality::T1n
    }
}
