//! Test doubles and OpenAPI 3.1-conformant loopback `fake-ndappx` protocol server for T1 and T4 tests.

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
use serde_json::{Value, json};

pub const VENDORS_OPENAPI_JSON: &str =
    include_str!("../../../third_party/ndappx/headless.openapi.json");

const FAKE_JUPYTER_TOKEN: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeScenario {
    Ok,
    VirtualizationDenied,
    Shutdown504Once,
    Shutdown504Always,
    PullFailed,
    GpuFallback,
    SlowPull,
    /// The download needs two hours, so it fails when the pull allows less.
    TwoHourPull,
    SlowBoot,
    CrashWhileRunning,
}

impl FakeScenario {
    pub fn from_name(name: &str) -> Self {
        match name {
            "virtualization_denied" => Self::VirtualizationDenied,
            "shutdown_504_once" => Self::Shutdown504Once,
            "shutdown_504_always" => Self::Shutdown504Always,
            "pull_failed" => Self::PullFailed,
            "gpu_fallback" => Self::GpuFallback,
            "slow_pull" => Self::SlowPull,
            "two_hour_pull" => Self::TwoHourPull,
            "slow_boot" => Self::SlowBoot,
            "crash_while_running" => Self::CrashWhileRunning,
            _ => Self::Ok,
        }
    }
}

type IdempotencyRecord = (String, u16, Option<String>, String);

#[derive(Debug)]
struct ServerState {
    scenario: FakeScenario,
    token: String,
    host_header: String,
    shutdown_attempts: AtomicU32,
    shutting_down: AtomicBool,
    vm_started: AtomicBool,
    pull_timeout_seconds: AtomicU32,
    jupyter_port: AtomicU32,
    poll_counts: Mutex<HashMap<String, u32>>,
    idempotency: Mutex<HashMap<String, IdempotencyRecord>>,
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
            shutting_down: AtomicBool::new(false),
            vm_started: AtomicBool::new(false),
            pull_timeout_seconds: AtomicU32::new(0),
            jupyter_port: AtomicU32::new(18888),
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

    pub fn vm_started(&self) -> bool {
        self.state.vm_started.load(Ordering::Acquire)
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

fn error_envelope(code: &str, message: &str, retryable: bool) -> String {
    json!({
        "error": {
            "code": code,
            "message": message,
            "details": {},
            "retryable": retryable,
        }
    })
    .to_string()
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
            &error_envelope("unauthorized", "missing or invalid bearer token", false),
        );
        return;
    }
    if headers.get("host").map(String::as_str) != Some(state.host_header.as_str()) {
        write_response(
            &mut stream,
            403,
            None,
            &error_envelope("invalid_host", "Host header mismatch", false),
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
                &error_envelope(
                    "upgrade_required",
                    "expected Upgrade: ndappx-glass-v1",
                    false,
                ),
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
                &error_envelope("missing_idempotency_key", "Idempotency-Key required", false),
            );
            return;
        };
        let sig = format!("{method}:{path}:{body}");
        if let Some((prev_sig, status, prev_loc, prev_body)) =
            state.idempotency.lock().unwrap().get(&idem_key).cloned()
        {
            if prev_sig != sig {
                write_response(
                    &mut stream,
                    409,
                    None,
                    &error_envelope(
                        "idempotency_conflict",
                        "key reused with different payload",
                        false,
                    ),
                );
            } else {
                write_response(&mut stream, status, prev_loc.as_deref(), &prev_body);
            }
            return;
        }
        let (status, loc, resp_body) = dispatch_post(&path, &body, state);
        state
            .idempotency
            .lock()
            .unwrap()
            .insert(idem_key, (sig, status, loc.clone(), resp_body.clone()));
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
            json!({
                "protocol": "ndappx",
                "api_version": 1,
                "version": "0.11.0-fake",
                "state": if state.shutting_down.load(Ordering::Relaxed) { "shutting_down" } else { "ready" },
                "platform": {
                    "os": "linux",
                    "arch": "amd64"
                },
                "capabilities": {
                    "max_active_vms": 1,
                    "native_glass": true,
                    "gpu_acceleration": true,
                    "glass_focus": true,
                    "jupyter_first": true,
                    "docker_archive": true,
                    "glass_stream": true
                },
                "defaults": {
                    "image": "ghcr.io/neurodesk/neurodesktop:latest",
                    "memory_mib": 8192,
                    "cpus": 4,
                    "user": "jovyan",
                    "home_mode": "persistent",
                    "storage_path": "/tmp/neurodesktop-storage"
                }
            })
            .to_string(),
        ),
        "/v1/virtualization" => match state.scenario {
            FakeScenario::VirtualizationDenied => (
                200,
                json!({
                    "supported": true,
                    "accessible": false,
                    "backend": "kvm",
                    "reason": {
                        "code": "permission_denied",
                        "message": "Add your user to the kvm group"
                    }
                })
                .to_string(),
            ),
            _ => (
                200,
                json!({
                    "supported": true,
                    "accessible": true,
                    "backend": "kvm",
                    "reason": null
                })
                .to_string(),
            ),
        },
        p if p.starts_with("/v1/operations/") => {
            let op_id = p.trim_start_matches("/v1/operations/");
            if state.shutting_down.load(Ordering::Relaxed) {
                return (
                    503,
                    error_envelope("shutting_down", "backend is draining", false),
                );
            }
            let mut counts = state.poll_counts.lock().unwrap();
            let count = counts.entry(op_id.to_owned()).or_insert(0);
            *count += 1;

            if op_id == "op_pull_1" {
                let timed_out = state.scenario == FakeScenario::TwoHourPull
                    && state.pull_timeout_seconds.load(Ordering::Relaxed) < 7200;
                if state.scenario == FakeScenario::PullFailed || timed_out {
                    return (
                        200,
                        json!({
                            "operation_id": "op_pull_1",
                            "kind": "image_pull",
                            "resource_id": null,
                            "state": "failed",
                            "phase": "downloading",
                            "progress": null,
                            "created_at": "2026-12-19T00:00:00Z",
                            "finished_at": "2026-12-19T00:00:01Z",
                            "result": null,
                            "error": {
                                "code": "pull_failed",
                                "message": "registry unreachable",
                                "details": {},
                                "retryable": true
                            }
                        })
                        .to_string(),
                    );
                }
                let stay_running = state.scenario == FakeScenario::SlowPull || *count == 1;
                if stay_running {
                    return (
                        200,
                        json!({
                            "operation_id": "op_pull_1",
                            "kind": "image_pull",
                            "resource_id": null,
                            "state": "running",
                            "phase": "downloading",
                            "progress": {
                                "updated_at": "2026-12-19T00:00:01Z",
                                "completed_bytes": 512000000u64,
                                "total_bytes": 1024000000u64,
                                "rate_bytes_per_second": 50000000.5,
                                "eta_seconds": 10.25,
                                "planning_complete": true,
                                "artifacts": [
                                    {
                                        "artifact_id": "art_1",
                                        "kind": "image_layer",
                                        "name": "neurodesktop",
                                        "reference": "ghcr.io/neurodesk/neurodesktop:latest",
                                        "digest": "sha256:abcdef",
                                        "state": "downloading",
                                        "completed_bytes": 512000000u64,
                                        "total_bytes": 1024000000u64,
                                        "rate_bytes_per_second": 50000000.5,
                                        "eta_seconds": 10.25,
                                        "attempt": 1,
                                        "error": null
                                    }
                                ]
                            },
                            "created_at": "2026-12-19T00:00:00Z",
                            "finished_at": null,
                            "result": null,
                            "error": null
                        })
                        .to_string(),
                    );
                }
                return (
                    200,
                    json!({
                        "operation_id": "op_pull_1",
                        "kind": "image_pull",
                        "resource_id": "img_1",
                        "state": "succeeded",
                        "phase": "complete",
                        "progress": null,
                        "created_at": "2026-12-19T00:00:00Z",
                        "finished_at": "2026-12-19T00:00:02Z",
                        "result": {
                            "image_id": "img_1",
                            "reference": "ghcr.io/neurodesk/neurodesktop:latest",
                            "digest": "sha256:0123456789abcdef",
                            "platform": "linux/amd64",
                            "cache_hit": false,
                            "kernel": {
                                "kernel_id": "kern_1",
                                "version": "6.12.0",
                                "platform": "linux/amd64",
                                "cache_hit": true
                            }
                        },
                        "error": null
                    })
                    .to_string(),
                );
            }

            if op_id == "op_vm_1" {
                let stay_booting = state.scenario == FakeScenario::SlowBoot || *count == 1;
                if stay_booting {
                    return (
                        200,
                        json!({
                            "operation_id": "op_vm_1",
                            "kind": "vm_start",
                            "resource_id": "vm_1",
                            "state": "running",
                            "phase": "desktop_starting",
                            "progress": null,
                            "created_at": "2026-12-19T00:00:02Z",
                            "finished_at": null,
                            "result": null,
                            "error": null
                        })
                        .to_string(),
                    );
                }
                state.vm_started.store(true, Ordering::Release);
                let jport = state.jupyter_port.load(Ordering::Relaxed);
                // Return `url` WITHOUT `?token=` and separate `token` per OpenAPI spec
                // so M7 (appending missing token) is also exercised!
                let mut result = json!({
                    "vm_id": "vm_1",
                    "state": "running",
                    "jupyter": {
                        "url": format!("http://127.0.0.1:{jport}/lab"),
                        "token": FAKE_JUPYTER_TOKEN
                    }
                });
                if state.scenario == FakeScenario::GpuFallback {
                    result["gpu_fallback"] = json!({
                        "code": "gpu_host_render_node_denied",
                        "message": "Host DRM render node unavailable",
                        "details": {},
                        "retryable": false
                    });
                }
                return (
                    200,
                    json!({
                        "operation_id": "op_vm_1",
                        "kind": "vm_start",
                        "resource_id": "vm_1",
                        "state": "succeeded",
                        "phase": "complete",
                        "progress": null,
                        "created_at": "2026-12-19T00:00:02Z",
                        "finished_at": "2026-12-19T00:00:04Z",
                        "result": result,
                        "error": null
                    })
                    .to_string(),
                );
            }

            if op_id == "op_glass_1" {
                return (
                    200,
                    json!({
                        "operation_id": "op_glass_1",
                        "kind": "glass_spawn",
                        "resource_id": "vm_1",
                        "state": "succeeded",
                        "phase": "complete",
                        "progress": null,
                        "created_at": "2026-12-19T00:00:04Z",
                        "finished_at": "2026-12-19T00:00:05Z",
                        "result": {
                            "glass_id": "glass_1",
                            "state": "open",
                            "title": "Neurodesk",
                            "width": 1440,
                            "height": 900
                        },
                        "error": null
                    })
                    .to_string(),
                );
            }

            (
                404,
                error_envelope("not_found", "unknown operation id", false),
            )
        }
        _ => (404, error_envelope("not_found", "unknown route", false)),
    }
}

fn dispatch_post(path: &str, body: &str, state: &ServerState) -> (u16, Option<String>, String) {
    match path {
        "/v1/images/pull" => {
            if let Ok(val) = serde_json::from_str::<Value>(body)
                && let Some(obj) = val.as_object()
            {
                let allowed = ["reference", "policy", "platform", "timeout_seconds"];
                if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
                    return (
                        400,
                        None,
                        error_envelope("invalid_request", "unknown PullRequest field", false),
                    );
                }
                let timeout = obj.get("timeout_seconds").and_then(Value::as_u64);
                state
                    .pull_timeout_seconds
                    .store(timeout.unwrap_or(1800) as u32, Ordering::Relaxed);
            }
            (
                202,
                Some("/v1/operations/op_pull_1".to_owned()),
                json!({
                    "operation_id": "op_pull_1",
                    "kind": "image_pull",
                    "state": "queued",
                    "resource_id": null
                })
                .to_string(),
            )
        }
        "/v1/vms" => {
            if let Ok(val) = serde_json::from_str::<Value>(body)
                && let Some(port) = val
                    .get("jupyter")
                    .and_then(|j| j.get("host_port"))
                    .and_then(|p| p.as_u64())
            {
                if !(1024..=65535).contains(&port) {
                    return (
                        422,
                        None,
                        error_envelope(
                            "invalid_jupyter_port",
                            "jupyter.host_port must be in 1024..=65535",
                            false,
                        ),
                    );
                }
                state.jupyter_port.store(port as u32, Ordering::Relaxed);
            }
            (
                202,
                Some("/v1/operations/op_vm_1".to_owned()),
                json!({
                    "operation_id": "op_vm_1",
                    "kind": "vm_start",
                    "state": "queued",
                    "resource_id": "vm_1"
                })
                .to_string(),
            )
        }
        p if p.starts_with("/v1/vms/") && p.ends_with("/glass") => (
            202,
            Some("/v1/operations/op_glass_1".to_owned()),
            json!({
                "operation_id": "op_glass_1",
                "kind": "glass_spawn",
                "state": "queued",
                "resource_id": "vm_1"
            })
            .to_string(),
        ),
        "/v1/shutdown" => {
            let n = state.shutdown_attempts.fetch_add(1, Ordering::Relaxed);
            if state.scenario == FakeScenario::Shutdown504Always
                || (state.scenario == FakeScenario::Shutdown504Once && n == 0)
            {
                return (
                    504,
                    None,
                    error_envelope("shutdown_timeout", "guest still shutting down", true),
                );
            }
            state.shutting_down.store(true, Ordering::Relaxed);
            state.stop.store(true, Ordering::Relaxed);
            (200, None, json!({ "state": "stopped" }).to_string())
        }
        _ => (
            404,
            None,
            error_envelope("not_found", "unknown route", false),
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
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        426 => "Upgrade Required",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let loc_line = location
        .map(|l| format!("Location: {l}\r\n"))
        .unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\n{loc_line}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Minimal OpenAPI 3.1 / JSON Schema validator against `third_party/ndappx/headless.openapi.json`
/// supporting `$ref`, `anyOf`, `type`, `const`, `enum`, `required`, `additionalProperties`,
/// `properties`, `items`, `minimum`, `maximum`, and `minLength`.
pub fn validate_against_openapi_schema(schema_name: &str, value: &Value) -> Result<(), String> {
    let root: Value = serde_json::from_str(VENDORS_OPENAPI_JSON)
        .map_err(|e| format!("failed to parse vendored OpenAPI spec: {e}"))?;
    let schema = root
        .pointer(&format!("/components/schemas/{schema_name}"))
        .ok_or_else(|| format!("schema '{schema_name}' not found in headless.openapi.json"))?;
    validate_node(&root, schema, value, schema_name)
}

fn validate_node(root: &Value, schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str) {
        let ptr = ref_str
            .strip_prefix('#')
            .ok_or_else(|| format!("{path}: unsupported external $ref {ref_str}"))?;
        let target = root
            .pointer(ptr)
            .ok_or_else(|| format!("{path}: unresolved $ref {ref_str}"))?;
        return validate_node(root, target, value, path);
    }

    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array) {
        let mut errs = Vec::new();
        for branch in any_of {
            match validate_node(root, branch, value, path) {
                Ok(()) => return Ok(()),
                Err(e) => errs.push(e),
            }
        }
        return Err(format!(
            "{path}: value did not match anyOf branches: {}",
            errs.join(" | ")
        ));
    }

    if let Some(expected_const) = schema.get("const")
        && value != expected_const
    {
        return Err(format!(
            "{path}: expected const {expected_const}, got {value}"
        ));
    }

    if let Some(enum_vals) = schema.get("enum").and_then(Value::as_array)
        && !enum_vals.contains(value)
    {
        return Err(format!(
            "{path}: value {value} not in enum {enum_vals:?}"
        ));
    }

    if let Some(ty) = schema.get("type").and_then(Value::as_str) {
        match ty {
            "null" => {
                if !value.is_null() {
                    return Err(format!("{path}: expected null, got {value}"));
                }
            }
            "boolean" => {
                if !value.is_boolean() {
                    return Err(format!("{path}: expected boolean, got {value}"));
                }
            }
            "integer" => {
                let Some(n) = value.as_i64().or_else(|| value.as_u64().map(|u| u as i64)) else {
                    return Err(format!("{path}: expected integer, got {value}"));
                };
                if let Some(min) = schema.get("minimum").and_then(Value::as_i64)
                    && n < min
                {
                    return Err(format!("{path}: {n} < minimum {min}"));
                }
                if let Some(max) = schema.get("maximum").and_then(Value::as_i64)
                    && n > max
                {
                    return Err(format!("{path}: {n} > maximum {max}"));
                }
            }
            "number" => {
                let Some(n) = value.as_f64() else {
                    return Err(format!("{path}: expected number, got {value}"));
                };
                if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                    && n < min
                {
                    return Err(format!("{path}: {n} < minimum {min}"));
                }
                if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                    && n > max
                {
                    return Err(format!("{path}: {n} > maximum {max}"));
                }
            }
            "string" => {
                let Some(s) = value.as_str() else {
                    return Err(format!("{path}: expected string, got {value}"));
                };
                if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64)
                    && (s.len() as u64) < min_len
                {
                    return Err(format!("{path}: string length < minLength {min_len}"));
                }
            }
            "array" => {
                let Some(arr) = value.as_array() else {
                    return Err(format!("{path}: expected array, got {value}"));
                };
                if let Some(item_schema) = schema.get("items") {
                    for (i, item) in arr.iter().enumerate() {
                        validate_node(root, item_schema, item, &format!("{path}[{i}]"))?;
                    }
                }
            }
            "object" => {
                let Some(obj) = value.as_object() else {
                    return Err(format!("{path}: expected object, got {value}"));
                };
                if let Some(req) = schema.get("required").and_then(Value::as_array) {
                    for k in req.iter().filter_map(Value::as_str) {
                        if !obj.contains_key(k) {
                            return Err(format!("{path}: missing required key '{k}'"));
                        }
                    }
                }
                let props = schema.get("properties").and_then(Value::as_object);
                let disallow_extra = schema.get("additionalProperties") == Some(&Value::Bool(false));
                for (k, v) in obj {
                    if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                        validate_node(root, prop_schema, v, &format!("{path}.{k}"))?;
                    } else if disallow_extra {
                        return Err(format!("{path}: unexpected additional property '{k}'"));
                    } else if let Some(add_schema) =
                        schema.get("additionalProperties").filter(|s| s.is_object())
                    {
                        validate_node(root, add_schema, v, &format!("{path}.{k}"))?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sciget_ndappx::{
        ClientError, CreateVmRequest, CvmfsConfig, DisplayConfig, GlassRequest, HomeConfig,
        JupyterRequestConfig, NdappxClient, NetworkConfig, OperationState, PullRequest,
        StorageConfig, TimeoutRequest,
    };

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
        assert!(info.capabilities.native_glass);
        assert!(info.capabilities.jupyter_first);
        assert!(info.capabilities.glass_stream);
        // Validate strict OpenAPI v1 `Info` schema (excluding the planned Option 5A `glass_stream` extension).
        let mut info_json = serde_json::to_value(&info).unwrap();
        info_json
            .get_mut("capabilities")
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove("glass_stream");
        validate_against_openapi_schema("Info", &info_json).unwrap();

        let virt = client.virtualization().unwrap();
        assert!(virt.accessible);
        validate_against_openapi_schema("Virtualization", &serde_json::to_value(&virt).unwrap())
            .unwrap();

        let pull_req = PullRequest {
            reference: "ghcr.io/neurodesk/neurodesktop:latest".into(),
            policy: None,
            platform: None,
            timeout_seconds: None,
        };
        validate_against_openapi_schema("PullRequest", &serde_json::to_value(&pull_req).unwrap())
            .unwrap();

        let pull = client.pull_image(&pull_req).unwrap();
        validate_against_openapi_schema("Acceptance", &serde_json::to_value(&pull).unwrap())
            .unwrap();

        let mut seen = 0;
        let done = client
            .poll_operation(&pull.operation_id, |op| {
                seen += 1;
                validate_against_openapi_schema("Operation", &serde_json::to_value(op).unwrap())
                    .unwrap();
            })
            .unwrap();
        assert_eq!(done.state, OperationState::Succeeded);
        assert!(seen >= 2);

        let vm_req = CreateVmRequest {
            image_id: "img_1".into(),
            name: "sciget-neuroimaging".into(),
            memory_mib: 8192,
            cpus: 4,
            user: "jovyan".into(),
            home: HomeConfig {
                mode: "persistent".into(),
                id: Some("sciget-neuroimaging".into()),
            },
            storage: StorageConfig {
                host_path: "/tmp/neurodesktop-storage".into(),
                create: true,
            },
            shares: Vec::new(),
            network: NetworkConfig {
                enabled: true,
                allow_internet: true,
            },
            display: DisplayConfig {
                width: 1440,
                height: 900,
                gpu_acceleration: None,
            },
            cvmfs: CvmfsConfig {
                enabled: true,
                mirror: None,
                cache_limit_bytes: Some(5 << 30),
            },
            jupyter: Some(JupyterRequestConfig { host_port: 18888 }),
            boot_timeout_seconds: 600,
            env: Default::default(),
        };
        validate_against_openapi_schema("VMRequest", &serde_json::to_value(&vm_req).unwrap())
            .unwrap();

        let vm_acc = client.create_vm(&vm_req).unwrap();
        validate_against_openapi_schema("Acceptance", &serde_json::to_value(&vm_acc).unwrap())
            .unwrap();
        let vm_done = client
            .poll_operation(&vm_acc.operation_id, |op| {
                validate_against_openapi_schema("Operation", &serde_json::to_value(op).unwrap())
                    .unwrap();
            })
            .unwrap();
        assert_eq!(vm_done.state, OperationState::Succeeded);

        let glass_req = GlassRequest {
            focus_if_open: Some(true),
            ..Default::default()
        };
        validate_against_openapi_schema("GlassRequest", &serde_json::to_value(&glass_req).unwrap())
            .unwrap();
        let glass_acc = client.open_glass("vm_1", &glass_req).unwrap();
        validate_against_openapi_schema("Acceptance", &serde_json::to_value(&glass_acc).unwrap())
            .unwrap();
        let glass_done = client
            .poll_operation(&glass_acc.operation_id, |op| {
                validate_against_openapi_schema("Operation", &serde_json::to_value(op).unwrap())
                    .unwrap();
            })
            .unwrap();
        assert_eq!(glass_done.state, OperationState::Succeeded);

        let timeout_req = TimeoutRequest {
            timeout_seconds: 30,
        };
        validate_against_openapi_schema(
            "TimeoutRequest",
            &serde_json::to_value(&timeout_req).unwrap(),
        )
        .unwrap();
        let shut = client.shutdown(30).unwrap();
        validate_against_openapi_schema("Shutdown", &serde_json::to_value(&shut).unwrap()).unwrap();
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
    fn t1_protocol_virtualization_denied_and_error_envelope_match_openapi() {
        let server = FakeNdappxServer::start(FakeScenario::VirtualizationDenied);
        let client = NdappxClient::new(server.connection.clone());
        let virt = client.virtualization().unwrap();
        validate_against_openapi_schema("Virtualization", &serde_json::to_value(&virt).unwrap())
            .unwrap();
        assert!(!virt.accessible);
        assert_eq!(
            virt.reason.as_ref().map(|r| r.code.as_str()),
            Some("permission_denied")
        );

        let err_val: Value =
            serde_json::from_str(&error_envelope("unauthorized", "bad token", false)).unwrap();
        validate_against_openapi_schema("ErrorResponse", &err_val).unwrap();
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
