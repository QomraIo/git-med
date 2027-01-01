use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::Semaphore;

use crate::remote::types::{
    LfsDownloadUrlsReq, LfsPurgeReq, LfsPurgeResp, LfsUploadObjectReq, LfsUploadUrlsReq,
    LfsUrlsResp, RemoteError,
};
use crate::storage::hash::LfsHash;
use crate::storage::lfs::{
    has_lfs_raw, is_lfs_purged, lfs_raw_path, read_lfs_pointer, record_purge_tombstone, LfsKind,
};
use crate::storage::lfs_tree::{collect_lfs_tree_hashes, read_lfs_tree_node, LfsTreeEntryKind};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout};

/// Outcome of a batched LFS download operation (distinguishes healthy vs `410 Gone` purged hashes).
#[derive(Debug, Clone, Default)]
pub struct LfsDownloadOutcome {
    pub downloaded: Vec<LfsHash>,
    pub skipped_cached: Vec<LfsHash>,
    pub purged: Vec<LfsHash>,
}

/// Upload all raw BLAKE3 LFS objects (single files AND recursive `LfsTreeNode` manifests + chunks)
/// referenced in `objects_to_pack` via presigned PUT URLs.
pub async fn upload_lfs_for_pack_objects(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    objects: &[(crate::storage::hash::ObjectHash, ObjectType, Vec<u8>)],
) -> Result<usize, RemoteError> {
    let mut seen: HashSet<LfsHash> = HashSet::new();
    let mut uploads: Vec<(LfsHash, LfsUploadObjectReq)> = Vec::new();

    for (_, obj_type, body) in objects {
        if *obj_type != ObjectType::Lfs {
            continue;
        }
        let ptr = crate::storage::lfs::LfsPointer::parse(body)
            .map_err(|e| RemoteError::Protocol(format!("invalid LFS pointer: {e}")))?;
        if ptr.purged || is_lfs_purged(layout, &ptr.hash) {
            continue;
        }

        let mut all_hashes = Vec::new();
        let mut local_seen = HashSet::new();
        if ptr.kind == LfsKind::Tree {
            collect_lfs_tree_hashes(layout, &ptr.hash, &mut all_hashes, &mut local_seen)?;
        } else {
            all_hashes.push(ptr.hash);
        }

        for h in all_hashes {
            if !seen.insert(h) {
                continue;
            }
            let raw_path = lfs_raw_path(layout, &h);
            if !raw_path.is_file() {
                return Err(RemoteError::Protocol(format!(
                    "missing local raw LFS object {} at {}",
                    h,
                    raw_path.display()
                )));
            }
            let size = fs::metadata(&raw_path)?.len();
            uploads.push((
                h,
                LfsUploadObjectReq {
                    hash: h.to_hex(),
                    remote_path: format!("lfs/{}", h.to_hex()),
                    size,
                },
            ));
        }
    }

    if uploads.is_empty() {
        return Ok(0);
    }

    let endpoint = format!("{}/lfs/upload-urls", repo_url.trim_end_matches('/'));
    let req_payload = LfsUploadUrlsReq {
        objects: uploads.iter().map(|(_, u)| u.clone()).collect(),
    };
    let mut req = http.post(&endpoint).json(&req_payload);
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await?;
    let status = resp.status();
    if status.as_u16() == 410 {
        let txt = resp.text().await.unwrap_or_default();
        return Err(RemoteError::Protocol(format!("upload rejected (410 Gone / purged): {txt}")));
    }
    if !status.is_success() {
        let msg = resp.text().await.unwrap_or_default();
        return Err(RemoteError::HttpStatus {
            status: status.as_u16(),
            message: format!("LFS upload-urls failed: {msg}"),
        });
    }
    let urls_resp: LfsUrlsResp = resp.json().await?;

    let mut uploaded = 0usize;
    for (hash, _) in uploads {
        let hex = hash.to_hex();
        let put_url = urls_resp.urls.get(&hex).ok_or_else(|| {
            RemoteError::Protocol(format!("server omitted upload URL for BLAKE3 hash {hex}"))
        })?;
        let bytes = fs::read(lfs_raw_path(layout, &hash))?;
        let put_resp = http.put(put_url).body(bytes).send().await?;
        let put_status = put_resp.status();
        if !put_status.is_success() {
            let msg = put_resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: put_status.as_u16(),
                message: format!("LFS PUT failed for {hex}: {msg}"),
            });
        }
        uploaded += 1;
    }

    Ok(uploaded)
}

/// Download a set of BLAKE3 hashes (expanding `LfsTreeNode` manifests recursively if `tree_roots` contains them)
/// with bounded concurrency, streaming BLAKE3 verification, and explicit `410 Gone` / `"purged"` tracking.
pub async fn download_lfs_hashes(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    targets: &[(LfsHash, LfsKind)],
    concurrency: usize,
) -> Result<LfsDownloadOutcome, RemoteError> {
    let mut outcome = LfsDownloadOutcome::default();
    let mut pending_blobs: Vec<LfsHash> = Vec::new();
    let mut pending_trees: Vec<LfsHash> = Vec::new();
    let mut seen: HashSet<LfsHash> = HashSet::new();

    for &(h, kind) in targets {
        if !seen.insert(h) {
            continue;
        }
        if is_lfs_purged(layout, &h) {
            outcome.purged.push(h);
            continue;
        }
        match kind {
            LfsKind::Blob => {
                if has_lfs_raw(layout, &h) {
                    outcome.skipped_cached.push(h);
                } else {
                    pending_blobs.push(h);
                }
            }
            LfsKind::Tree => {
                pending_trees.push(h);
            }
        }
    }

    // 1. Recursively fetch any missing `LfsTreeNode` manifests & enqueue their leaf chunks
    while !pending_trees.is_empty() {
        let batch = std::mem::take(&mut pending_trees);
        let missing_nodes: Vec<LfsHash> = batch
            .iter()
            .copied()
            .filter(|h| !has_lfs_raw(layout, h) && !is_lfs_purged(layout, h))
            .collect();
        if !missing_nodes.is_empty() {
            fetch_raw_batch(
                http,
                auth_token,
                repo_url,
                layout,
                &missing_nodes,
                true,
                concurrency,
                &mut outcome,
            )
            .await?;
        }
        for root in batch {
            if is_lfs_purged(layout, &root) || !has_lfs_raw(layout, &root) {
                continue;
            }
            let node = read_lfs_tree_node(layout, &root)?;
            for entry in node.entries.values() {
                if !seen.insert(entry.hash) {
                    continue;
                }
                match entry.kind {
                    LfsTreeEntryKind::Dir => pending_trees.push(entry.hash),
                    LfsTreeEntryKind::File => {
                        if has_lfs_raw(layout, &entry.hash) {
                            outcome.skipped_cached.push(entry.hash);
                        } else {
                            pending_blobs.push(entry.hash);
                        }
                    }
                }
            }
        }
    }

    // 2. Fetch all missing leaf blobs in chunks of 256
    for chunk in pending_blobs.chunks(256) {
        fetch_raw_batch(
            http,
            auth_token,
            repo_url,
            layout,
            chunk,
            false,
            concurrency,
            &mut outcome,
        )
        .await?;
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_raw_batch(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    hashes: &[LfsHash],
    is_tree_manifest: bool,
    concurrency: usize,
    outcome: &mut LfsDownloadOutcome,
) -> Result<(), RemoteError> {
    if hashes.is_empty() {
        return Ok(());
    }
    let endpoint = format!("{}/lfs/download-urls", repo_url.trim_end_matches('/'));
    let req_body = LfsDownloadUrlsReq {
        hashes: hashes.iter().map(|h| h.to_hex()).collect(),
    };
    let mut req = http.post(&endpoint).json(&req_body);
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await?;
    let status = resp.status();

    // Handle all-purged `410 Gone` response cleanly (record tombstones & return without erroring)
    if status.as_u16() == 410 {
        let parsed = resp.json::<LfsUrlsResp>().await.unwrap_or_default();
        let purged_hexes: Vec<String> = if parsed.purged.is_empty() {
            hashes.iter().map(|h| h.to_hex()).collect()
        } else {
            parsed.purged
        };
        for hex in purged_hexes {
            if let Ok(h) = LfsHash::from_hex(&hex) {
                let _ = record_purge_tombstone(layout, &h, Some("remote_410_gone".to_string()));
                if !outcome.purged.contains(&h) {
                    outcome.purged.push(h);
                }
            }
        }
        return Ok(());
    }

    if !status.is_success() {
        let msg = resp.text().await.unwrap_or_default();
        return Err(RemoteError::HttpStatus {
            status: status.as_u16(),
            message: format!("LFS download-urls failed: {msg}"),
        });
    }

    let urls_resp: LfsUrlsResp = resp.json().await?;
    for hex in &urls_resp.purged {
        if let Ok(h) = LfsHash::from_hex(hex) {
            let _ = record_purge_tombstone(layout, &h, Some("remote_410_gone".to_string()));
            if !outcome.purged.contains(&h) {
                outcome.purged.push(h);
            }
        }
    }

    let purged_set: HashSet<String> = urls_resp
        .purged
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let urls: HashMap<String, String> = urls_resp.urls;

    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut handles = Vec::new();
    for &h in hashes {
        let hex = h.to_hex();
        if purged_set.contains(&hex) {
            continue;
        }
        let get_url = urls.get(&hex).cloned().ok_or_else(|| {
            RemoteError::Protocol(format!("server omitted download URL for BLAKE3 hash {hex}"))
        })?;
        let sem_c = Arc::clone(&sem);
        let http_c = http.clone();
        let layout_c = layout.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem_c.acquire_owned().await.unwrap();
            download_single_verified(&http_c, &get_url, &layout_c, h, is_tree_manifest).await
        }));
    }

    for handle in handles {
        let res = handle
            .await
            .map_err(|e| RemoteError::Protocol(format!("download task panicked: {e}")))??;
        match res {
            SingleDownloadResult::Downloaded(h) => outcome.downloaded.push(h),
            SingleDownloadResult::Purged(h) => {
                if !outcome.purged.contains(&h) {
                    outcome.purged.push(h);
                }
            }
        }
    }
    Ok(())
}

enum SingleDownloadResult {
    Downloaded(LfsHash),
    Purged(LfsHash),
}

async fn download_single_verified(
    http: &reqwest::Client,
    get_url: &str,
    layout: &RepoLayout,
    expected: LfsHash,
    is_tree_manifest: bool,
) -> Result<SingleDownloadResult, RemoteError> {
    let resp = http.get(get_url).send().await?;
    let status = resp.status();
    if status.as_u16() == 410 {
        let _ = record_purge_tombstone(layout, &expected, Some("remote_410_gone".to_string()));
        return Ok(SingleDownloadResult::Purged(expected));
    }
    if !status.is_success() {
        return Err(RemoteError::HttpStatus {
            status: status.as_u16(),
            message: format!("LFS object GET failed for {expected}"),
        });
    }

    let tmp_dir = layout.lfs_tmp_dir();
    fs::create_dir_all(&tmp_dir)?;
    let tmp_path = tmp_dir.join(format!("{}.tmp.{}", expected.to_hex(), uuid::Uuid::new_v4().simple()));

    let write_res = (|| async {
        if is_tree_manifest {
            let bytes = resp.bytes().await?;
            let computed = LfsHash::hash_lfs_tree_manifest(&bytes);
            if computed != expected {
                return Err(RemoteError::Protocol(format!(
                    "BLAKE3 tree manifest mismatch for {expected}: computed {computed}"
                )));
            }
            fs::write(&tmp_path, &bytes)?;
            return Ok(());
        }

        let mut file = fs::File::create(&tmp_path)?;
        let mut hasher = blake3::Hasher::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let c = chunk?;
            hasher.update(&c);
            file.write_all(&c)?;
        }
        file.sync_all()?;
        let computed = LfsHash::from_bytes(*hasher.finalize().as_bytes());
        if computed != expected {
            return Err(RemoteError::Protocol(format!(
                "BLAKE3 payload integrity mismatch for {expected}: computed {computed}"
            )));
        }
        Ok(())
    })()
    .await;

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let final_path = lfs_raw_path(layout, &expected);
    if let Some(p) = final_path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::rename(&tmp_path, &final_path)?;
    Ok(SingleDownloadResult::Downloaded(expected))
}

/// Collect all `(LfsHash, LfsKind)` referenced in a canonical SMART `TreeNode`.
pub fn collect_tree_lfs_targets(layout: &RepoLayout, tree: &TreeNode) -> Vec<(LfsHash, LfsKind)> {
    let mut out = Vec::new();
    for entry in tree.flatten() {
        if entry.kind == EntryKind::LfsFile || entry.kind == EntryKind::LfsTree {
            if let Ok(ptr) = read_lfs_pointer(layout, &entry.object_hash) {
                if !ptr.purged {
                    out.push((ptr.hash, ptr.kind));
                }
            }
        }
    }
    out
}

/// Request permanent purge of BLAKE3 LFS hashes on remote `git-med-forge` (`POST /{repo}/lfs/purge`).
pub async fn purge_remote_lfs(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    hashes: &[LfsHash],
    reason: Option<String>,
) -> Result<LfsPurgeResp, RemoteError> {
    let endpoint = format!("{}/lfs/purge", repo_url.trim_end_matches('/'));
    let payload = LfsPurgeReq {
        hashes: hashes.iter().map(|h| h.to_hex()).collect(),
        reason,
    };
    let mut req = http.post(&endpoint).json(&payload);
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let msg = resp.text().await.unwrap_or_default();
        return Err(RemoteError::HttpStatus {
            status: status.as_u16(),
            message: format!("remote LFS purge failed: {msg}"),
        });
    }
    Ok(resp.json().await?)
}
