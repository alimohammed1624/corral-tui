//! A Tokio client for generation 1 of herdr-core. Unix sockets never start a
//! daemon. Only explicitly supplied commands (including SSH) may do so.
//!
//! Clone a [Client] to share one connection. Use [Endpoint::watch] for a
//! reconnecting model. Attachments belong to one connection and end on loss.
mod api;
mod layout;
mod model;
mod paint;
mod reflow;
mod transport;
mod wire;

pub use api::*;
pub use layout::*;
pub use model::*;
pub use transport::Endpoint;
pub use wire::Client;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[error("connection closed")]
    Disconnected,
    #[error("deadline exceeded")]
    Timeout,
    #[error("core RPC {code} ({kind}): {message} {hint}")]
    Rpc {
        code: i64,
        kind: String,
        message: String,
        hint: String,
    },
    #[error("cannot edit layout: {0}")]
    Layout(String),
    #[error(
        "terminal {address} started, layout write failed or could not be confirmed; check for an orphan: {source}"
    )]
    Unplaced { address: String, source: Box<Error> },
    #[error("Kept terminal {0} · activity or layout changed while closing")]
    Kept(String),
    #[error("layout updated but terminal {address} may still be running: {source}")]
    CloseFailed { address: String, source: Box<Error> },
}

impl Error {
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Rpc { kind, .. } if kind == "conflict")
    }
}
