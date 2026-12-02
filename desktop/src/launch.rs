use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use wisp_client::lifecycle::python_package_version;

/// Environment variable overriding the Wisp Python backend executable with an absolute path.
pub const BACKEND_BIN_ENV: &str = "WISP_DESKTOP_BACKEND_BIN";

/// Environment variable setting the default RPC workspace when `--cwd` is omitted.
pub const WORKSPACE_ENV: &str = "WISP_DESKTOP_WORKSPACE";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendSource {
    EnvOverride,
    PackagedBundle,
    DevVirtualenv,
    PathLookup,
}

impl BackendSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::EnvOverride => "WISP_DESKTOP_BACKEND_BIN",
            Self::PackagedBundle => "packaged bundle",
            Self::DevVirtualenv => "dev .venv",
            Self::PathLookup => "PATH",
        }
    }
}

impl fmt::Display for BackendSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedBackend {
    pub path: PathBuf,
    pub source: BackendSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchConfig {
    pub workspace_dir: PathBuf,
    pub provider: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub backend_override: Option<PathBuf>,
    pub expected_backend_version: String,
}

impl LaunchConfig {
    /// Resolve launch settings from environment variables and CLI arguments (without argv[0]).
    pub fn from_env_and_args<I>(args: I) -> Result<Self, LaunchError>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut cwd: Option<PathBuf> = None;
        let mut provider: Option<String> = None;
        let mut session_dir: Option<PathBuf> = None;

        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let text = arg.to_string_lossy();
            if text == "--cwd" || text == "--project-dir" {
                let value = iter.next().ok_or_else(|| {
                    LaunchError::InvalidArguments(format!("missing path value after {text}"))
                })?;
                if value.is_empty() {
                    return Err(LaunchError::InvalidArguments(format!(
                        "{text} requires a non-empty path"
                    )));
                }
                cwd = Some(PathBuf::from(value));
            } else if let Some(value) = text
                .strip_prefix("--cwd=")
                .or_else(|| text.strip_prefix("--project-dir="))
            {
                if value.is_empty() {
                    return Err(LaunchError::InvalidArguments(
                        "--cwd requires a non-empty path".to_owned(),
                    ));
                }
                cwd = Some(PathBuf::from(value));
            } else if text == "--provider" {
                let value = iter.next().ok_or_else(|| {
                    LaunchError::InvalidArguments("missing value after --provider".to_owned())
                })?;
                let provider_str = value.to_string_lossy().trim().to_owned();
                if provider_str.is_empty() {
                    return Err(LaunchError::InvalidArguments(
                        "--provider requires a non-empty name".to_owned(),
                    ));
                }
                provider = Some(provider_str);
            } else if let Some(value) = text.strip_prefix("--provider=") {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(LaunchError::InvalidArguments(
                        "--provider requires a non-empty name".to_owned(),
                    ));
                }
                provider = Some(trimmed.to_owned());
            } else if text == "--session-dir" {
                let value = iter.next().ok_or_else(|| {
                    LaunchError::InvalidArguments(
                        "missing path value after --session-dir".to_owned(),
                    )
                })?;
                if value.is_empty() {
                    return Err(LaunchError::InvalidArguments(
                        "--session-dir requires a non-empty path".to_owned(),
                    ));
                }
                session_dir = Some(PathBuf::from(value));
            } else if let Some(value) = text.strip_prefix("--session-dir=") {
                if value.is_empty() {
                    return Err(LaunchError::InvalidArguments(
                        "--session-dir requires a non-empty path".to_owned(),
                    ));
                }
                session_dir = Some(PathBuf::from(value));
            } else {
                return Err(LaunchError::InvalidArguments(format!(
                    "unrecognized argument: {text}"
                )));
            }
        }

        let workspace_dir = match cwd {
            Some(path) => path,
            None => match env::var_os(WORKSPACE_ENV) {
                Some(raw) if !raw.is_empty() => PathBuf::from(raw),
                _ => env::current_dir().map_err(LaunchError::CurrentDir)?,
            },
        };

        Ok(Self {
            workspace_dir,
            provider,
            session_dir,
            backend_override: None,
            expected_backend_version: python_package_version(env!("CARGO_PKG_VERSION")),
        })
    }

    pub fn resolve_backend(&self) -> Result<ResolvedBackend, LaunchError> {
        let env_override = env::var_os(BACKEND_BIN_ENV);
        let override_os = self
            .backend_override
            .as_deref()
            .map(Path::as_os_str)
            .or(env_override.as_deref());
        let current_exe = env::current_exe().ok();
        let dev_manifest_dir =
            cfg!(debug_assertions).then(|| Path::new(env!("CARGO_MANIFEST_DIR")));
        let path_env = env::var_os("PATH");
        resolve_backend_binary(
            override_os,
            current_exe.as_deref(),
            dev_manifest_dir,
            path_env.as_deref(),
        )
    }
}

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("{BACKEND_BIN_ENV} must be an absolute executable path: {}", .0.display())]
    RelativeBackendOverride(PathBuf),

    #[error("backend executable at {path} is unusable: {reason}")]
    InvalidBackendOverride { path: PathBuf, reason: String },

    #[error("could not find a `wisp` backend executable (searched: {})", format_paths(.searched))]
    BackendNotFound { searched: Vec<PathBuf> },

    #[error("invalid launch arguments: {0}")]
    InvalidArguments(String),

    #[error("failed to resolve current working directory: {0}")]
    CurrentDir(#[source] std::io::Error),
}

fn format_paths(paths: &[PathBuf]) -> String {
    if paths.is_empty() {
        return "none".to_owned();
    }
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve the Wisp RPC backend executable in strict priority order:
/// 1. `WISP_DESKTOP_BACKEND_BIN` (must be an absolute executable path)
/// 2. Packaged app sidecar relative to the desktop binary
/// 3. Source-checkout `.venv` relative to ancestors of `current_exe` / `dev_manifest_dir`
/// 4. Absolute directories on `PATH`
pub fn resolve_backend_binary(
    override_env: Option<&OsStr>,
    current_exe: Option<&Path>,
    dev_manifest_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Result<ResolvedBackend, LaunchError> {
    if let Some(raw_override) = override_env {
        let candidate = PathBuf::from(raw_override);
        if raw_override.is_empty() || !candidate.is_absolute() {
            return Err(LaunchError::RelativeBackendOverride(candidate));
        }
        return match check_executable(&candidate) {
            Ok(resolved) => Ok(ResolvedBackend {
                path: resolved,
                source: BackendSource::EnvOverride,
            }),
            Err(reason) => Err(LaunchError::InvalidBackendOverride {
                path: candidate,
                reason,
            }),
        };
    }

    let mut searched = Vec::new();
    let exe_name = backend_executable_name();

    if let Some(exe_dir) = current_exe.and_then(Path::parent) {
        for candidate in packaged_candidates(exe_dir, exe_name) {
            if let Ok(resolved) = check_executable(&candidate) {
                return Ok(ResolvedBackend {
                    path: resolved,
                    source: BackendSource::PackagedBundle,
                });
            }
            searched.push(candidate);
        }
    }

    if dev_manifest_dir.is_some() {
        let dev_roots = [current_exe.and_then(Path::parent), dev_manifest_dir];
        for root in dev_roots.into_iter().flatten() {
            for ancestor in root.ancestors() {
                if !is_wisp_repo_root(ancestor) {
                    continue;
                }
                let candidate = dev_venv_candidate(ancestor, exe_name);
                if let Ok(resolved) = check_executable(&candidate) {
                    return Ok(ResolvedBackend {
                        path: resolved,
                        source: BackendSource::DevVirtualenv,
                    });
                }
                if !searched.contains(&candidate) {
                    searched.push(candidate);
                }
            }
        }
    }

    if let Some(raw_path) = path_env {
        for dir in env::split_paths(raw_path) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(exe_name);
            if let Ok(resolved) = check_executable(&candidate) {
                return Ok(ResolvedBackend {
                    path: resolved,
                    source: BackendSource::PathLookup,
                });
            }
            if !searched.contains(&candidate) {
                searched.push(candidate);
            }
        }
    }

    Err(LaunchError::BackendNotFound { searched })
}

/// Build argv passed to `wisp_client::process::BackendProcess::spawn`.
pub fn build_backend_argv(backend: &Path, config: &LaunchConfig) -> Vec<OsString> {
    let mut argv = vec![
        backend.as_os_str().to_owned(),
        OsString::from("--mode"),
        OsString::from("rpc"),
        OsString::from("--cwd"),
        config.workspace_dir.as_os_str().to_owned(),
        OsString::from("--all-tools"),
    ];
    if let Some(provider) = &config.provider {
        argv.push(OsString::from("--provider"));
        argv.push(OsString::from(provider));
    }
    if let Some(session_dir) = &config.session_dir {
        argv.push(OsString::from("--session-dir"));
        argv.push(session_dir.as_os_str().to_owned());
    }
    argv
}

fn backend_executable_name() -> &'static str {
    if cfg!(windows) { "wisp.exe" } else { "wisp" }
}

fn packaged_candidates(exe_dir: &Path, exe_name: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let macos_suffix = PathBuf::from("Contents").join("MacOS");
    if exe_dir.ends_with(&macos_suffix)
        && let Some(contents_dir) = exe_dir.parent()
    {
        candidates.push(
            contents_dir
                .join("Resources")
                .join("wisp")
                .join("bin")
                .join(exe_name),
        );
        candidates.push(exe_dir.join("wisp-backend"));
    }
    candidates.push(exe_dir.join(exe_name));
    candidates.push(exe_dir.join("backend").join(exe_name));
    candidates
}

fn dev_venv_candidate(repo_root: &Path, exe_name: &str) -> PathBuf {
    if cfg!(windows) {
        repo_root.join(".venv").join("Scripts").join(exe_name)
    } else {
        repo_root.join(".venv").join("bin").join(exe_name)
    }
}

fn is_wisp_repo_root(dir: &Path) -> bool {
    if !dir.join("src").join("wisp").is_dir() {
        return false;
    }
    fs::read_to_string(dir.join("pyproject.toml"))
        .is_ok_and(|raw| raw.contains("name = \"wisp-ai\""))
}

fn check_executable(path: &Path) -> Result<PathBuf, String> {
    let metadata = fs::metadata(path).map_err(|err| err.to_string())?;
    if !metadata.is_file() {
        return Err("path is not a regular file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err("file is not executable".to_owned());
        }
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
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

    fn write_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn env_override_requires_absolute_executable_path() {
        let err = resolve_backend_binary(Some(OsStr::new("relative/wisp")), None, None, None)
            .unwrap_err();
        assert!(matches!(err, LaunchError::RelativeBackendOverride(_)));

        let err = resolve_backend_binary(Some(OsStr::new("")), None, None, None).unwrap_err();
        assert!(matches!(err, LaunchError::RelativeBackendOverride(_)));

        let dir = TempDirGuard::new("wisp-launch-override");
        let missing = dir.path().join("missing-wisp");
        let err = resolve_backend_binary(Some(missing.as_os_str()), None, None, None).unwrap_err();
        assert!(matches!(err, LaunchError::InvalidBackendOverride { .. }));

        let bin = dir.path().join("custom-wisp");
        write_executable(&bin);
        let resolved =
            resolve_backend_binary(Some(bin.as_os_str()), None, None, None).expect("override ok");
        assert_eq!(resolved.path, bin);
        assert_eq!(resolved.source, BackendSource::EnvOverride);
    }

    #[test]
    fn packaged_macos_and_flat_layouts_precede_dev_venv_and_path() {
        let root = TempDirGuard::new("wisp-launch-pkg");
        let exe_name = backend_executable_name();

        // macOS .app layout: Contents/MacOS/wisp-desktop -> Contents/Resources/wisp/bin/wisp
        let app_root = root.path().join("Wisp.app").join("Contents");
        let app_exe = app_root.join("MacOS").join("wisp-desktop");
        let app_backend = app_root
            .join("Resources")
            .join("wisp")
            .join("bin")
            .join(exe_name);
        write_executable(&app_backend);

        // Even with dev venv and PATH available, packaged bundle wins.
        let repo = root.path().join("repo");
        let dev_manifest = repo.join("desktop");
        fs::create_dir_all(&dev_manifest).unwrap();
        fs::create_dir_all(repo.join("src").join("wisp")).unwrap();
        fs::write(
            repo.join("pyproject.toml"),
            "[project]\nname = \"wisp-ai\"\n",
        )
        .unwrap();
        write_executable(&dev_venv_candidate(&repo, exe_name));

        let resolved =
            resolve_backend_binary(None, Some(&app_exe), Some(&dev_manifest), None).unwrap();
        assert_eq!(resolved.path, app_backend);
        assert_eq!(resolved.source, BackendSource::PackagedBundle);

        // Flat packaged layout: sibling executable next to desktop binary.
        let flat_dir = root.path().join("flat");
        let flat_exe = flat_dir.join("wisp-desktop");
        let flat_backend = flat_dir.join(exe_name);
        write_executable(&flat_backend);
        let resolved = resolve_backend_binary(None, Some(&flat_exe), None, None).unwrap();
        assert_eq!(resolved.path, flat_backend);
        assert_eq!(resolved.source, BackendSource::PackagedBundle);
    }

    #[test]
    fn dev_venv_ancestor_walk_and_path_safety() {
        let root = TempDirGuard::new("wisp-launch-dev");
        let exe_name = backend_executable_name();
        let repo = root.path().join("repo");
        let manifest_dir = repo.join("desktop");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::create_dir_all(repo.join("src").join("wisp")).unwrap();
        fs::write(
            repo.join("pyproject.toml"),
            "[project]\nname = \"wisp-ai\"\n",
        )
        .unwrap();
        let venv_bin = dev_venv_candidate(&repo, exe_name);
        write_executable(&venv_bin);

        let path_dir = root.path().join("bin");
        let path_bin = path_dir.join(exe_name);
        write_executable(&path_bin);

        // Dev .venv beats PATH lookup.
        let resolved =
            resolve_backend_binary(None, None, Some(&manifest_dir), Some(path_dir.as_os_str()))
                .unwrap();
        assert_eq!(resolved.path, venv_bin);
        assert_eq!(resolved.source, BackendSource::DevVirtualenv);

        // Release builds without dev_manifest_dir do not probe source .venv trees.
        let fake_exe = repo.join("target").join("release").join("wisp-desktop");
        let resolved =
            resolve_backend_binary(None, Some(&fake_exe), None, Some(path_dir.as_os_str()))
                .unwrap();
        assert_eq!(resolved.path, path_bin);
        assert_eq!(resolved.source, BackendSource::PathLookup);

        // Unrelated ancestor pyproject.toml trees are ignored in favor of PATH.
        let unrelated_root = root.path().join("other-project");
        let unrelated_sub = unrelated_root.join("desktop");
        fs::create_dir_all(&unrelated_sub).unwrap();
        fs::write(
            unrelated_root.join("pyproject.toml"),
            "[project]\nname = \"unrelated\"\n",
        )
        .unwrap();
        write_executable(&dev_venv_candidate(&unrelated_root, exe_name));
        let joined_path = env::join_paths([Path::new("."), &path_dir]).unwrap();
        let resolved =
            resolve_backend_binary(None, None, Some(&unrelated_sub), Some(&joined_path)).unwrap();
        assert_eq!(resolved.path, path_bin);
        assert_eq!(resolved.source, BackendSource::PathLookup);
    }

    #[test]
    fn launch_config_and_argv_build_rpc_command() {
        let config = LaunchConfig::from_env_and_args([
            OsString::from("--cwd"),
            OsString::from("/tmp/workspace"),
            OsString::from("--provider=fake"),
            OsString::from("--session-dir"),
            OsString::from("/tmp/sessions"),
        ])
        .unwrap();
        assert_eq!(config.workspace_dir, PathBuf::from("/tmp/workspace"));
        assert_eq!(config.provider.as_deref(), Some("fake"));
        assert_eq!(config.session_dir, Some(PathBuf::from("/tmp/sessions")));

        let argv = build_backend_argv(Path::new("/venv/bin/wisp"), &config);
        assert_eq!(
            argv,
            vec![
                OsString::from("/venv/bin/wisp"),
                OsString::from("--mode"),
                OsString::from("rpc"),
                OsString::from("--cwd"),
                OsString::from("/tmp/workspace"),
                OsString::from("--all-tools"),
                OsString::from("--provider"),
                OsString::from("fake"),
                OsString::from("--session-dir"),
                OsString::from("/tmp/sessions"),
            ]
        );
    }
}
