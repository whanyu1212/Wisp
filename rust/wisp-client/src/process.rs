use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::{Instant, sleep};

use crate::ClientError;

const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CLEANUP_STAGE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupOutcome {
    AlreadyExited,
    Terminated,
    Killed,
}

pub struct BackendProcess {
    child: Child,
    backend_pid: Pid,
}

/// Only the launcher can transfer ownership of an open, inheritable read pipe. Never
/// close a descriptor allocated by this process or one that aliases an RPC stdio stream.
fn validate_preview_pipe(fd: i32) -> Result<(), ClientError> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::sys::stat::{SFlag, fstat};
    let valid = fd >= 3
        && fcntl(fd, FcntlArg::F_GETFD) == Ok(0)
        && fcntl(fd, FcntlArg::F_GETFL).is_ok_and(|flags| {
            let flags = OFlag::from_bits_truncate(flags);
            #[cfg(target_os = "linux")]
            if flags.contains(OFlag::O_PATH) {
                return false;
            }
            flags & OFlag::O_ACCMODE == OFlag::O_RDONLY
        })
        && fstat(fd).is_ok_and(|pipe| {
            (SFlag::from_bits_truncate(pipe.st_mode) & SFlag::S_IFMT) == SFlag::S_IFIFO
                && !(0..3).any(|stdio| {
                    fstat(stdio).is_ok_and(|s| (s.st_dev, s.st_ino) == (pipe.st_dev, pipe.st_ino))
                })
        });
    if valid {
        Ok(())
    } else {
        Err(ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected an inherited backend read pipe",
        )))
    }
}

impl BackendProcess {
    /// Spawn the backend subprocess with piped stdio and optional preview-pipe transfer.
    pub fn spawn(
        argv: &[OsString],
        preview_pipe: Option<i32>,
        removed_env_vars: &[&str],
    ) -> Result<(Self, ChildStdin, ChildStdout, ChildStderr), ClientError> {
        let (program, arguments) = argv
            .split_first()
            .ok_or(ClientError::MissingBackendCommand)?;
        let mut command = Command::new(program);
        command
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for var in removed_env_vars {
            command.env_remove(var);
        }
        if let Some(fd) = preview_pipe {
            validate_preview_pipe(fd)?;
        }
        let child = command.spawn();
        if let Some(fd) = preview_pipe {
            // The backend inherited its reader. Do not retain it or pass it on to an editor.
            nix::unistd::close(fd).map_err(std::io::Error::from)?;
        }
        let mut child = child.map_err(|source| ClientError::Spawn {
            program: program.clone(),
            source,
        })?;
        let raw_pid = child.id().ok_or(ClientError::MissingProcessId)?;
        let pid = i32::try_from(raw_pid).map_err(|_| ClientError::MissingProcessId)?;
        let stdin = child
            .stdin
            .take()
            .ok_or(ClientError::MissingProcessPipe("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(ClientError::MissingProcessPipe("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ClientError::MissingProcessPipe("stderr"))?;
        Ok((
            Self {
                child,
                backend_pid: Pid::from_raw(pid),
            },
            stdin,
            stdout,
            stderr,
        ))
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, ClientError> {
        self.child.try_wait().map_err(ClientError::Io)
    }

    pub async fn wait_gracefully(&mut self, timeout: Duration) -> Result<bool, ClientError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.try_wait()?.is_some() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(EXIT_POLL_INTERVAL).await;
        }
    }

    pub async fn terminate_then_kill(&mut self) -> Result<CleanupOutcome, ClientError> {
        if self.try_wait()?.is_some() {
            return Ok(CleanupOutcome::AlreadyExited);
        }
        self.signal_backend(Signal::SIGTERM)?;
        if self.wait_gracefully(CLEANUP_STAGE_TIMEOUT).await? {
            return Ok(CleanupOutcome::Terminated);
        }
        self.signal_backend(Signal::SIGKILL)?;
        if self.wait_gracefully(CLEANUP_STAGE_TIMEOUT).await? {
            return Ok(CleanupOutcome::Killed);
        }
        Err(ClientError::CleanupTimeout)
    }

    fn signal_backend(&self, signal: Signal) -> Result<(), ClientError> {
        match kill(self.backend_pid, signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(source) => Err(ClientError::Signal { signal, source }),
        }
    }
}

impl Drop for BackendProcess {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.signal_backend(Signal::SIGKILL);
            let _ = self.child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn path_only_fifo_is_not_a_preview_reader() {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::Mode;
        use std::os::fd::AsRawFd;
        let (read, _write) = nix::unistd::pipe().unwrap();
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}", read.as_raw_fd()));
        let fd = open(&path, OFlag::O_PATH, Mode::empty()).unwrap();
        assert!(validate_preview_pipe(fd).is_err());
        nix::unistd::close(fd).unwrap();
    }

    #[tokio::test]
    async fn terminate_stage_signals_only_the_backend_pid() {
        let argv = [OsString::from("/bin/sleep"), OsString::from("30")];
        let (mut backend, stdin, stdout, stderr) = BackendProcess::spawn(&argv, None, &[]).unwrap();
        drop((stdin, stdout, stderr));
        assert_eq!(
            backend.terminate_then_kill().await.unwrap(),
            CleanupOutcome::Terminated
        );
        assert!(backend.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn backend_inherits_the_rust_process_group() {
        use nix::unistd::getpgrp;
        use tokio::io::AsyncReadExt;

        let argv = [
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from("ps -o pgid= -p $$"),
        ];
        let (mut backend, stdin, mut stdout, stderr) =
            BackendProcess::spawn(&argv, None, &[]).unwrap();
        drop((stdin, stderr));
        let mut output = String::new();
        stdout.read_to_string(&mut output).await.unwrap();
        assert!(
            backend
                .wait_gracefully(Duration::from_secs(1))
                .await
                .unwrap()
        );
        assert_eq!(output.trim().parse::<i32>().unwrap(), getpgrp().as_raw());
    }

    #[tokio::test]
    async fn spawn_strips_configured_env_vars() {
        use tokio::io::AsyncReadExt;

        let (removed_key, _) = std::env::vars()
            .find(|(key, _)| !key.is_empty() && !key.contains('='))
            .expect("test process should have at least one environment variable");
        let env_argv = [OsString::from("/usr/bin/env")];
        let (mut backend, stdin, mut stdout, stderr) =
            BackendProcess::spawn(&env_argv, None, &[removed_key.as_str()]).unwrap();
        drop((stdin, stderr));
        let mut output = String::new();
        stdout.read_to_string(&mut output).await.unwrap();
        assert!(
            backend
                .wait_gracefully(Duration::from_secs(1))
                .await
                .unwrap()
        );
        let prefix = format!("{removed_key}=");
        assert!(!output.lines().any(|line| line.starts_with(&prefix)));
    }
}
