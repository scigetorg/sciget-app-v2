mod glass_host;
mod jupyter_host;
mod runner;
mod shell;
mod state;
#[cfg(test)]
mod tests;
mod theme;
mod view;

use std::sync::Arc;
use std::time::Duration;

use rune::{App, AppSpec, CloseResponse, QuitCleanup, QuitReason, QuitResponse, Tx};
use sciget_adapters::{
    BuiltinVmAdapter, RotatingLogWriter, build_apply_host_config, format_version_banner,
};
use sciget_core::{Event, Session, StopReason};

use crate::runner::{AppHandleSink, EffectRunner, probe_backends_async};
use crate::shell::{install_notifications, post_tray_background_notification};
use crate::state::{APP_ID, APP_NAME, AppState, Overlay, SCENES};

fn on_close_request(s: &mut AppState, tx: &mut Tx) -> CloseResponse {
    if s.settings.keep_running_in_tray && s.tray_host.is_installed() {
        if let Some(ref handle) = s.app_handle {
            handle.hide();
        }
        s.status_notice = Some("Sciget continues running in the system tray".into());
        if s.session.is_active() && !s.tray_notified {
            s.tray_notified = true;
            post_tray_background_notification();
        }
        return CloseResponse::Defer;
    }

    if s.session.is_active() {
        if let Some(ref handle) = s.app_handle {
            handle.show();
            handle.focus();
        }
        s.overlay = Overlay::ConfirmQuit;
        CloseResponse::Defer
    } else {
        s.jupyter_host.close();
        s.glass_host.close();
        tx.quit();
        CloseResponse::Close
    }
}

fn on_quit_request(s: &mut AppState, _tx: &mut Tx) -> QuitResponse {
    if s.session.is_active() {
        if let Some(ref handle) = s.app_handle {
            handle.show();
            handle.focus();
        }
        s.overlay = Overlay::ConfirmQuit;
        QuitResponse::Defer
    } else {
        s.jupyter_host.close();
        s.glass_host.close();
        QuitResponse::Quit
    }
}

fn on_quit_request_with_reason(s: &mut AppState, reason: QuitReason, tx: &mut Tx) -> QuitResponse {
    if reason == QuitReason::Update {
        if s.update_apply_blocked() {
            s.status_notice = Some(
                "Stop the active session and wait for the backend to exit before applying the update."
                    .into(),
            );
            tx.cancel_quit();
            return QuitResponse::Defer;
        }
        s.jupyter_host.close();
        s.glass_host.close();
        return QuitResponse::Quit;
    }
    on_quit_request(s, tx)
}

fn on_quit_cleanup(s: &mut AppState, cleanup: QuitCleanup, tx: &mut Tx) {
    s.jupyter_host.close();
    s.glass_host.close();
    s.shutdown_updater_service();

    if s.session.is_active() {
        *s.pending_quit_cleanup.borrow_mut() = Some(cleanup);
        if !matches!(s.session, Session::Stopping { .. }) {
            s.dispatch_with_tx(Event::StopRequested(StopReason::AppQuit), tx);
        }
        return;
    }

    if let Some(runner) = s.runner.clone()
        && runner.has_active_supervisor()
    {
        let log_writer = s.log_writer.clone();
        let _ = rune::task::spawn("sciget-quit-cleanup", move || {
            runner.force_drop_supervisor();
            if let Some(writer) = log_writer {
                writer.shutdown();
            }
            cleanup.finish();
        });
        return;
    }

    if let Some(writer) = s.log_writer.take() {
        writer.shutdown();
    }
    cleanup.finish();
}

fn main() {
    let version_banner = format_version_banner(env!("CARGO_PKG_VERSION"));
    rune::handoff::Handoff::new()
        .stage_warm_banner(&version_banner)
        .init();

    // Intercept `--apply-update` (and Linux `--install-linux` / `--uninstall-linux`) early with
    // Sciget's compiled-in host config defaults so `v1 -> v2` handoffs work without relying on
    // process environment variables.
    rune_update::apply::run_if_asked_with(build_apply_host_config(env!("CARGO_PKG_VERSION")));

    // Record the pre-swap executable path at startup so Linux "Restart to Finish" can launch the
    // swapped replacement at `<root>/bin/sciget-app-v2` even if `/proc/self/exe` becomes deleted.
    state::record_startup_exe();

    // Match argv[1] == "--version" cleanly before single_instance/GPU init so `rune-update`
    // staging verification and release smoke checks get the channel-qualified banner and exit 0.
    if std::env::args_os()
        .nth(1)
        .and_then(|arg| arg.into_string().ok())
        .as_deref()
        == Some("--version")
    {
        println!("{version_banner}");
        return;
    }

    rune::prewarm_gpu();

    let headless = rune::is_headless();
    rune::set_app_id(APP_ID);

    if !headless && !rune::single_instance(APP_ID) {
        return;
    }

    let spec = AppSpec::<AppState> {
        min_size: Some((720.0, 520.0)),
        scenes: SCENES,
        ..AppSpec::new(
            APP_NAME,
            (980.0, 680.0),
            AppState::default_for_scene,
            view::view,
        )
    };

    let app = App::new(spec)
        .keep_running()
        .on_close_request(on_close_request)
        .on_quit_request_with_reason(on_quit_request_with_reason)
        .on_reopen(|s: &mut AppState, _has_visible, _| {
            if let Some(ref handle) = s.app_handle {
                handle.show();
                handle.focus();
            }
            true
        })
        .on_open_args(|s: &mut AppState, _launch_args, _| {
            if let Some(ref handle) = s.app_handle {
                handle.show();
                handle.focus();
            }
        })
        .on_quit_cleanup(Duration::from_secs(30), on_quit_cleanup)
        .keep_visible_during_quit_cleanup(true);

    if !headless {
        let handle = app.handle();
        install_notifications(handle.clone());
        let log_writer = match RotatingLogWriter::open_default() {
            Ok(w) => Some(w),
            Err(err) => {
                log::warn!("Disk logging disabled: {err}");
                None
            }
        };
        let vm = Arc::new(BuiltinVmAdapter::default());
        let sink = Arc::new(AppHandleSink::new(handle.clone()));
        let runner = Arc::new(EffectRunner::new(Arc::clone(&vm), sink));
        let attach_handle = handle.clone();
        let tray_handle = handle.clone();
        handle.update(move |state, tx| {
            state.attach_log_writer(log_writer);
            state.attach_runtime(runner, Some(attach_handle));
            state.initialize_live_persistence(tx);
            state.initialize_updater_service();
            state.tray_host.install(tray_handle);
        });
        probe_backends_async(handle, vm);
    }

    app.run();
}
