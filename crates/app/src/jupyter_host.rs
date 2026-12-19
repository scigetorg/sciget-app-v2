//! UI-thread coordinator for the in-app JupyterLab window.
//!
//! - On macOS (`WKWebView`), Windows (`WebView2`), and Linux X11 (`WebKitGTK`),
//!   opens a secondary Rune `SharedWindowSpec` containing a thin Rune toolbar and
//!   `El::native_view(&NativeView)` into which `sciget_webview::EmbeddedWebview`
//!   attaches lazily once `NativeView::in_window()` becomes `true`.
//! - On Linux Wayland, opens a dedicated app-owned GTK/WebKitGTK companion window
//!   sharing `application_id = "org.sciget.desktop"` (`WaylandCompanionWindow`).
//! - In headless mode (`rune::is_headless()` or unit tests without an `AppHandle`),
//!   keeps state and `NativeView` layout clean without touching any OS display server.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use rune::{AppHandle, NativeView, SharedWindowSpec, Tx, WindowHandle};
use sciget_core::{Event, JupyterEndpoint};
use sciget_webview::{
    EmbeddedWebview, JupyterToolbarAction, JupyterWindowConfig, WaylandCompanionWindow,
    WebviewCallbacks, WebviewHostingStrategy, detect_hosting_strategy,
};

use crate::state::{AppState, Overlay};
use crate::view::jupyter_window_view;

pub const JUPYTER_WINDOW_KEY: &str = "jupyter";

#[derive(Clone)]
pub struct JupyterHost {
    inner: Rc<RefCell<JupyterHostInner>>,
}

struct JupyterHostInner {
    strategy: WebviewHostingStrategy,
    config: Option<JupyterWindowConfig>,
    native_view: Option<NativeView>,
    rune_window: Option<WindowHandle>,
    embedded: Option<EmbeddedWebview>,
    wayland_companion: Option<WaylandCompanionWindow>,
    last_error: Option<String>,
}

impl fmt::Debug for JupyterHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.borrow();
        f.debug_struct("JupyterHost")
            .field("strategy", &inner.strategy)
            .field("open", &inner.config.is_some())
            .field(
                "display_url",
                &inner.config.as_ref().map(|c| c.display_url.as_str()),
            )
            .field("embedded_attached", &inner.embedded.is_some())
            .field("wayland_companion", &inner.wayland_companion.is_some())
            .field("last_error", &inner.last_error)
            .finish()
    }
}

impl Default for JupyterHost {
    fn default() -> Self {
        Self::new(detect_hosting_strategy())
    }
}

impl JupyterHost {
    pub fn new(strategy: WebviewHostingStrategy) -> Self {
        Self {
            inner: Rc::new(RefCell::new(JupyterHostInner {
                strategy,
                config: None,
                native_view: None,
                rune_window: None,
                embedded: None,
                wayland_companion: None,
                last_error: None,
            })),
        }
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.inner.borrow().config.is_some()
    }

    pub fn display_url(&self) -> Option<String> {
        self.inner
            .borrow()
            .config
            .as_ref()
            .map(|c| c.display_url.clone())
    }

    pub fn app_title(&self) -> Option<String> {
        self.inner
            .borrow()
            .config
            .as_ref()
            .map(|c| c.app_title.clone())
    }

    pub fn native_view(&self) -> Option<NativeView> {
        self.inner.borrow().native_view.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.borrow().last_error.clone()
    }

    pub fn strategy(&self) -> WebviewHostingStrategy {
        self.inner.borrow().strategy
    }

    /// Seeds state for headless scenes/tests without opening an OS window or webview.
    pub fn seed_for_scene(&self, app_title: &str, endpoint: &JupyterEndpoint, supports_desktop: bool) {
        if let Ok(cfg) = JupyterWindowConfig::from_endpoint(app_title, endpoint, false, supports_desktop) {
            let mut inner = self.inner.borrow_mut();
            inner.config = Some(cfg);
            if inner.native_view.is_none() {
                inner.native_view = Some(NativeView::new());
            }
            inner.last_error = None;
        }
    }

    /// Opens or focuses the in-app Jupyter window for `endpoint`.
    pub fn open(
        &self,
        app_title: &str,
        endpoint: &JupyterEndpoint,
        ephemeral: bool,
        supports_desktop: bool,
        app_handle: Option<AppHandle<AppState>>,
        tx: &mut Tx,
    ) {
        let config = match JupyterWindowConfig::from_endpoint(
            app_title,
            endpoint,
            ephemeral,
            supports_desktop,
        ) {
            Ok(c) => c,
            Err(err) => {
                self.inner.borrow_mut().last_error = Some(err.to_string());
                return;
            }
        };

        let mut inner = self.inner.borrow_mut();
        inner.last_error = None;
        inner.config = Some(config.clone());

        // In headless mode or unit tests without an OS event loop, never touch a display.
        if rune::is_headless() || app_handle.is_none() {
            if inner.native_view.is_none() {
                inner.native_view = Some(NativeView::new());
            }
            return;
        }

        match inner.strategy {
            WebviewHostingStrategy::LinuxWaylandCompanionWindow => {
                if let Some(ref companion) = inner.wayland_companion {
                    companion.load_url(config.auth_url.clone());
                    companion.focus();
                    return;
                }
                let callbacks = make_callbacks(app_handle);
                match WaylandCompanionWindow::open(config, callbacks) {
                    Ok(win) => {
                        inner.wayland_companion = Some(win);
                    }
                    Err(err) => {
                        log::error!("Failed to open Wayland Jupyter companion window: {err}");
                        inner.last_error = Some(err.to_string());
                    }
                }
            }
            WebviewHostingStrategy::RuneNativeViewWry => {
                if inner.native_view.is_none() {
                    inner.native_view = Some(NativeView::new());
                }
                let already_open = inner
                    .rune_window
                    .as_ref()
                    .is_some_and(|w| !w.is_closed());
                if already_open {
                    if let Some(ref wv) = inner.embedded {
                        let _ = wv.load_url(&config.auth_url);
                    }
                    if let Some(ref wh) = inner.rune_window {
                        wh.show();
                        wh.focus();
                    }
                    return;
                }

                // Fresh shared window: clear any stale embedded webview before re-attaching.
                inner.embedded = None;
                let title = format!("{} — JupyterLab", config.app_title);
                let spec = SharedWindowSpec::new(
                    JUPYTER_WINDOW_KEY,
                    title,
                    (1180.0, 800.0),
                    jupyter_window_view,
                )
                .min_size((760.0, 520.0))
                .poll(jupyter_window_poll)
                .on_close(on_jupyter_window_close);

                let wh = tx.open_shared_window(spec);
                inner.rune_window = Some(wh);
            }
        }
    }

    /// Lazily attaches `EmbeddedWebview` once Rune's `NativeView` container is live in the
    /// OS window, and pumps non-blocking platform webview events (Linux X11 GTK).
    pub fn poll_attached(&self, app_handle: Option<AppHandle<AppState>>) {
        if rune::is_headless() {
            return;
        }
        EmbeddedWebview::pump_events();

        let mut inner = self.inner.borrow_mut();
        if inner.strategy != WebviewHostingStrategy::RuneNativeViewWry {
            return;
        }
        if inner.embedded.is_some() || inner.last_error.is_some() {
            return;
        }
        let (Some(nv), Some(cfg)) = (inner.native_view.clone(), inner.config.clone()) else {
            return;
        };
        if !nv.in_window() {
            return;
        }
        let callbacks = make_callbacks(app_handle);
        match EmbeddedWebview::attach(&nv, &cfg, callbacks) {
            Ok(wv) => {
                nv.set_occupied(true);
                inner.embedded = Some(wv);
            }
            Err(err) => {
                log::error!("Failed to attach embedded Jupyter webview: {err}");
                inner.last_error = Some(err.to_string());
            }
        }
    }

    pub fn reload(&self) {
        let inner = self.inner.borrow();
        if let Some(ref wv) = inner.embedded {
            let _ = wv.reload();
        }
        if let Some(ref companion) = inner.wayland_companion {
            companion.reload();
        }
    }

    /// Tears down the embedded webview, closes any Rune secondary window, and closes any
    /// Wayland companion window cleanly.
    pub fn close(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.embedded.take();
        if let Some(ref nv) = inner.native_view {
            nv.set_occupied(false);
        }
        if let Some(wh) = inner.rune_window.take() {
            wh.close();
        }
        if let Some(companion) = inner.wayland_companion.take() {
            companion.close();
        }
        inner.config = None;
        inner.last_error = None;
    }

    /// Called by Rune when the user closes the secondary Jupyter window manually.
    pub fn on_window_closed_by_user(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.embedded.take();
        if let Some(ref nv) = inner.native_view {
            nv.set_occupied(false);
        }
        inner.rune_window = None;
        inner.wayland_companion = None;
        inner.config = None;
    }
}

fn jupyter_window_poll(state: &mut AppState, _t: f64, _tx: &mut Tx) -> bool {
    state.jupyter_host.poll_attached(state.app_handle.clone());
    false
}

fn on_jupyter_window_close(state: &mut AppState, tx: &mut Tx) {
    state.jupyter_host.on_window_closed_by_user();
    state.dispatch_with_tx(Event::JupyterWindowClosed, tx);
}

fn make_callbacks(app_handle: Option<AppHandle<AppState>>) -> WebviewCallbacks {
    let Some(handle) = app_handle else {
        return WebviewCallbacks::default();
    };
    let h_ext = handle.clone();
    let h_act = handle.clone();
    let h_close = handle;
    WebviewCallbacks {
        on_open_external: Arc::new(move |url| {
            h_ext.update(move |_s, tx| {
                let _ = tx.open_url(&url);
            });
        }),
        on_toolbar_action: Arc::new(move |action| {
            h_act.update(move |s, tx| match action {
                JupyterToolbarAction::OpenDesktop => {
                    s.dispatch_with_tx(Event::OpenDesktopRequested, tx);
                }
                JupyterToolbarAction::Reload => {
                    s.jupyter_host.reload();
                }
                JupyterToolbarAction::CopyUrl => {
                    if let Some(url) = s.sanitized_jupyter_url() {
                        tx.copy(url);
                        s.status_notice = Some("Copied JupyterLab URL (without token)".into());
                    }
                }
                JupyterToolbarAction::Diagnostics => {
                    s.diagnostics_open = true;
                    tx.focus_window("main");
                }
                JupyterToolbarAction::Stop => {
                    s.overlay = Overlay::ConfirmStop;
                    tx.focus_window("main");
                }
            });
        }),
        on_closed: Arc::new(move || {
            h_close.update(move |s, tx| {
                s.jupyter_host.on_window_closed_by_user();
                s.dispatch_with_tx(Event::JupyterWindowClosed, tx);
            });
        }),
    }
}
