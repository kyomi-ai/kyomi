// SPDX-License-Identifier: AGPL-3.0-or-later
//! Outbound MCP only. No product identity, subprocesses, inbound service or global registry.
mod client;
mod http;
mod schema;
mod sse;

pub use client::{McpClient, RejectedTool, Revision, RpcOutcome, ToolCatalog, ToolRejectionReason};
pub use http::{
    DeploymentPolicy, HttpRequest, HttpResponse, HttpTransport, Resolver, SafeHttpClient,
    SystemResolver, is_public_address, peer_is_pinned, pinned_client, validated_addresses,
};
use std::time::Duration;

/// The only bounds the client puts on a server: how long one operation
/// (discover, initialize, list, call, close) may take, and how long connecting
/// may take. Sizes, counts and concurrency are not limited, and nothing is
/// retried.
#[derive(Clone, Debug)]
pub struct Limits {
    pub deadline: Duration,
    pub connect_timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
        }
    }
}
impl Limits {
    pub fn validate(&self) -> Result<(), Error> {
        if self.deadline.is_zero() || self.connect_timeout.is_zero() {
            return Err(Error::new(
                ErrorKind::Configuration,
                DispatchCertainty::NotSent,
            ));
        }
        Ok(())
    }
}
/// A failure after submission may have committed a remote write. Never replay it blindly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchCertainty {
    NotSent,
    MayHaveBeenSent,
    ResponseReceived,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Configuration,
    UnsafeUrl,
    Dns,
    Transport,
    Deadline,
    Cancelled,
    Redirect,
    Protocol,
    UnsupportedRevision,
    UnsupportedCapability,
    SessionExpired,
    /// A tool argument the server wants in a header has a value no header can
    /// carry.
    InvalidArgument,
    Http(u16),
}
/// Deliberately carries no URLs, headers, credentials, argument values or raw
/// remote error text.
#[derive(Debug, thiserror::Error)]
#[error("outbound MCP failure: {kind:?} ({dispatch:?})")]
pub struct Error {
    pub kind: ErrorKind,
    pub dispatch: DispatchCertainty,
    /// Which argument [`ErrorKind::InvalidArgument`] is about, as the server's
    /// schema names it: untrusted text.
    pub argument: Option<String>,
}
impl Error {
    pub fn new(kind: ErrorKind, dispatch: DispatchCertainty) -> Self {
        Self {
            kind,
            dispatch,
            argument: None,
        }
    }
}
