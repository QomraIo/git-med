use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::hash::{LfsHash, ObjectHash};

/// DICOM SOPInstanceUID provenance stored inside `<exact_filename>.meta.json`.
/// Note: `branch` is intentionally excluded from the UID mapping key per SMART v0.1.0-rc Section 6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DicomUidProvenance {
    /// Original clinical SOPInstanceUID(s) in slice order (length 1 for single-instance, N for stacked 3D series).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub original_sop_instance_uids: Vec<String>,
    /// BLAKE3 digest of the canonical payload when the original clinical SOP UIDs were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_content_blake3: Option<LfsHash>,
    /// Optional explicit origin commit (populated on `mix` or external import; resolved from DAG otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_commit: Option<ObjectHash>,
    /// Original clinical StudyInstanceUID / SeriesInstanceUID / FrameOfReferenceUID if DICOM-origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_of_reference_uid: Option<String>,
}

/// Derive a deterministic, DICOM PS3.5-valid `2.25.<uint128>` UID (<= 44 chars, strictly <= 64 UI VR limit).
/// Branch name is NEVER included in the hash preimage.
pub fn derive_dicom_uid(
    origin_commit: &ObjectHash,
    canonical_smart_path: &str,
    scope_tag: &str,
    slice_index: Option<usize>,
    deid_salt: Option<&[u8]>,
) -> String {
    let mut preimage = Vec::new();
    preimage.extend_from_slice(b"git-med:dicom-uid:v1\0");
    preimage.extend_from_slice(origin_commit.to_hex().as_bytes());
    preimage.push(0);
    preimage.extend_from_slice(canonical_smart_path.trim_matches('/').as_bytes());
    preimage.push(0);
    preimage.extend_from_slice(scope_tag.as_bytes());
    if let Some(idx) = slice_index {
        preimage.push(0);
        preimage.extend_from_slice(idx.to_string().as_bytes());
    }
    if let Some(salt) = deid_salt {
        preimage.push(0);
        preimage.extend_from_slice(b"salt:");
        preimage.extend_from_slice(salt);
    }

    let digest = ObjectHash::hash_raw(&preimage);
    let mut raw16 = [0u8; 16];
    raw16.copy_from_slice(&digest.as_bytes()[..16]);
    // Set RFC 4122 UUID version 5 / variant bits per DICOM PS3.5 Annex B.2
    raw16[6] = (raw16[6] & 0x0F) | 0x50;
    raw16[8] = (raw16[8] & 0x3F) | 0x80;
    let uuid = Uuid::from_bytes(raw16);
    let as_u128 = uuid.as_u128();
    format!("2.25.{as_u128}")
}

/// Resolve the `SOPInstanceUID` for slice `slice_idx` when exporting to DICOM:
/// 1. Unmodified clinical DICOM (original SOP UID exists AND `current_blake3 == original_content_blake3`
///    AND no `deid_salt` is set): preserve the exact original clinical `SOPInstanceUID`.
/// 2. Modified clinical DICOM (`current_blake3 != original_content_blake3`): mint a fresh deterministic
///    `2.25.<uint128>` anchored to `effective_commit` (the modifying commit).
/// 3. Non-DICOM / new research asset (or de-identified external release with `deid_salt`): mint a
///    deterministic `2.25.<uint128>` from `(effective_commit, canonical_smart_path, slice_idx, deid_salt)`.
pub fn resolve_sop_instance_uid(
    provenance: Option<&DicomUidProvenance>,
    current_blake3: &LfsHash,
    effective_commit: &ObjectHash,
    canonical_smart_path: &str,
    slice_idx: usize,
    deid_salt: Option<&[u8]>,
) -> String {
    if deid_salt.is_none() {
        if let Some(prov) = provenance {
            if prov.original_content_blake3.as_ref() == Some(current_blake3) {
                if let Some(orig) = prov.original_sop_instance_uids.get(slice_idx) {
                    if !orig.trim().is_empty() {
                        return orig.trim().to_string();
                    }
                }
            }
        }
    }
    derive_dicom_uid(
        effective_commit,
        canonical_smart_path,
        "sop",
        Some(slice_idx),
        deid_salt,
    )
}

/// Validate a DICOM UID string against PS3.5 VR=UI rules (digits & dots only, <=64 chars, no leading zero components).
pub fn is_valid_dicom_uid(uid: &str) -> bool {
    if uid.is_empty() || uid.len() > 64 || uid.starts_with('.') || uid.ends_with('.') {
        return false;
    }
    for comp in uid.split('.') {
        if comp.is_empty() || !comp.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if comp.len() > 1 && comp.starts_with('0') {
            return false;
        }
    }
    true
}
