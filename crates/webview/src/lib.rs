//! Cross-platform in-app JupyterLab window host & navigation policy.
//!
//! Hosting strategy verified against `anomalyco/rune@eb14bfae`:
//! - **macOS (`WKWebView`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Windows (`WebView2`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Linux X11 (`WebKitGTK`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Linux Wayland (`WebKitGTK`)**: Dedicated app-owned GTK/WebKitGTK companion window sharing
//!   `application_id = "org.sciget.desktop"` so Wayland compositors group it under the
//!   same taskbar/dock icon (GTK cannot share winit's `wl_display` for `wl_subsurface`).

pub mod platform;

use std::fmt;
use std::sync::Arc;

use raw_window_handle::HasWindowHandle;
use sciget_core::{JupyterEndpoint, SecretToken};
use thiserror::Error;
use url::Url;

pub const APP_ID: &str = "org.sciget.desktop";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebviewHostingStrategy {
    /// Embedded directly inside a Rune window via `El::native_view` (`NSView` / `HWND` / X11).
    RuneNativeViewWry,
    /// App-owned GTK/WebKitGTK window sharing `org.sciget.desktop` on Linux Wayland.
    LinuxWaylandCompanionWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDecision {
    AllowInApp,
    OpenExternalBrowser,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JupyterToolbarAction {
    OpenDesktop,
    Reload,
    CopyUrl,
    Diagnostics,
    Stop,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WebviewError {
    #[error("invalid Jupyter URL: {0}")]
    InvalidUrl(String),
    #[error("webview backend unavailable: {0}")]
    Unavailable(String),
    #[error("webview runtime error: {0}")]
    Backend(String),
}

/// Configuration for an in-app JupyterLab webview session.
#[derive(Debug, Clone)]
pub struct JupyterWindowConfig {
    pub app_title: String,
    /// Token-stripped URL safe for window chrome, copy-to-clipboard, and diagnostics.
    pub display_url: String,
    /// Full authenticated loopback/remote URL (kept redacted in logs & Debug).
    pub auth_url: SecretToken,
    /// Use an ephemeral (incognito) webview data store (e.g. isolated remote sessions).
    pub ephemeral: bool,
    /// Whether the active backend supports opening an integrated desktop window.
    pub supports_desktop: bool,
}

impl JupyterWindowConfig {
    pub fn from_endpoint(
        app_title: impl Into<String>,
        endpoint: &JupyterEndpoint,
        ephemeral: bool,
        supports_desktop: bool,
    ) -> Result<Self, WebviewError> {
        let parsed = Url::parse(endpoint.auth_url.expose())
            .map_err(|e| WebviewError::InvalidUrl(e.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(WebviewError::InvalidUrl(
                "only http(s) Jupyter URLs are supported".into(),
            ));
        }
        let display_url = strip_url_for_display(&endpoint.base_url)
            .or_else(|_| strip_url_for_display(endpoint.auth_url.expose()))?;
        Ok(Self {
            app_title: app_title.into(),
            display_url,
            auth_url: endpoint.auth_url.clone(),
            ephemeral,
            supports_desktop,
        })
    }

    /// Parsed origin URL used to enforce `decide_navigation`.
    pub fn session_origin(&self) -> Result<Url, WebviewError> {
        Url::parse(self.auth_url.expose()).map_err(|e| WebviewError::InvalidUrl(e.to_string()))
    }
}

/// Callbacks delivered by a live webview host back into the Rune application.
#[derive(Clone)]
pub struct WebviewCallbacks {
    /// Invoked when a link should open in the user's system browser.
    pub on_open_external: Arc<dyn Fn(String) + Send + Sync>,
    /// Invoked when a companion window's toolbar button is pressed.
    pub on_toolbar_action: Arc<dyn Fn(JupyterToolbarAction) + Send + Sync>,
    /// Invoked when a companion window is closed by the user.
    pub on_closed: Arc<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for WebviewCallbacks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebviewCallbacks").finish_non_exhaustive()
    }
}

impl Default for WebviewCallbacks {
    fn default() -> Self {
        Self {
            on_open_external: Arc::new(|_| {}),
            on_toolbar_action: Arc::new(|_| {}),
            on_closed: Arc::new(|| {}),
        }
    }
}

/// Embedded `wry::WebView` attached to a Rune `El::native_view` host container
/// (macOS `WKWebView`, Windows `WebView2`, Linux X11 `WebKitGTK`).
pub struct EmbeddedWebview {
    inner: platform::PlatformEmbeddedWebview,
    display_url: String,
}

impl fmt::Debug for EmbeddedWebview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedWebview")
            .field("display_url", &self.display_url)
            .finish_non_exhaustive()
    }
}

impl EmbeddedWebview {
    /// Attaches a `wry` webview as a child of `parent` (`rune::NativeView`).
    pub fn attach<W: HasWindowHandle>(
        parent: &W,
        config: &JupyterWindowConfig,
        callbacks: WebviewCallbacks,
    ) -> Result<Self, WebviewError> {
        let inner = platform::attach_embedded(parent, config, callbacks)?;
        Ok(Self {
            inner,
            display_url: config.display_url.clone(),
        })
    }

    pub fn display_url(&self) -> &str {
        &self.display_url
    }

    pub fn load_url(&self, auth_url: &SecretToken) -> Result<(), WebviewError> {
        self.inner.load_url(auth_url.expose())
    }

    pub fn reload(&self) -> Result<(), WebviewError> {
        self.inner.reload()
    }

    pub fn set_bounds(&self, x: f64, y: f64, width: f64, height: f64) -> Result<(), WebviewError> {
        self.inner.set_bounds(x, y, width, height)
    }

    /// Pumps non-blocking platform webview events when required (Linux X11 GTK loop).
    pub fn pump_events() {
        platform::pump_embedded_events();
    }
}

/// Handle to a dedicated Linux Wayland GTK/WebKitGTK companion window sharing `APP_ID`.
pub struct WaylandCompanionWindow {
    inner: platform::PlatformWaylandCompanion,
}

impl fmt::Debug for WaylandCompanionWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaylandCompanionWindow")
            .finish_non_exhaustive()
    }
}

impl WaylandCompanionWindow {
    pub fn open(
        config: JupyterWindowConfig,
        callbacks: WebviewCallbacks,
    ) -> Result<Self, WebviewError> {
        let inner = platform::open_wayland_companion(config, callbacks)?;
        Ok(Self { inner })
    }

    pub fn reload(&self) {
        self.inner.reload();
    }

    pub fn focus(&self) {
        self.inner.focus();
    }

    pub fn load_url(&self, auth_url: SecretToken) {
        self.inner.load_url(auth_url);
    }

    pub fn close(&self) {
        self.inner.close();
    }
}

/// Selects the appropriate in-app Jupyter window hosting strategy for the current session.
pub fn select_hosting_strategy(is_linux: bool, is_wayland: bool) -> WebviewHostingStrategy {
    if is_linux && is_wayland {
        WebviewHostingStrategy::LinuxWaylandCompanionWindow
    } else {
        WebviewHostingStrategy::RuneNativeViewWry
    }
}

/// Detects the hosting strategy from compile-time target OS and runtime session environment.
pub fn detect_hosting_strategy() -> WebviewHostingStrategy {
    let is_linux = cfg!(target_os = "linux");
    let is_wayland = is_linux && is_wayland_env();
    select_hosting_strategy(is_linux, is_wayland)
}

fn is_wayland_env() -> bool {
    let xdg_type = std::env::var("XDG_SESSION_TYPE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if xdg_type == "x11" {
        return false;
    }
    let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    has_wayland_display || xdg_type == "wayland"
}

/// Enforces `sciget-app`'s navigation guard inside the in-app Jupyter window:
/// - Same origin (scheme + host + port) stays in-app.
/// - External `http`/`https`/`mailto` links hand off to the OS browser.
/// - All other schemes (`file:`, `javascript:`, `data:`) are blocked.
pub fn decide_navigation(session_origin: &Url, target_url: &str) -> NavigationDecision {
    let Ok(target) = Url::parse(target_url) else {
        return NavigationDecision::Block;
    };
    if target.origin() == session_origin.origin() && matches!(target.scheme(), "http" | "https") {
        return NavigationDecision::AllowInApp;
    }
    match target.scheme() {
        "http" | "https" | "mailto" => NavigationDecision::OpenExternalBrowser,
        _ => NavigationDecision::Block,
    }
}

/// Strips query parameters, fragments, and credentials (including `?token=...`) so a URL can
/// safely be shown in window chrome, copied to the clipboard, or placed in diagnostics.
pub fn strip_url_for_display(raw: &str) -> Result<String, WebviewError> {
    let mut parsed = Url::parse(raw).map_err(|e| WebviewError::InvalidUrl(e.to_string()))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(WebviewError::InvalidUrl(
            "only http(s) URLs are allowed".into(),
        ));
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Ok(parsed.into())
}

/// Strips query parameters and fragments (including `?token=...`) before persisting a remote URL.
pub fn sanitize_url_for_recents(raw: &str) -> Result<String, WebviewError> {
    let parsed = Url::parse(raw).map_err(|e| WebviewError::InvalidUrl(e.to_string()))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(WebviewError::InvalidUrl(
            "only http(s) URLs are allowed".into(),
        ));
    }
    if parsed.scheme() == "http"
        && parsed.host_str() != Some("127.0.0.1")
        && parsed.host_str() != Some("localhost")
    {
        return Err(WebviewError::InvalidUrl(
            "plain http is allowed for loopback only".into(),
        ));
    }
    strip_url_for_display(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_guard_keeps_same_origin_and_hands_off_external() {
        let origin = Url::parse("http://127.0.0.1:18888/lab").unwrap();
        assert_eq!(
            decide_navigation(&origin, "http://127.0.0.1:18888/lab/tree/demo.ipynb"),
            NavigationDecision::AllowInApp
        );
        assert_eq!(
            decide_navigation(&origin, "https://sciget.org/docs"),
            NavigationDecision::OpenExternalBrowser
        );
        assert_eq!(
            decide_navigation(&origin, "mailto:support@neurodesk.org"),
            NavigationDecision::OpenExternalBrowser
        );
        assert_eq!(
            decide_navigation(&origin, "file:///etc/passwd"),
            NavigationDecision::Block
        );
        assert_eq!(
            decide_navigation(&origin, "javascript:alert(1)"),
            NavigationDecision::Block
        );
        assert_eq!(
            decide_navigation(&origin, "data:text/html,<h1>hi</h1>"),
            NavigationDecision::Block
        );
        assert_eq!(
            decide_navigation(&origin, "not a valid url"),
            NavigationDecision::Block
        );
    }

    #[test]
    fn recents_sanitizer_strips_tokens_and_rejects_remote_http() {
        assert_eq!(
            sanitize_url_for_recents("https://play.neurodesk.org/lab?token=secret#frag").unwrap(),
            "https://play.neurodesk.org/lab"
        );
        assert!(sanitize_url_for_recents("http://evil.example.com/lab").is_err());
        assert_eq!(
            sanitize_url_for_recents("http://127.0.0.1:18888/lab?token=abc").unwrap(),
            "http://127.0.0.1:18888/lab"
        );
    }

    #[test]
    fn config_from_endpoint_strips_tokens_and_redacts_debug() {
        let ep = JupyterEndpoint {
            base_url: "http://127.0.0.1:18888/lab?token=leaked#hash".into(),
            auth_url: SecretToken::new("http://127.0.0.1:18888/lab?token=supersecret").unwrap(),
            token: SecretToken::new("supersecret").unwrap(),
        };
        let cfg = JupyterWindowConfig::from_endpoint("neurodesk", &ep, false, true).unwrap();
        assert_eq!(cfg.display_url, "http://127.0.0.1:18888/lab");
        assert!(!cfg.display_url.contains("supersecret"));
        assert!(!cfg.display_url.contains("leaked"));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("supersecret"));
    }

    #[test]
    fn wayland_uses_companion_window_and_other_platforms_use_native_view() {
        assert_eq!(
            select_hosting_strategy(true, true),
            WebviewHostingStrategy::LinuxWaylandCompanionWindow
        );
        assert_eq!(
            select_hosting_strategy(true, false),
            WebviewHostingStrategy::RuneNativeViewWry
        );
        assert_eq!(
            select_hosting_strategy(false, false),
            WebviewHostingStrategy::RuneNativeViewWry
        );
    }
}
