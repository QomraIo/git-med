mod common;

use common::TestTempDir;
use std::fs;

use common::write_minimal_ome_zarr;
use git_med::storage::hash::{LfsHash, ObjectHash};
use git_med::storage::lfs::{
    ingest_lfs_file, lfs_raw_path, read_lfs_pointer, read_lfs_raw_bytes, record_purge_tombstone,
};
use git_med::storage::lfs_tree::{
    LfsTreeNode, collect_lfs_tree_hashes, ingest_lfs_directory, list_lfs_tree_files,
    materialize_lfs_directory,
};
use git_med::storage::object::{loose_object_path, read_object, write_object};
use git_med::storage::packfile::{create_packfile_bytes, unpack_packfile_into};
use git_med::storage::{ObjectType, RepoLayout};

#[test]
fn sha256_object_store_and_tamper_detection() {
    let tmp = TestTempDir::new("sha256_objects");
    let layout = RepoLayout::worktree(&tmp.path);
    layout.scaffold("SMART", "main").unwrap();

    let payload = b"{\"smart_version\": \"0.1.0-rc\"}\n";
    let expected = ObjectHash::hash_object(ObjectType::Meta, payload);
    assert_eq!(expected.to_hex().len(), 64);

    // Must differ from BLAKE3 of same payload (strict dual-hash domain separation)
    assert_ne!(expected.to_hex(), LfsHash::hash_bytes(payload).to_hex());

    let written = write_object(&layout, ObjectType::Meta, payload).unwrap();
    assert_eq!(written, expected);

    let (ot, body) = read_object(&layout, &written).unwrap();
    assert_eq!(ot, ObjectType::Meta);
    assert_eq!(body, payload);

    // Flip 1 byte on disk -> SHA-256 verification MUST reject it
    let obj_file = loose_object_path(&layout, &written);
    let mut corrupted = fs::read(&obj_file).unwrap();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    fs::write(&obj_file, corrupted).unwrap();
    assert!(read_object(&layout, &written).is_err());
}

#[test]
fn packfile_v2_sha256_trailer_and_atomic_rejection() {
    let tmp_src = TestTempDir::new("pack_src");
    let tmp_dst = TestTempDir::new("pack_dst");
    let dst_layout = RepoLayout::worktree(&tmp_dst.path);
    dst_layout.scaffold("SMART", "main").unwrap();

    let b1 = b"first blob payload".as_slice();
    let b2 = b"{\"k\":\"v\"}".as_slice();
    let pack = create_packfile_bytes(&[(ObjectType::Blob, b1), (ObjectType::Meta, b2)]).unwrap();
    assert!(pack.starts_with(b"PACK"));
    assert!(pack.len() >= 44);

    // 1-bit corruption in trailer MUST fail atomically with 0 objects written to dst_layout!
    let mut bad_pack = pack.clone();
    let tail_idx = bad_pack.len() - 1;
    bad_pack[tail_idx] ^= 0x80;
    let err = unpack_packfile_into(&bad_pack, &dst_layout).unwrap_err();
    assert!(err.to_string().contains("trailer mismatch"));

    let h1 = ObjectHash::hash_object(ObjectType::Blob, b1);
    let h2 = ObjectHash::hash_object(ObjectType::Meta, b2);
    assert!(!loose_object_path(&dst_layout, &h1).exists());
    assert!(!loose_object_path(&dst_layout, &h2).exists());

    // Valid pack unpacks both objects cleanly
    let unpacked = unpack_packfile_into(&pack, &dst_layout).unwrap();
    assert_eq!(unpacked, vec![h1, h2]);
    assert_eq!(read_object(&dst_layout, &h1).unwrap().1, b1);
    assert_eq!(read_object(&dst_layout, &h2).unwrap().1, b2);
    let _ = tmp_src;
}

#[test]
fn blake3_whole_file_lfs_and_recursive_merkle_tree_ome_zarr() {
    let tmp = TestTempDir::new("blake3_lfs_tree");
    let layout = RepoLayout::worktree(&tmp.path);
    layout.scaffold("SMART", "main").unwrap();

    // 1. Single-file BLAKE3 LFS
    let raw_file = tmp.join("scan.nii.gz");
    let bytes = vec![42u8; 4096];
    fs::write(&raw_file, &bytes).unwrap();
    let (ptr_sha256, lfs_blake3, size) = ingest_lfs_file(&layout, &raw_file, None).unwrap();
    assert_eq!(size, 4096);
    assert_eq!(lfs_blake3, LfsHash::hash_bytes(&bytes));

    let ptr = read_lfs_pointer(&layout, &ptr_sha256).unwrap();
    assert_eq!(ptr.hash, lfs_blake3);
    assert!(!ptr.purged);
    assert_eq!(read_lfs_raw_bytes(&layout, &lfs_blake3).unwrap(), bytes);

    // 2. Recursive BLAKE3 Merkle directory tree (`LfsTreeNode`) for atomic `*.ome.zarr/`
    let zarr_src = tmp.join("slide.ome.zarr");
    write_minimal_ome_zarr(&zarr_src, "wsi_he", [4, 4]).unwrap();

    let (tree_ptr_sha256, root_blake3, total_size) =
        ingest_lfs_directory(&layout, &zarr_src, None).unwrap();
    assert!(total_size > 0);
    let tree_ptr = read_lfs_pointer(&layout, &tree_ptr_sha256).unwrap();
    assert_eq!(tree_ptr.hash, root_blake3);

    // Domain separation: manifest bytes start with `GMEDLFSTREE 1\n` and hash via `"lfs-tree <len>\0"`
    let manifest_bytes = fs::read(lfs_raw_path(&layout, &root_blake3)).unwrap();
    assert!(manifest_bytes.starts_with(b"GMEDLFSTREE 1\n"));
    assert_eq!(
        LfsHash::hash_lfs_tree_manifest(&manifest_bytes),
        root_blake3
    );
    assert_ne!(LfsHash::hash_bytes(&manifest_bytes), root_blake3);
    assert!(LfsTreeNode::parse(&manifest_bytes).is_ok());

    let mut all_hashes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_lfs_tree_hashes(&layout, &root_blake3, &mut all_hashes, &mut seen).unwrap();
    assert!(all_hashes.len() >= 4, "expected root + subdirs + chunks");

    let files = list_lfs_tree_files(&layout, &root_blake3, "").unwrap();
    assert!(files.iter().any(|f| f.rel_path == ".zattrs"));
    assert!(files.iter().any(|f| f.rel_path == "0/0.0"));

    // Materialize back & verify bit-exact restoration
    let restored = tmp.join("restored.ome.zarr");
    materialize_lfs_directory(&layout, &root_blake3, &restored).unwrap();
    assert_eq!(
        fs::read(zarr_src.join(".zattrs")).unwrap(),
        fs::read(restored.join(".zattrs")).unwrap()
    );
    assert_eq!(
        fs::read(zarr_src.join("0/0.0")).unwrap(),
        fs::read(restored.join("0/0.0")).unwrap()
    );

    // 3. Symlink inside atomic directory MUST be rejected
    #[cfg(unix)]
    {
        let bad_zarr = tmp.join("bad_symlink.ome.zarr");
        write_minimal_ome_zarr(&bad_zarr, "evil", [2, 2]).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", bad_zarr.join("escape")).unwrap();
        assert!(ingest_lfs_directory(&layout, &bad_zarr, None).is_err());
    }

    // 4. Purged tombstone blocks reads & re-ingestion
    record_purge_tombstone(&layout, &lfs_blake3, Some("gdpr".into())).unwrap();
    assert!(!lfs_raw_path(&layout, &lfs_blake3).exists());
    assert!(read_lfs_raw_bytes(&layout, &lfs_blake3).is_err());
    assert!(ingest_lfs_file(&layout, &raw_file, None).is_err());
}
