//! Platform-specific in-app webview backends.

pub(crate) mod common;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod linux_x11;
#[cfg(target_os = "linux")]
mod linux_wayland;

use raw_window_handle::HasWindowHandle;

use crate::{JupyterWindowConfig, WebviewCallbacks, WebviewError};

pub(crate) use common::WryWebViewHost as PlatformEmbeddedWebview;

pub(crate) fn attach_embedded<W: HasWindowHandle>(
    parent: &W,
    config: &JupyterWindowConfig,
    callbacks: WebviewCallbacks,
) -> Result<PlatformEmbeddedWebview, WebviewError> {
    #[cfg(target_os = "macos")]
    {
        macos::attach(parent, config, callbacks)
    }
    #[cfg(target_os = "windows")]
    {
        windows::attach(parent, config, callbacks)
    }
    #[cfg(target_os = "linux")]
    {
        linux_x11::attach(parent, config, callbacks)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (parent, config, callbacks);
        Err(WebviewError::Unavailable(
            "embedded webview is unsupported on this target".into(),
        ))
    }
}

pub(crate) fn pump_embedded_events() {
    #[cfg(target_os = "linux")]
    linux_x11::pump_events();
}

#[cfg(target_os = "linux")]
pub(crate) use linux_wayland::WaylandCompanion as PlatformWaylandCompanion;

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub(crate) struct PlatformWaylandCompanion;

#[cfg(not(target_os = "linux"))]
impl PlatformWaylandCompanion {
    pub(crate) fn reload(&self) {}
    pub(crate) fn focus(&self) {}
    pub(crate) fn load_url(&self, _url: sciget_core::SecretToken) {}
    pub(crate) fn close(&self) {}
}

pub(crate) fn open_wayland_companion(
    config: JupyterWindowConfig,
    callbacks: WebviewCallbacks,
) -> Result<PlatformWaylandCompanion, WebviewError> {
    #[cfg(target_os = "linux")]
    {
        linux_wayland::WaylandCompanion::open(config, callbacks)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, callbacks);
        Err(WebviewError::Unavailable(
            "Wayland companion window is only used on Linux".into(),
        ))
    }
}
