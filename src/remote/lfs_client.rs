use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;

use crate::core::env_config::lfs_batch_size;
use crate::remote::types::{
    LfsDownloadUrlsReq, LfsPurgeReq, LfsPurgeResp, LfsUploadObjectReq, LfsUploadUrlsReq,
    LfsUrlsResp, RemoteError,
};
use crate::storage::hash::LfsHash;
use crate::storage::lfs::{
    LfsKind, has_lfs_raw, is_lfs_purged, lfs_raw_path, read_lfs_pointer, record_purge_tombstone,
};
use crate::storage::lfs_tree::{LfsTreeEntryKind, collect_lfs_tree_hashes, read_lfs_tree_node};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout};

/// Download target specifying a BLAKE3 LFS hash, its kind (`Blob` or `Tree`), and an optional
/// subpath filter (e.g. `"0"` inside `slide.ome.zarr`) for partial OME-Zarr downloads (`M-07`).
#[derive(Debug, Clone)]
pub struct LfsDownloadTarget {
    pub hash: LfsHash,
    pub kind: LfsKind,
    pub subpath: Option<String>,
}

/// Outcome of a batched LFS download operation (distinguishes healthy vs `410 Gone` purged hashes,
/// including tracking which `LfsKind::Tree` roots had any purged descendant chunk).
#[derive(Debug, Clone, Default)]
pub struct LfsDownloadOutcome {
    pub downloaded: Vec<LfsHash>,
    pub skipped_cached: Vec<LfsHash>,
    pub purged: Vec<LfsHash>,
    /// Any `LfsKind::Tree` root hash whose root OR descendant manifest/chunk was purged (`410 Gone`).
    pub purged_tree_roots: HashSet<LfsHash>,
}

/// Upload all raw BLAKE3 LFS objects (single files AND recursive `LfsTreeNode` manifests + chunks)
/// referenced in `objects_to_pack` via streaming presigned PUT URLs (constant RAM, `H-11`).
pub async fn upload_lfs_for_pack_objects(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    objects: &[(crate::storage::hash::ObjectHash, ObjectType, Vec<u8>)],
) -> Result<usize, RemoteError> {
    let mut seen: HashSet<LfsHash> = HashSet::new();
    let mut uploads: Vec<(LfsHash, u64, LfsUploadObjectReq)> = Vec::new();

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
                size,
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
        objects: uploads.iter().map(|(_, _, u)| u.clone()).collect(),
    };
    let mut req = http.post(&endpoint).json(&req_payload);
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await?;
    let status = resp.status();
    if status.as_u16() == 410 {
        let txt = resp.text().await.unwrap_or_default();
        return Err(RemoteError::Protocol(format!(
            "upload rejected (410 Gone / purged): {txt}"
        )));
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
    for (hash, size, _) in uploads {
        let hex = hash.to_hex();
        let put_url = urls_resp.urls.get(&hex).ok_or_else(|| {
            RemoteError::Protocol(format!("server omitted upload URL for BLAKE3 hash {hex}"))
        })?;
        // Stream upload directly from disk via `tokio::fs::File` + `ReaderStream` (constant RAM!)
        let raw_path = lfs_raw_path(layout, &hash);
        let file = tokio::fs::File::open(&raw_path).await?;
        let stream = ReaderStream::new(file);
        let body = reqwest::Body::wrap_stream(stream);
        let put_resp = http
            .put(put_url)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(body)
            .send()
            .await?;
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

/// Download a set of BLAKE3 hashes (expanding `LfsTreeNode` manifests recursively if `LfsKind::Tree`)
/// with bounded concurrency, streaming BLAKE3 verification, and explicit `410 Gone` / `"purged"` tracking.
pub async fn download_lfs_hashes(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    targets: &[(LfsHash, LfsKind)],
    concurrency: usize,
) -> Result<LfsDownloadOutcome, RemoteError> {
    let rich: Vec<LfsDownloadTarget> = targets
        .iter()
        .map(|&(hash, kind)| LfsDownloadTarget {
            hash,
            kind,
            subpath: None,
        })
        .collect();
    download_lfs_targets_with_subpaths(http, auth_token, repo_url, layout, &rich, concurrency).await
}

/// Subpath-aware BLAKE3 LFS downloader supporting partial OME-Zarr pyramid downloads (`slide.ome.zarr/0`)
/// and propagating purged descendant chunks back to their owning `LfsKind::Tree` root (`H-10`, `M-07`).
pub async fn download_lfs_targets_with_subpaths(
    http: &reqwest::Client,
    auth_token: Option<&str>,
    repo_url: &str,
    layout: &RepoLayout,
    targets: &[LfsDownloadTarget],
    concurrency: usize,
) -> Result<LfsDownloadOutcome, RemoteError> {
    struct PendingTree {
        node_hash: LfsHash,
        root_hash: LfsHash,
        cur_rel: String,
        filter_prefix: String,
    }

    let mut outcome = LfsDownloadOutcome::default();
    let mut pending_blobs: Vec<LfsHash> = Vec::new();
    let mut pending_trees: Vec<PendingTree> = Vec::new();
    let mut seen_blobs: HashSet<LfsHash> = HashSet::new();
    let mut seen_tree_visits: HashSet<(LfsHash, String)> = HashSet::new();
    // Map every descendant manifest/chunk hash back to owning tree root(s) for purged tracking
    let mut hash_to_roots: HashMap<LfsHash, Vec<LfsHash>> = HashMap::new();

    for t in targets {
        if is_lfs_purged(layout, &t.hash) {
            if !outcome.purged.contains(&t.hash) {
                outcome.purged.push(t.hash);
            }
            if t.kind == LfsKind::Tree {
                outcome.purged_tree_roots.insert(t.hash);
            }
            continue;
        }
        match t.kind {
            LfsKind::Blob => {
                if !seen_blobs.insert(t.hash) {
                    continue;
                }
                if has_lfs_raw(layout, &t.hash) {
                    outcome.skipped_cached.push(t.hash);
                } else {
                    pending_blobs.push(t.hash);
                }
            }
            LfsKind::Tree => {
                let norm_sub = t
                    .subpath
                    .as_deref()
                    .unwrap_or("")
                    .trim_matches('/')
                    .to_string();
                if seen_tree_visits.insert((t.hash, norm_sub.clone())) {
                    hash_to_roots.entry(t.hash).or_default().push(t.hash);
                    pending_trees.push(PendingTree {
                        node_hash: t.hash,
                        root_hash: t.hash,
                        cur_rel: String::new(),
                        filter_prefix: norm_sub,
                    });
                }
            }
        }
    }

    // 1. Recursively fetch any missing `LfsTreeNode` manifests matching optional subpath & enqueue leaf chunks
    while !pending_trees.is_empty() {
        let batch = std::mem::take(&mut pending_trees);
        let mut missing_nodes: Vec<LfsHash> = Vec::new();
        let mut seen_missing = HashSet::new();
        for pt in &batch {
            if !has_lfs_raw(layout, &pt.node_hash)
                && !is_lfs_purged(layout, &pt.node_hash)
                && seen_missing.insert(pt.node_hash)
            {
                missing_nodes.push(pt.node_hash);
            }
        }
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
        for pt in batch {
            if is_lfs_purged(layout, &pt.node_hash) {
                outcome.purged_tree_roots.insert(pt.root_hash);
                continue;
            }
            if !has_lfs_raw(layout, &pt.node_hash) {
                continue;
            }
            let node = read_lfs_tree_node(layout, &pt.node_hash)?;
            for entry in node.entries.values() {
                let child_rel = if pt.cur_rel.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{}/{}", pt.cur_rel, entry.name)
                };
                let fp = &pt.filter_prefix;
                let matches = fp.is_empty()
                    || child_rel == *fp
                    || child_rel.starts_with(&format!("{fp}/"))
                    || fp.starts_with(&format!("{child_rel}/"));
                if !matches {
                    continue;
                }
                hash_to_roots
                    .entry(entry.hash)
                    .or_default()
                    .push(pt.root_hash);
                if is_lfs_purged(layout, &entry.hash) {
                    if !outcome.purged.contains(&entry.hash) {
                        outcome.purged.push(entry.hash);
                    }
                    outcome.purged_tree_roots.insert(pt.root_hash);
                    continue;
                }
                match entry.kind {
                    LfsTreeEntryKind::Dir => {
                        if seen_tree_visits.insert((entry.hash, fp.clone())) {
                            pending_trees.push(PendingTree {
                                node_hash: entry.hash,
                                root_hash: pt.root_hash,
                                cur_rel: child_rel,
                                filter_prefix: fp.clone(),
                            });
                        }
                    }
                    LfsTreeEntryKind::File => {
                        let leaf_ok = fp.is_empty()
                            || child_rel == *fp
                            || child_rel.starts_with(&format!("{fp}/"));
                        if !leaf_ok {
                            continue;
                        }
                        if seen_blobs.insert(entry.hash) {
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
    }

    // 2. Fetch all missing leaf blobs in configurable chunks (`GIT_MED_LFS_BATCH_SIZE`, default 256)
    let chunk_sz = lfs_batch_size();
    for chunk in pending_blobs.chunks(chunk_sz) {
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

    // Propagate any purged descendant chunk/manifest hashes back to their owning LfsTree root(s)
    for purged_h in &outcome.purged {
        if let Some(roots) = hash_to_roots.get(purged_h) {
            for &r in roots {
                outcome.purged_tree_roots.insert(r);
            }
        }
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
            let _permit = sem_c
                .acquire_owned()
                .await
                .map_err(|e| RemoteError::Protocol(format!("LFS semaphore closed: {e}")))?;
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
        let layout_c = layout.clone();
        let _ = tokio::task::spawn_blocking(move || {
            record_purge_tombstone(&layout_c, &expected, Some("remote_410_gone".to_string()))
        })
        .await;
        return Ok(SingleDownloadResult::Purged(expected));
    }
    if !status.is_success() {
        return Err(RemoteError::HttpStatus {
            status: status.as_u16(),
            message: format!("LFS object GET failed for {expected}"),
        });
    }

    let final_path = lfs_raw_path(layout, &expected);
    let parent_dir = final_path
        .parent()
        .ok_or_else(|| RemoteError::Protocol("invalid LFS object path".to_string()))?
        .to_path_buf();
    tokio::fs::create_dir_all(&parent_dir).await?;
    let tmp_path = parent_dir.join(format!(
        ".{}.tmp.{}",
        expected.to_hex(),
        uuid::Uuid::new_v4().simple()
    ));

    let write_res = async {
        if is_tree_manifest {
            let bytes = resp.bytes().await?;
            let computed = LfsHash::hash_lfs_tree_manifest(&bytes);
            if computed != expected {
                return Err(RemoteError::Protocol(format!(
                    "BLAKE3 tree manifest mismatch for {expected}: computed {computed}"
                )));
            }
            let mut file = tokio::fs::File::create(&tmp_path).await?;
            file.write_all(&bytes).await?;
            file.sync_all().await?;
            return Ok(());
        }

        let mut file = tokio::fs::File::create(&tmp_path).await?;
        let mut hasher = blake3::Hasher::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let c = chunk?;
            hasher.update(&c);
            file.write_all(&c).await?;
        }
        file.sync_all().await?;
        let computed = LfsHash::from_bytes(*hasher.finalize().as_bytes());
        if computed != expected {
            return Err(RemoteError::Protocol(format!(
                "BLAKE3 payload integrity mismatch for {expected}: computed {computed}"
            )));
        }
        Ok(())
    }
    .await;

    if let Err(e) = write_res {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(e);
    }

    // Content-addressed immutable install on same filesystem: ignore AlreadyExists races cleanly
    let tmp_for_move = tmp_path.clone();
    let final_for_move = final_path.clone();
    let move_res = tokio::task::spawn_blocking(move || {
        if final_for_move.is_file() {
            let _ = fs::remove_file(&tmp_for_move);
            return Ok(());
        }
        match fs::rename(&tmp_for_move, &final_for_move) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp_for_move);
                if final_for_move.is_file() {
                    Ok(())
                } else {
                    Err(e)
                }
            }
        }
    })
    .await
    .map_err(|e| RemoteError::Protocol(format!("persist task panicked: {e}")))?;

    move_res?;
    Ok(SingleDownloadResult::Downloaded(expected))
}

/// Collect all `(LfsHash, LfsKind)` referenced in a canonical SMART `TreeNode`.
pub fn collect_tree_lfs_targets(layout: &RepoLayout, tree: &TreeNode) -> Vec<(LfsHash, LfsKind)> {
    let mut out = Vec::new();
    for entry in tree.flatten() {
        if (entry.kind == EntryKind::LfsFile || entry.kind == EntryKind::LfsTree)
            && let Ok(ptr) = read_lfs_pointer(layout, &entry.object_hash)
            && !ptr.purged
        {
            out.push((ptr.hash, ptr.kind));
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
