mod common;

use common::{
    TestTempDir, make_deterministic_3d_mask, make_seg_keys, make_synthetic_nifti,
    oblique_ras_affine,
};
use std::collections::BTreeMap;
use std::fs;

use common::{init_repo_in, write_minimal_ome_zarr};
use git_med::codecs::nifti::NiftiVersion;
use git_med::core::add::add_in;
use git_med::core::commit::commit_in;
use git_med::core::purge::purge_path_in;
use git_med::smart::meta::read_json_from_tree;
use git_med::smart::mix::{
    ConflictStrategy, MixSource, commit_resolutions, inspect_resolutions, mix_commits,
};
use git_med::smart::segmentation::SegmentationType;
use git_med::storage::RepoLayout;
use git_med::storage::commit::load_tree_from_commit;
use git_med::storage::lfs::is_lfs_purged;

#[test]
fn three_cohort_heterogeneous_smart_mix_and_goal_driven_harmonization() {
    let shared_sub = "aaaaaaaa-1111-4222-8333-bbbbbbbbbbbb";
    let only_b_sub = "cccccccc-2222-4333-8444-dddddddddddd";
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [6, 6, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );

    // Cohort A: Glioma (segmentation_keys: 0=bg, 1=glioma_core, 2=edema) + 1 purged scan
    let dir_a = TestTempDir::new("mix_cohort_a");
    init_repo_in(&dir_a.path, "SMART").unwrap();
    fs::write(dir_a.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    let scan_a1 = format!("data/raw/{shared_sub}/study-01/series-t1/t1.nii.gz");
    let scan_a_purged = format!("data/raw/{shared_sub}/study-01/series-purged/phi.nii.gz");
    vol.write_nii_gz(&dir_a.join(&scan_a1), Some(NiftiVersion::Nifti1))
        .unwrap();
    vol.write_nii_gz(&dir_a.join(&scan_a_purged), Some(NiftiVersion::Nifti1))
        .unwrap();

    fs::create_dir_all(dir_a.join("segmentation")).unwrap();
    let sk_a = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "background"), ("1", "glioma_core"), ("2", "edema")],
        None,
        None,
    );
    fs::write(
        dir_a.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&sk_a).unwrap(),
    )
    .unwrap();
    let seg_a = format!("segmentation/nnunet_a/{shared_sub}/study-01/glioma.nii.gz");
    make_deterministic_3d_mask([6, 6, 4], 2)
        .write_nii_gz(&dir_a.join(&seg_a), Some(NiftiVersion::Nifti1))
        .unwrap();

    add_in(&dir_a.path, &[]).unwrap();
    let purged_blake3 =
        purge_path_in(&dir_a.path, &scan_a_purged, Some("gdpr_test".into())).unwrap();
    let commit_a = commit_in(&dir_a.path, "Cohort A glioma", Some("alice")).unwrap();

    // Cohort B: Metastasis (divergent segmentation_keys: 0=bg, 1=metastasis_lesion) on shared + new subject
    let dir_b = TestTempDir::new("mix_cohort_b");
    init_repo_in(&dir_b.path, "SMART").unwrap();
    fs::write(dir_b.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    let scan_b1 = format!("data/raw/{only_b_sub}/study-01/series-t1/t1.nii.gz");
    vol.write_nii_gz(&dir_b.join(&scan_b1), Some(NiftiVersion::Nifti1))
        .unwrap();
    fs::create_dir_all(dir_b.join("segmentation")).unwrap();
    let sk_b = make_seg_keys(
        SegmentationType::Deterministic,
        &[("0", "background"), ("1", "metastasis_lesion")],
        None,
        None,
    );
    fs::write(
        dir_b.join("segmentation/segmentation_keys.json"),
        serde_json::to_vec_pretty(&sk_b).unwrap(),
    )
    .unwrap();
    let seg_b = format!("segmentation/manual_b/{only_b_sub}/study-01/met.nii.gz");
    make_deterministic_3d_mask([6, 6, 4], 1)
        .write_nii_gz(&dir_b.join(&seg_b), Some(NiftiVersion::Nifti1))
        .unwrap();
    add_in(&dir_b.path, &[]).unwrap();
    let commit_b = commit_in(&dir_b.path, "Cohort B metastasis", Some("bob")).unwrap();

    // Cohort C: Pathology OME-Zarr for shared subject UUID
    let dir_c = TestTempDir::new("mix_cohort_c");
    init_repo_in(&dir_c.path, "SMART").unwrap();
    fs::write(dir_c.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
    let zarr_c = format!("data/wsi/{shared_sub}/study-01/series-he/slide.ome.zarr");
    write_minimal_ome_zarr(&dir_c.join(&zarr_c), "wsi", [4, 4]).unwrap();
    add_in(&dir_c.path, &[]).unwrap();
    let commit_c = commit_in(&dir_c.path, "Cohort C WSI", Some("carol")).unwrap();

    // Execute automatic SMART v0.1.0-rc mix into fresh target repo
    let target_dir = TestTempDir::new("mix_target");
    init_repo_in(&target_dir.path, "SMART").unwrap();
    let target_layout = RepoLayout::worktree(&target_dir.path);

    let sources = vec![
        MixSource {
            repo_spec: "org/cohort-glioma".into(),
            branch: "main".into(),
            commit_hash: commit_a,
            layout: RepoLayout::worktree(&dir_a.path),
        },
        MixSource {
            repo_spec: "org/cohort-metastasis".into(),
            branch: "main".into(),
            commit_hash: commit_b,
            layout: RepoLayout::worktree(&dir_b.path),
        },
        MixSource {
            repo_spec: "org/cohort-wsi".into(),
            branch: "main".into(),
            commit_hash: commit_c,
            layout: RepoLayout::worktree(&dir_c.path),
        },
    ];

    let mix_res = mix_commits(
        &sources,
        "org/combined-oncology",
        &target_layout,
        None,
        ConflictStrategy::Abort,
        "mixer",
        None,
    )
    .expect("SMART 3-cohort mix failed");

    // 1. Verify subject alignment, provenance stamping, scoped segmentation_keys, and purged preservation
    assert_eq!(mix_res.subjects_aligned, 2); // shared_sub aligned across A & C + only_b_sub from B
    assert!(mix_res.harmonization_needed);
    assert_eq!(mix_res.segmentation_keys.len(), 2);
    assert_eq!(mix_res.purged_entries_preserved, 1);
    assert!(is_lfs_purged(&target_layout, &purged_blake3));

    let mixed_tree = load_tree_from_commit(&target_layout, &mix_res.commit_hash).unwrap();
    // Primary un-scoped `segmentation_keys.json` removed; replaced by 2 scoped `segmentation_keys_<short_id>.json`
    assert!(
        mixed_tree
            .get_path("segmentation/segmentation_keys.json")
            .is_none()
    );
    for sk_rep in &mix_res.segmentation_keys {
        assert!(mixed_tree.get_path(&sk_rep.key_file).is_some());
        assert!(
            mixed_tree
                .get_path(sk_rep.relations_file.as_ref().unwrap())
                .is_some()
        );
        assert!(sk_rep.provenance.as_ref().unwrap().contains('@'));
        assert!(sk_rep.provenance.as_ref().unwrap().contains('#'));
    }

    // Verify per-file `.meta.json` has `"origin": "repo@branch#commit"`
    let meta_a = read_json_from_tree(&target_layout, &mixed_tree, &format!("{scan_a1}.meta.json"))
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_a["origin"].as_str().unwrap(),
        format!("org/cohort-glioma@main#{}", commit_a.to_hex())
    );

    // 2. Inspect resolutions -> pending_resolution
    let before = inspect_resolutions(&target_layout, &mix_res.commit_hash).unwrap();
    assert_eq!(before.harmonization_status, "pending_resolution");
    assert_eq!(before.schemas.len(), 2);

    // 3. Goal-driven harmonization: unify glioma_core + metastasis_lesion -> "anomaly"
    let mut updates = Vec::new();
    for s in &before.schemas {
        let mut map = BTreeMap::new();
        for label in s.keys.values() {
            if label == "background" {
                map.insert(label.clone(), "background".to_string());
            } else {
                map.insert(label.clone(), "anomaly".to_string());
            }
        }
        updates.push((s.short_id.clone(), map));
    }

    let (harm_commit, written, all_resolved) = commit_resolutions(
        &target_layout,
        &mix_res.commit_hash,
        &updates,
        "harmonizer",
        Some("Unify lesions into single anomaly class"),
    )
    .unwrap();
    assert!(all_resolved);
    assert_eq!(written.len(), 2);

    // Verify voxel LFS pointer hash is 100% unchanged after harmonization (metadata-only!)
    let harm_tree = load_tree_from_commit(&target_layout, &harm_commit).unwrap();
    assert_eq!(
        mixed_tree.get_path(&seg_a).unwrap().object_hash,
        harm_tree.get_path(&seg_a).unwrap().object_hash
    );

    let after = inspect_resolutions(&target_layout, &harm_commit).unwrap();
    assert_eq!(after.harmonization_status, "harmonized");
}

#[test]
fn mix_auto_merges_root_readme_and_meta_under_abort_strategy() {
    let dir_a = TestTempDir::new("mix_readme_a");
    let dir_b = TestTempDir::new("mix_readme_b");
    let target = TestTempDir::new("mix_readme_target");
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [4, 4, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );

    let mut commits = Vec::new();
    for (dir, title, modality, sub) in [
        (
            &dir_a,
            "Glioma Cohort A",
            "MRI",
            "11111111-1111-4111-8111-111111111111",
        ),
        (
            &dir_b,
            "Metastasis Cohort B",
            "CT",
            "22222222-2222-4222-8222-222222222222",
        ),
    ] {
        init_repo_in(&dir.path, "SMART").unwrap();
        fs::write(dir.join("smart.json"), r#"{"smart_version":"0.1.0-rc"}"#).unwrap();
        fs::write(
            dir.join("README.md"),
            format!("# {title}\n\nDetails for {title}.\n"),
        )
        .unwrap();
        fs::write(
            dir.join("_meta.json"),
            serde_json::json!({ "title": title, "modality": [modality], "anatomy": ["Brain"] })
                .to_string(),
        )
        .unwrap();
        let scan_path = dir.join(format!("data/raw/{sub}/study_01/series_01/scan.nii.gz"));
        fs::create_dir_all(scan_path.parent().unwrap()).unwrap();
        vol.write_nii_gz(&scan_path, Some(NiftiVersion::Nifti1))
            .unwrap();
        add_in(&dir.path, &[]).unwrap();
        commits.push(commit_in(&dir.path, &format!("init {title}"), Some("alice")).unwrap());
    }

    init_repo_in(&target.path, "SMART").unwrap();
    let layout_a = RepoLayout::discover(&dir_a.path).unwrap();
    let layout_b = RepoLayout::discover(&dir_b.path).unwrap();
    let target_layout = RepoLayout::discover(&target.path).unwrap();

    let res = mix_commits(
        &[
            MixSource {
                repo_spec: "org/cohort-a".to_string(),
                branch: "main".to_string(),
                commit_hash: commits[0],
                layout: layout_a,
            },
            MixSource {
                repo_spec: "org/cohort-b".to_string(),
                branch: "main".to_string(),
                commit_hash: commits[1],
                layout: layout_b,
            },
        ],
        "org/mixed",
        &target_layout,
        None,
        ConflictStrategy::Abort,
        "tester",
        None,
    )
    .expect("mixing distinct README.md and root _meta.json should auto-merge cleanly");

    let mixed_tree = load_tree_from_commit(&target_layout, &res.commit_hash).unwrap();
    let readme_entries: Vec<_> = mixed_tree
        .flatten()
        .into_iter()
        .filter(|e| e.path == "README.md")
        .collect();
    assert_eq!(
        readme_entries.len(),
        1,
        "merged tree must have exactly one README.md entry (no Blob+Meta duplicate)"
    );
    let readme_oh = readme_entries[0].object_hash;
    let (_, readme_bytes) =
        git_med::storage::object::read_object(&target_layout, &readme_oh).unwrap();
    let readme = String::from_utf8(readme_bytes).unwrap();
    assert!(readme.contains("Glioma Cohort A"));
    assert!(readme.contains("Metastasis Cohort B"));

    let meta = read_json_from_tree(&target_layout, &mixed_tree, "_meta.json")
        .unwrap()
        .unwrap();
    let mods = meta["modality"].as_array().unwrap();
    assert_eq!(mods.len(), 2);
}
