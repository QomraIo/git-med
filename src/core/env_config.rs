//! Standardized Qomra environment configuration & `.env` loading.
//!
//! Precedence: `os.environ > $QOMRA_HOME/.env > ./.env` (default `QOMRA_HOME` = `~/.qomra_home`).

use std::env;
use std::path::PathBuf;

/// Canonical default `git-med-forge` base URL (`http://127.0.0.1:3001`).
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:3001";

/// Default HTTP request timeout in seconds.
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 300;

/// Default HTTP connect timeout in seconds.
pub const DEFAULT_HTTP_CONNECT_TIMEOUT_SECS: u64 = 30;

/// Default LFS download/upload concurrency.
pub const DEFAULT_LFS_CONCURRENCY: usize = 8;

/// Default LFS batch chunk size.
pub const DEFAULT_LFS_BATCH_SIZE: usize = 256;

/// Default Python custom standard timeout in seconds.
pub const DEFAULT_PYTHON_TIMEOUT_SECS: u64 = 300;

/// Default DICOM File Meta ImplementationClassUID.
pub const DEFAULT_DICOM_IMPLEMENTATION_CLASS_UID: &str = "2.25.1045791345020260101";

/// Default maximum decompressed NIfTI volume size in bytes (4 GiB).
pub const DEFAULT_MAX_NIFTI_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Canonical `User-Agent` / Git protocol `agent=` string derived from `CARGO_PKG_VERSION`.
pub const USER_AGENT: &str = concat!("git-med/", env!("CARGO_PKG_VERSION"));

/// Resolve `$QOMRA_HOME` (defaults to `~/.qomra_home` via `dirs::home_dir()`).
pub fn qomra_home() -> Option<PathBuf> {
    if let Ok(val) = env::var("QOMRA_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".qomra_home"))
}

/// Load `.env` files at CLI startup with strict Qomra precedence:
/// `os.environ > $QOMRA_HOME/.env > CWD .env`.
/// Never overrides variables already present in the process environment.
#[cfg(feature = "cli")]
pub fn load_dotenv() {
    if let Some(qh) = qomra_home() {
        let qh_env = qh.join(".env");
        if qh_env.is_file() {
            let _ = dotenvy::from_path(&qh_env);
        }
    }
    let cwd_env = std::path::Path::new(".env");
    if cwd_env.is_file() {
        let _ = dotenvy::from_path(cwd_env);
    }
}

/// Resolve the default `git-med-forge` server base URL from `GIT_MED_BASE_URL`
/// (fallback: `http://127.0.0.1:3001`).
pub fn default_base_url() -> String {
    if let Ok(val) = env::var("GIT_MED_BASE_URL") {
        let trimmed = val.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_BASE_URL.to_string()
}

/// Resolve commit / mix author name:
/// `explicit -> GIT_MED_AUTHOR -> USER -> USERNAME -> "git-med"`.
pub fn resolve_author(explicit: Option<&str>) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| non_empty_env("GIT_MED_AUTHOR"))
        .or_else(|| non_empty_env("USER"))
        .or_else(|| non_empty_env("USERNAME"))
        .unwrap_or_else(|| "git-med".to_string())
}

pub fn http_timeout_secs() -> u64 {
    parse_env_u64("GIT_MED_HTTP_TIMEOUT_SECS", DEFAULT_HTTP_TIMEOUT_SECS).max(1)
}

pub fn http_connect_timeout_secs() -> u64 {
    parse_env_u64(
        "GIT_MED_HTTP_CONNECT_TIMEOUT_SECS",
        DEFAULT_HTTP_CONNECT_TIMEOUT_SECS,
    )
    .max(1)
}

pub fn lfs_concurrency() -> usize {
    parse_env_usize("GIT_MED_LFS_CONCURRENCY", DEFAULT_LFS_CONCURRENCY).max(1)
}

pub fn lfs_batch_size() -> usize {
    parse_env_usize("GIT_MED_LFS_BATCH_SIZE", DEFAULT_LFS_BATCH_SIZE).max(1)
}

pub fn python_timeout_secs() -> u64 {
    parse_env_u64("GIT_MED_PYTHON_TIMEOUT_SECS", DEFAULT_PYTHON_TIMEOUT_SECS).max(1)
}

pub fn max_nifti_decompressed_bytes() -> u64 {
    parse_env_u64("GIT_MED_MAX_NIFTI_BYTES", DEFAULT_MAX_NIFTI_BYTES).max(1024 * 1024)
}

pub fn dicom_implementation_class_uid() -> String {
    non_empty_env("GIT_MED_DICOM_IMPLEMENTATION_CLASS_UID")
        .unwrap_or_else(|| DEFAULT_DICOM_IMPLEMENTATION_CLASS_UID.to_string())
}

pub fn allow_manifest_python() -> bool {
    matches!(
        env::var("GIT_MED_ALLOW_MANIFEST_PYTHON")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// Build a timeout-configured `reqwest::Client` honoring `GIT_MED_HTTP_TIMEOUT_SECS` and
/// `GIT_MED_HTTP_CONNECT_TIMEOUT_SECS`.
#[cfg(feature = "remote")]
pub fn build_http_client() -> reqwest::Client {
    use std::time::Duration;
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(http_connect_timeout_secs()))
        .timeout(Duration::from_secs(http_timeout_secs()))
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_env_usize(key: &str, default: usize) -> usize {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}
