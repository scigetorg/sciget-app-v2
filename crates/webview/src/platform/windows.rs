//! Windows (`WebView2`) child attachment onto Rune's `El::native_view` (`HWND`).

use raw_window_handle::HasWindowHandle;

use crate::platform::common::{WryWebViewHost, build_wry_builder};
use crate::{JupyterWindowConfig, WebviewCallbacks, WebviewError};

pub(crate) fn attach<W: HasWindowHandle>(
    parent: &W,
    config: &JupyterWindowConfig,
    callbacks: WebviewCallbacks,
) -> Result<WryWebViewHost, WebviewError> {
    let builder = build_wry_builder(config, &callbacks)?;
    let webview = builder
        .build_as_child(parent)
        .map_err(|e| WebviewError::Backend(format!("Windows WebView2 attach failed: {e}")))?;
    Ok(WryWebViewHost::new(webview))
}
