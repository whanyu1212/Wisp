//! TUI event-projection wrappers over `wisp_client::transport`.

use bytes::Bytes;
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Semaphore, mpsc, oneshot},
};
use wisp_client::ClientError;
use wisp_protocol::handshake_response::RpcHandshakeResponse;

#[cfg(test)]
use crate::SHUTDOWN_COMMAND_ID;
use crate::{Error, reducer::BackendEvent};

#[cfg(test)]
pub(crate) use wisp_client::transport::TRANSPORT_STALL_TIMEOUT;
pub(crate) use wisp_client::transport::{ReaderTermination, WriterMessage, abandon_events};

pub(crate) type QueuedEvent = wisp_client::transport::QueuedEvent<BackendEvent>;

pub(crate) async fn send_payload(
    writer: &mpsc::Sender<WriterMessage>,
    payload: Bytes,
    limit: usize,
) -> Result<(), Error> {
    wisp_client::transport::send_payload(writer, payload, limit)
        .await
        .map_err(Error::from)
}

pub(crate) async fn send_payload_confirmed(
    writer: &mpsc::Sender<WriterMessage>,
    payload: Bytes,
    limit: usize,
) -> Result<(), Error> {
    wisp_client::transport::send_payload_confirmed(writer, payload, limit)
        .await
        .map_err(Error::from)
}

#[cfg(test)]
pub(crate) async fn queue_shutdown_and_close(
    writer: &mpsc::Sender<WriterMessage>,
    limit: usize,
) -> Result<(), Error> {
    wisp_client::transport::queue_shutdown_and_close(writer, SHUTDOWN_COMMAND_ID, limit)
        .await
        .map_err(Error::from)
}

pub(crate) async fn writer_task<W: AsyncWrite + Unpin>(
    writer: W,
    messages: mpsc::Receiver<WriterMessage>,
) -> Result<(), Error> {
    wisp_client::transport::writer_task(writer, messages)
        .await
        .map_err(Error::from)
}

pub(crate) async fn stdout_reader_task<R: AsyncRead + Unpin>(
    reader: R,
    handshake: oneshot::Sender<Result<RpcHandshakeResponse, ClientError>>,
    events: mpsc::Sender<QueuedEvent>,
    event_wire_budget: Arc<Semaphore>,
    outcome: oneshot::Sender<Result<ReaderTermination, Error>>,
) {
    wisp_client::transport::stdout_reader_task(
        reader,
        handshake,
        events,
        event_wire_budget,
        outcome,
        |event| BackendEvent::from_transport(&event).map_err(Error::EventProjection),
    )
    .await;
}
