use std::io::Cursor;

use crate::remote::pkt_line::{self, PktLine};
use crate::remote::types::RemoteError;
use crate::storage::hash::ObjectHash;

pub struct DemuxedFetchResponse {
    pub packfile: Vec<u8>,
    pub shallow_commits: Vec<ObjectHash>,
}

/// Demultiplex a Git Smart HTTP upload-pack response (Protocol v1 or v2, side-band-64k or raw),
/// extracting both the binary `"PACK"` payload AND any server-advertised `shallow <oid>` boundaries.
pub fn demux_fetch_response(bytes: &[u8]) -> Result<DemuxedFetchResponse, RemoteError> {
    if bytes.starts_with(b"PACK") {
        return Ok(DemuxedFetchResponse {
            packfile: bytes.to_vec(),
            shallow_commits: Vec::new(),
        });
    }

    let mut cursor = Cursor::new(bytes);
    let mut packfile = Vec::new();
    let mut shallow_commits = Vec::new();
    let mut in_packfile_section = false;

    while let Some(pkt) = pkt_line::read_pkt_line(&mut cursor)
        .map_err(|e| RemoteError::PktLine(e.to_string()))?
    {
        match pkt {
            PktLine::Flush => {
                if in_packfile_section {
                    break;
                }
            }
            PktLine::Delim | PktLine::ResponseEnd => {
                in_packfile_section = false;
            }
            PktLine::Data(data) => {
                if data.is_empty() {
                    continue;
                }
                if in_packfile_section {
                    match data[0] {
                        1 => packfile.extend_from_slice(&data[1..]),
                        2 => {} // progress message on sideband channel 2
                        3 => {
                            let err = String::from_utf8_lossy(&data[1..]).trim().to_string();
                            return Err(RemoteError::Protocol(format!("remote error: {err}")));
                        }
                        _ => packfile.extend_from_slice(&data),
                    }
                    continue;
                }

                if let Ok(s) = std::str::from_utf8(&data) {
                    let t = s.trim();
                    if t == "packfile" {
                        in_packfile_section = true;
                        continue;
                    }
                    if t == "NAK" || t == "acknowledgments" || t == "shallow-info" || t.starts_with("ACK ") {
                        // In Protocol v1, raw or sideband pack data immediately follows `NAK`
                        if t == "NAK" {
                            let pos = cursor.position() as usize;
                            if pos < bytes.len() && bytes[pos..].starts_with(b"PACK") {
                                packfile.extend_from_slice(&bytes[pos..]);
                                break;
                            }
                            in_packfile_section = true;
                        }
                        continue;
                    }
                    if let Some(oid) = t.strip_prefix("shallow ") {
                        if let Ok(h) = ObjectHash::from_hex(oid.trim()) {
                            shallow_commits.push(h);
                        }
                        continue;
                    }
                    if let Some(err) = t.strip_prefix("ERR ") {
                        return Err(RemoteError::Protocol(err.trim().to_string()));
                    }
                }

                // Sideband channel 1/2/3 in v1 immediately after NAK
                match data[0] {
                    1 => {
                        in_packfile_section = true;
                        packfile.extend_from_slice(&data[1..]);
                    }
                    2 => {}
                    3 => {
                        let err = String::from_utf8_lossy(&data[1..]).trim().to_string();
                        return Err(RemoteError::Protocol(format!("remote error: {err}")));
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(DemuxedFetchResponse {
        packfile,
        shallow_commits,
    })
}
