#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod api;
mod control;
mod model;
mod snapshot;
mod stream;
mod transport;

pub use api::*;
pub use control::{Client, Connection, Event, Response};
pub use model::*;
pub use snapshot::{Snapshot, safe_uri};
pub use stream::{Terminal, TerminalEvent, Theme};
pub use transport::Transport;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("websocket: {0}")]
    WebSocket(#[source] Box<tokio_tungstenite::tungstenite::Error>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("Rex {code} ({status}): {message}")]
    Server {
        code: String,
        status: u16,
        message: String,
    },
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[error("Rex closed the connection ({0}): {1}")]
    Closed(u16, String),
    #[error("data handshake rejected (reason {0})")]
    Rejected(u8),
    #[error("connection lost; request may have run")]
    Disconnected,
    #[error("timed out; request may have run")]
    Timeout,
    #[error("Selection changed, review and try again")]
    SelectionChanged,
    #[error("Kept new or unconfirmed panes")]
    BlocksKept,
    #[error("Kept empty session · another client is attached or was recently active")]
    SessionShared,
    #[error("Kept empty session · could not verify other clients")]
    SessionUncertain,
    #[error("client queue full")]
    Busy,
    #[error("size limit exceeded")]
    TooLarge,
    #[error("unsupported snapshot version {0}; use Client::format_vt for a static preview")]
    SnapshotVersion(u16),
}
impl From<tokio_tungstenite::tungstenite::Error> for Error {
    fn from(e: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::WebSocket(Box::new(e))
    }
}
impl From<tokio::time::error::Elapsed> for Error {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Timeout
    }
}
