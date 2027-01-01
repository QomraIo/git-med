mod common;

use common::{
    TestTempDir, make_synthetic_nifti, oblique_ras_affine, populate_bids_workspace,
    populate_brats_workspace, populate_smart_workspace, write_htj2k_compressed_dicom,
    write_oblique_dicom_series,
};
use std::fs;
use std::path::Path;

use common::init_repo_in;
use git_med::codecs::dicom::read_dicom_slice;
use git_med::codecs::nifti::{NiftiVersion, NiftiVolume, detect_nifti_gz_version};
use git_med::core::add::add_in;
use git_med::core::commit::commit_in;
use git_med::core::view::{convert_dirs, switch_view_in};
use git_med::storage::RepoLayout;
use git_med::storage::object::read_object;
use git_med::storage::tree::TreeNode;
use git_med::views::get_internal_standard;
use git_med::views::traits::{InternalStandard, collect_workspace_files};

fn find_files_with_ext(root: &Path, ext: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.file_name().and_then(|s| s.to_str()) == Some(".git-med") {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, ext, out);
                } else if p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(ext))
                {
                    out.push(p);
                }
            }
        }
    }
    walk(root, ext, &mut out);
    out.sort();
    out
}

fn has_any_dot_view_files(root: &Path) -> bool {
    fn walk(dir: &Path) -> bool {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == ".git-med" {
                    continue;
                }
                if name.starts_with(".view.") {
                    return true;
                }
                if e.path().is_dir() && walk(&e.path()) {
                    return true;
                }
            }
        }
        false
    }
    walk(root)
}

#[test]
fn pure_rust_htj2k_compressed_dicom_decodes_bit_exact() {
    let tmp = TestTempDir::new("htj2k_dicom");
    let dcm_path = tmp.join("htj2k_slice.dcm");
    let expected_pixels = write_htj2k_compressed_dicom(&dcm_path, 16, 12);

    let parsed = read_dicom_slice(&dcm_path).expect("pure-Rust HTJ2K DICOM decode failed");
    assert_eq!(parsed.cols, 16);
    assert_eq!(parsed.rows, 12);
    assert_eq!(parsed.pixel_bytes_le, expected_pixels);

    // Converting HTJ2K DICOM dir -> SMART produces valid NIfTI-1 .nii.gz!
    let smart_out = TestTempDir::new("htj2k_smart");
    let rep = convert_dirs("DICOM", "SMART", &tmp.path, &smart_out.path, None).unwrap();
    assert!(rep.files_written >= 2);
    let niis = find_files_with_ext(&smart_out.path, ".nii.gz");
    assert_eq!(niis.len(), 1);
    assert_eq!(
        detect_nifti_gz_version(&niis[0]).unwrap(),
        NiftiVersion::Nifti1
    );
}

#[test]
fn full_4x4_directed_internal_view_matrix_all_12_pairs() {
    let standards = [
        InternalStandard::Smart,
        InternalStandard::Dicom,
        InternalStandard::Bids,
        InternalStandard::Brats,
    ];

    // Prepare 1 valid source directory per internal standard
    let src_smart = TestTempDir::new("m_smart");
    populate_smart_workspace(&src_smart.path);

    let src_dicom = TestTempDir::new("m_dicom");
    write_oblique_dicom_series(&src_dicom.join("PAT01/STUDY01/SERIES01"), "PAT01", 8, 8, 4);

    let src_bids = TestTempDir::new("m_bids");
    populate_bids_workspace(&src_bids.path);

    let src_brats = TestTempDir::new("m_brats");
    populate_brats_workspace(&src_brats.path, "BraTS-GLI-00001-000");

    let src_for = |s: InternalStandard| -> &Path {
        match s {
            InternalStandard::Smart => &src_smart.path,
            InternalStandard::Dicom => &src_dicom.path,
            InternalStandard::Bids => &src_bids.path,
            InternalStandard::Brats => &src_brats.path,
        }
    };

    let mut pairs_tested = 0usize;
    for &from in &standards {
        for &to in &standards {
            if from == to {
                continue;
            }
            let dst = TestTempDir::new(&format!(
                "conv_{}_{}",
                from.canonical_name(),
                to.canonical_name()
            ));
            let rep = convert_dirs(
                from.canonical_name(),
                to.canonical_name(),
                src_for(from),
                &dst.path,
                None,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "convert {} -> {} failed: {e}",
                    from.canonical_name(),
                    to.canonical_name()
                )
            });
            assert!(
                rep.files_written > 0,
                "convert {} -> {} wrote 0 files",
                from.canonical_name(),
                to.canonical_name()
            );

            // Verify converted output passes the TARGET standard's `is_on_standard`!
            let dst_std = get_internal_standard(to);
            let files = collect_workspace_files(&dst.path).unwrap();
            let check = dst_std.is_on_standard(&dst.path, &files).unwrap();
            assert!(
                check.compliant,
                "convert {} -> {} produced non-compliant {} output:\n{}",
                from.canonical_name(),
                to.canonical_name(),
                to.canonical_name(),
                check.format_human()
            );
            pairs_tested += 1;
        }
    }
    assert_eq!(
        pairs_tested, 12,
        "all 12 off-diagonal conversions in 4x4 matrix must pass"
    );
}

#[test]
fn multihop_roundtrip_dicom_smart_bids_brats_smart_dicom_and_view_map() {
    let repo_dir = TestTempDir::new("multihop_repo");
    init_repo_in(&repo_dir.path, "DICOM").unwrap();

    let (orig_study_uid, orig_series_uid, orig_sop_uids) = write_oblique_dicom_series(
        &repo_dir.join("PAT-OBLIQUE/ST1/SE1"),
        "PAT-OBLIQUE",
        8,
        6,
        4,
    );

    // 1. Stage & commit in DICOM view
    add_in(&repo_dir.path, &[]).unwrap();
    let c1 = commit_in(
        &repo_dir.path,
        "Initial oblique DICOM series",
        Some("tester"),
    )
    .unwrap();
    assert_eq!(c1.to_hex().len(), 64);

    // 2. Switch DICOM -> SMART: verify NIfTI-1 (since DICOM upload dims fit i16::MAX) & `.git-med/view_map.json`
    switch_view_in(&repo_dir.path, "SMART").unwrap();
    assert!(
        !has_any_dot_view_files(&repo_dir.path),
        "must NEVER emit hidden .view.* dotfiles"
    );
    assert!(repo_dir.join(".git-med/view_map.json").is_file());

    let smart_niis = find_files_with_ext(&repo_dir.path, ".nii.gz");
    assert_eq!(smart_niis.len(), 1);
    let smart_vol = NiftiVolume::read_from_path(&smart_niis[0]).unwrap();
    assert_eq!(smart_vol.version, NiftiVersion::Nifti1);
    assert_eq!(smart_vol.dims, vec![8, 6, 4]);
    let orig_voxels = smart_vol.to_f64_voxels(true);
    let orig_affine = smart_vol.affine;

    // 3. Switch SMART -> BIDS -> check compliance, zero `.view.*`, NIfTI-1
    switch_view_in(&repo_dir.path, "BIDS").unwrap();
    assert!(!has_any_dot_view_files(&repo_dir.path));
    assert!(repo_dir.join("dataset_description.json").is_file());
    let bids_niis = find_files_with_ext(&repo_dir.path, ".nii.gz");
    assert_eq!(bids_niis.len(), 1);
    assert_eq!(
        detect_nifti_gz_version(&bids_niis[0]).unwrap(),
        NiftiVersion::Nifti1
    );

    // 4. Switch BIDS -> BraTS -> verify NIfTI-1 and meta objects in repo untouched
    let layout = RepoLayout::worktree(&repo_dir.path);
    let idx_before_brats = TreeNode::load_index(&layout.index_path()).unwrap();
    let meta_hashes_before: Vec<_> = idx_before_brats
        .flatten()
        .into_iter()
        .filter(|e| e.path.ends_with(".json"))
        .map(|e| (e.path, e.object_hash))
        .collect();

    switch_view_in(&repo_dir.path, "BraTS").unwrap();
    assert!(!has_any_dot_view_files(&repo_dir.path));
    let brats_niis = find_files_with_ext(&repo_dir.path, ".nii.gz");
    assert_eq!(brats_niis.len(), 1);
    assert_eq!(
        detect_nifti_gz_version(&brats_niis[0]).unwrap(),
        NiftiVersion::Nifti1
    );

    let idx_after_brats = TreeNode::load_index(&layout.index_path()).unwrap();
    let meta_hashes_after: Vec<_> = idx_after_brats
        .flatten()
        .into_iter()
        .filter(|e| e.path.ends_with(".json"))
        .map(|e| (e.path, e.object_hash))
        .collect();
    assert_eq!(
        meta_hashes_before, meta_hashes_after,
        "BraTS export MUST NEVER modify _meta.json / .meta.json / segmentation_keys.json!"
    );

    // 5. Switch BraTS -> SMART -> DICOM and verify voxel fidelity, affine & hospital PACS SOPInstanceUIDs!
    switch_view_in(&repo_dir.path, "SMART").unwrap();
    switch_view_in(&repo_dir.path, "DICOM").unwrap();
    assert!(!has_any_dot_view_files(&repo_dir.path));

    let exported_dcms = find_files_with_ext(&repo_dir.path, ".dcm");
    assert_eq!(exported_dcms.len(), 4);
    let mut exported_sops = Vec::new();
    for dcm in &exported_dcms {
        let s = read_dicom_slice(dcm).unwrap();
        assert_eq!(s.study_instance_uid, orig_study_uid);
        assert_eq!(s.series_instance_uid, orig_series_uid);
        exported_sops.push(s.sop_instance_uid);
    }
    assert_eq!(
        exported_sops, orig_sop_uids,
        "Hospital PACS round-trip MUST preserve exact original clinical SOPInstanceUIDs!"
    );

    // Re-convert exported DICOM back to SMART and compare voxels & oblique affine!
    let verify_smart = TestTempDir::new("verify_roundtrip");
    convert_dirs("DICOM", "SMART", &repo_dir.path, &verify_smart.path, None).unwrap();
    let rt_niis = find_files_with_ext(&verify_smart.path, ".nii.gz");
    let rt_vol = NiftiVolume::read_from_path(&rt_niis[0]).unwrap();
    assert_eq!(rt_vol.dims, vec![8, 6, 4]);
    let rt_voxels = rt_vol.to_f64_voxels(true);
    for (a, b) in orig_voxels.iter().zip(rt_voxels.iter()) {
        assert!((a - b).abs() < 1e-3, "voxel drift: {a} vs {b}");
    }
    for (r, (orig_row, rt_row)) in orig_affine.iter().zip(&rt_vol.affine).enumerate() {
        for (c, (oa, ra)) in orig_row.iter().zip(rt_row).enumerate() {
            assert!(
                (oa - ra).abs() < 1e-3,
                "affine drift at [{r}][{c}]: {oa} vs {ra}"
            );
        }
    }
}

#[test]
fn smart_preserves_nifti2_while_bids_and_brats_emit_nifti1_when_possible() {
    let tmp = TestTempDir::new("nifti2_rule");
    init_repo_in(&tmp.path, "SMART").unwrap();

    let sub = "99999999-1111-4222-8333-444444444444";
    fs::write(tmp.join("smart.json"), r#"{"smart_version": "0.1.0-rc"}"#).unwrap();
    let rel = format!("data/raw/{sub}/study-01/series-01/t1n.nii.gz");
    let vol2 = make_synthetic_nifti(
        NiftiVersion::Nifti2,
        [8, 8, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    vol2.write_nii_gz(&tmp.join(&rel), Some(NiftiVersion::Nifti2))
        .unwrap();
    assert_eq!(
        detect_nifti_gz_version(&tmp.join(&rel)).unwrap(),
        NiftiVersion::Nifti2
    );

    add_in(&tmp.path, &[]).unwrap();
    commit_in(&tmp.path, "Upload NIfTI-2 scan", Some("tester")).unwrap();

    // Re-materializing in SMART preserves NIfTI-2!
    switch_view_in(&tmp.path, "SMART").unwrap();
    assert_eq!(
        detect_nifti_gz_version(&tmp.join(&rel)).unwrap(),
        NiftiVersion::Nifti2
    );

    // Switching to BIDS emits NIfTI-1 (dims [8,8,4] fit i16::MAX)
    switch_view_in(&tmp.path, "BIDS").unwrap();
    let bids_niis = find_files_with_ext(&tmp.path, ".nii.gz");
    assert_eq!(
        detect_nifti_gz_version(&bids_niis[0]).unwrap(),
        NiftiVersion::Nifti1
    );

    // Switching to BraTS emits NIfTI-1 (dims [8,8,4] fit i16::MAX)
    switch_view_in(&tmp.path, "BraTS").unwrap();
    let brats_niis = find_files_with_ext(&tmp.path, ".nii.gz");
    assert_eq!(
        detect_nifti_gz_version(&brats_niis[0]).unwrap(),
        NiftiVersion::Nifti1
    );

    // Switching back to SMART still serves the original untouched NIfTI-2!
    switch_view_in(&tmp.path, "SMART").unwrap();
    assert_eq!(
        detect_nifti_gz_version(&tmp.join(&rel)).unwrap(),
        NiftiVersion::Nifti2
    );

    // Sanity check meta object readability
    let layout = RepoLayout::worktree(&tmp.path);
    let idx = TreeNode::load_index(&layout.index_path()).unwrap();
    let smart_oh = idx.get_path("smart.json").unwrap().object_hash.unwrap();
    let (_, body) = read_object(&layout, &smart_oh).unwrap();
    assert!(String::from_utf8_lossy(&body).contains("0.1.0-rc"));
}
