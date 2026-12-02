use std::future::pending;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::time::Instant;
use wisp_client::ClientError;
use wisp_client::lifecycle::{
    EVENT_CHANNEL_CAPACITY, EVENT_RETAINED_WIRE_BYTES, GRACEFUL_SHUTDOWN_TIMEOUT,
    HandshakeContract, SequentialCommandIds, ShutdownObservation, ShutdownSources, StderrCapture,
    WRITER_CHANNEL_CAPACITY, classify_backend_exit, cleanup_outcome_result, finish_task,
    perform_handshake_with_capabilities, poll_shutdown_reader, receive_event,
    receive_reader_outcome, shutdown_reader_outcome, stderr_drainer_task,
    validate_frontend_version,
};
use wisp_client::process::{BackendProcess, CleanupOutcome};
use wisp_client::reducer::{
    BackendEvent, EventProjectionError, ReduceError, UiAction, UiEffect, UiState, reduce,
};
use wisp_client::runtime::{BackendIo, Process};
use wisp_client::text_sanitize::sanitize_control_text;
use wisp_client::transport::{
    QueuedEvent, ReaderTermination, WriterMessage, abandon_events, finish_writer, send_value,
    stdout_reader_task, writer_task,
};
use wisp_protocol::commands::{AgentMode, PermissionMode};

use crate::launch::{
    BACKEND_BIN_ENV, BackendSource, LaunchConfig, LaunchError, build_backend_argv,
};

pub const FRONTEND_NAME: &str = "wisp-desktop";
pub const SUPPORTED_CAPABILITIES: &[&str] = &[];
const STDERR_SNAPSHOT_MAX_BYTES: usize = 4096;

#[derive(Debug, Error)]
pub enum DesktopBackendError {
    #[error(transparent)]
    Launch(#[from] LaunchError),

    #[error(transparent)]
    Client(#[from] ClientError),

    #[error("failed to decode backend event: {0}")]
    EventProjection(#[from] EventProjectionError),

    #[error("client reducer failed: {0}")]
    Reduce(#[from] ReduceError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    ShutdownFailed(String),
}

impl From<wisp_client::transport::ReaderTermination> for DesktopBackendError {
    fn from(_: wisp_client::transport::ReaderTermination) -> Self {
        Self::Client(ClientError::BackendStreamEnded)
    }
}

/// Sanitize control/bidi sequences and collapse newlines/tabs for single-line UI fields.
pub fn sanitize_single_line(value: &str) -> String {
    let cleaned = sanitize_control_text(value);
    let collapsed: String = cleaned
        .chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    collapsed.trim().to_owned()
}

/// Sanitize control/bidi sequences while keeping multi-line structure for diagnostics.
pub fn sanitize_diagnostic(value: &str) -> String {
    sanitize_control_text(value)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    ShuttingDown,
    Disconnected,
    Failed(String),
}

impl ConnectionStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::ShuttingDown => "Shutting down",
            Self::Disconnected => "Disconnected",
            Self::Failed(_) => "Failed",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CatalogCounts {
    pub connection_providers: usize,
    pub model_providers: usize,
    pub commands: usize,
    pub skills: usize,
    pub permission_mode: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendSnapshot {
    pub status: ConnectionStatus,
    pub backend_path: Option<PathBuf>,
    pub backend_source: Option<BackendSource>,
    pub backend_version: Option<String>,
    pub capabilities: Vec<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub workspace_cwd: Option<String>,
    pub git_branch: Option<String>,
    pub catalogs: CatalogCounts,
    pub hydration_complete: bool,
    pub stderr_tail: Option<String>,
}

impl BackendSnapshot {
    pub fn connecting(
        backend_path: Option<PathBuf>,
        backend_source: Option<BackendSource>,
    ) -> Self {
        Self {
            status: ConnectionStatus::Connecting,
            backend_path,
            backend_source,
            backend_version: None,
            capabilities: Vec::new(),
            provider: None,
            model: None,
            effort: None,
            mode: None,
            workspace_cwd: None,
            git_branch: None,
            catalogs: CatalogCounts::default(),
            hydration_complete: false,
            stderr_tail: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            status: ConnectionStatus::Failed(sanitize_diagnostic(&message.into())),
            ..Self::connecting(None, None)
        }
    }

    fn apply_handshake(&mut self, contract: &HandshakeContract) {
        self.status = ConnectionStatus::Connected;
        self.backend_version = Some(sanitize_single_line(&contract.backend_package_version));
        self.capabilities = contract
            .capabilities
            .iter()
            .map(|cap| sanitize_single_line(cap))
            .collect();
    }

    fn apply_ui_state(&mut self, state: &UiState) {
        self.provider = state.provider.as_deref().map(sanitize_single_line);
        self.model = state.model.as_deref().map(sanitize_single_line);
        self.effort = state.effort.as_deref().map(sanitize_single_line);
        self.mode = state
            .mode_confirmed
            .then(|| agent_mode_label(state.mode).to_owned());
        self.workspace_cwd = state.workspace_cwd.as_deref().map(sanitize_single_line);
        self.git_branch = state.git_branch.as_deref().map(sanitize_single_line);
        self.catalogs = CatalogCounts {
            connection_providers: state.connection_catalog.providers.len(),
            model_providers: state
                .model_catalog
                .as_ref()
                .map_or(0, |catalog| catalog.providers.len()),
            commands: state
                .command_catalog
                .as_ref()
                .map_or(0, |catalog| catalog.len()),
            skills: state
                .skills
                .snapshot
                .as_ref()
                .map_or(0, |skills| skills.entries.len()),
            permission_mode: state
                .permissions
                .snapshot
                .as_ref()
                .map(|perm| permission_mode_label(perm.mode).to_owned()),
        };
        self.hydration_complete = state.workspace_cwd.is_some()
            && state.provider.is_some()
            && state.mode_confirmed
            && state.model_catalog.is_some()
            && state.command_catalog.is_some()
            && (state.skills.snapshot.is_some() || state.skills.error.is_some())
            && (state.permissions.snapshot.is_some() || state.permissions.error.is_some());
    }
}

#[derive(Default)]
struct ShutdownOutcome {
    result: Option<Result<(), DesktopBackendError>>,
    failed_message: Option<String>,
}

impl ShutdownOutcome {
    fn set(&mut self, result: Result<(), DesktopBackendError>) {
        if let Err(err) = &result {
            self.failed_message = Some(sanitize_diagnostic(&err.to_string()));
        }
        self.result = Some(result);
    }

    fn take_or_replay(&mut self) -> Result<(), DesktopBackendError> {
        if let Some(res) = self.result.take() {
            return res;
        }
        if let Some(msg) = &self.failed_message {
            return Err(DesktopBackendError::ShutdownFailed(msg.clone()));
        }
        Ok(())
    }
}

pub struct BackendHandle {
    shutdown_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    outcome: Arc<Mutex<ShutdownOutcome>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl BackendHandle {
    /// Start the Wisp RPC backend subprocess and drive handshake + initial hydration.
    pub fn start(
        config: LaunchConfig,
    ) -> Result<(Self, watch::Receiver<BackendSnapshot>), DesktopBackendError> {
        validate_frontend_version(env!("CARGO_PKG_VERSION"), &config.expected_backend_version)?;
        let resolved = config.resolve_backend()?;
        let argv = build_backend_argv(&resolved.path, &config);

        let initial_snapshot =
            BackendSnapshot::connecting(Some(resolved.path.clone()), Some(resolved.source));
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        let outcome = Arc::new(Mutex::new(ShutdownOutcome::default()));
        let worker_outcome = Arc::clone(&outcome);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("wisp-desktop-tokio")
            .enable_all()
            .build()?;

        let expected_version = config.expected_backend_version;
        let (spawned_tx, spawned_rx) =
            std::sync::mpsc::channel::<Result<(), DesktopBackendError>>();

        let worker = std::thread::Builder::new()
            .name("wisp-desktop-rpc".to_owned())
            .spawn(move || {
                let spawn_result = {
                    let _guard = runtime.enter();
                    BackendProcess::spawn(&argv, None, &[BACKEND_BIN_ENV])
                        .map_err(DesktopBackendError::from)
                };
                match spawn_result {
                    Ok((process, stdin, stdout, stderr)) => {
                        let _ = spawned_tx.send(Ok(()));
                        let session_result = runtime.block_on(run_backend_session(
                            BackendIo {
                                process,
                                stdin,
                                stdout,
                                stderr,
                            },
                            &expected_version,
                            snapshot_tx,
                            shutdown_rx,
                        ));
                        runtime.shutdown_timeout(Duration::from_secs(2));
                        worker_outcome
                            .lock()
                            .expect("outcome lock poisoned")
                            .set(session_result);
                        let _ = done_tx.send(true);
                    }
                    Err(err) => {
                        let msg = sanitize_diagnostic(&err.to_string());
                        snapshot_tx.send_modify(|snap| {
                            snap.status = ConnectionStatus::Failed(msg);
                        });
                        runtime.shutdown_timeout(Duration::from_secs(1));
                        let _ = spawned_tx.send(Err(err));
                        let _ = done_tx.send(true);
                    }
                }
            })?;

        match spawned_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    shutdown_tx,
                    done_rx,
                    outcome,
                    worker: Mutex::new(Some(worker)),
                },
                snapshot_rx,
            )),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(DesktopBackendError::Client(ClientError::BackendStreamEnded))
            }
        }
    }

    /// Signal the backend session loop to initiate a graceful RPC shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Initiate graceful shutdown and await full worker exit from any async executor.
    pub async fn shutdown_async(&self) -> Result<(), DesktopBackendError> {
        self.request_shutdown();
        let mut done_rx = self.done_rx.clone();
        while !*done_rx.borrow_and_update() {
            if done_rx.changed().await.is_err() {
                break;
            }
        }
        self.outcome
            .lock()
            .expect("outcome lock poisoned")
            .take_or_replay()
    }

    /// Initiate graceful shutdown and wait synchronously for backend cleanup to finish.
    pub fn shutdown_blocking(&self) -> Result<(), DesktopBackendError> {
        self.request_shutdown();
        self.join_worker();
        self.outcome
            .lock()
            .expect("outcome lock poisoned")
            .take_or_replay()
    }

    fn join_worker(&self) {
        let worker = self.worker.lock().expect("worker lock poisoned").take();
        if let Some(handle) = worker
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        self.request_shutdown();
        let worker = self.worker.get_mut().expect("worker lock poisoned").take();
        if let Some(handle) = worker
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

pub async fn run_backend_session<P, W, R, E>(
    backend_io: BackendIo<P, W, R, E>,
    expected_backend_version: &str,
    snapshot_tx: watch::Sender<BackendSnapshot>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), DesktopBackendError>
where
    P: Process,
    W: AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + Unpin + Send + 'static,
    E: AsyncRead + Unpin + Send + 'static,
{
    let BackendIo {
        process: mut backend,
        stdin,
        stdout,
        stderr,
    } = backend_io;

    let (writer_tx, writer_rx) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
    let (handshake_tx, handshake_rx) = oneshot::channel();
    let (event_tx, mut event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let event_wire_budget = Arc::new(Semaphore::new(EVENT_RETAINED_WIRE_BYTES));
    let (reader_outcome_tx, reader_outcome_rx) = oneshot::channel();
    let (writer_outcome_tx, writer_outcome_rx) = oneshot::channel();

    let mut writer = Some(tokio::spawn(async move {
        let _ = writer_outcome_tx.send(
            writer_task(stdin, writer_rx)
                .await
                .map_err(DesktopBackendError::from),
        );
    }));
    let mut writer_outcome = Some(writer_outcome_rx);
    let reader = tokio::spawn(stdout_reader_task(
        stdout,
        handshake_tx,
        event_tx,
        event_wire_budget,
        reader_outcome_tx,
        |event| BackendEvent::from_live(&event).map_err(DesktopBackendError::from),
    ));
    let stderr_drainer = tokio::spawn(stderr_drainer_task(stderr));
    let mut reader_outcome = Some(reader_outcome_rx);

    let mut ready_event: Option<QueuedEvent<BackendEvent>> = None;
    let mut cancelled_before_handshake = false;

    let session_result = async {
        let contract = tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => {
                cancelled_before_handshake = true;
                snapshot_tx.send_modify(|snap| snap.status = ConnectionStatus::ShuttingDown);
                return Ok(());
            }
            handshake = perform_handshake_with_capabilities(
                &writer_tx,
                handshake_rx,
                FRONTEND_NAME,
                expected_backend_version,
                SUPPORTED_CAPABILITIES,
                &[],
            ) => handshake?,
        };

        let max_client_frame = contract.max_client_frame_bytes;
        snapshot_tx.send_modify(|snap| snap.apply_handshake(&contract));

        let mut ui_state = UiState::unconfigured().with_frontend_label("Wisp Desktop");
        let mut ids = SequentialCommandIds::default();

        for action in [
            UiAction::StartupHydration,
            UiAction::LoadConnectionCatalog,
            UiAction::LoadModelCatalog,
            UiAction::LoadCommandCatalog,
            UiAction::LoadInitialMode,
            UiAction::LoadSkills,
            UiAction::Permissions(None),
        ] {
            let effects = reduce(&mut ui_state, action, &mut ids)?;
            dispatch_command_effects(effects, &writer_tx, max_client_frame).await?;
        }
        snapshot_tx.send_modify(|snap| snap.apply_ui_state(&ui_state));

        let mut events_open = true;
        let mut reader_eof = false;

        let loop_exit = loop {
            if *shutdown_rx.borrow() {
                break Ok(());
            }
            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown_rx) => {
                    break Ok(());
                }
                event = receive_event(&mut event_rx, events_open) => {
                    match event {
                        Some(queued) => {
                            let effects =
                                reduce(&mut ui_state, UiAction::BackendEvent(queued.event), &mut ids)?;
                            dispatch_command_effects(effects, &writer_tx, max_client_frame).await?;
                            snapshot_tx.send_modify(|snap| snap.apply_ui_state(&ui_state));
                        }
                        None => events_open = false,
                    }
                }
                writer_res = receive_writer_outcome(&mut writer_outcome) => {
                    writer_outcome = None;
                    match writer_res {
                        Ok(()) => break Err(DesktopBackendError::Client(ClientError::WriterStopped)),
                        Err(err) => break Err(err),
                    }
                }
                outcome = receive_reader_outcome(&mut reader_outcome) => {
                    reader_outcome = None;
                    match outcome {
                        Ok(ReaderTermination::Eof) => {
                            reader_eof = true;
                            break Ok(());
                        }
                        Err(err) => break Err(err),
                    }
                }
            }
        };
        loop_exit?;

        if reader_eof {
            while let Ok(queued) = event_rx.try_recv() {
                let effects =
                    reduce(&mut ui_state, UiAction::BackendEvent(queued.event), &mut ids)?;
                dispatch_command_effects(effects, &writer_tx, max_client_frame).await?;
                snapshot_tx.send_modify(|snap| snap.apply_ui_state(&ui_state));
            }
            let _ = backend.wait_gracefully(Duration::from_millis(100)).await?;
            return Err(match backend.try_wait()? {
                Some(status) => DesktopBackendError::Client(classify_backend_exit(status)),
                None => DesktopBackendError::Client(ClientError::BackendStreamEnded),
            });
        }

        snapshot_tx.send_modify(|snap| snap.status = ConnectionStatus::ShuttingDown);
        let mut shutdown = ShutdownObservation::new(ids.next_prefixed_id("shutdown"));
        let mut events_open = shutdown
            .flush_writer(
                &writer_tx,
                max_client_frame,
                ShutdownSources {
                    events: &mut event_rx,
                    ready_event: &mut ready_event,
                    reader: &mut reader_outcome,
                    writer: &mut writer_outcome,
                },
                observe_shutdown_event,
            )
            .await?;

        let shutdown_writer = writer.take().expect("RPC writer is still owned");
        finish_task("RPC writer", shutdown_writer).await?;

        let deadline = Instant::now() + GRACEFUL_SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = backend.try_wait()? {
                shutdown.observe_exit(status)?;
            }
            poll_shutdown_reader(&mut reader_outcome)?;
            if shutdown.completed() && reader_outcome.is_none() {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                event = receive_event(&mut event_rx, events_open) => {
                    match event {
                        Some(event) => observe_shutdown_event(&mut shutdown, &event.event)?,
                        None => events_open = false,
                    }
                }
                outcome = receive_reader_outcome(&mut reader_outcome) => {
                    reader_outcome = None;
                    shutdown_reader_outcome(outcome)?;
                }
                _ = tokio::time::sleep(remaining.min(Duration::from_millis(100))) => {}
            }
        }
        if let Some(status) = backend.try_wait()? {
            shutdown.observe_exit(status)?;
        }
        poll_shutdown_reader(&mut reader_outcome)?;
        if shutdown.completed() && reader_outcome.is_none() {
            return Ok(());
        }
        Err(DesktopBackendError::Client(shutdown.deadline_error()))
    }
    .await;

    let _ = writer_tx.try_send(WriterMessage::Close);
    drop(writer_tx);
    let _ = abandon_events(&mut event_rx, ready_event.take()).await;

    let cleanup = if cancelled_before_handshake {
        match backend.wait_gracefully(Duration::from_millis(250)).await {
            Ok(true) => Ok(()),
            Ok(false) => match backend.terminate_then_kill().await {
                Ok(CleanupOutcome::AlreadyExited | CleanupOutcome::Terminated) => Ok(()),
                Ok(other) => cleanup_outcome_result(other).map_err(DesktopBackendError::from),
                Err(err) => Err(DesktopBackendError::from(err)),
            },
            Err(err) => Err(DesktopBackendError::from(err)),
        }
    } else {
        match backend.wait_gracefully(Duration::from_millis(100)).await {
            Ok(true) => Ok(()),
            Ok(false) => backend
                .terminate_then_kill()
                .await
                .and_then(cleanup_outcome_result)
                .map_err(DesktopBackendError::from),
            Err(err) => Err(DesktopBackendError::from(err)),
        }
    };

    let writer_result = match writer {
        Some(handle) => match finish_task("RPC writer", handle).await {
            Ok(()) => {
                let res = finish_writer(&mut writer_outcome).await;
                if cancelled_before_handshake && is_benign_early_writer_error(&res) {
                    Ok(())
                } else {
                    res
                }
            }
            Err(err) => Err(DesktopBackendError::from(err)),
        },
        None => Ok(()),
    };
    let reader_result = finish_task("RPC reader", reader)
        .await
        .map_err(DesktopBackendError::from);
    let stderr_result = finish_task("stderr drainer", stderr_drainer)
        .await
        .map_err(DesktopBackendError::from)
        .and_then(|res| res.map_err(DesktopBackendError::from));

    let final_result = session_result
        .and(cleanup)
        .and(writer_result)
        .and(reader_result);
    let stderr_tail = stderr_result
        .as_ref()
        .ok()
        .and_then(format_sanitized_stderr);

    let final_result = final_result.and(stderr_result.map(|_| ()));
    match &final_result {
        Ok(()) => snapshot_tx.send_modify(|snap| {
            snap.status = ConnectionStatus::Disconnected;
            snap.stderr_tail = stderr_tail;
        }),
        Err(err) => {
            let msg = sanitize_diagnostic(&err.to_string());
            snapshot_tx.send_modify(|snap| {
                snap.status = ConnectionStatus::Failed(msg);
                snap.stderr_tail = stderr_tail;
            });
        }
    }

    final_result
}

async fn receive_writer_outcome(
    outcome: &mut Option<oneshot::Receiver<Result<(), DesktopBackendError>>>,
) -> Result<(), DesktopBackendError> {
    match outcome {
        Some(rx) => match rx.await {
            Ok(res) => res,
            Err(_) => Err(DesktopBackendError::Client(ClientError::WriterStopped)),
        },
        None => pending().await,
    }
}

fn is_benign_early_writer_error(res: &Result<(), DesktopBackendError>) -> bool {
    match res {
        Err(DesktopBackendError::Client(ClientError::WriterStopped)) => true,
        Err(DesktopBackendError::Client(ClientError::Io(io_err))) => {
            io_err.kind() == std::io::ErrorKind::BrokenPipe
        }
        Err(DesktopBackendError::Io(io_err)) => io_err.kind() == std::io::ErrorKind::BrokenPipe,
        _ => false,
    }
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn dispatch_command_effects(
    effects: Vec<UiEffect>,
    writer: &mpsc::Sender<WriterMessage>,
    max_client_frame: usize,
) -> Result<(), DesktopBackendError> {
    for effect in effects {
        if let UiEffect::SendCommand(command) = effect {
            send_value(writer, &command, max_client_frame).await?;
        }
    }
    Ok(())
}

fn observe_shutdown_event(
    shutdown: &mut ShutdownObservation,
    event: &BackendEvent,
) -> Result<(), DesktopBackendError> {
    if let BackendEvent::CommandFinished {
        command_id,
        command_type,
        ok,
        error,
    } = event
    {
        shutdown.observe_command_finished(command_id, command_type, *ok, error.as_deref())?;
    }
    Ok(())
}

fn format_sanitized_stderr(capture: &StderrCapture) -> Option<String> {
    if capture.bytes.is_empty() {
        return None;
    }
    let raw = String::from_utf8_lossy(&capture.bytes);
    let sanitized = sanitize_control_text(&raw);
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated = if trimmed.len() > STDERR_SNAPSHOT_MAX_BYTES {
        let mut start = trimmed.len() - STDERR_SNAPSHOT_MAX_BYTES;
        while !trimmed.is_char_boundary(start) {
            start += 1;
        }
        &trimmed[start..]
    } else {
        trimmed
    };
    Some(truncated.to_owned())
}

const fn agent_mode_label(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Build => "build",
        AgentMode::Plan => "plan",
    }
}

const fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::Auto => "auto",
        PermissionMode::AutoCommands => "auto_commands",
        PermissionMode::Yolo => "yolo",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::future::Future;
    use std::os::unix::process::ExitStatusExt;
    use std::pin::Pin;
    use std::process::ExitStatus;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, duplex};

    struct FakeProcess {
        exited: Arc<std::sync::atomic::AtomicBool>,
        on_terminate: Option<Arc<tokio::sync::Notify>>,
    }

    impl Process for FakeProcess {
        fn try_wait(&mut self) -> Result<Option<ExitStatus>, ClientError> {
            Ok(self
                .exited
                .load(std::sync::atomic::Ordering::Acquire)
                .then(|| ExitStatus::from_raw(0)))
        }

        async fn wait_gracefully(&mut self, timeout: Duration) -> Result<bool, ClientError> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.try_wait()?.is_some() {
                    return Ok(true);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(self.try_wait()?.is_some())
        }

        async fn terminate_then_kill(&mut self) -> Result<CleanupOutcome, ClientError> {
            self.exited
                .store(true, std::sync::atomic::Ordering::Release);
            if let Some(notify) = &self.on_terminate {
                notify.notify_one();
            }
            Ok(CleanupOutcome::Terminated)
        }
    }

    struct GatedFailWriter {
        inner: DuplexStream,
        current_line: Vec<u8>,
        stall_next_frame: bool,
        gated_tx: Option<oneshot::Sender<()>>,
        fail_gate_rx: oneshot::Receiver<()>,
    }

    impl AsyncWrite for GatedFailWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            // Stall on the frame immediately following `get_skills` (`get_permission_mode`),
            // once `run_backend_session` has queued all hydration commands and entered `tokio::select!`.
            if self.stall_next_frame {
                if let Some(tx) = self.gated_tx.take() {
                    let _ = tx.send(());
                }
                return match Pin::new(&mut self.fail_gate_rx).poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(_) => Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "injected writer failure",
                    ))),
                };
            }
            match Pin::new(&mut self.inner).poll_write(cx, buf) {
                Poll::Ready(Ok(n)) => {
                    for &byte in &buf[..n] {
                        if byte == b'\n' {
                            if serde_json::from_slice::<Value>(&self.current_line)
                                .ok()
                                .and_then(|v| {
                                    v.get("type").and_then(Value::as_str).map(str::to_owned)
                                })
                                .as_deref()
                                == Some("get_skills")
                            {
                                self.stall_next_frame = true;
                            }
                            self.current_line.clear();
                        } else {
                            self.current_line.push(byte);
                        }
                    }
                    Poll::Ready(Ok(n))
                }
                other => other,
            }
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    async fn read_json_line(reader: &mut BufReader<DuplexStream>) -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF while waiting for client RPC frame");
        serde_json::from_str(&line).unwrap()
    }

    async fn write_json_line(writer: &mut DuplexStream, payload: Value) {
        let mut bytes = serde_json::to_vec(&payload).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn fake_backend_session_hydrates_state_sanitizes_and_shuts_down_cleanly() {
        let expected_version =
            wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let (client_stdin, server_stdin) = duplex(16384);
        let (server_stdout, client_stdout) = duplex(16384);
        let (server_stderr, client_stderr) = duplex(1024);

        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exited_server = Arc::clone(&exited);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_stdin);
            let mut writer = server_stdout;
            let _stderr = server_stderr;

            let handshake = read_json_line(&mut reader).await;
            assert_eq!(handshake["type"], "rpc.handshake.request");
            assert_eq!(handshake["frontend_name"], FRONTEND_NAME);
            assert_eq!(handshake["supported_capabilities"], json!([]));

            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.handshake.accepted",
                    "backend_package_version": expected_version,
                    "capabilities": [],
                    "limits": {
                        "max_client_frame_bytes": 65536,
                        "max_server_frame_bytes": 262144
                    }
                }),
            )
            .await;

            // Respond to initial hydration commands until shutdown arrives.
            loop {
                let cmd = read_json_line(&mut reader).await;
                let cmd_id = cmd["id"].as_str().unwrap().to_owned();
                let cmd_type = cmd["type"].as_str().unwrap().to_owned();
                let ts = "2026-01-02T03:04:05Z";
                match cmd_type.as_str() {
                    "get_messages" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.workspace",
                                "timestamp": ts,
                                "cwd": "/tmp/\u{202e}demo\nproject",
                                "git_branch": "main\x1b[31m",
                                "session_images_dir": null
                            }),
                        )
                        .await;
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.messages",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "messages": [],
                                "truncated": false
                            }),
                        )
                        .await;
                    }
                    "get_connection_catalog" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.connection_catalog",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "catalog": { "providers": [] }
                            }),
                        )
                        .await;
                    }
                    "get_model_catalog" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.model_catalog",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "catalog": {
                                    "selection": {
                                        "provider": "fake",
                                        "model": "fake",
                                        "effort": "medium"
                                    },
                                    "providers": []
                                }
                            }),
                        )
                        .await;
                    }
                    "get_commands" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.commands",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "commands": []
                            }),
                        )
                        .await;
                    }
                    "get_state" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.state",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "state": {
                                    "provider": "fake",
                                    "model": "fake",
                                    "mode": "build",
                                    "effort": "medium",
                                    "auto_compaction_enabled": true,
                                    "web_search": false,
                                    "steering_mode": "one_at_a_time",
                                    "follow_up_mode": "all",
                                    "pending_steering_count": 0,
                                    "pending_follow_up_count": 0
                                }
                            }),
                        )
                        .await;
                    }
                    "get_skills" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.skills",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "catalog": { "entries": [], "diagnostics": [], "project_trusted": false }
                            }),
                        )
                        .await;
                    }
                    "get_permissions" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.permissions",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "permissions": {
                                    "mode": "ask",
                                    "saved_mode": null,
                                    "project_path": null,
                                    "session_only_yolo": false,
                                    "command_allow_rules": []
                                }
                            }),
                        )
                        .await;
                    }
                    "shutdown" => {
                        write_json_line(
                            &mut writer,
                            json!({
                                "type": "rpc.command.finished",
                                "timestamp": ts,
                                "command_id": cmd_id,
                                "command_type": "shutdown",
                                "ok": true,
                                "error": null
                            }),
                        )
                        .await;
                        drop(writer);
                        exited_server.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    _ => {}
                }
                write_json_line(
                    &mut writer,
                    json!({
                        "type": "rpc.command.finished",
                        "timestamp": ts,
                        "command_id": cmd_id,
                        "command_type": cmd_type,
                        "ok": true,
                        "error": null
                    }),
                )
                .await;
            }
        });

        let (snapshot_tx, mut snapshot_rx) =
            watch::channel(BackendSnapshot::connecting(None, None));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let expected = wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let session = tokio::spawn(async move {
            run_backend_session(
                BackendIo {
                    process: FakeProcess {
                        exited,
                        on_terminate: None,
                    },
                    stdin: client_stdin,
                    stdout: client_stdout,
                    stderr: client_stderr,
                },
                &expected,
                snapshot_tx,
                shutdown_rx,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            while !snapshot_rx.borrow().hydration_complete {
                snapshot_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("timed out waiting for hydration");

        let hydrated = snapshot_rx.borrow().clone();
        assert_eq!(hydrated.status, ConnectionStatus::Connected);
        assert!(hydrated.capabilities.is_empty());
        assert_eq!(hydrated.provider.as_deref(), Some("fake"));
        assert_eq!(hydrated.model.as_deref(), Some("fake"));
        assert_eq!(hydrated.mode.as_deref(), Some("build"));
        assert_eq!(
            hydrated.workspace_cwd.as_deref(),
            Some("/tmp/\u{FFFD}demo project")
        );
        assert_eq!(hydrated.git_branch.as_deref(), Some("main\u{FFFD}[31m"));
        assert_eq!(hydrated.catalogs.permission_mode.as_deref(), Some("ask"));

        let _ = shutdown_tx.send(true);
        session.await.unwrap().expect("clean session exit");
        server.await.unwrap();
        assert_eq!(snapshot_rx.borrow().status, ConnectionStatus::Disconnected);
    }

    #[tokio::test]
    async fn early_shutdown_during_handshake_terminates_cleanly() {
        let (client_stdin, _server_stdin) = duplex(4096);
        let (server_stdout, client_stdout) = duplex(4096);
        let (server_stderr, client_stderr) = duplex(1024);
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let (snapshot_tx, snapshot_rx) = watch::channel(BackendSnapshot::connecting(None, None));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let expected = wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));

        let session = tokio::spawn(async move {
            run_backend_session(
                BackendIo {
                    process: FakeProcess {
                        exited,
                        on_terminate: None,
                    },
                    stdin: client_stdin,
                    stdout: client_stdout,
                    stderr: client_stderr,
                },
                &expected,
                snapshot_tx,
                shutdown_rx,
            )
            .await
        });

        let _ = shutdown_tx.send(true);
        drop(server_stdout);
        drop(server_stderr);

        session
            .await
            .unwrap()
            .expect("early shutdown during handshake must succeed cleanly");
        assert_eq!(snapshot_rx.borrow().status, ConnectionStatus::Disconnected);
    }

    #[tokio::test]
    async fn handshake_version_mismatch_is_reported() {
        let (client_stdin, server_stdin) = duplex(4096);
        let (server_stdout, client_stdout) = duplex(4096);
        let (server_stderr, client_stderr) = duplex(1024);
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_stdin);
            let mut writer = server_stdout;
            let _stderr = server_stderr;
            let _ = read_json_line(&mut reader).await;
            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.handshake.accepted",
                    "backend_package_version": "99.0.0",
                    "capabilities": [],
                    "limits": {
                        "max_client_frame_bytes": 65536,
                        "max_server_frame_bytes": 262144
                    }
                }),
            )
            .await;
        });

        let (snapshot_tx, snapshot_rx) = watch::channel(BackendSnapshot::connecting(None, None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let expected = wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let err = run_backend_session(
            BackendIo {
                process: FakeProcess {
                    exited,
                    on_terminate: None,
                },
                stdin: client_stdin,
                stdout: client_stdout,
                stderr: client_stderr,
            },
            &expected,
            snapshot_tx,
            shutdown_rx,
        )
        .await
        .unwrap_err();
        server.await.unwrap();
        assert!(matches!(
            err,
            DesktopBackendError::Client(ClientError::BackendVersionMismatch { .. })
        ));
        assert!(matches!(
            snapshot_rx.borrow().status,
            ConnectionStatus::Failed(_)
        ));
    }

    #[tokio::test]
    async fn handshake_rejected_is_reported() {
        let (client_stdin, server_stdin) = duplex(4096);
        let (server_stdout, client_stdout) = duplex(4096);
        let (server_stderr, client_stderr) = duplex(1024);
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_stdin);
            let mut writer = server_stdout;
            let _stderr = server_stderr;
            let _ = read_json_line(&mut reader).await;
            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.handshake.rejected",
                    "backend_package_version": "0.17.2",
                    "code": "unsupported_capability",
                    "message": "denied by server"
                }),
            )
            .await;
        });

        let (snapshot_tx, snapshot_rx) = watch::channel(BackendSnapshot::connecting(None, None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let expected = wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let err = run_backend_session(
            BackendIo {
                process: FakeProcess {
                    exited,
                    on_terminate: None,
                },
                stdin: client_stdin,
                stdout: client_stdout,
                stderr: client_stderr,
            },
            &expected,
            snapshot_tx,
            shutdown_rx,
        )
        .await
        .unwrap_err();
        server.await.unwrap();
        assert!(
            matches!(
                err,
                DesktopBackendError::Client(ClientError::HandshakeRejected { .. })
            ),
            "unexpected error: {err:?}"
        );
        assert!(matches!(
            snapshot_rx.borrow().status,
            ConnectionStatus::Failed(_)
        ));
    }

    #[test]
    fn failed_snapshot_sanitizes_control_and_bidi_sequences() {
        let snap = BackendSnapshot::failed("path \x1b[31m\u{202e}evil");
        let ConnectionStatus::Failed(msg) = snap.status else {
            panic!("expected failed status");
        };
        assert!(!msg.contains('\x1b'));
        assert!(!msg.contains('\u{202e}'));
        assert_eq!(msg, "path \u{FFFD}[31m\u{FFFD}evil");
    }

    #[tokio::test]
    async fn writer_failure_after_intervening_event_fails_session() {
        let expected_version =
            wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let (client_stdin, server_stdin) = duplex(16384);
        let (server_stdout, client_stdout) = duplex(16384);
        let (server_stderr, client_stderr) = duplex(1024);

        let (gated_tx, gated_rx) = oneshot::channel();
        let (fail_gate_tx, fail_gate_rx) = oneshot::channel();
        let gated_writer = GatedFailWriter {
            inner: client_stdin,
            current_line: Vec::new(),
            stall_next_frame: false,
            gated_tx: Some(gated_tx),
            fail_gate_rx,
        };

        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let terminated = Arc::new(tokio::sync::Notify::new());
        let event_one_seen = Arc::new(tokio::sync::Notify::new());
        let event_two_seen = Arc::new(tokio::sync::Notify::new());

        let terminated_server = Arc::clone(&terminated);
        let event_one_seen_server = Arc::clone(&event_one_seen);
        let event_two_seen_server = Arc::clone(&event_two_seen);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_stdin);
            let mut writer = server_stdout;
            let _stderr = server_stderr;

            let _handshake = read_json_line(&mut reader).await;
            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.handshake.accepted",
                    "backend_package_version": expected_version,
                    "capabilities": [],
                    "limits": {
                        "max_client_frame_bytes": 65536,
                        "max_server_frame_bytes": 262144
                    }
                }),
            )
            .await;

            // Drain startup hydration commands through `get_skills` so `get_permission_mode`
            // reaches `writer_task` and stalls inside `GatedFailWriter::poll_write`.
            loop {
                let cmd = read_json_line(&mut reader).await;
                if cmd["type"] == "get_skills" {
                    break;
                }
            }
            gated_rx.await.unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;

            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.workspace",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "cwd": "/tmp/first",
                    "git_branch": null,
                    "session_images_dir": null
                }),
            )
            .await;
            event_one_seen_server.notified().await;
            tokio::time::sleep(Duration::from_millis(15)).await;

            write_json_line(
                &mut writer,
                json!({
                    "type": "rpc.workspace",
                    "timestamp": "2026-01-02T03:04:06Z",
                    "cwd": "/tmp/second",
                    "git_branch": null,
                    "session_images_dir": null
                }),
            )
            .await;
            event_two_seen_server.notified().await;

            // Unblock the stalled write with BrokenPipe while stdout stays open.
            let _ = fail_gate_tx.send(());
            terminated_server.notified().await;
        });

        let (snapshot_tx, mut snapshot_rx) =
            watch::channel(BackendSnapshot::connecting(None, None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let expected = wisp_client::lifecycle::python_package_version(env!("CARGO_PKG_VERSION"));
        let session = tokio::spawn(async move {
            run_backend_session(
                BackendIo {
                    process: FakeProcess {
                        exited,
                        on_terminate: Some(terminated),
                    },
                    stdin: gated_writer,
                    stdout: client_stdout,
                    stderr: client_stderr,
                },
                &expected,
                snapshot_tx,
                shutdown_rx,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while snapshot_rx.borrow().workspace_cwd.as_deref() != Some("/tmp/first") {
                snapshot_rx.changed().await.unwrap();
            }
            event_one_seen.notify_one();
            while snapshot_rx.borrow().workspace_cwd.as_deref() != Some("/tmp/second") {
                snapshot_rx.changed().await.unwrap();
            }
            event_two_seen.notify_one();
        })
        .await
        .expect("timed out waiting for intervening workspace events");

        let err = tokio::time::timeout(Duration::from_secs(2), session)
            .await
            .expect("session hung instead of surfacing writer failure after select cancellation")
            .unwrap()
            .unwrap_err();
        server.await.unwrap();

        assert!(
            matches!(
                err,
                DesktopBackendError::Client(ClientError::Io(ref io_err))
                    if io_err.kind() == std::io::ErrorKind::BrokenPipe
            ),
            "unexpected error: {err:?}"
        );
        assert!(matches!(
            snapshot_rx.borrow().status,
            ConnectionStatus::Failed(_)
        ));
    }
}
