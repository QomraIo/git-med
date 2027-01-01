use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::storage::hash::ObjectHash;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsUploadObjectReq {
    pub hash: String,
    #[serde(default)]
    pub remote_path: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsUploadUrlsReq {
    pub objects: Vec<LfsUploadObjectReq>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsDownloadUrlsReq {
    pub hashes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LfsUrlsResp {
    #[serde(default)]
    pub urls: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub purged: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsPurgeReq {
    pub hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsPurgeResp {
    pub purged: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LfsErrorResp {
    pub error: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub purged: Vec<String>,
}

/// Custom Python converter bundle uploaded to and downloaded from `git-med-forge`.
/// Stored & served ONLY on Forge (never executed server-side).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomConverterBundle {
    pub standard_name: String,
    /// Relative path inside `.git-med/custom_convert/{standard_name}/` -> UTF-8 content
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomConvertersListResp {
    pub standards: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    pub name: String,
    pub hash: ObjectHash,
    pub symref_target: Option<String>,
    pub peeled: Option<ObjectHash>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub raw: Vec<String>,
    pub symrefs: HashMap<String, String>,
    pub agent: Option<String>,
    pub view: Option<String>,
    pub object_format: Option<String>,
    pub lfs_format: Option<String>,
    pub shallow: bool,
    pub ls_refs: bool,
    pub fetch: bool,
    pub side_band_64k: bool,
    pub thin_pack: bool,
}

impl ServerCapabilities {
    pub fn parse(cap_entries: &[&str]) -> Self {
        let mut caps = Self::default();
        for &entry in cap_entries {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            caps.raw.push(trimmed.to_string());
            if let Some(agent) = trimmed.strip_prefix("agent=") {
                caps.agent = Some(agent.to_string());
            } else if let Some(view) = trimmed.strip_prefix("git-med-view=") {
                if !view.trim().is_empty() {
                    caps.view = Some(view.trim().to_string());
                }
            } else if let Some(fmt) = trimmed.strip_prefix("object-format=") {
                caps.object_format = Some(fmt.trim().to_ascii_lowercase());
            } else if let Some(fmt) = trimmed.strip_prefix("lfs-format=") {
                caps.lfs_format = Some(fmt.trim().to_ascii_lowercase());
            } else if let Some(symref) = trimmed.strip_prefix("symref=") {
                if let Some((src, target)) = symref.split_once(':') {
                    caps.symrefs.insert(src.to_string(), target.to_string());
                }
            } else if trimmed == "shallow" {
                caps.shallow = true;
            } else if trimmed == "ls-refs" || trimmed.starts_with("ls-refs=") {
                caps.ls_refs = true;
            } else if trimmed == "fetch" || trimmed.starts_with("fetch=") {
                caps.fetch = true;
                if trimmed.contains("shallow") {
                    caps.shallow = true;
                }
            } else if trimmed == "side-band-64k" || trimmed == "side-band" {
                caps.side_band_64k = true;
            } else if trimmed == "thin-pack" {
                caps.thin_pack = true;
            }
        }
        caps
    }

    /// Strict dual-hash guard (`object-format=sha256` & `lfs-format=blake3`).
    pub fn verify_dual_hash_compat(&self) -> Result<(), RemoteError> {
        if let Some(ref ofmt) = self.object_format
            && ofmt != "sha256"
        {
            return Err(RemoteError::Protocol(format!(
                "incompatible server object-format='{ofmt}' (git-med requires 'sha256')"
            )));
        }
        if let Some(ref lfmt) = self.lfs_format
            && lfmt != "blake3"
        {
            return Err(RemoteError::Protocol(format!(
                "incompatible server lfs-format='{lfmt}' (git-med requires 'blake3')"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefAdvertisement {
    pub protocol_version: u8,
    pub service: String,
    pub capabilities: ServerCapabilities,
    pub default_branch: Option<String>,
    pub refs: Vec<RemoteRef>,
}

impl RefAdvertisement {
    pub fn get_ref(&self, name: &str) -> Option<&RemoteRef> {
        self.refs.iter().find(|r| r.name == name)
    }

    pub fn head_hash(&self) -> Option<ObjectHash> {
        self.get_ref("HEAD").map(|r| r.hash)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResult {
    pub objects_unpacked: usize,
    pub default_branch: Option<String>,
    pub head_hash: Option<ObjectHash>,
    pub shallow_commits: Vec<ObjectHash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRefUpdateResult {
    pub ref_name: String,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushResult {
    pub branch: String,
    pub old_hash: Option<ObjectHash>,
    pub new_hash: ObjectHash,
    pub objects_pushed: usize,
    pub ref_updates: Vec<PushRefUpdateResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullResult {
    pub branch: String,
    pub old_hash: Option<ObjectHash>,
    pub new_hash: ObjectHash,
    pub objects_unpacked: usize,
    pub already_up_to_date: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRemoteRepoResult {
    pub full_spec: String,
    pub clone_url: String,
    pub view: String,
}

#[derive(Debug)]
pub enum RemoteError {
    #[cfg(feature = "remote")]
    Http(reqwest::Error),
    Io(std::io::Error),
    PktLine(String),
    Protocol(String),
    HttpStatus {
        status: u16,
        message: String,
    },
    Purged {
        hashes: Vec<String>,
    },
    InvalidHash(String),
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "remote")]
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::PktLine(msg) => write!(f, "pkt-line error: {msg}"),
            Self::Protocol(msg) => write!(f, "git protocol error: {msg}"),
            Self::HttpStatus { status, message } => write!(f, "HTTP {status}: {message}"),
            Self::Purged { hashes } => write!(
                f,
                "LFS object(s) permanently purged (410 Gone): {}",
                hashes.join(", ")
            ),
            Self::InvalidHash(msg) => write!(f, "invalid hash: {msg}"),
        }
    }
}

impl std::error::Error for RemoteError {}

#[cfg(feature = "remote")]
impl From<reqwest::Error> for RemoteError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

impl From<std::io::Error> for RemoteError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
