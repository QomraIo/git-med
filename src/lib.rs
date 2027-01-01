//! `git-med` — SMART v0.1.0-rc compliant medical data version control library.
//!
//! Provides content-addressed SHA-256 Git object storage paired with BLAKE3 LFS
//! payloads (including atomic `*.ome.zarr/` directory trees), lossless NIfTI/DICOM
//! codecs, SMART v0.1.0-rc validation/mixing/PL0 harmonization, bidirectional
//! view conversion (`SMART`, `DICOM`, `BIDS`, `BraTS`, and custom Python standards),
//! and canonical Git Smart HTTP / LFS wire protocol codecs shared with `git-med-forge`.

pub mod codecs;
pub mod core;
pub mod remote;
pub mod smart;
pub mod storage;
pub mod views;
