use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wisp_client::lifecycle::python_package_version;
use wisp_desktop::backend::{BackendHandle, ConnectionStatus};
use wisp_desktop::launch::{BACKEND_BIN_ENV, BackendSource, LaunchConfig};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("create temporary smoke test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn live_rpc_backend_handshakes_hydrates_and_shuts_down_cleanly() {
    let sandbox = TempDirGuard::new("wisp-desktop-smoke");
    let workspace = sandbox.path().join("workspace");
    let sessions = sandbox.path().join("sessions");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&sessions).unwrap();

    let expected_version = python_package_version(env!("CARGO_PKG_VERSION"));
    let config = LaunchConfig {
        workspace_dir: workspace.clone(),
        provider: Some("fake".to_owned()),
        session_dir: Some(sessions),
        backend_override: None,
        expected_backend_version: expected_version.clone(),
    };

    let (handle, mut snapshot_rx) =
        BackendHandle::start(config).expect("failed to start live backend process");

    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let current = snapshot_rx.borrow().clone();
            if let ConnectionStatus::Failed(err) = &current.status {
                panic!(
                    "live backend failed during startup/hydration: {err} (stderr: {:?})",
                    current.stderr_tail
                );
            }
            if current.hydration_complete {
                break;
            }
            snapshot_rx
                .changed()
                .await
                .expect("snapshot channel closed before hydration completed");
        }
    })
    .await
    .expect("timed out waiting for live backend hydration");

    let snapshot = snapshot_rx.borrow().clone();
    assert_eq!(snapshot.status, ConnectionStatus::Connected);
    assert!(snapshot.backend_path.as_ref().is_some_and(|p| p.is_file()));
    if env::var_os(BACKEND_BIN_ENV).is_none() {
        assert_eq!(snapshot.backend_source, Some(BackendSource::DevVirtualenv));
    }
    assert_eq!(
        snapshot.backend_version.as_deref(),
        Some(expected_version.as_str())
    );
    assert!(
        snapshot.capabilities.is_empty(),
        "expected no negotiated capabilities until desktop implements handlers, got {:?}",
        snapshot.capabilities,
    );
    assert_eq!(snapshot.provider.as_deref(), Some("fake"));
    assert_eq!(snapshot.mode.as_deref(), Some("build"));

    let canonical_workspace = fs::canonicalize(&workspace).unwrap_or(workspace);
    let reported_cwd = snapshot
        .workspace_cwd
        .as_deref()
        .map(PathBuf::from)
        .map(|p| fs::canonicalize(&p).unwrap_or(p));
    assert_eq!(reported_cwd.as_ref(), Some(&canonical_workspace));

    assert!(
        snapshot.catalogs.commands > 0,
        "expected non-empty command catalog"
    );
    assert!(
        snapshot.catalogs.connection_providers > 0,
        "expected non-empty connection catalog"
    );
    assert!(
        snapshot.catalogs.permission_mode.is_some(),
        "expected hydrated permission_mode before hydration_complete"
    );

    handle
        .shutdown_async()
        .await
        .expect("live backend did not shut down cleanly over RPC");
    assert_eq!(snapshot_rx.borrow().status, ConnectionStatus::Disconnected);
}
