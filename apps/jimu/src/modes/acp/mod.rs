//! ACP v1 over newline-delimited JSON-RPC.
pub use agent_client_protocol_schema as schema;

mod args;
pub(crate) mod auth;
mod edits;
mod rpc;
mod server;
mod session;
mod tools_bridge;
mod turn;

pub use rpc::{serve_io, serve_stdio};
pub use server::AcpServer;
