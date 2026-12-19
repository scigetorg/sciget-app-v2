//! UI-thread coordinator for the in-app JupyterLab window.
//!
//! - On macOS (`WKWebView`), Windows (`WebView2`), and Linux X11 (`WebKitGTK`),
//!   opens a secondary Rune `SharedWindowSpec` containing a thin Rune toolbar and
//!   `El::native_view(&NativeView)` into which `sciget_webview::EmbeddedWebview`
//!   attaches lazily once `NativeView::in_window()` becomes `true`.
//! - On Linux Wayland, opens a dedicated app-owned GTK/WebKitGTK companion window
//!   sharing `application_id = "org.sciget.desktop"` (`WaylandCompanionWindow`)
//!   on a single process-long GTK thread.
//! - In headless mode (`rune::is_headless()` or unit tests without an `AppHandle`),
//!   keeps state and `NativeView` layout clean without touching any OS display server.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use rune::{AppHandle, Key, KeyEvent, NativeView, SharedWindowSpec, Tx, WindowHandle};
use sciget_core::{Event, JupyterEndpoint};
use sciget_webview::{
    EmbeddedWebview, JupyterToolbarAction, JupyterWindowConfig, WaylandCompanionWindow,
    WebviewCallbacks, WebviewHostingStrategy, detect_hosting_strategy, origins_equivalent,
};

use crate::state::{AppState, Overlay};
use crate::view::jupyter_window_view;

pub const JUPYTER_WINDOW_KEY: &str = "jupyter";
const POLL_WAKE_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Clone)]
pub struct JupyterHost {
    inner: Rc<RefCell<JupyterHostInner>>,
}

struct JupyterHostInner {
    strategy: WebviewHostingStrategy,
    generation: u64,
    is_remote: bool,
    config: Option<JupyterWindowConfig>,
    native_view: Option<NativeView>,
    rune_window: Option<WindowHandle>,
    embedded: Option<EmbeddedWebview>,
    wayland_companion: Option<WaylandCompanionWindow>,
    last_bounds: Option<(f64, f64)>,
    last_error: Option<String>,
}

impl fmt::Debug for JupyterHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.borrow();
        f.debug_struct("JupyterHost")
            .field("strategy", &inner.strategy)
            .field("generation", &inner.generation)
            .field("is_remote", &inner.is_remote)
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
                generation: 0,
                is_remote: false,
                config: None,
                native_view: None,
                rune_window: None,
                embedded: None,
                wayland_companion: None,
                last_bounds: None,
                last_error: None,
            })),
        }
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.inner.borrow().config.is_some()
    }

    pub fn is_remote(&self) -> bool {
        self.inner.borrow().is_remote
    }

    pub fn is_embedded_attached(&self) -> bool {
        self.inner.borrow().embedded.is_some()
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
    pub fn seed_for_scene(
        &self,
        app_title: &str,
        endpoint: &JupyterEndpoint,
        supports_desktop: bool,
    ) {
        if let Ok(cfg) =
            JupyterWindowConfig::from_endpoint(app_title, endpoint, false, supports_desktop)
        {
            let mut inner = self.inner.borrow_mut();
            inner.is_remote = false;
            inner.config = Some(cfg);
            if inner.native_view.is_none() {
                inner.native_view = Some(NativeView::new());
            }
            inner.last_error = None;
        }
    }

    /// Opens or focuses the in-app Jupyter window for `endpoint`.
    ///
    /// - If the window is already open for the **same origin and session mode**, focuses it
    ///   without reloading (preserving open notebooks).
    /// - If the **origin or ephemeral mode changed**, tears down the previous webview and builds
    ///   a fresh one so the navigation guard's captured origin always matches and tokens can
    ///   never leak to the system browser.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &self,
        app_title: &str,
        endpoint: &JupyterEndpoint,
        ephemeral: bool,
        supports_desktop: bool,
        is_remote: bool,
        app_handle: Option<AppHandle<AppState>>,
        tx: &mut Tx,
    ) {
        let config = match JupyterWindowConfig::from_endpoint(
            app_title,
            endpoint,
            ephemeral,
            supports_desktop && !is_remote,
        ) {
            Ok(c) => c,
            Err(err) => {
                self.inner.borrow_mut().last_error = Some(err.to_string());
                return;
            }
        };

        let same_origin_and_mode = {
            let inner = self.inner.borrow();
            match (&inner.config, config.session_origin().ok()) {
                (Some(prev), Some(new_origin)) => {
                    prev.session_origin()
                        .ok()
                        .is_some_and(|old_origin| origins_equivalent(&old_origin, &new_origin))
                        && prev.ephemeral == config.ephemeral
                        && inner.is_remote == is_remote
                }
                _ => false,
            }
        };

        // If switching origins or ephemeral/remote mode, tear down the old webview cleanly first.
        if !same_origin_and_mode && self.inner.borrow().config.is_some() {
            self.close();
        }

        let mut inner = self.inner.borrow_mut();
        inner.last_error = None;
        inner.is_remote = is_remote;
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
                if same_origin_and_mode && let Some(ref companion) = inner.wayland_companion {
                    companion.focus();
                    return;
                }
                inner.wayland_companion.take();
                inner.generation = inner.generation.wrapping_add(1);
                let window_gen = inner.generation;
                let callbacks = make_callbacks(app_handle, window_gen);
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
                let already_open = inner
                    .rune_window
                    .as_ref()
                    .is_some_and(|w| !w.is_closed());
                if same_origin_and_mode && already_open {
                    if let Some(ref wh) = inner.rune_window {
                        wh.show();
                        wh.focus();
                    }
                    return;
                }

                // Fresh webview container & generation so late close callbacks from an earlier
                // window can never wipe this window's state.
                inner.embedded = None;
                inner.last_bounds = None;
                inner.native_view = Some(NativeView::new());
                inner.generation = inner.generation.wrapping_add(1);
                let title = format!("{} — JupyterLab", config.app_title);
                let spec = SharedWindowSpec::new(
                    JUPYTER_WINDOW_KEY,
                    title,
                    (1180.0, 800.0),
                    jupyter_window_view,
                )
                .min_size((760.0, 520.0))
                .poll(jupyter_window_poll)
                .on_key_capture(on_jupyter_key_capture)
                .on_close(on_jupyter_window_close);

                let wh = tx.open_shared_window(spec);
                inner.rune_window = Some(wh);
                tx.wake_after(POLL_WAKE_INTERVAL);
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
        let window_gen = inner.generation;
        let callbacks = make_callbacks(app_handle, window_gen);
        match EmbeddedWebview::attach(&nv, &cfg, callbacks) {
            Ok(wv) => {
                if let Some((w, h)) = inner.last_bounds {
                    let _ = wv.set_bounds(0.0, 0.0, w, h);
                }
                nv.set_occupied(true);
                inner.embedded = Some(wv);
            }
            Err(err) => {
                log::error!("Failed to attach embedded Jupyter webview: {err}");
                inner.last_error = Some(err.to_string());
            }
        }
    }

    /// Synchronizes child webview bounds when Rune lays out or resizes `jupyter-native-view`.
    pub fn sync_bounds(&self, width: f32, height: f32) {
        let w = f64::from(width).max(1.0);
        let h = f64::from(height).max(1.0);
        let mut inner = self.inner.borrow_mut();
        if inner.last_bounds == Some((w, h)) {
            return;
        }
        inner.last_bounds = Some((w, h));
        if let Some(ref wv) = inner.embedded {
            let _ = wv.set_bounds(0.0, 0.0, w, h);
        }
    }

    /// Loads a same-origin URL inside the existing guarded webview (used when a page requests
    /// `window.open` / `target="_blank"` to the same origin).
    pub fn navigate_same_origin(&self, target_url: &str) {
        let inner = self.inner.borrow();
        if let Some(ref wv) = inner.embedded {
            let _ = wv.load_same_origin_url(target_url);
        } else if let Some(ref companion) = inner.wayland_companion
            && let Ok(tok) = sciget_core::SecretToken::new(target_url)
        {
            companion.load_url(tok);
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

    /// Closes the Jupyter window only if it belongs to a managed local session (not an
    /// unrelated Remote Jupyter connection).
    pub fn close_managed(&self) {
        if !self.inner.borrow().is_remote {
            self.close();
        }
    }

    /// Tears down the embedded webview, closes any Rune secondary window, and closes any
    /// Wayland companion window cleanly.
    pub fn close(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.generation = inner.generation.wrapping_add(1);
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
        inner.is_remote = false;
        inner.last_bounds = None;
        inner.last_error = None;
    }

    /// Called by Rune when a secondary Jupyter window closes. Ignores stale close events
    /// belonging to a superseded window generation so a newer window is never wiped.
    pub fn on_rune_window_closed(&self) -> bool {
        let mut inner = self.inner.borrow_mut();
        // If a newer window handle is still open, this callback is a late close from an
        // earlier programmatically closed window — ignore it.
        if inner
            .rune_window
            .as_ref()
            .is_some_and(|wh| !wh.is_closed())
        {
            return false;
        }
        let was_managed = !inner.is_remote;
        inner.embedded.take();
        if let Some(ref nv) = inner.native_view {
            nv.set_occupied(false);
        }
        inner.rune_window = None;
        inner.config = None;
        inner.is_remote = false;
        inner.last_bounds = None;
        was_managed
    }

    /// Called when a Wayland companion window with generation `window_gen` is closed by the user.
    pub fn on_wayland_closed(&self, window_gen: u64) -> bool {
        let mut inner = self.inner.borrow_mut();
        if inner.generation != window_gen {
            return false;
        }
        let was_managed = !inner.is_remote;
        inner.wayland_companion = None;
        inner.config = None;
        inner.is_remote = false;
        was_managed
    }
}

fn jupyter_window_poll(state: &mut AppState, _t: f64, tx: &mut Tx) -> bool {
    state.jupyter_host.poll_attached(state.app_handle.clone());
    let needs_attach =
        state.jupyter_host.display_url().is_some() && !state.jupyter_host.is_embedded_attached() && state.jupyter_host.last_error().is_none();
    // Re-arm poll while waiting for lazy NativeView attachment on every platform, and
    // continuously on Linux X11 so WebKitGTK's GDK event queue stays responsive.
    if needs_attach
        || (cfg!(target_os = "linux")
            && state.jupyter_host.strategy() == WebviewHostingStrategy::RuneNativeViewWry
            && state.jupyter_host.is_embedded_attached())
    {
        tx.wake_after(POLL_WAKE_INTERVAL);
    }
    false
}

/// Protects against accidental `Cmd+W` / `Ctrl+W` closing the in-app JupyterLab window while
/// notebooks are open; the OS close button still closes the window cleanly without stopping the VM.
fn on_jupyter_key_capture(state: &mut AppState, key: &KeyEvent, _tx: &mut Tx) -> bool {
    if key.mods.cmd
        && !key.mods.alt
        && matches!(&key.key, Key::Text(s) if s.eq_ignore_ascii_case("w"))
    {
        state.status_notice = Some(
            "Cmd/Ctrl+W ignored in JupyterLab window — use the window close button to hide".into(),
        );
        return true;
    }
    false
}

fn on_jupyter_window_close(state: &mut AppState, tx: &mut Tx) {
    if state.jupyter_host.on_rune_window_closed() {
        state.dispatch_with_tx(Event::JupyterWindowClosed, tx);
    }
}

fn make_callbacks(app_handle: Option<AppHandle<AppState>>, generation: u64) -> WebviewCallbacks {
    let Some(handle) = app_handle else {
        return WebviewCallbacks::default();
    };
    let h_ext = handle.clone();
    let h_popup = handle.clone();
    let h_act = handle.clone();
    let h_close = handle;
    WebviewCallbacks {
        on_open_external: Arc::new(move |url| {
            // Defense-in-depth: never pass a URL containing a raw token query parameter.
            if url.contains("token=") {
                log::warn!("Refused external browser handoff containing token parameter");
                return;
            }
            h_ext.update(move |_s, tx| {
                let _ = tx.open_url(&url);
            });
        }),
        on_same_origin_popup: Arc::new(move |url| {
            h_popup.update(move |s, _tx| {
                s.jupyter_host.navigate_same_origin(&url);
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
                if s.jupyter_host.on_wayland_closed(generation) {
                    s.dispatch_with_tx(Event::JupyterWindowClosed, tx);
                }
            });
        }),
    }
}
