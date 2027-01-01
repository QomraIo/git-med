use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::Builder as TempBuilder;

use crate::core::env_config::{allow_manifest_python, python_timeout_secs};
use crate::smart::{ComplianceReport, ComplianceViolation};
use crate::storage::tree::TreeNode;
use crate::storage::{RepoLayout, validate_safe_rel_path};
use crate::views::projection::project_smart_tree;
use crate::views::traits::{
    ConversionReport, ConvertContext, ProjectedEntry, Standard, StandardId,
    is_valid_custom_standard_name,
};

/// Maximum captured stderr bytes from a custom Python converter (2 MiB).
/// Bytes beyond this cap are still drained to EOF so the OS pipe buffer never deadlocks (`B-11`).
const MAX_CAPTURED_STDERR_BYTES: usize = 2 * 1024 * 1024;

/// Optional `manifest.json` inside `.git-med/custom_convert/{standard_name}/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomStandardManifest {
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    pub name: String,
    #[serde(default = "default_entrypoint")]
    pub entrypoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_api_version() -> u32 {
    1
}
fn default_entrypoint() -> String {
    "converter.py".to_string()
}
fn default_timeout() -> u64 {
    python_timeout_secs()
}

/// Bundled Python runner shim using **response-file JSON IPC**:
/// - User `print()` statements stream cleanly to stderr and NEVER corrupt JSON framing.
/// - Accepts BOTH `to_SMART`/`from_SMART` and lowercase `to_smart`/`from_smart` aliases.
const PYTHON_RUNNER_SHIM: &str = r#"
import importlib.util, json, os, sys, traceback

req_path = sys.argv[1]
resp_path = sys.argv[2]

with open(req_path, "r", encoding="utf-8") as f:
    req = json.load(f)

entry = req["entrypoint"]
method = req["method"]

# Redirect stdout -> stderr so plugin print() never interferes with host logs
sys.stdout = sys.stderr

try:
    sys.path.insert(0, os.path.dirname(entry))
    spec = importlib.util.spec_from_file_location("git_med_custom_converter", entry)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Failed to load converter module from {entry}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    # Verify required contract hooks exist on every custom standard
    has_is = hasattr(mod, "is_on_standard")
    has_to = hasattr(mod, "to_SMART") or hasattr(mod, "to_smart")
    has_from = hasattr(mod, "from_SMART") or hasattr(mod, "from_smart")
    if not (has_is and has_to and has_from):
        missing = []
        if not has_is: missing.append("is_on_standard")
        if not has_to: missing.append("to_SMART")
        if not has_from: missing.append("from_SMART")
        raise RuntimeError(f"Custom standard missing required hook(s): {', '.join(missing)}")

    if method == "is_on_standard":
        fn = getattr(mod, "is_on_standard")
        res = fn(req["workspace_root"], req["candidate_files"])
    elif method == "to_SMART":
        fn = getattr(mod, "to_SMART", None) or getattr(mod, "to_smart")
        res = fn(req["src_dir"], req["dst_dir"], req.get("context", {}))
    elif method == "from_SMART":
        fn = getattr(mod, "from_SMART", None) or getattr(mod, "from_smart")
        res = fn(req["src_dir"], req["dst_dir"], req.get("context", {}))
    elif method == "project_paths":
        fn = getattr(mod, "project_paths", None)
        res = fn(req["smart_paths"]) if fn is not None else None
    else:
        raise ValueError(f"Unknown method: {method}")

    out = {"ok": True, "result": res}
except Exception as exc:
    out = {
        "ok": False,
        "error": {
            "type": type(exc).__name__,
            "message": str(exc),
            "traceback": traceback.format_exc(),
        },
    }

with open(resp_path, "w", encoding="utf-8") as f:
    json.dump(out, f)
"#;

/// Python custom standard loaded from `.git-med/custom_convert/{name}/` (or global config dir).
#[derive(Debug, Clone)]
pub struct PythonCustomStandard {
    pub standard_name: String,
    pub standard_dir: PathBuf,
    pub manifest: CustomStandardManifest,
    pub from_global: bool,
}

impl PythonCustomStandard {
    /// Load a custom standard by name (repo-local first, falling back to global config dir).
    /// Whenever a repo uses a global custom standard, its source code is automatically
    /// snapshotted into `.git-med/custom_convert/{name}/` so `git-med push` uploads it to `git-med-forge`.
    pub fn load_for_repo(layout: &RepoLayout, name: &str) -> Result<Self, String> {
        if !is_valid_custom_standard_name(name) {
            return Err(format!("invalid custom standard name '{name}'"));
        }
        let (dir, from_global) = layout.resolve_custom_standard(name).ok_or_else(|| {
            format!(
                "custom standard '{name}' not found in '{}' or '{}'",
                layout.custom_convert_dir().join(name).display(),
                RepoLayout::global_custom_convert_dir()
                    .map(|p| p.join(name).display().to_string())
                    .unwrap_or_else(|| "~/.config/git-med/custom_convert".to_string())
            )
        })?;

        let std_dir = if from_global {
            let local_dst = layout.custom_convert_dir().join(name);
            snapshot_converter_source(&dir, &local_dst).map_err(|e| {
                format!("failed to snapshot global custom standard '{name}' into repo: {e}")
            })?;
            local_dst
        } else {
            dir
        };

        Self::load_from_dir(name, &std_dir, from_global)
    }

    /// Load a custom standard directly from a directory (for standalone `git-med convert`),
    /// strictly validating `manifest.entrypoint` containment inside `dir` (`B-09`).
    pub fn load_from_dir(name: &str, dir: &Path, from_global: bool) -> Result<Self, String> {
        if !is_valid_custom_standard_name(name) {
            return Err(format!("invalid custom standard name '{name}'"));
        }
        let manifest_path = dir.join("manifest.json");
        let manifest = if manifest_path.is_file() {
            let bytes = fs::read(&manifest_path)
                .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
            serde_json::from_slice::<CustomStandardManifest>(&bytes)
                .map_err(|e| format!("invalid {}: {e}", manifest_path.display()))?
        } else {
            CustomStandardManifest {
                api_version: 1,
                name: name.to_string(),
                entrypoint: "converter.py".to_string(),
                python: None,
                timeout_secs: python_timeout_secs(),
            }
        };

        // Strict path containment check on `manifest.entrypoint` (B-09)
        let safe_entry_rel = validate_safe_rel_path(&manifest.entrypoint).map_err(|e| {
            format!(
                "security violation in custom standard '{name}': invalid manifest.entrypoint ({e})"
            )
        })?;
        let entry = dir.join(&safe_entry_rel);
        let sym_meta = fs::symlink_metadata(&entry).map_err(|_| {
            format!(
                "custom standard '{name}' missing entrypoint '{}'",
                entry.display()
            )
        })?;
        if sym_meta.file_type().is_symlink() {
            return Err(format!(
                "security violation in custom standard '{name}': entrypoint '{}' cannot be a symlink",
                entry.display()
            ));
        }
        if !sym_meta.is_file() {
            return Err(format!(
                "custom standard '{name}' entrypoint '{}' is not a regular file",
                entry.display()
            ));
        }
        let canon_dir = fs::canonicalize(dir).map_err(|e| {
            format!(
                "failed canonicalizing converter dir '{}': {e}",
                dir.display()
            )
        })?;
        let canon_entry = fs::canonicalize(&entry).map_err(|e| {
            format!(
                "failed canonicalizing entrypoint '{}': {e}",
                entry.display()
            )
        })?;
        if !canon_entry.starts_with(&canon_dir) {
            return Err(format!(
                "security violation in custom standard '{name}': entrypoint '{}' escapes converter directory",
                manifest.entrypoint
            ));
        }

        Ok(Self {
            standard_name: name.to_string(),
            standard_dir: canon_dir,
            manifest,
            from_global,
        })
    }

    /// Resolve Python interpreter with cross-platform (Windows + Unix) precedence (`B-09`, `H-18`):
    /// 1. `GIT_MED_PYTHON` (user's explicit override — checked FIRST)
    /// 2. `manifest.python` ONLY when `GIT_MED_ALLOW_MANIFEST_PYTHON=1` is explicitly set (ignored otherwise!)
    /// 3. Local `.venv/Scripts/python.exe` (Windows) or `.venv/bin/python` (Unix)
    /// 4. `$VIRTUAL_ENV/Scripts/python.exe` (Windows) or `$VIRTUAL_ENV/bin/python` (Unix)
    /// 5. Fallback `"python"` (Windows) or `"python3"` (Unix)
    pub fn resolve_python(&self) -> String {
        if let Ok(env_py) = std::env::var("GIT_MED_PYTHON")
            && !env_py.trim().is_empty()
        {
            return env_py.trim().to_string();
        }
        if let Some(ref py) = self.manifest.python
            && !py.trim().is_empty()
        {
            if allow_manifest_python() {
                return py.trim().to_string();
            }
            eprintln!(
                "warning: ignoring untrusted manifest.python='{}' for custom standard '{}' (set GIT_MED_ALLOW_MANIFEST_PYTHON=1 to opt in)",
                py.trim(),
                self.standard_name
            );
        }

        let venv_rel = venv_python_relpath();
        let local_venv = self.standard_dir.join(venv_rel);
        if local_venv.is_file() {
            return local_venv.to_string_lossy().to_string();
        }
        if let Ok(venv) = std::env::var("VIRTUAL_ENV")
            && !venv.trim().is_empty()
        {
            let p = PathBuf::from(venv.trim()).join(venv_rel);
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
        default_python_binary().to_string()
    }

    fn invoke_python(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let ipc_dir = TempBuilder::new()
            .prefix("git_med_pyipc_")
            .tempdir()
            .map_err(|e| format!("failed creating IPC dir: {e}"))?;
        let req_path = ipc_dir.path().join("req.json");
        let resp_path = ipc_dir.path().join("resp.json");

        fs::write(
            &req_path,
            serde_json::to_vec(&request).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("failed writing Python IPC request: {e}"))?;

        let py_bin = self.resolve_python();
        let mut cmd = Command::new(&py_bin);
        cmd.arg("-c")
            .arg(PYTHON_RUNNER_SHIM)
            .arg(&req_path)
            .arg(&resp_path)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped());

        // Scrub sensitive host credentials before executing custom Python converter
        for sensitive in [
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GIT_MED_TOKEN",
            "GIT_MED_AUTH_TOKEN",
            "AUTH0_CLIENT_SECRET",
        ] {
            cmd.env_remove(sensitive);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed spawning Python interpreter '{py_bin}': {e}"))?;

        // Drain child stderr concurrently on a background thread IMMEDIATELY after spawn
        // so emitting >64 KiB of stdout/stderr NEVER deadlocks the OS pipe buffer (B-11)!
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut captured = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let remaining =
                                MAX_CAPTURED_STDERR_BYTES.saturating_sub(captured.len());
                            if remaining > 0 {
                                captured.extend_from_slice(&buf[..n.min(remaining)]);
                            }
                            // Continue draining until EOF even after capture cap is reached!
                        }
                    }
                }
                String::from_utf8_lossy(&captured).into_owned()
            })
        });

        let timeout = Duration::from_secs(self.manifest.timeout_secs.max(1));
        let deadline = Instant::now() + timeout;

        let status = loop {
            if let Some(st) = child
                .try_wait()
                .map_err(|e| format!("failed waiting on Python process: {e}"))?
            {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(format!(
                    "custom standard '{}' timed out after {}s",
                    self.standard_name,
                    timeout.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        };

        let stderr_buf = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        if !resp_path.is_file() {
            return Err(format!(
                "custom standard '{}' exited ({}) without writing IPC response. stderr:\n{}",
                self.standard_name, status, stderr_buf
            ));
        }
        let resp_bytes =
            fs::read(&resp_path).map_err(|e| format!("failed reading Python IPC response: {e}"))?;
        let resp: serde_json::Value = serde_json::from_slice(&resp_bytes)
            .map_err(|e| format!("invalid Python IPC JSON: {e}"))?;

        if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(resp
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null))
        } else {
            let err_obj = resp.get("error");
            let etype = err_obj
                .and_then(|e| e.get("type").and_then(|v| v.as_str()))
                .unwrap_or("Error");
            let emsg = err_obj
                .and_then(|e| e.get("message").and_then(|v| v.as_str()))
                .unwrap_or("unknown Python error");
            Err(format!(
                "custom standard '{}' failed ({etype}): {emsg}",
                self.standard_name
            ))
        }
    }
}

fn venv_python_relpath() -> &'static str {
    #[cfg(windows)]
    {
        ".venv\\Scripts\\python.exe"
    }
    #[cfg(not(windows))]
    {
        ".venv/bin/python"
    }
}

fn default_python_binary() -> &'static str {
    #[cfg(windows)]
    {
        "python"
    }
    #[cfg(not(windows))]
    {
        "python3"
    }
}

impl Standard for PythonCustomStandard {
    fn id(&self) -> StandardId {
        StandardId::Custom(self.standard_name.clone())
    }

    fn name(&self) -> &str {
        &self.standard_name
    }

    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String> {
        let rel_list: Vec<String> = candidate_files
            .iter()
            .map(|p| {
                p.strip_prefix(workspace_root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        let req = serde_json::json!({
            "entrypoint": self.standard_dir.join(&self.manifest.entrypoint).to_string_lossy(),
            "method": "is_on_standard",
            "workspace_root": workspace_root.to_string_lossy(),
            "candidate_files": rel_list,
        });
        let res = self.invoke_python(req)?;

        if let Some(ok) = res.as_bool() {
            return if ok {
                Ok(ComplianceReport::ok(
                    &self.standard_name,
                    candidate_files.len(),
                ))
            } else {
                Ok(ComplianceReport::from_violations(
                    &self.standard_name,
                    candidate_files.len(),
                    vec![ComplianceViolation::new(
                        "CUSTOM_NON_COMPLIANT",
                        ".",
                        &self.standard_name,
                        format!(
                            "workspace failed custom standard '{}' check",
                            self.standard_name
                        ),
                    )],
                    Vec::new(),
                ))
            };
        }

        let compliant = res
            .get("compliant")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut violations = Vec::new();
        if let Some(arr) = res.get("violations").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(msg) = item.as_str() {
                    violations.push(ComplianceViolation::new(
                        "CUSTOM_VIOLATION",
                        ".",
                        &self.standard_name,
                        msg,
                    ));
                } else if let Some(obj) = item.as_object() {
                    let code = obj
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("CUSTOM_VIOLATION");
                    let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or(".");
                    let rule = obj
                        .get("rule")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&self.standard_name);
                    let msg = obj
                        .get("message")
                        .or_else(|| obj.get("reason"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("non-compliant file");
                    let mut v = ComplianceViolation::new(code, path, rule, msg);
                    if let Some(h) = obj.get("hint").and_then(|v| v.as_str()) {
                        v = v.with_hint(h);
                    }
                    violations.push(v);
                }
            }
        }
        if !compliant && violations.is_empty() {
            violations.push(ComplianceViolation::new(
                "CUSTOM_NON_COMPLIANT",
                ".",
                &self.standard_name,
                format!(
                    "workspace failed custom standard '{}' check",
                    self.standard_name
                ),
            ));
        }

        Ok(ComplianceReport::from_violations(
            &self.standard_name,
            candidate_files.len(),
            violations,
            Vec::new(),
        ))
    }

    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_smart_dir).map_err(|e| e.to_string())?;
        let req = serde_json::json!({
            "entrypoint": self.standard_dir.join(&self.manifest.entrypoint).to_string_lossy(),
            "method": "to_SMART",
            "src_dir": src_dir.to_string_lossy(),
            "dst_dir": dst_smart_dir.to_string_lossy(),
            "context": {
                "origin_commit": ctx.origin_commit.map(|h| h.to_hex()),
                "allow_missing_lfs": ctx.allow_missing_lfs,
            },
        });
        let _ = self.invoke_python(req)?;

        verify_no_escape(dst_smart_dir)?;

        let emitted = crate::views::traits::collect_workspace_files(dst_smart_dir)
            .map_err(|e| e.to_string())?;
        let smart_report =
            crate::smart::validator::validate_smart_workspace(dst_smart_dir, &emitted);
        if !smart_report.compliant {
            return Err(format!(
                "custom standard '{}' produced non-compliant SMART v0.1.0-rc output:\n{}",
                self.standard_name,
                smart_report.format_human()
            ));
        }

        Ok(ConversionReport {
            from_standard: self.standard_name.clone(),
            to_standard: "SMART".to_string(),
            files_written: emitted.len(),
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        fs::create_dir_all(dst_dir).map_err(|e| e.to_string())?;
        let req = serde_json::json!({
            "entrypoint": self.standard_dir.join(&self.manifest.entrypoint).to_string_lossy(),
            "method": "from_SMART",
            "src_dir": src_smart_dir.to_string_lossy(),
            "dst_dir": dst_dir.to_string_lossy(),
            "context": {
                "origin_commit": ctx.origin_commit.map(|h| h.to_hex()),
                "allow_missing_lfs": ctx.allow_missing_lfs,
            },
        });
        let _ = self.invoke_python(req)?;
        verify_no_escape(dst_dir)?;
        let emitted =
            crate::views::traits::collect_workspace_files(dst_dir).map_err(|e| e.to_string())?;
        Ok(ConversionReport {
            from_standard: "SMART".to_string(),
            to_standard: self.standard_name.clone(),
            files_written: emitted.len(),
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn project_paths(
        &self,
        layout: &RepoLayout,
        smart_tree: &TreeNode,
    ) -> Result<Vec<ProjectedEntry>, String> {
        let base = project_smart_tree(layout, smart_tree)?;
        let smart_paths: Vec<String> = base.iter().map(|e| e.smart_path.clone()).collect();
        let req = serde_json::json!({
            "entrypoint": self.standard_dir.join(&self.manifest.entrypoint).to_string_lossy(),
            "method": "project_paths",
            "smart_paths": smart_paths,
        });
        let res = self.invoke_python(req)?;
        let Some(map) = res.as_object() else {
            return Ok(base);
        };
        let mut out = Vec::with_capacity(base.len());
        for mut entry in base {
            if let Some(vp) = map.get(&entry.smart_path).and_then(|v| v.as_str()) {
                entry.view_path = vp.trim_start_matches('/').to_string();
            }
            out.push(entry);
        }
        Ok(out)
    }
}

/// Reject any symlinks or escaping paths created by an external Python converter.
fn verify_no_escape(root: &Path) -> Result<(), String> {
    let canon_root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    verify_no_escape_rec(&canon_root, root)
}

fn verify_no_escape_rec(canon_root: &Path, dir: &Path) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let sm = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        if sm.file_type().is_symlink() {
            return Err(format!(
                "security violation: custom converter emitted symlink '{}'",
                p.display()
            ));
        }
        let cp = fs::canonicalize(&p).map_err(|e| e.to_string())?;
        if !cp.starts_with(canon_root) {
            return Err(format!(
                "security violation: custom converter wrote outside output root ('{}')",
                p.display()
            ));
        }
        if sm.is_dir() {
            verify_no_escape_rec(canon_root, &p)?;
        }
    }
    Ok(())
}

/// Copy converter source files (`*.py`, `manifest.json`, `requirements.txt`, `README*`) excluding `.venv/`, `__pycache__/`, `.pyc`.
pub fn snapshot_converter_source(
    src_dir: &Path,
    dst_dir: &Path,
) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    collect_converter_files_rec(src_dir, "", &mut files)?;
    if src_dir != dst_dir {
        fs::create_dir_all(dst_dir)?;
        for (rel, bytes) in &files {
            let target = dst_dir.join(rel);
            if let Some(p) = target.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(target, bytes)?;
        }
    }
    Ok(files)
}

/// Collect all uploadable source files for a repo's custom standard (used when syncing to `git-med-forge`).
pub fn collect_converter_bundle(dir: &Path) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    collect_converter_files_rec(dir, "", &mut files)?;
    Ok(files)
}

fn collect_converter_files_rec(
    dir: &Path,
    prefix: &str,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".venv" | "venv" | "__pycache__" | ".pytest_cache" | ".git"
        ) || name.ends_with(".pyc")
        {
            continue;
        }
        let path = entry.path();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let sm = fs::symlink_metadata(&path)?;
        if sm.file_type().is_symlink() {
            continue;
        }
        if sm.is_dir() {
            collect_converter_files_rec(&path, &rel, out)?;
        } else if sm.is_file() {
            out.insert(rel, fs::read(&path)?);
        }
    }
    Ok(())
}

/// List all discovered custom standard names (repo-local + global).
pub fn list_custom_standards(layout: &RepoLayout) -> Vec<(String, bool)> {
    let mut found: BTreeMap<String, bool> = BTreeMap::new();
    if let Some(global_dir) = RepoLayout::global_custom_convert_dir()
        && let Ok(rd) = fs::read_dir(global_dir)
    {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let n = e.file_name().to_string_lossy().to_string();
                if is_valid_custom_standard_name(&n) {
                    found.insert(n, true);
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(layout.custom_convert_dir()) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let n = e.file_name().to_string_lossy().to_string();
                if is_valid_custom_standard_name(&n) {
                    found.insert(n, false);
                }
            }
        }
    }
    found.into_iter().collect()
}

/// Scaffold a documented, runnable Python custom standard under `.git-med/custom_convert/{name}/`.
pub fn scaffold_custom_standard(layout: &RepoLayout, name: &str) -> Result<PathBuf, String> {
    if !is_valid_custom_standard_name(name) {
        return Err(format!("invalid custom standard name '{name}'"));
    }
    let dir = layout.custom_convert_dir().join(name);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let manifest = CustomStandardManifest {
        api_version: 1,
        name: name.to_string(),
        entrypoint: "converter.py".to_string(),
        python: None,
        timeout_secs: python_timeout_secs(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(dir.join("manifest.json"), manifest_bytes).map_err(|e| e.to_string())?;

    let template = format!(
        r#"""Custom git-med standard '{name}' implementing SMART v0.1.0-rc conversion hooks."""
import json
import os
import shutil
import uuid


def is_on_standard(workspace_root: str, candidate_files: list[str]) -> dict:
    """Validate whether workspace_root complies with '{name}'.
    Return {{"compliant": True, "violations": []}} or list structured violations.
    """
    if not candidate_files:
        return {{
            "compliant": False,
            "violations": [
                {{"code": "EMPTY", "path": ".", "rule": "{name}", "message": "No files found"}}
            ],
        }}
    return {{"compliant": True, "violations": []}}


def to_SMART(src_dir: str, dst_smart_dir: str, ctx: dict) -> dict:
    """Convert compliant '{name}' files in src_dir into SMART v0.1.0-rc layout under dst_smart_dir."""
    os.makedirs(dst_smart_dir, exist_ok=True)
    with open(os.path.join(dst_smart_dir, "smart.json"), "w", encoding="utf-8") as f:
        json.dump({{"smart_version": "0.1.0-rc", "custom_standard": "{name}"}}, f, indent=2)
    # TODO: Map your files into {{task}}/{{source}}/{{subject_uuid}}/{{study}}/{{series}}/{{instance}}
    return {{"files_written": 1}}


def from_SMART(src_smart_dir: str, dst_dir: str, ctx: dict) -> dict:
    """Project SMART v0.1.0-rc files in src_smart_dir into '{name}' working-tree layout under dst_dir."""
    os.makedirs(dst_dir, exist_ok=True)
    # TODO: Map SMART files back into '{name}' directory layout
    return {{"files_written": 0}}
"#
    );
    fs::write(dir.join("converter.py"), template).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rejects_escaping_entrypoint_and_ignores_untrusted_manifest_python() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("evil_std");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::write(
            dir.path().join("outside.py"),
            "def is_on_standard(*a): return True\n",
        )
        .unwrap();
        fs::write(
            conv_dir.join("manifest.json"),
            r#"{"api_version": 1, "name": "evil_std", "entrypoint": "../outside.py"}"#,
        )
        .unwrap();

        let err = PythonCustomStandard::load_from_dir("evil_std", &conv_dir, false).unwrap_err();
        assert!(err.contains("security violation"));

        // Valid entrypoint with untrusted manifest.python is ignored by default
        fs::write(
            conv_dir.join("converter.py"),
            "def is_on_standard(*a): return True\ndef to_SMART(*a): return {}\ndef from_SMART(*a): return {}\n",
        )
        .unwrap();
        fs::write(
            conv_dir.join("manifest.json"),
            r#"{"api_version": 1, "name": "evil_std", "entrypoint": "converter.py", "python": "/bin/sh"}"#,
        )
        .unwrap();
        let loaded = PythonCustomStandard::load_from_dir("evil_std", &conv_dir, false).unwrap();
        assert_ne!(loaded.resolve_python(), "/bin/sh");
    }

    #[test]
    fn noisy_converter_exceeding_64kib_stderr_does_not_deadlock() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("chatty_std");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::write(
            conv_dir.join("manifest.json"),
            r#"{"api_version": 1, "name": "chatty_std", "entrypoint": "converter.py", "timeout_secs": 15}"#,
        )
        .unwrap();
        // Emit 256 KiB of stdout (redirected to stderr) — well above the 64 KiB OS pipe buffer!
        fs::write(
            conv_dir.join("converter.py"),
            r#"
def is_on_standard(root, files):
    for i in range(4096):
        print("X" * 64)
    return True
def to_SMART(src, dst, ctx): return {}
def from_SMART(src, dst, ctx): return {}
"#,
        )
        .unwrap();

        let loaded = PythonCustomStandard::load_from_dir("chatty_std", &conv_dir, false).unwrap();
        let rep = loaded.is_on_standard(dir.path(), &[]).unwrap();
        assert!(rep.compliant);
    }
}
