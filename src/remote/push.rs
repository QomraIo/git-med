use std::io::Cursor;

use crate::core::env_config::USER_AGENT;
use crate::remote::pkt_line::{self, PktLine};
use crate::remote::types::{PushRefUpdateResult, RemoteError};
use crate::storage::hash::ObjectHash;

pub fn build_push_request(
    old_hash: Option<&ObjectHash>,
    new_hash: &ObjectHash,
    ref_name: &str,
    packfile_bytes: &[u8],
) -> Result<Vec<u8>, RemoteError> {
    let old_hex = old_hash
        .map(|h| h.to_hex())
        .unwrap_or_else(|| ObjectHash::ZERO.to_hex());
    let cmd_line = format!(
        "{} {} {}\0report-status side-band-64k agent={USER_AGENT}\n",
        old_hex,
        new_hash.to_hex(),
        ref_name
    );

    let mut body = Vec::new();
    body.extend_from_slice(&pkt_line::encode_bytes(cmd_line.as_bytes())?);
    body.extend_from_slice(pkt_line::encode_flush());
    body.extend_from_slice(packfile_bytes);
    Ok(body)
}

pub fn parse_push_response(bytes: &[u8]) -> Result<Vec<PushRefUpdateResult>, RemoteError> {
    let mut cursor = Cursor::new(bytes);
    let mut report_text = String::new();

    while let Some(pkt) = pkt_line::read_pkt_line(&mut cursor)? {
        match pkt {
            PktLine::Flush => break,
            PktLine::Data(data) if !data.is_empty() => match data[0] {
                1 => report_text.push_str(&String::from_utf8_lossy(&data[1..])),
                2 => {}
                3 => {
                    let msg = String::from_utf8_lossy(&data[1..]).trim().to_string();
                    return Err(RemoteError::Protocol(format!("remote push error: {msg}")));
                }
                _ => report_text.push_str(&String::from_utf8_lossy(&data)),
            },
            _ => {}
        }
    }

    let mut updates = Vec::new();
    for line in report_text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix("unpack ") {
            if rest.trim() != "ok" {
                return Err(RemoteError::Protocol(format!(
                    "remote unpack failed: {rest}"
                )));
            }
        } else if let Some(ref_name) = t.strip_prefix("ok ") {
            updates.push(PushRefUpdateResult {
                ref_name: ref_name.trim().to_string(),
                success: true,
                error: None,
            });
        } else if let Some(rest) = t.strip_prefix("ng ") {
            let (ref_name, err) = rest
                .split_once(' ')
                .map(|(r, e)| (r.trim().to_string(), Some(e.trim().to_string())))
                .unwrap_or_else(|| (rest.trim().to_string(), Some("rejected".to_string())));
            updates.push(PushRefUpdateResult {
                ref_name,
                success: false,
                error: err,
            });
        }
    }
    Ok(updates)
}
