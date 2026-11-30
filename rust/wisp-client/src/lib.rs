//! Shared RPC transport, subprocess lifecycle, and framing primitives for Wisp frontends.

#![forbid(unsafe_code)]

pub mod error;
pub mod framing;
pub mod lifecycle;
pub mod process;
pub mod runtime;
pub mod transport;

pub use error::ClientError;
