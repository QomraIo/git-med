use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::codecs::affine::{
    ExtractedDicomGeometry, cross3, dicom_to_nifti_ras_affine, dot3, normalize3,
};
use crate::codecs::dicom::{DicomSliceWriteParams, ParsedDicomSlice, write_dicom_slice};
use crate::codecs::nifti::{NiftiDType, NiftiVersion, NiftiVolume};
use crate::smart::uid::{DicomUidProvenance, derive_dicom_uid, resolve_sop_instance_uid};
use crate::storage::hash::{LfsHash, ObjectHash};

/// Output of stacking a DICOM series into a 3D/4D NIfTI volume + lossless metadata sidecar.
#[derive(Debug, Clone)]
pub struct StackedSeries {
    pub volume: NiftiVolume,
    pub sidecar_meta: Map<String, JsonValue>,
    pub uid_provenance: DicomUidProvenance,
    pub patient_id: String,
    pub study_uid: String,
    pub series_uid: String,
    pub modality: String,
    pub series_description: Option<String>,
}

/// Stack 1+ DICOM slices belonging to the same series into a geometrically exact 3D NIfTI volume.
///
/// - Converts to NIfTI-1 if dimensions fit `i16::MAX` (32767), else NIfTI-2.
/// - Preserves exact `qform`/`sform` RAS+ affine, `scl_slope`/`scl_inter`, and all lossless DICOM tags
///   plus ordered per-slice `SOPInstanceUID`s for exact clinical PACS round-trip.
/// - When per-slice `RescaleSlope` / `RescaleIntercept` vary across slices (e.g. PET / dynamic MR),
///   normalizes voxels to `f32` physical units (`scl_slope = 1.0`, `scl_inter = 0.0`).
pub fn dicom_series_to_nifti(mut slices: Vec<ParsedDicomSlice>) -> Result<StackedSeries, String> {
    if slices.is_empty() {
        return Err("cannot stack empty DICOM series".to_string());
    }

    // Validate uniform geometry & unique SOPInstanceUIDs within the series
    let first_rows = slices[0].rows;
    let first_cols = slices[0].cols;
    let first_dtype = slices[0].dtype;
    let first_series = slices[0].series_instance_uid.clone();
    let mut seen_sops = HashSet::new();
    for s in &slices {
        if s.series_instance_uid != first_series {
            return Err(format!(
                "mismatched SeriesInstanceUID '{}' != '{}' inside series",
                s.series_instance_uid, first_series
            ));
        }
        if !seen_sops.insert(s.sop_instance_uid.clone()) {
            return Err(format!(
                "duplicate SOPInstanceUID '{}' within series '{}'",
                s.sop_instance_uid, first_series
            ));
        }
        if s.rows != first_rows || s.cols != first_cols {
            return Err(format!(
                "slice dimension mismatch ({}x{} vs {}x{}) in series '{}'",
                s.rows, s.cols, first_rows, first_cols, first_series
            ));
        }
        if s.dtype != first_dtype {
            return Err(format!(
                "mixed pixel datatypes ({:?} vs {:?}) in series '{}'",
                s.dtype, first_dtype, first_series
            ));
        }
    }

    // Sort slices spatially by projection along slice normal `n = r x c` (fallback: InstanceNumber)
    let iop0 = slices[0].image_orientation_patient;
    let r = normalize3([iop0[0], iop0[1], iop0[2]]);
    let c = normalize3([iop0[3], iop0[4], iop0[5]]);
    let n = normalize3(cross3(r, c));

    slices.sort_by(|a, b| {
        let pa = dot3(a.image_position_patient, n);
        let pb = dot3(b.image_position_patient, n);
        pa.partial_cmp(&pb)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.instance_number.cmp(&b.instance_number))
            .then_with(|| a.sop_instance_uid.cmp(&b.sop_instance_uid))
    });

    // Determine total Z slices with overflow protection
    let total_z: usize = slices
        .iter()
        .try_fold(0usize, |acc, s| acc.checked_add(s.num_frames))
        .ok_or_else(|| "DICOM total slice count overflow".to_string())?;
    let nx = first_cols;
    let ny = first_rows;
    let bpv = first_dtype.bytes_per_voxel();
    let frame_voxels = nx
        .checked_mul(ny)
        .ok_or_else(|| "DICOM frame voxel count overflow".to_string())?;
    let frame_bytes = frame_voxels
        .checked_mul(bpv)
        .ok_or_else(|| "DICOM frame byte size overflow".to_string())?;

    let s0_slope = slices[0].rescale_slope;
    let s0_inter = slices[0].rescale_intercept;
    let varying_rescale = slices.iter().any(|s| {
        (s.rescale_slope - s0_slope).abs() > 1e-6 || (s.rescale_intercept - s0_inter).abs() > 1e-6
    });

    let (vol_dtype, data_le, vol_slope, vol_inter) = if varying_rescale {
        // Normalize per-slice varying rescale slope/intercept into f32 physical units
        let total_voxels = frame_voxels
            .checked_mul(total_z)
            .ok_or_else(|| "DICOM volume voxel count overflow".to_string())?;
        let total_f32_bytes = total_voxels
            .checked_mul(4)
            .ok_or_else(|| "DICOM f32 volume byte size overflow".to_string())?;
        let mut out_f32 = Vec::with_capacity(total_f32_bytes);
        for s in &slices {
            let needed = frame_bytes
                .checked_mul(s.num_frames)
                .ok_or_else(|| "DICOM slice byte length overflow".to_string())?;
            if s.pixel_bytes_le.len() < needed {
                return Err(format!(
                    "DICOM slice '{}' pixel buffer too short ({} < {})",
                    s.sop_instance_uid,
                    s.pixel_bytes_le.len(),
                    needed
                ));
            }
            let slope = if s.rescale_slope.is_finite() && s.rescale_slope != 0.0 {
                s.rescale_slope
            } else {
                1.0
            };
            let inter = if s.rescale_intercept.is_finite() {
                s.rescale_intercept
            } else {
                0.0
            };
            for chunk in s.pixel_bytes_le[..needed].chunks_exact(bpv) {
                let raw = decode_slice_scalar_le(first_dtype, chunk);
                let phys = (raw * slope + inter) as f32;
                out_f32.extend_from_slice(&phys.to_le_bytes());
            }
        }
        (NiftiDType::F32, out_f32, 1.0, 0.0)
    } else {
        // Uniform scaling: pack bit-exact integer voxels in NIfTI Fortran order
        let total_bytes = frame_bytes
            .checked_mul(total_z)
            .ok_or_else(|| "DICOM stacked volume byte size overflow".to_string())?;
        let mut out_le = Vec::with_capacity(total_bytes);
        for s in &slices {
            let needed = frame_bytes
                .checked_mul(s.num_frames)
                .ok_or_else(|| "DICOM slice byte length overflow".to_string())?;
            if s.pixel_bytes_le.len() < needed {
                return Err(format!(
                    "DICOM slice '{}' pixel buffer too short ({} < {})",
                    s.sop_instance_uid,
                    s.pixel_bytes_le.len(),
                    needed
                ));
            }
            out_le.extend_from_slice(&s.pixel_bytes_le[..needed]);
        }
        (first_dtype, out_le, s0_slope, s0_inter)
    };

    let first_ipp = slices[0].image_position_patient;
    let last_ipp = if slices.len() > 1 {
        slices.last().map(|s| s.image_position_patient)
    } else {
        None
    };
    let fallback_dz = slices[0]
        .spacing_between_slices
        .unwrap_or(slices[0].slice_thickness);

    let (affine, pixdim_xyz) = dicom_to_nifti_ras_affine(
        iop0,
        slices[0].pixel_spacing,
        first_ipp,
        last_ipp,
        total_z,
        fallback_dz,
    );

    // Locked NIfTI version rule: DICOM uploads -> NIfTI-1 if dims fit i16::MAX, else NIfTI-2
    let dims = vec![nx, ny, total_z];
    let version = if dims.iter().all(|&d| d <= i16::MAX as usize) {
        NiftiVersion::Nifti1
    } else {
        NiftiVersion::Nifti2
    };

    let mut volume = NiftiVolume::new(version, dims, pixdim_xyz, vol_dtype, affine, data_le);
    volume.scl_slope = vol_slope;
    volume.scl_inter = vol_inter;

    // Compute canonical deterministic `.nii.gz` BLAKE3 hash for clinical SOP UID provenance
    let nii_gz_bytes = volume
        .to_nii_gz_bytes(Some(version))
        .map_err(|e| format!("failed to compress NIfTI volume: {e}"))?;
    let content_blake3 = LfsHash::hash_bytes(&nii_gz_bytes);

    let original_sops: Vec<String> = slices.iter().map(|s| s.sop_instance_uid.clone()).collect();
    let uid_provenance = DicomUidProvenance {
        original_sop_instance_uids: original_sops,
        original_content_blake3: Some(content_blake3),
        origin_commit: None,
        study_instance_uid: Some(slices[0].study_instance_uid.clone()),
        series_instance_uid: Some(slices[0].series_instance_uid.clone()),
        frame_of_reference_uid: slices[0].frame_of_reference_uid.clone(),
    };

    let mut sidecar_meta = slices[0].tags_json.clone();
    // Add BIDS-standard seconds alongside DICOM ms for lossless cross-view conversion
    if let Some(tr_ms) = sidecar_meta
        .get("RepetitionTimeMs")
        .and_then(|v| v.as_f64())
        && let Some(n) = serde_json::Number::from_f64(tr_ms / 1000.0)
    {
        sidecar_meta.insert("RepetitionTime".to_string(), JsonValue::Number(n));
    }
    if let Some(te_ms) = sidecar_meta.get("EchoTimeMs").and_then(|v| v.as_f64())
        && let Some(n) = serde_json::Number::from_f64(te_ms / 1000.0)
    {
        sidecar_meta.insert("EchoTime".to_string(), JsonValue::Number(n));
    }
    let prov_val = serde_json::to_value(&uid_provenance)
        .map_err(|e| format!("failed to serialize DICOM UID provenance: {e}"))?;
    sidecar_meta.insert("dicom_uid_provenance".to_string(), prov_val);

    Ok(StackedSeries {
        volume,
        sidecar_meta,
        uid_provenance,
        patient_id: slices[0].patient_id.clone(),
        study_uid: slices[0].study_instance_uid.clone(),
        series_uid: slices[0].series_instance_uid.clone(),
        modality: slices[0].modality.clone(),
        series_description: slices[0].series_description.clone(),
    })
}

#[inline]
fn decode_slice_scalar_le(dtype: NiftiDType, chunk: &[u8]) -> f64 {
    match dtype {
        NiftiDType::U8 => chunk[0] as f64,
        NiftiDType::I8 => (chunk[0] as i8) as f64,
        NiftiDType::I16 => i16::from_le_bytes([chunk[0], chunk[1]]) as f64,
        NiftiDType::U16 => u16::from_le_bytes([chunk[0], chunk[1]]) as f64,
        NiftiDType::I32 => i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::U32 => u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::I64 => i64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]) as f64,
        NiftiDType::U64 => u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]) as f64,
        NiftiDType::F32 => f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64,
        NiftiDType::F64 => f64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]),
    }
}

/// Unstack a NIfTI-1/NIfTI-2 `.nii.gz` volume into a standards-compliant 3D DICOM Part 10 series,
/// preserving exact RAS->LPS slice geometry, rescale slope/intercept, lossless metadata tags,
/// and SMART `SOPInstanceUID` rules.
pub fn nifti_to_dicom_series(
    nifti_path: &Path,
    dst_series_dir: &Path,
    canonical_smart_path: &str,
    subject_id: &str,
    effective_commit: &ObjectHash,
    effective_meta: Option<&Map<String, JsonValue>>,
    deid_salt: Option<&[u8]>,
) -> Result<Vec<PathBuf>, String> {
    let vol = NiftiVolume::read_from_path(nifti_path)
        .map_err(|e| format!("failed to read NIfTI '{}': {e}", nifti_path.display()))?;
    let current_blake3 = LfsHash::hash_file(nifti_path)
        .map_err(|e| format!("failed to BLAKE3-hash '{}': {e}", nifti_path.display()))?;

    let nx = *vol.dims.first().unwrap_or(&1);
    let ny = *vol.dims.get(1).unwrap_or(&1);
    let nz = *vol.dims.get(2).unwrap_or(&1);
    let rows_u16 = u16::try_from(ny).map_err(|_| {
        format!(
            "NIfTI height {ny} exceeds DICOM Rows u16::MAX ({})",
            u16::MAX
        )
    })?;
    let cols_u16 = u16::try_from(nx).map_err(|_| {
        format!(
            "NIfTI width {nx} exceeds DICOM Columns u16::MAX ({})",
            u16::MAX
        )
    })?;
    let n_extra: usize = vol
        .dims
        .iter()
        .skip(3)
        .copied()
        .try_fold(1usize, |acc, d| acc.checked_mul(d))
        .ok_or_else(|| "NIfTI higher-dimension extent overflow".to_string())?
        .max(1);
    let total_slices = nz
        .checked_mul(n_extra)
        .ok_or_else(|| "DICOM total slice count overflow".to_string())?;

    let geom = ExtractedDicomGeometry::from_nifti_ras(&vol.affine);
    let provenance: Option<DicomUidProvenance> = effective_meta
        .and_then(|m| m.get("dicom_uid_provenance"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let patient_id = effective_meta
        .and_then(|m| m.get("PatientID").and_then(|v| v.as_str()))
        .unwrap_or(subject_id);
    let modality = effective_meta
        .and_then(|m| m.get("Modality").and_then(|v| v.as_str()))
        .unwrap_or("MR");
    let series_desc =
        effective_meta.and_then(|m| m.get("SeriesDescription").and_then(|v| v.as_str()));
    let sop_class_uid = effective_meta
        .and_then(|m| m.get("SOPClassUID").and_then(|v| v.as_str()))
        .unwrap_or(match modality {
            "CT" => "1.2.840.10008.5.1.4.1.1.2",
            "SEG" => "1.2.840.10008.5.1.4.1.1.66.4",
            _ => "1.2.840.10008.5.1.4.1.1.4",
        });

    let study_uid = if deid_salt.is_none() {
        provenance
            .as_ref()
            .and_then(|p| p.study_instance_uid.clone())
            .or_else(|| {
                effective_meta
                    .and_then(|m| m.get("StudyInstanceUID").and_then(|v| v.as_str()))
                    .map(String::from)
            })
            .unwrap_or_else(|| {
                derive_dicom_uid(
                    effective_commit,
                    canonical_smart_path,
                    "study",
                    None,
                    deid_salt,
                )
            })
    } else {
        derive_dicom_uid(
            effective_commit,
            canonical_smart_path,
            "study",
            None,
            deid_salt,
        )
    };

    let series_uid = if deid_salt.is_none() {
        provenance
            .as_ref()
            .and_then(|p| p.series_instance_uid.clone())
            .or_else(|| {
                effective_meta
                    .and_then(|m| m.get("SeriesInstanceUID").and_then(|v| v.as_str()))
                    .map(String::from)
            })
            .unwrap_or_else(|| {
                derive_dicom_uid(
                    effective_commit,
                    canonical_smart_path,
                    "series",
                    None,
                    deid_salt,
                )
            })
    } else {
        derive_dicom_uid(
            effective_commit,
            canonical_smart_path,
            "series",
            None,
            deid_salt,
        )
    };

    let for_uid = if deid_salt.is_none() {
        provenance
            .as_ref()
            .and_then(|p| p.frame_of_reference_uid.clone())
            .or_else(|| {
                effective_meta
                    .and_then(|m| m.get("FrameOfReferenceUID").and_then(|v| v.as_str()))
                    .map(String::from)
            })
            .unwrap_or_else(|| {
                derive_dicom_uid(
                    effective_commit,
                    canonical_smart_path,
                    "for",
                    None,
                    deid_salt,
                )
            })
    } else {
        derive_dicom_uid(
            effective_commit,
            canonical_smart_path,
            "for",
            None,
            deid_salt,
        )
    };

    // Prepare pixel storage: native integer types pass through bit-exact!
    // Floating-point NIfTI volumes (e.g., f32/f64) quantize cleanly into i16 with exact linear RescaleSlope/Intercept.
    let (out_dtype, out_bytes, out_slope, out_inter) = match vol.dtype {
        NiftiDType::U8 | NiftiDType::I8 | NiftiDType::U16 | NiftiDType::I16 => {
            let (s, i) = vol.effective_scaling();
            (vol.dtype, vol.data_le.clone(), s, i)
        }
        _ => quantize_to_i16_with_rescale(&vol),
    };

    let bpv = out_dtype.bytes_per_voxel();
    let slice_len = nx
        .checked_mul(ny)
        .and_then(|v| v.checked_mul(bpv))
        .ok_or_else(|| "DICOM slice buffer size overflow".to_string())?;
    let required_bytes = slice_len
        .checked_mul(total_slices)
        .ok_or_else(|| "DICOM total pixel byte size overflow".to_string())?;
    if out_bytes.len() < required_bytes {
        return Err(format!(
            "NIfTI pixel buffer too short for DICOM export ({} < {})",
            out_bytes.len(),
            required_bytes
        ));
    }

    std::fs::create_dir_all(dst_series_dir)
        .map_err(|e| format!("failed to create DICOM series dir: {e}"))?;

    let mut written = Vec::with_capacity(total_slices);
    for slice_idx in 0..total_slices {
        let z_idx = slice_idx % nz.max(1);
        let ipp = geom.ipp_for_slice(z_idx);
        let sop_uid = resolve_sop_instance_uid(
            provenance.as_ref(),
            &current_blake3,
            effective_commit,
            canonical_smart_path,
            slice_idx,
            deid_salt,
        );
        let start = slice_idx * slice_len;
        let slice_bytes = &out_bytes[start..start + slice_len];
        let fname = format!("slice_{:04}.dcm", slice_idx + 1);
        let out_file = dst_series_dir.join(&fname);

        write_dicom_slice(
            &out_file,
            &DicomSliceWriteParams {
                patient_id,
                study_instance_uid: &study_uid,
                series_instance_uid: &series_uid,
                sop_instance_uid: &sop_uid,
                sop_class_uid,
                frame_of_reference_uid: Some(&for_uid),
                modality,
                series_description: series_desc,
                instance_number: (slice_idx + 1) as i32,
                rows: rows_u16,
                cols: cols_u16,
                dtype: out_dtype,
                rescale_slope: out_slope,
                rescale_intercept: out_inter,
                pixel_spacing: geom.pixel_spacing,
                slice_thickness: geom.slice_spacing,
                spacing_between_slices: geom.slice_spacing,
                image_position_patient: ipp,
                image_orientation_patient: geom.iop,
                pixel_bytes_le: slice_bytes,
                extra_meta: effective_meta,
            },
        )
        .map_err(|e| format!("failed writing DICOM slice '{}': {e}", out_file.display()))?;
        written.push(out_file);
    }

    Ok(written)
}

fn quantize_to_i16_with_rescale(vol: &NiftiVolume) -> (NiftiDType, Vec<u8>, f64, f64) {
    let vals = vol.to_f64_voxels(true);
    let mut vmin = f64::INFINITY;
    let mut vmax = f64::NEG_INFINITY;
    for &v in &vals {
        if v.is_finite() {
            if v < vmin {
                vmin = v;
            }
            if v > vmax {
                vmax = v;
            }
        }
    }
    if !vmin.is_finite() || !vmax.is_finite() || (vmax - vmin).abs() < 1e-12 {
        let base = if vmin.is_finite() { vmin } else { 0.0 };
        let bytes = vec![0u8; vals.len() * 2];
        return (NiftiDType::I16, bytes, 1.0, base);
    }
    let range = vmax - vmin;
    let slope = range / 60000.0;
    let inter = vmin + 30000.0 * slope;
    let mut out = Vec::with_capacity(vals.len() * 2);
    for &v in &vals {
        let q = if v.is_finite() {
            ((v - inter) / slope).round().clamp(-30000.0, 30000.0) as i16
        } else {
            0i16
        };
        out.extend_from_slice(&q.to_le_bytes());
    }
    (NiftiDType::I16, out, slope, inter)
}
