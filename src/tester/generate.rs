pub mod sample;

use sample::{brats, dicom, smart};
use std::fs;
use std::path::{Path, PathBuf};

use crate::core::view::{read_view_name, view_in};

/// Walk `output_dir` and its parent directories looking for a `.git-med` directory.
/// Returns the repository root if `output_dir` lies inside a `git-med` repository.
pub fn find_git_med_repo_root(output_dir: &Path) -> Option<PathBuf> {
    let abs = if output_dir.is_absolute() {
        output_dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(output_dir)
    };

    // Canonicalize the deepest existing ancestor so relative segments like `.` and `..` resolve cleanly.
    let mut existing = abs.as_path();
    while !existing.exists() {
        existing = existing.parent()?;
    }
    let start = fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());

    for ancestor in start.ancestors() {
        if ancestor.join(".git-med").is_dir() {
            return Some(ancestor.to_path_buf());
        }
    }

    None
}

/// If `output_dir` is inside a `git-med` repository whose active `VIEW` differs from `target_view`,
/// switch the repository view (rematerializing any existing tracked files) before generating data.
pub fn ensure_repo_view_before_generate(
    output_dir: &Path,
    target_view: &str,
) -> Result<Option<String>, String> {
    let target = target_view.trim().to_ascii_lowercase();
    if !matches!(target.as_str(), "smart" | "dicom" | "brats") {
        return Ok(None);
    }

    let Some(repo_root) = find_git_med_repo_root(output_dir) else {
        return Ok(None);
    };

    let view_path = repo_root.join(".git-med/VIEW");
    let current = read_view_name(&view_path)?;
    if current == target {
        return Ok(None);
    }

    let msg = view_in(&repo_root, Some(&target))?;
    Ok(Some(msg))
}

pub fn generate_in(args: &[String]) -> Result<(), String> {
    if args.len() < 4 {
        return Err(
            "Usage: git-med generate <brats|dicom|smart|all> <output_dir> [n_subjects] [study_per_subjects] [file_per_study/series]"
                .to_string(),
        );
    }

    let target_type = args[2].trim().to_ascii_lowercase();
    let output_dir = Path::new(&args[3]);

    let parse_arg = |idx: usize, default: usize| -> usize {
        args.get(idx)
            .and_then(|s| s.parse().ok())
            .unwrap_or(default)
    };

    let switch_view_if_in_repo = |target: &str| -> Result<(), String> {
        match ensure_repo_view_before_generate(output_dir, target) {
            Ok(Some(msg)) => {
                println!("{}", msg);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(format!(
                "git-med generate failed to switch view to '{}': {}",
                target, err
            )),
        }
    };

    match target_type.as_str() {
        "brats" => {
            switch_view_if_in_repo("brats")?;
            let n_subjects = parse_arg(4, 1);
            let study_per_subjects = parse_arg(5, 0);
            let file_per_study = parse_arg(6, 5);
            brats(output_dir, n_subjects, study_per_subjects, file_per_study);
            println!(
                "Generated BraTS sample dataset in {:?} (subjects: {}, studies: {}, files: {})",
                output_dir, n_subjects, study_per_subjects, file_per_study
            );
            Ok(())
        }
        "dicom" => {
            switch_view_if_in_repo("dicom")?;
            let n_subjects = parse_arg(4, 1);
            let study_per_subjects = parse_arg(5, 1);
            let series_per_study = parse_arg(6, 1);
            let file_per_series = parse_arg(7, 1);
            dicom(
                output_dir,
                n_subjects,
                study_per_subjects,
                series_per_study,
                file_per_series,
            );
            println!(
                "Generated DICOM sample dataset in {:?} (subjects: {}, studies: {}, series: {}, files: {})",
                output_dir, n_subjects, study_per_subjects, series_per_study, file_per_series
            );
            Ok(())
        }
        "smart" => {
            switch_view_if_in_repo("smart")?;
            let n_subjects = parse_arg(4, 1);
            let study_per_subjects = parse_arg(5, 1);
            let series_per_study = parse_arg(6, 1);
            let file_per_series = parse_arg(7, 1);
            let tasks: Vec<String> = if let Some(t) = args.get(8) {
                t.split(',').map(|s| s.trim().to_string()).collect()
            } else {
                vec![]
            };
            let tasks_ref: Vec<&str> = tasks.iter().map(|s| s.as_str()).collect();
            smart(
                output_dir,
                &tasks_ref,
                n_subjects,
                study_per_subjects,
                series_per_study,
                file_per_series,
            );
            println!(
                "Generated Smart sample dataset in {:?} (tasks: data [clinic, raw], segmentation [consensus, model_v1]; subjects: {}, studies: {}, series: {}, files: {})",
                output_dir, n_subjects, study_per_subjects, series_per_study, file_per_series
            );
            Ok(())
        }
        "all" => {
            let n_subjects = parse_arg(4, 1);
            let study_per_subjects = parse_arg(5, 1);
            let series_per_study = parse_arg(6, 1);
            let file_per_series = parse_arg(7, 1);
            let file_per_study = parse_arg(6, 5);

            let brats_dir = output_dir.join("brats");
            let dicom_dir = output_dir.join("dicom");
            let smart_dir = output_dir.join("smart");

            let brats_study = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
            brats(&brats_dir, n_subjects, brats_study, file_per_study);
            dicom(
                &dicom_dir,
                n_subjects,
                study_per_subjects,
                series_per_study,
                file_per_series,
            );
            smart(
                &smart_dir,
                &[],
                n_subjects,
                study_per_subjects,
                series_per_study,
                file_per_series,
            );
            println!(
                "Generated all sample datasets (brats, dicom, smart) in {:?}",
                output_dir
            );
            Ok(())
        }
        _ => Err(format!(
            "Unknown generate type: {}. Available: brats, dicom, smart, all",
            target_type
        )),
    }
}

pub fn generate(args: &[String]) {
    if let Err(err) = generate_in(args) {
        eprintln!("{}", err);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::add::add_in;
    use crate::core::init::init_at;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_GEN_TEST_ID: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_GEN_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "git_med_gen_test_{}_{}_{}",
                prefix,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("failed to create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn test_generate_switches_view_in_empty_repo_and_subdir() {
        let tmp = TempDir::new("empty_repo");
        init_at(&tmp.path);
        assert_eq!(read_view_name(&tmp.path.join(".git-med/VIEW")).unwrap(), "smart");

        // Generating dicom at repo root switches VIEW to dicom
        let args = vec![
            "git-med".to_string(),
            "generate".to_string(),
            "dicom".to_string(),
            tmp.path.to_string_lossy().to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
        ];
        generate(&args);
        assert_eq!(read_view_name(&tmp.path.join(".git-med/VIEW")).unwrap(), "dicom");

        // Generating brats inside a nested non-existent subdir still walks up and switches VIEW to brats
        let nested = tmp.path.join("nested/sub");
        let switched = ensure_repo_view_before_generate(&nested, "brats").unwrap();
        assert_eq!(switched.as_deref(), Some("Switched view to 'brats'"));
        assert_eq!(read_view_name(&tmp.path.join(".git-med/VIEW")).unwrap(), "brats");

        // Calling again with same active view is a no-op
        let noop = ensure_repo_view_before_generate(&tmp.path, "brats").unwrap();
        assert_eq!(noop, None);
    }

    #[test]
    fn test_generate_in_nonempty_repo_rematerializes_before_generating() {
        let tmp = TempDir::new("nonempty_repo");
        init_at(&tmp.path);

        // Start in SMART view, generate SMART data and stage it
        smart(&tmp.path, &["data"], 1, 1, 1, 1);
        add_in(&tmp.path).expect("add_in should succeed in smart view");
        assert!(tmp.path.join("data/clinic").is_dir());

        // Switching via ensure_repo_view_before_generate("dicom") calls full view_in(),
        // rematerializing existing tracked SMART files into DICOM layout before new files are generated
        let switched = ensure_repo_view_before_generate(&tmp.path, "dicom").unwrap();
        assert_eq!(switched.as_deref(), Some("Switched view to 'dicom'"));
        assert_eq!(read_view_name(&tmp.path.join(".git-med/VIEW")).unwrap(), "dicom");
        assert!(tmp.path.join("subject_001/study_001/series_001").is_dir());
    }

    #[test]
    fn test_generate_outside_repo_and_all_leave_view_untouched() {
        // Outside any git-med repo: does not fail and does not create .git-med
        let outside = TempDir::new("outside");
        let args = vec![
            "git-med".to_string(),
            "generate".to_string(),
            "dicom".to_string(),
            outside.path.to_string_lossy().to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
        ];
        generate(&args);
        assert!(!outside.path.join(".git-med").exists());

        // Inside a repo, `generate all` leaves .git-med/VIEW unchanged
        let repo = TempDir::new("all_unchanged");
        init_at(&repo.path);
        let all_args = vec![
            "git-med".to_string(),
            "generate".to_string(),
            "all".to_string(),
            repo.path.to_string_lossy().to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
            "1".to_string(),
        ];
        generate(&all_args);
        assert_eq!(read_view_name(&repo.path.join(".git-med/VIEW")).unwrap(), "smart");
    }

    #[test]
    fn test_generate_in_errors_on_unknown_type_and_missing_args() {
        let tmp = TempDir::new("invalid");
        let bad_type = vec![
            "git-med".to_string(),
            "generate".to_string(),
            "invalid_modality_xyz".to_string(),
            tmp.path.to_string_lossy().to_string(),
        ];
        let err = generate_in(&bad_type).expect_err("unknown generate type must fail");
        assert!(err.contains("Unknown generate type: invalid_modality_xyz"));

        let too_few = vec!["git-med".to_string(), "generate".to_string()];
        let usage_err = generate_in(&too_few).expect_err("missing args must fail");
        assert!(usage_err.contains("Usage: git-med generate"));
    }
}
