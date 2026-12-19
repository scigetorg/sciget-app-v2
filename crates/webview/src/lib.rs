//! Cross-platform in-app JupyterLab window host & navigation policy.
//!
//! Hosting strategy verified against `anomalyco/rune@eb14bfae`:
//! - **macOS (`WKWebView`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Windows (`WebView2`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Linux X11 (`WebKitGTK`)**: Rune `App::shared_window` + `El::native_view` + `wry::build_as_child`.
//! - **Linux Wayland (`WebKitGTK`)**: Dedicated app-owned GTK/WebKitGTK window sharing
//!   `application_id = "org.sciget.desktop"` so Wayland compositors group it under the
//!   same taskbar/dock icon (GTK cannot share winit's `wl_display` for `wl_subsurface`).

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

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WebviewError {
    #[error("invalid Jupyter URL: {0}")]
    InvalidUrl(String),
    #[error("webview backend unavailable: {0}")]
    Unavailable(String),
}

/// Selects the appropriate in-app Jupyter window hosting strategy for the current session.
pub fn select_hosting_strategy(is_linux: bool, is_wayland: bool) -> WebviewHostingStrategy {
    if is_linux && is_wayland {
        WebviewHostingStrategy::LinuxWaylandCompanionWindow
    } else {
        WebviewHostingStrategy::RuneNativeViewWry
    }
}

/// Enforces `sciget-app`'s navigation guard inside the in-app Jupyter window:
/// - Same origin (scheme + host + port) stays in-app.
/// - External `http`/`https`/`mailto` links hand off to the OS browser.
/// - All other schemes (`file:`, `javascript:`, `data:`) are blocked.
pub fn decide_navigation(session_origin: &Url, target_url: &str) -> NavigationDecision {
    let Ok(target) = Url::parse(target_url) else {
        return NavigationDecision::Block;
    };
    if target.origin() == session_origin.origin()
        && matches!(target.scheme(), "http" | "https")
    {
        return NavigationDecision::AllowInApp;
    }
    match target.scheme() {
        "http" | "https" | "mailto" => NavigationDecision::OpenExternalBrowser,
        _ => NavigationDecision::Block,
    }
}

/// Strips query parameters and fragments (including `?token=...`) before persisting a remote URL.
pub fn sanitize_url_for_recents(raw: &str) -> Result<String, WebviewError> {
    let mut parsed = Url::parse(raw).map_err(|e| WebviewError::InvalidUrl(e.to_string()))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(WebviewError::InvalidUrl(
            "only http(s) URLs are allowed".into(),
        ));
    }
    if parsed.scheme() == "http" && parsed.host_str() != Some("127.0.0.1") && parsed.host_str() != Some("localhost") {
        return Err(WebviewError::InvalidUrl(
            "plain http is allowed for loopback only".into(),
        ));
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Ok(parsed.into())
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
            decide_navigation(&origin, "file:///etc/passwd"),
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
