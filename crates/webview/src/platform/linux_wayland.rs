//! Linux Wayland companion GTK/WebKitGTK window sharing `application_id = "org.sciget.desktop"`.
//!
//! Because GTK opens its own private `wl_display` connection and cannot attach to Rune's
//! winit `wl_subsurface`, Wayland sessions host JupyterLab in a dedicated app-owned GTK
//! window with the exact same `application_id` so GNOME/KDE compositors group it under
//! Sciget's single taskbar/dock icon.
//!
//! GTK is initialized **once** on a single process-long host thread so closing and reopening
//! the Jupyter window across multiple sessions works cleanly without violating GTK's
//! single-thread initialization invariant.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use gtk::gio::ApplicationFlags;
use gtk::glib;
use gtk::prelude::*;
use sciget_core::SecretToken;
use wry::WebViewBuilderExtUnix;

use crate::platform::common::build_wry_builder;
use crate::{APP_ID, JupyterToolbarAction, JupyterWindowConfig, WebviewCallbacks, WebviewError};

const WAYLAND_INIT_TIMEOUT: Duration = Duration::from_secs(10);

static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1);
static GTK_HOST: OnceLock<Result<mpsc::Sender<GtkHostMsg>, String>> = OnceLock::new();

enum GtkHostMsg {
    Open {
        id: u64,
        config: JupyterWindowConfig,
        callbacks: WebviewCallbacks,
        reply: mpsc::SyncSender<Result<(), WebviewError>>,
    },
    Reload(u64),
    Focus(u64),
    LoadUrl(u64, SecretToken),
    Close(u64),
}

struct LiveGtkWindow {
    window: gtk::ApplicationWindow,
    webview: Option<wry::WebView>,
}

#[derive(Debug)]
pub(crate) struct WaylandCompanion {
    id: u64,
    tx: mpsc::Sender<GtkHostMsg>,
}

impl WaylandCompanion {
    pub(crate) fn open(
        config: JupyterWindowConfig,
        callbacks: WebviewCallbacks,
    ) -> Result<Self, WebviewError> {
        let tx = ensure_gtk_host().map_err(WebviewError::Unavailable)?;
        let id = NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), WebviewError>>(1);

        tx.send(GtkHostMsg::Open {
            id,
            config,
            callbacks,
            reply: reply_tx,
        })
        .map_err(|_| WebviewError::Unavailable("Wayland GTK host thread stopped".into()))?;

        match reply_rx.recv_timeout(WAYLAND_INIT_TIMEOUT) {
            Ok(Ok(())) => Ok(Self { id, tx }),
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(WebviewError::Unavailable(
                "Timed out waiting for Wayland GTK companion window initialization".into(),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(WebviewError::Unavailable(
                "Wayland companion window exited before initialization".into(),
            )),
        }
    }

    pub(crate) fn reload(&self) {
        let _ = self.tx.send(GtkHostMsg::Reload(self.id));
    }

    pub(crate) fn focus(&self) {
        let _ = self.tx.send(GtkHostMsg::Focus(self.id));
    }

    pub(crate) fn load_url(&self, auth_url: SecretToken) {
        let _ = self.tx.send(GtkHostMsg::LoadUrl(self.id, auth_url));
    }

    pub(crate) fn close(&self) {
        let _ = self.tx.send(GtkHostMsg::Close(self.id));
    }
}

impl Drop for WaylandCompanion {
    fn drop(&mut self) {
        self.close();
    }
}

fn ensure_gtk_host() -> Result<mpsc::Sender<GtkHostMsg>, String> {
    GTK_HOST
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<GtkHostMsg>();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

            thread::Builder::new()
                .name("sciget-wayland-gtk-host".into())
                .spawn(move || run_gtk_host_loop(rx, ready_tx))
                .map_err(|e| format!("failed to spawn Wayland GTK host thread: {e}"))?;

            match ready_rx.recv_timeout(WAYLAND_INIT_TIMEOUT) {
                Ok(Ok(())) => Ok(tx),
                Ok(Err(err)) => Err(err),
                Err(_) => Err("Wayland GTK host thread failed to initialize in time".into()),
            }
        })
        .clone()
}

fn run_gtk_host_loop(
    rx: mpsc::Receiver<GtkHostMsg>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(err) = gtk::init() {
        let _ = ready_tx.send(Err(format!("GTK initialization failed on Wayland: {err}")));
        return;
    }

    // Set WM_CLASS / Wayland app_id so the compositor groups companion windows with Sciget.
    gtk::gdk::set_program_class(APP_ID);

    let app = gtk::Application::new(Some(APP_ID), ApplicationFlags::NON_UNIQUE);
    let ready_slot = Rc::new(RefCell::new(Some(ready_tx)));
    let rx_slot = Rc::new(RefCell::new(Some(rx)));
    let hold_guard: Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>> =
        Rc::new(RefCell::new(None));

    app.connect_activate(move |gtk_app| {
        // Hold the application alive across window close/reopen cycles.
        if hold_guard.borrow().is_none() {
            *hold_guard.borrow_mut() = Some(gtk_app.hold());
        }
        if let Some(tx) = ready_slot.borrow_mut().take() {
            let _ = tx.send(Ok(()));
        }

        if let Some(cmd_rx) = rx_slot.borrow_mut().take() {
            let windows: Rc<RefCell<HashMap<u64, LiveGtkWindow>>> =
                Rc::new(RefCell::new(HashMap::new()));
            let app_ref = gtk_app.clone();

            glib::timeout_add_local(Duration::from_millis(25), move || {
                loop {
                    match cmd_rx.try_recv() {
                        Ok(GtkHostMsg::Open {
                            id,
                            config,
                            callbacks,
                            reply,
                        }) => {
                            let res =
                                create_companion_window(&app_ref, &windows, id, config, callbacks);
                            let _ = reply.send(res);
                        }
                        Ok(GtkHostMsg::Reload(id)) => {
                            if let Some(live) = windows.borrow().get(&id)
                                && let Some(ref wv) = live.webview
                            {
                                let _ = wv.reload();
                            }
                        }
                        Ok(GtkHostMsg::Focus(id)) => {
                            if let Some(live) = windows.borrow().get(&id) {
                                live.window.present();
                            }
                        }
                        Ok(GtkHostMsg::LoadUrl(id, url)) => {
                            if let Some(live) = windows.borrow().get(&id)
                                && let Some(ref wv) = live.webview
                            {
                                let _ = wv.load_url(url.expose());
                            }
                        }
                        Ok(GtkHostMsg::Close(id)) => {
                            if let Some(mut live) = windows.borrow_mut().remove(&id) {
                                live.webview.take();
                                live.window.close();
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            for (_, mut live) in windows.borrow_mut().drain() {
                                live.webview.take();
                                live.window.close();
                            }
                            return glib::ControlFlow::Break;
                        }
                    }
                }
                glib::ControlFlow::Continue
            });
        }
    });

    app.run_with_args::<&str>(&[]);
}

fn create_companion_window(
    gtk_app: &gtk::Application,
    windows: &Rc<RefCell<HashMap<u64, LiveGtkWindow>>>,
    id: u64,
    cfg: JupyterWindowConfig,
    cbs: WebviewCallbacks,
) -> Result<(), WebviewError> {
    let window = gtk::ApplicationWindow::new(gtk_app);
    window.set_title(&format!("{} — JupyterLab", cfg.app_title));
    window.set_default_size(1180, 800);

    let header = gtk::HeaderBar::new();
    header.set_show_close_button(true);
    header.set_title(Some(&format!("{} — JupyterLab", cfg.app_title)));
    header.set_subtitle(Some(&cfg.display_url));

    if cfg.supports_desktop {
        let btn = gtk::Button::with_label("Open Desktop");
        let cb = Arc::clone(&cbs.on_toolbar_action);
        btn.connect_clicked(move |_| (cb)(JupyterToolbarAction::OpenDesktop));
        header.pack_start(&btn);
    }

    {
        let btn = gtk::Button::with_label("Reload");
        let wins = Rc::clone(windows);
        btn.connect_clicked(move |_| {
            if let Some(live) = wins.borrow().get(&id)
                && let Some(ref wv) = live.webview
            {
                let _ = wv.reload();
            }
        });
        header.pack_start(&btn);
    }

    {
        let btn = gtk::Button::with_label("Copy URL");
        let cb = Arc::clone(&cbs.on_toolbar_action);
        btn.connect_clicked(move |_| (cb)(JupyterToolbarAction::CopyUrl));
        header.pack_start(&btn);
    }

    {
        let btn = gtk::Button::with_label("Diagnostics");
        let cb = Arc::clone(&cbs.on_toolbar_action);
        btn.connect_clicked(move |_| (cb)(JupyterToolbarAction::Diagnostics));
        header.pack_end(&btn);
    }

    {
        let btn = gtk::Button::with_label("Stop");
        btn.style_context().add_class("destructive-action");
        let cb = Arc::clone(&cbs.on_toolbar_action);
        btn.connect_clicked(move |_| (cb)(JupyterToolbarAction::Stop));
        header.pack_end(&btn);
    }

    window.set_titlebar(Some(&header));

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    window.add(&vbox);

    let wv = build_wry_builder(&cfg, &cbs).and_then(|builder| {
        builder
            .build_gtk(&vbox)
            .map_err(|e| WebviewError::Backend(format!("Wayland WebKitGTK build_gtk failed: {e}")))
    })?;

    window.show_all();

    windows.borrow_mut().insert(
        id,
        LiveGtkWindow {
            window: window.clone(),
            webview: Some(wv),
        },
    );

    let on_closed = Arc::clone(&cbs.on_closed);
    let wins_close = Rc::clone(windows);
    window.connect_delete_event(move |_, _| {
        if let Some(mut live) = wins_close.borrow_mut().remove(&id) {
            live.webview.take();
        }
        (on_closed)();
        glib::Propagation::Proceed
    });

    Ok(())
}
