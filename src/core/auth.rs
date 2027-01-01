use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tempfile::Builder as TempBuilder;

use crate::core::env_config::{build_http_client, default_base_url, qomra_home};
use crate::core::remote::extract_server_origin;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerCredential {
    pub username: String,
    pub token: String,
    pub token_type: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CredentialStore {
    #[serde(default)]
    pub servers: HashMap<String, ServerCredential>,
}

pub fn get_credentials_path() -> PathBuf {
    if let Ok(custom) = env::var("GIT_MED_CREDENTIALS_FILE")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom.trim());
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".git-med").join("credentials");
    }
    if let Some(qh) = qomra_home() {
        return qh.join("credentials");
    }
    env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".git-med")
        .join("credentials")
}

pub fn load_credentials() -> CredentialStore {
    let path = get_credentials_path();
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Atomically persist `store` to `path` with strict owner-only permissions on Unix
/// (`0o700` on private credential directory, `0o600` on the credentials file before writing secrets, `H-15`).
pub fn save_credentials_to(path: &Path, store: &CredentialStore) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    let parent_existed = parent.exists();
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_private_dir = !parent_existed
            || parent
                .file_name()
                .is_some_and(|n| n == ".git-med" || n == ".qomra_home");
        if is_private_dir {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("failed setting 0700 on {}: {e}", parent.display()))?;
        }
    }

    let json = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    let mut tmp = TempBuilder::new()
        .prefix(".credentials.tmp.")
        .tempfile_in(parent)
        .map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed setting 0600 on credentials temp file: {e}"))?;
    }

    tmp.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}

pub fn save_credentials(store: &CredentialStore) -> Result<(), String> {
    let path = get_credentials_path();
    save_credentials_to(&path, store)
}

pub fn get_token_for_url(url: &str) -> Option<String> {
    if let Ok(tok) = env::var("GIT_MED_TOKEN").or_else(|_| env::var("GIT_MED_AUTH_TOKEN"))
        && !tok.trim().is_empty()
    {
        return Some(tok.trim().to_string());
    }
    let store = load_credentials();
    let origin = extract_server_origin(url);
    store
        .servers
        .get(&origin)
        .or_else(|| store.servers.get(&format!("{origin}/")))
        .map(|c| c.token.clone())
}

pub fn save_token_for_server(server_url: &str, username: &str, token: &str) -> Result<(), String> {
    let mut store = load_credentials();
    let origin = extract_server_origin(server_url);
    store.servers.insert(
        origin,
        ServerCredential {
            username: username.to_string(),
            token: token.to_string(),
            token_type: "Bearer".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
        },
    );
    save_credentials(&store)
}

pub fn remove_token_for_server(server_url: &str) -> Result<bool, String> {
    let mut store = load_credentials();
    let origin = extract_server_origin(server_url);
    let removed = store.servers.remove(&origin).is_some()
        || store.servers.remove(&format!("{origin}/")).is_some();
    save_credentials(&store)?;
    Ok(removed)
}

/// JWT-only login (`git-med login --server <url> --username <email_or_handle> --password <pw>` or `--jwt <token>`).
pub fn login_cli(args: &[String]) {
    let mut server = String::new();
    let mut username = String::new();
    let mut password = String::new();
    let mut direct_jwt = String::new();

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--server" | "-s" if i + 1 < args.len() => {
                server = args[i + 1].clone();
                i += 2;
            }
            "--username" | "-u" if i + 1 < args.len() => {
                username = args[i + 1].clone();
                i += 2;
            }
            "--password" | "-p" if i + 1 < args.len() => {
                password = args[i + 1].clone();
                i += 2;
            }
            "--jwt" | "--token" | "-t" if i + 1 < args.len() => {
                direct_jwt = args[i + 1].clone();
                i += 2;
            }
            _ => i += 1,
        }
    }

    if server.is_empty() {
        server = default_base_url();
    }

    if !direct_jwt.is_empty() {
        let user_label = if username.is_empty() {
            "jwt-user".to_string()
        } else {
            username
        };
        if let Err(e) = save_token_for_server(&server, &user_label, &direct_jwt) {
            eprintln!("git-med login failed: {e}");
            std::process::exit(1);
        }
        println!("Saved JWT credential for {} at {}", user_label, server);
        return;
    }

    if username.is_empty() {
        print!("Email or @handle: ");
        let _ = io::stdout().flush();
        let _ = io::stdin().read_line(&mut username);
        username = username.trim().to_string();
    }
    if password.is_empty() {
        print!("Password: ");
        let _ = io::stdout().flush();
        password = rpassword::read_password()
            .unwrap_or_default()
            .trim()
            .to_string();
    }

    let login_url = format!("{}/api/v1/auth/login", server.trim_end_matches('/'));
    let u = username.clone();
    let p = password.clone();
    let res = crate::core::block_on(async move {
        let resp = build_http_client()
            .post(&login_url)
            .json(&serde_json::json!({ "username": u, "password": p }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let val: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("login failed")
                .to_string());
        }
        let tok = val
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing JWT access_token in response".to_string())?
            .to_string();
        let handle = val
            .get("user")
            .and_then(|u| u.get("handle"))
            .and_then(|v| v.as_str())
            .map(String::from);
        Ok((tok, handle))
    });

    match res {
        Ok((jwt, handle)) => {
            let label = handle.unwrap_or(username);
            if let Err(e) = save_token_for_server(&server, &label, &jwt) {
                eprintln!("warning: failed to save credentials: {e}");
            } else {
                println!(
                    "Logged in as {label} (JWT saved to {})",
                    get_credentials_path().display()
                );
            }
        }
        Err(e) => {
            eprintln!("git-med login failed: {e}");
            std::process::exit(1);
        }
    }
}

pub fn logout_cli(args: &[String]) {
    let server = args
        .iter()
        .skip(2)
        .find(|s| !s.starts_with('-'))
        .cloned()
        .unwrap_or_else(default_base_url);
    match remove_token_for_server(&server) {
        Ok(true) => println!("Logged out from {server}"),
        Ok(false) => println!("No stored credentials for {server}"),
        Err(e) => eprintln!("git-med logout failed: {e}"),
    }
}

pub fn whoami_cli(args: &[String]) {
    let server = args
        .iter()
        .skip(2)
        .find(|s| !s.starts_with('-'))
        .cloned()
        .unwrap_or_else(default_base_url);
    let origin = extract_server_origin(&server);
    let store = load_credentials();
    if let Some(cred) = store
        .servers
        .get(&origin)
        .or_else(|| store.servers.get(&format!("{origin}/")))
    {
        println!("{} ({})", cred.username, origin);
    } else {
        println!("Not logged in to {origin}");
    }
}
