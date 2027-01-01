//! High-level repository commands (`init`, `add`, `commit`, `branch`, `view`, `merge`, `mix`,
//! `purge`, `remote`, `clone`, `download`, `push`, `pull`, `auth`) and Qomra environment config.

pub mod add;
pub mod branch;
pub mod commit;
pub mod env_config;
pub mod init;
pub mod merge;
pub mod mix;
pub mod purge;
pub mod remote;
pub mod view;

#[cfg(feature = "cli")]
pub mod auth;
#[cfg(feature = "remote")]
pub mod clone;
#[cfg(feature = "remote")]
pub mod download;
#[cfg(feature = "remote")]
pub mod pull;
#[cfg(feature = "remote")]
pub mod push;

#[cfg(feature = "remote")]
pub fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime")
        .block_on(fut)
}
