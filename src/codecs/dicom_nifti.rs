use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::codecs::affine::{
    cross3, dicom_to_nifti_ras_affine, dot3, normalize3, ExtractedDicomGeometry,
};
use crate::codecs::dicom::{write_dicom_slice, DicomSliceWriteParams, ParsedDicomSlice};
use crate::codecs::nifti::{NiftiDType, NiftiVersion, NiftiVolume};
use crate::smart::uid::{derive_dicom_uid, resolve_sop_instance_uid, DicomUidProvenance};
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
/// Per user specification:
/// - **DICOM uploads convert to NIfTI-1 if dimensions fit `i16::MAX` (32767), else NIfTI-2.**
/// - Preserves exact `qform`/`sform` RAS+ affine, `scl_slope`/`scl_inter`, and all lossless DICOM tags
///   plus ordered per-slice `SOPInstanceUID`s for exact clinical PACS round-trip.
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

    // Determine total Z slices (supporting single multi-frame DICOM or N single-frame slices)
    let total_z: usize = slices.iter().map(|s| s.num_frames).sum();
    let nx = first_cols;
    let ny = first_rows;
    let bpv = first_dtype.bytes_per_voxel();
    let frame_bytes = nx * ny * bpv;

    // Pack into NIfTI Fortran order `(X=col, Y=row, Z=slice)` where voxel(x, y, z) is at `(z*ny + y)*nx + x`
    // Note: DICOM row-major slice has pixel(row=y, col=x) at `y*nx + x` — identical layout per slice!
    let mut data_le = Vec::with_capacity(frame_bytes * total_z);
    for s in &slices {
        data_le.extend_from_slice(&s.pixel_bytes_le[..frame_bytes * s.num_frames]);
    }

    let first_ipp = slices[0].image_position_patient;
    let last_ipp = (slices.len() > 1).then(|| slices.last().unwrap().image_position_patient);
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

    // User's locked NIfTI version rule: DICOM uploads -> NIfTI-1 if dims fit i16::MAX, else NIfTI-2
    let dims = vec![nx, ny, total_z];
    let version = if dims.iter().all(|&d| d <= i16::MAX as usize) {
        NiftiVersion::Nifti1
    } else {
        NiftiVersion::Nifti2
    };

    let mut volume = NiftiVolume::new(version, dims, pixdim_xyz, first_dtype, affine, data_le);
    volume.scl_slope = slices[0].rescale_slope;
    volume.scl_inter = slices[0].rescale_intercept;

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
    if let Some(tr_ms) = sidecar_meta.get("RepetitionTimeMs").and_then(|v| v.as_f64()) {
        if let Some(n) = serde_json::Number::from_f64(tr_ms / 1000.0) {
            sidecar_meta.insert("RepetitionTime".to_string(), JsonValue::Number(n));
        }
    }
    if let Some(te_ms) = sidecar_meta.get("EchoTimeMs").and_then(|v| v.as_f64()) {
        if let Some(n) = serde_json::Number::from_f64(te_ms / 1000.0) {
            sidecar_meta.insert("EchoTime".to_string(), JsonValue::Number(n));
        }
    }
    sidecar_meta.insert(
        "dicom_uid_provenance".to_string(),
        serde_json::to_value(&uid_provenance).unwrap(),
    );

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
    let n_extra: usize = vol.dims.iter().skip(3).copied().product::<usize>().max(1);
    let total_slices = nz * n_extra;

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
    let series_desc = effective_meta
        .and_then(|m| m.get("SeriesDescription").and_then(|v| v.as_str()));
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
                derive_dicom_uid(effective_commit, canonical_smart_path, "study", None, deid_salt)
            })
    } else {
        derive_dicom_uid(effective_commit, canonical_smart_path, "study", None, deid_salt)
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
                derive_dicom_uid(effective_commit, canonical_smart_path, "series", None, deid_salt)
            })
    } else {
        derive_dicom_uid(effective_commit, canonical_smart_path, "series", None, deid_salt)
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
                derive_dicom_uid(effective_commit, canonical_smart_path, "for", None, deid_salt)
            })
    } else {
        derive_dicom_uid(effective_commit, canonical_smart_path, "for", None, deid_salt)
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
    let slice_len = nx * ny * bpv;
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
        let slice_bytes = &out_bytes[slice_idx * slice_len..(slice_idx + 1) * slice_len];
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
                rows: ny as u16,
                cols: nx as u16,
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
            if v < vmin { vmin = v; }
            if v > vmax { vmax = v; }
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
