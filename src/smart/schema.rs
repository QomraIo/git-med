use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::{Uuid, Version};

pub const SMART_VERSION: &str = "0.1.0-rc";

pub const RESERVED_DATA_SOURCES: &[&str] = &[
    "open", "raw", "atlas", "stimuli", "coil", "kspace", "complex",
];

pub const GLOBAL_OPTIONAL_SUBJECT_PATHS: &[(&str, &str)] =
    &[("data", "atlas"), ("data", "stimuli")];

/// Root `smart.json` manifest (L0).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SmartManifest {
    pub smart_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for SmartManifest {
    fn default() -> Self {
        Self {
            smart_version: SMART_VERSION.to_string(),
            name: None,
            description: None,
            extra: BTreeMap::new(),
        }
    }
}

impl SmartManifest {
    pub fn to_pretty_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// `lower_seg := [a-z0-9][a-z0-9._-]*` (for L1 task and L2 source).
pub fn is_valid_lower_seg(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || s == "." || s == ".." {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

/// `segment := [A-Za-z0-9_.-]+` (for L4 study, L5 series, L6 instance).
pub fn is_valid_segment(s: &str) -> bool {
    if s.is_empty() || s == "." || s == ".." {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `short_id := [A-Za-z0-9_-]+` (for `segmentation_keys_<short_id>.json`).
pub fn is_valid_short_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validate canonical SMART provenance format `"repo_spec@branch#commit"`.
pub fn is_valid_provenance(p: &str) -> bool {
    let trimmed = p.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((repo_spec, rest)) = trimmed.split_once('@') else {
        return false;
    };
    let Some((branch, commit)) = rest.split_once('#') else {
        return false;
    };
    !repo_spec.is_empty() && !branch.is_empty() && !commit.is_empty()
}

/// Strict lowercase UUIDv4 check (`[0-9a-f]`, version 4, RFC 4122 variant).
pub fn is_lowercase_uuid_v4(s: &str) -> bool {
    if s.len() != 36 || s.bytes().any(|b| b.is_ascii_uppercase()) {
        return false;
    }
    match Uuid::parse_str(s) {
        Ok(u) => u.get_version() == Some(Version::Random),
        Err(_) => false,
    }
}

/// Returns `true` if `s` matches ANY UUID syntax (any version, upper or lower case).
/// Used to enforce that global directories under `data/atlas/` and `data/stimuli/` do not look like UUIDs.
pub fn looks_like_any_uuid(s: &str) -> bool {
    s.len() == 36 && Uuid::parse_str(s).is_ok()
}

/// Deterministically map an arbitrary subject label (e.g., BIDS `sub-01`, DICOM `PatientID`, BraTS case)
/// to a valid lowercase UUIDv4-shaped identifier when importing non-UUID external datasets.
/// Note: If `label` is already a valid lowercase UUIDv4 (or 32-char hex UUIDv4 without hyphens), preserve it directly!
pub fn subject_label_to_uuid_v4(label: &str) -> String {
    let trimmed = label.trim().trim_start_matches("sub-");
    let lower = trimmed.to_ascii_lowercase();
    if is_lowercase_uuid_v4(&lower) {
        return lower;
    }
    if lower.len() == 32 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hyphenated = format!(
            "{}-{}-{}-{}-{}",
            &lower[0..8],
            &lower[8..12],
            &lower[12..16],
            &lower[16..20],
            &lower[20..32]
        );
        if is_lowercase_uuid_v4(&hyphenated) {
            return hyphenated;
        }
    }
    let digest = crate::storage::hash::ObjectHash::hash_raw(
        format!("git-med:subject-uuid-v4:{trimmed}").as_bytes(),
    );
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest.as_bytes()[..16]);
    b[6] = (b[6] & 0x0F) | 0x40; // version 4
    b[8] = (b[8] & 0x3F) | 0x80; // RFC 4122 variant
    Uuid::from_bytes(b).hyphenated().to_string()
}

/// Returns `true` if `(task, source)` allows optional `<subject_uuid>` (i.e. `data/atlas` or `data/stimuli`).
pub fn allows_global_assets(task: &str, source: &str) -> bool {
    GLOBAL_OPTIONAL_SUBJECT_PATHS
        .iter()
        .any(|&(t, s)| t == task && s == source)
}

/// Check if a filename is an uncompressed `.nii` file (disallowed in SMART v0.1.0-rc).
pub fn is_uncompressed_nifti(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    lower.ends_with(".nii") && !lower.ends_with(".nii.gz")
}

/// Check if a filename is a compressed `.nii.gz` file.
pub fn is_nifti_gz(filename: &str) -> bool {
    filename.to_ascii_lowercase().ends_with(".nii.gz")
}

/// Check if a filename is a DICOM `.dcm` file.
pub fn is_dicom_file(filename: &str) -> bool {
    filename.to_ascii_lowercase().ends_with(".dcm")
}

/// Parse `segmentation_keys*.json` filenames under `segmentation/` (L1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegKeyFileKind {
    Primary,
    Scoped { short_id: String },
    ScopedRelations { short_id: String },
    PrimaryRelations,
    Resolution { short_id: String },
}

pub fn classify_segmentation_task_file(filename: &str) -> Option<SegKeyFileKind> {
    if filename == "segmentation_keys.json" {
        return Some(SegKeyFileKind::Primary);
    }
    if filename == "segmentation_keys.json.relations.json" {
        return Some(SegKeyFileKind::PrimaryRelations);
    }
    if let Some(rest) = filename.strip_prefix("segmentation_keys_") {
        if let Some(id) = rest.strip_suffix(".resolution.json") {
            if is_valid_short_id(id) {
                return Some(SegKeyFileKind::Resolution {
                    short_id: id.to_string(),
                });
            }
        } else if let Some(id) = rest.strip_suffix(".json.relations.json") {
            if is_valid_short_id(id) {
                return Some(SegKeyFileKind::ScopedRelations {
                    short_id: id.to_string(),
                });
            }
        } else if let Some(id) = rest.strip_suffix(".json")
            && is_valid_short_id(id)
        {
            return Some(SegKeyFileKind::Scoped {
                short_id: id.to_string(),
            });
        }
    }
    None
}

/// Normalized SMART path coordinates for any file or atomic directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartCoordinates {
    pub task: String,
    pub source: String,
    pub subject: Option<String>,
    pub study: Option<String>,
    pub series: Option<String>,
    pub instance: String,
    /// Level at which this payload sits: 3 (subject), 4 (study), 5 (series), 6 (instance), or 2 (global asset).
    pub level: usize,
    pub is_global_asset: bool,
}

/// Parse a payload path (excluding root `smart.json`, `_meta.json`, `_restricted_meta.json`, and `segmentation/segmentation_keys*`).
pub fn parse_payload_coordinates(rel_path: &str) -> Option<SmartCoordinates> {
    let segs: Vec<&str> = rel_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 3 {
        return None;
    }
    let task = segs[0].to_string();
    let source = segs[1].to_string();

    if allows_global_assets(&task, &source) && !looks_like_any_uuid(segs[2]) {
        return Some(SmartCoordinates {
            task,
            source,
            subject: None,
            study: None,
            series: None,
            instance: segs[2..].join("/"),
            level: 2,
            is_global_asset: true,
        });
    }

    match segs.len() {
        4 => Some(SmartCoordinates {
            task,
            source,
            subject: Some(segs[2].to_string()),
            study: None,
            series: None,
            instance: segs[3].to_string(),
            level: 3,
            is_global_asset: false,
        }),
        5 => Some(SmartCoordinates {
            task,
            source,
            subject: Some(segs[2].to_string()),
            study: Some(segs[3].to_string()),
            series: None,
            instance: segs[4].to_string(),
            level: 4,
            is_global_asset: false,
        }),
        6 => Some(SmartCoordinates {
            task,
            source,
            subject: Some(segs[2].to_string()),
            study: Some(segs[3].to_string()),
            series: Some(segs[4].to_string()),
            instance: segs[5].to_string(),
            level: 5,
            is_global_asset: false,
        }),
        _ => None,
    }
}
