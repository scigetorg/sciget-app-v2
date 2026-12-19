//! UI-thread coordinator for the Option 5A integrated Glass Desktop window.
//!
//! Renders guest XRGB8888/BGRA dirty rectangles streamed from
//! `NeurodeskAppX --headless` (`POST /v1/vms/{vm_id}/glass/stream`,
//! `Upgrade: ndappx-glass-v1`) directly into a Rune `Pixels` surface inside a
//! native Rune secondary window (`SharedWindowSpec`), forwarding pointer,
//! scroll, physical keyboard, resize, and clipboard events back to the guest.
//!
//! Because everything runs inside `sciget-app-v2`'s own process, macOS shows a
//! single Dock icon and there is no second `gowin` OS process window.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use rune::{
    AppHandle, CursorImage, Drag, Phase, PhysicalInput, PhysicalKeyCode, Pixels, PointerButton,
    PointerEvent, SharedWindowSpec, SurfaceFit, SurfacePlace, Tx, WheelEvent, WindowHandle,
};
use sciget_core::Event;
use sciget_ndappx::{GlassInputEvent, GlassServerMessage, RgbaSurface, TcpGlassClient};

use crate::state::AppState;
use crate::view::glass_window_view;

pub const GLASS_WINDOW_KEY: &str = "glass-desktop";

#[derive(Clone)]
pub struct GlassHost {
    inner: Rc<RefCell<GlassHostInner>>,
}

struct GlassHostInner {
    pixels: Pixels,
    surface_size: Arc<Mutex<(u32, u32)>>,
    frame_count: Arc<AtomicU64>,
    connected: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    input_tx: Option<mpsc::Sender<GlassInputEvent>>,
    rune_window: Option<WindowHandle>,
    app_title: Option<String>,
    vm_id: Option<String>,
    last_error: Option<String>,
    guest_clipboard: Arc<Mutex<Option<String>>>,
    active_cursor: Arc<Mutex<Option<CursorImage>>>,
    pressed_buttons: u8,
    last_resize_sent: Option<(u32, u32)>,
}

impl fmt::Debug for GlassHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.borrow();
        let size = *inner.surface_size.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("GlassHost")
            .field("connected", &inner.connected.load(Ordering::Relaxed))
            .field("surface_size", &size)
            .field("frame_count", &inner.frame_count.load(Ordering::Relaxed))
            .field("vm_id", &inner.vm_id)
            .field("last_error", &inner.last_error)
            .finish()
    }
}

impl Default for GlassHost {
    fn default() -> Self {
        Self::new()
    }
}

impl GlassHost {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(GlassHostInner {
                pixels: Pixels::new(),
                surface_size: Arc::new(Mutex::new((0, 0))),
                frame_count: Arc::new(AtomicU64::new(0)),
                connected: Arc::new(AtomicBool::new(false)),
                stop_flag: Arc::new(AtomicBool::new(false)),
                input_tx: None,
                rune_window: None,
                app_title: None,
                vm_id: None,
                last_error: None,
                guest_clipboard: Arc::new(Mutex::new(None)),
                active_cursor: Arc::new(Mutex::new(None)),
                pressed_buttons: 0,
                last_resize_sent: None,
            })),
        }
    }

    pub fn pixels(&self) -> Pixels {
        self.inner.borrow().pixels.clone()
    }

    pub fn surface_size(&self) -> (u32, u32) {
        *self
            .inner
            .borrow()
            .surface_size
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn frame_count(&self) -> u64 {
        self.inner.borrow().frame_count.load(Ordering::Acquire)
    }

    pub fn is_connected(&self) -> bool {
        self.inner.borrow().connected.load(Ordering::Acquire)
    }

    pub fn app_title(&self) -> Option<String> {
        self.inner.borrow().app_title.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.borrow().last_error.clone()
    }

    pub fn guest_clipboard(&self) -> Option<String> {
        self.inner
            .borrow()
            .guest_clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn active_cursor(&self) -> Option<CursorImage> {
        *self
            .inner
            .borrow()
            .active_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Populates a deterministic synthetic Neurodesktop framebuffer for headless visual scenes.
    pub fn seed_for_scene(&self, app_title: &str) {
        let width = 640u32;
        let height = 400u32;
        let rgba = render_synthetic_desktop_rgba(width, height);
        let mut inner = self.inner.borrow_mut();
        inner.app_title = Some(app_title.to_owned());
        inner.vm_id = Some("vm_01".into());
        inner.last_error = None;
        inner.connected.store(true, Ordering::Release);
        inner.frame_count.store(1, Ordering::Release);
        *inner.surface_size.lock().unwrap_or_else(|e| e.into_inner()) = (width, height);
        inner.pixels.set(width, height, rgba);
    }

    /// If the integrated Glass window is already open and streaming, focuses it and returns `true`.
    pub fn focus_if_open(&self) -> bool {
        let inner = self.inner.borrow();
        if inner.connected.load(Ordering::Acquire)
            && let Some(ref wh) = inner.rune_window
            && !wh.is_closed()
        {
            wh.show();
            wh.focus();
            return true;
        }
        false
    }

    /// Attaches a connected `ndappx-glass-v1` TCP stream, spawns background reader/writer
    /// threads, and opens (or focuses) the integrated Rune Glass Desktop window.
    pub fn open_with_stream(
        &self,
        app_title: &str,
        vm_id: &str,
        client: TcpGlassClient,
        app_handle: Option<AppHandle<AppState>>,
        tx: &mut Tx,
    ) {
        self.stop_stream_only();

        let (mut reader, mut writer) = client.into_split();
        let (input_tx, input_rx) = mpsc::channel::<GlassInputEvent>();

        let mut inner = self.inner.borrow_mut();
        inner.app_title = Some(app_title.to_owned());
        inner.vm_id = Some(vm_id.to_owned());
        inner.last_error = None;
        inner.pressed_buttons = 0;
        inner.last_resize_sent = None;
        inner.stop_flag.store(false, Ordering::Release);
        inner.connected.store(true, Ordering::Release);
        inner.input_tx = Some(input_tx);

        let stop_writer = Arc::clone(&inner.stop_flag);
        let _ = thread::Builder::new()
            .name("sciget-glass-writer".into())
            .spawn(move || {
                while let Ok(ev) = input_rx.recv() {
                    if stop_writer.load(Ordering::Acquire) {
                        break;
                    }
                    if writer.send_input(&ev).is_err() {
                        break;
                    }
                }
                writer.shutdown();
            });

        let pixels = inner.pixels.clone();
        let surface_size = Arc::clone(&inner.surface_size);
        let frame_count = Arc::clone(&inner.frame_count);
        let connected = Arc::clone(&inner.connected);
        let stop_reader = Arc::clone(&inner.stop_flag);
        let guest_clipboard = Arc::clone(&inner.guest_clipboard);
        let active_cursor = Arc::clone(&inner.active_cursor);
        let handle_bg = app_handle.clone();

        let _ = thread::Builder::new()
            .name("sciget-glass-reader".into())
            .spawn(move || {
                let mut surface = RgbaSurface::default();
                while !stop_reader.load(Ordering::Acquire) {
                    match reader.recv_message() {
                        Ok(GlassServerMessage::Framebuffer(frame)) => {
                            if let Err(err) = surface.apply_update(&frame) {
                                log::warn!("Glass framebuffer update error: {err}");
                                continue;
                            }
                            *surface_size.lock().unwrap_or_else(|e| e.into_inner()) =
                                (surface.width, surface.height);
                            pixels.update_rects(
                                surface.width,
                                surface.height,
                                &surface.rgba,
                                &[[
                                    frame.rect.x,
                                    frame.rect.y,
                                    frame.rect.width,
                                    frame.rect.height,
                                ]],
                            );
                            frame_count.fetch_add(1, Ordering::Release);
                        }
                        Ok(GlassServerMessage::Cursor(cursor)) => {
                            let img = if cursor.visible
                                && cursor.width > 0
                                && cursor.height > 0
                                && cursor.pixels.len()
                                    == (cursor.width as usize) * (cursor.height as usize) * 4
                            {
                                let mut rgba = Vec::with_capacity(cursor.pixels.len());
                                for px in cursor.pixels.as_chunks::<4>().0 {
                                    rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                                }
                                let hx = cursor.hot_x.clamp(0, cursor.width as i32) as u32;
                                let hy = cursor.hot_y.clamp(0, cursor.height as i32) as u32;
                                CursorImage::rgba(
                                    cursor.width,
                                    cursor.height,
                                    &rgba,
                                    [hx, hy],
                                    1.0,
                                )
                            } else {
                                None
                            };
                            *active_cursor.lock().unwrap_or_else(|e| e.into_inner()) = img;
                        }
                        Ok(GlassServerMessage::GuestClipboard { text, .. }) => {
                            *guest_clipboard.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(text.clone());
                            if let Some(ref handle) = handle_bg {
                                let clip = text;
                                handle.update(move |_s, tx| {
                                    tx.copy(clip);
                                });
                            }
                        }
                        Err(_) => break,
                    }
                }
                connected.store(false, Ordering::Release);
                reader.shutdown();
            });

        if rune::is_headless() || app_handle.is_none() {
            return;
        }

        let already_open = inner
            .rune_window
            .as_ref()
            .is_some_and(|w| !w.is_closed());
        if already_open {
            if let Some(ref wh) = inner.rune_window {
                wh.show();
                wh.focus();
            }
            return;
        }

        let title = format!("{app_title} — Desktop");
        let spec = SharedWindowSpec::new(
            GLASS_WINDOW_KEY,
            title,
            (1280.0, 820.0),
            glass_window_view,
        )
        .min_size((720.0, 480.0))
        .on_close(on_glass_window_close);

        let wh = tx.open_shared_window(spec);
        inner.rune_window = Some(wh);
    }

    pub fn send_input(&self, event: GlassInputEvent) {
        if let Some(ref tx) = self.inner.borrow().input_tx {
            let _ = tx.send(event);
        }
    }

    pub fn map_local_point(&self, elem_size: [f32; 2], local: [f32; 2]) -> Option<(u32, u32)> {
        let guest_size = self.surface_size();
        if guest_size.0 == 0 || guest_size.1 == 0 {
            return None;
        }
        let [sx, sy] = SurfaceFit::Fit.source_point_clamped(
            SurfacePlace::CENTRED,
            elem_size,
            guest_size,
            local,
        )?;
        let gx = sx.round().clamp(0.0, (guest_size.0 - 1) as f32) as u32;
        let gy = sy.round().clamp(0.0, (guest_size.1 - 1) as f32) as u32;
        Some((gx, gy))
    }

    pub fn handle_pointer_move(&self, p: PointerEvent) {
        let Some((gx, gy)) = self.map_local_point([p.w, p.h], [p.x, p.y]) else {
            return;
        };
        let buttons = self.inner.borrow().pressed_buttons;
        self.send_input(GlassInputEvent::Pointer {
            x: gx,
            y: gy,
            buttons,
            prev_buttons: buttons,
        });
    }

    pub fn handle_drag(&self, d: &Drag, button: PointerButton) {
        let Some((gx, gy)) = self.map_local_point([d.w, d.h], [d.x, d.y]) else {
            return;
        };
        let bit = button_mask(button);
        let (prev_buttons, buttons) = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.pressed_buttons;
            match d.phase {
                Phase::Down => inner.pressed_buttons |= bit,
                Phase::Move => {}
                Phase::Up => inner.pressed_buttons &= !bit,
            }
            (prev, inner.pressed_buttons)
        };
        self.send_input(GlassInputEvent::Pointer {
            x: gx,
            y: gy,
            buttons,
            prev_buttons,
        });
    }

    pub fn handle_wheel(&self, w: WheelEvent) {
        let dx120 = if let Some(tx) = w.ticks_x {
            (tx * 120.0).round() as i32
        } else {
            (w.dx * 3.0).round() as i32
        };
        let dy120 = if let Some(ty) = w.ticks {
            (ty * 120.0).round() as i32
        } else {
            (w.dy * 3.0).round() as i32
        };
        if dx120 != 0 || dy120 != 0 {
            self.send_input(GlassInputEvent::Scroll {
                delta_x120: dx120,
                delta_y120: dy120,
            });
        }
    }

    pub fn handle_physical_input(&self, input: &PhysicalInput) -> bool {
        match input {
            PhysicalInput::Key { key, pressed, .. } => {
                if let Some(code) = physical_key_to_evdev(*key) {
                    self.send_input(GlassInputEvent::Key {
                        code,
                        down: *pressed,
                    });
                    return true;
                }
                false
            }
            PhysicalInput::Modifiers(_) | PhysicalInput::FocusLost => false,
        }
    }

    pub fn handle_canvas_layout(&self, rect: [f32; 4]) {
        let w = (rect[2].round() as u32).clamp(320, 3840) & !1;
        let h = (rect[3].round() as u32).clamp(200, 2160) & !1;
        let should_send = {
            let mut inner = self.inner.borrow_mut();
            if inner.connected.load(Ordering::Acquire) && inner.last_resize_sent != Some((w, h)) {
                inner.last_resize_sent = Some((w, h));
                true
            } else {
                false
            }
        };
        if should_send {
            self.send_input(GlassInputEvent::Resize {
                width: w,
                height: h,
            });
        }
    }

    fn stop_stream_only(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.stop_flag.store(true, Ordering::Release);
        inner.connected.store(false, Ordering::Release);
        // Dropping `input_tx` unblocks the writer thread, which calls `writer.shutdown()`
        // and immediately wakes/terminates the reader thread.
        inner.input_tx.take();
        inner.pressed_buttons = 0;
        inner.last_resize_sent = None;
    }

    /// Shuts down the active Glass stream and closes the Rune Glass Desktop window.
    pub fn close(&self) {
        self.stop_stream_only();
        let mut inner = self.inner.borrow_mut();
        if let Some(wh) = inner.rune_window.take() {
            wh.close();
        }
        inner.vm_id = None;
        inner.last_error = None;
    }

    /// Called by Rune when the user closes the secondary Glass Desktop window manually.
    pub fn on_window_closed_by_user(&self) {
        self.stop_stream_only();
        let mut inner = self.inner.borrow_mut();
        inner.rune_window = None;
    }
}

fn on_glass_window_close(state: &mut AppState, tx: &mut Tx) {
    state.glass_host.on_window_closed_by_user();
    if let Some(attempt) = state.session.attempt() {
        state.dispatch_with_tx(Event::DesktopClosed { attempt }, tx);
    }
}

fn button_mask(button: PointerButton) -> u8 {
    match button {
        PointerButton::Primary => 0x01,
        PointerButton::Middle => 0x02,
        PointerButton::Secondary => 0x04,
        _ => 0x00,
    }
}

/// Maps W3C `PhysicalKeyCode` to Linux `input-event-codes.h` evdev keycodes
/// expected by `crumblecracker/internal/display`'s virtio-input keyboard.
pub fn physical_key_to_evdev(code: PhysicalKeyCode) -> Option<u16> {
    use PhysicalKeyCode as K;
    let evdev = match code {
        K::Escape => 1,
        K::Digit1 => 2,
        K::Digit2 => 3,
        K::Digit3 => 4,
        K::Digit4 => 5,
        K::Digit5 => 6,
        K::Digit6 => 7,
        K::Digit7 => 8,
        K::Digit8 => 9,
        K::Digit9 => 10,
        K::Digit0 => 11,
        K::Minus => 12,
        K::Equal => 13,
        K::Backspace => 14,
        K::Tab => 15,
        K::KeyQ => 16,
        K::KeyW => 17,
        K::KeyE => 18,
        K::KeyR => 19,
        K::KeyT => 20,
        K::KeyY => 21,
        K::KeyU => 22,
        K::KeyI => 23,
        K::KeyO => 24,
        K::KeyP => 25,
        K::BracketLeft => 26,
        K::BracketRight => 27,
        K::Enter => 28,
        K::ControlLeft => 29,
        K::KeyA => 30,
        K::KeyS => 31,
        K::KeyD => 32,
        K::KeyF => 33,
        K::KeyG => 34,
        K::KeyH => 35,
        K::KeyJ => 36,
        K::KeyK => 37,
        K::KeyL => 38,
        K::Semicolon => 39,
        K::Quote => 40,
        K::Backquote => 41,
        K::ShiftLeft => 42,
        K::Backslash => 43,
        K::KeyZ => 44,
        K::KeyX => 45,
        K::KeyC => 46,
        K::KeyV => 47,
        K::KeyB => 48,
        K::KeyN => 49,
        K::KeyM => 50,
        K::Comma => 51,
        K::Period => 52,
        K::Slash => 53,
        K::ShiftRight => 54,
        K::NumpadMultiply => 55,
        K::AltLeft => 56,
        K::Space => 57,
        K::CapsLock => 58,
        K::F1 => 59,
        K::F2 => 60,
        K::F3 => 61,
        K::F4 => 62,
        K::F5 => 63,
        K::F6 => 64,
        K::F7 => 65,
        K::F8 => 66,
        K::F9 => 67,
        K::F10 => 68,
        K::NumLock => 69,
        K::ScrollLock => 70,
        K::Numpad7 => 71,
        K::Numpad8 => 72,
        K::Numpad9 => 73,
        K::NumpadSubtract => 74,
        K::Numpad4 => 75,
        K::Numpad5 => 76,
        K::Numpad6 => 77,
        K::NumpadAdd => 78,
        K::Numpad1 => 79,
        K::Numpad2 => 80,
        K::Numpad3 => 81,
        K::Numpad0 => 82,
        K::NumpadDecimal => 83,
        K::IntlBackslash => 86,
        K::F11 => 87,
        K::F12 => 88,
        K::NumpadEnter => 96,
        K::ControlRight => 97,
        K::NumpadDivide => 98,
        K::PrintScreen => 99,
        K::AltRight => 100,
        K::Home => 102,
        K::ArrowUp => 103,
        K::PageUp => 104,
        K::ArrowLeft => 105,
        K::ArrowRight => 106,
        K::End => 107,
        K::ArrowDown => 108,
        K::PageDown => 109,
        K::Insert => 110,
        K::Delete => 111,
        K::SuperLeft | K::Meta => 125,
        K::SuperRight => 126,
        K::ContextMenu => 127,
        _ => return None,
    };
    Some(evdev)
}

/// Renders a crisp synthetic Neurodesktop desktop surface for headless `--scene glass-desktop`.
fn render_synthetic_desktop_rgba(width: u32, height: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            let (r, g, b) = if y < 26 {
                // Top XFCE panel
                (22u8, 30u8, 44u8)
            } else if (48..320).contains(&x) && (56..260).contains(&y) {
                // Synthetic terminal window
                if y < 80 {
                    (40u8, 52u8, 70u8)
                } else if (62..260).contains(&x) && (98..106).contains(&y) {
                    (86u8, 211u8, 100u8) // Green Neurodesk shell prompt line
                } else {
                    (17u8, 22u8, 31u8)
                }
            } else if (350..600).contains(&x) && (86..340).contains(&y) {
                // Synthetic neuroimaging slice viewer window
                if y < 110 {
                    (40u8, 52u8, 70u8)
                } else {
                    let dx = x as f32 - 475.0;
                    let dy = y as f32 - 225.0;
                    let dist = (dx * dx + dy * dy).sqrt();
                    if dist < 72.0 {
                        let v = (210.0 - dist * 1.4).clamp(40.0, 220.0) as u8;
                        (v, v, v.saturating_add(10))
                    } else {
                        (14u8, 18u8, 26u8)
                    }
                }
            } else {
                // Deep Neurodesk teal-slate wallpaper gradient
                let r = (18 + (x * 16) / width.max(1)) as u8;
                let g = (40 + (y * 36) / height.max(1)) as u8;
                let b = (62 + (x * 28 + y * 24) / (width + height).max(1)) as u8;
                (r, g, b)
            };
            buf[off] = r;
            buf[off + 1] = g;
            buf[off + 2] = b;
            buf[off + 3] = 255;
        }
    }
    buf
}
