//! Shared handshake, command-ID generation, stderr draining, and shutdown orchestration.

use std::{collections::VecDeque, future::pending, process::ExitStatus, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use wisp_protocol::{
    HANDSHAKE_FRAME_BYTES, MAX_APPLICATION_FRAME_BYTES, handshake_request::RpcHandshakeRequest,
    handshake_response::RpcHandshakeResponse,
};

use crate::{
    ClientError,
    process::CleanupOutcome,
    runtime::Process,
    transport::{
        QueuedEvent, ReaderTermination, WriterMessage, finish_writer, queue_shutdown_and_close,
        send_value,
    },
};

pub const WRITER_CHANNEL_CAPACITY: usize = 1;
pub const EVENT_CHANNEL_CAPACITY: usize = 64;
// Count permits from original frame lengths so ordinary bursts fit while all
// queued events together retain at most one maximum-size wire-frame budget.
pub const EVENT_RETAINED_WIRE_BYTES: usize = MAX_APPLICATION_FRAME_BYTES;
pub const STDERR_RETAINED_BYTES: usize = 64 * 1024;

// The backend answers before building its runtime, so this covers interpreter
// start-up and imports. A first launch after install compiles bytecode and can take
// several seconds on a slow or busy machine. A backend that exits fails at once
// with `HandshakeEof`, so only a silent, live backend waits this long.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
// Python can spend nearly five seconds collecting a large heap after reporting
// success. Allow six seconds total without delaying an unacknowledged shutdown.
const ACKNOWLEDGED_EXIT_GRACE: Duration = Duration::from_secs(4);
pub const TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandshakeContract {
    pub backend_package_version: String,
    pub max_client_frame_bytes: usize,
    pub max_server_frame_bytes: usize,
    pub capabilities: Vec<String>,
}

/// Send the capability-free handshake request, await acceptance, and enforce exact version match.
pub async fn perform_handshake(
    writer: &mpsc::Sender<WriterMessage>,
    handshake_rx: oneshot::Receiver<Result<RpcHandshakeResponse, ClientError>>,
    frontend_name: &str,
    expected_backend_version: &str,
) -> Result<HandshakeContract, ClientError> {
    perform_handshake_with_capabilities(
        writer,
        handshake_rx,
        frontend_name,
        expected_backend_version,
        &[],
        &[],
    )
    .await
}

/// Send a capability-negotiated handshake request, validate acceptance, and enforce exact version match.
pub async fn perform_handshake_with_capabilities(
    writer: &mpsc::Sender<WriterMessage>,
    handshake_rx: oneshot::Receiver<Result<RpcHandshakeResponse, ClientError>>,
    frontend_name: &str,
    expected_backend_version: &str,
    supported_capabilities: &[&str],
    required_capabilities: &[&str],
) -> Result<HandshakeContract, ClientError> {
    let request = RpcHandshakeRequest::with_capabilities(
        frontend_name,
        expected_backend_version,
        supported_capabilities,
        required_capabilities,
    )?;
    send_value(writer, &request, HANDSHAKE_FRAME_BYTES).await?;
    let response = match timeout(HANDSHAKE_TIMEOUT, handshake_rx).await {
        Ok(Ok(Ok(response))) => response,
        Ok(Ok(Err(error))) => return Err(error),
        Ok(Err(_)) => return Err(ClientError::HandshakeEof),
        Err(_) => return Err(ClientError::HandshakeTimeout),
    };
    if let Some((code, message)) = response.rejection() {
        return Err(ClientError::HandshakeRejected { code, message });
    }
    let actual_version = response.backend_package_version();
    if actual_version != expected_backend_version {
        return Err(ClientError::BackendVersionMismatch {
            expected: expected_backend_version.to_owned(),
            actual: actual_version,
        });
    }
    response.validate_against(&request)?;
    let (max_client_frame_bytes, max_server_frame_bytes) = response
        .accepted_contract()
        .expect("non-rejected validated handshake must be accepted");
    let capabilities = response
        .negotiated_capabilities()
        .expect("non-rejected validated handshake must report capabilities");
    Ok(HandshakeContract {
        backend_package_version: actual_version,
        max_client_frame_bytes,
        max_server_frame_bytes,
        capabilities,
    })
}

/// Translate our Cargo prerelease spelling into Python packaging spelling.
pub fn python_package_version(cargo_version: &str) -> String {
    let Some((release, prerelease)) = cargo_version.split_once('-') else {
        return cargo_version.to_owned();
    };
    for (cargo_label, python_label) in [("alpha.", "a"), ("beta.", "b"), ("rc.", "rc")] {
        if let Some(number) = prerelease.strip_prefix(cargo_label) {
            if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
                return format!("{release}{python_label}{number}");
            }
        }
    }
    // Unknown suffixes must not silently become a matching stable release.
    cargo_version.to_owned()
}

/// Verify that a frontend compiled with `frontend_cargo_version` matches the expected Python version.
pub fn validate_frontend_version(
    frontend_cargo_version: &str,
    expected_backend_version: &str,
) -> Result<(), ClientError> {
    if expected_backend_version == python_package_version(frontend_cargo_version) {
        return Ok(());
    }
    Err(ClientError::FrontendVersionMismatch {
        expected: expected_backend_version.to_owned(),
        frontend: frontend_cargo_version.to_owned(),
    })
}

#[derive(Clone, Default)]
pub struct SequentialCommandIds {
    next: u64,
}

impl SequentialCommandIds {
    pub fn peek_prefixed_id(&self, prefix: &str) -> String {
        self.peek_prefixed_offset_id(prefix, 1)
    }

    pub fn peek_following_prefixed_id(&self, prefix: &str) -> String {
        self.peek_prefixed_offset_id(prefix, 2)
    }

    pub fn peek_prefixed_offset_id(&self, prefix: &str, offset: u64) -> String {
        let next = self
            .next
            .checked_add(offset)
            .expect("a frontend process cannot exhaust u64 command IDs");
        format!("{prefix}-{next}")
    }

    pub fn next_prefixed_id(&mut self, prefix: &str) -> String {
        let id = self.peek_prefixed_id(prefix);
        self.next += 1;
        id
    }

    pub fn peek_id(&self, kind: crate::reducer::CommandKind) -> String {
        self.peek_prefixed_id(kind.prefix())
    }
}

impl crate::reducer::CommandIdSource for SequentialCommandIds {
    fn next_id(&mut self, kind: crate::reducer::CommandKind) -> String {
        self.next_prefixed_id(kind.prefix())
    }
}

#[derive(Debug)]
pub struct StderrCapture {
    pub bytes: Vec<u8>,
    pub dropped_bytes: usize,
}

pub async fn stderr_drainer_task<R: AsyncRead + Unpin>(
    mut stderr: R,
) -> Result<StderrCapture, ClientError> {
    let mut retained = VecDeque::with_capacity(STDERR_RETAINED_BYTES);
    let mut dropped_bytes = 0_usize;
    let mut chunk = [0_u8; 8192];
    loop {
        let read = stderr.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if read >= STDERR_RETAINED_BYTES {
            dropped_bytes = dropped_bytes
                .saturating_add(retained.len())
                .saturating_add(read - STDERR_RETAINED_BYTES);
            retained.clear();
            retained.extend(&chunk[read - STDERR_RETAINED_BYTES..read]);
            continue;
        }
        let overflow = retained
            .len()
            .saturating_add(read)
            .saturating_sub(STDERR_RETAINED_BYTES);
        if overflow > 0 {
            retained.drain(..overflow);
            dropped_bytes = dropped_bytes.saturating_add(overflow);
        }
        retained.extend(&chunk[..read]);
    }
    Ok(StderrCapture {
        bytes: retained.into(),
        dropped_bytes,
    })
}

pub struct ShutdownSources<'a, E, Err> {
    pub events: &'a mut mpsc::Receiver<QueuedEvent<E>>,
    pub ready_event: &'a mut Option<QueuedEvent<E>>,
    pub reader: &'a mut Option<oneshot::Receiver<Result<ReaderTermination, Err>>>,
    pub writer: &'a mut Option<oneshot::Receiver<Result<(), Err>>>,
}

pub struct ShutdownObservation {
    shutdown_command_id: String,
    command_succeeded: bool,
    backend_status: Option<ExitStatus>,
}

impl ShutdownObservation {
    pub fn new(shutdown_command_id: impl Into<String>) -> Self {
        Self {
            shutdown_command_id: shutdown_command_id.into(),
            command_succeeded: false,
            backend_status: None,
        }
    }

    /// Drain inbound events while admitting shutdown and finishing bounded writes.
    pub async fn flush_writer<E, Err>(
        &mut self,
        writer: &mpsc::Sender<WriterMessage>,
        limit: usize,
        sources: ShutdownSources<'_, E, Err>,
        mut observe: impl FnMut(&mut Self, &E) -> Result<(), Err>,
    ) -> Result<bool, Err>
    where
        Err: From<ClientError>,
    {
        if let Some(event) = sources.ready_event.take() {
            observe(self, &event.event)?;
        }
        let shutdown_command_id = self.shutdown_command_id.clone();
        let finish = async {
            queue_shutdown_and_close(writer, &shutdown_command_id, limit).await?;
            finish_writer(sources.writer).await
        };
        tokio::pin!(finish);
        let mut events_open = true;
        loop {
            tokio::select! {
                biased;
                outcome = receive_reader_outcome(sources.reader) => {
                    *sources.reader = None;
                    shutdown_reader_outcome(outcome)?;
                }
                result = &mut finish => return result.map(|()| events_open),
                event = sources.events.recv(), if events_open => {
                    match event {
                        Some(event) => observe(self, &event.event)?,
                        None => events_open = false,
                    }
                }
            }
        }
    }

    /// Wait for a successful shutdown reply, clean reader EOF and a zero exit.
    /// Both deadlines start after the writer finishes, even if the reply arrived
    /// during the flush. Duplicate replies cannot restart the grace period.
    pub async fn wait_for_exit<E, Err>(
        &mut self,
        backend: &mut impl Process,
        events: &mut mpsc::Receiver<QueuedEvent<E>>,
        mut events_open: bool,
        reader: &mut Option<oneshot::Receiver<Result<ReaderTermination, Err>>>,
        mut observe: impl FnMut(&mut Self, &E) -> Result<(), Err>,
    ) -> Result<(), Err>
    where
        Err: From<ClientError>,
    {
        let reply_deadline = Instant::now() + GRACEFUL_SHUTDOWN_TIMEOUT;
        let exit_deadline = reply_deadline + ACKNOWLEDGED_EXIT_GRACE;
        loop {
            if let Some(status) = backend.try_wait()? {
                self.observe_exit(status)?;
            }
            // A zero exit must not hide a trailing protocol error.
            poll_shutdown_reader(reader)?;
            if self.completed() && reader.is_none() {
                return Ok(());
            }

            let deadline = if self.command_succeeded {
                exit_deadline
            } else {
                reply_deadline
            };
            let now = Instant::now();
            if now >= deadline {
                return Err(self.deadline_error().into());
            }
            tokio::select! {
                biased;
                _ = sleep_until(deadline.min(now + Duration::from_millis(100))) => {}
                outcome = receive_reader_outcome(reader) => {
                    *reader = None;
                    shutdown_reader_outcome(outcome)?;
                }
                event = receive_event(events, events_open) => {
                    match event {
                        Some(event) => observe(self, &event.event)?,
                        None => events_open = false,
                    }
                }
            }
        }
    }

    pub fn observe_command_finished(
        &mut self,
        command_id: &str,
        command_type: &str,
        ok: bool,
        error: Option<&str>,
    ) -> Result<(), ClientError> {
        if command_id != self.shutdown_command_id || command_type != "shutdown" {
            return Ok(());
        }
        if ok {
            self.command_succeeded = true;
            return Ok(());
        }
        Err(ClientError::ShutdownCommandFailed {
            message: error.unwrap_or("backend reported failure").to_owned(),
        })
    }

    pub fn observe_exit(&mut self, status: ExitStatus) -> Result<(), ClientError> {
        if !status.success() {
            return Err(ClientError::BackendExitFailure(status));
        }
        self.backend_status = Some(status);
        Ok(())
    }

    pub fn command_succeeded(&self) -> bool {
        self.command_succeeded
    }

    pub fn completed(&self) -> bool {
        self.command_succeeded && self.backend_status.is_some()
    }

    pub fn deadline_error(&self) -> ClientError {
        if self.command_succeeded {
            ClientError::GracefulShutdownTimeout
        } else {
            ClientError::ShutdownCompletionMissing
        }
    }
}

pub async fn receive_event<E>(
    events: &mut mpsc::Receiver<QueuedEvent<E>>,
    open: bool,
) -> Option<QueuedEvent<E>> {
    if open {
        return events.recv().await;
    }
    pending().await
}

pub async fn receive_reader_outcome<Err>(
    outcome: &mut Option<oneshot::Receiver<Result<ReaderTermination, Err>>>,
) -> Result<ReaderTermination, Err>
where
    Err: From<ClientError>,
{
    match outcome {
        Some(outcome) => outcome.await.map_err(|_| ClientError::ReaderStopped)?,
        None => pending().await,
    }
}

pub fn shutdown_reader_outcome<Err>(outcome: Result<ReaderTermination, Err>) -> Result<(), Err> {
    match outcome {
        Ok(ReaderTermination::Eof) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Observe ready EOF/errors even when the shutdown deadline wins the last turn.
pub fn poll_shutdown_reader<Err>(
    outcome: &mut Option<oneshot::Receiver<Result<ReaderTermination, Err>>>,
) -> Result<(), Err>
where
    Err: From<ClientError>,
{
    let Some(reader) = outcome else { return Ok(()) };
    match reader.try_recv() {
        Ok(result) => {
            *outcome = None;
            shutdown_reader_outcome(result)
        }
        Err(oneshot::error::TryRecvError::Closed) => Err(ClientError::ReaderStopped.into()),
        Err(oneshot::error::TryRecvError::Empty) => Ok(()),
    }
}

pub fn classify_backend_exit(status: ExitStatus) -> ClientError {
    if status.success() {
        ClientError::BackendExited(status)
    } else {
        ClientError::BackendExitFailure(status)
    }
}

pub fn cleanup_outcome_result(outcome: CleanupOutcome) -> Result<(), ClientError> {
    match outcome {
        CleanupOutcome::AlreadyExited => Ok(()),
        CleanupOutcome::Terminated => Err(ClientError::CleanupEscalated { stage: "SIGTERM" }),
        CleanupOutcome::Killed => Err(ClientError::CleanupEscalated { stage: "SIGKILL" }),
    }
}

pub async fn finish_task<T>(name: &'static str, mut task: JoinHandle<T>) -> Result<T, ClientError> {
    match timeout(TASK_JOIN_TIMEOUT, &mut task).await {
        Ok(result) => result.map_err(ClientError::Task),
        Err(_) => {
            task.abort();
            let _ = task.await;
            Err(ClientError::TaskTimeout(name))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use serde_json::json;

    use super::*;

    fn exit_status(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn cargo_prereleases_use_canonical_python_spelling() {
        for (cargo, python) in [
            ("0.2.0", "0.2.0"),
            ("0.2.0-alpha.1", "0.2.0a1"),
            ("0.2.0-beta.2", "0.2.0b2"),
            ("0.2.0-rc.1", "0.2.0rc1"),
            ("0.2.0-rc.12", "0.2.0rc12"),
        ] {
            assert_eq!(python_package_version(cargo), python);
        }
        for unsupported in ["0.2.0-dev.1", "0.2.0-rc.", "0.2.0-rc.1+local"] {
            assert_eq!(python_package_version(unsupported), unsupported);
        }
    }

    #[test]
    fn frontend_version_validation_matches_python_release() {
        let current = python_package_version("0.17.2");
        assert!(validate_frontend_version("0.17.2", &current).is_ok());
        assert!(matches!(
            validate_frontend_version("0.17.2", "99.0.0"),
            Err(ClientError::FrontendVersionMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn perform_handshake_accepts_and_checks_errors() {
        let (writer_tx, mut writer_rx) = mpsc::channel(4);
        let (hs_tx, hs_rx) = oneshot::channel();
        let accepted: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.17.2",
            "capabilities": [],
            "limits": {
                "max_client_frame_bytes": 4096,
                "max_server_frame_bytes": 8192
            }
        }))
        .unwrap();
        hs_tx.send(Ok(accepted)).unwrap();

        let contract = perform_handshake(&writer_tx, hs_rx, "wisp-test-client", "0.17.2")
            .await
            .unwrap();
        assert_eq!(
            contract,
            HandshakeContract {
                backend_package_version: "0.17.2".into(),
                max_client_frame_bytes: 4096,
                max_server_frame_bytes: 8192,
                capabilities: Vec::new(),
            }
        );
        let Some(WriterMessage::Frame { payload, .. }) = writer_rx.recv().await else {
            panic!("expected handshake request frame");
        };
        let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(sent["frontend_name"], "wisp-test-client");
        assert_eq!(sent["frontend_version"], "0.17.2");

        let (hs_tx, hs_rx) = oneshot::channel();
        let rejected: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.rejected",
            "backend_package_version": "0.17.2",
            "code": "unsupported_capability",
            "message": "denied"
        }))
        .unwrap();
        hs_tx.send(Ok(rejected)).unwrap();
        let err = perform_handshake(&writer_tx, hs_rx, "wisp-test-client", "0.17.2")
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::HandshakeRejected { .. }));

        let (hs_tx, hs_rx) = oneshot::channel();
        let mismatch: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.18.0",
            "capabilities": [],
            "limits": {
                "max_client_frame_bytes": 4096,
                "max_server_frame_bytes": 8192
            }
        }))
        .unwrap();
        hs_tx.send(Ok(mismatch)).unwrap();
        let err = perform_handshake(&writer_tx, hs_rx, "wisp-test-client", "0.17.2")
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::BackendVersionMismatch { .. }));

        let (hs_tx, hs_rx) = oneshot::channel::<Result<RpcHandshakeResponse, ClientError>>();
        drop(hs_tx);
        let err = perform_handshake(&writer_tx, hs_rx, "wisp-test-client", "0.17.2")
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::HandshakeEof));
    }

    #[tokio::test]
    async fn stderr_drainer_retains_latest_tail_and_counts_dropped_bytes() {
        let mut input = vec![b'a'; STDERR_RETAINED_BYTES];
        input.extend_from_slice(b"tail");
        let capture = stderr_drainer_task(&input[..]).await.unwrap();
        assert_eq!(capture.dropped_bytes, 4);
        assert_eq!(capture.bytes.len(), STDERR_RETAINED_BYTES);
        assert!(capture.bytes.ends_with(b"tail"));
    }

    #[test]
    fn sequential_command_ids_increment_and_peek() {
        let mut ids = SequentialCommandIds::default();
        assert_eq!(ids.peek_prefixed_id("prompt"), "prompt-1");
        assert_eq!(ids.peek_following_prefixed_id("prompt"), "prompt-2");
        assert_eq!(ids.next_prefixed_id("prompt"), "prompt-1");
        assert_eq!(ids.next_prefixed_id("compact"), "compact-2");
    }

    #[tokio::test]
    async fn perform_handshake_with_capabilities_validates_negotiated_contract() {
        let (writer_tx, mut writer_rx) = mpsc::channel(4);
        let (hs_tx, hs_rx) = oneshot::channel();
        let accepted: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.17.2",
            "capabilities": [
                wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS,
                wisp_protocol::CAPABILITY_TUI_SETTINGS
            ],
            "limits": {
                "max_client_frame_bytes": 4096,
                "max_server_frame_bytes": 8192
            }
        }))
        .unwrap();
        hs_tx.send(Ok(accepted)).unwrap();

        let contract = perform_handshake_with_capabilities(
            &writer_tx,
            hs_rx,
            "wisp-desktop",
            "0.17.2",
            &[
                wisp_protocol::CAPABILITY_TUI_SETTINGS,
                wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS,
            ],
            &[wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
        )
        .await
        .unwrap();
        assert_eq!(
            contract.capabilities,
            vec![
                wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS.to_owned(),
                wisp_protocol::CAPABILITY_TUI_SETTINGS.to_owned(),
            ]
        );
        let Some(WriterMessage::Frame { payload, .. }) = writer_rx.recv().await else {
            panic!("expected handshake request frame");
        };
        let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            sent["supported_capabilities"],
            json!([
                wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS,
                wisp_protocol::CAPABILITY_TUI_SETTINGS
            ])
        );
        assert_eq!(
            sent["required_capabilities"],
            json!([wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS])
        );

        let (hs_tx, hs_rx) = oneshot::channel();
        let unoffered: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.17.2",
            "capabilities": [wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
            "limits": {"max_client_frame_bytes": 4096, "max_server_frame_bytes": 8192}
        }))
        .unwrap();
        hs_tx.send(Ok(unoffered)).unwrap();
        let err = perform_handshake_with_capabilities(
            &writer_tx,
            hs_rx,
            "wisp-desktop",
            "0.17.2",
            &[wisp_protocol::CAPABILITY_TUI_SETTINGS],
            &[],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)));

        let (hs_tx, hs_rx) = oneshot::channel();
        let omitted_required: RpcHandshakeResponse = serde_json::from_value(json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.17.2",
            "capabilities": [],
            "limits": {"max_client_frame_bytes": 4096, "max_server_frame_bytes": 8192}
        }))
        .unwrap();
        hs_tx.send(Ok(omitted_required)).unwrap();
        let err = perform_handshake_with_capabilities(
            &writer_tx,
            hs_rx,
            "wisp-desktop",
            "0.17.2",
            &[wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
            &[wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)));
    }

    #[test]
    fn shutdown_observation_cleanup_and_exit_helpers() {
        let mut obs = ShutdownObservation::new("custom-shutdown");
        obs.observe_command_finished("other", "shutdown", true, None)
            .unwrap();
        obs.observe_command_finished("custom-shutdown", "prompt", true, None)
            .unwrap();
        assert!(!obs.command_succeeded());
        assert!(!obs.completed());
        obs.observe_command_finished("custom-shutdown", "shutdown", true, None)
            .unwrap();
        assert!(!obs.completed());
        obs.observe_exit(exit_status(0)).unwrap();
        assert!(obs.completed());

        assert!(cleanup_outcome_result(CleanupOutcome::AlreadyExited).is_ok());
        assert!(matches!(
            cleanup_outcome_result(CleanupOutcome::Terminated),
            Err(ClientError::CleanupEscalated { stage: "SIGTERM" })
        ));
        assert!(matches!(
            classify_backend_exit(exit_status(9)),
            ClientError::BackendExitFailure(_)
        ));
    }
}
