use std::sync::Arc;

use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, Rect, WebView, WebViewBuilder};

use crate::{
    JupyterWindowConfig, NavigationDecision, WebviewCallbacks, WebviewError, decide_navigation,
    resolve_download_destination, sanitize_external_handoff_url,
};

pub(crate) struct WryWebViewHost {
    webview: WebView,
}

impl WryWebViewHost {
    pub(crate) fn new(webview: WebView) -> Self {
        Self { webview }
    }

    pub(crate) fn load_url(&self, url: &str) -> Result<(), WebviewError> {
        self.webview
            .load_url(url)
            .map_err(|e| WebviewError::Backend(e.to_string()))
    }

    pub(crate) fn reload(&self) -> Result<(), WebviewError> {
        self.webview
            .reload()
            .map_err(|e| WebviewError::Backend(e.to_string()))
    }

    pub(crate) fn set_bounds(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<(), WebviewError> {
        let rect = Rect {
            position: LogicalPosition::new(x, y).into(),
            size: LogicalSize::new(width.max(1.0), height.max(1.0)).into(),
        };
        self.webview
            .set_bounds(rect)
            .map_err(|e| WebviewError::Backend(e.to_string()))
    }
}

/// Builds a `wry::WebViewBuilder` configured with Sciget's strict navigation guard,
/// safe download handler, and optional ephemeral (incognito) storage.
///
/// Key safety invariants:
/// - Never returns `NewWindowResponse::Allow` (avoids X11 `ApplicationWindow` panic in wry and
///   prevents unguarded popup windows on macOS/Windows/Wayland).
/// - In `with_navigation_handler` (which also fires for subframes on WKWebView and WebKitGTK),
///   allows same-origin, `about:blank`/`about:srcdoc`, and same-origin `blob:` URLs; silently
///   denies cross-origin `http(s)` subframe navigations instead of spamming the OS browser.
/// - External links (`target="_blank"` / `window.open`) route through `with_new_window_req_handler`,
///   where `sanitize_external_handoff_url` strips tokens before opening the OS browser.
pub(crate) fn build_wry_builder(
    config: &JupyterWindowConfig,
    callbacks: &WebviewCallbacks,
) -> Result<WebViewBuilder<'static>, WebviewError> {
    let origin = config.session_origin()?;
    let nav_origin = origin.clone();
    let nav_external = Arc::clone(&callbacks.on_open_external);

    let popup_origin = origin;
    let popup_external = Arc::clone(&callbacks.on_open_external);
    let popup_same_origin = Arc::clone(&callbacks.on_same_origin_popup);

    let builder = WebViewBuilder::new()
        .with_url(config.auth_url.expose())
        .with_incognito(config.ephemeral)
        .with_navigation_handler(move |target_url| {
            match decide_navigation(&nav_origin, &target_url) {
                NavigationDecision::AllowInApp => true,
                NavigationDecision::OpenExternalBrowser => {
                    if target_url.starts_with("mailto:")
                        && let Some(safe) = sanitize_external_handoff_url(&nav_origin, &target_url)
                    {
                        (nav_external)(safe);
                    }
                    // Silently deny cross-origin navigations here so embedded notebook iframes
                    // on macOS/Linux do not open unsolicited system browser tabs.
                    false
                }
                NavigationDecision::Block => {
                    log::warn!("Blocked disallowed navigation scheme inside Jupyter webview");
                    false
                }
            }
        })
        .with_new_window_req_handler(move |target_url, _features| {
            match decide_navigation(&popup_origin, &target_url) {
                NavigationDecision::AllowInApp => {
                    // Never return `Allow` (crashes X11 child webviews and spawns unguarded popups).
                    // Route same-origin popup requests back to the existing in-app webview.
                    (popup_same_origin)(target_url);
                    NewWindowResponse::Deny
                }
                NavigationDecision::OpenExternalBrowser => {
                    if let Some(safe) = sanitize_external_handoff_url(&popup_origin, &target_url) {
                        (popup_external)(safe);
                    }
                    NewWindowResponse::Deny
                }
                NavigationDecision::Block => {
                    log::warn!("Blocked disallowed popup scheme inside Jupyter webview");
                    NewWindowResponse::Deny
                }
            }
        })
        .with_download_started_handler(|_url, path| {
            let Some(destination) = resolve_download_destination(path) else {
                return false;
            };
            *path = destination;
            true
        });

    Ok(builder)
}
