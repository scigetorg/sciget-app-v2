use rune::tok::{radius, space, type_};
use rune::{Cx, El, ScrollSpec, col, row, spacer, text};
use rune_kit::{Badge, Button, ButtonVariant, Callout, Card, Dialog, Kit, Progress, TextInput};
use sciget_core::{
    Availability, BackendKind, DesktopSurfaceState, Event, GpuOutcome, JupyterWindowState,
    Session, SettingsTab, StopReason, TelemetryConsent, ThemeMode,
};

use crate::state::{APP_NAME, AppState, Overlay};
use crate::theme::sciget_kit;

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let dark = match s.settings.theme {
        ThemeMode::System => cx.system_dark(),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    let k = sciget_kit(dark);
    let mut layer: Vec<El> = Vec::new();

    let body = col()
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(top_bar(s, &k))
        .child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .padding(20.0)
                .scroll(ScrollSpec::default())
                .child(main_content(s, &k)),
        );

    render_overlay(s, &k, &mut layer);

    rune_kit::root(body, layer)
}

fn top_bar(s: &AppState, k: &Kit) -> El {
    let engine_avail = s.backends.get(s.settings.default_backend);
    let engine_label = match engine_avail {
        Availability::Ready => format!("Run on: {}", s.settings.default_backend.label()),
        Availability::Blocked { .. } => {
            format!("Run on: {} (setup needed)", s.settings.default_backend.label())
        }
    };

    let mut bar = row()
        .key("top-bar")
        .w_full()
        .h(52.0)
        .px(16.0)
        .gap(space::S3)
        .center_y()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            text(APP_NAME)
                .key("brand-title")
                .font(type_::TITLE)
                .color(k.c.text_accent),
        )
        .child(
            TextInput::new(&s.search_edit)
                .label("Search domains")
                .placeholder("Search domains & tools…")
                .width(Some(240.0))
                .on_edit(|st: &mut AppState| &mut st.search_edit)
                .build(k)
                .key("catalog-search"),
        )
        .child(
            Button::new(engine_label)
                .variant(ButtonVariant::Neutral)
                .on_press(|st: &mut AppState| {
                    st.overlay = if st.overlay == Overlay::EnginePicker {
                        Overlay::None
                    } else {
                        Overlay::EnginePicker
                    };
                })
                .build(k)
                .key("btn-engine-picker"),
        )
        .child(spacer());

    if let Some(spec) = s.session.spec()
        && s.session.is_active()
    {
        bar = bar.child(
            Badge::new(format!("Active: {}", spec.app_title))
                .build(k)
                .key("active-session-pill"),
        );
    }

    bar.child(
        Button::new("Connect")
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| st.overlay = Overlay::RemoteConnect)
            .build(k)
            .key("btn-open-remote"),
    )
    .child(
        Button::new("Settings")
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| st.overlay = Overlay::Settings(SettingsTab::General))
            .build(k)
            .key("btn-open-settings"),
    )
    .child(
        Button::new("About")
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| st.overlay = Overlay::About)
            .build(k)
            .key("btn-open-about"),
    )
}

fn main_content(s: &AppState, k: &Kit) -> El {
    match &s.session {
        Session::Idle => catalog_view(s, k),
        Session::Preflight { spec, .. } => progress_view(
            k,
            &spec.app_title,
            "Checking virtualization & backend readiness…",
            None,
            None,
            &[],
            s.log_drawer_open,
            &s.log_lines,
        ),
        Session::Pulling { spec, progress, .. } => {
            let pct = progress
                .total_bytes
                .filter(|&t| t > 0)
                .map(|t| (progress.completed_bytes as f32 / t as f32).clamp(0.0, 1.0));
            let detail = match progress.total_bytes {
                Some(total) => format!(
                    "{:.2} / {:.2} GB",
                    progress.completed_bytes as f64 / 1e9,
                    total as f64 / 1e9
                ),
                None => "Working out download size…".into(),
            };
            progress_view(
                k,
                &spec.app_title,
                &format!("Pulling image ({})", progress.phase),
                pct,
                Some(detail),
                &progress.artifacts,
                s.log_drawer_open,
                &s.log_lines,
            )
        }
        Session::Booting { spec, phase, .. } => progress_view(
            k,
            &spec.app_title,
            phase.label(),
            None,
            None,
            &[],
            s.log_drawer_open,
            &s.log_lines,
        ),
        Session::Running { spec, running, .. } => running_view(s, k, spec, running),
        Session::Stopping {
            spec, retry_count, ..
        } => {
            let msg = if *retry_count == 0 {
                format!("Stopping {} cleanly…", spec.app_title)
            } else {
                format!(
                    "Waiting for {} guest shutdown (retry #{})…",
                    spec.app_title, retry_count
                )
            };
            Card::new()
                .child(
                    col()
                        .gap(space::S3)
                        .child(text(msg).font(type_::TITLE).color(k.c.text_base))
                        .child(
                            text("Persistent home and storage directories are preserved.")
                                .font(type_::BODY)
                                .color(k.c.text_muted),
                        ),
                )
                .build(k)
                .key("stopping-card")
        }
        Session::Failed { spec, stage, error } => failed_view(k, &spec.app_title, *stage, error),
    }
}

fn catalog_view(s: &AppState, k: &Kit) -> El {
    let mut root = col().key("catalog-view").w_full().gap(16.0);

    if let Some(ref banner) = s.offline_banner {
        root = root.child(
            Callout::info()
                .description(banner)
                .build(k)
                .key("offline-callout"),
        );
    }

    let entries = s.filtered_entries();
    if entries.is_empty() {
        return root.child(
            Card::new()
                .child(
                    text("No domains match your search.")
                        .font(type_::BODY)
                        .color(k.c.text_muted),
                )
                .build(k)
                .key("catalog-empty"),
        );
    }

    for entry in entries {
        let id_fav = entry.id.clone();
        let id_launch = entry.id.clone();
        let fav = s.is_favorite(&entry.id);
        let launchable = s.can_launch_entry(entry);

        let mut actions = row().gap(space::S2).center_y();
        match &launchable {
            Ok(_) => {
                actions = actions.child(
                    Button::new("Launch")
                        .variant(ButtonVariant::Contrast)
                        .on_press(move |st: &mut AppState| st.launch_entry(&id_launch))
                        .build(k)
                        .key(format!("launch-{}", entry.id)),
                );
            }
            Err(reason) => {
                actions = actions
                    .child(
                        Button::new("Launch")
                            .variant(ButtonVariant::Neutral)
                            .disabled(true)
                            .build(k)
                            .key(format!("launch-{}", entry.id)),
                    )
                    .child(text(*reason).font(k.ty.text_small).color(k.c.text_muted));
            }
        }

        if entry.vm_support.is_some() {
            actions = actions.child(Badge::new("Built-in VM").build(k));
        }

        let card = Card::new()
            .child(
                col()
                    .w_full()
                    .gap(space::S2)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .child(
                                text(&entry.title)
                                    .font(type_::TITLE)
                                    .color(k.c.text_base),
                            )
                            .child(spacer())
                            .child(
                                Button::new(if fav { "★ Favorite" } else { "☆ Favorite" })
                                    .variant(ButtonVariant::Ghost)
                                    .on_press(move |st: &mut AppState| {
                                        st.toggle_favorite(&id_fav)
                                    })
                                    .build(k)
                                    .key(format!("fav-{}", entry.id)),
                            ),
                    )
                    .child(
                        text(&entry.description)
                            .font(type_::BODY)
                            .color(k.c.text_muted),
                    )
                    .child(actions),
            )
            .build(k)
            .key(format!("domain-card-{}", entry.id));

        root = root.child(card);
    }

    root
}

#[allow(clippy::too_many_arguments)]
fn progress_view(
    k: &Kit,
    title: &str,
    status: &str,
    fraction: Option<f32>,
    detail: Option<String>,
    artifacts: &[sciget_core::ArtifactProgress],
    log_open: bool,
    log_lines: &[String],
) -> El {
    let mut inner = col()
        .w_full()
        .gap(space::S3)
        .child(
            text(format!("Starting {title}"))
                .font(type_::TITLE)
                .color(k.c.text_base),
        )
        .child(
            Progress::new(fraction)
                .label(status)
                .show_value()
                .build(k)
                .key("pull-progress-bar"),
        );

    if let Some(d) = detail {
        inner = inner.child(text(d).font(k.ty.text_small).color(k.c.text_muted));
    }

    for art in artifacts {
        inner = inner.child(
            row()
                .w_full()
                .child(text(&art.label).font(k.ty.text_small).color(k.c.text_base))
                .child(spacer())
                .child(Badge::new(&art.state).build(k)),
        );
    }

    inner = inner.child(
        row()
            .gap(space::S2)
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|st: &mut AppState| st.dispatch(Event::CancelRequested))
                    .build(k)
                    .key("btn-cancel-session"),
            )
            .child(
                Button::new(if log_open { "Hide Logs" } else { "Show Logs" })
                    .variant(ButtonVariant::Ghost)
                    .on_press(|st: &mut AppState| st.log_drawer_open = !st.log_drawer_open)
                    .build(k)
                    .key("btn-toggle-logs"),
            ),
    );

    if log_open {
        let mut logs = col()
            .key("log-drawer")
            .w_full()
            .padding(space::S3)
            .radius(radius::SM)
            .fill(k.c.bg_base)
            .gap(space::S1);
        for line in log_lines {
            logs = logs.child(text(line).font(k.ty.text_small).color(k.c.text_muted));
        }
        inner = inner.child(logs);
    }

    Card::new()
        .child(inner)
        .build(k)
        .key("session-progress-card")
}

fn running_view(
    s: &AppState,
    k: &Kit,
    spec: &sciget_core::LaunchSpec,
    running: &sciget_core::RunningSession,
) -> El {
    let mut actions = row().gap(space::S2).center_y();

    if running.capabilities.native_desktop {
        let label = match running.desktop {
            DesktopSurfaceState::Open => "Show Integrated Desktop",
            DesktopSurfaceState::Opening => "Opening Desktop…",
            _ => "Open Integrated Desktop",
        };
        actions = actions.child(
            Button::new(label)
                .variant(ButtonVariant::Contrast)
                .on_press(|st: &mut AppState| st.dispatch(Event::OpenDesktopRequested))
                .build(k)
                .key("btn-open-desktop"),
        );
    }

    if running.jupyter.is_some() {
        let jup_label = match running.jupyter_window {
            JupyterWindowState::Open => "Focus JupyterLab Window",
            JupyterWindowState::Closed => "Open JupyterLab Window",
        };
        actions = actions.child(
            Button::new(jup_label)
                .variant(if running.capabilities.native_desktop {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::Contrast
                })
                .on_press(|st: &mut AppState| st.dispatch(Event::OpenJupyterWindowRequested))
                .build(k)
                .key("btn-open-jupyter"),
        );
    }

    actions = actions
        .child(
            Button::new(if s.diagnostics_open {
                "Hide Diagnostics"
            } else {
                "Diagnostics"
            })
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| st.diagnostics_open = !st.diagnostics_open)
            .build(k)
            .key("btn-toggle-diagnostics"),
        )
        .child(spacer())
        .child(
            Button::new("Stop")
                .variant(ButtonVariant::Danger)
                .on_press(|st: &mut AppState| st.overlay = Overlay::ConfirmStop)
                .build(k)
                .key("btn-stop-session"),
        );

    let gpu_text = match &running.gpu {
        GpuOutcome::HardwareAccelerated { renderer } => format!(
            "GPU: Hardware accelerated ({})",
            renderer.as_deref().unwrap_or("VirGL")
        ),
        GpuOutcome::SoftwareRequested => "GPU: Software rendering".into(),
        GpuOutcome::SoftwareFallback { reason } => {
            format!("GPU: Software fallback ({reason})")
        }
        GpuOutcome::NotApplicable => "Desktop opens inside JupyterLab".into(),
    };

    let mut content = col()
        .w_full()
        .gap(space::S3)
        .child(
            row()
                .w_full()
                .center_y()
                .child(
                    text(format!("{} is running", spec.app_title))
                        .font(type_::TITLE)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(Badge::new(spec.backend.label()).build(k)),
        )
        .child(actions)
        .child(
            text(format!(
                "Image: {} • Storage: {} • {}",
                spec.image, spec.storage_dir, gpu_text
            ))
            .font(k.ty.text_small)
            .color(k.c.text_muted),
        );

    if s.diagnostics_open {
        content = content.child(
            Callout::info()
                .description(format!(
                    "Session ID: {} • Native desktop: {} • In-app Jupyter: {}",
                    running.vm_or_container_id,
                    running.capabilities.native_desktop,
                    running.capabilities.jupyter
                ))
                .build(k)
                .key("diagnostics-drawer"),
        );
    }

    Card::new()
        .child(content)
        .build(k)
        .key("running-session-card")
}

fn failed_view(
    k: &Kit,
    title: &str,
    stage: sciget_core::SessionStage,
    error: &sciget_core::SessionError,
) -> El {
    let mut buttons = row().gap(space::S2);
    if error.retryable {
        buttons = buttons.child(
            Button::new("Retry")
                .variant(ButtonVariant::Contrast)
                .on_press(|st: &mut AppState| {
                    let next = st.next_attempt;
                    st.next_attempt = next.next();
                    st.dispatch(Event::RetryRequested {
                        attempt: next,
                        force_software_gpu: false,
                    });
                })
                .build(k)
                .key("btn-retry-session"),
        );
    }
    if error.gpu_related {
        buttons = buttons.child(
            Button::new("Try Software Rendering")
                .variant(ButtonVariant::Neutral)
                .on_press(|st: &mut AppState| {
                    let next = st.next_attempt;
                    st.next_attempt = next.next();
                    st.dispatch(Event::RetryRequested {
                        attempt: next,
                        force_software_gpu: true,
                    });
                })
                .build(k)
                .key("btn-retry-software"),
        );
    }
    buttons = buttons.child(
        Button::new("Back to Catalog")
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| st.dispatch(Event::DismissFailure))
            .build(k)
            .key("btn-dismiss-failure"),
    );

    Card::new()
        .child(
            col()
                .w_full()
                .gap(space::S3)
                .child(
                    text(format!("Could not start {title} ({stage:?})"))
                        .font(type_::TITLE)
                        .color(k.c.text_base),
                )
                .child(
                    Callout::danger()
                        .description(format!("[{}] {}", error.code, error.message))
                        .build(k),
                )
                .child(buttons),
        )
        .build(k)
        .key("failed-session-card")
}

fn render_overlay(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    match s.overlay {
        Overlay::None => {}
        Overlay::EnginePicker => {
            let mut rows = col().gap(space::S2);
            for kind in [
                BackendKind::BuiltinVm,
                BackendKind::Docker,
                BackendKind::Podman,
            ] {
                let avail = s.backends.get(kind);
                let hint = match avail {
                    Availability::Ready => "Available".to_owned(),
                    Availability::Blocked { hint, .. } => hint.clone(),
                };
                let selected = s.settings.default_backend == kind;
                rows = rows.child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(space::S2)
                        .child(
                            Button::new(if selected {
                                format!("● {}", kind.label())
                            } else {
                                kind.label().to_owned()
                            })
                            .variant(if selected {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Neutral
                            })
                            .on_press(move |st: &mut AppState| {
                                st.settings.default_backend = kind;
                                st.overlay = Overlay::None;
                            })
                            .build(k)
                            .key(format!("select-engine-{kind:?}")),
                        )
                        .child(text(hint).font(k.ty.text_small).color(k.c.text_muted)),
                );
            }
            overlay_shell(
                k,
                layer,
                "overlay-engine-picker",
                "Select Execution Backend",
                rows,
                true,
            );
        }
        Overlay::Settings(active_tab) => {
            let mut tabs = row().gap(space::S1);
            for tab in SettingsTab::ALL {
                tabs = tabs.child(
                    Button::new(tab.label())
                        .variant(if tab == active_tab {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Ghost
                        })
                        .on_press(move |st: &mut AppState| st.overlay = Overlay::Settings(tab))
                        .build(k)
                        .key(format!("settings-tab-{tab:?}")),
                );
            }
            let body = col()
                .gap(space::S3)
                .child(tabs)
                .child(
                    text(format!(
                        "Active tab: {} • Backend: {} • Storage: {}",
                        active_tab.label(),
                        s.settings.default_backend.label(),
                        s.settings.storage_directory
                    ))
                    .font(type_::BODY)
                    .color(k.c.text_muted),
                );
            overlay_shell(k, layer, "overlay-settings", "Settings", body, true);
        }
        Overlay::RemoteConnect => {
            let body = col()
                .gap(space::S3)
                .child(
                    TextInput::new(&s.remote_url_edit)
                        .label("Remote server URL")
                        .placeholder("https://play.neurodesk.org/")
                        .on_edit(|st: &mut AppState| &mut st.remote_url_edit)
                        .build(k)
                        .key("remote-url-input"),
                )
                .child(
                    Button::new("Open in App Window")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|st: &mut AppState| st.overlay = Overlay::None)
                        .build(k)
                        .key("btn-connect-remote"),
                );
            overlay_shell(
                k,
                layer,
                "overlay-remote",
                "Connect to Remote Server",
                body,
                true,
            );
        }
        Overlay::Consent => {
            let body = col()
                .gap(space::S3)
                .child(
                    text("Help improve Sciget by sharing anonymous usage counts (no URLs, paths, or tokens).")
                        .font(type_::BODY)
                        .color(k.c.text_muted),
                )
                .child(
                    row()
                        .gap(space::S2)
                        .child(
                            Button::new("Decline")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|st: &mut AppState| {
                                    st.set_telemetry_consent(TelemetryConsent::Off)
                                })
                                .build(k)
                                .key("btn-consent-decline"),
                        )
                        .child(
                            Button::new("Allow Anonymous Telemetry")
                                .variant(ButtonVariant::Contrast)
                                .on_press(|st: &mut AppState| {
                                    st.set_telemetry_consent(TelemetryConsent::On)
                                })
                                .build(k)
                                .key("btn-consent-accept"),
                        ),
                );
            overlay_shell(
                k,
                layer,
                "overlay-consent",
                "Privacy & Telemetry",
                body,
                false,
            );
        }
        Overlay::About => {
            let body = col()
                .gap(space::S2)
                .child(
                    text(format!("Sciget App v2 ({})", env!("CARGO_PKG_VERSION")))
                        .font(type_::BODY)
                        .color(k.c.text_base),
                )
                .child(
                    text("Native Rust desktop app built with Rune and NeurodeskAppX.")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
            overlay_shell(k, layer, "overlay-about", "About Sciget", body, true);
        }
        Overlay::ConfirmStop => {
            let body = row()
                .gap(space::S2)
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.overlay = Overlay::None)
                        .build(k)
                        .key("btn-confirm-stop-cancel"),
                )
                .child(
                    Button::new("Stop Session")
                        .variant(ButtonVariant::Danger)
                        .on_press(|st: &mut AppState| {
                            st.overlay = Overlay::None;
                            st.dispatch(Event::StopRequested(StopReason::UserStop));
                        })
                        .build(k)
                        .key("btn-confirm-stop-ok"),
                );
            overlay_shell(
                k,
                layer,
                "overlay-confirm-stop",
                "Stop Running Session?",
                body,
                true,
            );
        }
        Overlay::ConfirmQuit => {
            let body = row()
                .gap(space::S2)
                .child(
                    Button::new("Keep Running")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.overlay = Overlay::None)
                        .build(k)
                        .key("btn-confirm-quit-cancel"),
                )
                .child(
                    Button::new("Stop Session & Quit")
                        .variant(ButtonVariant::Danger)
                        .on_press(|st: &mut AppState| {
                            st.overlay = Overlay::None;
                            st.dispatch(Event::StopRequested(StopReason::AppQuit));
                        })
                        .build(k)
                        .key("btn-confirm-quit-ok"),
                );
            overlay_shell(
                k,
                layer,
                "overlay-confirm-quit",
                "Quit While Session Is Active?",
                body,
                false,
            );
        }
    }
}

fn overlay_shell(
    k: &Kit,
    layer: &mut Vec<El>,
    key: &'static str,
    title: &'static str,
    body: El,
    closable: bool,
) {
    let mut dlg = if closable {
        Dialog::new(key, title)
            .open(true)
            .width(540.0)
            .fit()
            .body_padded(true)
            .click_outside(true)
            .close_button(true)
            .on_close(|st: &mut AppState| st.overlay = Overlay::None)
    } else {
        Dialog::alert(key, title)
            .open(true)
            .width(540.0)
            .fit()
            .body_padded(true)
            .close_button(false)
    };
    dlg = dlg.child(body);
    dlg.build(k, layer);
}
