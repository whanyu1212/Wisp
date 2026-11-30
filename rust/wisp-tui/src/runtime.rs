//! External resources used by the startup and shutdown orchestration.

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event};
use ratatui::Terminal;

use crate::terminal::{FrameBackend, TerminalGuard};

pub(super) use wisp_client::runtime::{BackendIo, Process};

/// Owns terminal restoration until the input worker has stopped.
pub(super) trait TerminalSession {
    type Backend: FrameBackend;
    fn terminal(&mut self) -> &mut Terminal<Self::Backend>;
}

impl TerminalSession for TerminalGuard {
    type Backend = crate::terminal::LiveBackend;

    fn terminal(&mut self) -> &mut Terminal<Self::Backend> {
        self.terminal()
    }
}

pub(super) trait EventSource: Send + 'static {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

pub(super) struct TerminalEvents;

impl EventSource for TerminalEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        event::poll(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        event::read()
    }
}
