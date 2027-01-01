//! Pure-Rust biomedical imaging codecs: NIfTI-1/NIfTI-2, DICOM Part 10 (including JPEG 2000 & HTJ2K),
//! spatial `f64` RAS+/LPS affine math, and OME-Zarr directory store validation.

pub mod affine;
pub mod dicom;
pub mod dicom_nifti;
pub mod nifti;
pub mod ome_zarr;
