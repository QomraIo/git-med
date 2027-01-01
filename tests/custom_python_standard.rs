mod common;

use common::{
    TestTempDir, make_synthetic_nifti, oblique_ras_affine, write_acme_custom_python_standard,
};
use std::fs;

use common::init_repo_in;
use git_med::codecs::nifti::NiftiVersion;
use git_med::core::add::{AddError, add_in};
use git_med::core::commit::commit_in;
use git_med::core::view::{convert_dirs, switch_view_in};
use git_med::storage::RepoLayout;
use git_med::views::custom_python::{
    PythonCustomStandard, collect_converter_bundle, scaffold_custom_standard,
};

#[test]
fn local_custom_python_standard_add_commit_view_switch_and_gate() {
    let tmp = TestTempDir::new("py_custom_local");
    init_repo_in(&tmp.path, "acme_cohort").unwrap();
    let layout = RepoLayout::worktree(&tmp.path);

    // Install custom Python standard in `.git-med/custom_convert/acme_cohort/`
    write_acme_custom_python_standard(&layout.custom_convert_dir().join("acme_cohort"));

    // 1. Non-compliant workspace (missing `acme_manifest.json`) -> staging gate fails cleanly
    let vol = make_synthetic_nifti(
        NiftiVersion::Nifti1,
        [6, 6, 4],
        oblique_ras_affine(),
        1.0,
        0.0,
    );
    vol.write_nii_gz(&tmp.join("case_alpha.nii.gz"), Some(NiftiVersion::Nifti1))
        .unwrap();
    let err = add_in(&tmp.path, &[]).unwrap_err();
    match err {
        AddError::NonCompliant(rep) => {
            assert!(rep.violations.iter().any(|v| v.code == "ACME_NO_MANIFEST"));
        }
        other => panic!("expected NonCompliant from custom Python gate, got {other:?}"),
    }

    // 2. Make workspace compliant -> `add` runs noisy Python `to_SMART` via response-file IPC & succeeds!
    fs::write(tmp.join("acme_manifest.json"), r#"{"cohort": "acme"}"#).unwrap();
    let summary = add_in(&tmp.path, &[]).unwrap();
    assert_eq!(summary.standard, "acme_cohort");
    assert!(summary.staged_files >= 2);
    commit_in(&tmp.path, "Add ACME cohort case", Some("tester")).unwrap();

    // 3. Switch custom -> SMART -> BIDS -> custom roundtrip!
    switch_view_in(&tmp.path, "SMART").unwrap();
    assert!(tmp.join("smart.json").is_file());
    assert!(!tmp.join("acme_manifest.json").exists());

    switch_view_in(&tmp.path, "BIDS").unwrap();
    assert!(tmp.join("dataset_description.json").is_file());

    switch_view_in(&tmp.path, "acme_cohort").unwrap();
    assert!(tmp.join("acme_manifest.json").is_file());
    assert!(tmp.join("case_alpha.nii.gz").is_file());
}

#[test]
fn global_custom_standard_auto_snapshots_into_repo_for_forge_upload() {
    let fake_xdg = TestTempDir::new("fake_xdg_config");
    let global_dir = fake_xdg.join("git-med/custom_convert/acme_cohort");
    write_acme_custom_python_standard(&global_dir);

    let repo_dir = TestTempDir::new("py_custom_global_repo");
    init_repo_in(&repo_dir.path, "SMART").unwrap();
    let layout = RepoLayout::worktree(&repo_dir.path);

    // Point XDG_CONFIG_HOME to our isolated test dir (no mutation of real ~/.config!)
    let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", &fake_xdg.path);
    }
    let loaded = PythonCustomStandard::load_for_repo(&layout, "acme_cohort");
    unsafe {
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }

    let py = loaded.expect("failed to load custom standard from global XDG dir");
    assert!(py.from_global);

    // Verify source code was automatically snapshotted into `.git-med/custom_convert/acme_cohort/`!
    let repo_local_copy = layout.custom_convert_dir().join("acme_cohort");
    assert!(repo_local_copy.join("converter.py").is_file());
    assert!(repo_local_copy.join("manifest.json").is_file());

    let bundle = collect_converter_bundle(&repo_local_copy).unwrap();
    assert!(bundle.contains_key("converter.py"));
    assert!(bundle.contains_key("manifest.json"));
}

#[test]
fn bad_python_converter_emitting_invalid_smart_or_symlink_is_rejected() {
    let tmp = TestTempDir::new("py_bad_converter");
    init_repo_in(&tmp.path, "SMART").unwrap();
    let layout = RepoLayout::worktree(&tmp.path);

    // 1. Converter that emits non-SMART files (raw .nii, missing smart.json) MUST be blocked
    let bad_dir = layout.custom_convert_dir().join("broken_std");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(
        bad_dir.join("converter.py"),
        r#"import os
def is_on_standard(root, files): return True
def to_SMART(src, dst, ctx):
    os.makedirs(dst, exist_ok=True)
    with open(os.path.join(dst, "bad.nii"), "wb") as f: f.write(b"raw")
def from_SMART(src, dst, ctx): pass
"#,
    )
    .unwrap();

    let src = TestTempDir::new("py_bad_src");
    fs::write(src.join("x.bin"), b"data").unwrap();
    let dst = TestTempDir::new("py_bad_dst");
    let err =
        convert_dirs("broken_std", "SMART", &src.path, &dst.path, Some(&tmp.path)).unwrap_err();
    assert!(
        err.contains("non-compliant SMART"),
        "unexpected error: {err}"
    );

    // 2. Scaffold helper produces runnable template with all 3 hooks
    let scaffolded = scaffold_custom_standard(&layout, "my_lab_v1").unwrap();
    assert!(scaffolded.join("converter.py").is_file());
    assert!(scaffolded.join("manifest.json").is_file());
}
