use super::*;
use crate::runtime::{BackendIo, EventSource, Process, TerminalSession};
use crossterm::event::{KeyEventState, MouseEventKind};
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

struct ScriptedEvents {
    events: VecDeque<io::Result<Event>>,
    poll_error: Option<io::ErrorKind>,
}

impl ScriptedEvents {
    fn new(events: impl IntoIterator<Item = Event>) -> Self {
        Self {
            events: events.into_iter().map(Ok).collect(),
            poll_error: None,
        }
    }
}

impl EventSource for ScriptedEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        if let Some(kind) = self.poll_error.take() {
            return Err(kind.into());
        }
        // Crossterm's use-dev-tty parser is skipped with a zero timeout,
        // even for a burst that was already read from the terminal.
        Ok(!timeout.is_zero() && !self.events.is_empty())
    }

    fn read(&mut self) -> io::Result<Event> {
        self.events
            .pop_front()
            .expect("read must follow a ready poll")
    }
}

fn inputs(source: ScriptedEvents, mouse_enabled: bool) -> (Result<(), Error>, Vec<Input>) {
    let (sender, mut receiver) = mpsc::channel(64);
    let (stop, stop_rx) = watch::channel(false);
    // An exhausted script returns a false poll, where a closed stop channel ends input.
    drop(stop);
    let result = input_task(
        sender,
        stop_rx,
        &crate::external_editor::InputGate::default(),
        mouse_enabled,
        source,
    );
    let mut received = Vec::new();
    while let Ok(input) = receiver.try_recv() {
        received.push(input.input);
    }
    (result, received)
}

fn wheel(kind: MouseEventKind) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: 2,
        row: 3,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn input_forwards_focus_ignores_releases() {
    let key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
    let repeat = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..key
    };
    let release = KeyEvent {
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
        ..key
    };
    let (result, received) = inputs(
        ScriptedEvents::new([
            Event::FocusGained,
            Event::Key(release),
            Event::Key(key),
            Event::Key(repeat),
            Event::Paste("paste\ntext".into()),
            Event::Resize(80, 24),
            Event::FocusLost,
        ]),
        false,
    );
    result.unwrap();
    assert!(
        matches!(&received[..], [Input::Focus(true), Input::Key(a), Input::Key(b), Input::Paste(text), Input::Redraw, Input::Focus(false)]
        if *a == key && *b == repeat && text == "paste\ntext")
    );
}

#[test]
fn input_burst_survives_backpressure() {
    let (sender, mut receiver) = mpsc::channel(1);
    let (stop, stop_rx) = watch::channel(false);
    drop(stop);
    let down = Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let approve = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let source = ScriptedEvents::new([down.clone(), down, approve]);
    let producer = std::thread::spawn(move || {
        input_task(sender, stop_rx, &InputGate::default(), false, source)
    });
    let first = receiver.blocking_recv().unwrap();
    let paint = std::time::Instant::now();
    receiver.blocking_recv().unwrap();
    let last = receiver.blocking_recv().unwrap();
    producer.join().unwrap().unwrap();
    assert!(matches!(last.input, Input::Key(key) if key.code == KeyCode::Char('y')));
    assert_eq!(last.read_at, first.read_at);
    assert!(last.read_at <= paint);
}

#[test]
fn input_batches_scroll_without_losing_the_deferred_event() {
    let (result, received) = inputs(
        ScriptedEvents::new([
            wheel(MouseEventKind::ScrollDown),
            wheel(MouseEventKind::ScrollDown),
            Event::Paste("after scroll".into()),
            wheel(MouseEventKind::ScrollUp),
            wheel(MouseEventKind::Down(crossterm::event::MouseButton::Left)),
        ]),
        true,
    );
    result.unwrap();
    assert!(
        matches!(&received[..], [Input::Scroll(down), Input::Paste(text), Input::Scroll(up), Input::Mouse(_)]
        if down.lines == 2 && up.lines == -1 && text == "after scroll")
    );
    let (result, received) = inputs(
        ScriptedEvents::new([wheel(MouseEventKind::ScrollDown), Event::Resize(90, 30)]),
        false,
    );
    result.unwrap();
    assert!(matches!(&received[..], [Input::Redraw]));
}

#[test]
fn input_distinguishes_poll_failure_from_a_forwarded_read_failure() {
    let (result, received) = inputs(
        ScriptedEvents {
            events: VecDeque::new(),
            poll_error: Some(io::ErrorKind::Interrupted),
        },
        false,
    );
    assert!(matches!(result, Err(Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted));
    assert!(received.is_empty());
    let (result, received) = inputs(
        ScriptedEvents {
            events: [Err(io::Error::other("read failed"))].into(),
            poll_error: None,
        },
        false,
    );
    result.unwrap();
    assert!(matches!(&received[..], [Input::Error(error)] if error.to_string() == "read failed"));
}

#[test]
fn stopped_or_disconnected_input_does_not_read_more_events() {
    let (sender, receiver) = mpsc::channel(1);
    let (_stop, stop_rx) = watch::channel(true);
    input_task(
        sender,
        stop_rx,
        &crate::external_editor::InputGate::default(),
        false,
        ScriptedEvents {
            events: VecDeque::new(),
            poll_error: Some(io::ErrorKind::Other),
        },
    )
    .unwrap();
    drop(receiver);
    for event in [
        Event::Resize(80, 24),
        Event::Paste("x".into()),
        Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        wheel(MouseEventKind::Down(crossterm::event::MouseButton::Left)),
    ] {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let (_stop, stop_rx) = watch::channel(false);
        input_task(
            sender,
            stop_rx,
            &crate::external_editor::InputGate::default(),
            true,
            ScriptedEvents {
                events: [Ok(event), Err(io::Error::other("must not read"))].into(),
                poll_error: None,
            },
        )
        .unwrap();
    }
}

#[derive(Default)]
struct ProcessState {
    exited: AtomicBool,
    escalated: AtomicBool,
}

struct FakeProcess(Arc<ProcessState>);

impl Process for FakeProcess {
    fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, wisp_client::ClientError> {
        Ok(self
            .0
            .exited
            .load(Ordering::SeqCst)
            .then(|| std::process::ExitStatus::from_raw(0)))
    }

    async fn wait_gracefully(&mut self, _: Duration) -> Result<bool, wisp_client::ClientError> {
        Ok(self.0.exited.load(Ordering::SeqCst))
    }

    async fn terminate_then_kill(
        &mut self,
    ) -> Result<wisp_client::process::CleanupOutcome, wisp_client::ClientError> {
        self.0.escalated.store(true, Ordering::SeqCst);
        Ok(wisp_client::process::CleanupOutcome::Killed)
    }
}

struct TestTerminal {
    terminal: Terminal<TestBackend>,
    restored: Arc<AtomicBool>,
    input_stopped: Arc<AtomicBool>,
}

impl TerminalSession for TestTerminal {
    type Backend = TestBackend;
    fn terminal(&mut self) -> &mut Terminal<TestBackend> {
        &mut self.terminal
    }
}

impl Drop for TestTerminal {
    fn drop(&mut self) {
        assert!(
            self.input_stopped.load(Ordering::SeqCst),
            "input must stop before terminal restoration"
        );
        self.restored.store(true, Ordering::SeqCst);
    }
}

// A blocking channel models a terminal poll without touching the real terminal.
struct ChannelEvents {
    receiver: std::sync::mpsc::Receiver<io::Result<Event>>,
    pending: Option<io::Result<Event>>,
    stopped: Arc<AtomicBool>,
}

impl EventSource for ChannelEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        self.pending = self.receiver.recv_timeout(timeout).ok();
        Ok(self.pending.is_some())
    }
    fn read(&mut self) -> io::Result<Event> {
        self.pending.take().unwrap()
    }
}

impl Drop for ChannelEvents {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

fn terminal_pair(
    receiver: std::sync::mpsc::Receiver<io::Result<Event>>,
    restored: Arc<AtomicBool>,
) -> (TestTerminal, ChannelEvents) {
    let stopped = Arc::new(AtomicBool::new(false));
    (
        TestTerminal {
            terminal: Terminal::new(TestBackend::new(80, 24)).unwrap(),
            restored,
            input_stopped: stopped.clone(),
        },
        ChannelEvents {
            receiver,
            pending: None,
            stopped,
        },
    )
}

fn cli() -> Cli {
    Cli {
        backend_pass_fd: None,
        expected_backend_version: python_package_version(env!("CARGO_PKG_VERSION")),
        backend: vec![],
    }
}

fn accepted(version: &str) -> Value {
    json!({"type": "rpc.handshake.accepted", "backend_package_version": version,
        "capabilities": [], "limits": {"max_client_frame_bytes": 8192, "max_server_frame_bytes": 8192}})
}

#[tokio::test]
async fn startup_commands_and_graceful_shutdown_use_the_real_transport() {
    run_shutdown(ShutdownBehavior::Immediate).await.unwrap();
}

#[tokio::test]
async fn zero_exit_without_shutdown_completion_is_not_success() {
    assert!(matches!(
        run_shutdown(ShutdownBehavior::MissingCompletion).await,
        Err(Error::ShutdownCompletionMissing)
    ));
}

#[tokio::test]
async fn acknowledged_shutdown_allows_slow_backend_exit() {
    run_shutdown(ShutdownBehavior::SlowExit).await.unwrap();
}

#[tokio::test]
async fn duplicate_shutdown_completion_cannot_postpone_escalation() {
    assert!(matches!(
        run_shutdown(ShutdownBehavior::Stalled).await,
        Err(Error::GracefulShutdownTimeout)
    ));
}

#[tokio::test]
async fn shutdown_grace_still_reports_trailing_reader_errors() {
    assert!(matches!(
        run_shutdown(ShutdownBehavior::BadFrame).await,
        Err(Error::InvalidProtocolFrame(_))
    ));
}

#[derive(Clone, Copy, PartialEq)]
enum ShutdownBehavior {
    Immediate,
    MissingCompletion,
    SlowExit,
    Stalled,
    BadFrame,
}

async fn run_shutdown(behavior: ShutdownBehavior) -> Result<(), Error> {
    let (stdin, backend_input) = duplex(8192);
    let (mut backend_output, stdout) = duplex(8192);
    let state = Arc::new(ProcessState::default());
    let restored = Arc::new(AtomicBool::new(false));
    let (keys, receiver) = std::sync::mpsc::channel();
    let commands = Arc::new(Mutex::new(Vec::<Value>::new()));
    let backend_state = state.clone();
    let backend_restored = restored.clone();
    let recorded = commands.clone();
    let backend = tokio::spawn(async move {
        let mut lines = BufReader::new(backend_input).lines();
        let request: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(request["type"], "rpc.handshake.request");
        assert_eq!(
            request["supported_capabilities"],
            json!([wisp_protocol::CAPABILITY_TUI_SETTINGS])
        );
        assert_eq!(request["required_capabilities"], json!([]));
        backend_output
            .write_all(format!("{}\n", accepted(&cli().expected_backend_version)).as_bytes())
            .await
            .unwrap();
        keys.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))))
        .unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let command: Value = serde_json::from_str(&line).unwrap();
            let shutdown = command["type"] == "shutdown";
            recorded.lock().unwrap().push(command);
            if shutdown {
                assert!(
                    backend_restored.load(Ordering::SeqCst),
                    "restore before shutdown"
                );
                // Input polling uses a blocking thread. Advance virtual time only after it stops.
                tokio::time::pause();
                let started = Instant::now();
                let finished = json!({"type": "rpc.command.finished", "timestamp": "2026-01-02T03:04:05Z",
                    "command_id": SHUTDOWN_COMMAND_ID, "command_type": "shutdown", "ok": true, "error": null});
                let frame = format!("{finished}\n");
                if behavior == ShutdownBehavior::Stalled {
                    // Force the first reply to arrive after the writer has finished.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                if behavior != ShutdownBehavior::MissingCompletion {
                    backend_output.write_all(frame.as_bytes()).await.unwrap();
                }
                match behavior {
                    ShutdownBehavior::Immediate | ShutdownBehavior::MissingCompletion => {}
                    ShutdownBehavior::SlowExit => tokio::time::sleep(Duration::from_secs(4)).await,
                    ShutdownBehavior::Stalled => {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        backend_output.write_all(frame.as_bytes()).await.unwrap();
                    }
                    ShutdownBehavior::BadFrame => {
                        // A reaped process can still have unread output in the pipe.
                        backend_state.exited.store(true, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        backend_output.write_all(b"not json\n").await.unwrap();
                    }
                }
                backend_state
                    .exited
                    .store(behavior != ShutdownBehavior::Stalled, Ordering::SeqCst);
                backend_output.shutdown().await.unwrap();
                assert!(lines.next_line().await.unwrap().is_none());
                return started;
            }
        }
        panic!("backend did not receive shutdown");
    });
    let terminal_restored = restored.clone();
    let result = run_with_io(
        cli(),
        Bindings::default(),
        None,
        BackendIo {
            process: FakeProcess(state.clone()),
            stdin,
            stdout,
            stderr: tokio::io::empty(),
        },
        |_, _| Ok(terminal_pair(receiver, terminal_restored)),
    )
    .await;
    let elapsed = backend.await.unwrap().elapsed();
    assert!(restored.load(Ordering::SeqCst));
    assert_eq!(
        state.escalated.load(Ordering::SeqCst),
        behavior == ShutdownBehavior::Stalled
    );
    let expected = match behavior {
        ShutdownBehavior::Immediate => 0,
        ShutdownBehavior::MissingCompletion => 2,
        ShutdownBehavior::SlowExit => 4,
        ShutdownBehavior::Stalled => 6,
        ShutdownBehavior::BadFrame => 3,
    };
    assert!(
        elapsed.abs_diff(Duration::from_secs(expected)) < Duration::from_millis(100),
        "shutdown took {elapsed:?}, expected {expected}s"
    );
    let commands = commands.lock().unwrap();
    let kinds: Vec<_> = commands
        .iter()
        .map(|command| command["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "get_messages",
            // The background process lists, running and ended, read with the history.
            "get_state",
            "get_processes",
            "get_connection_catalog",
            "get_model_catalog",
            "get_commands",
            "get_state",
            "get_skills",
            "get_permissions",
            "shutdown"
        ]
    );
    result
}

#[tokio::test]
async fn handshake_failure_skips_terminal_and_preserves_the_original_error() {
    for response in [
        String::new(),
        format!("{}\n", accepted("wrong-version")),
        "not json\n".into(),
    ] {
        let state = Arc::new(ProcessState::default());
        let result = run_with_io(
            cli(),
            Bindings::default(),
            None,
            BackendIo {
                process: FakeProcess(state.clone()),
                stdin: tokio::io::sink(),
                stdout: std::io::Cursor::new(response.clone().into_bytes()),
                stderr: tokio::io::empty(),
            },
            |_, _| -> Result<(TestTerminal, ScriptedEvents), Error> {
                panic!("terminal must not open")
            },
        )
        .await;
        if response.is_empty() {
            assert!(matches!(result, Err(Error::HandshakeEof)));
        } else if response.starts_with('{') {
            assert!(
                matches!(result, Err(Error::BackendVersionMismatch { actual, .. }) if actual == "wrong-version")
            );
        } else {
            assert!(result.is_err());
            assert!(!matches!(result, Err(Error::CleanupEscalated { .. })));
        }
        assert!(
            state.escalated.load(Ordering::SeqCst),
            "startup errors still clean up the process"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn silent_handshake_has_a_deadline_and_cleans_up() {
    let (_backend_output, stdout) = duplex(64);
    let state = Arc::new(ProcessState::default());
    let result = run_with_io(
        cli(),
        Bindings::default(),
        None,
        BackendIo {
            process: FakeProcess(state.clone()),
            stdin: tokio::io::sink(),
            stdout,
            stderr: tokio::io::empty(),
        },
        |_, _| -> Result<(TestTerminal, ScriptedEvents), Error> {
            panic!("terminal must not open")
        },
    )
    .await;
    assert!(matches!(result, Err(Error::HandshakeTimeout)));
    assert!(state.escalated.load(Ordering::SeqCst));
}

#[tokio::test]
async fn terminal_entry_failure_still_cleans_up_the_backend() {
    let state = Arc::new(ProcessState::default());
    let response = format!("{}\n", accepted(&cli().expected_backend_version));
    let result = run_with_io(
        cli(),
        Bindings::default(),
        None,
        BackendIo {
            process: FakeProcess(state.clone()),
            stdin: tokio::io::sink(),
            stdout: std::io::Cursor::new(response.into_bytes()),
            stderr: tokio::io::empty(),
        },
        |_, _| -> Result<(TestTerminal, ScriptedEvents), Error> {
            Err(io::Error::other("terminal entry failed").into())
        },
    )
    .await;
    assert!(
        matches!(result, Err(Error::Io(error)) if error.to_string() == "terminal entry failed")
    );
    assert!(state.escalated.load(Ordering::SeqCst));
}

#[tokio::test]
async fn unexpected_eof_restores_terminal_and_classifies_process_exit() {
    let state = Arc::new(ProcessState::default());
    state.exited.store(true, Ordering::SeqCst);
    let restored = Arc::new(AtomicBool::new(false));
    let terminal_restored = restored.clone();
    let (_keys, receiver) = std::sync::mpsc::channel();
    let response = format!("{}\n", accepted(&cli().expected_backend_version));
    let result = run_with_io(
        cli(),
        Bindings::default(),
        None,
        BackendIo {
            process: FakeProcess(state.clone()),
            stdin: tokio::io::sink(),
            stdout: std::io::Cursor::new(response.into_bytes()),
            stderr: tokio::io::empty(),
        },
        |_, _| Ok(terminal_pair(receiver, terminal_restored)),
    )
    .await;
    assert!(matches!(result, Err(Error::BackendExited(status)) if status.success()));
    assert!(restored.load(Ordering::SeqCst));
    assert!(!state.escalated.load(Ordering::SeqCst));
}

#[tokio::test]
async fn input_failure_restores_terminal_and_wins_over_cleanup_errors() {
    let state = Arc::new(ProcessState::default());
    let restored = Arc::new(AtomicBool::new(false));
    let terminal_restored = restored.clone();
    let (keys, receiver) = std::sync::mpsc::channel();
    keys.send(Err(io::Error::other("input read failed")))
        .unwrap();
    let (mut backend_output, stdout) = duplex(8192);
    backend_output
        .write_all(format!("{}\n", accepted(&cli().expected_backend_version)).as_bytes())
        .await
        .unwrap();
    let result = run_with_io(
        cli(),
        Bindings::default(),
        None,
        BackendIo {
            process: FakeProcess(state.clone()),
            stdin: tokio::io::sink(),
            stdout,
            stderr: tokio::io::empty(),
        },
        |_, _| Ok(terminal_pair(receiver, terminal_restored)),
    )
    .await;
    assert!(matches!(result, Err(Error::Io(error)) if error.to_string() == "input read failed"));
    assert!(restored.load(Ordering::SeqCst));
    assert!(state.escalated.load(Ordering::SeqCst));
}

#[test]
fn input_coalesces_pointer_motion_without_dropping_trailing_events() {
    let moved = |column, row| {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let source = ScriptedEvents::new([
        moved(1, 2),
        moved(12, 8),
        moved(77, 19),
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 77,
            row: 19,
            modifiers: KeyModifiers::NONE,
        }),
    ]);
    let (result, received) = inputs(source, true);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(received.len(), 2);
    assert!(matches!(
        received[0],
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 77,
            row: 19,
            ..
        })
    ));
    assert!(matches!(
        received[1],
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 77,
            row: 19,
            ..
        })
    ));

    // A motion burst exceeding MOVE_BATCH_MAX_EVENTS still forwards the trailing key.
    let mut events: Vec<Event> = (0..100).map(|idx| moved(idx, idx % 20)).collect();
    events.push(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    let (result, received) = inputs(ScriptedEvents::new(events), true);
    assert!(result.is_ok(), "{result:?}");
    assert!(received.iter().any(|input| matches!(
        input,
        Input::Key(KeyEvent {
            code: KeyCode::Char('x'),
            ..
        })
    )));
    assert!(received.len() < 10);
}

#[test]
fn input_coalesces_returning_drag() {
    use crossterm::event::MouseButton::Left;
    let pointer = |kind, column| {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row: 5,
            modifiers: KeyModifiers::NONE,
        })
    };
    let (result, received) = inputs(
        ScriptedEvents::new([
            pointer(MouseEventKind::Down(Left), 80),
            pointer(MouseEventKind::Drag(Left), 90),
            pointer(MouseEventKind::Drag(Left), 99),
            pointer(MouseEventKind::Drag(Left), 80),
            pointer(MouseEventKind::Drag(Left), 80),
            pointer(MouseEventKind::Up(Left), 81),
        ]),
        true,
    );
    assert!(result.is_ok(), "{result:?}");
    let steps: Vec<_> = received
        .into_iter()
        .map(|input| {
            let Input::Mouse(event) = input else {
                panic!("expected mouse input");
            };
            (event.kind, event.column)
        })
        .collect();
    assert_eq!(
        steps,
        [
            (MouseEventKind::Down(Left), 80),
            (MouseEventKind::Drag(Left), 99),
            (MouseEventKind::Drag(Left), 80),
            (MouseEventKind::Up(Left), 81),
        ]
    );
}
