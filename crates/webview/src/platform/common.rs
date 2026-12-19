use std::sync::Arc;

use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, Rect, WebView, WebViewBuilder};

use crate::{
    JupyterWindowConfig, NavigationDecision, WebviewCallbacks, WebviewError, decide_navigation,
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
/// external-browser handoff, and optional ephemeral (incognito) storage.
pub(crate) fn build_wry_builder(
    config: &JupyterWindowConfig,
    callbacks: &WebviewCallbacks,
) -> Result<WebViewBuilder<'static>, WebviewError> {
    let origin = config.session_origin()?;
    let nav_origin = origin.clone();
    let nav_external = Arc::clone(&callbacks.on_open_external);

    let popup_origin = origin;
    let popup_external = Arc::clone(&callbacks.on_open_external);

    let builder = WebViewBuilder::new()
        .with_url(config.auth_url.expose())
        .with_incognito(config.ephemeral)
        .with_navigation_handler(move |target_url| {
            match decide_navigation(&nav_origin, &target_url) {
                NavigationDecision::AllowInApp => true,
                NavigationDecision::OpenExternalBrowser => {
                    (nav_external)(target_url);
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
                NavigationDecision::AllowInApp => NewWindowResponse::Allow,
                NavigationDecision::OpenExternalBrowser => {
                    (popup_external)(target_url);
                    NewWindowResponse::Deny
                }
                NavigationDecision::Block => {
                    log::warn!("Blocked disallowed popup scheme inside Jupyter webview");
                    NewWindowResponse::Deny
                }
            }
        });

    Ok(builder)
}
