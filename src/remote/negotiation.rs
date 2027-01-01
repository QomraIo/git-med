use crate::core::env_config::USER_AGENT;
use crate::remote::pkt_line;
use crate::remote::types::RemoteError;
use crate::storage::hash::ObjectHash;

/// Build Git Protocol v2 fetch negotiation request with optional `haves`, `shallows`, and `deepen <n>`.
pub fn build_v2_fetch_request(
    wants: &[ObjectHash],
    haves: &[ObjectHash],
    client_shallows: &[ObjectHash],
    depth: Option<usize>,
) -> Result<Vec<u8>, RemoteError> {
    let mut body = Vec::new();
    body.extend_from_slice(&pkt_line::encode_str("command=fetch\n")?);
    body.extend_from_slice(&pkt_line::encode_str(&format!("agent={USER_AGENT}\n"))?);
    body.extend_from_slice(pkt_line::encode_delim());
    body.extend_from_slice(&pkt_line::encode_str("side-band-64k\n")?);
    body.extend_from_slice(&pkt_line::encode_str("thin-pack\n")?);

    for s in client_shallows {
        body.extend_from_slice(&pkt_line::encode_str(&format!("shallow {}\n", s.to_hex()))?);
    }
    if let Some(d) = depth {
        body.extend_from_slice(&pkt_line::encode_str(&format!("deepen {d}\n"))?);
    }
    for want in wants {
        body.extend_from_slice(&pkt_line::encode_str(&format!("want {}\n", want.to_hex()))?);
    }
    for have in haves {
        body.extend_from_slice(&pkt_line::encode_str(&format!("have {}\n", have.to_hex()))?);
    }
    body.extend_from_slice(&pkt_line::encode_str("done\n")?);
    body.extend_from_slice(pkt_line::encode_flush());
    Ok(body)
}

/// Build Git Protocol v1 fetch negotiation request with optional `shallows` and `deepen <n>`.
pub fn build_v1_fetch_request(
    wants: &[ObjectHash],
    haves: &[ObjectHash],
    client_shallows: &[ObjectHash],
    depth: Option<usize>,
) -> Result<Vec<u8>, RemoteError> {
    if wants.is_empty() {
        return Ok(Vec::new());
    }
    let mut body = Vec::new();
    let first = format!(
        "want {} side-band-64k thin-pack agent={USER_AGENT}\n",
        wants[0].to_hex()
    );
    body.extend_from_slice(&pkt_line::encode_str(&first)?);
    for want in &wants[1..] {
        body.extend_from_slice(&pkt_line::encode_str(&format!("want {}\n", want.to_hex()))?);
    }
    for s in client_shallows {
        body.extend_from_slice(&pkt_line::encode_str(&format!("shallow {}\n", s.to_hex()))?);
    }
    if let Some(d) = depth {
        body.extend_from_slice(&pkt_line::encode_str(&format!("deepen {d}\n"))?);
    }
    body.extend_from_slice(pkt_line::encode_flush());
    for have in haves {
        body.extend_from_slice(&pkt_line::encode_str(&format!("have {}\n", have.to_hex()))?);
    }
    body.extend_from_slice(&pkt_line::encode_str("done\n")?);
    Ok(body)
}
