#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use dicom_core::value::{PixelFragmentSequence, PrimitiveValue, Value};
use dicom_core::{DataElement, VR};
use dicom_dictionary_std::tags;
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};

use git_med::codecs::affine::Mat4;
use git_med::codecs::dicom::{DicomSliceWriteParams, write_dicom_slice};
use git_med::codecs::nifti::{NiftiDType, NiftiVersion, NiftiVolume};
use git_med::core::init::init_at;
use git_med::smart::segmentation::{SegmentationKeys, SegmentationType};
use git_med::storage::RepoLayout;

/// Initialize a repository in `repo_path` with the given view name.
pub fn init_repo_in(repo_path: &Path, view: &str) -> Result<RepoLayout, String> {
    init_at(repo_path, Some(view))
}

/// Write a minimal valid OME-Zarr v0.4 directory store (`*.ome.zarr/`) with `.zgroup`, `.zattrs`,
/// `0/.zarray`, and `0/0.0` chunk bytes.
pub fn write_minimal_ome_zarr(dir: &Path, name: &str, shape: [usize; 2]) -> std::io::Result<()> {
    fs::create_dir_all(dir.join("0"))?;
    fs::write(dir.join(".zgroup"), br#"{"zarr_format": 2}"#)?;
    let zattrs = serde_json::json!({
        "multiscales": [{
            "version": "0.4",
            "name": name,
            "axes": [
                { "name": "y", "type": "space", "unit": "micrometer" },
                { "name": "x", "type": "space", "unit": "micrometer" }
            ],
            "datasets": [{
                "path": "0",
                "coordinateTransformations": [{ "type": "scale", "scale": [1.0, 1.0] }]
            }]
        }]
    });
    fs::write(
        dir.join(".zattrs"),
        serde_json::to_vec_pretty(&zattrs).unwrap(),
    )?;
    let zarray = serde_json::json!({
        "zarr_format": 2,
        "shape": [shape[0], shape[1]],
        "chunks": [shape[0], shape[1]],
        "dtype": "|u1",
        "compressor": null,
        "fill_value": 0,
        "order": "C",
        "filters": null
    });
    fs::write(
        dir.join("0/.zarray"),
        serde_json::to_vec_pretty(&zarray).unwrap(),
    )?;
    let chunk: Vec<u8> = (0..(shape[0] * shape[1]))
        .map(|i| ((i * 17 + 5) % 251) as u8)
        .collect();
    fs::write(dir.join("0/0.0"), &chunk)?;
    Ok(())
}

/// RAII temporary directory automatically deleted on drop.
pub struct TestTempDir {
    pub path: PathBuf,
}

impl TestTempDir {
    pub fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "git_med_test_{}_{}_{}",
            prefix,
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("failed to create test tempdir");
        Self { path: dir }
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Non-identity oblique RAS 4x4 affine (rotated 15° around Z with anisotropic spacing 0.75 x 0.85 x 2.5 mm).
pub fn oblique_ras_affine() -> Mat4 {
    let theta = 15.0_f64.to_radians();
    let c = theta.cos();
    let s = theta.sin();
    let (sx, sy, sz) = (0.75, 0.85, 2.5);
    [
        [c * sx, -s * sy, 0.0, -45.5],
        [s * sx, c * sy, 0.0, -32.25],
        [0.0, 0.0, sz, 12.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// Create a synthetic 3D NIfTI-1 or NIfTI-2 volume with deterministic integer ramp voxels & oblique affine.
pub fn make_synthetic_nifti(
    version: NiftiVersion,
    dims: [usize; 3],
    affine: Mat4,
    scl_slope: f64,
    scl_inter: f64,
) -> NiftiVolume {
    let [nx, ny, nz] = dims;
    let mut raw = Vec::with_capacity(nx * ny * nz * 2);
    // Column-major NIfTI order: i fastest, then j, then k
    for k in 0..nz {
        for j in 0..ny {
            for i in 0..nx {
                let val = ((i * 7 + j * 13 + k * 29 + 100) % 3000) as i16;
                raw.extend_from_slice(&val.to_le_bytes());
            }
        }
    }
    let mut vol = NiftiVolume::new(
        version,
        vec![nx, ny, nz],
        [0.75, 0.85, 2.5],
        NiftiDType::I16,
        affine,
        raw,
    );
    vol.scl_slope = scl_slope;
    vol.scl_inter = scl_inter;
    vol
}

/// Create a single-layer 3D deterministic mask `(X, Y, Z)` (e.g. BraTS classes 0, 1, 2, 3).
pub fn make_deterministic_3d_mask(dims: [usize; 3], et_val: u8) -> NiftiVolume {
    let [nx, ny, nz] = dims;
    let mut raw = vec![0u8; nx * ny * nz];
    for k in 0..nz {
        for j in 0..ny {
            for i in 0..nx {
                let idx = i + j * nx + k * nx * ny;
                raw[idx] = match (i + j + k) % 5 {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 => et_val,
                    _ => 0,
                };
            }
        }
    }
    NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![nx, ny, nz],
        [1.0, 1.0, 1.0],
        NiftiDType::U8,
        oblique_ras_affine(),
        raw,
    )
}

/// Create a 4D multi-layer deterministic mask `(X, Y, Z, 2)` with `+1D` on `axis = -1`.
pub fn make_multilayer_4d_mask(dims: [usize; 3]) -> NiftiVolume {
    let [nx, ny, nz] = dims;
    let plane_len = nx * ny * nz;
    let mut raw = vec![0u8; plane_len * 2];
    for idx in 0..plane_len {
        raw[idx] = if idx % 3 == 0 { 1 } else { 0 }; // Layer 0: tumor (1)
        raw[plane_len + idx] = if idx % 2 == 0 { 2 } else { 0 }; // Layer 1: white_matter (2)
    }
    NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![nx, ny, nz, 2],
        [1.0, 1.0, 1.0],
        NiftiDType::U8,
        oblique_ras_affine(),
        raw,
    )
}

/// Create a 4D probabilistic mask `(X, Y, Z, 3)` with `axis = -1` probabilities in `[0.0, 1.0]`.
pub fn make_probabilistic_4d_mask(dims: [usize; 3]) -> NiftiVolume {
    let [nx, ny, nz] = dims;
    let plane_len = nx * ny * nz;
    let mut raw = Vec::with_capacity(plane_len * 3 * 4);
    for plane in 0..3 {
        for idx in 0..plane_len {
            let prob: f32 = match plane {
                0 => {
                    if idx % 4 == 0 {
                        0.85
                    } else {
                        0.15
                    }
                } // class 1
                1 => {
                    if idx % 4 == 1 {
                        0.75
                    } else {
                        0.25
                    }
                } // class 2
                _ => {
                    if idx % 2 == 0 {
                        0.60
                    } else {
                        0.10
                    }
                } // class 3
            };
            raw.extend_from_slice(&prob.to_le_bytes());
        }
    }
    NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![nx, ny, nz, 3],
        [1.0, 1.0, 1.0],
        NiftiDType::F32,
        oblique_ras_affine(),
        raw,
    )
}

/// Write a multi-slice oblique 3D DICOM Part 10 series to `series_dir`.
/// Returns `(study_uid, series_uid, sop_uids)` in slice order.
pub fn write_oblique_dicom_series(
    series_dir: &Path,
    patient_id: &str,
    nx: usize,
    ny: usize,
    nz: usize,
) -> (String, String, Vec<String>) {
    fs::create_dir_all(series_dir).unwrap();
    let study_uid = "1.2.826.0.1.3680043.8.498.10001".to_string();
    let series_uid = "1.2.826.0.1.3680043.8.498.20001".to_string();
    let for_uid = "1.2.826.0.1.3680043.8.498.30001".to_string();

    // Oblique LPS orientation (15 deg rotated in XY)
    let theta = 15.0_f64.to_radians();
    let (c, s) = (theta.cos(), theta.sin());
    let iop = [c, s, 0.0, -s, c, 0.0];
    let pixel_spacing = [0.85, 0.75]; // [row_spacing (d_j), col_spacing (d_i)]
    let slice_dz = 2.5;

    let mut sop_uids = Vec::with_capacity(nz);
    for k in 0..nz {
        let sop_uid = format!("1.2.826.0.1.3680043.8.498.9000{}", k + 1);
        sop_uids.push(sop_uid.clone());
        let mut pixels = Vec::with_capacity(nx * ny * 2);
        // DICOM row-major: row j outer, col i inner
        for j in 0..ny {
            for i in 0..nx {
                let val = ((i * 5 + j * 11 + k * 23 + 50) % 2000) as i16;
                pixels.extend_from_slice(&val.to_le_bytes());
            }
        }
        let ipp = [10.0, 20.0, -5.0 + (k as f64) * slice_dz];
        let mut extra = serde_json::Map::new();
        extra.insert("Manufacturer".into(), serde_json::json!("SIEMENS"));
        extra.insert("MagneticFieldStrength".into(), serde_json::json!(3.0));
        extra.insert("RepetitionTimeMs".into(), serde_json::json!(2300.0));
        extra.insert("EchoTimeMs".into(), serde_json::json!(2.98));

        let params = DicomSliceWriteParams {
            patient_id,
            study_instance_uid: &study_uid,
            series_instance_uid: &series_uid,
            sop_instance_uid: &sop_uid,
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.4",
            frame_of_reference_uid: Some(&for_uid),
            modality: "MR",
            series_description: Some("T1w_MPRAGE"),
            instance_number: (k + 1) as i32,
            rows: ny as u16,
            cols: nx as u16,
            dtype: NiftiDType::I16,
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            pixel_spacing,
            slice_thickness: slice_dz,
            spacing_between_slices: slice_dz,
            image_position_patient: ipp,
            image_orientation_patient: iop,
            pixel_bytes_le: &pixels,
            extra_meta: Some(&extra),
        };
        write_dicom_slice(&series_dir.join(format!("slice_{:04}.dcm", k + 1)), &params).unwrap();
    }
    (study_uid, series_uid, sop_uids)
}

/// Write a real pure-Rust lossless HTJ2K (`1.2.840.10008.1.2.4.201`) compressed DICOM Part 10 slice.
/// Returns the ground-truth raw u8 pixel buffer.
pub fn write_htj2k_compressed_dicom(dst_path: &Path, width: u32, height: u32) -> Vec<u8> {
    use openjph_core::codestream::Codestream;
    use openjph_core::file::MemOutfile;
    use openjph_core::types::{Point, Size};

    let mut pixels_u8 = Vec::with_capacity((width * height) as usize);
    let mut pixels_i32 = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let v = ((x * 13 + y * 29 + 17) % 251) as u8;
            pixels_u8.push(v);
            pixels_i32.push(v as i32);
        }
    }

    let mut cs = Codestream::new();
    cs.access_siz_mut()
        .set_image_extent(Point::new(width, height));
    cs.access_siz_mut().set_num_components(1);
    cs.access_siz_mut()
        .set_comp_info(0, Point::new(1, 1), 8, false);
    cs.access_siz_mut().set_tile_size(Size::new(width, height));
    cs.access_cod_mut().set_num_decomposition(1);
    cs.access_cod_mut().set_reversible(true);
    cs.access_cod_mut().set_color_transform(false);
    cs.set_planar(0);

    let mut outfile = MemOutfile::new();
    cs.write_headers(&mut outfile, &[]).unwrap();
    for y in 0..height as usize {
        let start = y * width as usize;
        cs.exchange(&pixels_i32[start..start + width as usize], 0)
            .unwrap();
    }
    cs.flush(&mut outfile).unwrap();
    let j2k_bytes = outfile.get_data().to_vec();

    let mut obj = InMemDicomObject::new_empty();
    let sop_uid = "1.2.826.0.1.3680043.8.498.77777";
    obj.put(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.4"),
    ));
    obj.put(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(sop_uid),
    ));
    obj.put(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("MR"),
    ));
    obj.put(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from("PAT-HTJ2K"),
    ));
    obj.put(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from("1.2.826.0.1.3680043.8.498.77770"),
    ));
    obj.put(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from("1.2.826.0.1.3680043.8.498.77771"),
    ));
    obj.put(DataElement::new(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from("T1w_HTJ2K"),
    ));
    obj.put(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    obj.put(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(1u16),
    ));
    obj.put(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("MONOCHROME2"),
    ));
    obj.put(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(height as u16),
    ));
    obj.put(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(width as u16),
    ));
    obj.put(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(7u16),
    ));
    obj.put(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(0u16),
    ));
    obj.put(DataElement::new(
        tags::PIXEL_SPACING,
        VR::DS,
        PrimitiveValue::from("1.0\\1.0"),
    ));
    obj.put(DataElement::new(
        tags::SLICE_THICKNESS,
        VR::DS,
        PrimitiveValue::from("2.0"),
    ));
    obj.put(DataElement::new(
        tags::IMAGE_POSITION_PATIENT,
        VR::DS,
        PrimitiveValue::from("0.0\\0.0\\0.0"),
    ));
    obj.put(DataElement::new(
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        PrimitiveValue::from("1\\0\\0\\0\\1\\0"),
    ));
    obj.put(DataElement::new(
        tags::PIXEL_DATA,
        VR::OB,
        Value::PixelSequence(PixelFragmentSequence::new(vec![], vec![j2k_bytes])),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax("1.2.840.10008.1.2.4.201") // HTJ2K Lossless
                .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.4")
                .media_storage_sop_instance_uid(sop_uid)
                .implementation_class_uid("2.25.1045791345020260101"),
        )
        .unwrap();
    if let Some(p) = dst_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    file_obj.write_to_file(dst_path).unwrap();
    pixels_u8
}

/// Populate a complete, strictly SMART v0.1.0-rc compliant directory under `root`,
/// returning `(subject_uuid, scan_rel_path, seg_rel_path, zarr_rel_path)`.
pub fn populate_smart_workspace(root: &Path) -> (String, String, String, String) {
    let sub_uuid = "11111111-2222-4333-8444-555555555555".to_string();
    fs::create_dir_all(root).unwrap();
    fs::write(
        root.join("smart.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "smart_version": "0.1.0-rc",
            "name": "synthetic-glioma-study"
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("_meta.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "institution": "Qomra_Test_Hospital",
            "field_strength": 3.0
        }))
        .unwrap(),
    )
    .unwrap();

    // T1w NIfTI-1 scan under data/raw
    let scan_rel = format!("data/raw/{sub_uuid}/study-01/series-t1n/t1n.nii.gz");
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [8, 8, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    vol.write_nii_gz(&root.join(&scan_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    fs::write(
        root.join(format!("{scan_rel}.meta.json")),
        serde_json::to_vec_pretty(&serde_json::json!({
            "Modality": "MR",
            "SeriesDescription": "t1n",
            "brats_case_id": "BraTS-GLI-00001-000",
            "brats_modality": "t1n",
            "bids_suffix": "T1w"
        }))
        .unwrap(),
    )
    .unwrap();

    // Segmentation + segmentation_keys.json
    let seg_keys = SegmentationKeys::brats_default(3);
    let seg_dir = root.join("segmentation");
    fs::create_dir_all(&seg_dir).unwrap();
    fs::write(
        seg_dir.join("segmentation_keys.json"),
        serde_json::to_vec_pretty(&seg_keys).unwrap(),
    )
    .unwrap();
    let seg_rel = format!("segmentation/nnunet/{sub_uuid}/study-01/seg.nii.gz");
    let mask = make_deterministic_3d_mask([8, 8, 4], 3);
    mask.write_nii_gz(&root.join(&seg_rel), Some(NiftiVersion::Nifti1))
        .unwrap();

    // Atomic OME-Zarr pathology slide
    let zarr_rel = format!("data/wsi/{sub_uuid}/study-01/series-he/slide.ome.zarr");
    write_minimal_ome_zarr(&root.join(&zarr_rel), "he_slide", [4, 4]).unwrap();

    (sub_uuid, scan_rel, seg_rel, zarr_rel)
}

/// Populate a compliant BIDS directory under `root`.
pub fn populate_bids_workspace(root: &Path) {
    fs::create_dir_all(root.join("sub-01/ses-01/anat")).unwrap();
    fs::write(
        root.join("dataset_description.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "Name": "Synthetic BIDS MRI",
            "BIDSVersion": "1.9.0",
            "DatasetType": "raw"
        }))
        .unwrap(),
    )
    .unwrap();
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [8, 8, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    vol.write_nii_gz(
        &root.join("sub-01/ses-01/anat/sub-01_ses-01_T1w.nii.gz"),
        Some(NiftiVersion::Nifti1),
    )
    .unwrap();
    fs::write(
        root.join("sub-01/ses-01/anat/sub-01_ses-01_T1w.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "Modality": "MR",
            "MagneticFieldStrength": 3.0,
            "RepetitionTime": 2.3,
            "EchoTime": 0.00298
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Populate a compliant BraTS 2023+ directory under `root`.
pub fn populate_brats_workspace(root: &Path, case_id: &str) {
    let case_dir = root.join(case_id);
    fs::create_dir_all(&case_dir).unwrap();
    let aff = oblique_ras_affine();
    for suffix in ["t1n", "t1c", "t2w", "t2f"] {
        let vol = make_synthetic_nifti(NiftiVersion::Nifti1, [8, 8, 4], aff, 1.0, 0.0);
        vol.write_nii_gz(
            &case_dir.join(format!("{case_id}-{suffix}.nii.gz")),
            Some(NiftiVersion::Nifti1),
        )
        .unwrap();
    }
    let seg = make_deterministic_3d_mask([8, 8, 4], 3);
    seg.write_nii_gz(
        &case_dir.join(format!("{case_id}-seg.nii.gz")),
        Some(NiftiVersion::Nifti1),
    )
    .unwrap();
}

/// Write a real runnable Python custom standard (`acme_cohort`) under `dst_std_dir`.
/// Deliberately prints noisy stdout inside hooks to prove response-file JSON IPC stays clean!
pub fn write_acme_custom_python_standard(dst_std_dir: &Path) {
    fs::create_dir_all(dst_std_dir).unwrap();
    fs::write(
        dst_std_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "api_version": 1,
            "name": "acme_cohort",
            "entrypoint": "converter.py",
            "timeout_secs": 30
        }))
        .unwrap(),
    )
    .unwrap();

    let script = r#"import hashlib
import json
import os
import shutil
import uuid

def _det_uuid4(seed: str) -> str:
    b = bytearray(hashlib.sha256(seed.encode("utf-8")).digest()[:16])
    b[6] = (b[6] & 0x0F) | 0x40
    b[8] = (b[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(b)))

def is_on_standard(workspace_root: str, candidate_files: list[str]) -> dict:
    print("NOISY STDOUT FROM is_on_standard -- MUST NOT BREAK IPC")
    violations = []
    has_manifest = os.path.isfile(os.path.join(workspace_root, "acme_manifest.json"))
    if not has_manifest:
        violations.append({
            "code": "ACME_NO_MANIFEST",
            "path": "acme_manifest.json",
            "rule": "acme_cohort",
            "message": "Missing required acme_manifest.json at root",
            "hint": "Create acme_manifest.json"
        })
    for rel in candidate_files:
        if rel == "acme_manifest.json":
            continue
        if not rel.endswith(".nii.gz"):
            violations.append({
                "code": "ACME_BAD_EXT",
                "path": rel,
                "rule": "acme_cohort",
                "message": f"Expected .nii.gz scan file, got '{rel}'"
            })
    return {"compliant": len(violations) == 0, "violations": violations}

def to_SMART(src_dir: str, dst_dir: str, ctx: dict) -> dict:
    print("NOISY STDOUT FROM to_SMART")
    os.makedirs(dst_dir, exist_ok=True)
    with open(os.path.join(dst_dir, "smart.json"), "w", encoding="utf-8") as f:
        json.dump({"smart_version": "0.1.0-rc", "custom_standard": "acme_cohort"}, f, indent=2)
    written = 1
    for fname in sorted(os.listdir(src_dir)):
        if not fname.endswith(".nii.gz"):
            continue
        case_name = fname[:-len(".nii.gz")]
        sub_uuid = _det_uuid4(f"acme:{case_name}")
        out_dir = os.path.join(dst_dir, "data", "raw", sub_uuid, "study-01", "series-01")
        os.makedirs(out_dir, exist_ok=True)
        out_file = os.path.join(out_dir, "scan.nii.gz")
        shutil.copy2(os.path.join(src_dir, fname), out_file)
        with open(out_file + ".meta.json", "w", encoding="utf-8") as mf:
            json.dump({"acme_case": case_name}, mf, indent=2)
        written += 2
    return {"files_written": written}

def from_SMART(src_dir: str, dst_dir: str, ctx: dict) -> dict:
    print("NOISY STDOUT FROM from_SMART")
    os.makedirs(dst_dir, exist_ok=True)
    cases = []
    for root, _, files in os.walk(src_dir):
        for fn in sorted(files):
            if fn.endswith(".nii.gz"):
                full = os.path.join(root, fn)
                meta_p = full + ".meta.json"
                case_name = None
                if os.path.isfile(meta_p):
                    with open(meta_p, "r", encoding="utf-8") as mf:
                        case_name = json.load(mf).get("acme_case")
                if not case_name:
                    case_name = os.path.basename(os.path.dirname(os.path.dirname(os.path.dirname(full))))
                shutil.copy2(full, os.path.join(dst_dir, f"{case_name}.nii.gz"))
                cases.append(case_name)
    with open(os.path.join(dst_dir, "acme_manifest.json"), "w", encoding="utf-8") as f:
        json.dump({"cases": cases}, f, indent=2)
    return {"files_written": len(cases) + 1}
"#;
    fs::write(dst_std_dir.join("converter.py"), script).unwrap();
}

/// Helper to create custom `SegmentationKeys` cleanly.
pub fn make_seg_keys(
    seg_type: SegmentationType,
    values: &[(&str, &str)],
    layers: Option<Vec<(&str, Vec<i64>)>>,
    composites: Option<Vec<(&str, &str)>>,
) -> SegmentationKeys {
    let mut value = BTreeMap::new();
    for (k, v) in values {
        value.insert((*k).to_string(), (*v).to_string());
    }
    let layers_map = layers.map(|ls| {
        let mut m = BTreeMap::new();
        for (k, ids) in ls {
            m.insert(k.to_string(), ids);
        }
        m
    });
    let comp_map = composites.map(|cs| {
        let mut m = BTreeMap::new();
        for (k, expr) in cs {
            m.insert(k.to_string(), expr.to_string());
        }
        m
    });
    SegmentationKeys {
        seg_type,
        value,
        layers: layers_map,
        composite: comp_map,
        provenance: None,
        ignore: None,
        codes: None,
    }
}
