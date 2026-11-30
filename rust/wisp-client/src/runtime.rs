//! External process resources used by backend startup and shutdown orchestration.

use std::{process::ExitStatus, time::Duration};

use crate::{
    ClientError,
    process::{BackendProcess, CleanupOutcome},
};

pub struct BackendIo<P, W, R, E> {
    pub process: P,
    pub stdin: W,
    pub stdout: R,
    pub stderr: E,
}

pub trait Process {
    fn try_wait(&mut self) -> Result<Option<ExitStatus>, ClientError>;
    fn wait_gracefully(
        &mut self,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<bool, ClientError>> + Send;
    fn terminate_then_kill(
        &mut self,
    ) -> impl std::future::Future<Output = Result<CleanupOutcome, ClientError>> + Send;
}

impl Process for BackendProcess {
    fn try_wait(&mut self) -> Result<Option<ExitStatus>, ClientError> {
        self.try_wait()
    }

    async fn wait_gracefully(&mut self, timeout: Duration) -> Result<bool, ClientError> {
        self.wait_gracefully(timeout).await
    }

    async fn terminate_then_kill(&mut self) -> Result<CleanupOutcome, ClientError> {
        self.terminate_then_kill().await
    }
}
