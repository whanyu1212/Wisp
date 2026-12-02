#![forbid(unsafe_code)]

use std::sync::Arc;

use gpui_kit::{
    AppContext as _, Context, FontWeight, IntoElement, ParentElement as _, QuitMode, Render,
    Styled as _, Task, Window, WindowOptions, div, rgb,
};
use tokio::sync::watch;
use wisp_desktop::backend::{
    BackendHandle, BackendSnapshot, ConnectionStatus, sanitize_diagnostic,
};
use wisp_desktop::launch::{LaunchConfig, LaunchError};

struct WispDesktop {
    snapshot: BackendSnapshot,
    _snapshot_task: Option<Task<()>>,
}

impl WispDesktop {
    fn new(mut snapshot_rx: watch::Receiver<BackendSnapshot>, cx: &mut Context<Self>) -> Self {
        let initial = snapshot_rx.borrow_and_update().clone();
        let task = cx.spawn(async move |this, cx| {
            while snapshot_rx.changed().await.is_ok() {
                let latest = snapshot_rx.borrow_and_update().clone();
                if this
                    .update(cx, |view, cx| {
                        view.snapshot = latest;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            snapshot: initial,
            _snapshot_task: Some(task),
        }
    }

    fn failed(message: String) -> Self {
        Self {
            snapshot: BackendSnapshot::failed(message),
            _snapshot_task: None,
        }
    }
}

impl Render for WispDesktop {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let snap = &self.snapshot;
        let (pill_bg, pill_fg) = match &snap.status {
            ConnectionStatus::Connected => (rgb(0x133524), rgb(0x6fe3a1)),
            ConnectionStatus::Connecting | ConnectionStatus::ShuttingDown => {
                (rgb(0x2f2914), rgb(0xf3cb6e))
            }
            ConnectionStatus::Disconnected => (rgb(0x252830), rgb(0xb8c0d0)),
            ConnectionStatus::Failed(_) => (rgb(0x3a181c), rgb(0xf48b94)),
        };

        let backend_source = snap
            .backend_source
            .map_or_else(|| "unresolved".to_owned(), |src| src.label().to_owned());
        let backend_path = snap
            .backend_path
            .as_ref()
            .map_or_else(|| "none".to_owned(), |path| path.display().to_string());
        let capabilities = if snap.capabilities.is_empty() {
            "none".to_owned()
        } else {
            snap.capabilities.join(", ")
        };

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .p_6()
            .bg(rgb(0x111318))
            .text_color(rgb(0xe8ecf3))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Wisp Desktop"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x98a2b3))
                                    .child("Shared JSONL-RPC session powered by wisp-client"),
                            ),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(pill_bg)
                            .text_color(pill_fg)
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(snap.status.label()),
                    ),
            )
            .child(status_card(
                "Backend Runtime",
                vec![
                    (
                        "Package Version",
                        snap.backend_version
                            .clone()
                            .unwrap_or_else(|| "pending".to_owned()),
                    ),
                    ("Resolved Via", backend_source),
                    ("Executable", backend_path),
                    ("Capabilities", capabilities),
                    (
                        "Hydration",
                        if snap.hydration_complete {
                            "complete"
                        } else {
                            "hydrating"
                        }
                        .to_owned(),
                    ),
                ],
            ))
            .child(status_card(
                "Session & Workspace",
                vec![
                    (
                        "Provider",
                        snap.provider
                            .clone()
                            .unwrap_or_else(|| "pending".to_owned()),
                    ),
                    (
                        "Model",
                        snap.model.clone().unwrap_or_else(|| "default".to_owned()),
                    ),
                    (
                        "Effort",
                        snap.effort.clone().unwrap_or_else(|| "default".to_owned()),
                    ),
                    (
                        "Mode",
                        snap.mode.clone().unwrap_or_else(|| "pending".to_owned()),
                    ),
                    (
                        "Workspace",
                        snap.workspace_cwd
                            .clone()
                            .unwrap_or_else(|| "pending".to_owned()),
                    ),
                    (
                        "Git Branch",
                        snap.git_branch.clone().unwrap_or_else(|| "none".to_owned()),
                    ),
                ],
            ))
            .child(status_card(
                "Hydrated Catalogs",
                vec![
                    (
                        "Connection Providers",
                        snap.catalogs.connection_providers.to_string(),
                    ),
                    ("Model Providers", snap.catalogs.model_providers.to_string()),
                    ("Slash Commands", snap.catalogs.commands.to_string()),
                    ("Skills", snap.catalogs.skills.to_string()),
                    (
                        "Permissions",
                        snap.catalogs
                            .permission_mode
                            .clone()
                            .unwrap_or_else(|| "pending".to_owned()),
                    ),
                ],
            ));

        if let ConnectionStatus::Failed(message) = &snap.status {
            let mut error_rows = vec![("Error", message.clone())];
            if let Some(stderr) = &snap.stderr_tail {
                error_rows.push(("Backend Stderr", stderr.clone()));
            }
            root = root.child(status_card("Diagnostics", error_rows));
        }

        root
    }
}

fn status_card(title: &'static str, rows: Vec<(&'static str, String)>) -> impl IntoElement {
    let mut card = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .rounded_md()
        .border_1()
        .border_color(rgb(0x252b36))
        .bg(rgb(0x171a21))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xcbd5e1))
                .child(title),
        );

    for (label, value) in rows {
        card = card.child(
            div()
                .flex()
                .justify_between()
                .gap_4()
                .text_sm()
                .child(div().text_color(rgb(0x94a3b8)).child(label))
                .child(div().text_color(rgb(0xf1f5f9)).child(value)),
        );
    }

    card
}

fn main() {
    let config = match LaunchConfig::from_env_and_args(std::env::args_os().skip(1)) {
        Ok(config) => config,
        Err(LaunchError::InvalidArguments(err)) => {
            eprintln!("wisp-desktop: {}", sanitize_diagnostic(&err));
            std::process::exit(2);
        }
        Err(err) => {
            eprintln!(
                "wisp-desktop startup error: {}",
                sanitize_diagnostic(&err.to_string())
            );
            std::process::exit(1);
        }
    };

    let backend_state = BackendHandle::start(config);

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);

            match backend_state {
                Ok((handle, snapshot_rx)) => {
                    let backend = Arc::new(handle);

                    let close_backend = Arc::clone(&backend);
                    cx.on_window_closed(move |cx, _| {
                        if cx.windows().is_empty() {
                            close_backend.request_shutdown();
                            let backend = Arc::clone(&close_backend);
                            cx.spawn(async move |cx| {
                                if let Err(err) = backend.shutdown_async().await {
                                    eprintln!(
                                        "Wisp Desktop backend shutdown error: {}",
                                        sanitize_diagnostic(&err.to_string())
                                    );
                                }
                                cx.update(|cx| cx.quit());
                            })
                            .detach();
                        }
                    })
                    .detach();

                    let quit_backend = Arc::clone(&backend);
                    cx.on_app_quit(move |_| {
                        if let Err(err) = quit_backend.shutdown_blocking() {
                            eprintln!(
                                "Wisp Desktop backend shutdown error: {}",
                                sanitize_diagnostic(&err.to_string())
                            );
                        }
                        async {}
                    })
                    .detach();

                    gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                        cx.new(|cx| WispDesktop::new(snapshot_rx, cx))
                    })
                    .expect("failed to open Wisp Desktop window");
                }
                Err(err) => {
                    let message = sanitize_diagnostic(&err.to_string());
                    eprintln!("Wisp Desktop failed to start backend: {message}");
                    cx.on_window_closed(|cx, _| {
                        if cx.windows().is_empty() {
                            cx.quit();
                        }
                    })
                    .detach();

                    gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                        cx.new(|_| WispDesktop::failed(message))
                    })
                    .expect("failed to open Wisp Desktop error window");
                }
            }
        });
}
