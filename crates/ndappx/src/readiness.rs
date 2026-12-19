use std::io::Read;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use sciget_core::SecretToken;
use serde::Deserialize;
use thiserror::Error;
use url::Url;

pub const MAX_READY_LINE_BYTES: usize = 16 * 1024;
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReadyError {
    #[error("timed out after {0:?} waiting for NeurodeskAppX ready record")]
    Timeout(Duration),
    #[error("ready record exceeded {MAX_READY_LINE_BYTES} bytes")]
    TooLarge,
    #[error("child closed stdout before emitting a ready record")]
    UnexpectedEof,
    #[error("I/O error reading ready record: {0}")]
    Io(String),
    #[error("invalid ready JSON: {0}")]
    InvalidJson(String),
    #[error("unexpected event '{0}' (expected 'ready')")]
    UnexpectedEvent(String),
    #[error("unsupported protocol '{0}' (expected 'ndappx')")]
    UnsupportedProtocol(String),
    #[error("unsupported api_version {0} (expected 1)")]
    UnsupportedApiVersion(u32),
    #[error("ready PID {reported} did not match spawned child PID {expected}")]
    PidMismatch { expected: u32, reported: u32 },
    #[error("invalid loopback base_url: {0}")]
    InvalidBaseUrl(String),
    #[error("invalid bearer token")]
    InvalidToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyConnection {
    pub base_url: String,
    pub host_header: String,
    pub port: u16,
    pub pid: u32,
    pub token: SecretToken,
}

#[derive(Debug, Deserialize)]
struct RawReadyRecord {
    event: String,
    protocol: String,
    api_version: u32,
    base_url: String,
    token: String,
    pid: u32,
}

/// Reads a single newline-delimited readiness line from stdout, tolerating
/// arbitrary byte fragmentation while capping memory at 16 KiB.
pub fn read_ready_from_stream<R: Read>(
    mut reader: R,
    expected_pid: Option<u32>,
) -> Result<ReadyConnection, ReadyError> {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Err(ReadyError::UnexpectedEof),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_READY_LINE_BYTES {
                    return Err(ReadyError::TooLarge);
                }
                buf.push(byte[0]);
            }
            Err(err) => return Err(ReadyError::Io(err.to_string())),
        }
    }
    let line = std::str::from_utf8(&buf).map_err(|e| ReadyError::InvalidJson(e.to_string()))?;
    parse_ready_line(line.trim_end_matches('\r'), expected_pid)
}

/// Reads a readiness record from `reader` on a helper thread with a strict deadline so a
/// stalled sidecar cannot hang the caller indefinitely.
pub fn read_ready_from_stream_timeout<R: Read + Send + 'static>(
    reader: R,
    expected_pid: Option<u32>,
    timeout: Duration,
) -> Result<ReadyConnection, ReadyError> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("ndappx-ready".into())
        .spawn(move || {
            let res = read_ready_from_stream(reader, expected_pid);
            let _ = tx.send(res);
        })
        .map_err(|e| ReadyError::Io(e.to_string()))?;

    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(ReadyError::Timeout(timeout)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ReadyError::UnexpectedEof),
    }
}

/// Validates a parsed readiness line strictly against `docs/headless.md`.
pub fn parse_ready_line(
    line: &str,
    expected_pid: Option<u32>,
) -> Result<ReadyConnection, ReadyError> {
    if line.len() > MAX_READY_LINE_BYTES {
        return Err(ReadyError::TooLarge);
    }
    let raw: RawReadyRecord =
        serde_json::from_str(line).map_err(|e| ReadyError::InvalidJson(e.to_string()))?;
    if raw.event != "ready" {
        return Err(ReadyError::UnexpectedEvent(raw.event));
    }
    if raw.protocol != "ndappx" {
        return Err(ReadyError::UnsupportedProtocol(raw.protocol));
    }
    if raw.api_version != 1 {
        return Err(ReadyError::UnsupportedApiVersion(raw.api_version));
    }
    if let Some(expected) = expected_pid
        && raw.pid != expected
    {
        return Err(ReadyError::PidMismatch {
            expected,
            reported: raw.pid,
        });
    }

    let parsed = Url::parse(&raw.base_url)
        .map_err(|_| ReadyError::InvalidBaseUrl(raw.base_url.clone()))?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ReadyError::InvalidBaseUrl(raw.base_url));
    }
    let port = parsed
        .port()
        .ok_or_else(|| ReadyError::InvalidBaseUrl(raw.base_url.clone()))?;
    let token = SecretToken::parse_ndappx_bearer(&raw.token).map_err(|_| ReadyError::InvalidToken)?;

    Ok(ReadyConnection {
        base_url: format!("http://127.0.0.1:{port}"),
        host_header: format!("127.0.0.1:{port}"),
        port,
        pid: raw.pid,
        token,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;

    struct FragmentedReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl Read for FragmentedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let take = buf.len().min(3).min(self.data.len() - self.pos);
            buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
    }

    fn valid_token() -> String {
        URL_SAFE_NO_PAD.encode([42u8; 32])
    }

    #[test]
    fn reads_fragmented_ready_record_and_validates_fields() {
        let tok = valid_token();
        let raw = format!(
            r#"{{"event":"ready","protocol":"ndappx","api_version":1,"base_url":"http://127.0.0.1:49152","token":"{tok}","pid":777}}"#
        );
        let with_nl = format!("{raw}\n");
        let conn = read_ready_from_stream(
            FragmentedReader {
                data: with_nl.as_bytes(),
                pos: 0,
            },
            Some(777),
        )
        .unwrap();
        assert_eq!(conn.port, 49152);
        assert_eq!(conn.host_header, "127.0.0.1:49152");
        assert_eq!(conn.token.expose(), tok);
    }

    #[test]
    fn rejects_non_loopback_host_and_pid_mismatch() {
        let tok = valid_token();
        let bad_host = format!(
            r#"{{"event":"ready","protocol":"ndappx","api_version":1,"base_url":"http://localhost:49152","token":"{tok}","pid":777}}"#
        );
        assert!(matches!(
            parse_ready_line(&bad_host, Some(777)),
            Err(ReadyError::InvalidBaseUrl(_))
        ));

        let bad_pid = format!(
            r#"{{"event":"ready","protocol":"ndappx","api_version":1,"base_url":"http://127.0.0.1:49152","token":"{tok}","pid":778}}"#
        );
        assert_eq!(
            parse_ready_line(&bad_pid, Some(777)),
            Err(ReadyError::PidMismatch {
                expected: 777,
                reported: 778
            })
        );
    }
}
