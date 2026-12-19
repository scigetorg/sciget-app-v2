//! Test doubles and loopback `fake-ndappx` protocol server for T1 and T4 tests.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sciget_core::SecretToken;
use sciget_ndappx::glass_bridge::{
    GLASS_STREAM_PROTOCOL, decode_input_event, encode_server_message, read_wire_packet,
    write_wire_packet,
};
use sciget_ndappx::{
    DirtyRect, GlassFrame, GlassInputEvent, GlassServerMessage, PixelFormat, ReadyConnection,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeScenario {
    Ok,
    VirtualizationDenied,
    Shutdown504Once,
    PullFailed,
}

impl FakeScenario {
    pub fn from_name(name: &str) -> Self {
        match name {
            "virtualization_denied" => Self::VirtualizationDenied,
            "shutdown_504_once" => Self::Shutdown504Once,
            "pull_failed" => Self::PullFailed,
            _ => Self::Ok,
        }
    }
}

#[derive(Debug)]
struct ServerState {
    scenario: FakeScenario,
    token: String,
    host_header: String,
    shutdown_attempts: AtomicU32,
    poll_counts: Mutex<HashMap<String, u32>>,
    idempotency: Mutex<HashMap<String, (String, u16, String)>>,
    glass_inputs: Mutex<Vec<GlassInputEvent>>,
    stop: AtomicBool,
}

#[derive(Debug)]
pub struct FakeNdappxServer {
    pub connection: ReadyConnection,
    state: Arc<ServerState>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeNdappxServer {
    pub fn start(scenario: FakeScenario) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).expect("set_nonblocking");

        let token_str = URL_SAFE_NO_PAD.encode([9u8; 32]);
        let host_header = format!("127.0.0.1:{port}");
        let connection = ReadyConnection {
            base_url: format!("http://{host_header}"),
            host_header: host_header.clone(),
            port,
            pid: std::process::id(),
            token: SecretToken::parse_ndappx_bearer(&token_str).unwrap(),
        };

        let state = Arc::new(ServerState {
            scenario,
            token: token_str,
            host_header,
            shutdown_attempts: AtomicU32::new(0),
            poll_counts: Mutex::new(HashMap::new()),
            idempotency: Mutex::new(HashMap::new()),
            glass_inputs: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });

        let bg = Arc::clone(&state);
        let handle = thread::spawn(move || {
            while !bg.stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_http(stream, &bg);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            connection,
            state,
            handle: Some(handle),
        }
    }

    pub fn recorded_glass_inputs(&self) -> Vec<GlassInputEvent> {
        self.state.glass_inputs.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FakeNdappxServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_http(mut stream: TcpStream, state: &Arc<ServerState>) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    // Enforce exact bearer token and bound Host header.
    let expected_auth = format!("Bearer {}", state.token);
    if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
        write_response(
            &mut stream,
            401,
            None,
            r#"{"code":"unauthorized","message":"missing or invalid bearer token"}"#,
        );
        return;
    }
    if headers.get("host").map(String::as_str) != Some(state.host_header.as_str()) {
        write_response(
            &mut stream,
            400,
            None,
            r#"{"code":"invalid_host","message":"Host header mismatch"}"#,
        );
        return;
    }

    if method == "POST" && path.starts_with("/v1/vms/") && path.ends_with("/glass/stream") {
        let upgrade_ok = headers
            .get("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case(GLASS_STREAM_PROTOCOL));
        if !upgrade_ok {
            write_response(
                &mut stream,
                426,
                None,
                r#"{"code":"upgrade_required","message":"expected Upgrade: ndappx-glass-v1"}"#,
            );
            return;
        }
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: {GLASS_STREAM_PROTOCOL}\r\nConnection: Upgrade\r\n\r\n"
        );
        if stream.write_all(resp.as_bytes()).is_err() || stream.flush().is_err() {
            return;
        }
        let bg = Arc::clone(state);
        let _ = thread::Builder::new()
            .name("fake-ndappx-glass-stream".into())
            .spawn(move || serve_fake_glass_stream(stream, bg));
        return;
    }

    if method == "POST" {
        let Some(idem_key) = headers.get("idempotency-key").cloned() else {
            write_response(
                &mut stream,
                400,
                None,
                r#"{"code":"missing_idempotency_key","message":"Idempotency-Key required"}"#,
            );
            return;
        };
        let sig = format!("{method}:{path}:{body}");
        if let Some((prev_sig, status, prev_body)) =
            state.idempotency.lock().unwrap().get(&idem_key).cloned()
        {
            if prev_sig != sig {
                write_response(
                    &mut stream,
                    409,
                    None,
                    r#"{"code":"idempotency_conflict","message":"key reused with different payload"}"#,
                );
            } else {
                write_response(&mut stream, status, None, &prev_body);
            }
            return;
        }
        let (status, loc, resp_body) = dispatch_post(&path, state);
        state
            .idempotency
            .lock()
            .unwrap()
            .insert(idem_key, (sig, status, resp_body.clone()));
        write_response(&mut stream, status, loc.as_deref(), &resp_body);
        return;
    }

    let (status, resp_body) = dispatch_get(&path, state);
    write_response(&mut stream, status, None, &resp_body);
}

fn dispatch_get(path: &str, state: &ServerState) -> (u16, String) {
    match path {
        "/v1/info" => (
            200,
            r#"{"protocol":"ndappx","api_version":1,"version":"0.11.0-fake","platform":"linux/amd64","capabilities":["glass","jupyter","gpu_auto","glass_stream"],"defaults":{"cpus":4,"memory_mib":8192,"image":"ghcr.io/neurodesk/neurodesktop:latest"}}"#.to_owned(),
        ),
        "/v1/virtualization" => match state.scenario {
            FakeScenario::VirtualizationDenied => (
                200,
                r#"{"accessible":false,"backend":"kvm","reason":"kvm_permission_denied","message":"Add your user to the kvm group"}"#.to_owned(),
            ),
            _ => (
                200,
                r#"{"accessible":true,"backend":"kvm"}"#.to_owned(),
            ),
        },
        p if p.starts_with("/v1/operations/") => {
            let op_id = p.trim_start_matches("/v1/operations/");
            let mut counts = state.poll_counts.lock().unwrap();
            let count = counts.entry(op_id.to_owned()).or_insert(0);
            *count += 1;
            if op_id == "op_pull_1" {
                if state.scenario == FakeScenario::PullFailed {
                    return (
                        200,
                        r#"{"id":"op_pull_1","state":"failed","error":{"code":"pull_failed","message":"registry unreachable"}}"#.to_owned(),
                    );
                }
                if *count == 1 {
                    return (
                        200,
                        r#"{"id":"op_pull_1","state":"running","progress":{"phase":"downloading","completed_bytes":512000000,"total_bytes":1024000000,"rate_bytes_per_sec":50000000,"eta_seconds":10,"artifacts":[{"label":"neurodesktop","state":"downloading","completed_bytes":512000000,"total_bytes":1024000000}]}}"#.to_owned(),
                    );
                }
                return (
                    200,
                    r#"{"id":"op_pull_1","state":"succeeded","resource_id":"img_1","result":{"image_id":"img_1"}}"#.to_owned(),
                );
            }
            if op_id == "op_vm_1" {
                if *count == 1 {
                    return (
                        200,
                        r#"{"id":"op_vm_1","state":"running","resource_id":"vm_1","progress":{"phase":"starting_jupyter"}}"#.to_owned(),
                    );
                }
                return (
                    200,
                    r#"{"id":"op_vm_1","state":"succeeded","resource_id":"vm_1","result":{"vm_id":"vm_1","gpu":{"mode":"hardware","renderer":"Fake VirGL"},"jupyter":{"url":"http://127.0.0.1:18888/lab?token=fakejup","token":"fakejup"}}}"#.to_owned(),
                );
            }
            if op_id == "op_glass_1" {
                return (
                    200,
                    r#"{"id":"op_glass_1","state":"succeeded","resource_id":"vm_1","result":{"glass_open":true}}"#.to_owned(),
                );
            }
            (
                200,
                format!(
                    r#"{{"id":"{op_id}","state":"succeeded","resource_id":"vm_1","result":{{"vm_id":"vm_1","jupyter":{{"url":"http://127.0.0.1:18888/lab?token=fakejup","token":"fakejup"}}}}}}"#
                ),
            )
        }
        _ => (404, r#"{"code":"not_found","message":"unknown route"}"#.to_owned()),
    }
}

fn dispatch_post(path: &str, state: &ServerState) -> (u16, Option<String>, String) {
    match path {
        "/v1/images/pull" => (
            202,
            Some("/v1/operations/op_pull_1".to_owned()),
            r#"{"id":"op_pull_1","state":"queued"}"#.to_owned(),
        ),
        "/v1/vms" => (
            202,
            Some("/v1/operations/op_vm_1".to_owned()),
            r#"{"id":"op_vm_1","state":"queued","resource_id":"vm_1"}"#.to_owned(),
        ),
        p if p.starts_with("/v1/vms/") && p.ends_with("/glass") => (
            202,
            Some("/v1/operations/op_glass_1".to_owned()),
            r#"{"id":"op_glass_1","state":"queued","resource_id":"vm_1"}"#.to_owned(),
        ),
        "/v1/shutdown" => {
            let n = state.shutdown_attempts.fetch_add(1, Ordering::Relaxed);
            if state.scenario == FakeScenario::Shutdown504Once && n == 0 {
                return (
                    504,
                    None,
                    r#"{"code":"shutdown_timeout","message":"guest still shutting down"}"#
                        .to_owned(),
                );
            }
            state.stop.store(true, Ordering::Relaxed);
            (200, None, r#"{"state":"stopped"}"#.to_owned())
        }
        _ => (
            404,
            None,
            r#"{"code":"not_found","message":"unknown route"}"#.to_owned(),
        ),
    }
}

fn synthesize_bgra_frame(width: u32, height: u32, generation: u64) -> GlassFrame {
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            let is_bar = y < 24;
            let (r, g, b) = if is_bar {
                (28u8, 42u8, 62u8)
            } else {
                (
                    ((x * 180) / width.max(1)) as u8,
                    ((y * 160) / height.max(1)) as u8,
                    (110u8).wrapping_add((generation as u8).wrapping_mul(17)),
                )
            };
            // XRGB8888 / BGRA wire order
            pixels[off] = b;
            pixels[off + 1] = g;
            pixels[off + 2] = r;
            pixels[off + 3] = 0;
        }
    }
    GlassFrame {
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
        pixels,
    }
}

fn serve_fake_glass_stream(mut sock: TcpStream, state: Arc<ServerState>) {
    let mut frame_gen = 1u64;
    let initial = GlassServerMessage::Framebuffer(synthesize_bgra_frame(320, 200, frame_gen));
    let (msg_t, payload) = encode_server_message(&initial);
    if write_wire_packet(&mut sock, msg_t, &payload).is_err() {
        return;
    }

    let clip = GlassServerMessage::GuestClipboard {
        generation: 1,
        text: "neurodesktop-ready".into(),
    };
    let (ct, cp) = encode_server_message(&clip);
    let _ = write_wire_packet(&mut sock, ct, &cp);

    let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(50)));
    let mut reader = BufReader::new(match sock.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    while !state.stop.load(Ordering::Relaxed) {
        match read_wire_packet(&mut reader) {
            Ok((t, p)) => {
                if let Ok(ev) = decode_input_event(t, &p) {
                    if let GlassInputEvent::Resize { width, height } = ev {
                        frame_gen += 1;
                        let w = width.clamp(64, 1920);
                        let h = height.clamp(64, 1080);
                        let resized = GlassServerMessage::Framebuffer(synthesize_bgra_frame(
                            w, h, frame_gen,
                        ));
                        let (rt, rp) = encode_server_message(&resized);
                        let _ = write_wire_packet(&mut sock, rt, &rp);
                    }
                    state.glass_inputs.lock().unwrap().push(ev);
                }
            }
            Err(sciget_ndappx::GlassBridgeError::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn write_response(stream: &mut TcpStream, status: u16, location: Option<&str>, body: &str) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        426 => "Upgrade Required",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let loc_line = location
        .map(|l| format!("Location: {l}\r\n"))
        .unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{loc_line}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sciget_ndappx::{ClientError, NdappxClient, OperationState, PullRequest};

    use super::*;

    #[test]
    fn t1_protocol_happy_path_and_polling() {
        let server = FakeNdappxServer::start(FakeScenario::Ok);
        let client = NdappxClient::with_poll_interval(
            server.connection.clone(),
            Duration::from_millis(2),
        );

        let info = client.info().unwrap();
        assert_eq!(info.protocol, "ndappx");
        assert!(info.has_capability("glass_stream"));

        let virt = client.virtualization().unwrap();
        assert!(virt.accessible);

        let pull = client
            .pull_image(&PullRequest {
                reference: "ghcr.io/neurodesk/neurodesktop:latest".into(),
                refresh: None,
            })
            .unwrap();
        let mut seen = 0;
        let done = client.poll_operation(&pull.id, |_| seen += 1).unwrap();
        assert_eq!(done.state, OperationState::Succeeded);
        assert!(seen >= 2);

        let shut = client.shutdown(30).unwrap();
        assert_eq!(shut.state, "stopped");
    }

    #[test]
    fn t1_protocol_shutdown_504_then_retry_succeeds() {
        let server = FakeNdappxServer::start(FakeScenario::Shutdown504Once);
        let client = NdappxClient::with_poll_interval(
            server.connection.clone(),
            Duration::from_millis(2),
        );
        assert!(matches!(
            client.shutdown(30),
            Err(ClientError::ShutdownTimeout)
        ));
        let retry = client.shutdown(60).unwrap();
        assert_eq!(retry.state, "stopped");
    }

    #[test]
    fn t1_protocol_virtualization_denied() {
        let server = FakeNdappxServer::start(FakeScenario::VirtualizationDenied);
        let client = NdappxClient::new(server.connection.clone());
        let virt = client.virtualization().unwrap();
        assert!(!virt.accessible);
        assert_eq!(virt.reason.as_deref(), Some("kvm_permission_denied"));
    }

    #[test]
    fn t1_glass_stream_upgrade_delivers_frames_and_records_input() {
        use sciget_ndappx::{GlassBridge, TcpGlassClient};

        let server = FakeNdappxServer::start(FakeScenario::Ok);
        let mut glass = TcpGlassClient::connect(&server.connection, "vm_1").unwrap();

        match glass.recv_message().unwrap() {
            GlassServerMessage::Framebuffer(f) => {
                assert_eq!((f.width, f.height), (320, 200));
                assert_eq!(f.generation, 1);
            }
            other => panic!("expected initial framebuffer, got {other:?}"),
        }
        match glass.recv_message().unwrap() {
            GlassServerMessage::GuestClipboard { text, .. } => {
                assert_eq!(text, "neurodesktop-ready");
            }
            other => panic!("expected guest clipboard, got {other:?}"),
        }

        let resize = GlassInputEvent::Resize {
            width: 400,
            height: 240,
        };
        glass.send_input(&resize).unwrap();
        match glass.recv_message().unwrap() {
            GlassServerMessage::Framebuffer(f) => {
                assert_eq!((f.width, f.height), (400, 240));
                assert_eq!(f.generation, 2);
            }
            other => panic!("expected resized framebuffer, got {other:?}"),
        }

        let ptr = GlassInputEvent::Pointer {
            x: 100,
            y: 50,
            buttons: 1,
            prev_buttons: 0,
        };
        glass.send_input(&ptr).unwrap();
        for _ in 0..40 {
            if server.recorded_glass_inputs().contains(&ptr) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.recorded_glass_inputs().contains(&resize));
        assert!(server.recorded_glass_inputs().contains(&ptr));
    }
}
