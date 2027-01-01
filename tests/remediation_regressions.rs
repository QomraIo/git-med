mod common;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{
    TestTempDir, init_repo_in, make_deterministic_3d_mask, make_multilayer_4d_mask,
    make_probabilistic_4d_mask, make_seg_keys, make_synthetic_nifti, oblique_ras_affine,
    populate_bids_workspace, populate_brats_workspace, populate_smart_workspace,
    write_minimal_ome_zarr, write_oblique_dicom_series,
};
use dicom_dictionary_std::tags;
use dicom_object::open_file;

use git_med::codecs::dicom::{DicomSliceWriteParams, read_dicom_slice, write_dicom_slice};
use git_med::codecs::dicom_nifti::dicom_series_to_nifti;
use git_med::codecs::nifti::{NiftiDType, NiftiVersion, NiftiVolume};
use git_med::core::add::{AddError, add_in};
use git_med::core::clone::clone_repo_in;
use git_med::core::commit::commit_in;
use git_med::core::download::download_paths_in;
use git_med::core::env_config::{DEFAULT_BASE_URL, USER_AGENT, resolve_author};
use git_med::core::purge::purge_path_with_hashes_in;
use git_med::core::view::{convert_dirs_with_salt, switch_view_in};
use git_med::smart::mix::{ConflictStrategy, MixSource, mix_commits};
use git_med::smart::segmentation::{SegmentationKeys, SegmentationType};
use git_med::smart::validator::validate_smart_workspace;
use git_med::storage::RepoLayout;
use git_med::storage::commit::{collect_objects_for_wants, load_tree_from_commit, resolve_head};
use git_med::storage::hash::LfsHash;
use git_med::storage::lfs::{LfsKind, is_lfs_purged, lfs_raw_path};
use git_med::storage::lfs_tree::collect_lfs_tree_hashes;
use git_med::storage::packfile::create_packfile_bytes;
use git_med::storage::tree::TreeNode;
use git_med::views::materialize_tree_into_view;
use git_med::views::projection::project_dicom_tree;
use git_med::views::traits::{ConvertContext, ViewMap, collect_workspace_files};

fn find_files_with_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for f in collect_workspace_files(dir).unwrap() {
        if f.is_file()
            && f.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(ext))
        {
            out.push(f);
        }
    }
    out.sort();
    out
}

#[test]
fn b01_segmentation_schema_provenance_dims_and_value_enforcement() {
    let sub = "11111111-2222-4333-8444-555555555555";

    // 1. Segmentation .nii.gz without any segmentation_keys*.json MUST fail
    let no_keys = TestTempDir::new("b01_no_keys");
    fs::write(
        no_keys.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    let mask_rel = format!("segmentation/nnunet/{sub}/study-01/mask.nii.gz");
    make_deterministic_3d_mask([4, 4, 2], 3)
        .write_nii_gz(&no_keys.join(&mask_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    let files = collect_workspace_files(&no_keys.path).unwrap();
    let rep = validate_smart_workspace(&no_keys.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_MISSING_SEG_KEYS"),
        "expected SMART_MISSING_SEG_KEYS, got: {:?}",
        rep.violations
    );

    // 2. Scoped segmentation_keys_<id>.json missing/bad provenance MUST fail
    let bad_prov = TestTempDir::new("b01_bad_prov");
    fs::write(
        bad_prov.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_prov.join("segmentation")).unwrap();
    let mut scoped_sk = SegmentationKeys::brats_default(3);
    scoped_sk.provenance = Some("not-a-valid-provenance".to_string());
    fs::write(
        bad_prov.join("segmentation/segmentation_keys_ab12cd34.json"),
        serde_json::to_vec_pretty(&scoped_sk).unwrap(),
    )
    .unwrap();
    let files = collect_workspace_files(&bad_prov.path).unwrap();
    let rep = validate_smart_workspace(&bad_prov.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_SEG_INVALID_PROVENANCE"),
        "expected SMART_SEG_INVALID_PROVENANCE, got: {:?}",
        rep.violations
    );

    // 3. Single-layer deterministic mask with bogus trailing 4D dim `(4,4,2,1)` MUST fail
    let bad_dims = TestTempDir::new("b01_bad_dims");
    fs::write(
        bad_dims.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_dims.join("segmentation")).unwrap();
    fs::write(
        bad_dims.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&SegmentationKeys::brats_default(3)).unwrap(),
    )
    .unwrap();
    let bogus_4d = NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![4, 4, 2, 1],
        [1.0, 1.0, 1.0],
        NiftiDType::U8,
        oblique_ras_affine(),
        vec![0u8; 32],
    );
    bogus_4d
        .write_nii_gz(&bad_dims.join(&mask_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    let files = collect_workspace_files(&bad_dims.path).unwrap();
    let rep = validate_smart_workspace(&bad_dims.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_SEG_TENSOR_DIMS"),
        "expected SMART_SEG_TENSOR_DIMS, got: {:?}",
        rep.violations
    );

    // 4. Deterministic mask with non-integer float value 1.5 MUST fail
    let bad_det_val = TestTempDir::new("b01_bad_det_val");
    fs::write(
        bad_det_val.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_det_val.join("segmentation")).unwrap();
    fs::write(
        bad_det_val.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&SegmentationKeys::brats_default(3)).unwrap(),
    )
    .unwrap();
    let mut raw_f32 = Vec::new();
    for i in 0..32 {
        let v: f32 = if i == 5 { 1.5 } else { 1.0 };
        raw_f32.extend_from_slice(&v.to_le_bytes());
    }
    NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![4, 4, 2],
        [1.0, 1.0, 1.0],
        NiftiDType::F32,
        oblique_ras_affine(),
        raw_f32,
    )
    .write_nii_gz(&bad_det_val.join(&mask_rel), Some(NiftiVersion::Nifti1))
    .unwrap();
    let files = collect_workspace_files(&bad_det_val.path).unwrap();
    let rep = validate_smart_workspace(&bad_det_val.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_SEG_INVALID_VALUES"),
        "expected SMART_SEG_INVALID_VALUES, got: {:?}",
        rep.violations
    );

    // 5. Probabilistic mask with out-of-range value `1.5` or `NaN` MUST fail
    let bad_prob = TestTempDir::new("b01_bad_prob");
    fs::write(
        bad_prob.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_prob.join("segmentation")).unwrap();
    let prob_sk = make_seg_keys(
        SegmentationType::Probabilistic,
        &[("1", "a"), ("2", "b"), ("3", "c")],
        None,
        None,
    );
    fs::write(
        bad_prob.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&prob_sk).unwrap(),
    )
    .unwrap();
    let mut bad_prob_raw = Vec::with_capacity(32 * 3 * 4);
    for idx in 0..(32 * 3) {
        let v: f32 = if idx == 7 { 1.5 } else { 0.4 };
        bad_prob_raw.extend_from_slice(&v.to_le_bytes());
    }
    NiftiVolume::new(
        NiftiVersion::Nifti1,
        vec![4, 4, 2, 3],
        [1.0, 1.0, 1.0],
        NiftiDType::F32,
        oblique_ras_affine(),
        bad_prob_raw,
    )
    .write_nii_gz(&bad_prob.join(&mask_rel), Some(NiftiVersion::Nifti1))
    .unwrap();
    let files = collect_workspace_files(&bad_prob.path).unwrap();
    let rep = validate_smart_workspace(&bad_prob.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_SEG_INVALID_PROBABILITY"),
        "expected SMART_SEG_INVALID_PROBABILITY for prob > 1.0, got: {:?}",
        rep.violations
    );

    // 6. Valid 4D multi-layer + valid 4D probabilistic with valid scoped provenance PASSES!
    let good = TestTempDir::new("b01_good");
    fs::write(good.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    fs::create_dir_all(good.join("segmentation")).unwrap();
    let multi_sk = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "tumor"), ("2", "wm")],
        Some(vec![("0", vec![1]), ("1", vec![2])]),
        None,
    );
    fs::write(
        good.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&multi_sk).unwrap(),
    )
    .unwrap();
    let mut scoped_prob = prob_sk;
    scoped_prob.provenance = Some(format!("org/prob@main#{}", "a".repeat(64)));
    fs::write(
        good.join("segmentation/segmentation_keys_ab12cd34.json"),
        serde_json::to_vec_pretty(&scoped_prob).unwrap(),
    )
    .unwrap();
    let prob_rel = format!("segmentation/prob/{sub}/study-01/prob.nii.gz");
    fs::write(
        good.join("segmentation/segmentation_keys_ab12cd34.json.relations.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "targets": [prob_rel]
        }))
        .unwrap(),
    )
    .unwrap();
    make_multilayer_4d_mask([4, 4, 2])
        .write_nii_gz(&good.join(&mask_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    make_probabilistic_4d_mask([4, 4, 2])
        .write_nii_gz(&good.join(&prob_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    let files = collect_workspace_files(&good.path).unwrap();
    let rep = validate_smart_workspace(&good.path, &files);
    assert!(
        rep.compliant,
        "valid 4D multi-layer + scoped probabilistic masks must pass:\n{}",
        rep.format_human()
    );
}

#[test]
fn b02_partial_add_cannot_bypass_compliance_in_smart_or_non_smart_views() {
    // 1. SMART view: partial add stages ONLY the validated pathspec, never untracked invalid files
    let smart_repo = TestTempDir::new("b02_smart");
    init_repo_in(&smart_repo.path, "SMART").unwrap();
    fs::write(smart_repo.join("rogue.nii"), b"uncompressed garbage").unwrap();

    let summary = add_in(&smart_repo.path, &[PathBuf::from("smart.json")]).unwrap();
    assert_eq!(summary.staged_files, 1);
    let layout = RepoLayout::worktree(&smart_repo.path);
    let idx = TreeNode::load_index(&layout.index_path()).unwrap();
    assert!(idx.get_path("smart.json").is_some());
    assert!(
        idx.get_path("rogue.nii").is_none(),
        "unvalidated rogue.nii MUST NOT be staged when adding smart.json"
    );
    // Full add MUST fail atomically
    let err = add_in(&smart_repo.path, &[]).unwrap_err();
    assert!(matches!(err, AddError::NonCompliant(_)));

    // 2. Non-SMART (BIDS) view: partial add MUST STILL validate entire workspace before to_smart
    let bids_repo = TestTempDir::new("b02_bids");
    init_repo_in(&bids_repo.path, "BIDS").unwrap();
    populate_bids_workspace(&bids_repo.path);
    fs::write(bids_repo.join("bad_untracked.nii"), b"invalid uncompressed").unwrap();

    let bids_layout = RepoLayout::worktree(&bids_repo.path);
    let idx_before = fs::read(bids_layout.index_path()).ok();

    let err = add_in(
        &bids_repo.path,
        &[PathBuf::from("dataset_description.json")],
    )
    .unwrap_err();
    assert!(
        matches!(err, AddError::NonCompliant(_)),
        "BIDS pathspec add must NOT bypass full-workspace compliance gate"
    );
    let idx_after = fs::read(bids_layout.index_path()).ok();
    assert_eq!(
        idx_before, idx_after,
        "index must remain bit-for-bit untouched on non-compliant BIDS add"
    );
}

#[test]
fn b03_dicom_pixel_edit_mints_new_sop_uid_and_h04_splits_restricted_meta() {
    let repo = TestTempDir::new("b03_h04_dicom");
    init_repo_in(&repo.path, "DICOM").unwrap();
    let series_dir = repo.join("PAT-CLINICAL/study1/series1");
    let (_study_uid, _series_uid, orig_sops) =
        write_oblique_dicom_series(&series_dir, "PAT-CLINICAL", 8, 6, 4);

    add_in(&repo.path, &[]).unwrap();
    commit_in(&repo.path, "Initial clinical DICOM", Some("clinician")).unwrap();

    // H-04: Switch to SMART and verify Patient/Study/Series tags live in `_restricted_meta.json`,
    // NOT in open `_meta.json` or `<inst>.meta.json`!
    switch_view_in(&repo.path, "SMART").unwrap();
    let niis = find_files_with_ext(&repo.path, ".nii.gz");
    assert_eq!(niis.len(), 1);
    let series_smart_dir = niis[0].parent().unwrap();
    let study_smart_dir = series_smart_dir.parent().unwrap();
    let subj_smart_dir = study_smart_dir.parent().unwrap();

    let subj_restr: serde_json::Value =
        serde_json::from_slice(&fs::read(subj_smart_dir.join("_restricted_meta.json")).unwrap())
            .unwrap();
    assert_eq!(subj_restr["PatientID"], "PAT-CLINICAL");

    let study_restr: serde_json::Value =
        serde_json::from_slice(&fs::read(study_smart_dir.join("_restricted_meta.json")).unwrap())
            .unwrap();
    assert!(study_restr.get("StudyInstanceUID").is_some());

    let series_restr: serde_json::Value =
        serde_json::from_slice(&fs::read(series_smart_dir.join("_restricted_meta.json")).unwrap())
            .unwrap();
    assert!(series_restr.get("SeriesInstanceUID").is_some());

    let series_open: serde_json::Value =
        serde_json::from_slice(&fs::read(series_smart_dir.join("_meta.json")).unwrap()).unwrap();
    assert!(series_open.get("PatientID").is_none());
    assert!(series_open.get("StudyInstanceUID").is_none());
    assert!(series_open.get("SeriesInstanceUID").is_none());
    assert_eq!(series_open["Modality"], "MR");

    let inst_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(format!("{}.meta.json", niis[0].display())).unwrap())
            .unwrap();
    assert!(inst_meta.get("PatientID").is_none());
    assert!(inst_meta.get("StudyInstanceUID").is_none());
    assert!(inst_meta.get("SeriesInstanceUID").is_none());
    assert!(inst_meta.get("dicom_uid_provenance").is_some());

    // Unmodified round-trip SMART -> DICOM preserves original clinical SOPInstanceUIDs
    switch_view_in(&repo.path, "DICOM").unwrap();
    let dcms = find_files_with_ext(&repo.path, ".dcm");
    assert_eq!(dcms.len(), 4);
    let roundtrip_sops: Vec<String> = dcms
        .iter()
        .map(|p| {
            open_file(p)
                .unwrap()
                .element(tags::SOP_INSTANCE_UID)
                .unwrap()
                .to_str()
                .unwrap()
                .trim()
                .to_string()
        })
        .collect();
    assert_eq!(roundtrip_sops, orig_sops);

    // B-03: Edit pixel data in slice 1 keeping the SAME clinical SOPInstanceUID -> add -> commit
    let mut slice0 = read_dicom_slice(&dcms[0]).unwrap();
    for chunk in slice0.pixel_bytes_le.as_chunks_mut::<2>().0 {
        let v = i16::from_le_bytes([chunk[0], chunk[1]]).saturating_add(42);
        chunk.copy_from_slice(&v.to_le_bytes());
    }
    let edited_params = DicomSliceWriteParams {
        patient_id: &slice0.patient_id,
        study_instance_uid: &slice0.study_instance_uid,
        series_instance_uid: &slice0.series_instance_uid,
        sop_instance_uid: &slice0.sop_instance_uid,
        sop_class_uid: &slice0.sop_class_uid,
        frame_of_reference_uid: slice0.frame_of_reference_uid.as_deref(),
        modality: &slice0.modality,
        series_description: slice0.series_description.as_deref(),
        instance_number: slice0.instance_number,
        rows: slice0.rows as u16,
        cols: slice0.cols as u16,
        dtype: slice0.dtype,
        rescale_slope: slice0.rescale_slope,
        rescale_intercept: slice0.rescale_intercept,
        pixel_spacing: slice0.pixel_spacing,
        slice_thickness: slice0.slice_thickness,
        spacing_between_slices: slice0
            .spacing_between_slices
            .unwrap_or(slice0.slice_thickness),
        image_position_patient: slice0.image_position_patient,
        image_orientation_patient: slice0.image_orientation_patient,
        pixel_bytes_le: &slice0.pixel_bytes_le,
        extra_meta: None,
    };
    write_dicom_slice(&dcms[0], &edited_params).unwrap();

    add_in(&repo.path, &[]).unwrap();
    commit_in(&repo.path, "Edited pixel intensities", Some("clinician")).unwrap();
    switch_view_in(&repo.path, "SMART").unwrap();
    switch_view_in(&repo.path, "DICOM").unwrap();

    let edited_dcms = find_files_with_ext(&repo.path, ".dcm");
    assert_eq!(edited_dcms.len(), 4);
    for (p, orig_sop) in edited_dcms.iter().zip(&orig_sops) {
        let new_sop = open_file(p)
            .unwrap()
            .element(tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(
            &new_sop, orig_sop,
            "modified DICOM pixels MUST mint a fresh commit-anchored SOPInstanceUID"
        );
        assert!(
            new_sop.starts_with("2.25."),
            "minted SOPInstanceUID must use 2.25.<uint128> root, got '{new_sop}'"
        );
    }
}

#[test]
fn h01_nifti1_extents_allowed_and_db_name_phi_blocked_in_data_open() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let sub = "11111111-2222-4333-8444-555555555555";
    let rel = format!("data/open/{sub}/study-01/series-01/scan.nii.gz");

    let build_nifti1 = |extents: i32, db_name: &[u8]| -> Vec<u8> {
        let vol = make_synthetic_nifti(
            NiftiVersion::Nifti1,
            [4, 4, 2],
            oblique_ras_affine(),
            1.0,
            0.0,
        );
        let raw_gz = vol.to_nii_gz_bytes(Some(NiftiVersion::Nifti1)).unwrap();
        let mut dec = flate2::read::MultiGzDecoder::new(&raw_gz[..]);
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut raw).unwrap();
        // Zero db_name [14..32], set extents [32..36]
        raw[14..32].fill(0);
        raw[14..14 + db_name.len().min(18)].copy_from_slice(&db_name[..db_name.len().min(18)]);
        raw[32..36].copy_from_slice(&extents.to_le_bytes());
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).unwrap();
        enc.finish().unwrap()
    };

    // Non-zero extents (16384 at bytes 32..36) with clean db_name MUST PASS
    let clean = TestTempDir::new("h01_clean_extents");
    fs::write(clean.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    let dst = clean.join(&rel);
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::write(&dst, build_nifti1(16384, b"")).unwrap();
    let files = collect_workspace_files(&clean.path).unwrap();
    let rep = validate_smart_workspace(&clean.path, &files);
    assert!(
        rep.compliant,
        "NIfTI-1 extents=16384 must NOT trigger false PHI error:\n{}",
        rep.format_human()
    );

    // PHI in db_name bytes 14..18 MUST FAIL with SMART_OPEN_NIFTI_PHI
    let phi = TestTempDir::new("h01_phi_db_name");
    fs::write(phi.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    let dst2 = phi.join(&rel);
    fs::create_dir_all(dst2.parent().unwrap()).unwrap();
    fs::write(&dst2, build_nifti1(0, b"John")).unwrap();
    let files2 = collect_workspace_files(&phi.path).unwrap();
    let rep2 = validate_smart_workspace(&phi.path, &files2);
    assert!(!rep2.compliant);
    assert!(
        rep2.violations
            .iter()
            .any(|v| v.code == "SMART_OPEN_NIFTI_PHI")
    );
}

#[test]
fn h02_h03_l02_m02_validator_edge_cases() {
    // H-02: Dehydrated LFS entry in index lets sidecar validate without SMART_ORPHAN_SIDECAR
    let repo = TestTempDir::new("h02_dehydrated");
    init_repo_in(&repo.path, "SMART").unwrap();
    let (_sub, scan_rel, _seg_rel, _zarr_rel) = populate_smart_workspace(&repo.path);
    add_in(&repo.path, &[]).unwrap();
    let layout = RepoLayout::worktree(&repo.path);
    let mut tree = TreeNode::load_index(&layout.index_path()).unwrap();
    tree.get_path_mut(&scan_rel).unwrap().materialized = false;
    tree.save_index(&layout.index_path()).unwrap();
    // Delete materialized payload from disk (simulating `--without-lfs` clone)
    fs::remove_file(repo.join(&scan_rel)).unwrap();
    let files = collect_workspace_files(&repo.path).unwrap();
    let rep = validate_smart_workspace(&repo.path, &files);
    assert!(
        rep.compliant,
        "dehydrated LFS sidecar must NOT trigger SMART_ORPHAN_SIDECAR:\n{}",
        rep.format_human()
    );

    // H-03: Non-UUID subject folder with `_meta.json` or `_restricted_meta.json` MUST fail
    let bad_uuid = TestTempDir::new("h03_bad_uuid");
    fs::write(
        bad_uuid.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_uuid.join("data/raw/NOT-A-UUID")).unwrap();
    fs::write(bad_uuid.join("data/raw/NOT-A-UUID/_meta.json"), b"{}").unwrap();
    let files = collect_workspace_files(&bad_uuid.path).unwrap();
    let rep = validate_smart_workspace(&bad_uuid.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_INVALID_SUBJECT_UUID"),
        "expected SMART_INVALID_SUBJECT_UUID, got: {:?}",
        rep.violations
    );

    // L-02: Deep global `data/atlas/.../_meta.json` (>6 segments) MUST pass
    let deep_atlas = TestTempDir::new("l02_deep_atlas");
    fs::write(
        deep_atlas.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    let deep_dir = deep_atlas.join("data/atlas/mni152/templates/t1/1mm/v2");
    fs::create_dir_all(&deep_dir).unwrap();
    fs::write(deep_dir.join("_meta.json"), b"{\"space\":\"MNI152\"}").unwrap();
    let files = collect_workspace_files(&deep_atlas.path).unwrap();
    let rep = validate_smart_workspace(&deep_atlas.path, &files);
    assert!(
        rep.compliant,
        "deep global data/atlas _meta.json must pass:\n{}",
        rep.format_human()
    );

    // M-02: Scoped `.relations.json` targeting nonexistent path MUST fail
    let bad_rel = TestTempDir::new("m02_bad_rel");
    fs::write(
        bad_rel.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    fs::create_dir_all(bad_rel.join("segmentation")).unwrap();
    let mut sk = SegmentationKeys::brats_default(3);
    sk.provenance = Some(format!("org/r@main#{}", "b".repeat(64)));
    fs::write(
        bad_rel.join("segmentation/segmentation_keys_deadbeef.json"),
        serde_json::to_vec_pretty(&sk).unwrap(),
    )
    .unwrap();
    fs::write(
        bad_rel.join("segmentation/segmentation_keys_deadbeef.json.relations.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "targets": ["segmentation/does/not/exist.nii.gz"]
        }))
        .unwrap(),
    )
    .unwrap();
    let files = collect_workspace_files(&bad_rel.path).unwrap();
    let rep = validate_smart_workspace(&bad_rel.path, &files);
    assert!(!rep.compliant);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.code == "SMART_ORPHAN_RELATION_TARGET"),
        "expected SMART_ORPHAN_RELATION_TARGET, got: {:?}",
        rep.violations
    );
}

#[test]
fn h06_h07_b10_m13_mix_origin_scoped_schemas_lfs_kind_and_typed_conflict() {
    let sub_a = "aaaaaaaa-1111-4222-8333-444444444444";
    let sub_b = "bbbbbbbb-1111-4222-8333-444444444444";

    // Repo A: has NIfTI scan + atomic OME-Zarr + seg schema A (`{"0":"bg","1":"tumor"}`)
    let repo_a = TestTempDir::new("mix_a");
    init_repo_in(&repo_a.path, "SMART").unwrap();
    fs::create_dir_all(repo_a.join("segmentation")).unwrap();
    let sk_a = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "tumor")],
        None,
        None,
    );
    fs::write(
        repo_a.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&sk_a).unwrap(),
    )
    .unwrap();
    let scan_a_rel = format!("data/raw/{sub_a}/study-01/series-t1/t1.nii.gz");
    make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        1.0,
        0.0,
    )
    .write_nii_gz(&repo_a.join(&scan_a_rel), Some(NiftiVersion::Nifti1))
    .unwrap();
    let seg_a_rel = format!("segmentation/model-a/{sub_a}/study-01/seg.nii.gz");
    make_deterministic_3d_mask([4, 4, 2], 1)
        .write_nii_gz(&repo_a.join(&seg_a_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    let zarr_a_rel = format!("data/wsi/{sub_a}/study-01/series-he/slide.ome.zarr");
    write_minimal_ome_zarr(&repo_a.join(&zarr_a_rel), "slide_a", [4, 4]).unwrap();
    add_in(&repo_a.path, &[]).unwrap();
    let commit_a = commit_in(&repo_a.path, "Cohort A", Some("alice")).unwrap();

    // Repo B: different subject + different seg schema B (`{"0":"bg","1":"edema"}`)
    let repo_b = TestTempDir::new("mix_b");
    init_repo_in(&repo_b.path, "SMART").unwrap();
    fs::create_dir_all(repo_b.join("segmentation")).unwrap();
    let sk_b = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "bg"), ("1", "edema")],
        None,
        None,
    );
    fs::write(
        repo_b.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&sk_b).unwrap(),
    )
    .unwrap();
    let seg_b_rel = format!("segmentation/model-b/{sub_b}/study-01/seg.nii.gz");
    make_deterministic_3d_mask([4, 4, 2], 1)
        .write_nii_gz(&repo_b.join(&seg_b_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    add_in(&repo_b.path, &[]).unwrap();
    let commit_b = commit_in(&repo_b.path, "Cohort B", Some("bob")).unwrap();

    // Target repo C: mix A + B -> produces 2 scoped `segmentation_keys_<short_id>.json` files
    let target = TestTempDir::new("mix_target");
    init_repo_in(&target.path, "SMART").unwrap();
    let target_layout = RepoLayout::worktree(&target.path);
    let src_a = MixSource {
        repo_spec: "org/cohort-a".into(),
        branch: "main".into(),
        commit_hash: commit_a,
        layout: RepoLayout::worktree(&repo_a.path),
    };
    let src_b = MixSource {
        repo_spec: "org/cohort-b".into(),
        branch: "main".into(),
        commit_hash: commit_b,
        layout: RepoLayout::worktree(&repo_b.path),
    };
    let res1 = mix_commits(
        &[src_a.clone(), src_b.clone()],
        "org/mixed",
        &target_layout,
        None,
        ConflictStrategy::Abort,
        "mixer",
        Some("Mix A + B"),
    )
    .unwrap();
    assert!(res1.harmonization_needed);
    assert_eq!(res1.segmentation_keys.len(), 2);

    // B-10: Verify CrossRepoLfsRef carries exact `LfsKind::Tree` vs `LfsKind::Blob`!
    assert!(res1.cross_repo_lfs.iter().any(|r| r.kind == LfsKind::Tree));
    assert!(res1.cross_repo_lfs.iter().any(|r| r.kind == LfsKind::Blob));

    // H-06: Re-mixing unmodified repo A into already-mixed target C MUST NOT conflict
    // even though `ptr.origin` was rewritten during Mix 1!
    let res2 = mix_commits(
        std::slice::from_ref(&src_a),
        "org/mixed",
        &target_layout,
        Some(res1.commit_hash),
        ConflictStrategy::Abort,
        "mixer",
        Some("Re-mix unmodified A"),
    )
    .expect("H-06: re-mixing identical LFS content with rewritten origin must NOT conflict");

    // H-07: Verify BOTH existing scoped schemas were preserved during Mix 2!
    let tree2 = load_tree_from_commit(&target_layout, &res2.commit_hash).unwrap();
    let scoped_files: Vec<String> = tree2
        .flatten()
        .into_iter()
        .map(|e| e.path)
        .filter(|p| {
            p.starts_with("segmentation/segmentation_keys_")
                && p.ends_with(".json")
                && !p.ends_with(".relations.json")
        })
        .collect();
    assert_eq!(
        scoped_files.len(),
        2,
        "H-07: re-mixing identical source must preserve exactly 2 deduplicated scoped schemas, got: {scoped_files:?}"
    );

    // M-13: Write a DIFFERENT scan at `scan_a_rel` in Repo B (diverging from base where B had no
    // `scan_a_rel`, while target has A's `scan_a_rel`) -> typed `MixError::Conflict`!
    let mut vol_conflict = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        2.0,
        15.0,
    );
    vol_conflict.scl_inter = 15.0;
    vol_conflict
        .write_nii_gz(&repo_b.join(&scan_a_rel), Some(NiftiVersion::Nifti1))
        .unwrap();
    add_in(&repo_b.path, &[]).unwrap();
    let commit_b2 = commit_in(&repo_b.path, "Conflicting scan in B", Some("bob")).unwrap();
    let src_b2 = MixSource {
        repo_spec: "org/cohort-b".into(),
        branch: "main".into(),
        commit_hash: commit_b2,
        layout: RepoLayout::worktree(&repo_b.path),
    };
    let conflict_err = mix_commits(
        std::slice::from_ref(&src_b2),
        "org/mixed",
        &target_layout,
        Some(res2.commit_hash),
        ConflictStrategy::Abort,
        "mixer",
        Some("Conflicting mix"),
    )
    .unwrap_err();
    assert!(
        conflict_err.is_conflict(),
        "M-13: genuine content conflict must return MixError::Conflict, got: {conflict_err}"
    );
}

#[test]
fn h08_dicom_series_disambiguation_and_h09_brats_metadata_deep_merge() {
    // H-08: Multi-instance series in SMART -> DICOM must NOT overwrite each other
    let h08 = TestTempDir::new("h08_multi_inst");
    init_repo_in(&h08.path, "SMART").unwrap();
    let sub = "11111111-2222-4333-8444-555555555555";
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [6, 6, 3],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    let inst1 = format!("data/raw/{sub}/study-01/series-me/echo1.nii.gz");
    let inst2 = format!("data/raw/{sub}/study-01/series-me/echo2.nii.gz");
    vol.write_nii_gz(&h08.join(&inst1), Some(NiftiVersion::Nifti1))
        .unwrap();
    vol.write_nii_gz(&h08.join(&inst2), Some(NiftiVersion::Nifti1))
        .unwrap();
    add_in(&h08.path, &[]).unwrap();
    commit_in(&h08.path, "Multi-echo series", Some("alice")).unwrap();

    let layout = RepoLayout::worktree(&h08.path);
    let idx = TreeNode::load_index(&layout.index_path()).unwrap();
    let projected = project_dicom_tree(&layout, &idx).unwrap();
    let unique_view_dirs: HashSet<String> = projected.iter().map(|p| p.view_path.clone()).collect();
    assert_eq!(
        unique_view_dirs.len(),
        2,
        "projected DICOM paths must be disambiguated: {projected:?}"
    );

    switch_view_in(&h08.path, "DICOM").unwrap();
    let dcms = find_files_with_ext(&h08.path, ".dcm");
    assert_eq!(
        dcms.len(),
        6,
        "both 3-slice volumes (6 total .dcm files) must be exported without overwriting"
    );

    // H-09: Re-staging from BraTS preserves rich SMART metadata via deep merge
    let h09 = TestTempDir::new("h09_brats_merge");
    init_repo_in(&h09.path, "BraTS").unwrap();
    populate_brats_workspace(&h09.path, "BraTS-GLI-00001-000");
    add_in(&h09.path, &[]).unwrap();
    commit_in(&h09.path, "Initial BraTS", Some("alice")).unwrap();

    switch_view_in(&h09.path, "SMART").unwrap();
    // Enrich SMART sidecar + segmentation_keys.json with custom metadata
    let metas = find_files_with_ext(&h09.path, ".nii.gz.meta.json");
    assert!(!metas.is_empty());
    let enriched_path = metas[0].clone();
    let mut meta_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&enriched_path).unwrap()).unwrap();
    meta_json["reviewer_note"] = serde_json::json!("QC-passed-v1");
    meta_json["codes"] = serde_json::json!([{"system": "SNOMED", "code": "241615005"}]);
    fs::write(
        &enriched_path,
        serde_json::to_vec_pretty(&meta_json).unwrap(),
    )
    .unwrap();

    let sk_path = h09.join("segmentation/segmentation_keys.json");
    let mut sk_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&sk_path).unwrap()).unwrap();
    sk_json["composite"] = serde_json::json!({"wt": "1 or 2 or 3"});
    fs::write(&sk_path, serde_json::to_vec_pretty(&sk_json).unwrap()).unwrap();

    add_in(&h09.path, &[]).unwrap();
    commit_in(&h09.path, "Enrich SMART metadata", Some("alice")).unwrap();

    // Switch back to BraTS and re-stage via `add_in`
    switch_view_in(&h09.path, "BraTS").unwrap();
    add_in(&h09.path, &[]).unwrap();
    commit_in(&h09.path, "Re-stage from BraTS", Some("alice")).unwrap();

    switch_view_in(&h09.path, "SMART").unwrap();
    let after_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(&enriched_path).unwrap()).unwrap();
    assert_eq!(
        after_meta["reviewer_note"], "QC-passed-v1",
        "H-09: custom sidecar fields must survive non-SMART re-staging"
    );
    assert_eq!(after_meta["codes"][0]["code"], "241615005");
    let after_sk: serde_json::Value = serde_json::from_slice(&fs::read(&sk_path).unwrap()).unwrap();
    assert_eq!(
        after_sk["composite"]["wt"], "1 or 2 or 3",
        "H-09: segmentation_keys composite must survive BraTS re-staging"
    );
}

#[test]
fn h10_m07_zarr_purge_expansion_subpath_download_and_unstaged_preservation() {
    // Build origin SMART repo with a 2-level OME-Zarr (`0/0.0` AND `1/0.0`)
    let origin = TestTempDir::new("h10_origin");
    init_repo_in(&origin.path, "SMART").unwrap();
    let (_sub, scan_rel, _seg_rel, zarr_rel) = populate_smart_workspace(&origin.path);
    let zarr_abs = origin.join(&zarr_rel);
    fs::create_dir_all(zarr_abs.join("1")).unwrap();
    fs::write(zarr_abs.join("1/.zarray"), br#"{"zarr_format":2}"#).unwrap();
    fs::write(zarr_abs.join("1/0.0"), b"level-1-pyramid-chunk-payload").unwrap();
    add_in(&origin.path, &[]).unwrap();
    let head = commit_in(&origin.path, "Origin with 2-level OME-Zarr", Some("alice")).unwrap();

    // H-10 Part A: Local purge expands ALL LfsKind::Tree descendant hashes + ViewMap cleanup
    let local_purge = TestTempDir::new("h10_local_purge");
    init_repo_in(&local_purge.path, "SMART").unwrap();
    let (_, scan_rel_p, _, zarr_rel_p) = populate_smart_workspace(&local_purge.path);
    fs::create_dir_all(local_purge.join(&zarr_rel_p).join("1")).unwrap();
    fs::write(local_purge.join(&zarr_rel_p).join("1/0.0"), b"chunk-1").unwrap();
    add_in(&local_purge.path, &[]).unwrap();
    let lp_layout = RepoLayout::worktree(&local_purge.path);
    let lp_idx = TreeNode::load_index(&lp_layout.index_path()).unwrap();
    let zarr_root_hash = lp_idx.get_path(&zarr_rel_p).unwrap().lfs_hash.unwrap();
    let mut expected_hashes = Vec::new();
    let mut seen = HashSet::new();
    collect_lfs_tree_hashes(&lp_layout, &zarr_root_hash, &mut expected_hashes, &mut seen).unwrap();
    assert!(
        expected_hashes.len() >= 5,
        "Zarr tree should have root + subdirs + files"
    );

    let purged_hashes =
        purge_path_with_hashes_in(&local_purge.path, &zarr_rel_p, Some("HIPAA".into())).unwrap();
    assert_eq!(purged_hashes.len(), expected_hashes.len());
    for h in &expected_hashes {
        assert!(
            is_lfs_purged(&lp_layout, h),
            "every expanded Zarr descendant hash {h} must have a local purge tombstone"
        );
    }
    assert!(!local_purge.join(&zarr_rel_p).exists());

    // Also verify purging via a non-SMART ViewMap path removes the projected view file
    let mut vmap = ViewMap {
        view: "BIDS".into(),
        smart_to_view: BTreeMap::new(),
        view_to_smart: BTreeMap::new(),
    };
    vmap.smart_to_view.insert(
        scan_rel_p.clone(),
        vec!["sub-01/anat/sub-01_T1w.nii.gz".into()],
    );
    vmap.view_to_smart
        .insert("sub-01/anat/sub-01_T1w.nii.gz".into(), scan_rel_p.clone());
    vmap.save(&lp_layout.view_map_path()).unwrap();
    fs::create_dir_all(local_purge.join("sub-01/anat")).unwrap();
    fs::write(
        local_purge.join("sub-01/anat/sub-01_T1w.nii.gz"),
        b"view-copy",
    )
    .unwrap();
    purge_path_with_hashes_in(&local_purge.path, "sub-01/anat/sub-01_T1w.nii.gz", None).unwrap();
    assert!(
        !local_purge.join("sub-01/anat/sub-01_T1w.nii.gz").exists(),
        "H-10: non-SMART projected view file must be removed on purge"
    );

    // H-10 Part B & M-07: Loopback server for subpath download, unstaged file preservation,
    // and purged Zarr child chunk detection!
    let origin_layout = RepoLayout::worktree(&origin.path);
    let purged_on_server: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let remote_url = format!("http://{addr}/org/zarrdemo");
    let srv_layout = origin_layout.clone();
    let srv_purged = Arc::clone(&purged_on_server);
    let srv_head = head;

    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for stream_res in listener.incoming() {
            let Ok(mut stream) = stream_res else { break };
            let layout = srv_layout.clone();
            let purged = Arc::clone(&srv_purged);
            let host = addr.to_string();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let header_end;
                loop {
                    let Ok(n) = stream.read(&mut tmp) else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = header_str.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let mut clen = 0usize;
                for l in lines {
                    if let Some((k, v)) = l.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                while buf.len() < header_end + clen {
                    let Ok(n) = stream.read(&mut tmp) else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = &buf[header_end..header_end + clen];
                let send = |s: &mut std::net::TcpStream, status: &str, ct: &str, payload: &[u8]| {
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(payload);
                };
                let pkt = |txt: &str| {
                    let mut v = format!("{:04x}", txt.len() + 4).into_bytes();
                    v.extend_from_slice(txt.as_bytes());
                    v
                };

                if method == "GET" && path.contains("/info/refs") {
                    let h = srv_head.to_hex();
                    let mut out = Vec::new();
                    out.extend_from_slice(&pkt("# service=git-upload-pack\n"));
                    out.extend_from_slice(b"0000");
                    out.extend_from_slice(&pkt(&format!(
                        "{h} HEAD\0symref=HEAD:refs/heads/main git-med-view=SMART object-format=sha256 lfs-format=blake3\n"
                    )));
                    out.extend_from_slice(&pkt(&format!("{h} refs/heads/main\n")));
                    out.extend_from_slice(b"0000");
                    send(
                        &mut stream,
                        "200 OK",
                        "application/x-git-upload-pack-advertisement",
                        &out,
                    );
                } else if method == "POST" && path.ends_with("/git-upload-pack") {
                    let (objs, _) =
                        collect_objects_for_wants(&layout, &[srv_head], &[], None).unwrap();
                    let slices: Vec<_> =
                        objs.iter().map(|(_, ot, b)| (*ot, b.as_slice())).collect();
                    let pack = create_packfile_bytes(&slices).unwrap();
                    let mut out = b"0008NAK\n".to_vec();
                    out.extend_from_slice(&pack);
                    send(
                        &mut stream,
                        "200 OK",
                        "application/x-git-upload-pack-result",
                        &out,
                    );
                } else if method == "POST" && path.ends_with("/lfs/download-urls") {
                    let req: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let plock = purged.lock().unwrap();
                    let mut urls = serde_json::Map::new();
                    let mut purged_out = Vec::new();
                    for h in req["hashes"].as_array().unwrap() {
                        let hs = h.as_str().unwrap().to_string();
                        if plock.contains(&hs) {
                            purged_out.push(hs);
                        } else {
                            urls.insert(
                                hs.clone(),
                                serde_json::json!(format!(
                                    "http://{host}/org/zarrdemo/lfs/objects/{hs}"
                                )),
                            );
                        }
                    }
                    if urls.is_empty() && !purged_out.is_empty() {
                        let payload = serde_json::to_vec(&serde_json::json!({
                            "error": "purged", "urls": {}, "purged": purged_out
                        }))
                        .unwrap();
                        send(&mut stream, "410 Gone", "application/json", &payload);
                    } else {
                        let payload = serde_json::to_vec(&serde_json::json!({
                            "urls": urls, "purged": purged_out
                        }))
                        .unwrap();
                        send(&mut stream, "200 OK", "application/json", &payload);
                    }
                } else if method == "GET" && path.contains("/lfs/objects/") {
                    let h = path.rsplit('/').next().unwrap();
                    let lh = LfsHash::from_hex(h).unwrap();
                    let bytes = fs::read(lfs_raw_path(&layout, &lh)).unwrap();
                    send(&mut stream, "200 OK", "application/octet-stream", &bytes);
                } else if method == "GET" && path.ends_with("/custom_convert") {
                    send(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        b"{\"standards\":[]}",
                    );
                } else {
                    send(&mut stream, "404 Not Found", "text/plain", b"not found");
                }
            });
        }
    });

    // Sparse clone + create an unstaged local user file
    let sparse = TestTempDir::new("m07_sparse");
    clone_repo_in(&remote_url, &sparse.path, true, None).unwrap();
    fs::write(sparse.join("UNSTAGED_NOTES.txt"), b"do not delete me").unwrap();

    // M-07: Subpath download `.../slide.ome.zarr/0` downloads ONLY level 0 and preserves UNSTAGED_NOTES.txt!
    let sub_req = format!("{zarr_rel}/0");
    let rep_sub = download_paths_in(&sparse.path, &[sub_req], false, "origin", 4).unwrap();
    assert!(rep_sub.purged_paths.is_empty());
    assert!(sparse.join(&zarr_rel).join("0/0.0").is_file());
    assert!(
        !sparse.join(&zarr_rel).join("1/0.0").exists(),
        "M-07: unrequested pyramid level 1 must NOT be downloaded on subpath request"
    );
    assert_eq!(
        fs::read_to_string(sparse.join("UNSTAGED_NOTES.txt")).unwrap(),
        "do not delete me",
        "M-07: incremental download must NOT wipe unstaged local files"
    );

    // H-10: Purge ONLY the descendant chunk `1/0.0` on server -> downloading full `slide.ome.zarr`
    // MUST report `zarr_rel` in `purged_paths` (so CLI exits with code 3)!
    let chunk1_hash = LfsHash::hash_bytes(b"level-1-pyramid-chunk-payload").to_hex();
    purged_on_server.lock().unwrap().insert(chunk1_hash);
    let rep_purged_child = download_paths_in(
        &sparse.path,
        &[zarr_rel.clone(), scan_rel.clone()],
        false,
        "origin",
        4,
    )
    .unwrap();
    assert_eq!(
        rep_purged_child.purged_paths.len(),
        1,
        "H-10: purged Zarr descendant chunk must be surfaced in purged_paths"
    );
    assert_eq!(rep_purged_child.purged_paths[0].0, zarr_rel);
    assert!(
        sparse.join(&scan_rel).is_file(),
        "healthy sibling scan must still download cleanly"
    );
}

#[test]
fn h15_m12_l01_m03_h18_security_atomicity_salt_rescale_and_env() {
    // H-15: Credentials saved atomically with 0600 file and 0700 private dir on Unix
    #[cfg(unix)]
    {
        use git_med::core::auth::{CredentialStore, ServerCredential, save_credentials_to};
        use std::os::unix::fs::PermissionsExt;

        let cred_dir = TestTempDir::new("h15_creds");
        let cred_path = cred_dir.join(".git-med/credentials");
        let mut store = CredentialStore::default();
        store.servers.insert(
            "http://127.0.0.1:3001".into(),
            ServerCredential {
                username: "alice".into(),
                token: "super-secret-jwt".into(),
                token_type: "Bearer".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
        );
        save_credentials_to(&cred_path, &store).unwrap();
        let file_mode = fs::metadata(&cred_path).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(cred_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "credentials file MUST be 0600");
        assert_eq!(dir_mode, 0o700, "credentials parent dir MUST be 0700");
    }

    // M-12: Failed `from_smart` conversion in `materialize_tree_into_view` MUST NOT wipe dst_worktree!
    let m12 = TestTempDir::new("m12_rollback");
    init_repo_in(&m12.path, "SMART").unwrap();
    let (_, scan_rel, _, _) = populate_smart_workspace(&m12.path);
    add_in(&m12.path, &[]).unwrap();
    commit_in(&m12.path, "Initial", Some("alice")).unwrap();
    let layout = RepoLayout::worktree(&m12.path);
    let broken_std = layout.custom_convert_dir().join("broken_view");
    fs::create_dir_all(&broken_std).unwrap();
    fs::write(
        broken_std.join("manifest.json"),
        r#"{"api_version":1,"name":"broken_view","entrypoint":"converter.py"}"#,
    )
    .unwrap();
    fs::write(
        broken_std.join("converter.py"),
        "def is_on_standard(r, f): return {'compliant': True, 'violations': []}\n\
         def to_SMART(s, d, c): raise RuntimeError('boom')\n\
         def from_SMART(s, d, c): raise RuntimeError('simulated conversion failure')\n",
    )
    .unwrap();
    let mut tree = TreeNode::load_index(&layout.index_path()).unwrap();
    let (_, head_opt) = resolve_head(&layout).unwrap();
    let ctx = ConvertContext::for_repo(&layout, head_opt);
    let err = materialize_tree_into_view(&layout, &mut tree, "broken_view", &m12.path, &ctx);
    assert!(err.is_err());
    assert!(
        m12.join(&scan_rel).is_file(),
        "M-12: failed view materialization MUST preserve existing worktree files!"
    );

    // L-01: `--deid-salt` produces distinct deterministic UIDs for `data/open/` exports
    let l01_src = TestTempDir::new("l01_open_src");
    fs::write(
        l01_src.join("smart.json"),
        r#"{"smart_version":"0.1.0-rc"}"#,
    )
    .unwrap();
    let open_rel = "data/open/11111111-2222-4333-8444-555555555555/study-01/series-01/t1.nii.gz";
    make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        1.0,
        0.0,
    )
    .write_nii_gz(&l01_src.join(open_rel), Some(NiftiVersion::Nifti1))
    .unwrap();
    let l01_a = TestTempDir::new("l01_out_a");
    let l01_b = TestTempDir::new("l01_out_b");
    convert_dirs_with_salt(
        "SMART",
        "DICOM",
        &l01_src.path,
        &l01_a.path,
        None,
        Some(b"salt-A"),
    )
    .unwrap();
    convert_dirs_with_salt(
        "SMART",
        "DICOM",
        &l01_src.path,
        &l01_b.path,
        None,
        Some(b"salt-B"),
    )
    .unwrap();
    let dcm_a = find_files_with_ext(&l01_a.path, ".dcm");
    let dcm_b = find_files_with_ext(&l01_b.path, ".dcm");
    let sop_a = open_file(&dcm_a[0])
        .unwrap()
        .element(tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let sop_b = open_file(&dcm_b[0])
        .unwrap()
        .element(tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(
        sop_a, sop_b,
        "L-01: different deid salts must produce distinct SOPInstanceUIDs"
    );

    // M-03: Varying per-slice RescaleSlope/RescaleIntercept normalizes cleanly to F32 physical units
    let m03_dir = TestTempDir::new("m03_rescale");
    let mut slices = Vec::new();
    for (k, (slope, inter)) in [(1.0, 0.0), (2.0, -10.0)].into_iter().enumerate() {
        let p = m03_dir.join(format!("s{k}.dcm"));
        let raw_px: Vec<u8> = [10i16, 20, 30, 40]
            .into_iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let params = DicomSliceWriteParams {
            patient_id: "PAT-RESCALE",
            study_instance_uid: "1.2.826.0.1.3680043.8.498.5001",
            series_instance_uid: "1.2.826.0.1.3680043.8.498.5002",
            sop_instance_uid: &format!("1.2.826.0.1.3680043.8.498.501{k}"),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.4",
            frame_of_reference_uid: None,
            modality: "CT",
            series_description: Some("VaryingRescale"),
            instance_number: (k + 1) as i32,
            rows: 2,
            cols: 2,
            dtype: NiftiDType::I16,
            rescale_slope: slope,
            rescale_intercept: inter,
            pixel_spacing: [1.0, 1.0],
            slice_thickness: 2.0,
            spacing_between_slices: 2.0,
            image_position_patient: [0.0, 0.0, (k as f64) * 2.0],
            image_orientation_patient: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            pixel_bytes_le: &raw_px,
            extra_meta: None,
        };
        write_dicom_slice(&p, &params).unwrap();
        slices.push(read_dicom_slice(&p).unwrap());
    }
    let stacked = dicom_series_to_nifti(slices).unwrap();
    assert_eq!(stacked.volume.dtype, NiftiDType::F32);
    assert!((stacked.volume.scl_slope - 1.0).abs() < 1e-6);
    assert!(stacked.volume.scl_inter.abs() < 1e-6);
    let vox = stacked.volume.to_f64_voxels(true);
    // Slice 0: 10*1+0=10, 20, 30, 40; Slice 1: 10*2-10=10, 20*2-10=30, 30*2-10=50, 40*2-10=70
    assert_eq!(vox, vec![10.0, 20.0, 30.0, 40.0, 10.0, 30.0, 50.0, 70.0]);

    // H-18 & L-04: Standardized defaults & versioned User-Agent
    assert_eq!(DEFAULT_BASE_URL, "http://127.0.0.1:3001");
    assert_eq!(USER_AGENT, concat!("git-med/", env!("CARGO_PKG_VERSION")));
    assert_eq!(resolve_author(Some("  dr-smith  ")), "dr-smith");
}
