//! Option 5A embedded Glass framebuffer & input bridge (`ndappx-glass-v1`).
//!
//! Renders guest XRGB8888/BGRA dirty rects from `crumblecracker/internal/display`
//! directly into a Rune RGBA8 pixel buffer inside `sciget-app-v2`, eliminating
//! the second OS process window and macOS Dock icon.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};

use thiserror::Error;

use crate::readiness::ReadyConnection;

pub const GLASS_STREAM_PROTOCOL: &str = "ndappx-glass-v1";
pub const GLASS_STREAM_MAGIC: [u8; 4] = *b"NDGL";
pub const GLASS_STREAM_VERSION: u8 = 1;
pub const MAX_GLASS_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

pub const MSG_FRAMEBUFFER_UPDATE: u8 = 0x01;
pub const MSG_CURSOR_UPDATE: u8 = 0x02;
pub const MSG_GUEST_CLIPBOARD: u8 = 0x03;

pub const MSG_KEY: u8 = 0x81;
pub const MSG_POINTER: u8 = 0x82;
pub const MSG_SCROLL: u8 = 0x83;
pub const MSG_RESIZE: u8 = 0x84;
pub const MSG_SET_CLIPBOARD: u8 = 0x85;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8Unorm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A framebuffer update. Received frames borrow `pixels` from the reader's reusable buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlassFrame<P = Vec<u8>> {
    pub width: u32,
    pub height: u32,
    pub rect: DirtyRect,
    pub format: PixelFormat,
    pub generation: u64,
    /// Tightly packed XRGB8888 / BGRA bytes for `rect` (`rect.width * rect.height * 4`).
    pub pixels: P,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlassCursor<P = Vec<u8>> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub visible: bool,
    pub pos_generation: u64,
    pub img_generation: u64,
    pub pixels: P,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlassServerMessage<P = Vec<u8>> {
    Framebuffer(GlassFrame<P>),
    Cursor(GlassCursor<P>),
    GuestClipboard { generation: u64, text: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlassInputEvent {
    Key {
        code: u16,
        down: bool,
    },
    Pointer {
        x: u32,
        y: u32,
        buttons: u8,
        prev_buttons: u8,
    },
    Scroll {
        delta_x120: i32,
        delta_y120: i32,
    },
    Resize {
        width: u32,
        height: u32,
    },
    SetClipboard(String),
}

#[derive(Debug, Error)]
pub enum GlassBridgeError {
    #[error("embedded Glass stream I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid Glass stream header: {0}")]
    InvalidHeader(String),
    #[error("payload length {0} exceeds max {MAX_GLASS_PAYLOAD_BYTES} bytes")]
    PayloadTooLarge(usize),
    #[error("malformed Glass message payload: {0}")]
    MalformedPayload(String),
    #[error("unknown Glass message type 0x{0:02x}")]
    UnknownMessageType(u8),
}

/// Persistent RGBA8 backing buffer maintained by the Rune Glass view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RgbaSurface {
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub rgba: Vec<u8>,
}

impl RgbaSurface {
    /// Applies a BGRA/XRGB8888 dirty-rect update into this RGBA8 surface,
    /// resizing the surface if the guest framebuffer dimensions changed.
    pub fn apply_update<P: AsRef<[u8]>>(
        &mut self,
        frame: &GlassFrame<P>,
    ) -> Result<(), GlassBridgeError> {
        let pixels = frame.pixels.as_ref();
        let expected_src = (frame.rect.width as usize)
            .checked_mul(frame.rect.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| GlassBridgeError::MalformedPayload("dirty rect overflow".into()))?;
        if pixels.len() != expected_src {
            return Err(GlassBridgeError::MalformedPayload(format!(
                "expected {expected_src} pixel bytes, got {}",
                pixels.len()
            )));
        }
        if frame.rect.x.saturating_add(frame.rect.width) > frame.width
            || frame.rect.y.saturating_add(frame.rect.height) > frame.height
        {
            return Err(GlassBridgeError::MalformedPayload(
                "dirty rect exceeds framebuffer bounds".into(),
            ));
        }

        if self.width != frame.width || self.height != frame.height {
            let total = (frame.width as usize)
                .checked_mul(frame.height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| GlassBridgeError::MalformedPayload("surface size overflow".into()))?;
            self.width = frame.width;
            self.height = frame.height;
            self.rgba = vec![0u8; total];
        }

        let dst_stride = self.width as usize * 4;
        let src_stride = frame.rect.width as usize * 4;
        for row in 0..frame.rect.height as usize {
            let dst_y = frame.rect.y as usize + row;
            let dst_off = dst_y * dst_stride + frame.rect.x as usize * 4;
            let src_off = row * src_stride;
            let src_row = &pixels[src_off..src_off + src_stride];
            let dst_row = &mut self.rgba[dst_off..dst_off + src_stride];
            for (src_px, dst_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                // Convert XRGB8888 (B, G, R, X) -> RGBA8 (R, G, B, 255)
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }
        }
        self.generation = frame.generation;
        Ok(())
    }
}

/// Transport boundary between Rune's Glass surface widget and `NeurodeskAppX`.
pub trait GlassBridge: Send {
    /// Receives the next message, whose pixels are valid until the next call.
    fn recv_message(&mut self) -> Result<GlassServerMessage<&[u8]>, GlassBridgeError>;
    fn send_input(&mut self, event: &GlassInputEvent) -> Result<(), GlassBridgeError>;
}

pub fn write_wire_packet<W: Write>(
    writer: &mut W,
    msg_type: u8,
    payload: &[u8],
) -> Result<(), GlassBridgeError> {
    if payload.len() > MAX_GLASS_PAYLOAD_BYTES {
        return Err(GlassBridgeError::PayloadTooLarge(payload.len()));
    }
    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&GLASS_STREAM_MAGIC);
    header[4] = GLASS_STREAM_VERSION;
    header[5] = msg_type;
    header[6..8].copy_from_slice(&0u16.to_le_bytes());
    header[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

pub fn read_wire_packet<R: Read>(reader: &mut R) -> Result<(u8, Vec<u8>), GlassBridgeError> {
    let (msg_type, payload_len) = read_wire_header(reader)?;
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;
    Ok((msg_type, payload))
}

/// Reads one packet into `buffer`, which only grows when a payload is larger than any before it.
/// Returns the payload as a slice of `buffer`.
pub fn read_wire_packet_into<'b, R: Read>(
    reader: &mut R,
    buffer: &'b mut Vec<u8>,
) -> Result<(u8, &'b [u8]), GlassBridgeError> {
    let (msg_type, payload_len) = read_wire_header(reader)?;
    if buffer.len() < payload_len {
        *buffer = vec![0u8; payload_len];
    }
    let payload = &mut buffer[..payload_len];
    reader.read_exact(payload)?;
    Ok((msg_type, payload))
}

/// Reads and validates a packet header, returning the message type and payload length.
fn read_wire_header<R: Read>(reader: &mut R) -> Result<(u8, usize), GlassBridgeError> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header)?;
    if header[0..4] != GLASS_STREAM_MAGIC {
        return Err(GlassBridgeError::InvalidHeader("bad magic bytes".into()));
    }
    if header[4] != GLASS_STREAM_VERSION {
        return Err(GlassBridgeError::InvalidHeader(format!(
            "unsupported version {}",
            header[4]
        )));
    }
    let msg_type = header[5];
    let payload_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    if payload_len > MAX_GLASS_PAYLOAD_BYTES {
        return Err(GlassBridgeError::PayloadTooLarge(payload_len));
    }
    Ok((msg_type, payload_len))
}

pub fn encode_input_event(event: &GlassInputEvent) -> (u8, Vec<u8>) {
    match event {
        GlassInputEvent::Key { code, down } => {
            let mut p = Vec::with_capacity(3);
            p.extend_from_slice(&code.to_le_bytes());
            p.push(u8::from(*down));
            (MSG_KEY, p)
        }
        GlassInputEvent::Pointer {
            x,
            y,
            buttons,
            prev_buttons,
        } => {
            let mut p = Vec::with_capacity(10);
            p.extend_from_slice(&x.to_le_bytes());
            p.extend_from_slice(&y.to_le_bytes());
            p.push(*buttons);
            p.push(*prev_buttons);
            (MSG_POINTER, p)
        }
        GlassInputEvent::Scroll {
            delta_x120,
            delta_y120,
        } => {
            let mut p = Vec::with_capacity(8);
            p.extend_from_slice(&delta_x120.to_le_bytes());
            p.extend_from_slice(&delta_y120.to_le_bytes());
            (MSG_SCROLL, p)
        }
        GlassInputEvent::Resize { width, height } => {
            let mut p = Vec::with_capacity(8);
            p.extend_from_slice(&width.to_le_bytes());
            p.extend_from_slice(&height.to_le_bytes());
            (MSG_RESIZE, p)
        }
        GlassInputEvent::SetClipboard(text) => (MSG_SET_CLIPBOARD, text.as_bytes().to_vec()),
    }
}

pub fn encode_server_message(msg: &GlassServerMessage) -> (u8, Vec<u8>) {
    match msg {
        GlassServerMessage::Framebuffer(f) => {
            let mut p = Vec::with_capacity(32 + f.pixels.len());
            p.extend_from_slice(&f.width.to_le_bytes());
            p.extend_from_slice(&f.height.to_le_bytes());
            p.extend_from_slice(&f.generation.to_le_bytes());
            p.extend_from_slice(&f.rect.x.to_le_bytes());
            p.extend_from_slice(&f.rect.y.to_le_bytes());
            p.extend_from_slice(&f.rect.width.to_le_bytes());
            p.extend_from_slice(&f.rect.height.to_le_bytes());
            p.extend_from_slice(&f.pixels);
            (MSG_FRAMEBUFFER_UPDATE, p)
        }
        GlassServerMessage::Cursor(c) => {
            let mut p = Vec::with_capacity(41 + c.pixels.len());
            p.extend_from_slice(&c.x.to_le_bytes());
            p.extend_from_slice(&c.y.to_le_bytes());
            p.extend_from_slice(&c.width.to_le_bytes());
            p.extend_from_slice(&c.height.to_le_bytes());
            p.extend_from_slice(&c.hot_x.to_le_bytes());
            p.extend_from_slice(&c.hot_y.to_le_bytes());
            p.push(u8::from(c.visible));
            p.extend_from_slice(&c.pos_generation.to_le_bytes());
            p.extend_from_slice(&c.img_generation.to_le_bytes());
            p.extend_from_slice(&c.pixels);
            (MSG_CURSOR_UPDATE, p)
        }
        GlassServerMessage::GuestClipboard { generation, text } => {
            let mut p = Vec::with_capacity(8 + text.len());
            p.extend_from_slice(&generation.to_le_bytes());
            p.extend_from_slice(text.as_bytes());
            (MSG_GUEST_CLIPBOARD, p)
        }
    }
}

/// Decodes a server message without copying: pixel data borrows from `p`.
pub fn decode_server_message(
    msg_type: u8,
    p: &[u8],
) -> Result<GlassServerMessage<&[u8]>, GlassBridgeError> {
    match msg_type {
        MSG_FRAMEBUFFER_UPDATE => {
            if p.len() < 32 {
                return Err(GlassBridgeError::MalformedPayload("short framebuffer".into()));
            }
            let width = u32::from_le_bytes(p[0..4].try_into().unwrap());
            let height = u32::from_le_bytes(p[4..8].try_into().unwrap());
            let generation = u64::from_le_bytes(p[8..16].try_into().unwrap());
            let rect = DirtyRect {
                x: u32::from_le_bytes(p[16..20].try_into().unwrap()),
                y: u32::from_le_bytes(p[20..24].try_into().unwrap()),
                width: u32::from_le_bytes(p[24..28].try_into().unwrap()),
                height: u32::from_le_bytes(p[28..32].try_into().unwrap()),
            };
            Ok(GlassServerMessage::Framebuffer(GlassFrame {
                width,
                height,
                rect,
                format: PixelFormat::Bgra8Unorm,
                generation,
                pixels: &p[32..],
            }))
        }
        MSG_CURSOR_UPDATE => {
            if p.len() < 41 {
                return Err(GlassBridgeError::MalformedPayload("short cursor".into()));
            }
            Ok(GlassServerMessage::Cursor(GlassCursor {
                x: i32::from_le_bytes(p[0..4].try_into().unwrap()),
                y: i32::from_le_bytes(p[4..8].try_into().unwrap()),
                width: u32::from_le_bytes(p[8..12].try_into().unwrap()),
                height: u32::from_le_bytes(p[12..16].try_into().unwrap()),
                hot_x: i32::from_le_bytes(p[16..20].try_into().unwrap()),
                hot_y: i32::from_le_bytes(p[20..24].try_into().unwrap()),
                visible: p[24] != 0,
                pos_generation: u64::from_le_bytes(p[25..33].try_into().unwrap()),
                img_generation: u64::from_le_bytes(p[33..41].try_into().unwrap()),
                pixels: &p[41..],
            }))
        }
        MSG_GUEST_CLIPBOARD => {
            if p.len() < 8 {
                return Err(GlassBridgeError::MalformedPayload("short clipboard".into()));
            }
            let generation = u64::from_le_bytes(p[0..8].try_into().unwrap());
            let text = std::str::from_utf8(&p[8..])
                .map_err(|e| GlassBridgeError::MalformedPayload(e.to_string()))?
                .to_owned();
            Ok(GlassServerMessage::GuestClipboard { generation, text })
        }
        other => Err(GlassBridgeError::UnknownMessageType(other)),
    }
}

pub fn decode_input_event(msg_type: u8, p: &[u8]) -> Result<GlassInputEvent, GlassBridgeError> {
    match msg_type {
        MSG_KEY => {
            if p.len() != 3 {
                return Err(GlassBridgeError::MalformedPayload("invalid key len".into()));
            }
            Ok(GlassInputEvent::Key {
                code: u16::from_le_bytes(p[0..2].try_into().unwrap()),
                down: p[2] != 0,
            })
        }
        MSG_POINTER => {
            if p.len() != 10 {
                return Err(GlassBridgeError::MalformedPayload("invalid pointer len".into()));
            }
            Ok(GlassInputEvent::Pointer {
                x: u32::from_le_bytes(p[0..4].try_into().unwrap()),
                y: u32::from_le_bytes(p[4..8].try_into().unwrap()),
                buttons: p[8],
                prev_buttons: p[9],
            })
        }
        MSG_SCROLL => {
            if p.len() != 8 {
                return Err(GlassBridgeError::MalformedPayload("invalid scroll len".into()));
            }
            Ok(GlassInputEvent::Scroll {
                delta_x120: i32::from_le_bytes(p[0..4].try_into().unwrap()),
                delta_y120: i32::from_le_bytes(p[4..8].try_into().unwrap()),
            })
        }
        MSG_RESIZE => {
            if p.len() != 8 {
                return Err(GlassBridgeError::MalformedPayload("invalid resize len".into()));
            }
            Ok(GlassInputEvent::Resize {
                width: u32::from_le_bytes(p[0..4].try_into().unwrap()),
                height: u32::from_le_bytes(p[4..8].try_into().unwrap()),
            })
        }
        MSG_SET_CLIPBOARD => {
            let text = String::from_utf8(p.to_vec())
                .map_err(|e| GlassBridgeError::MalformedPayload(e.to_string()))?;
            Ok(GlassInputEvent::SetClipboard(text))
        }
        other => Err(GlassBridgeError::UnknownMessageType(other)),
    }
}

/// Loopback TCP client implementing `GlassBridge` over an upgraded `ndappx-glass-v1` stream.
#[derive(Debug)]
pub struct TcpGlassClient {
    reader: BufReader<TcpStream>,
    payload: Vec<u8>,
    writer: TcpStream,
}

impl TcpGlassClient {
    /// Performs the authenticated `POST /v1/vms/{vm_id}/glass/stream` HTTP/1.1 Upgrade
    /// handshake against `NeurodeskAppX --headless` (`neurodesk/crumblecracker#293`).
    pub fn connect(conn: &ReadyConnection, vm_id: &str) -> Result<Self, GlassBridgeError> {
        let mut stream = TcpStream::connect(("127.0.0.1", conn.port))?;
        let req = format!(
            "POST /v1/vms/{vm_id}/glass/stream HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: {GLASS_STREAM_PROTOCOL}\r\n\r\n",
            conn.host_header,
            conn.token.expose()
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        if !status_line.contains("101") {
            return Err(GlassBridgeError::InvalidHeader(format!(
                "expected HTTP 101 Switching Protocols, got '{}'",
                status_line.trim()
            )));
        }
        loop {
            let mut hdr = String::new();
            let n = reader.read_line(&mut hdr)?;
            if n == 0 || hdr == "\r\n" || hdr == "\n" {
                break;
            }
        }
        Ok(Self {
            reader,
            payload: Vec::new(),
            writer,
        })
    }

    pub fn from_upgraded_stream(stream: TcpStream) -> Result<Self, GlassBridgeError> {
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            payload: Vec::new(),
            writer,
        })
    }

    /// Splits this connection into independent reader and writer halves for full-duplex
    /// background streaming (framebuffer reader thread + input writer thread).
    pub fn into_split(self) -> (TcpGlassReader, TcpGlassWriter) {
        (
            TcpGlassReader {
                reader: self.reader,
                payload: self.payload,
            },
            TcpGlassWriter {
                writer: self.writer,
            },
        )
    }
}

/// Server→client reader half of an upgraded `ndappx-glass-v1` TCP stream.
#[derive(Debug)]
pub struct TcpGlassReader {
    reader: BufReader<TcpStream>,
    /// Payload buffer reused across messages.
    payload: Vec<u8>,
}

impl TcpGlassReader {
    /// Receives the next message, whose pixels are valid until the next call.
    pub fn recv_message(&mut self) -> Result<GlassServerMessage<&[u8]>, GlassBridgeError> {
        let (msg_type, payload) = read_wire_packet_into(&mut self.reader, &mut self.payload)?;
        decode_server_message(msg_type, payload)
    }

    pub fn shutdown(&self) {
        let _ = self.reader.get_ref().shutdown(Shutdown::Both);
    }
}

/// Client→server writer half of an upgraded `ndappx-glass-v1` TCP stream.
#[derive(Debug)]
pub struct TcpGlassWriter {
    writer: TcpStream,
}

impl TcpGlassWriter {
    pub fn send_input(&mut self, event: &GlassInputEvent) -> Result<(), GlassBridgeError> {
        let (msg_type, payload) = encode_input_event(event);
        write_wire_packet(&mut self.writer, msg_type, &payload)
    }

    pub fn shutdown(&self) {
        let _ = self.writer.shutdown(Shutdown::Both);
    }
}

impl GlassBridge for TcpGlassClient {
    fn recv_message(&mut self) -> Result<GlassServerMessage<&[u8]>, GlassBridgeError> {
        let (msg_type, payload) = read_wire_packet_into(&mut self.reader, &mut self.payload)?;
        decode_server_message(msg_type, payload)
    }

    fn send_input(&mut self, event: &GlassInputEvent) -> Result<(), GlassBridgeError> {
        let (msg_type, payload) = encode_input_event(event);
        write_wire_packet(&mut self.writer, msg_type, &payload)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn dirty_rect_bgra_blits_into_rgba_surface() {
        let mut surface = RgbaSurface::default();
        // 4x2 framebuffer, update 2x1 dirty rect at (1, 1) with BGRA = (10, 20, 30, 0)
        let frame = GlassFrame {
            width: 4,
            height: 2,
            rect: DirtyRect {
                x: 1,
                y: 1,
                width: 2,
                height: 1,
            },
            format: PixelFormat::Bgra8Unorm,
            generation: 5,
            pixels: vec![10, 20, 30, 0, 40, 50, 60, 0],
        };
        surface.apply_update(&frame).unwrap();
        assert_eq!(surface.width, 4);
        assert_eq!(surface.height, 2);
        assert_eq!(surface.generation, 5);
        // Pixel (1, 1) at index (1*4 + 1) * 4 = 20 -> RGBA (30, 20, 10, 255)
        assert_eq!(&surface.rgba[20..24], &[30, 20, 10, 255]);
        // Pixel (2, 1) at index 24 -> RGBA (60, 50, 40, 255)
        assert_eq!(&surface.rgba[24..28], &[60, 50, 40, 255]);
        // Untouched pixel (0, 0) stays zero
        assert_eq!(&surface.rgba[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn framebuffer_payload_buffer_is_reused_between_frames() {
        let frame = |width: u32, height: u32, generation: u64, fill: u8| GlassFrame {
            width,
            height,
            rect: DirtyRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            format: PixelFormat::Bgra8Unorm,
            generation,
            pixels: vec![fill; (width * height * 4) as usize],
        };
        // A smaller frame between two large ones must not carry bytes over from the first.
        let sent = [frame(64, 32, 1, 10), frame(8, 4, 2, 20), frame(64, 32, 3, 30)];
        let mut wire = Vec::new();
        for f in &sent {
            let (t, p) = encode_server_message(&GlassServerMessage::Framebuffer(f.clone()));
            write_wire_packet(&mut wire, t, &p).unwrap();
        }

        let mut reader = wire.as_slice();
        let mut buffer = Vec::new();
        let mut pixel_addresses = Vec::new();
        for expected in &sent {
            let (t, p) = read_wire_packet_into(&mut reader, &mut buffer).unwrap();
            let GlassServerMessage::Framebuffer(received) = decode_server_message(t, p).unwrap()
            else {
                panic!("expected a framebuffer message");
            };
            assert_eq!(received.generation, expected.generation);
            assert_eq!(received.rect, expected.rect);
            assert_eq!(received.pixels, expected.pixels);
            pixel_addresses.push(received.pixels.as_ptr());

            let mut surface = RgbaSurface::default();
            surface.apply_update(&received).unwrap();
            let fill = expected.pixels[0];
            assert_eq!(surface.rgba[..4], [fill, fill, fill, 255]);
        }
        assert!(pixel_addresses.iter().all(|a| *a == pixel_addresses[0]));
    }

    #[test]
    fn loopback_glass_stream_round_trips_frames_and_input() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let msg = GlassServerMessage::Framebuffer(GlassFrame {
                width: 2,
                height: 2,
                rect: DirtyRect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                format: PixelFormat::Bgra8Unorm,
                generation: 1,
                pixels: [0, 128, 255, 0].repeat(4),
            });
            let (t, p) = encode_server_message(&msg);
            write_wire_packet(&mut sock, t, &p).unwrap();

            let (in_t, in_p) = read_wire_packet(&mut sock).unwrap();
            decode_input_event(in_t, &in_p).unwrap()
        });

        let stream = TcpStream::connect(addr).unwrap();
        let mut client = TcpGlassClient::from_upgraded_stream(stream).unwrap();
        let received = client.recv_message().unwrap();
        match received {
            GlassServerMessage::Framebuffer(f) => {
                assert_eq!(f.width, 2);
                assert_eq!(f.generation, 1);
            }
            other => panic!("unexpected {other:?}"),
        }

        let input = GlassInputEvent::Pointer {
            x: 100,
            y: 200,
            buttons: 1,
            prev_buttons: 0,
        };
        client.send_input(&input).unwrap();
        let echoed = server_thread.join().unwrap();
        assert_eq!(echoed, input);
    }

    #[test]
    fn http_upgrade_connect_negotiates_ndappx_glass_v1() {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use sciget_core::SecretToken;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token_str = URL_SAFE_NO_PAD.encode([5u8; 32]);
        let expected_auth = format!("Authorization: Bearer {token_str}");
        let conn = ReadyConnection {
            base_url: format!("http://127.0.0.1:{port}"),
            host_header: format!("127.0.0.1:{port}"),
            port,
            pid: std::process::id(),
            token: SecretToken::parse_ndappx_bearer(&token_str).unwrap(),
        };

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                lines.push(line.trim().to_owned());
            }
            assert_eq!(lines[0], "POST /v1/vms/vm_42/glass/stream HTTP/1.1");
            assert!(lines.contains(&expected_auth));
            assert!(lines.contains(&"Upgrade: ndappx-glass-v1".to_owned()));

            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: ndappx-glass-v1\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
            let msg = GlassServerMessage::GuestClipboard {
                generation: 3,
                text: "upgraded ok".into(),
            };
            let (t, p) = encode_server_message(&msg);
            write_wire_packet(&mut sock, t, &p).unwrap();
        });

        let mut client = TcpGlassClient::connect(&conn, "vm_42").unwrap();
        assert_eq!(
            client.recv_message().unwrap(),
            GlassServerMessage::GuestClipboard {
                generation: 3,
                text: "upgraded ok".into(),
            }
        );
        server.join().unwrap();
    }
}
