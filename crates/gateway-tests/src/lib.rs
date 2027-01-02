//! Runs a built acp-gateway between a fake AgentRQ and a fake agent, both in
//! the test's hands.
//!
//! The gateway is a program here and nothing else, so the same tests hold for
//! whatever it is written in. `GATEWAY_UNDER_TEST` names it, from the
//! repository's root: a `.js` file is
//! run with node, anything else as it is. Left out, it is `dist/index.js`,
//! which `npm run build` writes.
#![allow(
    clippy::unwrap_used,
    clippy::needless_pass_by_value,
    clippy::missing_panics_doc,
    reason = "all of this is a test: a panic is its failure report"
)]

mod agent;
mod gateway;
mod http;
mod server;
mod web;

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

pub use agent::Agent;
#[cfg(unix)]
pub use gateway::{At, stubborn_agent};
pub use gateway::{Finished, Gateway, Workspace, entry, fake_agent, place_agent};
pub use http::{Answer, FileServer, Files, Head};
pub use server::{Connection, Frame, Server};
pub use web::{Asked, Stream, Web};

/// How long anything a test waits for may take. It only matters when the test
/// has failed anyway: soon for a person, and late on a busy CI machine.
pub fn patience() -> Duration {
    Duration::from_secs(if std::env::var_os("CI").is_some() {
        40
    } else {
        10
    })
}

/// Waits for `what`, and fails the test by its name when it does not come.
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    let Ok(value) = tokio::time::timeout(patience(), wait).await else {
        panic!("waited {:?} for {what}", patience());
    };
    value
}

/// The repository's root.
pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}
