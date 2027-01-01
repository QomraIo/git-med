//! Canonical Git pkt-line encoder/decoder shared by `git-med` and `git-med-forge`.
//! Strictly enforces the Git wire maximum (`MAX_PKT_LEN = 65520`, `MAX_PAYLOAD_LEN = 65516`).

use std::fmt;
use std::io::{self, Read, Write};

use crate::remote::types::RemoteError;

pub const MAX_PKT_LEN: usize = 65520;
pub const MAX_PAYLOAD_LEN: usize = MAX_PKT_LEN - 4; // 65516

pub const FLUSH_PKT: &[u8; 4] = b"0000";
pub const DELIM_PKT: &[u8; 4] = b"0001";
pub const RESPONSE_END_PKT: &[u8; 4] = b"0002";

/// Structured error returned by pkt-line encoding/decoding.
#[derive(Debug)]
pub enum PktLineError {
    PayloadTooLarge(usize),
    InvalidLength(usize),
    InvalidHexDigits(String),
    Io(io::Error),
    UnexpectedEof,
}

impl fmt::Display for PktLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge(len) => write!(
                f,
                "pkt-line payload length {len} exceeds maximum {MAX_PAYLOAD_LEN}"
            ),
            Self::InvalidLength(len) => write!(f, "invalid pkt-line length {len}"),
            Self::InvalidHexDigits(s) => {
                write!(f, "invalid hex digits in pkt-line header: '{s}'")
            }
            Self::Io(e) => write!(f, "pkt-line I/O error: {e}"),
            Self::UnexpectedEof => write!(f, "unexpected EOF while reading pkt-line"),
        }
    }
}

impl std::error::Error for PktLineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for PktLineError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<PktLineError> for RemoteError {
    fn from(e: PktLineError) -> Self {
        Self::PktLine(e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PktLine {
    /// `0000` (FLUSH): signals end of section.
    Flush,
    /// `0001` (DELIM): Protocol v2 section delimiter.
    Delim,
    /// `0002` (RESPONSE-END): Protocol v2 end of response.
    ResponseEnd,
    /// Data payload packet: `<4-hex-len><data>`.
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

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_trimmed_str(&self) -> Option<&str> {
        self.as_str().map(|s| s.trim_end_matches(&['\r', '\n'][..]))
    }
}

pub fn encode_flush() -> &'static [u8; 4] {
    FLUSH_PKT
}

pub fn encode_delim() -> &'static [u8; 4] {
    DELIM_PKT
}

pub fn encode_response_end() -> &'static [u8; 4] {
    RESPONSE_END_PKT
}

/// Encode binary payload into a complete pkt-line (`<4-hex-len><payload>`).
pub fn encode_data(payload: &[u8]) -> Result<Vec<u8>, PktLineError> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(PktLineError::PayloadTooLarge(payload.len()));
    }
    let total = payload.len() + 4;
    let mut out = Vec::with_capacity(total);
    let _ = write!(&mut out, "{total:04x}");
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encode binary payload returning `RemoteError` (convenience wrapper for client callers).
pub fn encode_bytes(payload: &[u8]) -> Result<Vec<u8>, RemoteError> {
    encode_data(payload).map_err(RemoteError::from)
}

/// Encode a UTF-8 string into a complete pkt-line.
pub fn encode_str(s: &str) -> Result<Vec<u8>, PktLineError> {
    encode_data(s.as_bytes())
}

/// Builder for accumulating pkt-lines into a contiguous byte buffer.
#[derive(Debug, Default, Clone)]
pub struct PktLineWriter {
    buffer: Vec<u8>,
}

impl PktLineWriter {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buffer: Vec::with_capacity(capacity),
        }
    }

    pub fn write_data(&mut self, payload: &[u8]) -> Result<&mut Self, PktLineError> {
        let encoded = encode_data(payload)?;
        self.buffer.extend_from_slice(&encoded);
        Ok(self)
    }

    pub fn write_str(&mut self, s: &str) -> Result<&mut Self, PktLineError> {
        self.write_data(s.as_bytes())
    }

    pub fn write_flush(&mut self) -> &mut Self {
        self.buffer.extend_from_slice(encode_flush());
        self
    }

    pub fn write_delim(&mut self) -> &mut Self {
        self.buffer.extend_from_slice(encode_delim());
        self
    }

    pub fn write_response_end(&mut self) -> &mut Self {
        self.buffer.extend_from_slice(encode_response_end());
        self
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buffer
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buffer
    }
}

/// Read a single pkt-line from a `Read` stream, enforcing `len <= MAX_PKT_LEN`.
pub fn read_pkt_line<R: Read>(reader: &mut R) -> Result<Option<PktLine>, PktLineError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(PktLineError::Io(e)),
    }

    match &len_buf {
        b"0000" => return Ok(Some(PktLine::Flush)),
        b"0001" => return Ok(Some(PktLine::Delim)),
        b"0002" => return Ok(Some(PktLine::ResponseEnd)),
        _ => {}
    }

    let hex = std::str::from_utf8(&len_buf).map_err(|_| {
        PktLineError::InvalidHexDigits(String::from_utf8_lossy(&len_buf).into_owned())
    })?;
    let len = usize::from_str_radix(hex, 16)
        .map_err(|_| PktLineError::InvalidHexDigits(hex.to_string()))?;

    if len < 4 {
        return Err(PktLineError::InvalidLength(len));
    }
    if len > MAX_PKT_LEN {
        return Err(PktLineError::PayloadTooLarge(len - 4));
    }

    let mut data = vec![0u8; len - 4];
    reader.read_exact(&mut data).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            PktLineError::UnexpectedEof
        } else {
            PktLineError::Io(e)
        }
    })?;
    Ok(Some(PktLine::Data(data)))
}

/// Decode all pkt-lines from an in-memory byte slice.
pub fn decode_pkt_lines(bytes: &[u8]) -> Result<Vec<PktLine>, PktLineError> {
    let mut cursor = io::Cursor::new(bytes);
    let mut out = Vec::new();
    while let Some(pkt) = read_pkt_line(&mut cursor)? {
        out.push(pkt);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_max_pkt_len_and_roundtrips_writer() {
        let mut w = PktLineWriter::new();
        w.write_str("hello\n").unwrap().write_delim().write_flush();
        let pkts = decode_pkt_lines(w.as_slice()).unwrap();
        assert_eq!(
            pkts,
            vec![
                PktLine::Data(b"hello\n".to_vec()),
                PktLine::Delim,
                PktLine::Flush
            ]
        );

        // Length 0xfff1 (65521 > MAX_PKT_LEN 65520) MUST be rejected
        let oversized = b"fff1xxxx";
        assert!(matches!(
            decode_pkt_lines(oversized),
            Err(PktLineError::PayloadTooLarge(_))
        ));

        // Length 0003 MUST be rejected
        assert!(matches!(
            decode_pkt_lines(b"0003"),
            Err(PktLineError::InvalidLength(3))
        ));

        // Oversized payload encode rejected
        assert!(matches!(
            encode_data(&vec![0u8; MAX_PAYLOAD_LEN + 1]),
            Err(PktLineError::PayloadTooLarge(_))
        ));
    }
}
