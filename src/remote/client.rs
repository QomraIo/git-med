use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use crate::remote::discovery::{
    build_v2_ls_refs_request, parse_initial_advertisement, parse_v2_ls_refs_response,
    DiscoveryHeader,
};
use crate::remote::lfs_client::{
    collect_tree_lfs_targets, download_lfs_hashes, upload_lfs_for_pack_objects, LfsDownloadOutcome,
};
use crate::remote::negotiation::{build_v1_fetch_request, build_v2_fetch_request};
use crate::remote::pkt_line;
use crate::remote::push::{build_push_request, parse_push_response};
use crate::remote::sideband::demux_fetch_response;
use crate::remote::types::{
    CreateRemoteRepoResult, CustomConverterBundle, CustomConvertersListResp, FetchResult,
    PullResult, PushResult, RefAdvertisement, RemoteError,
};
use crate::storage::commit::{
    collect_objects_for_wants, is_ancestor, load_shallow_boundaries, load_tree_from_commit,
    read_branch_ref, save_shallow_boundaries, write_branch_ref,
};
use crate::storage::hash::ObjectHash;
use crate::storage::lfs::LfsKind;
use crate::storage::packfile::{create_packfile_bytes, unpack_packfile_into};
use crate::storage::RepoLayout;
use crate::views::custom_python::collect_converter_bundle;
use crate::views::materialize_tree_into_view;
use crate::views::traits::{ConvertContext, StandardId};

pub struct GitHttpClient {
    pub client: reqwest::Client,
    pub auth_token: Option<String>,
}

impl GitHttpClient {
    pub fn new(auth_token: Option<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            auth_token,
        }
    }

    #[cfg(feature = "cli")]
    pub fn for_url(url: &str) -> Self {
        Self::new(crate::core::auth::get_token_for_url(url))
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth_token {
            Some(tok) if !tok.trim().is_empty() => {
                req.header("Authorization", format!("Bearer {}", tok.trim()))
            }
            _ => req,
        }
    }

    /// Create a remote repository on `git-med-forge` (`POST /create_repo`).
    pub async fn create_repo(
        &self,
        server_origin: &str,
        repo_name: &str,
        description: Option<&str>,
        view: Option<&str>,
    ) -> Result<CreateRemoteRepoResult, RemoteError> {
        let url = format!("{}/create_repo", server_origin.trim_end_matches('/'));
        let payload = serde_json::json!({
            "repo_name": repo_name,
            "meta": {
                "one_line_description": description,
                "view": view.unwrap_or("SMART"),
            }
        });
        let resp = self
            .apply_auth(self.client.post(&url).json(&payload))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: status.as_u16(),
                message: msg,
            });
        }
        let val: serde_json::Value = resp.json().await?;
        let full_spec = val
            .get("full_spec")
            .and_then(|v| v.as_str())
            .unwrap_or(repo_name)
            .to_string();
        let clone_url = val
            .get("clone_url")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("/{full_spec}.git"));
        Ok(CreateRemoteRepoResult {
            full_spec,
            clone_url,
            view: view.unwrap_or("SMART").to_string(),
        })
    }

    /// Discover remote references (`GET /info/refs?service=git-upload-pack` + v2 `ls-refs`).
    pub async fn discover_refs(&self, repo_url: &str) -> Result<RefAdvertisement, RemoteError> {
        let base = repo_url.trim_end_matches('/');
        let url = format!("{base}/info/refs?service=git-upload-pack");
        let req = self
            .client
            .get(&url)
            .header("Git-Protocol", "version=2")
            .header("Accept", "application/x-git-upload-pack-advertisement")
            .header("User-Agent", "git-med/0.2.0");
        let resp = self.apply_auth(req).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: status.as_u16(),
                message: msg,
            });
        }
        let bytes = resp.bytes().await?;
        let packets = pkt_line::decode_pkt_lines(&bytes).map_err(RemoteError::PktLine)?;
        match parse_initial_advertisement(&packets)? {
            DiscoveryHeader::Version1(adv) => Ok(adv),
            DiscoveryHeader::Version2(caps) => {
                let ls_body = build_v2_ls_refs_request()?;
                let post_url = format!("{base}/git-upload-pack");
                let post_req = self
                    .client
                    .post(&post_url)
                    .header("Git-Protocol", "version=2")
                    .header("Content-Type", "application/x-git-upload-pack-request")
                    .header("Accept", "application/x-git-upload-pack-result")
                    .body(ls_body);
                let ls_resp = self.apply_auth(post_req).send().await?;
                let ls_status = ls_resp.status();
                if !ls_status.is_success() {
                    let msg = ls_resp.text().await.unwrap_or_default();
                    return Err(RemoteError::HttpStatus {
                        status: ls_status.as_u16(),
                        message: msg,
                    });
                }
                let ls_bytes = ls_resp.bytes().await?;
                let ls_pkts = pkt_line::decode_pkt_lines(&ls_bytes).map_err(RemoteError::PktLine)?;
                parse_v2_ls_refs_response(caps, &ls_pkts)
            }
        }
    }

    pub async fn discover_push_refs(&self, repo_url: &str) -> Result<RefAdvertisement, RemoteError> {
        let base = repo_url.trim_end_matches('/');
        let url = format!("{base}/info/refs?service=git-receive-pack");
        let req = self
            .client
            .get(&url)
            .header("Accept", "application/x-git-receive-pack-advertisement")
            .header("User-Agent", "git-med/0.2.0");
        let resp = self.apply_auth(req).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: status.as_u16(),
                message: msg,
            });
        }
        let bytes = resp.bytes().await?;
        let packets = pkt_line::decode_pkt_lines(&bytes).map_err(RemoteError::PktLine)?;
        match parse_initial_advertisement(&packets)? {
            DiscoveryHeader::Version1(adv) => Ok(adv),
            DiscoveryHeader::Version2(caps) => Ok(RefAdvertisement {
                protocol_version: 2,
                service: "git-receive-pack".to_string(),
                capabilities: caps,
                default_branch: None,
                refs: Vec::new(),
            }),
        }
    }

    /// Fetch packfile for `wants` (with optional `depth` for shallow clones) and unpack SHA-256 objects into `layout`.
    pub async fn fetch_pack_into(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
        adv: &RefAdvertisement,
        wants: &[ObjectHash],
        haves: &[ObjectHash],
        depth: Option<usize>,
    ) -> Result<(usize, Vec<ObjectHash>), RemoteError> {
        if wants.is_empty() {
            return Ok((0, Vec::new()));
        }
        let shallows: Vec<ObjectHash> = load_shallow_boundaries(layout)?
            .into_iter()
            .collect();
        let body = if adv.protocol_version == 2 {
            build_v2_fetch_request(wants, haves, &shallows, depth)?
        } else {
            build_v1_fetch_request(wants, haves, &shallows, depth)?
        };

        let post_url = format!("{}/git-upload-pack", repo_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(&post_url)
            .header("Content-Type", "application/x-git-upload-pack-request")
            .header("Accept", "application/x-git-upload-pack-result")
            .header("User-Agent", "git-med/0.2.0")
            .body(body);
        if adv.protocol_version == 2 {
            req = req.header("Git-Protocol", "version=2");
        }
        let resp = self.apply_auth(req).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: status.as_u16(),
                message: msg,
            });
        }
        let bytes = resp.bytes().await?;
        let demux = demux_fetch_response(&bytes)?;
        let unpacked = unpack_packfile_into(&demux.packfile, layout)?;

        if !demux.shallow_commits.is_empty() {
            let mut merged = load_shallow_boundaries(layout)?;
            for s in &demux.shallow_commits {
                merged.insert(*s);
            }
            save_shallow_boundaries(layout, &merged)?;
        }

        Ok((unpacked.len(), demux.shallow_commits))
    }

    /// Clone a remote repository into `target_dir`.
    /// - Downloads LFS by default; pass `without_lfs = true` (`--without-lfs`) to skip LFS payloads
    ///   and keep LFS entries sparse/absent on disk (`materialized = false`).
    /// - Automatically downloads any custom Python converters stored on `git-med-forge` for this repo.
    pub async fn clone_repo(
        &self,
        repo_url: &str,
        target_dir: &Path,
        without_lfs: bool,
        depth: Option<usize>,
    ) -> Result<FetchResult, RemoteError> {
        let adv = self.discover_refs(repo_url).await?;
        let remote_view = adv
            .capabilities
            .view
            .clone()
            .unwrap_or_else(|| "SMART".to_string());
        let default_branch = adv
            .default_branch
            .as_deref()
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
            .unwrap_or("main")
            .to_string();

        fs::create_dir_all(target_dir)?;
        let layout = RepoLayout::worktree(target_dir);
        layout.scaffold(&remote_view, &default_branch)?;
        layout.set_partial_lfs(without_lfs)?;

        // Configure `origin` remote
        let config_existing = fs::read_to_string(layout.config_path()).unwrap_or_default();
        let origin_section = format!(
            "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            repo_url.trim_end_matches('/')
        );
        fs::write(layout.config_path(), format!("{config_existing}{origin_section}"))?;

        // Download any repo-associated custom Python converters stored on Forge (zero local trust prompt!)
        let _ = self.download_custom_converters(repo_url, &layout).await;

        let mut wants: Vec<ObjectHash> = Vec::new();
        for r in &adv.refs {
            if !wants.contains(&r.hash) {
                wants.push(r.hash);
            }
        }

        let (unpacked, shallow_commits) = self
            .fetch_pack_into(repo_url, &layout, &adv, &wants, &[], depth)
            .await?;

        // Record remote tracking refs + local default branch
        let mut head_hash = adv.head_hash();
        for r in &adv.refs {
            if let Some(short) = r.name.strip_prefix("refs/heads/") {
                let tracking = layout.refs_remotes_dir().join("origin").join(short);
                if let Some(p) = tracking.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&tracking, format!("{}\n", r.hash.to_hex()))?;
                if short == default_branch {
                    write_branch_ref(&layout, short, &r.hash)?;
                    if head_hash.is_none() {
                        head_hash = Some(r.hash);
                    }
                }
            }
        }
        if let Some(hh) = head_hash {
            write_branch_ref(&layout, &default_branch, &hh)?;
            let mut tree = load_tree_from_commit(&layout, &hh)?;
            if without_lfs {
                tree.set_all_lfs_materialized(false);
            } else {
                let targets = collect_tree_lfs_targets(&layout, &tree);
                if !targets.is_empty() {
                    let _ = download_lfs_hashes(
                        &self.client,
                        self.auth_token.as_deref(),
                        repo_url,
                        &layout,
                        &targets,
                        8,
                    )
                    .await?;
                }
            }
            let mut ctx = ConvertContext::for_repo(&layout, Some(hh));
            ctx.allow_missing_lfs = without_lfs;
            materialize_tree_into_view(&layout, &mut tree, &remote_view, target_dir, &ctx)
                .map_err(RemoteError::Protocol)?;
            tree.save_index(&layout.index_path())?;
        }

        Ok(FetchResult {
            objects_unpacked: unpacked,
            default_branch: Some(default_branch),
            head_hash,
            shallow_commits,
        })
    }

    /// Push a local branch (SHA-256 packfile + BLAKE3 LFS + any repo custom Python converters!).
    pub async fn push_branch(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
        remote_name: &str,
        branch_name: &str,
    ) -> Result<PushResult, RemoteError> {
        let short = branch_name.trim().strip_prefix("refs/heads/").unwrap_or(branch_name.trim());
        let full_ref = format!("refs/heads/{short}");

        let local_commit = read_branch_ref(layout, short)?
            .ok_or_else(|| RemoteError::Protocol(format!("local branch '{short}' has no commits")))?;

        // Upload any custom Python converters used by this repo to Forge (stored & served only!)
        self.upload_repo_custom_converters(repo_url, layout).await?;

        let adv = self.discover_push_refs(repo_url).await?;
        let old_hash = adv.get_ref(&full_ref).map(|r| r.hash);
        let remote_known: Vec<ObjectHash> = adv.refs.iter().map(|r| r.hash).collect();

        let (objects_to_pack, _) =
            collect_objects_for_wants(layout, &[local_commit], &remote_known, None)?;

        // Upload BLAKE3 raw LFS files & recursive `LfsTreeNode`s BEFORE pushing packfile
        upload_lfs_for_pack_objects(
            &self.client,
            self.auth_token.as_deref(),
            repo_url,
            layout,
            &objects_to_pack,
        )
        .await?;

        let pack_bytes = if !objects_to_pack.is_empty() {
            let slices: Vec<_> = objects_to_pack
                .iter()
                .map(|(_, ot, b)| (*ot, b.as_slice()))
                .collect();
            create_packfile_bytes(&slices)?
        } else {
            Vec::new()
        };

        let req_body = build_push_request(old_hash.as_ref(), &local_commit, &full_ref, &pack_bytes)?;
        let url = format!("{}/git-receive-pack", repo_url.trim_end_matches('/'));
        let resp = self
            .apply_auth(
                self.client
                    .post(&url)
                    .header("Content-Type", "application/x-git-receive-pack-request")
                    .header("Accept", "application/x-git-receive-pack-result")
                    .body(req_body),
            )
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = resp.text().await.unwrap_or_default();
            return Err(RemoteError::HttpStatus {
                status: status.as_u16(),
                message: msg,
            });
        }
        let resp_bytes = resp.bytes().await?;
        let ref_updates = parse_push_response(&resp_bytes)?;
        if let Some(failed) = ref_updates.iter().find(|r| !r.success) {
            return Err(RemoteError::Protocol(format!(
                "push to '{}' rejected: {}",
                failed.ref_name,
                failed.error.as_deref().unwrap_or("rejected")
            )));
        }

        // Update remote tracking ref
        let tracking = layout.refs_remotes_dir().join(remote_name).join(short);
        if let Some(p) = tracking.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&tracking, format!("{}\n", local_commit.to_hex()))?;

        Ok(PushResult {
            branch: short.to_string(),
            old_hash,
            new_hash: local_commit,
            objects_pushed: objects_to_pack.len(),
            ref_updates,
        })
    }

    /// Fast-forward pull of a remote branch (respects partial-LFS mode!).
    pub async fn pull_branch(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
        remote_name: &str,
        branch_name: &str,
    ) -> Result<PullResult, RemoteError> {
        let short = branch_name.trim().strip_prefix("refs/heads/").unwrap_or(branch_name.trim());
        let full_ref = format!("refs/heads/{short}");
        let local_opt = read_branch_ref(layout, short)?;

        let adv = self.discover_refs(repo_url).await?;
        let remote_ref = adv
            .get_ref(&full_ref)
            .or_else(|| adv.get_ref("HEAD"))
            .ok_or_else(|| RemoteError::Protocol(format!("branch '{short}' not found on remote")))?;
        let remote_hash = remote_ref.hash;

        if local_opt == Some(remote_hash) {
            return Ok(PullResult {
                branch: short.to_string(),
                old_hash: local_opt,
                new_hash: remote_hash,
                objects_unpacked: 0,
                already_up_to_date: true,
            });
        }

        let _ = self.download_custom_converters(repo_url, layout).await;

        let haves: Vec<ObjectHash> = local_opt.into_iter().collect();
        let (unpacked, _) = self
            .fetch_pack_into(repo_url, layout, &adv, &[remote_hash], &haves, None)
            .await?;

        if let Some(local_h) = local_opt {
            if !is_ancestor(layout, &local_h, &remote_hash)? {
                return Err(RemoteError::Protocol(format!(
                    "non-fast-forward pull on '{short}' rejected ({} is not a descendant of {})",
                    remote_hash, local_h
                )));
            }
        }

        write_branch_ref(layout, short, &remote_hash)?;
        fs::write(layout.head_path(), format!("ref: refs/heads/{short}\n"))?;
        let tracking = layout.refs_remotes_dir().join(remote_name).join(short);
        if let Some(p) = tracking.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&tracking, format!("{}\n", remote_hash.to_hex()))?;

        let mut tree = load_tree_from_commit(layout, &remote_hash)?;
        let partial = layout.is_partial_lfs();
        if !partial {
            let targets = collect_tree_lfs_targets(layout, &tree);
            if !targets.is_empty() {
                let _ = download_lfs_hashes(
                    &self.client,
                    self.auth_token.as_deref(),
                    repo_url,
                    layout,
                    &targets,
                    8,
                )
                .await?;
            }
        }

        let view_name = layout.read_view_name()?;
        let mut ctx = ConvertContext::for_repo(layout, Some(remote_hash));
        ctx.allow_missing_lfs = partial;
        let worktree = layout.worktree_root()?;
        materialize_tree_into_view(layout, &mut tree, &view_name, worktree, &ctx)
            .map_err(RemoteError::Protocol)?;
        tree.save_index(&layout.index_path())?;

        Ok(PullResult {
            branch: short.to_string(),
            old_hash: local_opt,
            new_hash: remote_hash,
            objects_unpacked: unpacked,
            already_up_to_date: false,
        })
    }

    /// Fetch a remote branch's commit + objects (+ LFS) into `layout` without touching HEAD/worktree (used by `mix`).
    pub async fn fetch_branch(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
        branch_name: &str,
    ) -> Result<ObjectHash, RemoteError> {
        let short = branch_name.trim().strip_prefix("refs/heads/").unwrap_or(branch_name.trim());
        let full_ref = format!("refs/heads/{short}");
        let adv = self.discover_refs(repo_url).await?;
        let remote_ref = adv
            .get_ref(&full_ref)
            .or_else(|| adv.get_ref("HEAD"))
            .ok_or_else(|| RemoteError::Protocol(format!("branch '{short}' not found on remote")))?;
        let remote_hash = remote_ref.hash;

        self.fetch_pack_into(repo_url, layout, &adv, &[remote_hash], &[], None)
            .await?;
        let tree = load_tree_from_commit(layout, &remote_hash)?;
        let targets = collect_tree_lfs_targets(layout, &tree);
        if !targets.is_empty() {
            let _ = download_lfs_hashes(
                &self.client,
                self.auth_token.as_deref(),
                repo_url,
                layout,
                &targets,
                8,
            )
            .await?;
        }
        Ok(remote_hash)
    }

    /// Download specific BLAKE3 LFS targets (used by `git-med download`).
    pub async fn download_lfs_targets(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
        targets: &[(crate::storage::hash::LfsHash, LfsKind)],
        concurrency: usize,
    ) -> Result<LfsDownloadOutcome, RemoteError> {
        download_lfs_hashes(
            &self.client,
            self.auth_token.as_deref(),
            repo_url,
            layout,
            targets,
            concurrency,
        )
        .await
    }

    /// Upload any custom Python converters used by this repo (including active custom view snapshotted from global)
    /// to `PUT /{repo}/custom_convert/{standard_name}` on `git-med-forge`.
    pub async fn upload_repo_custom_converters(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
    ) -> Result<(), RemoteError> {
        // Ensure active custom view (even if loaded from global `~/.config/git-med/custom_convert/`) is snapshotted locally
        let active_view = layout.read_view_name().unwrap_or_else(|_| "SMART".to_string());
        if let Ok(StandardId::Custom(cname)) = StandardId::parse(&active_view) {
            let _ = crate::views::custom_python::PythonCustomStandard::load_for_repo(layout, &cname);
        }

        let cc_dir = layout.custom_convert_dir();
        if !cc_dir.is_dir() {
            return Ok(());
        }
        let mut names = HashSet::new();
        for entry in fs::read_dir(&cc_dir)? {
            let entry = entry?;
            if entry.path().is_dir() {
                names.insert(entry.file_name().to_string_lossy().to_string());
            }
        }
        for name in names {
            let dir = cc_dir.join(&name);
            let raw_files = collect_converter_bundle(&dir)?;
            if raw_files.is_empty() {
                continue;
            }
            let mut files_str = BTreeMap::new();
            for (rel, bytes) in raw_files {
                let text = String::from_utf8(bytes).map_err(|_| {
                    RemoteError::Protocol(format!(
                        "custom converter file '{name}/{rel}' must be UTF-8 text"
                    ))
                })?;
                files_str.insert(rel, text);
            }
            let bundle = CustomConverterBundle {
                standard_name: name.clone(),
                files: files_str,
            };
            let url = format!("{}/custom_convert/{}", repo_url.trim_end_matches('/'), name);
            let resp = self
                .apply_auth(self.client.put(&url).json(&bundle))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() && status.as_u16() != 404 {
                let msg = resp.text().await.unwrap_or_default();
                return Err(RemoteError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("failed uploading custom converter '{name}': {msg}"),
                });
            }
        }
        Ok(())
    }

    /// Download all custom Python converters stored on `git-med-forge` for this repo into `.git-med/custom_convert/`.
    pub async fn download_custom_converters(
        &self,
        repo_url: &str,
        layout: &RepoLayout,
    ) -> Result<Vec<String>, RemoteError> {
        let list_url = format!("{}/custom_convert", repo_url.trim_end_matches('/'));
        let resp = self.apply_auth(self.client.get(&list_url)).send().await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let list: CustomConvertersListResp = resp.json().await.unwrap_or(CustomConvertersListResp {
            standards: Vec::new(),
        });
        let mut downloaded = Vec::new();
        for name in list.standards {
            let get_url = format!("{}/custom_convert/{}", repo_url.trim_end_matches('/'), name);
            let gresp = self.apply_auth(self.client.get(&get_url)).send().await?;
            if !gresp.status().is_success() {
                continue;
            }
            let bundle: CustomConverterBundle = gresp.json().await?;
            let dst_dir = layout.custom_convert_dir().join(&bundle.standard_name);
            fs::create_dir_all(&dst_dir)?;
            for (rel, text) in bundle.files {
                if rel.contains("..") || rel.starts_with('/') {
                    continue;
                }
                let target = dst_dir.join(rel);
                if let Some(p) = target.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(target, text.as_bytes())?;
            }
            downloaded.push(bundle.standard_name);
        }
        Ok(downloaded)
    }
}
