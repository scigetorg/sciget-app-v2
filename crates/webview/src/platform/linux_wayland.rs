//! Linux Wayland companion GTK/WebKitGTK window sharing `application_id = "org.sciget.desktop"`.
//!
//! Because GTK opens its own private `wl_display` connection and cannot attach to Rune's
//! winit `wl_subsurface`, Wayland sessions host JupyterLab in a dedicated app-owned GTK
//! window with the exact same `application_id` so GNOME/KDE compositors group it under
//! Sciget's single taskbar/dock icon.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use gtk::gio::ApplicationFlags;
use gtk::glib;
use gtk::prelude::*;
use sciget_core::SecretToken;
use wry::WebViewBuilderExtUnix;

use crate::platform::common::build_wry_builder;
use crate::{APP_ID, JupyterToolbarAction, JupyterWindowConfig, WebviewCallbacks, WebviewError};

enum CompanionCmd {
    Reload,
    Focus,
    LoadUrl(SecretToken),
    Close,
}

#[derive(Debug)]
pub(crate) struct WaylandCompanion {
    tx: mpsc::Sender<CompanionCmd>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl WaylandCompanion {
    pub(crate) fn open(
        config: JupyterWindowConfig,
        callbacks: WebviewCallbacks,
    ) -> Result<Self, WebviewError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CompanionCmd>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), WebviewError>>(1);

        let handle = thread::Builder::new()
            .name("sciget-wayland-jupyter".into())
            .spawn(move || {
                run_gtk_companion(config, callbacks, cmd_rx, init_tx);
            })
            .map_err(|e| {
                WebviewError::Unavailable(format!("failed to spawn Wayland companion thread: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: cmd_tx,
                join: Mutex::new(Some(handle)),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(WebviewError::Unavailable(
                    "Wayland companion window exited before initialization".into(),
                ))
            }
        }
    }

    pub(crate) fn reload(&self) {
        let _ = self.tx.send(CompanionCmd::Reload);
    }

    pub(crate) fn focus(&self) {
        let _ = self.tx.send(CompanionCmd::Focus);
    }

    pub(crate) fn load_url(&self, auth_url: SecretToken) {
        let _ = self.tx.send(CompanionCmd::LoadUrl(auth_url));
    }

    pub(crate) fn close(&self) {
        let _ = self.tx.send(CompanionCmd::Close);
    }
}

impl Drop for WaylandCompanion {
    fn drop(&mut self) {
        self.close();
        if let Ok(mut slot) = self.join.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
    }
}

fn run_gtk_companion(
    config: JupyterWindowConfig,
    callbacks: WebviewCallbacks,
    cmd_rx: mpsc::Receiver<CompanionCmd>,
    init_tx: mpsc::SyncSender<Result<(), WebviewError>>,
) {
    if let Err(err) = gtk::init() {
        let _ = init_tx.send(Err(WebviewError::Unavailable(format!(
            "GTK initialization failed on Wayland: {err}"
        ))));
        return;
    }

    // Set WM_CLASS / Wayland app_id so the compositor groups this window with Sciget.
    gtk::gdk::set_program_class(APP_ID);

    let app = gtk::Application::new(Some(APP_ID), ApplicationFlags::NON_UNIQUE);
    let init_slot = Rc::new(RefCell::new(Some(init_tx)));
    let rx_slot = Rc::new(RefCell::new(Some(cmd_rx)));
    let cfg = Rc::new(config);
    let cbs = Rc::new(callbacks);

    app.connect_activate(move |gtk_app| {
        let window = gtk::ApplicationWindow::new(gtk_app);
        window.set_title(&format!("{} — JupyterLab", cfg.app_title));
        window.set_default_size(1180, 800);

        let header = gtk::HeaderBar::new();
        header.set_show_close_button(true);
        header.set_title(Some(&format!("{} — JupyterLab", cfg.app_title)));
        header.set_subtitle(Some(&cfg.display_url));

        let webview_cell: Rc<RefCell<Option<wry::WebView>>> = Rc::new(RefCell::new(None));

        if cfg.supports_desktop {
            let btn = gtk::Button::with_label("Open Desktop");
            let cb = Arc::clone(&cbs.on_toolbar_action);
            btn.connect_clicked(move |_| (cb)(JupyterToolbarAction::OpenDesktop));
            header.pack_start(&btn);
        }

        {
            let btn = gtk::Button::with_label("Reload");
            let wv_ref = Rc::clone(&webview_cell);
            let cb = Arc::clone(&cbs.on_toolbar_action);
            btn.connect_clicked(move |_| {
                if let Some(ref wv) = *wv_ref.borrow() {
                    let _ = wv.reload();
                }
                (cb)(JupyterToolbarAction::Reload);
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

        let build_res = build_wry_builder(&cfg, &cbs).and_then(|builder| {
            builder.build_gtk(&vbox).map_err(|e| {
                WebviewError::Backend(format!("Wayland WebKitGTK build_gtk failed: {e}"))
            })
        });

        match build_res {
            Ok(wv) => {
                *webview_cell.borrow_mut() = Some(wv);
                window.show_all();
                if let Some(tx) = init_slot.borrow_mut().take() {
                    let _ = tx.send(Ok(()));
                }
            }
            Err(err) => {
                if let Some(tx) = init_slot.borrow_mut().take() {
                    let _ = tx.send(Err(err));
                }
                window.close();
                gtk_app.quit();
                return;
            }
        }

        let on_closed = Arc::clone(&cbs.on_closed);
        let wv_close = Rc::clone(&webview_cell);
        window.connect_delete_event(move |_, _| {
            wv_close.borrow_mut().take();
            (on_closed)();
            glib::Propagation::Proceed
        });

        if let Some(cmd_rx) = rx_slot.borrow_mut().take() {
            let win_poll = window.clone();
            let app_poll = gtk_app.clone();
            let wv_poll = Rc::clone(&webview_cell);
            glib::timeout_add_local(Duration::from_millis(50), move || {
                loop {
                    match cmd_rx.try_recv() {
                        Ok(CompanionCmd::Reload) => {
                            if let Some(ref wv) = *wv_poll.borrow() {
                                let _ = wv.reload();
                            }
                        }
                        Ok(CompanionCmd::Focus) => {
                            win_poll.present();
                        }
                        Ok(CompanionCmd::LoadUrl(url)) => {
                            if let Some(ref wv) = *wv_poll.borrow() {
                                let _ = wv.load_url(url.expose());
                            }
                        }
                        Ok(CompanionCmd::Close) | Err(mpsc::TryRecvError::Disconnected) => {
                            wv_poll.borrow_mut().take();
                            win_poll.close();
                            app_poll.quit();
                            return glib::ControlFlow::Break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                    }
                }
                glib::ControlFlow::Continue
            });
        }
    });

    app.run_with_args::<&str>(&[]);
}
