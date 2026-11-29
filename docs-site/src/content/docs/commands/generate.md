---
title: git-med generate
description: Generate synthetic medical datasets (DICOM, BraTS, SMART) for testing
---

## How to use
`git-med generate <brats|dicom|smart|all> <output_dir> [n_subjects] [study_per_subjects] [file_per_study]`

## What
Generates synthetic biomedical imaging datasets (BraTS NIfTI files, DICOM series with standard metadata tags, or SMART JSON hierarchies) for testing, development, and validation.

When generating a single view (`brats`, `dicom`, or `smart`) inside a `git-med` repository whose active `.git-med/VIEW` differs from the requested format, `git-med generate` automatically switches the repository view (rematerializing any existing tracked files) before generating new data. Running `git-med generate all` leaves `.git-med/VIEW` unchanged.

## Git similarity
| Aspect | git-med | Git | Key Differences |
| --- | --- | --- | --- |
| Core Concept | Built-in medical dataset generator | N/A | Git has no built-in data generator; `git-med` provides native synthetic medical data creation for development and benchmarks. |
| Supported Modalities | BraTS (NIfTI), DICOM (SOP series), SMART (JSON metadata hierarchies) | N/A | Tailored specifically to biomedical research data structures. |
| Parameter Customization | Configures subject counts, studies per subject, and files per series | N/A | Enables deterministic scalability testing for large datasets. |
