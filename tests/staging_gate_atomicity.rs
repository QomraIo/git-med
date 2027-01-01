mod common;

use common::{
    TestTempDir, populate_bids_workspace, populate_brats_workspace, populate_smart_workspace,
};
use std::fs;
use std::path::Path;

use common::init_repo_in;
use git_med::core::add::{AddError, add_in};

fn list_all_files_sorted(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, cur: &Path, out: &mut Vec<String>) {
        if let Ok(rd) = fs::read_dir(cur) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else if p.is_file() {
                    out.push(p.strip_prefix(base).unwrap().to_string_lossy().to_string());
                }
            }
        }
    }
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn smart_add_gate_is_100_percent_atomic_on_violation() {
    let tmp = TestTempDir::new("gate_smart");
    init_repo_in(&tmp.path, "SMART").unwrap();
    populate_smart_workspace(&tmp.path);

    // Introduce raw uncompressed `.nii` violation
    let bad = tmp.join("data/raw/11111111-2222-4333-8444-555555555555/study-01/series-bad/bad.nii");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, b"uncompressed-nifti-bytes").unwrap();

    let index_before = fs::read(tmp.join(".git-med/index")).unwrap();
    let objs_before = list_all_files_sorted(&tmp.join(".git-med/objects"));
    let lfs_before = list_all_files_sorted(&tmp.join(".git-med/lfs/objects"));

    let err = add_in(&tmp.path, &[]).unwrap_err();
    match err {
        AddError::NonCompliant(rep) => {
            assert!(!rep.compliant);
            assert!(
                rep.violations
                    .iter()
                    .any(|v| v.code == "SMART_UNCOMPRESSED_NIFTI")
            );
        }
        other => panic!("expected NonCompliant, got {other:?}"),
    }

    // Prove ZERO objects written, ZERO LFS written, index bit-for-bit untouched, lock cleaned up
    assert_eq!(fs::read(tmp.join(".git-med/index")).unwrap(), index_before);
    assert_eq!(
        list_all_files_sorted(&tmp.join(".git-med/objects")),
        objs_before
    );
    assert_eq!(
        list_all_files_sorted(&tmp.join(".git-med/lfs/objects")),
        lfs_before
    );
    assert!(!tmp.join(".git-med/index.lock").exists());

    // Fixing the violation makes `add` succeed immediately
    fs::remove_file(&bad).unwrap();
    let summary = add_in(&tmp.path, &[]).unwrap();
    assert!(summary.staged_files >= 4);
}

#[test]
fn bids_brats_dicom_add_gates_reject_non_compliant_and_write_zero_objects() {
    // 1. BIDS missing `dataset_description.json`
    let tmp_bids = TestTempDir::new("gate_bids");
    init_repo_in(&tmp_bids.path, "BIDS").unwrap();
    populate_bids_workspace(&tmp_bids.path);
    fs::remove_file(tmp_bids.join("dataset_description.json")).unwrap();
    let idx_b = fs::read(tmp_bids.join(".git-med/index")).unwrap();
    assert!(matches!(
        add_in(&tmp_bids.path, &[]),
        Err(AddError::NonCompliant(_))
    ));
    assert_eq!(fs::read(tmp_bids.join(".git-med/index")).unwrap(), idx_b);
    assert!(list_all_files_sorted(&tmp_bids.join(".git-med/objects")).is_empty());

    // 2. BraTS unknown modality suffix
    let tmp_brats = TestTempDir::new("gate_brats");
    init_repo_in(&tmp_brats.path, "BraTS").unwrap();
    populate_brats_workspace(&tmp_brats.path, "BraTS-GLI-00001-000");
    fs::write(
        tmp_brats.join("BraTS-GLI-00001-000/BraTS-GLI-00001-000-unknownmod.nii.gz"),
        b"bad",
    )
    .unwrap();
    assert!(matches!(
        add_in(&tmp_brats.path, &[]),
        Err(AddError::NonCompliant(_))
    ));
    assert!(list_all_files_sorted(&tmp_brats.join(".git-med/objects")).is_empty());

    // 3. DICOM non-DICM file
    let tmp_dcm = TestTempDir::new("gate_dicom");
    init_repo_in(&tmp_dcm.path, "DICOM").unwrap();
    fs::write(
        tmp_dcm.join("corrupt.dcm"),
        b"not a valid DICOM Part 10 file",
    )
    .unwrap();
    assert!(matches!(
        add_in(&tmp_dcm.path, &[]),
        Err(AddError::NonCompliant(_))
    ));
    assert!(list_all_files_sorted(&tmp_dcm.join(".git-med/objects")).is_empty());
}
