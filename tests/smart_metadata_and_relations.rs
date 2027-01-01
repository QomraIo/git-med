mod common;

use common::{TestTempDir, make_synthetic_nifti, oblique_ras_affine};
use std::fs;

use common::init_repo_in;
use git_med::codecs::nifti::NiftiVersion;
use git_med::core::add::add_in;
use git_med::smart::meta::resolve_effective_meta_in_tree;
use git_med::smart::relations::resolve_relations_in_tree;
use git_med::storage::RepoLayout;
use git_med::storage::tree::TreeNode;

#[test]
fn hierarchical_meta_inheritance_and_data_open_privacy_isolation() {
    let tmp = TestTempDir::new("smart_meta_inherit");
    init_repo_in(&tmp.path, "SMART").unwrap();

    let sub = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    fs::write(tmp.join("smart.json"), r#"{"smart_version": "0.1.0-rc"}"#).unwrap();
    fs::write(
        tmp.join("_meta.json"),
        r#"{"site": "HospitalA", "scanner": {"vendor": "Siemens", "tesla": 3.0}}"#,
    )
    .unwrap();
    fs::write(
        tmp.join("_restricted_meta.json"),
        r#"{"mrn_secret": "MRN-99999", "phi_flag": true}"#,
    )
    .unwrap();

    // Private raw data
    let raw_scan = format!("data/raw/{sub}/study-01/series-01/t1.nii.gz");
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    vol.write_nii_gz(&tmp.join(&raw_scan), Some(NiftiVersion::Nifti1))
        .unwrap();
    fs::write(
        tmp.join("data/raw/_meta.json"),
        r#"{"scanner": {"tesla": 1.5}, "raw_only": true}"#,
    )
    .unwrap();
    fs::write(
        tmp.join(format!("{raw_scan}.meta.json")),
        r#"{"sequence": "MPRAGE"}"#,
    )
    .unwrap();

    // Public open data (MUST inherit open `_meta.json` from L0, NEVER `_restricted_meta.json`, NEVER sibling `data/raw/_meta.json`)
    let open_scan = format!("data/open/{sub}/study-01/series-01/t1_deid.nii.gz");
    vol.write_nii_gz(&tmp.join(&open_scan), Some(NiftiVersion::Nifti1))
        .unwrap();

    add_in(&tmp.path, &[]).unwrap();
    let layout = RepoLayout::worktree(&tmp.path);
    let tree = TreeNode::load_index(&layout.index_path()).unwrap();

    let raw_meta = resolve_effective_meta_in_tree(&layout, &tree, &raw_scan, true).unwrap();
    assert_eq!(raw_meta["site"], "HospitalA");
    assert_eq!(raw_meta["scanner"]["vendor"], "Siemens"); // deep-merged from L0
    assert_eq!(raw_meta["scanner"]["tesla"], 1.5); // overridden by data/raw/_meta.json
    assert_eq!(raw_meta["sequence"], "MPRAGE"); // exact-filename sidecar override
    assert_eq!(raw_meta["mrn_secret"], "MRN-99999"); // restricted included when authorized

    let open_meta = resolve_effective_meta_in_tree(&layout, &tree, &open_scan, true).unwrap();
    assert_eq!(open_meta["site"], "HospitalA");
    assert_eq!(open_meta["scanner"]["tesla"], 3.0); // NOT polluted by sibling data/raw
    assert!(open_meta.get("raw_only").is_none());
    assert!(
        open_meta.get("mrn_secret").is_none(),
        "data/open MUST NEVER inherit _restricted_meta.json!"
    );
}

#[test]
fn implicit_and_explicit_relations_with_exclude_override() {
    let tmp = TestTempDir::new("smart_relations");
    init_repo_in(&tmp.path, "SMART").unwrap();

    let sub = "12345678-1234-4123-8123-1234567890ab";
    fs::write(tmp.join("smart.json"), r#"{"smart_version": "0.1.0-rc"}"#).unwrap();

    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 2],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    let raw_s1 = format!("data/raw/{sub}/study-01/series-t1/t1.nii.gz");
    let raw_s2 = format!("data/raw/{sub}/study-01/series-t2/t2.nii.gz");
    let open_s1 = format!("data/open/{sub}/study-01/series-t1/t1_open.nii.gz");
    for p in [&raw_s1, &raw_s2, &open_s1] {
        vol.write_nii_gz(&tmp.join(p), Some(NiftiVersion::Nifti1))
            .unwrap();
    }

    // Study-level segmentation (L4) with folder `_meta.json` targeting `data/*` but excluding `data/open`
    fs::create_dir_all(tmp.join("segmentation/nnunet")).unwrap();
    fs::write(
        tmp.join("segmentation/segmentation_keys.json"),
        r#"{"type":"deterministic","value":{"0":"bg","1":"lesion"}}"#,
    )
    .unwrap();
    fs::write(
        tmp.join("segmentation/nnunet/_meta.json"),
        r#"{"target_sources": ["data/*"], "exclude_sources": ["data/open"]}"#,
    )
    .unwrap();
    let seg_study = format!("segmentation/nnunet/{sub}/study-01/label.nii.gz");
    vol.write_nii_gz(&tmp.join(&seg_study), Some(NiftiVersion::Nifti1))
        .unwrap();

    // Explicit sidecar override targeting ONLY `raw_s2`
    let seg_explicit = format!("segmentation/manual/{sub}/study-01/focused.nii.gz");
    vol.write_nii_gz(&tmp.join(&seg_explicit), Some(NiftiVersion::Nifti1))
        .unwrap();
    fs::write(
        tmp.join(format!("{seg_explicit}.relations.json")),
        serde_json::to_vec_pretty(&serde_json::json!({ "targets": [raw_s2] })).unwrap(),
    )
    .unwrap();

    add_in(&tmp.path, &[]).unwrap();
    let layout = RepoLayout::worktree(&tmp.path);
    let tree = TreeNode::load_index(&layout.index_path()).unwrap();

    // Implicit: study-level mask matches BOTH series under `data/raw`, EXCLUDING `data/open`!
    let rel_imp = resolve_relations_in_tree(&layout, &tree, &seg_study).unwrap();
    assert!(!rel_imp.explicit);
    assert_eq!(rel_imp.target_paths, vec![raw_s1.clone(), raw_s2.clone()]);

    // Explicit: `.relations.json` overrides implicit scoping
    let rel_exp = resolve_relations_in_tree(&layout, &tree, &seg_explicit).unwrap();
    assert!(rel_exp.explicit);
    assert_eq!(rel_exp.target_paths, vec![raw_s2]);
}
