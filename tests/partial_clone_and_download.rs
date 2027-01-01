mod common;

use common::{TestTempDir, populate_smart_workspace};
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};

use common::init_repo_in;
use git_med::core::add::add_in;
use git_med::core::clone::clone_repo_in;
use git_med::core::commit::commit_in;
use git_med::core::download::download_paths_in;
use git_med::core::view::switch_view_in;
use git_med::remote::GitHttpClient;
use git_med::storage::RepoLayout;
use git_med::storage::commit::collect_objects_for_wants;
use git_med::storage::hash::{LfsHash, ObjectHash};
use git_med::storage::lfs::lfs_raw_path;
use git_med::storage::packfile::{create_packfile_bytes, unpack_packfile_into};
use git_med::storage::tree::TreeNode;

/// Minimal real HTTP/1.1 mock Forge server running over a local loopback TCP socket
/// to exercise `git-med` clone (`default` & `--without-lfs`), `download`, `*.ome.zarr/`,
/// `custom_convert` upload/download, and `410 Gone` mixed purged batches end-to-end!
struct MiniForgeState {
    layout: RepoLayout,
    purged_lfs: Mutex<Vec<String>>,
    custom_converts: Mutex<HashMap<String, serde_json::Value>>,
}

fn pkt_line(s: &str) -> Vec<u8> {
    let mut out = format!("{:04x}", s.len() + 4).into_bytes();
    out.extend_from_slice(s.as_bytes());
    out
}

fn spawn_mini_forge(repo_dir: &std::path::Path) -> (String, Arc<MiniForgeState>) {
    let state = Arc::new(MiniForgeState {
        layout: RepoLayout::worktree(repo_dir),
        purged_lfs: Mutex::new(Vec::new()),
        custom_converts: Mutex::new(HashMap::new()),
    });
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/org/demo");
    let st_clone = Arc::clone(&state);

    std::thread::spawn(move || {
        for stream_res in listener.incoming() {
            let Ok(mut stream) = stream_res else { break };
            let st = Arc::clone(&st_clone);
            let addr_str = addr.to_string();
            std::thread::spawn(move || {
                handle_http_conn(&mut stream, &st, &addr_str);
            });
        }
    });

    (base_url, state)
}

fn handle_http_conn(stream: &mut std::net::TcpStream, st: &MiniForgeState, host: &str) {
    use std::io::{Read, Write};
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end;
    loop {
        let Ok(n) = stream.read(&mut tmp) else { return };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_len = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    while buf.len() < header_end + content_len {
        let Ok(n) = stream.read(&mut tmp) else { return };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[header_end..header_end + content_len];

    let send = |stream: &mut std::net::TcpStream, status: &str, ctype: &str, payload: &[u8]| {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.write_all(payload);
    };

    if method == "GET" && path.contains("/info/refs") {
        let head_hex = fs::read_to_string(st.layout.refs_heads_dir().join("main"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let mut out = Vec::new();
        if path.contains("git-receive-pack") {
            out.extend_from_slice(&pkt_line("# service=git-receive-pack\n"));
            out.extend_from_slice(b"0000");
            if head_hex.is_empty() {
                let z = "0".repeat(64);
                out.extend_from_slice(&pkt_line(&format!(
                    "{z} capabilities^{{}}\0report-status object-format=sha256 lfs-format=blake3\n"
                )));
            } else {
                out.extend_from_slice(&pkt_line(&format!(
                    "{head_hex} refs/heads/main\0report-status object-format=sha256 lfs-format=blake3\n"
                )));
            }
            out.extend_from_slice(b"0000");
            send(
                stream,
                "200 OK",
                "application/x-git-receive-pack-advertisement",
                &out,
            );
        } else {
            out.extend_from_slice(&pkt_line("# service=git-upload-pack\n"));
            out.extend_from_slice(b"0000");
            out.extend_from_slice(&pkt_line(&format!(
                "{head_hex} HEAD\0symref=HEAD:refs/heads/main git-med-view=SMART object-format=sha256 lfs-format=blake3 shallow\n"
            )));
            out.extend_from_slice(&pkt_line(&format!("{head_hex} refs/heads/main\n")));
            out.extend_from_slice(b"0000");
            send(
                stream,
                "200 OK",
                "application/x-git-upload-pack-advertisement",
                &out,
            );
        }
    } else if method == "POST" && path.ends_with("/git-upload-pack") {
        let head_hex = fs::read_to_string(st.layout.refs_heads_dir().join("main"))
            .unwrap()
            .trim()
            .to_string();
        let hh = ObjectHash::from_hex(&head_hex).unwrap();
        let (objs, _) = collect_objects_for_wants(&st.layout, &[hh], &[], None).unwrap();
        let slices: Vec<_> = objs.iter().map(|(_, ot, b)| (*ot, b.as_slice())).collect();
        let pack = create_packfile_bytes(&slices).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(b"0008NAK\n");
        out.extend_from_slice(&pack);
        send(
            stream,
            "200 OK",
            "application/x-git-upload-pack-result",
            &out,
        );
    } else if method == "POST" && path.ends_with("/git-receive-pack") {
        if let Some(pos) = body.windows(4).position(|w| w == b"PACK") {
            let _ = unpack_packfile_into(&body[pos..], &st.layout);
        }
        let mut out = Vec::new();
        out.extend_from_slice(&pkt_line("unpack ok\n"));
        out.extend_from_slice(&pkt_line("ok refs/heads/main\n"));
        out.extend_from_slice(b"0000");
        send(
            stream,
            "200 OK",
            "application/x-git-receive-pack-result",
            &out,
        );
    } else if method == "POST" && path.ends_with("/lfs/download-urls") {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        let purged_lock = st.purged_lfs.lock().unwrap();
        let mut urls = serde_json::Map::new();
        let mut purged = Vec::new();
        for h in req["hashes"].as_array().unwrap() {
            let hs = h.as_str().unwrap().to_string();
            if purged_lock.contains(&hs) {
                purged.push(hs);
            } else {
                urls.insert(
                    hs.clone(),
                    serde_json::json!(format!("http://{host}/org/demo/lfs/objects/{hs}")),
                );
            }
        }
        if urls.is_empty() && !purged.is_empty() {
            let payload = serde_json::to_vec(
                &serde_json::json!({ "error": "purged", "urls": {}, "purged": purged }),
            )
            .unwrap();
            send(stream, "410 Gone", "application/json", &payload);
        } else {
            let payload =
                serde_json::to_vec(&serde_json::json!({ "urls": urls, "purged": purged })).unwrap();
            send(stream, "200 OK", "application/json", &payload);
        }
    } else if method == "GET" && path.contains("/lfs/objects/") {
        let h = path.rsplit('/').next().unwrap().split('?').next().unwrap();
        let lh = LfsHash::from_hex(h).unwrap();
        let p = lfs_raw_path(&st.layout, &lh);
        let bytes = fs::read(p).unwrap();
        send(stream, "200 OK", "application/octet-stream", &bytes);
    } else if method == "GET" && path.ends_with("/custom_convert") {
        let cc = st.custom_converts.lock().unwrap();
        let names: Vec<String> = cc.keys().cloned().collect();
        let payload = serde_json::to_vec(&serde_json::json!({ "standards": names })).unwrap();
        send(stream, "200 OK", "application/json", &payload);
    } else if method == "PUT" && path.contains("/custom_convert/") {
        let name = path.rsplit('/').next().unwrap().to_string();
        let val: serde_json::Value = serde_json::from_slice(body).unwrap();
        st.custom_converts.lock().unwrap().insert(name, val);
        send(stream, "200 OK", "application/json", b"{\"status\":\"ok\"}");
    } else if method == "GET" && path.contains("/custom_convert/") {
        let name = path.rsplit('/').next().unwrap();
        if let Some(val) = st.custom_converts.lock().unwrap().get(name) {
            send(
                stream,
                "200 OK",
                "application/json",
                &serde_json::to_vec(val).unwrap(),
            );
        } else {
            send(stream, "404 Not Found", "application/json", b"{}");
        }
    } else {
        send(stream, "404 Not Found", "text/plain", b"not found");
    }
}

#[test]
fn clone_default_vs_without_lfs_selective_download_and_mixed_410_purged() {
    // 1. Create origin repo with NIfTI scan + seg + atomic OME-Zarr
    let origin_dir = TestTempDir::new("partial_origin");
    init_repo_in(&origin_dir.path, "SMART").unwrap();
    let (_sub, scan_rel, seg_rel, zarr_rel) = populate_smart_workspace(&origin_dir.path);
    add_in(&origin_dir.path, &[]).unwrap();
    commit_in(&origin_dir.path, "Initial SMART dataset", Some("alice")).unwrap();

    let (remote_url, server_state) = spawn_mini_forge(&origin_dir.path);

    // 2. Default clone MUST download all LFS files + OME-Zarr!
    let full_clone_dir = TestTempDir::new("full_clone");
    clone_repo_in(&remote_url, &full_clone_dir.path, false, None).unwrap();
    assert!(full_clone_dir.join(&scan_rel).is_file());
    assert!(full_clone_dir.join(&seg_rel).is_file());
    assert!(full_clone_dir.join(&zarr_rel).join(".zattrs").is_file());

    // 3. `--without-lfs` clone MUST keep LFS entries sparse/absent on disk (zero fake ASCII stubs!)
    let sparse_dir = TestTempDir::new("sparse_clone");
    clone_repo_in(&remote_url, &sparse_dir.path, true, None).unwrap();
    assert!(
        sparse_dir.join("smart.json").is_file(),
        "metadata must be materialized"
    );
    assert!(
        !sparse_dir.join(&scan_rel).exists(),
        "un-downloaded scan MUST NOT exist as fake stub"
    );
    assert!(
        !sparse_dir.join(&seg_rel).exists(),
        "un-downloaded seg MUST NOT exist as fake stub"
    );
    assert!(
        !sparse_dir.join(&zarr_rel).exists(),
        "un-downloaded OME-Zarr MUST NOT exist"
    );

    let sparse_layout = RepoLayout::worktree(&sparse_dir.path);
    let idx = TreeNode::load_index(&sparse_layout.index_path()).unwrap();
    assert!(!idx.get_path(&scan_rel).unwrap().materialized);
    assert!(!idx.get_path(&seg_rel).unwrap().materialized);

    // 4. `git-med download` for 1 specific file + 1 directory (`data/wsi`) downloads ONLY those!
    let rep1 = download_paths_in(
        &sparse_dir.path,
        &[scan_rel.clone(), "data/wsi".to_string()],
        false,
        "origin",
        4,
    )
    .unwrap();
    assert!(rep1.purged_paths.is_empty());
    assert!(sparse_dir.join(&scan_rel).is_file());
    assert!(sparse_dir.join(&zarr_rel).join("0/0.0").is_file());
    assert!(
        !sparse_dir.join(&seg_rel).exists(),
        "unrequested seg must remain sparse"
    );

    // 5. Switch sparse repo to BIDS view cleanly without failing on missing un-downloaded seg!
    switch_view_in(&sparse_dir.path, "BIDS").unwrap();
    assert!(sparse_dir.join("dataset_description.json").is_file());
    switch_view_in(&sparse_dir.path, "SMART").unwrap();

    // 6. Mark `seg_rel`'s BLAKE3 hash as purged on server -> mixed download (scan + seg)
    //    succeeds for healthy scan AND reports `seg_rel` in `purged_paths` (CLI exits code 3)!
    let seg_blake3 = idx.get_path(&seg_rel).unwrap().lfs_hash.unwrap().to_hex();
    server_state.purged_lfs.lock().unwrap().push(seg_blake3);

    let rep_mixed = download_paths_in(
        &sparse_dir.path,
        &[scan_rel.clone(), seg_rel.clone()],
        false,
        "origin",
        4,
    )
    .unwrap();
    assert_eq!(rep_mixed.purged_paths.len(), 1);
    assert_eq!(rep_mixed.purged_paths[0].0, seg_rel);
    assert!(
        sparse_dir.join(&scan_rel).is_file(),
        "healthy file remains intact"
    );
    assert!(
        !sparse_dir.join(&seg_rel).exists(),
        "purged file must not be written"
    );

    // 7. Verify custom Python converter upload + download round-trip via `GitHttpClient`
    let origin_layout = RepoLayout::worktree(&origin_dir.path);
    common::write_acme_custom_python_standard(
        &origin_layout.custom_convert_dir().join("acme_cohort"),
    );
    let http = GitHttpClient::new(None);
    git_med::core::block_on(http.upload_repo_custom_converters(&remote_url, &origin_layout))
        .unwrap();
    let downloaded_stds =
        git_med::core::block_on(http.download_custom_converters(&remote_url, &sparse_layout))
            .unwrap();
    assert!(downloaded_stds.contains(&"acme_cohort".to_string()));
    assert!(
        sparse_layout
            .custom_convert_dir()
            .join("acme_cohort/converter.py")
            .is_file()
    );
}
