//! Option 5A embedded Glass framebuffer & input bridge contract.
//!
//! Instead of spawning a separate `gowin` OS window in the `NeurodeskAppX`
//! child process (which creates a second macOS Dock icon and cross-process
//! focus friction), `sciget-app-v2` renders the guest BGRA framebuffer inside
//! a native Rune window/tab and forwards pointer, keyboard, resize, and
//! clipboard events back to `NeurodeskAppX --headless`.

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8Unorm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlassFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub seq: u64,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GlassInputEvent {
    PointerMove { x: f32, y: f32 },
    PointerButton { button: u8, pressed: bool },
    Scroll { dx: f32, dy: f32 },
    Key { keycode: u32, pressed: bool },
    Resize { width: u32, height: u32, scale: f32 },
    ClipboardText(String),
}

#[derive(Debug, Error)]
pub enum GlassBridgeError {
    #[error("embedded Glass framebuffer stream is not yet connected: {0}")]
    Disconnected(String),
}

/// Transport boundary between Rune's Glass surface widget and `NeurodeskAppX`.
pub trait GlassBridge: Send {
    fn latest_frame(&mut self) -> Result<Option<GlassFrame>, GlassBridgeError>;
    fn send_input(&mut self, event: GlassInputEvent) -> Result<(), GlassBridgeError>;
}
