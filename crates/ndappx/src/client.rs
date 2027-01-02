use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use uuid::Uuid;

use crate::readiness::ReadyConnection;
use crate::types::{
    AcceptanceResponse, ApiErrorBody, CreateVmRequest, ErrorResponse, GlassRequest, InfoResponse,
    OperationResponse, PullRequest, ShutdownResponse, TimeoutRequest, VirtualizationResponse,
    VmStatusResponse,
};

/// Largest response body accepted from `NeurodeskAppX --headless`.
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("HTTP transport error: {0}")]
    Transport(String),
    #[error("API error ({status}): {code} — {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
        retryable: bool,
    },
    #[error("shutdown timed out (504); backend still owns the VM")]
    ShutdownTimeout,
    #[error("response Location header '{location}' did not match operation '{op_id}'")]
    InvalidLocation { location: String, op_id: String },
    #[error("JSON decode error: {0}")]
    Decode(String),
}

/// Blocking loopback HTTP client for `NeurodeskAppX --headless`.
/// Proxies and redirects are explicitly disabled per `docs/headless.md`.
#[derive(Debug)]
pub struct NdappxClient {
    conn: ReadyConnection,
    agent: ureq::Agent,
    poll_interval: Duration,
}

impl NdappxClient {
    pub fn new(conn: ReadyConnection) -> Self {
        Self::with_poll_interval(conn, Duration::from_millis(500))
    }

    pub fn with_poll_interval(conn: ReadyConnection, poll_interval: Duration) -> Self {
        Self {
            conn,
            agent: build_agent(Duration::from_secs(60)),
            poll_interval,
        }
    }

    pub fn info(&self) -> Result<InfoResponse, ClientError> {
        self.get_json("/v1/info")
    }

    pub fn virtualization(&self) -> Result<VirtualizationResponse, ClientError> {
        self.get_json("/v1/virtualization")
    }

    pub fn pull_image(&self, req: &PullRequest) -> Result<AcceptanceResponse, ClientError> {
        let key = Uuid::new_v4().to_string();
        self.post_accepted("/v1/images/pull", req, &key)
    }

    pub fn create_vm(&self, req: &CreateVmRequest) -> Result<AcceptanceResponse, ClientError> {
        let key = Uuid::new_v4().to_string();
        self.post_accepted("/v1/vms", req, &key)
    }

    pub fn vm_status(&self, vm_id: &str) -> Result<VmStatusResponse, ClientError> {
        self.get_json(&format!("/v1/vms/{vm_id}"))
    }

    pub fn diagnostics(&self, vm_id: &str) -> Result<serde_json::Value, ClientError> {
        self.get_json(&format!("/v1/vms/{vm_id}/diagnostics"))
    }

    pub fn open_glass(
        &self,
        vm_id: &str,
        req: &GlassRequest,
    ) -> Result<AcceptanceResponse, ClientError> {
        let key = Uuid::new_v4().to_string();
        self.post_accepted(&format!("/v1/vms/{vm_id}/glass"), req, &key)
    }

    pub fn stop_vm(
        &self,
        vm_id: &str,
        timeout_seconds: u32,
    ) -> Result<AcceptanceResponse, ClientError> {
        let key = Uuid::new_v4().to_string();
        let req = TimeoutRequest {
            timeout_seconds: timeout_seconds.clamp(1, 300),
        };
        self.post_accepted(&format!("/v1/vms/{vm_id}/stop"), &req, &key)
    }

    pub fn get_operation(&self, operation_id: &str) -> Result<OperationResponse, ClientError> {
        self.get_json(&format!("/v1/operations/{operation_id}"))
    }

    pub fn poll_operation(
        &self,
        operation_id: &str,
        mut on_update: impl FnMut(&OperationResponse),
    ) -> Result<OperationResponse, ClientError> {
        self.poll_operation_until(operation_id, |op| {
            on_update(op);
            true
        })
        .map(|opt| opt.expect("unconditional poller always returns terminal op"))
    }

    /// Polls `operation_id` every `poll_interval` until it reaches a terminal state or
    /// `on_update` returns `false` (indicating caller-side cancellation).
    pub fn poll_operation_until(
        &self,
        operation_id: &str,
        mut on_update: impl FnMut(&OperationResponse) -> bool,
    ) -> Result<Option<OperationResponse>, ClientError> {
        loop {
            let op = self.get_operation(operation_id)?;
            let keep_polling = on_update(&op);
            if op.state.is_terminal() {
                return Ok(Some(op));
            }
            if !keep_polling {
                return Ok(None);
            }
            thread::sleep(self.poll_interval);
        }
    }

    /// Requests graceful shutdown with a per-request HTTP timeout strictly larger than the
    /// requested server `timeout_seconds` so the client never times out ahead of a `504`.
    pub fn shutdown(&self, timeout_seconds: u32) -> Result<ShutdownResponse, ClientError> {
        let clamped = timeout_seconds.clamp(1, 300);
        let key = Uuid::new_v4().to_string();
        let req = TimeoutRequest {
            timeout_seconds: clamped,
        };
        let url = format!("{}/v1/shutdown", self.conn.base_url);
        let agent = build_agent(Duration::from_secs(u64::from(clamped) + 15));
        let mut resp = agent
            .post(&url)
            .header("Host", &self.conn.host_header)
            .header(
                "Authorization",
                &format!("Bearer {}", self.conn.token.expose()),
            )
            .header("Idempotency-Key", &key)
            .send_json(&req)
            .map_err(|e| ClientError::Transport(e.to_string()))?;

        let status = resp.status().as_u16();
        if status == 504 {
            return Err(ClientError::ShutdownTimeout);
        }
        decode_response(status, resp.body_mut())
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let url = format!("{}{path}", self.conn.base_url);
        let mut resp = self
            .agent
            .get(&url)
            .header("Host", &self.conn.host_header)
            .header(
                "Authorization",
                &format!("Bearer {}", self.conn.token.expose()),
            )
            .call()
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        decode_response(status, resp.body_mut())
    }

    fn post_accepted<B: Serialize>(
        &self,
        path: &str,
        body: &B,
        idempotency_key: &str,
    ) -> Result<AcceptanceResponse, ClientError> {
        let url = format!("{}{path}", self.conn.base_url);
        let mut resp = self
            .agent
            .post(&url)
            .header("Host", &self.conn.host_header)
            .header(
                "Authorization",
                &format!("Bearer {}", self.conn.token.expose()),
            )
            .header("Idempotency-Key", idempotency_key)
            .send_json(body)
            .map_err(|e| ClientError::Transport(e.to_string()))?;

        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let accepted: AcceptanceResponse = decode_response(status, resp.body_mut())?;
        if status == 202
            && let Some(loc) = location
        {
            let expected = format!("/v1/operations/{}", accepted.operation_id);
            if loc != expected {
                return Err(ClientError::InvalidLocation {
                    location: loc,
                    op_id: accepted.operation_id,
                });
            }
        }
        Ok(accepted)
    }
}

fn build_agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build();
    ureq::Agent::new_with_config(config)
}

fn decode_response<T: DeserializeOwned>(
    status: u16,
    body: &mut ureq::Body,
) -> Result<T, ClientError> {
    let text = body
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .read_to_string()
        .map_err(|e| ClientError::Transport(e.to_string()))?;
    if (200..300).contains(&status) {
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(e.to_string()))
    } else if let Ok(env) = serde_json::from_str::<ErrorResponse>(&text) {
        Err(ClientError::Api {
            status,
            code: env.error.code,
            message: env.error.message,
            retryable: env.error.retryable,
        })
    } else if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
        Err(ClientError::Api {
            status,
            code: err.code,
            message: err.message,
            retryable: err.retryable,
        })
    } else {
        Err(ClientError::Api {
            status,
            code: format!("http_{status}"),
            message: text,
            retryable: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sciget_core::SecretToken;

    use super::*;

    /// Requests diagnostics from a loopback server answering with a JSON string of `body_len` bytes.
    fn fetch_body_of(body_len: usize) -> Result<serde_json::Value, ClientError> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let body = format!("\"{}\"", "a".repeat(body_len - 2));
            // The client may hang up early once the limit is exceeded.
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n{body}"
            );
        });
        let client = NdappxClient::new(ReadyConnection {
            base_url: format!("http://127.0.0.1:{port}"),
            host_header: format!("127.0.0.1:{port}"),
            port,
            pid: std::process::id(),
            token: SecretToken::parse_ndappx_bearer(&URL_SAFE_NO_PAD.encode([5u8; 32])).unwrap(),
        });
        let result = client.diagnostics("vm_1");
        drop(client);
        server.join().unwrap();
        result
    }

    #[test]
    fn response_bodies_are_capped() {
        let max = MAX_RESPONSE_BYTES as usize;
        let accepted = fetch_body_of(max - 1024).unwrap();
        assert_eq!(accepted.as_str().unwrap().len(), max - 1024 - 2);
        assert!(matches!(
            fetch_body_of(max + 1024),
            Err(ClientError::Transport(_))
        ));
    }
}
