use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;

use crate::storage::hash::ObjectHash;
use crate::storage::object::{atomic_write_replace, object_exists, read_object, write_object};
use crate::storage::tree::{EntryKind, TreeNode};
use crate::storage::{ObjectType, RepoLayout, validate_branch_name};

/// Raw object list collected for packfile construction: `(hash, type, uncompressed_body)`.
pub type CollectedObjects = Vec<(ObjectHash, ObjectType, Vec<u8>)>;

/// Canonical Git-med commit object (addressed by SHA-256 `ObjectHash`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub tree: ObjectHash,
    pub parents: Vec<ObjectHash>,
    pub author: String,
    pub timestamp: i64,
    pub message: String,
}

impl Commit {
    pub fn new(
        tree: ObjectHash,
        parents: Vec<ObjectHash>,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            tree,
            parents,
            author: author.into(),
            timestamp: chrono::Utc::now().timestamp(),
            message: message.into(),
        }
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = String::new();
        out.push_str(&format!("tree {}\n", self.tree.to_hex()));
        for p in &self.parents {
            out.push_str(&format!("parent {}\n", p.to_hex()));
        }
        out.push_str(&format!("author {} {}\n", self.author, self.timestamp));
        out.push('\n');
        out.push_str(&self.message);
        if !self.message.ends_with('\n') {
            out.push('\n');
        }
        out.into_bytes()
    }

    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 commit"))?;
        let (header_part, msg_part) = match text.split_once("\n\n") {
            Some((h, m)) => (h, m),
            None => (text, ""),
        };

        let mut tree: Option<ObjectHash> = None;
        let mut parents = Vec::new();
        let mut author = "unknown".to_string();
        let mut timestamp = 0i64;

        for line in header_part.lines() {
            if let Some(hex) = line.strip_prefix("tree ") {
                tree = Some(
                    ObjectHash::from_hex(hex.trim())
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                );
            } else if let Some(hex) = line.strip_prefix("parent ") {
                parents.push(
                    ObjectHash::from_hex(hex.trim())
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                );
            } else if let Some(rest) = line.strip_prefix("author ") {
                if let Some((a, ts)) = rest.rsplit_once(' ') {
                    if let Ok(parsed_ts) = ts.trim().parse::<i64>() {
                        author = a.trim().to_string();
                        timestamp = parsed_ts;
                    } else {
                        author = rest.trim().to_string();
                    }
                } else {
                    author = rest.trim().to_string();
                }
            }
        }

        let tree = tree.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "commit missing 'tree' header")
        })?;
        Ok(Self {
            tree,
            parents,
            author,
            timestamp,
            message: msg_part.trim_end_matches('\n').to_string(),
        })
    }

    pub fn write(&self, layout: &RepoLayout) -> io::Result<ObjectHash> {
        write_object(layout, ObjectType::Commit, &self.serialize())
    }
}

pub fn read_commit(layout: &RepoLayout, hash: &ObjectHash) -> io::Result<Commit> {
    let (obj_type, body) = read_object(layout, hash)?;
    if obj_type != ObjectType::Commit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("object {} is {}, expected commit", hash, obj_type),
        ));
    }
    Commit::parse(&body)
}

pub fn load_tree_from_commit(
    layout: &RepoLayout,
    commit_hash: &ObjectHash,
) -> io::Result<TreeNode> {
    let commit = read_commit(layout, commit_hash)?;
    TreeNode::load_tree(layout, &commit.tree)
}

/// Load shallow boundary commits from `.git-med/shallow`.
pub fn load_shallow_boundaries(layout: &RepoLayout) -> io::Result<HashSet<ObjectHash>> {
    let p = layout.shallow_path();
    if !p.is_file() {
        return Ok(HashSet::new());
    }
    let content = fs::read_to_string(p)?;
    let mut set = HashSet::new();
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Ok(h) = ObjectHash::from_hex(t) {
            set.insert(h);
        }
    }
    Ok(set)
}

/// Persist shallow boundary commits to `.git-med/shallow` atomically.
pub fn save_shallow_boundaries(
    layout: &RepoLayout,
    shallows: &HashSet<ObjectHash>,
) -> io::Result<()> {
    let p = layout.shallow_path();
    if shallows.is_empty() {
        if p.is_file() {
            fs::remove_file(p)?;
        }
        return Ok(());
    }
    let mut sorted: Vec<String> = shallows.iter().map(|h| h.to_hex()).collect();
    sorted.sort();
    atomic_write_replace(&p, format!("{}\n", sorted.join("\n")).as_bytes())
}

/// Check if `ancestor` is reachable from `descendant` (shallow-safe: terminates cleanly at shallow boundaries).
pub fn is_ancestor(
    layout: &RepoLayout,
    ancestor: &ObjectHash,
    descendant: &ObjectHash,
) -> io::Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let shallows = load_shallow_boundaries(layout)?;
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(*descendant);
    visited.insert(*descendant);

    while let Some(cur) = queue.pop_front() {
        if shallows.contains(&cur) {
            continue;
        }
        if !object_exists(layout, &cur) {
            continue;
        }
        let commit = read_commit(layout, &cur)?;
        for p in commit.parents {
            if &p == ancestor {
                return Ok(true);
            }
            if visited.insert(p) {
                queue.push_back(p);
            }
        }
    }
    Ok(false)
}

/// Compute all commits reachable from `start` with minimum distance (shallow-safe).
fn reachable_ancestors(
    layout: &RepoLayout,
    start: &ObjectHash,
    shallows: &HashSet<ObjectHash>,
) -> io::Result<HashMap<ObjectHash, usize>> {
    let mut dist = HashMap::new();
    let mut q = VecDeque::new();
    dist.insert(*start, 0usize);
    q.push_back(*start);

    while let Some(cur) = q.pop_front() {
        let d = dist[&cur];
        if shallows.contains(&cur) || !object_exists(layout, &cur) {
            continue;
        }
        let commit = read_commit(layout, &cur)?;
        for p in commit.parents {
            if let Entry::Vacant(vac) = dist.entry(p) {
                vac.insert(d + 1);
                q.push_back(p);
            }
        }
    }
    Ok(dist)
}

/// Find the closest common ancestor (LCA) across two commits (shallow-safe).
pub fn find_merge_base(
    layout: &RepoLayout,
    a: &ObjectHash,
    b: &ObjectHash,
) -> io::Result<Option<ObjectHash>> {
    if a == b {
        return Ok(Some(*a));
    }
    let shallows = load_shallow_boundaries(layout)?;
    let da = reachable_ancestors(layout, a, &shallows)?;
    let db = reachable_ancestors(layout, b, &shallows)?;

    let mut common: Vec<(ObjectHash, usize)> = da
        .iter()
        .filter_map(|(h, d1)| db.get(h).map(|d2| (*h, d1 + d2)))
        .collect();
    if common.is_empty() {
        return Ok(None);
    }
    common.sort_by_key(|(h, score)| (*score, *h));
    Ok(Some(common[0].0))
}

/// Find the closest common ancestor across a set of commits (fixes the pairwise `first_hash` bug in N-way mix).
pub fn find_multi_merge_base(
    layout: &RepoLayout,
    commits: &[ObjectHash],
) -> io::Result<Option<ObjectHash>> {
    if commits.is_empty() {
        return Ok(None);
    }
    let shallows = load_shallow_boundaries(layout)?;
    let mut maps = Vec::with_capacity(commits.len());
    for c in commits {
        maps.push(reachable_ancestors(layout, c, &shallows)?);
    }
    let mut best: Option<(usize, ObjectHash)> = None;
    for (&cand, &d0) in &maps[0] {
        let mut total = d0;
        let mut all_have = true;
        for m in &maps[1..] {
            if let Some(&d) = m.get(&cand) {
                total += d;
            } else {
                all_have = false;
                break;
            }
        }
        if all_have {
            match best {
                None => best = Some((total, cand)),
                Some((best_d, best_h)) if (total, cand) < (best_d, best_h) => {
                    best = Some((total, cand))
                }
                _ => {}
            }
        }
    }
    Ok(best.map(|(_, h)| h))
}

/// Walk the commit DAG backward from `tip` to find the earliest commit that introduced
/// `(smart_path, leaf_object_hash)` — used for cycle-free DICOM `SOPInstanceUID` derivation.
pub fn find_introducing_commit(
    layout: &RepoLayout,
    tip: &ObjectHash,
    smart_path: &str,
    leaf_hash: &ObjectHash,
) -> io::Result<ObjectHash> {
    let shallows = load_shallow_boundaries(layout)?;
    let mut current = *tip;
    let mut visited = HashSet::new();

    loop {
        visited.insert(current);
        if shallows.contains(&current) {
            return Ok(current);
        }
        let commit = read_commit(layout, &current)?;
        let mut matching_parent = None;
        for p in &commit.parents {
            if visited.contains(p) || !object_exists(layout, p) {
                continue;
            }
            if let Ok(ptree) = load_tree_from_commit(layout, p)
                && let Some(node) = ptree.get_path(smart_path)
                && node.object_hash == Some(*leaf_hash)
            {
                matching_parent = Some(*p);
                break;
            }
        }
        match matching_parent {
            Some(p) => current = p,
            None => return Ok(current),
        }
    }
}

/// Collect all SHA-256 objects reachable from `wants` excluding `haves`, respecting shallow boundaries.
/// Also returns the set of shallow boundary commits encountered along the walk.
pub fn collect_objects_for_wants(
    layout: &RepoLayout,
    wants: &[ObjectHash],
    haves: &[ObjectHash],
    max_depth: Option<usize>,
) -> io::Result<(CollectedObjects, HashSet<ObjectHash>)> {
    let repo_shallows = load_shallow_boundaries(layout)?;

    // 1. Collect all objects already known via `haves`
    let mut excluded = HashSet::new();
    for h in haves {
        collect_commit_closure_hashes(layout, h, &repo_shallows, &mut excluded);
    }

    // 2. Traverse commits from `wants` up to shallow boundaries / `max_depth`
    let mut emitted_shallows = HashSet::new();
    let mut seen_objects = HashSet::new();
    let mut collected: CollectedObjects = Vec::new();
    let mut commit_queue: VecDeque<(ObjectHash, usize)> = VecDeque::new();
    let mut seen_commits = HashSet::new();

    for &w in wants {
        if !excluded.contains(&w) && seen_commits.insert(w) {
            commit_queue.push_back((w, 1));
        }
    }

    while let Some((chash, depth)) = commit_queue.pop_front() {
        if excluded.contains(&chash) {
            continue;
        }
        let (ctype, cbody) = read_object(layout, &chash)?;
        if ctype != ObjectType::Commit {
            if seen_objects.insert(chash) {
                collected.push((chash, ctype, cbody));
            }
            continue;
        }
        let commit = Commit::parse(&cbody)?;
        if seen_objects.insert(chash) {
            collected.push((chash, ObjectType::Commit, cbody));
        }

        // Collect the commit's full tree & leaves
        collect_tree_objects(
            layout,
            &commit.tree,
            &excluded,
            &mut seen_objects,
            &mut collected,
        )?;

        // Enforce shallow boundary or requested `--depth`
        let hit_depth = max_depth.is_some_and(|m| depth >= m);
        if repo_shallows.contains(&chash) || hit_depth {
            if !commit.parents.is_empty() || repo_shallows.contains(&chash) {
                emitted_shallows.insert(chash);
            }
            continue;
        }

        for p in commit.parents {
            if !excluded.contains(&p) && object_exists(layout, &p) && seen_commits.insert(p) {
                commit_queue.push_back((p, depth + 1));
            }
        }
    }

    Ok((collected, emitted_shallows))
}

fn collect_tree_objects(
    layout: &RepoLayout,
    tree_hash: &ObjectHash,
    excluded: &HashSet<ObjectHash>,
    seen: &mut HashSet<ObjectHash>,
    out: &mut CollectedObjects,
) -> io::Result<()> {
    if excluded.contains(tree_hash) || !seen.insert(*tree_hash) {
        return Ok(());
    }
    let (otype, body) = read_object(layout, tree_hash)?;
    out.push((*tree_hash, otype, body));

    let node = TreeNode::load_tree(layout, tree_hash)?;
    collect_node_leaves(layout, &node, excluded, seen, out)
}

fn collect_node_leaves(
    layout: &RepoLayout,
    node: &TreeNode,
    excluded: &HashSet<ObjectHash>,
    seen: &mut HashSet<ObjectHash>,
    out: &mut CollectedObjects,
) -> io::Result<()> {
    for m in node.meta.values() {
        if let Some(h) = m.object_hash
            && !excluded.contains(&h)
            && seen.insert(h)
        {
            let (ot, body) = read_object(layout, &h)?;
            out.push((h, ot, body));
        }
    }
    for e in node.entries.values() {
        if let Some(h) = e.object_hash {
            if e.kind == EntryKind::Dir {
                if !excluded.contains(&h) && seen.insert(h) {
                    let (ot, body) = read_object(layout, &h)?;
                    out.push((h, ot, body));
                }
                collect_node_leaves(layout, e, excluded, seen, out)?;
            } else if !excluded.contains(&h) && seen.insert(h) {
                let (ot, body) = read_object(layout, &h)?;
                out.push((h, ot, body));
            }
        }
    }
    Ok(())
}

fn collect_commit_closure_hashes(
    layout: &RepoLayout,
    start: &ObjectHash,
    shallows: &HashSet<ObjectHash>,
    out: &mut HashSet<ObjectHash>,
) {
    let mut q = VecDeque::new();
    q.push_back(*start);
    while let Some(c) = q.pop_front() {
        if !out.insert(c) || !object_exists(layout, &c) {
            continue;
        }
        let Ok(commit) = read_commit(layout, &c) else {
            continue;
        };
        if let Ok(tree) = TreeNode::load_tree(layout, &commit.tree) {
            collect_tree_hashes_only(&tree, out);
        }
        if !shallows.contains(&c) {
            for p in commit.parents {
                if !out.contains(&p) {
                    q.push_back(p);
                }
            }
        }
    }
}

fn collect_tree_hashes_only(node: &TreeNode, out: &mut HashSet<ObjectHash>) {
    if let Some(h) = node.object_hash {
        out.insert(h);
    }
    for m in node.meta.values() {
        if let Some(h) = m.object_hash {
            out.insert(h);
        }
    }
    for e in node.entries.values() {
        collect_tree_hashes_only(e, out);
    }
}

/// Read current `HEAD` commit hash (resolving symbolic ref `ref: refs/heads/<branch>` or detached hash).
pub fn resolve_head(layout: &RepoLayout) -> io::Result<(Option<String>, Option<ObjectHash>)> {
    let head_path = layout.head_path();
    if !head_path.is_file() {
        return Ok((None, None));
    }
    let raw = fs::read_to_string(head_path)?;
    let trimmed = raw.trim();
    if let Some(sym) = trimmed.strip_prefix("ref:") {
        let ref_name = sym.trim().to_string();
        let ref_file = layout.git_med_dir.join(&ref_name);
        if !ref_file.is_file() {
            return Ok((Some(ref_name), None));
        }
        let rcontent = fs::read_to_string(ref_file)?;
        let rtrim = rcontent.trim();
        if rtrim.is_empty() {
            return Ok((Some(ref_name), None));
        }
        let h = ObjectHash::from_hex(rtrim)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok((Some(ref_name), Some(h)))
    } else if trimmed.is_empty() {
        Ok((None, None))
    } else {
        let h = ObjectHash::from_hex(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok((None, Some(h)))
    }
}

/// Read commit hash for a local branch under `.git-med/refs/heads/<branch>`.
pub fn read_branch_ref(layout: &RepoLayout, branch: &str) -> io::Result<Option<ObjectHash>> {
    let clean =
        validate_branch_name(branch).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let path = layout.refs_heads_dir().join(clean);
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    ObjectHash::from_hex(trimmed)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Update `.git-med/refs/heads/<branch>` atomically via temp file + sync + persist.
pub fn write_branch_ref(layout: &RepoLayout, branch: &str, hash: &ObjectHash) -> io::Result<()> {
    let clean =
        validate_branch_name(branch).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let path = layout.refs_heads_dir().join(clean);
    atomic_write_replace(&path, format!("{}\n", hash.to_hex()).as_bytes())
}
