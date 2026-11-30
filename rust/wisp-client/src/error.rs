use std::{ffi::OsString, io};

use thiserror::Error;
use wisp_protocol::ProtocolDecodeError;

use crate::lifecycle::HANDSHAKE_TIMEOUT;

/// Generic transport, process, and protocol-lifecycle errors shared across Wisp frontends.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("backend command after `--` is required")]
    MissingBackendCommand,
    #[error("failed to spawn backend {program:?}: {source}")]
    Spawn {
        program: OsString,
        source: io::Error,
    },
    #[error("spawned backend has no process id")]
    MissingProcessId,
    #[error("spawned backend has no piped {0}")]
    MissingProcessPipe(&'static str),
    #[error("I/O failure: {0}")]
    Io(#[from] io::Error),
    #[error("RPC frame exceeds the {limit}-byte limit")]
    FrameTooLarge { limit: usize },
    #[error("RPC stream ended with an incomplete frame")]
    IncompleteFrame,
    #[error("RPC stream ended before the handshake response")]
    HandshakeEof,
    #[error(
        "RPC backend did not complete the handshake within {} seconds",
        HANDSHAKE_TIMEOUT.as_secs()
    )]
    HandshakeTimeout,
    #[error("invalid RPC protocol value: {0}")]
    Protocol(#[from] ProtocolDecodeError),
    #[error("invalid UTF-8 JSON RPC object: {0}")]
    InvalidProtocolFrame(serde_json::Error),
    #[error("failed to encode RPC protocol value: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("backend rejected RPC negotiation ({code}): {message}")]
    HandshakeRejected { code: String, message: String },
    #[error(
        "Rust frontend version {frontend:?} does not match expected backend version {expected:?}"
    )]
    FrontendVersionMismatch { expected: String, frontend: String },
    #[error("backend package version {actual:?} does not match required version {expected:?}")]
    BackendVersionMismatch { expected: String, actual: String },
    #[error("RPC writer stopped unexpectedly")]
    WriterStopped,
    #[error("RPC writer admission stalled for 5 seconds")]
    WriterAdmissionTimeout,
    #[error("RPC writer failed to complete a frame within 5 seconds")]
    WriterStallTimeout,
    #[error("queue submission was not accepted by the writer within 5 seconds")]
    QueueSubmissionTimeout,
    #[error("RPC reader stopped unexpectedly")]
    ReaderStopped,
    #[error(
        "RPC stdout admission stalled for 5 seconds; the frontend cannot keep up with the backend"
    )]
    InboundOverloaded,
    #[error("RPC backend stdout ended unexpectedly")]
    BackendStreamEnded,
    #[error("backend exited unexpectedly with {0}")]
    BackendExited(std::process::ExitStatus),
    #[error("backend exited unsuccessfully with {0}")]
    BackendExitFailure(std::process::ExitStatus),
    #[error("shutdown command failed: {message}")]
    ShutdownCommandFailed { message: String },
    #[error("backend exited without a successful shutdown completion event")]
    ShutdownCompletionMissing,
    #[error("backend did not exit before the graceful shutdown deadline")]
    GracefulShutdownTimeout,
    #[error("backend cleanup required {stage}")]
    CleanupEscalated { stage: &'static str },
    #[error("failed to send {signal:?} to backend process: {source}")]
    Signal {
        signal: nix::sys::signal::Signal,
        source: nix::errno::Errno,
    },
    #[error("backend process did not exit after SIGKILL")]
    CleanupTimeout,
    #[error("background task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("{0} task did not stop within 1 second")]
    TaskTimeout(&'static str),
}
