//! Desktop shell integration: cross-platform system tray (`rune::tray`) and native OS
//! notifications (`rune-notify`). Strictly no-ops in headless/test runs.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use rune::tray::{Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};
use rune::AppHandle;
use rune_notify::{Identity, Notification};
use sciget_core::{Event, Session, StopReason};

use crate::state::{APP_ID, APP_NAME, AppState, Overlay};

#[derive(Clone, Default)]
pub struct TrayHost {
    tray: Rc<RefCell<Option<Tray>>>,
    #[cfg(test)]
    test_installed: Rc<RefCell<bool>>,
}

impl fmt::Debug for TrayHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrayHost")
            .field("installed", &self.is_installed())
            .finish()
    }
}

impl TrayHost {
    pub fn install(&self, handle: AppHandle<AppState>) {
        if rune::is_headless() {
            return;
        }
        let spec = TraySpec::new(APP_ID, APP_NAME, sciget_tray_icon())
            .tooltip(tray_tooltip(&Session::Idle))
            .menu(build_tray_menu(&Session::Idle));

        let cb_handle = handle.clone();
        match Tray::new(spec, move |ev| match ev {
            TrayEvent::Activate { .. } => {
                cb_handle.show();
                cb_handle.focus();
            }
            TrayEvent::Menu(id) => match id.as_str() {
                "show" => {
                    cb_handle.show();
                    cb_handle.focus();
                }
                "open-desktop" => {
                    cb_handle.update(|state, tx| {
                        state.dispatch_with_tx(Event::OpenDesktopRequested, tx);
                    });
                }
                "open-jupyter" => {
                    cb_handle.update(|state, tx| {
                        state.dispatch_with_tx(Event::OpenJupyterWindowRequested, tx);
                    });
                }
                "stop-session" => {
                    cb_handle.show();
                    cb_handle.focus();
                    cb_handle.update(|state, _tx| {
                        if state.session.is_active() {
                            state.overlay = Overlay::ConfirmStop;
                        }
                    });
                }
                "quit" => {
                    cb_handle.update(|state, tx| {
                        if state.session.is_active() {
                            if let Some(ref handle) = state.app_handle {
                                handle.show();
                                handle.focus();
                            }
                            state.dispatch_with_tx(Event::StopRequested(StopReason::AppQuit), tx);
                        } else {
                            state.jupyter_host.close();
                            state.glass_host.close();
                            tx.quit();
                        }
                    });
                }
                _ => {}
            },
            _ => {}
        }) {
            Ok(tray) => {
                *self.tray.borrow_mut() = Some(tray);
            }
            Err(err) => {
                log::warn!("System tray unavailable: {err}");
            }
        }
    }

    pub fn is_installed(&self) -> bool {
        #[cfg(test)]
        if *self.test_installed.borrow() {
            return true;
        }
        self.tray.borrow().is_some()
    }

    #[cfg(test)]
    pub fn mark_installed_for_test(&self) {
        *self.test_installed.borrow_mut() = true;
    }

    pub fn sync_session(&self, session: &Session) {
        if let Some(ref tray) = *self.tray.borrow() {
            tray.set_tooltip(tray_tooltip(session));
            tray.set_menu(build_tray_menu(session));
        }
    }
}

/// Builds the tray context menu for the current session state.
pub fn build_tray_menu(session: &Session) -> Vec<TrayItem> {
    let mut items = vec![
        TrayItem::Action {
            id: "show".into(),
            label: "Show Sciget".into(),
            enabled: true,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: "status".into(),
            label: tray_tooltip(session),
            enabled: false,
        },
    ];

    if let Session::Running { running, .. } = session {
        if running.capabilities.native_desktop {
            items.push(TrayItem::Action {
                id: "open-desktop".into(),
                label: "Open Integrated Desktop".into(),
                enabled: true,
            });
        }
        if running.jupyter.is_some() {
            items.push(TrayItem::Action {
                id: "open-jupyter".into(),
                label: "Open JupyterLab".into(),
                enabled: true,
            });
        }
        items.push(TrayItem::Action {
            id: "stop-session".into(),
            label: "Stop Session".into(),
            enabled: true,
        });
    } else if session.is_active() && !matches!(session, Session::Stopping { .. }) {
        items.push(TrayItem::Action {
            id: "stop-session".into(),
            label: "Cancel / Stop Session".into(),
            enabled: true,
        });
    }

    items.push(TrayItem::Separator);
    items.push(TrayItem::Action {
        id: "quit".into(),
        label: "Quit Sciget".into(),
        enabled: true,
    });
    items
}

pub fn tray_tooltip(session: &Session) -> String {
    match session {
        Session::Idle => "Sciget — Idle".into(),
        Session::Preflight { spec, .. } => format!("Sciget — Checking {}…", spec.app_title),
        Session::Pulling { spec, .. } => format!("Sciget — Pulling {}…", spec.app_title),
        Session::Booting { spec, phase, .. } => {
            format!("Sciget — {} ({})", spec.app_title, phase.label())
        }
        Session::Running { spec, .. } => format!("Sciget — {} running", spec.app_title),
        Session::Stopping { spec, .. } => format!("Sciget — Stopping {}…", spec.app_title),
        Session::Failed { spec, .. } => format!("Sciget — {} failed", spec.app_title),
    }
}

/// Generates a crisp 32×32 monochrome template emblem for the OS menu bar / system tray.
pub fn sciget_tray_icon() -> TrayIcon {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = 15.5_f32;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring = (9.5..=13.0).contains(&dist);
            let core = dist <= 4.5;
            if ring || core {
                let off = ((y * SIZE + x) * 4) as usize;
                rgba[off] = 255;
                rgba[off + 1] = 255;
                rgba[off + 2] = 255;
                rgba[off + 3] = 255;
            }
        }
    }
    TrayIcon::rgba(SIZE, SIZE, rgba).template(true)
}

/// Registers native OS notifications and wires clicks to show & focus Sciget.
pub fn install_notifications(handle: AppHandle<AppState>) {
    if rune::is_headless() {
        return;
    }
    let identity = Identity::new(APP_ID, APP_NAME);
    if let Err(err) = rune_notify::register(&identity) {
        log::debug!("Desktop notifications unavailable: {err}");
        return;
    }
    rune_notify::on_click(move |_click| {
        handle.show();
        handle.focus();
    });
}

pub fn post_session_ready_notification(app_title: &str) {
    if rune::is_headless() {
        return;
    }
    let note = Notification::new("sciget-session-ready", format!("{app_title} is ready"))
        .body("Your Sciget session is running. Click to return to Sciget.");
    let _ = rune_notify::post(&note);
}

pub fn post_tray_background_notification() {
    if rune::is_headless() {
        return;
    }
    let note = Notification::new("sciget-tray-running", "Sciget is still running in the tray")
        .body("Your active session continues in the background. Use the tray icon to reopen or quit.");
    let _ = rune_notify::post(&note);
}
