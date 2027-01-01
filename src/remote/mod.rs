//! Git Smart HTTP (Protocol v1 & v2), pkt-line codec, sideband demuxer, and BLAKE3 LFS transfer client.
//!
//! Canonical wire types (`types`) and pkt-line codec (`pkt_line`) are re-exported for shared use
//! by both `git-med` CLI and `git-med-forge`.

pub mod discovery;
pub mod negotiation;
pub mod pkt_line;
pub mod push;
pub mod sideband;
pub mod types;

#[cfg(feature = "remote")]
pub mod client;
#[cfg(feature = "remote")]
pub mod lfs_client;

#[cfg(feature = "remote")]
pub use client::GitHttpClient;
pub use pkt_line::{
    DELIM_PKT, FLUSH_PKT, MAX_PAYLOAD_LEN, MAX_PKT_LEN, PktLine, PktLineError, PktLineWriter,
    RESPONSE_END_PKT, decode_pkt_lines, encode_bytes, encode_data, encode_delim, encode_flush,
    encode_response_end, encode_str, read_pkt_line,
};
pub use types::{
    CreateRemoteRepoResult, CustomConverterBundle, CustomConvertersListResp, FetchResult,
    LfsDownloadUrlsReq, LfsErrorResp, LfsPurgeReq, LfsPurgeResp, LfsUploadObjectReq,
    LfsUploadUrlsReq, LfsUrlsResp, PullResult, PushResult, RefAdvertisement, RemoteError,
    ServerCapabilities,
};
