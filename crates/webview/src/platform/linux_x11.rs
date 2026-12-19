//! Linux X11 (`WebKitGTK`) child attachment onto Rune's `El::native_view` (`Xlib` child window).

use raw_window_handle::HasWindowHandle;

use crate::platform::common::{WryWebViewHost, build_wry_builder};
use crate::{JupyterWindowConfig, WebviewCallbacks, WebviewError};

pub(crate) fn attach<W: HasWindowHandle>(
    parent: &W,
    config: &JupyterWindowConfig,
    callbacks: WebviewCallbacks,
) -> Result<WryWebViewHost, WebviewError> {
    if !gtk::is_initialized() {
        gtk::init().map_err(|e| {
            WebviewError::Unavailable(format!("failed to initialize GTK on X11: {e}"))
        })?;
    }
    let builder = build_wry_builder(config, &callbacks)?;
    let webview = builder
        .build_as_child(parent)
        .map_err(|e| WebviewError::Backend(format!("Linux X11 WebKitGTK attach failed: {e}")))?;
    Ok(WryWebViewHost::new(webview))
}

/// Pumps pending GTK events without blocking so WebKitGTK stays responsive
/// inside Rune's X11 event loop. No-op when GTK has not been initialized (e.g. headless tests).
pub(crate) fn pump_events() {
    if gtk::is_initialized() {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
    }
}
