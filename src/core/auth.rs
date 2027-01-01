use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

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
    if let Ok(custom) = env::var("GIT_MED_CREDENTIALS_FILE") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom.trim());
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    PathBuf::from(home).join(".git-med").join("credentials")
}

pub fn load_credentials() -> CredentialStore {
    let path = get_credentials_path();
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_credentials(store: &CredentialStore) -> Result<(), String> {
    let path = get_credentials_path();
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| e.to_string())
}

pub fn get_token_for_url(url: &str) -> Option<String> {
    if let Ok(tok) = env::var("GIT_MED_TOKEN").or_else(|_| env::var("GIT_MED_AUTH_TOKEN")) {
        if !tok.trim().is_empty() {
            return Some(tok.trim().to_string());
        }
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
        server = "http://localhost:8080".to_string();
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
        password = rpassword::read_password().unwrap_or_default().trim().to_string();
    }

    let login_url = format!("{}/api/v1/auth/login", server.trim_end_matches('/'));
    let u = username.clone();
    let p = password.clone();
    let res = crate::core::block_on(async move {
        let resp = reqwest::Client::new()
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
                println!("Logged in as {label} (JWT saved to {})", get_credentials_path().display());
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
        .unwrap_or_else(|| "http://localhost:8080".to_string());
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
        .unwrap_or_else(|| "http://localhost:8080".to_string());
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
