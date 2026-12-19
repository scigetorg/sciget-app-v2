# Option 5A: Embedded Glass Framebuffer & Input Stream Protocol (`ndappx-glass-v1`)

This document specifies the binary stream protocol between `sciget-app-v2` (Rune UI) and `NeurodeskAppX --headless` (`neurodesk/crumblecracker`) so the guest Linux desktop renders directly inside a native Rune window — **one process, one Dock icon, one menu bar, zero cross-process AppKit/Wayland focus fights**.

## Why it maps cleanly onto `neurodesk/crumblecracker`

`crumblecracker/internal/display/display.go` already exposes the exact host-facing interface behind both software rendering and VirGL hardware readback:

```go
type Session interface {
    Size() (width, height int)
    Snapshot(request image.Rectangle, since uint64, incremental bool) FramebufferUpdate
    Changed() <-chan struct{}
    Resize(width, height int) error
    Key(code uint16, down bool) error
    Pointer(x, y uint32, buttons, previousButtons uint8) error
    SetClipboard(text string)
    GuestClipboard() (text string, generation uint64)
}
```

Plus optional `HighResolutionScroller` (`Scroll(deltaX120, deltaY120 int32)`) and `CursorProvider` (`Cursor() CursorUpdate`).

## Transport & Handshake

1. `sciget-app-v2` boots the VM normally (`POST /v1/vms`).
2. When `/v1/info` advertises `"glass_stream"`, `sciget-app-v2` opens a loopback HTTP/1.1 connection to `POST /v1/vms/{vm_id}/glass/stream` with:
   - `Host: 127.0.0.1:<port>`
   - `Authorization: Bearer <token>`
   - `Connection: Upgrade`
   - `Upgrade: ndappx-glass-v1`
3. `NeurodeskAppX --headless` starts `neurodesktop-glass.service` in the guest **without** opening a `gowin` OS window, responds `101 Switching Protocols`, and bridges the hijacked TCP stream directly to `api.DisplaySession(vm_id)`.
4. Closing the TCP stream detaches the Rune surface while leaving the VM running; reconnecting re-attaches and triggers an initial full-frame snapshot (`since = 0, incremental = false`).

## Frame Header (12 bytes, little-endian)

```text
Offset  Size  Field
0       4     magic       = b"NDGL"
4       1     version     = 1
5       1     msg_type    (see table below)
6       2     flags       = 0 (reserved)
8       4     payload_len (u32 LE, max 64 MiB)
12      N     payload
```

## Message Types

### Server → Client (Guest → Rune)

| `msg_type` | Name | Payload (little-endian) |
| --- | --- | --- |
| `0x01` | `FramebufferUpdate` | `width:u32, height:u32, generation:u64, rect_x:u32, rect_y:u32, rect_w:u32, rect_h:u32, xrgb_pixels:[u8; rect_w*rect_h*4]` (B, G, R, X order matching `display.FramebufferUpdate`) |
| `0x02` | `CursorUpdate` | `x:i32, y:i32, width:u32, height:u32, hot_x:i32, hot_y:i32, visible:u8, pos_gen:u64, img_gen:u64, argb_pixels:[u8; width*height*4]` |
| `0x03` | `GuestClipboard` | `generation:u64, utf8_bytes:[u8]` |

### Client → Server (Rune → Guest)

| `msg_type` | Name | Payload (little-endian) |
| --- | --- | --- |
| `0x81` | `Key` | `code:u16` (Linux evdev key code), `down:u8` (`0` or `1`) |
| `0x82` | `Pointer` | `x:u32, y:u32, buttons:u8, prev_buttons:u8` (VNC mask: left=1, middle=2, right=4) |
| `0x83` | `Scroll` | `delta_x120:i32, delta_y120:i32` |
| `0x84` | `Resize` | `width:u32, height:u32` |
| `0x85` | `SetClipboard` | `utf8_bytes:[u8]` |
