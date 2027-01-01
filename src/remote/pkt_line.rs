use std::io::{self, Read};

use crate::remote::types::RemoteError;

pub const FLUSH_PKT: &[u8; 4] = b"0000";
pub const DELIM_PKT: &[u8; 4] = b"0001";
pub const RESPONSE_END_PKT: &[u8; 4] = b"0002";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PktLine {
    Flush,
    Delim,
    ResponseEnd,
    Data(Vec<u8>),
}

impl PktLine {
    pub fn is_flush(&self) -> bool {
        matches!(self, Self::Flush)
    }

    pub fn is_delim(&self) -> bool {
        matches!(self, Self::Delim)
    }

    pub fn is_response_end(&self) -> bool {
        matches!(self, Self::ResponseEnd)
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Data(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_trimmed_str(&self) -> Option<&str> {
        self.as_bytes()
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(|s| s.trim_end_matches(&['\r', '\n'][..]))
    }
}

pub fn encode_flush() -> &'static [u8] {
    FLUSH_PKT
}

pub fn encode_delim() -> &'static [u8] {
    DELIM_PKT
}

pub fn encode_bytes(payload: &[u8]) -> Result<Vec<u8>, RemoteError> {
    let total = payload.len() + 4;
    if total > 65520 {
        return Err(RemoteError::PktLine(format!(
            "pkt-line payload too large ({total} bytes)"
        )));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(format!("{total:04x}").as_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn encode_str(s: &str) -> Result<Vec<u8>, RemoteError> {
    encode_bytes(s.as_bytes())
}

pub fn read_pkt_line<R: Read>(reader: &mut R) -> io::Result<Option<PktLine>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let hex = std::str::from_utf8(&len_buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid pkt-line hex length"))?;
    let len = usize::from_str_radix(hex, 16)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("bad pkt-line len '{hex}'")))?;

    match len {
        0 => Ok(Some(PktLine::Flush)),
        1 => Ok(Some(PktLine::Delim)),
        2 => Ok(Some(PktLine::ResponseEnd)),
        3 => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid pkt-line length 3")),
        n => {
            let mut data = vec![0u8; n - 4];
            reader.read_exact(&mut data)?;
            Ok(Some(PktLine::Data(data)))
        }
    }
}

pub fn decode_pkt_lines(bytes: &[u8]) -> Result<Vec<PktLine>, String> {
    let mut cursor = io::Cursor::new(bytes);
    let mut out = Vec::new();
    while let Some(pkt) = read_pkt_line(&mut cursor).map_err(|e| e.to_string())? {
        out.push(pkt);
    }
    Ok(out)
}
