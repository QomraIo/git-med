use crate::remote::pkt_line::{self, PktLine};
use crate::remote::types::{RefAdvertisement, RemoteError, RemoteRef, ServerCapabilities};
use crate::storage::hash::ObjectHash;

#[derive(Debug)]
pub enum DiscoveryHeader {
    Version2(ServerCapabilities),
    Version1(RefAdvertisement),
}

pub fn parse_initial_advertisement(packets: &[PktLine]) -> Result<DiscoveryHeader, RemoteError> {
    if packets.is_empty() {
        return Err(RemoteError::Protocol("empty response from remote git server".into()));
    }
    let first_line = packets[0]
        .as_trimmed_str()
        .ok_or_else(|| RemoteError::Protocol("initial packet is not valid text".into()))?;

    if first_line.starts_with("version 2") {
        let caps = parse_v2_capabilities(&packets[1..])?;
        caps.verify_dual_hash_compat()?;
        return Ok(DiscoveryHeader::Version2(caps));
    }
    if first_line.starts_with("# service=git-upload-pack") {
        let adv = parse_v1_advertisement(packets, "git-upload-pack")?;
        adv.capabilities.verify_dual_hash_compat()?;
        return Ok(DiscoveryHeader::Version1(adv));
    }
    if first_line.starts_with("# service=git-receive-pack") {
        let adv = parse_v1_advertisement(packets, "git-receive-pack")?;
        adv.capabilities.verify_dual_hash_compat()?;
        return Ok(DiscoveryHeader::Version1(adv));
    }

    Err(RemoteError::Protocol(format!(
        "unrecognized remote git service announcement: '{first_line}'"
    )))
}

fn parse_v2_capabilities(packets: &[PktLine]) -> Result<ServerCapabilities, RemoteError> {
    let mut cap_strings = Vec::new();
    for pkt in packets {
        if pkt.is_flush() {
            break;
        }
        if let Some(s) = pkt.as_trimmed_str() {
            if !s.is_empty() {
                cap_strings.push(s.to_string());
            }
        }
    }
    let slices: Vec<&str> = cap_strings.iter().map(String::as_str).collect();
    Ok(ServerCapabilities::parse(&slices))
}

pub fn build_v2_ls_refs_request() -> Result<Vec<u8>, RemoteError> {
    let mut body = Vec::new();
    body.extend_from_slice(&pkt_line::encode_str("command=ls-refs\n")?);
    body.extend_from_slice(&pkt_line::encode_str("agent=git-med/0.2.0\n")?);
    body.extend_from_slice(pkt_line::encode_delim());
    body.extend_from_slice(&pkt_line::encode_str("symrefs\n")?);
    body.extend_from_slice(&pkt_line::encode_str("peel\n")?);
    body.extend_from_slice(pkt_line::encode_flush());
    Ok(body)
}

pub fn parse_v2_ls_refs_response(
    capabilities: ServerCapabilities,
    packets: &[PktLine],
) -> Result<RefAdvertisement, RemoteError> {
    let mut refs = Vec::new();
    let mut default_branch = None;

    for pkt in packets {
        if pkt.is_flush() || pkt.is_response_end() {
            break;
        }
        let Some(line) = pkt.as_trimmed_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut tokens = line.split_whitespace();
        let hash_str = tokens
            .next()
            .ok_or_else(|| RemoteError::Protocol("missing hash in ls-refs line".into()))?;
        let ref_name = tokens
            .next()
            .ok_or_else(|| RemoteError::Protocol("missing ref name in ls-refs line".into()))?;
        let hash = ObjectHash::from_hex(hash_str)
            .map_err(|e| RemoteError::InvalidHash(format!("{e}: '{hash_str}'")))?;

        let mut symref_target = None;
        let mut peeled = None;
        for attr in tokens {
            if let Some(target) = attr.strip_prefix("symref-target:") {
                symref_target = Some(target.to_string());
                if ref_name == "HEAD" {
                    default_branch = Some(target.to_string());
                }
            } else if let Some(p_hex) = attr.strip_prefix("peeled:") {
                peeled = Some(
                    ObjectHash::from_hex(p_hex)
                        .map_err(|e| RemoteError::InvalidHash(format!("{e}: '{p_hex}'")))?,
                );
            }
        }
        refs.push(RemoteRef {
            name: ref_name.to_string(),
            hash,
            symref_target,
            peeled,
        });
    }

    Ok(RefAdvertisement {
        protocol_version: 2,
        service: "git-upload-pack".to_string(),
        capabilities,
        default_branch,
        refs,
    })
}

fn parse_v1_advertisement(
    packets: &[PktLine],
    service_name: &str,
) -> Result<RefAdvertisement, RemoteError> {
    if packets.len() < 2 || !packets[1].is_flush() {
        return Err(RemoteError::Protocol(
            "expected flush packet after Protocol v1 service header".into(),
        ));
    }
    let mut refs: Vec<RemoteRef> = Vec::new();
    let mut capabilities = ServerCapabilities::default();
    let mut default_branch = None;
    let mut is_first = true;

    for pkt in &packets[2..] {
        if pkt.is_flush() {
            break;
        }
        let Some(line_bytes) = pkt.as_bytes().filter(|b| !b.is_empty()) else {
            continue;
        };
        if is_first {
            is_first = false;
            let (ref_part, cap_part) = match line_bytes.iter().position(|&b| b == 0) {
                Some(idx) => (&line_bytes[..idx], Some(&line_bytes[idx + 1..])),
                None => (line_bytes, None),
            };
            if let Some(raw_caps) = cap_part {
                if let Ok(s) = std::str::from_utf8(raw_caps) {
                    let entries: Vec<&str> = s.split_whitespace().collect();
                    capabilities = ServerCapabilities::parse(&entries);
                    if let Some(t) = capabilities.symrefs.get("HEAD") {
                        default_branch = Some(t.clone());
                    }
                }
            }
            let ref_str = std::str::from_utf8(ref_part)
                .map_err(|e| RemoteError::Protocol(e.to_string()))?
                .trim();
            if let Some((h, name)) = ref_str.split_once(' ') {
                if name != "capabilities^{}" {
                    let hash = ObjectHash::from_hex(h)
                        .map_err(|e| RemoteError::InvalidHash(format!("{e}: '{h}'")))?;
                    let symref_target = capabilities.symrefs.get(name).cloned();
                    refs.push(RemoteRef {
                        name: name.to_string(),
                        hash,
                        symref_target,
                        peeled: None,
                    });
                }
            }
            continue;
        }

        let line_str = std::str::from_utf8(line_bytes)
            .map_err(|e| RemoteError::Protocol(e.to_string()))?
            .trim();
        if let Some((h, name)) = line_str.split_once(' ') {
            let hash = ObjectHash::from_hex(h)
                .map_err(|e| RemoteError::InvalidHash(format!("{e}: '{h}'")))?;
            if let Some(tag_name) = name.strip_suffix("^{}") {
                if let Some(last) = refs.iter_mut().find(|r| r.name == tag_name) {
                    last.peeled = Some(hash);
                }
            } else {
                let symref_target = capabilities.symrefs.get(name).cloned();
                refs.push(RemoteRef {
                    name: name.to_string(),
                    hash,
                    symref_target,
                    peeled: None,
                });
            }
        }
    }

    Ok(RefAdvertisement {
        protocol_version: 1,
        service: service_name.to_string(),
        capabilities,
        default_branch,
        refs,
    })
}
