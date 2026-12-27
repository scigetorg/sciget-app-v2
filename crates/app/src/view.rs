use rune::tok::{radius, space, type_};
use rune::{
    Color, Cursor, Cx, El, FileDialogOptions, PointerButton, ScrollSpec, SurfaceFit, Tx, col, el,
    row, spacer, text,
};
use rune_kit::{Badge, Button, ButtonVariant, Callout, Card, Dialog, Kit, Progress, TextInput};
use sciget_adapters::{
    InstallDeliveryMode, RELEASE_TAG_BASE_URL, configured_update_pubkeys, is_system_packaged_linux,
};
use sciget_core::{
    Availability, BackendKind, CvmfsMode, DesktopSurfaceState, Event, GpuChoice, GpuOutcome,
    HomeMode, JupyterWindowState, Session, SettingsTab, StopReason, TelemetryConsent, ThemeMode,
    UpdateChannel,
};
use sciget_ndappx::GlassInputEvent;

use crate::state::{
    APP_NAME, AppState, Overlay, SceneWindow, UpdateCheckPhase, UpdateDownloadPhase,
    UpdateInPlacePhase,
};
use crate::theme::sciget_kit;

fn kit_for_state(s: &AppState, cx: &Cx<AppState>) -> Kit {
    let dark = match s.settings.theme {
        ThemeMode::System => cx.system_dark(),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    sciget_kit(dark)
}

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    match s.scene_window {
        SceneWindow::GlassDesktop => return glass_window_view(s, cx),
        SceneWindow::JupyterWindow => return jupyter_window_view(s, cx),
        SceneWindow::Main => {}
    }
    let k = kit_for_state(s, cx);
    let mut layer: Vec<El> = Vec::new();

    let mut content_col = col()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .padding(20.0)
        .gap(12.0)
        .scroll(ScrollSpec::default());

    if let Some(ref notice) = s.status_notice {
        content_col = content_col.child(
            row()
                .key("status-notice-bar")
                .w_full()
                .center_y()
                .px(12.0)
                .py(8.0)
                .radius(radius::SM)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .child(text(notice).font(k.ty.text_small).color(k.c.text_base))
                .child(spacer())
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|st: &mut AppState| st.status_notice = None)
                        .build(&k)
                        .key("btn-dismiss-notice"),
                ),
        );
    }

    content_col = content_col.child(main_content(s, &k));

    let body = col()
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(top_bar(s, &k))
        .child(content_col);

    render_overlay(s, &k, &mut layer);

    rune_kit::root(body, layer)
}

/// Secondary Rune window hosting the live in-app JupyterLab webview (`El::native_view` + `wry`)
/// underneath a thin native Sciget toolbar.
pub fn jupyter_window_view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let k = kit_for_state(s, cx);

    let supports_desktop = !s.jupyter_host.is_remote()
        && match &s.session {
            Session::Running { running, .. } => running.capabilities.native_desktop,
            _ => false,
        };
    let app_title = s
        .jupyter_host
        .app_title()
        .or_else(|| s.session.spec().map(|sp| sp.app_title.clone()))
        .unwrap_or_else(|| "JupyterLab".into());
    let display_url = s
        .sanitized_jupyter_url()
        .unwrap_or_else(|| "No active JupyterLab endpoint".into());

    let mut toolbar = row()
        .key("jupyter-top-bar")
        .w_full()
        .h(46.0)
        .px(12.0)
        .gap(space::S2)
        .center_y()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            text(format!("{app_title} — JupyterLab"))
                .key("jupyter-title")
                .font(type_::BODY)
                .color(k.c.text_base),
        )
        .child(
            Badge::new(&display_url)
                .build(&k)
                .key("jupyter-display-url"),
        )
        .child(spacer());

    if supports_desktop {
        toolbar = toolbar.child(
            Button::new("Open Desktop")
                .variant(ButtonVariant::Contrast)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.dispatch_with_tx(Event::OpenDesktopRequested, tx);
                })
                .build(&k)
                .key("btn-jupyter-open-desktop"),
        );
    }

    let copy_url_value = s.sanitized_jupyter_url();
    toolbar = toolbar
        .child(
            Button::new("Reload")
                .variant(ButtonVariant::Neutral)
                .on_press(|st: &mut AppState| {
                    st.jupyter_host.reload();
                    st.push_log("Reloaded in-app JupyterLab view");
                })
                .build(&k)
                .key("btn-jupyter-reload"),
        )
        .child(
            Button::new("Copy URL")
                .variant(ButtonVariant::Ghost)
                .on_press(move |st: &mut AppState, tx: &mut Tx| {
                    if let Some(ref url) = copy_url_value {
                        tx.copy(url.clone());
                        st.status_notice = Some("Copied JupyterLab URL (token stripped)".into());
                    }
                })
                .build(&k)
                .key("btn-jupyter-copy-url"),
        )
        .child(
            Button::new("Diagnostics")
                .variant(ButtonVariant::Ghost)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.diagnostics_open = !st.diagnostics_open;
                    tx.focus_window("main");
                })
                .build(&k)
                .key("btn-jupyter-diagnostics"),
        )
        .child(
            Button::new("Stop")
                .variant(ButtonVariant::Danger)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.overlay = Overlay::ConfirmStop;
                    tx.focus_window("main");
                })
                .build(&k)
                .key("btn-jupyter-stop"),
        );

    let host_area = if let Some(err) = s.jupyter_host.last_error() {
        col()
            .grow(1.0)
            .w_full()
            .padding(20.0)
            .child(
                Callout::danger()
                    .description(format!("In-app webview unavailable: {err}"))
                    .build(&k)
                    .key("jupyter-webview-error"),
            )
    } else if let Some(nv) = s.jupyter_host.native_view() {
        el().key("jupyter-native-view")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .on_layout(|st: &mut AppState, rect: [f32; 4]| {
                st.jupyter_host.sync_bounds(rect[2], rect[3]);
            })
            .native_view(&nv)
    } else {
        col()
            .grow(1.0)
            .w_full()
            .padding(24.0)
            .child(
                text("Waiting for JupyterLab session…")
                    .font(type_::BODY)
                    .color(k.c.text_muted),
            )
    };

    col()
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(toolbar)
        .child(host_area)
}

/// Secondary Rune window hosting the live Option 5A integrated Glass Desktop (`El::pixels_fit`).
///
/// Renders guest BGRA dirty-rect updates streamed from `NeurodeskAppX --headless` directly inside
/// `sciget-app-v2`, with zero second OS process window or extra macOS Dock icon.
pub fn glass_window_view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let k = kit_for_state(s, cx);

    let app_title = s
        .glass_host
        .app_title()
        .or_else(|| s.session.spec().map(|sp| sp.app_title.clone()))
        .unwrap_or_else(|| "Desktop".into());
    let (w, h) = s.glass_host.surface_size();
    let status_badge = if s.glass_host.is_connected() && w > 0 && h > 0 {
        format!("{w}×{h} • Live")
    } else if s.glass_host.is_connected() {
        "Connected • Waiting for frame…".into()
    } else {
        "Disconnected".into()
    };

    let toolbar = row()
        .key("glass-top-bar")
        .w_full()
        .h(46.0)
        .px(12.0)
        .gap(space::S2)
        .center_y()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            text(format!("{app_title} — Integrated Desktop"))
                .key("glass-title")
                .font(type_::BODY)
                .color(k.c.text_base),
        )
        .child(Badge::new(&status_badge).build(&k).key("glass-status-badge"))
        .child(spacer())
        .child(
            Button::new("Open JupyterLab")
                .variant(ButtonVariant::Neutral)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.dispatch_with_tx(Event::OpenJupyterWindowRequested, tx);
                })
                .build(&k)
                .key("btn-glass-open-jupyter"),
        )
        .child(
            Button::new("Send Clipboard")
                .variant(ButtonVariant::Ghost)
                .on_press(|st: &mut AppState| {
                    if let Some(clip) = st.glass_host.guest_clipboard() {
                        st.glass_host
                            .send_input(GlassInputEvent::SetClipboard(clip));
                    }
                    st.status_notice = Some("Clipboard synced with guest desktop".into());
                })
                .build(&k)
                .key("btn-glass-sync-clipboard"),
        )
        .child(
            Button::new("Diagnostics")
                .variant(ButtonVariant::Ghost)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.diagnostics_open = !st.diagnostics_open;
                    tx.focus_window("main");
                })
                .build(&k)
                .key("btn-glass-diagnostics"),
        )
        .child(
            Button::new("Stop")
                .variant(ButtonVariant::Danger)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.overlay = Overlay::ConfirmStop;
                    tx.focus_window("main");
                })
                .build(&k)
                .key("btn-glass-stop"),
        );

    let host_area = if let Some(err) = s.glass_host.last_error() {
        col()
            .grow(1.0)
            .w_full()
            .padding(20.0)
            .child(
                Callout::danger()
                    .description(format!("Integrated desktop stream error: {err}"))
                    .build(&k)
                    .key("glass-stream-error"),
            )
    } else {
        let pixels = s.glass_host.pixels();
        let mut canvas = el()
            .key("glass-desktop-canvas")
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .fill(Color::srgb(0x0f141c))
            .focusable(true)
            .pixels_fit(&pixels, SurfaceFit::Fit)
            .on_pointer_move_local(|st: &mut AppState, p, tx| {
                st.glass_host.handle_pointer_move(p);
                tx.live_only();
            })
            .pointer_buttons([PointerButton::Secondary, PointerButton::Middle])
            .on_drag(|st: &mut AppState, d, tx| {
                st.glass_host.handle_drag(d, tx.button());
                tx.live_only();
            })
            .on_wheel(|st: &mut AppState, w, tx| {
                st.glass_host.handle_wheel(w);
                tx.live_only();
                true
            })
            .on_physical_input(|st: &mut AppState, inp, tx| {
                if tx.key_fallback().is_some() {
                    return false;
                }
                let handled = st.glass_host.handle_physical_input(inp);
                if handled {
                    tx.live_only();
                }
                handled
            })
            .on_layout_tx(|st: &mut AppState, rect, tx| {
                st.glass_host.handle_canvas_layout(rect);
                tx.live_only();
            })
            .on_paste(|st: &mut AppState, clip_text, tx| {
                st.glass_host
                    .send_input(GlassInputEvent::SetClipboard(clip_text.to_owned()));
                tx.live_only();
            });
        if let Some(cursor_img) = s.glass_host.active_cursor() {
            canvas = canvas.cursor(Cursor::Image(cursor_img));
        }
        canvas
    };

    col()
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(toolbar)
        .child(host_area)
}

fn top_bar(s: &AppState, k: &Kit) -> El {
    let engine_avail = s.backends.get(s.settings.default_backend);
    let engine_label = match engine_avail {
        Availability::Ready => format!("Run on: {}", s.settings.default_backend.label()),
        Availability::Blocked { .. } => {
            format!(
                "Run on: {} (setup needed)",
                s.settings.default_backend.label()
            )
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

    let package_managed = matches!(
        s.update.delivery_mode,
        InstallDeliveryMode::PackageManaged { .. }
    ) || is_system_packaged_linux();
    if !package_managed && let Some(badge_label) = s.update.top_bar_badge_label() {
        bar = bar.child(
            Button::new(badge_label)
                .variant(ButtonVariant::Contrast)
                .on_press(|st: &mut AppState| {
                    st.update.reconcile_downloaded_file_exists();
                    st.overlay = Overlay::Settings(SettingsTab::Updates);
                })
                .build(k)
                .key("btn-topbar-update-pill"),
        );
    }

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
                None if spec.backend == BackendKind::BuiltinVm => {
                    "Working out download size…".into()
                }
                None => "Large images can take hours on a slow connection.".into(),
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
        Session::Failed { spec, stage, error } => {
            failed_view(k, &spec.app_title, *stage, error, s.is_update_installing())
        }
    }
}

fn catalog_view(s: &AppState, k: &Kit) -> El {
    let mut root = col().key("catalog-view").w_full().gap(16.0);

    if s.running_under_rosetta {
        root = root.child(
            Callout::warning()
                .description(
                    "Running the Intel macOS build under Rosetta on Apple Silicon — install the Apple Silicon (arm64) build to enable the Built-in VM backend.",
                )
                .build(k)
                .key("rosetta-warning-callout"),
        );
    }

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

    let update_installing = s.is_update_installing();
    for entry in entries {
        let id_fav = entry.id.clone();
        let id_launch = entry.id.clone();
        let id_version = entry.id.clone();
        let fav = s.is_favorite(&entry.id);
        let launchable = s.can_launch_entry(entry);
        let selected_ver = s.selected_version_for(entry);

        let mut actions = row().gap(space::S2).center_y();
        match &launchable {
            Ok(_) => {
                actions = actions
                    .child(
                        Button::new("Launch")
                            .variant(ButtonVariant::Contrast)
                            .disabled(update_installing)
                            .on_press(move |st: &mut AppState, tx: &mut Tx| {
                                st.launch_entry_with_tx(&id_launch, tx);
                            })
                            .build(k)
                            .key(format!("launch-{}", entry.id)),
                    )
                    .child(
                        Button::new(format!("Version: {selected_ver}"))
                            .variant(ButtonVariant::Neutral)
                            .on_press(move |st: &mut AppState| {
                                st.open_version_picker(&id_version);
                            })
                            .build(k)
                            .key(format!("version-{}", entry.id)),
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
                    .on_press(|st: &mut AppState, tx: &mut Tx| {
                        st.dispatch_with_tx(Event::CancelRequested, tx);
                    })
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
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.dispatch_with_tx(Event::OpenDesktopRequested, tx);
                })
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
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    st.dispatch_with_tx(Event::OpenJupyterWindowRequested, tx);
                })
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
        content = content.child(diagnostics_drawer(s, k, running));
    }

    Card::new()
        .child(content)
        .build(k)
        .key("running-session-card")
}

fn diagnostics_drawer(
    s: &AppState,
    k: &Kit,
    running: &sciget_core::RunningSession,
) -> El {
    let diag = s.backend_diagnostics();
    let jup_url = s
        .sanitized_jupyter_url()
        .unwrap_or_else(|| "Unavailable".into());
    let log_path = diag
        .log_file_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "In-memory session log".into());
    let disk_logs_enabled = s.logs_dir().is_some();
    let app_logs_status = match s.logs_dir() {
        Some(dir) => format!("App disk logs: {}", dir.display()),
        None => format!("App disk logs: Disabled — {}", s.logs_disabled_reason()),
    };

    let header = row()
        .w_full()
        .center_y()
        .gap(space::S2)
        .child(
            text("Session Diagnostics")
                .font(type_::BODY)
                .color(k.c.text_base),
        )
        .child(spacer())
        .child(
            Button::new("Copy Report")
                .variant(ButtonVariant::Neutral)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    let report = st.redacted_diagnostics_report();
                    tx.copy(report);
                    st.status_notice = Some("Copied redacted diagnostics report".into());
                })
                .build(k)
                .key("btn-diagnostics-copy-report"),
        )
        .child(
            Button::new(if s.diagnostics_show_logs {
                "Hide Log Tail"
            } else {
                "Show Log Tail"
            })
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState| {
                st.diagnostics_show_logs = !st.diagnostics_show_logs;
            })
            .build(k)
            .key("btn-diagnostics-toggle-logs"),
        )
        .child(
            Button::new("Close")
                .variant(ButtonVariant::Ghost)
                .on_press(|st: &mut AppState| st.diagnostics_open = false)
                .build(k)
                .key("btn-diagnostics-close"),
        );

    let mut drawer = col()
        .key("diagnostics-drawer")
        .w_full()
        .padding(space::S3)
        .radius(radius::SM)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base)
        .gap(space::S2)
        .child(header)
        .child(
            text(format!(
                "Session ID: {} • Native desktop: {} • In-app Jupyter: {} ({:?})",
                running.vm_or_container_id,
                running.capabilities.native_desktop,
                running.capabilities.jupyter,
                s.jupyter_host.strategy()
            ))
            .font(k.ty.text_small)
            .color(k.c.text_muted)
            .wrap(),
        )
        .child(
            text(format!(
                "Jupyter URL (redacted): {jup_url} • Log file: {log_path}"
            ))
            .font(k.ty.text_small)
            .color(k.c.text_muted)
            .wrap(),
        )
        .child(
            text(app_logs_status)
                .key("diagnostics-logs-status")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap(),
        );

    if disk_logs_enabled {
        drawer = drawer.child(
            row()
                .gap(space::S2)
                .child(
                    Button::new("Open Logs Folder")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|st: &mut AppState, tx: &mut Tx| {
                            if let Some(dir) = st.logs_dir().map(std::path::Path::to_path_buf)
                                && let Err(err) = tx.open_path(&dir)
                            {
                                st.status_notice =
                                    Some(format!("Could not open logs folder: {err:?}"));
                            }
                        })
                        .build(k)
                        .key("btn-diagnostics-open-logs-folder"),
                )
                .child(
                    Button::new("Copy Log Path")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|st: &mut AppState, tx: &mut Tx| {
                            if let Some(dir) = st.logs_dir() {
                                tx.copy(dir.display().to_string());
                                st.status_notice = Some("Copied logs directory path".into());
                            }
                        })
                        .build(k)
                        .key("btn-diagnostics-copy-logs-path"),
                ),
        );
    }

    if s.diagnostics_show_logs {
        let mut logs = col()
            .key("diagnostics-log-tail")
            .w_full()
            .padding(space::S2)
            .radius(radius::SM)
            .fill(k.c.layer_01)
            .gap(space::S1);
        for line in s.log_lines.iter().rev().take(8).rev() {
            logs = logs.child(text(line).font(k.ty.text_small).color(k.c.text_muted));
        }
        for line in diag.stderr_tail.iter().rev().take(6).rev() {
            logs = logs.child(
                text(format!("[ndappx] {line}"))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted),
            );
        }
        drawer = drawer.child(logs);
    }

    drawer
}

fn failed_view(
    k: &Kit,
    title: &str,
    stage: sciget_core::SessionStage,
    error: &sciget_core::SessionError,
    update_installing: bool,
) -> El {
    let mut buttons = row().gap(space::S2);
    if error.retryable {
        buttons = buttons.child(
            Button::new("Retry")
                .variant(ButtonVariant::Contrast)
                .disabled(update_installing)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    let next = st.next_attempt;
                    st.next_attempt = next.next();
                    st.dispatch_with_tx(
                        Event::RetryRequested {
                            attempt: next,
                            force_software_gpu: false,
                        },
                        tx,
                    );
                })
                .build(k)
                .key("btn-retry-session"),
        );
    }
    if error.gpu_related {
        buttons = buttons.child(
            Button::new("Try Software Rendering")
                .variant(ButtonVariant::Neutral)
                .disabled(update_installing)
                .on_press(|st: &mut AppState, tx: &mut Tx| {
                    let next = st.next_attempt;
                    st.next_attempt = next.next();
                    st.dispatch_with_tx(
                        Event::RetryRequested {
                            attempt: next,
                            force_software_gpu: true,
                        },
                        tx,
                    );
                })
                .build(k)
                .key("btn-retry-software"),
        );
    }
    buttons = buttons.child(
        Button::new("Back to Catalog")
            .variant(ButtonVariant::Ghost)
            .on_press(|st: &mut AppState, tx: &mut Tx| {
                st.dispatch_with_tx(Event::DismissFailure, tx);
            })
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
    match &s.overlay {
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
                                st.set_default_backend(kind);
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
                540.0,
                true,
            );
        }
        Overlay::VersionPicker(domain_id) => {
            let domain_id = domain_id.clone();
            let entry = s.catalog.get(&domain_id);
            let current = entry
                .map(|e| s.selected_version_for(e))
                .unwrap_or_else(|| "latest".into());
            let presets = entry
                .map(|e| s.preset_versions_for(e))
                .unwrap_or_else(|| vec!["latest".into()]);

            let mut preset_row = row().gap(space::S2).center_y();
            for (idx, tag) in presets.iter().enumerate() {
                let id_for_btn = domain_id.clone();
                let tag_for_btn = tag.clone();
                let is_selected = *tag == current;
                preset_row = preset_row.child(
                    Button::new(tag)
                        .variant(if is_selected {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .on_press(move |st: &mut AppState| {
                            st.select_version(&id_for_btn, tag_for_btn.clone());
                        })
                        .build(k)
                        .key(format!("version-preset-{idx}")),
                );
            }

            let id_apply = domain_id.clone();
            let mut body = col()
                .gap(space::S3)
                .child(
                    text("Choose a release tag or enter a custom container/VM tag:")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                )
                .child(preset_row)
                .child(
                    TextInput::new(&s.custom_version_edit)
                        .label("Custom image tag")
                        .placeholder("e.g. 2026-09-23 or latest")
                        .on_edit(|st: &mut AppState| &mut st.custom_version_edit)
                        .build(k)
                        .key("version-custom-input"),
                );

            if let Some(ref err) = s.custom_version_error {
                body = body.child(Callout::danger().description(err).build(k));
            }

            body = body.child(
                Button::new("Apply Tag")
                    .variant(ButtonVariant::Contrast)
                    .on_press(move |st: &mut AppState| st.apply_custom_version(&id_apply))
                    .build(k)
                    .key("btn-version-apply"),
            );

            overlay_shell(
                k,
                layer,
                "overlay-version-picker",
                "Select Domain Version",
                body,
                560.0,
                true,
            );
        }
        Overlay::Settings(active_tab) => {
            let active_tab = *active_tab;
            let mut tabs = row().gap(space::S1);
            for tab in SettingsTab::ALL {
                tabs = tabs.child(
                    Button::new(tab.label())
                        .variant(if tab == active_tab {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Ghost
                        })
                        .on_press(move |st: &mut AppState| {
                            if tab == SettingsTab::Updates {
                                st.update.reconcile_downloaded_file_exists();
                            }
                            st.overlay = Overlay::Settings(tab);
                        })
                        .build(k)
                        .key(format!("settings-tab-{tab:?}")),
                );
            }

            let tab_body = settings_tab_content(s, k, active_tab);
            let body = col().gap(space::S3).child(tabs).child(tab_body);
            overlay_shell(k, layer, "overlay-settings", "Settings", body, 620.0, true);
        }
        Overlay::RemoteConnect => {
            let mut body = col().gap(space::S3).child(
                TextInput::new(&s.remote_url_edit)
                    .label("Remote server URL")
                    .placeholder("https://play.neurodesk.org/")
                    .on_edit(|st: &mut AppState| &mut st.remote_url_edit)
                    .build(k)
                    .key("remote-url-input"),
            );
            if let Some(ref err) = s.remote_error {
                body = body.child(Callout::danger().description(err).build(k));
            }
            body = body.child(
                Button::new("Open in App Window")
                    .variant(ButtonVariant::Contrast)
                    .on_press(|st: &mut AppState, tx: &mut Tx| st.connect_remote_with_tx(tx))
                    .build(k)
                    .key("btn-connect-remote"),
            );
            if !s.settings.recent_remote_urls.is_empty() {
                let mut recents = col().gap(space::S1).child(
                    text("Recent remote servers (tokens stripped)")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
                for (idx, url) in s.settings.recent_remote_urls.iter().take(5).enumerate() {
                    let u = url.clone();
                    recents = recents.child(
                        Button::new(url)
                            .variant(ButtonVariant::Ghost)
                            .on_press(move |st: &mut AppState| st.pick_recent_remote(&u))
                            .build(k)
                            .key(format!("remote-recent-{idx}")),
                    );
                }
                body = body.child(recents);
            }
            overlay_shell(
                k,
                layer,
                "overlay-remote",
                "Connect to Remote Server",
                body,
                540.0,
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
                540.0,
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
            overlay_shell(k, layer, "overlay-about", "About Sciget", body, 540.0, true);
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
                        .on_press(|st: &mut AppState, tx: &mut Tx| {
                            st.overlay = Overlay::None;
                            st.dispatch_with_tx(Event::StopRequested(StopReason::UserStop), tx);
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
                540.0,
                true,
            );
        }
        Overlay::ConfirmQuit => {
            let body = row()
                .gap(space::S2)
                .child(
                    Button::new("Keep Running")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState, tx: &mut Tx| {
                            st.overlay = Overlay::None;
                            tx.cancel_quit();
                        })
                        .build(k)
                        .key("btn-confirm-quit-cancel"),
                )
                .child(
                    Button::new("Stop Session & Quit")
                        .variant(ButtonVariant::Danger)
                        .on_press(|st: &mut AppState, tx: &mut Tx| {
                            st.overlay = Overlay::None;
                            st.dispatch_with_tx(Event::StopRequested(StopReason::AppQuit), tx);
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
                540.0,
                false,
            );
        }
    }
}

fn settings_tab_content(s: &AppState, k: &Kit, tab: SettingsTab) -> El {
    match tab {
        SettingsTab::General => {
            let theme_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(text("Appearance").font(type_::BODY).color(k.c.text_base))
                .child(spacer())
                .child(theme_button(s, k, ThemeMode::System, "System", "btn-theme-system"))
                .child(theme_button(s, k, ThemeMode::Light, "Light", "btn-theme-light"))
                .child(theme_button(s, k, ThemeMode::Dark, "Dark", "btn-theme-dark"));

            let tray_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    text("Keep running in tray when window closes")
                        .font(type_::BODY)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(
                    Button::new(if s.settings.keep_running_in_tray {
                        "Enabled"
                    } else {
                        "Disabled"
                    })
                    .variant(if s.settings.keep_running_in_tray {
                        ButtonVariant::Contrast
                    } else {
                        ButtonVariant::Neutral
                    })
                    .on_press(|st: &mut AppState| {
                        st.settings.keep_running_in_tray = !st.settings.keep_running_in_tray;
                        st.save_settings();
                    })
                    .build(k)
                    .key("btn-settings-toggle-tray"),
                );

            let backend_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    text("Default execution backend")
                        .font(type_::BODY)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(backend_button(s, k, BackendKind::BuiltinVm))
                .child(backend_button(s, k, BackendKind::Docker))
                .child(backend_button(s, k, BackendKind::Podman));

            col()
                .w_full()
                .gap(space::S3)
                .child(theme_row)
                .child(backend_row)
                .child(tray_row)
        }

        SettingsTab::Resources => {
            let cpu_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    text(format!("CPU Cores: {}", s.settings.resources.cpus))
                        .key("settings-cpu-value")
                        .font(type_::BODY)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(
                    Button::new("−")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.adjust_cpus(-1))
                        .build(k)
                        .key("btn-settings-cpu-dec"),
                )
                .child(
                    Button::new("+")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.adjust_cpus(1))
                        .build(k)
                        .key("btn-settings-cpu-inc"),
                );

            let ram_gib = s.settings.resources.memory_mib as f32 / 1024.0;
            let ram_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    text(format!(
                        "Memory: {:.0} GiB ({} MiB)",
                        ram_gib, s.settings.resources.memory_mib
                    ))
                    .key("settings-ram-value")
                    .font(type_::BODY)
                    .color(k.c.text_base),
                )
                .child(spacer())
                .child(
                    Button::new("−1 GiB")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.adjust_memory_mib(-1024))
                        .build(k)
                        .key("btn-settings-ram-dec"),
                )
                .child(
                    Button::new("+1 GiB")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|st: &mut AppState| st.adjust_memory_mib(1024))
                        .build(k)
                        .key("btn-settings-ram-inc"),
                );

            let gpu_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    text("GPU Acceleration")
                        .font(type_::BODY)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(gpu_button(s, k, GpuChoice::Auto, "Auto", "btn-settings-gpu-auto"))
                .child(gpu_button(s, k, GpuChoice::On, "On", "btn-settings-gpu-on"))
                .child(gpu_button(s, k, GpuChoice::Off, "Off", "btn-settings-gpu-off"));

            col()
                .w_full()
                .gap(space::S3)
                .child(cpu_row)
                .child(ram_row)
                .child(gpu_row)
                .child(
                    text("Resource changes apply to the next launched VM session.")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                )
        }

        SettingsTab::Storage => {
            let folder_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    col()
                        .grow(1.0)
                        .gap(space::S1)
                        .child(
                            text("Neurodesktop Storage Directory")
                                .font(type_::BODY)
                                .color(k.c.text_base),
                        )
                        .child(
                            text(&s.settings.storage_directory)
                                .key("settings-storage-path")
                                .font(k.ty.text_small)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    Button::new("Choose Folder…")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|_st: &mut AppState, tx: &mut Tx| {
                            let options = FileDialogOptions {
                                title: "Select Neurodesktop Storage Directory".into(),
                                ..Default::default()
                            };
                            tx.open_folder(options, |state: &mut AppState, result, _| {
                                if let Ok(Some(path)) = result {
                                    state.set_storage_directory(
                                        path.to_string_lossy().into_owned(),
                                    );
                                }
                            });
                        })
                        .build(k)
                        .key("btn-settings-browse-storage"),
                )
                .child(
                    Button::new("Reset")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|st: &mut AppState| st.reset_storage_directory())
                        .build(k)
                        .key("btn-settings-reset-storage"),
                );

            let home_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(text("Home Directory").font(type_::BODY).color(k.c.text_base))
                .child(spacer())
                .child(
                    Button::new("Persistent")
                        .variant(if s.settings.home_mode == HomeMode::Persistent {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .on_press(|st: &mut AppState| {
                            st.settings.home_mode = HomeMode::Persistent;
                            st.save_settings();
                        })
                        .build(k)
                        .key("btn-settings-home-persistent"),
                )
                .child(
                    Button::new("Ephemeral")
                        .variant(if s.settings.home_mode == HomeMode::Ephemeral {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .on_press(|st: &mut AppState| {
                            st.settings.home_mode = HomeMode::Ephemeral;
                            st.save_settings();
                        })
                        .build(k)
                        .key("btn-settings-home-ephemeral"),
                );

            let cvmfs_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(text("CVMFS Mode").font(type_::BODY).color(k.c.text_base))
                .child(spacer())
                .child(
                    Button::new("Stream")
                        .variant(if s.settings.cvmfs_mode == CvmfsMode::Stream {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .on_press(|st: &mut AppState| {
                            st.settings.cvmfs_mode = CvmfsMode::Stream;
                            st.save_settings();
                        })
                        .build(k)
                        .key("btn-settings-cvmfs-stream"),
                )
                .child(
                    Button::new("Download")
                        .variant(if s.settings.cvmfs_mode == CvmfsMode::Download {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .on_press(|st: &mut AppState| {
                            st.settings.cvmfs_mode = CvmfsMode::Download;
                            st.save_settings();
                        })
                        .build(k)
                        .key("btn-settings-cvmfs-download"),
                );

            col()
                .w_full()
                .gap(space::S3)
                .child(folder_row)
                .child(home_row)
                .child(cvmfs_row)
        }

        SettingsTab::Privacy => col()
            .w_full()
            .gap(space::S3)
            .child(
                text("Anonymous usage telemetry never includes URLs, file paths, or session tokens.")
                    .font(k.ty.text_small)
                    .color(k.c.text_muted),
            )
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(space::S2)
                    .child(text("Anonymous Telemetry").font(type_::BODY).color(k.c.text_base))
                    .child(spacer())
                    .child(
                        Button::new("Off")
                            .variant(if s.settings.telemetry_consent == TelemetryConsent::Off {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Neutral
                            })
                            .on_press(|st: &mut AppState| {
                                st.set_telemetry_consent(TelemetryConsent::Off)
                            })
                            .build(k)
                            .key("btn-settings-telemetry-off"),
                    )
                    .child(
                        Button::new("On")
                            .variant(if s.settings.telemetry_consent == TelemetryConsent::On {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Neutral
                            })
                            .on_press(|st: &mut AppState| {
                                st.set_telemetry_consent(TelemetryConsent::On)
                            })
                            .build(k)
                            .key("btn-settings-telemetry-on"),
                    ),
            ),

        SettingsTab::Updates => {
            let package_manager_label = match &s.update.delivery_mode {
                InstallDeliveryMode::PackageManaged { manager } => Some(*manager),
                _ if is_system_packaged_linux() => Some("apt/dnf"),
                _ => None,
            };
            let system_managed = package_manager_label.is_some();
            let manual_reason = match &s.update.delivery_mode {
                InstallDeliveryMode::ManualDownload { reason } if !reason.is_empty() => {
                    Some(reason.as_str())
                }
                _ => None,
            };
            let in_place_managed =
                matches!(s.update.delivery_mode, InstallDeliveryMode::InPlaceManaged);
            let has_signing_key = !configured_update_pubkeys().is_empty();
            let session_active = s.session.is_active();
            let apply_blocked = s.update_apply_blocked();
            let is_checking = s.update.is_checking();
            let is_downloading = s.update.is_downloading();
            let active_channel = s.settings.effective_update_channel();

            let status_text = match &s.update.in_place {
                UpdateInPlacePhase::Downloading {
                    version,
                    step,
                    downloaded_bytes,
                    total_bytes,
                } => {
                    if *total_bytes > 0 {
                        let dl_mb = (*downloaded_bytes as f64) / (1024.0 * 1024.0);
                        let total_mb = (*total_bytes as f64) / (1024.0 * 1024.0);
                        let pct = ((*downloaded_bytes as f64 / *total_bytes as f64) * 100.0)
                            .clamp(0.0, 100.0)
                            .round() as u32;
                        format!(
                            "Staging verified {} update v{version} ({step}: {dl_mb:.1} / {total_mb:.1} MiB, {pct}%)…",
                            active_channel.as_str()
                        )
                    } else {
                        format!(
                            "Staging verified {} update v{version} ({step})…",
                            active_channel.as_str()
                        )
                    }
                }
                UpdateInPlacePhase::Ready { version } => {
                    format!("Update v{version} is verified and staged — restart to apply")
                }
                UpdateInPlacePhase::Installing { version } => {
                    format!("Applying verified update v{version} and restarting…")
                }
                UpdateInPlacePhase::Installed { version } => {
                    format!("Update v{version} is installed — restart Sciget to use it")
                }
                UpdateInPlacePhase::Idle => match &s.update.download {
                    UpdateDownloadPhase::Downloading {
                        version,
                        downloaded_bytes,
                        total_bytes,
                    } => {
                        let dl_mb = (*downloaded_bytes as f64) / (1024.0 * 1024.0);
                        let total_mb = (*total_bytes as f64) / (1024.0 * 1024.0);
                        let pct = if *total_bytes > 0 {
                            ((*downloaded_bytes as f64 / *total_bytes as f64) * 100.0)
                                .clamp(0.0, 100.0)
                                .round() as u32
                        } else {
                            0
                        };
                        format!(
                            "Downloading & verifying SHA-256 for v{version} ({dl_mb:.1} / {total_mb:.1} MiB, {pct}%)…"
                        )
                    }
                    UpdateDownloadPhase::Downloaded { version, .. } => {
                        format!("Verified v{version} (SHA-256 matched) — ready to install")
                    }
                    UpdateDownloadPhase::Error { version, message } => {
                        format!("Download for v{version} failed: {message}")
                    }
                    UpdateDownloadPhase::Idle => {
                        if let Some(ref offer) = s.update.offer {
                            let mb = (offer.size as f64) / (1024.0 * 1024.0);
                            format!(
                                "Signed {} update v{} is available ({mb:.1} MiB, SHA-256 verified)",
                                offer.channel.as_str(),
                                offer.version
                            )
                        } else if let Some(ref ver) = s.update.fallback_release_version {
                            format!(
                                "Signed {} update v{ver} is available — install manually from GitHub Releases",
                                active_channel.as_str()
                            )
                        } else {
                            match &s.update.check {
                                UpdateCheckPhase::Idle => {
                                    if let Some(mgr) = package_manager_label {
                                        format!(
                                            "Current version: v{} • {} channel • Updates are managed by your system package manager ({mgr})",
                                            env!("CARGO_PKG_VERSION"),
                                            active_channel.label()
                                        )
                                    } else if in_place_managed && has_signing_key {
                                        format!(
                                            "Current version: v{} • {} channel • Transactional in-place self-update active",
                                            env!("CARGO_PKG_VERSION"),
                                            active_channel.label()
                                        )
                                    } else if has_signing_key {
                                        format!(
                                            "Current version: v{} • {} channel • Ed25519 signed manifest verification active",
                                            env!("CARGO_PKG_VERSION"),
                                            active_channel.label()
                                        )
                                    } else {
                                        format!(
                                            "Current version: v{} • {} channel • Signed update verification activates in official release builds",
                                            env!("CARGO_PKG_VERSION"),
                                            active_channel.label()
                                        )
                                    }
                                }
                                UpdateCheckPhase::Checking => {
                                    format!(
                                        "Checking signed {} release manifest…",
                                        active_channel.as_str()
                                    )
                                }
                                UpdateCheckPhase::UpToDate { detail } => detail.clone(),
                                UpdateCheckPhase::Error(err) => {
                                    let lower = err.to_ascii_lowercase();
                                    let is_verification_err = s.update.stage_verification_rejected
                                        || lower.contains("signature")
                                        || lower.contains("checksum")
                                        || lower.contains("sha256")
                                        || lower.contains("sha-256")
                                        || lower.contains("verif")
                                        || lower.contains("downgrade")
                                        || lower.contains("rollback")
                                        || lower.contains("equivocation")
                                        || lower.contains("tamper");
                                    if is_verification_err {
                                        format!(
                                            "Update failed verification ({err}) — do not install manually."
                                        )
                                    } else {
                                        format!("Update check failed: {err}")
                                    }
                                }
                            }
                        }
                    }
                },
            };

            let has_active_update = s.update.offer.is_some()
                || s.update.fallback_release_version.is_some()
                || !matches!(s.update.download, UpdateDownloadPhase::Idle)
                || !matches!(s.update.in_place, UpdateInPlacePhase::Idle);

            let secondary_check_note = if has_active_update {
                match &s.update.check {
                    UpdateCheckPhase::Checking => {
                        Some("Refreshing signed release manifest in background…".to_owned())
                    }
                    UpdateCheckPhase::Error(err) => {
                        if s.update.fallback_release_version.is_some()
                            && !s.update.is_in_place_ready()
                            && s.update.offer.is_none()
                        {
                            Some(format!(
                                "Automatic update staging failed ({err}) — retry or install manually from GitHub Releases"
                            ))
                        } else {
                            Some(format!(
                                "Latest check failed ({err}) — keeping previously verified update"
                            ))
                        }
                    }
                    _ => None,
                }
            } else {
                None
            };

            let download_progress_frac = match &s.update.in_place {
                UpdateInPlacePhase::Downloading {
                    downloaded_bytes,
                    total_bytes,
                    ..
                } if *total_bytes > 0 => {
                    Some((*downloaded_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0))
                }
                _ => match &s.update.download {
                    UpdateDownloadPhase::Downloading {
                        downloaded_bytes,
                        total_bytes,
                        ..
                    } if *total_bytes > 0 => {
                        Some((*downloaded_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0))
                    }
                    _ => None,
                },
            };

            let downloaded_path_label = match &s.update.download {
                UpdateDownloadPhase::Downloaded { path, .. } => {
                    const MAX_CHARS: usize = 62;
                    let count = path.chars().count();
                    let display = if count > MAX_CHARS {
                        let tail: String = path.chars().skip(count - (MAX_CHARS - 1)).collect();
                        format!("…{tail}")
                    } else {
                        path.clone()
                    };
                    Some(format!("Saved to: {display}"))
                }
                _ => None,
            };

            let mut actions = row().gap(space::S2).center_y().child(
                Button::new(if is_checking {
                    "Checking…"
                } else {
                    "Check for Updates Now"
                })
                .variant(ButtonVariant::Neutral)
                .disabled(
                    is_checking
                        || matches!(s.update.in_place, UpdateInPlacePhase::Installing { .. }),
                )
                .on_press(|st: &mut AppState| st.trigger_update_check())
                .build(k)
                .key("btn-settings-check-updates"),
            );

            if !system_managed {
                match &s.update.in_place {
                    UpdateInPlacePhase::Ready { version }
                    | UpdateInPlacePhase::Installed { version } => {
                        let rel_url = format!("{RELEASE_TAG_BASE_URL}v{version}");
                        let cta_label = match &s.update.in_place {
                            UpdateInPlacePhase::Installed { .. } => {
                                format!("Restart to Finish v{version}")
                            }
                            _ => format!("Restart & Apply v{version}"),
                        };
                        actions = actions
                            .child(
                                Button::new(cta_label)
                                    .variant(ButtonVariant::Contrast)
                                    .disabled(apply_blocked)
                                    .on_press(|st: &mut AppState, tx: &mut Tx| {
                                        st.trigger_update_apply_with_tx(tx)
                                    })
                                    .build(k)
                                    .key("btn-settings-apply-update"),
                            )
                            .child(
                                Button::new("Open Release Page")
                                    .variant(ButtonVariant::Neutral)
                                    .disabled(session_active)
                                    .on_press(move |_st: &mut AppState, tx: &mut Tx| {
                                        let _ = tx.open_url(&rel_url);
                                    })
                                    .build(k)
                                    .key("btn-settings-open-update-url"),
                            );
                        if apply_blocked {
                            actions = actions.child(
                                text(
                                    "Stop the active session and wait for the backend to exit before applying this update.",
                                )
                                .font(k.ty.text_small)
                                .color(k.c.text_muted),
                            );
                        }
                    }
                    UpdateInPlacePhase::Downloading { .. } if session_active => {
                        actions = actions.child(
                            text(
                                "Update staging runs safely in the background; stop the active session before restarting to apply.",
                            )
                            .font(k.ty.text_small)
                            .color(k.c.text_muted),
                        );
                    }
                    UpdateInPlacePhase::Installing { .. }
                    | UpdateInPlacePhase::Downloading { .. } => {}
                    UpdateInPlacePhase::Idle => match &s.update.download {
                        UpdateDownloadPhase::Downloaded {
                            path,
                            release_page_url,
                            ..
                        } => {
                            let copy_path = path.clone();
                            let rel_url = release_page_url.clone();
                            actions = actions
                                .child(
                                    Button::new("Copy File Path")
                                        .variant(ButtonVariant::Contrast)
                                        .on_press(move |st: &mut AppState, tx: &mut Tx| {
                                            if st.update.reconcile_downloaded_file_exists() {
                                                st.status_notice = Some(
                                                    "Downloaded update file is missing — please re-download."
                                                        .into(),
                                                );
                                                return;
                                            }
                                            tx.copy(copy_path.clone());
                                            st.status_notice = Some(
                                                "Copied verified update path to clipboard".into(),
                                            );
                                        })
                                        .build(k)
                                        .key("btn-settings-copy-update-path"),
                                )
                                .child(
                                    Button::new("Open Release Page")
                                        .variant(ButtonVariant::Neutral)
                                        .disabled(session_active)
                                        .on_press(move |_st: &mut AppState, tx: &mut Tx| {
                                            let _ = tx.open_url(&rel_url);
                                        })
                                        .build(k)
                                        .key("btn-settings-open-update-url"),
                                );
                            if session_active {
                                actions = actions.child(
                                    text("Stop the active session before installing this update.")
                                        .font(k.ty.text_small)
                                        .color(k.c.text_muted),
                                );
                            }
                        }
                        UpdateDownloadPhase::Idle | UpdateDownloadPhase::Error { .. }
                            if !is_downloading =>
                        {
                            if let Some(ref offer) = s.update.offer {
                                let dl_url = offer.release_page_url.clone();
                                actions = actions
                                    .child(
                                        Button::new("Download Verified Update")
                                            .variant(ButtonVariant::Contrast)
                                            .on_press(|st: &mut AppState| {
                                                st.trigger_update_download()
                                            })
                                            .build(k)
                                            .key("btn-settings-download-update"),
                                    )
                                    .child(
                                        Button::new("Open Release Page")
                                            .variant(ButtonVariant::Neutral)
                                            .disabled(session_active)
                                            .on_press(move |_st: &mut AppState, tx: &mut Tx| {
                                                let _ = tx.open_url(&dl_url);
                                            })
                                            .build(k)
                                            .key("btn-settings-open-update-url"),
                                    );
                                if session_active {
                                    actions = actions.child(
                                        text("Downloads run safely in the background; stop the active session before installing.")
                                            .font(k.ty.text_small)
                                            .color(k.c.text_muted),
                                    );
                                }
                            } else if let Some(ref ver) = s.update.fallback_release_version {
                                let rel_url = format!("{RELEASE_TAG_BASE_URL}v{ver}");
                                actions = actions.child(
                                    Button::new("Open Release Page")
                                        .variant(ButtonVariant::Contrast)
                                        .disabled(session_active)
                                        .on_press(move |_st: &mut AppState, tx: &mut Tx| {
                                            let _ = tx.open_url(&rel_url);
                                        })
                                        .build(k)
                                        .key("btn-settings-open-update-url"),
                                );
                            }
                        }
                        _ => {}
                    },
                }
            }

            let channel_row = row()
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    col()
                        .grow(1.0)
                        .gap(space::S1)
                        .child(text("Release channel").font(type_::BODY).color(k.c.text_base))
                        .child(
                            text(match active_channel {
                                UpdateChannel::Stable => {
                                    if env!("CARGO_PKG_VERSION").starts_with("0.1.0-") {
                                        "Stable releases (includes pre-0.1.0 bridge updates until v0.1.0)"
                                    } else {
                                        "Stable releases only (recommended)"
                                    }
                                }
                                UpdateChannel::Beta => {
                                    "Pre-release alpha/beta builds plus stable releases"
                                }
                            })
                            .font(k.ty.text_small)
                            .color(k.c.text_muted),
                        ),
                )
                .child(
                    Button::new("Stable")
                        .variant(if active_channel == UpdateChannel::Stable {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .disabled(s.is_update_installing())
                        .on_press(|st: &mut AppState| {
                            st.set_update_channel(UpdateChannel::Stable);
                        })
                        .build(k)
                        .key("btn-settings-channel-stable"),
                )
                .child(
                    Button::new("Beta")
                        .variant(if active_channel == UpdateChannel::Beta {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .disabled(s.is_update_installing())
                        .on_press(|st: &mut AppState| {
                            st.set_update_channel(UpdateChannel::Beta);
                        })
                        .build(k)
                        .key("btn-settings-channel-beta"),
                );

            let mut panel = col()
                .w_full()
                .gap(space::S3)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(space::S2)
                        .child(
                            text("Automatically check for signed Sciget updates")
                                .font(type_::BODY)
                                .color(k.c.text_base),
                        )
                        .child(spacer())
                        .child(
                            Button::new(if s.settings.auto_check_updates {
                                "Enabled"
                            } else {
                                "Disabled"
                            })
                            .variant(if s.settings.auto_check_updates {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Neutral
                            })
                            .on_press(|st: &mut AppState| {
                                st.set_auto_check_updates(!st.settings.auto_check_updates);
                            })
                            .build(k)
                            .key("btn-settings-toggle-updates"),
                        ),
                )
                .child(channel_row)
                .child(
                    text(status_text)
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
            if let Some(reason) = manual_reason {
                panel = panel.child(
                    text(reason)
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
            }
            if let Some(ref apply_err) = s.update.apply_error {
                panel = panel.child(
                    text(format!("Update apply failed: {apply_err}"))
                        .font(k.ty.text_small)
                        .color(k.c.danger.fg),
                );
            }
            if let Some(frac) = download_progress_frac {
                panel = panel.child(
                    Progress::new(Some(frac))
                        .build(k)
                        .key("update-download-progress"),
                );
            }
            if let Some(note) = secondary_check_note {
                panel = panel.child(
                    text(note)
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
            }
            if let Some(path_label) = downloaded_path_label {
                panel = panel.child(
                    text(path_label)
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                );
            }
            panel.child(actions)
        }

        SettingsTab::Advanced => {
            let diag = s.backend_diagnostics();
            let bin_label = diag
                .resolved_binary
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not found (set SCIGET_NDAPPX_BIN)".into());
            let disk_logs_enabled = s.logs_dir().is_some();
            let app_logs_status = match s.logs_dir() {
                Some(dir) => format!("Diagnostics disk logs: {}", dir.display()),
                None => format!(
                    "Diagnostics disk logs: Disabled — {}",
                    s.logs_disabled_reason()
                ),
            };

            let mut panel = col()
                .w_full()
                .gap(space::S3)
                .child(
                    text(format!("NeurodeskAppX binary: {bin_label}"))
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                )
                .child(
                    text(format!(
                        "In-app Jupyter strategy: {:?}",
                        s.jupyter_host.strategy()
                    ))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted),
                )
                .child(
                    text(app_logs_status)
                        .key("settings-logs-status")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted)
                        .wrap(),
                );

            if disk_logs_enabled {
                panel = panel.child(
                    row()
                        .gap(space::S2)
                        .child(
                            Button::new("Open Logs Folder")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|st: &mut AppState, tx: &mut Tx| {
                                    if let Some(dir) =
                                        st.logs_dir().map(std::path::Path::to_path_buf)
                                        && let Err(err) = tx.open_path(&dir)
                                    {
                                        st.status_notice =
                                            Some(format!("Could not open logs folder: {err:?}"));
                                    }
                                })
                                .build(k)
                                .key("btn-settings-open-logs-folder"),
                        )
                        .child(
                            Button::new("Copy Log Path")
                                .variant(ButtonVariant::Ghost)
                                .on_press(|st: &mut AppState, tx: &mut Tx| {
                                    if let Some(dir) = st.logs_dir() {
                                        tx.copy(dir.display().to_string());
                                        st.status_notice =
                                            Some("Copied logs directory path".into());
                                    }
                                })
                                .build(k)
                                .key("btn-settings-copy-log-path"),
                        ),
                );
            }

            panel.child(
                row()
                    .gap(space::S2)
                    .child(
                        Button::new("Refresh Catalog")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|st: &mut AppState| st.trigger_catalog_refresh())
                            .build(k)
                            .key("btn-settings-refresh-catalog"),
                    )
                    .child(
                        Button::new("Import Legacy Settings…")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|_st: &mut AppState, tx: &mut Tx| {
                                let options = FileDialogOptions {
                                    title: "Select Legacy Sciget/Neurodesk Config Folder".into(),
                                    ..Default::default()
                                };
                                tx.open_folder(options, |state: &mut AppState, result, tx| {
                                    if let Ok(Some(path)) = result {
                                        state.import_legacy_settings_from(&path, tx);
                                    }
                                });
                            })
                            .build(k)
                            .key("btn-settings-import-legacy"),
                    )
                    .child(
                        Button::new("Reset All Settings")
                            .variant(ButtonVariant::Ghost)
                            .on_press(|st: &mut AppState| st.reset_settings())
                            .build(k)
                            .key("btn-settings-reset-all"),
                    ),
            )
        }
    }
}

fn theme_button(
    s: &AppState,
    k: &Kit,
    mode: ThemeMode,
    label: &'static str,
    key: &'static str,
) -> El {
    Button::new(label)
        .variant(if s.settings.theme == mode {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Neutral
        })
        .on_press(move |st: &mut AppState, tx: &mut Tx| st.set_theme_with_tx(mode, tx))
        .build(k)
        .key(key)
}

fn gpu_button(
    s: &AppState,
    k: &Kit,
    choice: GpuChoice,
    label: &'static str,
    key: &'static str,
) -> El {
    Button::new(label)
        .variant(if s.settings.resources.gpu == choice {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Neutral
        })
        .on_press(move |st: &mut AppState| st.set_gpu_choice(choice))
        .build(k)
        .key(key)
}

fn backend_button(s: &AppState, k: &Kit, kind: BackendKind) -> El {
    Button::new(kind.label())
        .variant(if s.settings.default_backend == kind {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Neutral
        })
        .on_press(move |st: &mut AppState| st.set_default_backend(kind))
        .build(k)
        .key(format!("btn-settings-backend-{kind:?}"))
}

fn overlay_shell(
    k: &Kit,
    layer: &mut Vec<El>,
    key: &'static str,
    title: &'static str,
    body: El,
    width: f32,
    closable: bool,
) {
    let mut dlg = if closable {
        Dialog::new(key, title)
            .open(true)
            .width(width)
            .fit()
            .body_padded(true)
            .click_outside(true)
            .close_button(true)
            .on_close(|st: &mut AppState| st.overlay = Overlay::None)
    } else {
        Dialog::alert(key, title)
            .open(true)
            .width(width)
            .fit()
            .body_padded(true)
            .close_button(false)
    };
    dlg = dlg.child(body);
    dlg.build(k, layer);
}
