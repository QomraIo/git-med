mod common;

use common::{TestTempDir, make_synthetic_nifti, oblique_ras_affine, populate_smart_workspace};
use git_med::codecs::nifti::NiftiVersion;
use std::fs;

use git_med::smart::uid::{
    DicomUidProvenance, derive_dicom_uid, is_valid_dicom_uid, resolve_sop_instance_uid,
};
use git_med::smart::validator::validate_smart_workspace;
use git_med::storage::hash::{LfsHash, ObjectHash};
use git_med::views::traits::collect_workspace_files;

#[test]
fn smart_v010_valid_workspace_passes() {
    let tmp = TestTempDir::new("smart_valid");
    populate_smart_workspace(&tmp.path);

    // Add non-subject assets (data/atlas/<non_uuid>/... & data/stimuli/<non_uuid>/..., plus subject-scoped stimulus)
    let atlas_vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    atlas_vol
        .write_nii_gz(
            &tmp.join("data/atlas/mni152/template.nii.gz"),
            Some(NiftiVersion::Nifti1),
        )
        .unwrap();
    fs::create_dir_all(tmp.join("data/stimuli/visual_tasks")).unwrap();
    fs::write(
        tmp.join("data/stimuli/visual_tasks/visual_cue.png"),
        b"png-bytes",
    )
    .unwrap();
    fs::create_dir_all(tmp.join("data/stimuli/11111111-2222-4333-8444-555555555555")).unwrap();
    fs::write(
        tmp.join("data/stimuli/11111111-2222-4333-8444-555555555555/custom_cue.png"),
        b"subject-specific-cue",
    )
    .unwrap();

    let files = collect_workspace_files(&tmp.path).unwrap();
    let report = validate_smart_workspace(&tmp.path, &files);
    assert!(
        report.compliant,
        "expected compliant SMART workspace, got:\n{}",
        report.format_human()
    );
}

#[test]
fn smart_v010_rejects_uncompressed_nii_and_invalid_grammar() {
    let tmp = TestTempDir::new("smart_invalid");
    populate_smart_workspace(&tmp.path);

    // 1. Raw `.nii` MUST be rejected (only `.nii.gz` allowed in SMART v0.1.0-rc)
    let raw_nii =
        tmp.join("data/raw/11111111-2222-4333-8444-555555555555/study-01/series-t2/t2.nii");
    fs::create_dir_all(raw_nii.parent().unwrap()).unwrap();
    fs::write(&raw_nii, b"raw-nifti-not-allowed").unwrap();

    // 2. Non-UUID subject under `data/raw/` MUST be rejected
    let bad_subj = tmp.join("data/raw/not-a-uuid/study-01/series-01/scan.nii.gz");
    fs::create_dir_all(bad_subj.parent().unwrap()).unwrap();
    fs::write(&bad_subj, b"gz").unwrap();

    // 3. Invalid task name (uppercase violates SMART `lower_seg` grammar)
    let bad_task = tmp.join("InvalidTask/src/11111111-2222-4333-8444-555555555555/a.nii.gz");
    fs::create_dir_all(bad_task.parent().unwrap()).unwrap();
    fs::write(&bad_task, b"gz").unwrap();

    // 4. Corrupt NIfTI `.nii.gz` bytes MUST also be rejected
    let corrupt_nii = tmp
        .join("data/raw/11111111-2222-4333-8444-555555555555/study-01/series-corrupt/bad.nii.gz");
    fs::create_dir_all(corrupt_nii.parent().unwrap()).unwrap();
    fs::write(&corrupt_nii, b"not-a-valid-gzip-nifti").unwrap();

    let files = collect_workspace_files(&tmp.path).unwrap();
    let report = validate_smart_workspace(&tmp.path, &files);
    assert!(!report.compliant);
    let codes: Vec<&str> = report.violations.iter().map(|v| v.code.as_str()).collect();
    assert!(
        codes.contains(&"SMART_UNCOMPRESSED_NIFTI"),
        "codes: {:?}",
        codes
    );
    assert!(
        codes.contains(&"SMART_INVALID_SUBJECT_UUID"),
        "codes: {:?}",
        codes
    );
    assert!(codes.contains(&"SMART_INVALID_TASK"), "codes: {:?}", codes);
    assert!(codes.contains(&"SMART_CORRUPT_NIFTI"), "codes: {:?}", codes);
}

#[test]
fn dicom_sop_uid_derivation_pacs_roundtrip_and_altered_rule() {
    let commit1 = ObjectHash::hash_raw(b"commit-1");
    let commit2 = ObjectHash::hash_raw(b"commit-2");
    let orig_blake3 = LfsHash::hash_bytes(b"original-clinical-pixels");
    let edited_blake3 = LfsHash::hash_bytes(b"denoised-clinical-pixels");
    let path = "data/raw/11111111-2222-4333-8444-555555555555/study-01/series-01/t1.nii.gz";

    // Deterministic 2.25.<uint128> (independent of branch!)
    let u1 = derive_dicom_uid(&commit1, path, "sop", Some(0), None);
    let u1_repeat = derive_dicom_uid(&commit1, path, "sop", Some(0), None);
    let u_slice1 = derive_dicom_uid(&commit1, path, "sop", Some(1), None);
    assert_eq!(u1, u1_repeat);
    assert_ne!(u1, u_slice1);
    assert!(u1.starts_with("2.25."));
    assert!(is_valid_dicom_uid(&u1));
    assert!(u1.len() <= 64);

    // Hospital PACS round-trip: unmodified clinical DICOM preserves exact original SOPInstanceUID
    let prov = DicomUidProvenance {
        original_sop_instance_uids: vec!["1.2.840.113619.2.55.3.123456.1".to_string()],
        original_content_blake3: Some(orig_blake3),
        origin_commit: Some(commit1),
        study_instance_uid: Some("1.2.840.113619.2.55.3.100".to_string()),
        series_instance_uid: Some("1.2.840.113619.2.55.3.200".to_string()),
        frame_of_reference_uid: None,
    };
    let unchanged = resolve_sop_instance_uid(Some(&prov), &orig_blake3, &commit1, path, 0, None);
    assert_eq!(unchanged, "1.2.840.113619.2.55.3.123456.1");

    // Altered clinical DICOM rule: modified content MUST mint a fresh deterministic 2.25.<uint128>!
    let altered = resolve_sop_instance_uid(Some(&prov), &edited_blake3, &commit2, path, 0, None);
    assert_ne!(altered, "1.2.840.113619.2.55.3.123456.1");
    assert!(altered.starts_with("2.25."));
    assert!(is_valid_dicom_uid(&altered));

    // De-identification salt also mints a distinct unlinkable UID
    let deid = resolve_sop_instance_uid(
        Some(&prov),
        &orig_blake3,
        &commit1,
        path,
        0,
        Some(b"study-salt"),
    );
    assert_ne!(deid, "1.2.840.113619.2.55.3.123456.1");
    assert_ne!(deid, u1);
}
