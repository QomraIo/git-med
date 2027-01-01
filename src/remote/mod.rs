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
pub use types::{
    CreateRemoteRepoResult, CustomConverterBundle, CustomConvertersListResp, FetchResult,
    LfsDownloadUrlsReq, LfsPurgeReq, LfsPurgeResp, LfsUploadObjectReq, LfsUploadUrlsReq,
    LfsUrlsResp, PullResult, PushResult, RefAdvertisement, RemoteError, ServerCapabilities,
};
