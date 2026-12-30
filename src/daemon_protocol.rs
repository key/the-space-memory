use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ipc::{read_message, write_message};

/// What to re-index.
///
/// `All` is equivalent to `Fts` followed by `Vectors`, in that order.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReindexKind {
    All,
    Fts,
    Vectors,
}

impl std::fmt::Display for ReindexKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReindexKind::All => write!(f, "all"),
            ReindexKind::Fts => write!(f, "fts"),
            ReindexKind::Vectors => write!(f, "vectors"),
        }
    }
}

/// Request from tsm CLI to tsmd daemon.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum DaemonRequest {
    Search {
        query: String,
        top_k: usize,
        format: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        include_content: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recent: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        year: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        fallback: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        paths: Option<Vec<String>>,
    },
    Index {
        files: Vec<String>,
    },
    IngestSession {
        session_file: String,
    },
    Doctor {
        format: String,
    },
    Status,
    VectorFill {
        batch_size: usize,
    },
    DictUpdate {
        threshold: i64,
        apply: bool,
    },
    ImportWordnet {
        wordnet_db: String,
    },
    Reindex {
        kind: ReindexKind,
    },
    Rebuild,
    Reload,
    Shutdown,
    Ping,
}

impl DaemonRequest {
    /// Whether the daemon serves this request without writing to the DB.
    ///
    /// Drives connection routing in `tsmd`: `true` → read-only pool, `false` →
    /// writer. The match is exhaustive (no wildcard) on purpose: adding a new
    /// variant fails to compile until it is explicitly classified, so a new
    /// read request can never silently route onto the writer and freeze again.
    ///
    /// INVARIANT: a `true` classification means the daemon's handler for this
    /// request issues NO DB write on the serving connection — reads run on a
    /// `query_only` reader connection, so any write would fail `SQLITE_READONLY`.
    /// If a handler classified `true` ever needs to write (including indirect
    /// side effects like dictionary-candidate harvesting), route that write onto
    /// the daemon's shared writer after the response (as the search path does via
    /// `tsmd::backfill_logic::harvest_query_candidates`) rather than reclassifying the
    /// request as a write.
    pub fn is_read_only(&self) -> bool {
        match self {
            // Genuine reads.
            DaemonRequest::Search { .. }
            | DaemonRequest::Doctor { .. }
            | DaemonRequest::Status
            | DaemonRequest::Ping => true,
            // No DB access on the daemon path (flag flip / refused-while-active).
            // These reach a pooled `query_only` reader: their handlers must stay
            // write-free (see the INVARIANT above) or be routed to a writer.
            DaemonRequest::Shutdown | DaemonRequest::Rebuild | DaemonRequest::DictUpdate { .. } => {
                true
            }
            // Writes.
            DaemonRequest::Index { .. }
            | DaemonRequest::IngestSession { .. }
            | DaemonRequest::VectorFill { .. }
            | DaemonRequest::ImportWordnet { .. } => false,
            // Intercepted by handle_client before classification; write/control class.
            DaemonRequest::Reindex { .. } | DaemonRequest::Reload => false,
        }
    }
}

/// Response from tsmd daemon to tsm CLI.
#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl DaemonResponse {
    pub fn success(payload: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            payload: Some(payload),
        }
    }

    pub fn success_empty() -> Self {
        Self {
            ok: true,
            error: None,
            payload: None,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            payload: None,
        }
    }
}

// ─── Heartbeats ───────────────────────────────────────────────────

/// How long the client waits without receiving anything before giving up.
/// Every frame from the daemon, heartbeats included, restarts the wait.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);

/// How often the daemon reports that a write request is still running. Must
/// stay well below [`RESPONSE_TIMEOUT`].
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Sent by the daemon, zero or more times, ahead of the final response to a
/// long-running request.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    pub elapsed_secs: u64,
    /// `(current, total)` files, once the request has reported any.
    pub progress: Option<(usize, usize)>,
}

/// Any message the daemon sends to a client.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum ServerFrame {
    Heartbeat { heartbeat: Heartbeat },
    Response(DaemonResponse),
}

/// The daemon sent nothing for the whole timeout.
#[derive(Debug)]
pub struct ResponseTimeout {
    timeout: Duration,
    long_running: bool,
}

impl std::fmt::Display for ResponseTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secs = self.timeout.as_secs();
        write!(f, "Timed out: tsmd sent nothing for {secs}s. ")?;
        if self.long_running {
            write!(
                f,
                "It may still be processing the request in the background; \
                 re-running the command is safe and continues from what is already done.\n\
                 If this keeps happening (e.g. right after upgrading tsm), run `tsm restart`."
            )
        } else {
            write!(
                f,
                "The daemon may be hung. Run `tsm restart` and try again."
            )
        }
    }
}

impl std::error::Error for ResponseTimeout {}

// ─── Client helpers ───────────────────────────────────────────────

/// Send a request to the daemon and wait for a response.
pub fn send_request(socket: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    send_request_with_progress(socket, req, &mut |_| {})
}

/// [`send_request`], calling `on_heartbeat` for each heartbeat received.
pub fn send_request_with_progress(
    socket: &Path,
    req: &DaemonRequest,
    on_heartbeat: &mut dyn FnMut(&Heartbeat),
) -> Result<DaemonResponse> {
    let mut stream =
        UnixStream::connect(socket).context("Failed to connect to tsmd. Is it running?")?;
    exchange(&mut stream, req, RESPONSE_TIMEOUT, on_heartbeat)
}

/// Try to send a request to the daemon, with transparent fallback.
///
/// Returns `None` if the daemon is not running (socket absent or connection refused).
/// Returns `Some(Ok(resp))` on successful communication.
/// Returns `Some(Err(e))` on protocol-level errors.
pub fn try_send_request(socket: &Path, req: &DaemonRequest) -> Option<Result<DaemonResponse>> {
    try_send_request_with_progress(socket, req, &mut |_| {})
}

/// [`try_send_request`], calling `on_heartbeat` for each heartbeat received.
pub fn try_send_request_with_progress(
    socket: &Path,
    req: &DaemonRequest,
    on_heartbeat: &mut dyn FnMut(&Heartbeat),
) -> Option<Result<DaemonResponse>> {
    if !socket.exists() {
        return None;
    }
    // An error here is a stale socket or a refused connection.
    let mut stream = UnixStream::connect(socket).ok()?;
    Some(exchange(&mut stream, req, RESPONSE_TIMEOUT, on_heartbeat))
}

/// Write `req` and read frames until the final response arrives. `timeout`
/// bounds the silence between frames, not the total duration.
fn exchange(
    stream: &mut UnixStream,
    req: &DaemonRequest,
    timeout: Duration,
    on_heartbeat: &mut dyn FnMut(&Heartbeat),
) -> Result<DaemonResponse> {
    stream
        .set_read_timeout(Some(timeout))
        .context("Failed to set socket read timeout")?;
    write_message(stream, &serde_json::to_vec(req)?)?;

    loop {
        let bytes = read_message(stream).map_err(|e| {
            use std::io::ErrorKind::{TimedOut, WouldBlock};
            match e.downcast_ref::<std::io::Error>().map(|io| io.kind()) {
                Some(WouldBlock | TimedOut) => ResponseTimeout {
                    timeout,
                    long_running: !req.is_read_only(),
                }
                .into(),
                _ => e,
            }
        })?;
        match serde_json::from_slice(&bytes)? {
            ServerFrame::Heartbeat { heartbeat } => on_heartbeat(&heartbeat),
            ServerFrame::Response(resp) => return Ok(resp),
        }
    }
}

// ─── Server helpers ───────────────────────────────────────────────

/// Read a request from a connected client stream.
pub fn read_request(stream: &mut UnixStream) -> Result<DaemonRequest> {
    let data = read_message(stream)?;
    let req: DaemonRequest = serde_json::from_slice(&data)?;
    Ok(req)
}

/// Write a response to a connected client stream.
pub fn write_response(stream: &mut UnixStream, resp: &DaemonResponse) -> Result<()> {
    let data = serde_json::to_vec(resp)?;
    write_message(stream, &data)?;
    Ok(())
}

/// Run `work` while sending the client a heartbeat every `interval`.
///
/// `work` receives a `(current, total)` callback whose latest value goes into
/// the following heartbeats. All heartbeats are finished by the time this
/// returns, so the caller can write the response without interleaving. An `Err`
/// means a heartbeat could not be written (typically the client went away);
/// `work` still ran to completion, but the stream is no longer usable.
pub fn with_heartbeat<T>(
    stream: &UnixStream,
    interval: Duration,
    work: impl FnOnce(&dyn Fn(usize, usize)) -> T,
) -> Result<T> {
    let started = Instant::now();
    let progress = Mutex::new(None);
    let progress = &progress;

    std::thread::scope(|scope| {
        // Dropping `stop` ends the heartbeats. That also happens when `work`
        // panics, so a crashed request can never look alive forever.
        let (stop, stopped) = channel::<()>();
        let heartbeats = scope.spawn(move || -> Result<()> {
            let mut writer = stream;
            while stopped.recv_timeout(interval) == Err(RecvTimeoutError::Timeout) {
                let heartbeat = Heartbeat {
                    elapsed_secs: started.elapsed().as_secs(),
                    progress: *progress.lock().unwrap_or_else(PoisonError::into_inner),
                };
                let frame = serde_json::to_vec(&ServerFrame::Heartbeat { heartbeat })?;
                write_message(&mut writer, &frame).context("Failed to send heartbeat")?;
            }
            Ok(())
        });

        let result = work(&|current, total| {
            *progress.lock().unwrap_or_else(PoisonError::into_inner) = Some((current, total));
        });
        drop(stop);
        heartbeats.join().expect("heartbeat thread panicked")?;
        Ok(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip_search() {
        let req = DaemonRequest::Search {
            query: "テスト".into(),
            top_k: 5,
            format: "json".into(),
            include_content: Some(3),
            after: None,
            before: Some("2026-01-01".into()),
            recent: None,
            year: None,
            fallback: None,
            paths: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::Search {
                query,
                top_k,
                include_content,
                before,
                ..
            } => {
                assert_eq!(query, "テスト");
                assert_eq!(top_k, 5);
                assert_eq!(include_content, Some(3));
                assert_eq!(before, Some("2026-01-01".into()));
            }
            _ => panic!("Expected Search variant"),
        }
    }

    #[test]
    fn serde_roundtrip_search_with_paths() {
        let req = DaemonRequest::Search {
            query: "MTG".into(),
            top_k: 5,
            format: "json".into(),
            include_content: None,
            after: None,
            before: None,
            recent: None,
            year: None,
            fallback: None,
            paths: Some(vec!["daily/".into(), "projects/".into()]),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"paths\""));
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::Search { paths, .. } => {
                assert_eq!(
                    paths,
                    Some(vec!["daily/".to_string(), "projects/".to_string()])
                );
            }
            _ => panic!("Expected Search variant"),
        }
    }

    #[test]
    fn serde_roundtrip_index() {
        let req = DaemonRequest::Index {
            files: vec!["daily/notes/test.md".into()],
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::Index { files } => {
                assert_eq!(files, vec!["daily/notes/test.md"]);
            }
            _ => panic!("Expected Index variant"),
        }
    }

    #[test]
    fn serde_roundtrip_ingest_session() {
        let req = DaemonRequest::IngestSession {
            session_file: "/tmp/session.jsonl".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::IngestSession { session_file } => {
                assert_eq!(session_file, "/tmp/session.jsonl");
            }
            _ => panic!("Expected IngestSession variant"),
        }
    }

    #[test]
    fn serde_roundtrip_doctor() {
        let req = DaemonRequest::Doctor {
            format: "json".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::Doctor { format } => assert_eq!(format, "json"),
            _ => panic!("Expected Doctor variant"),
        }
    }

    #[test]
    fn serde_roundtrip_status() {
        let req = DaemonRequest::Status;
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, DaemonRequest::Status));
    }

    #[test]
    fn serde_roundtrip_vector_fill() {
        let req = DaemonRequest::VectorFill { batch_size: 64 };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::VectorFill { batch_size } => assert_eq!(batch_size, 64),
            _ => panic!("Expected VectorFill variant"),
        }
    }

    #[test]
    fn serde_roundtrip_dict_update() {
        let req = DaemonRequest::DictUpdate {
            threshold: 10,
            apply: true,
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::DictUpdate { threshold, apply } => {
                assert_eq!(threshold, 10);
                assert!(apply);
            }
            _ => panic!("Expected DictUpdate variant"),
        }
    }

    #[test]
    fn serde_roundtrip_import_wordnet() {
        let req = DaemonRequest::ImportWordnet {
            wordnet_db: "/path/to/wnjpn.db".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        match decoded {
            DaemonRequest::ImportWordnet { wordnet_db } => {
                assert_eq!(wordnet_db, "/path/to/wnjpn.db");
            }
            _ => panic!("Expected ImportWordnet variant"),
        }
    }

    #[test]
    fn serde_roundtrip_rebuild() {
        let req = DaemonRequest::Rebuild;
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, DaemonRequest::Rebuild));
    }

    #[test]
    fn serde_roundtrip_reindex() {
        for kind in [ReindexKind::All, ReindexKind::Fts, ReindexKind::Vectors] {
            let req = DaemonRequest::Reindex { kind };
            let json = serde_json::to_string(&req).unwrap();
            let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
            match decoded {
                DaemonRequest::Reindex { kind: k } => assert_eq!(k, kind),
                _ => panic!("Expected Reindex variant"),
            }
        }
    }

    #[test]
    fn serde_roundtrip_shutdown() {
        let req = DaemonRequest::Shutdown;
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, DaemonRequest::Shutdown));
    }

    #[test]
    fn serde_roundtrip_ping() {
        let req = DaemonRequest::Ping;
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, DaemonRequest::Ping));
    }

    #[test]
    fn serde_roundtrip_reload() {
        let req = DaemonRequest::Reload;
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(decoded, DaemonRequest::Reload));
    }

    #[test]
    fn response_success() {
        let resp = DaemonResponse::success(serde_json::json!({"count": 42}));
        assert!(resp.ok);
        assert!(resp.error.is_none());
        assert_eq!(resp.payload.unwrap()["count"], 42);
    }

    #[test]
    fn response_success_empty() {
        let resp = DaemonResponse::success_empty();
        assert!(resp.ok);
        assert!(resp.error.is_none());
        assert!(resp.payload.is_none());

        // Verify JSON has no null fields
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("error"));
        assert!(!json.contains("payload"));
    }

    #[test]
    fn response_error() {
        let resp = DaemonResponse::error("something went wrong");
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap(), "something went wrong");
        assert!(resp.payload.is_none());
    }

    #[test]
    fn response_serde_roundtrip() {
        let resp = DaemonResponse::success(serde_json::json!({"results": []}));
        let json = serde_json::to_string(&resp).unwrap();
        let decoded: DaemonResponse = serde_json::from_str(&json).unwrap();
        assert!(decoded.ok);
        assert_eq!(decoded.payload.unwrap()["results"], serde_json::json!([]));
    }

    #[test]
    fn request_wire_roundtrip() {
        let req = DaemonRequest::Search {
            query: "テスト".into(),
            top_k: 5,
            format: "text".into(),
            include_content: None,
            after: None,
            before: None,
            recent: None,
            year: None,
            fallback: None,
            paths: None,
        };
        let req_bytes = serde_json::to_vec(&req).unwrap();
        let mut buf = Vec::new();
        write_message(&mut buf, &req_bytes).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded_bytes = read_message(&mut cursor).unwrap();
        let decoded: DaemonRequest = serde_json::from_slice(&decoded_bytes).unwrap();
        match decoded {
            DaemonRequest::Search { query, top_k, .. } => {
                assert_eq!(query, "テスト");
                assert_eq!(top_k, 5);
            }
            _ => panic!("Expected Search"),
        }
    }

    #[test]
    fn response_wire_roundtrip() {
        let resp = DaemonResponse::success(serde_json::json!({"status": "ok"}));
        let resp_bytes = serde_json::to_vec(&resp).unwrap();
        let mut buf = Vec::new();
        write_message(&mut buf, &resp_bytes).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded_bytes = read_message(&mut cursor).unwrap();
        let decoded: DaemonResponse = serde_json::from_slice(&decoded_bytes).unwrap();
        assert!(decoded.ok);
        assert_eq!(decoded.payload.unwrap()["status"], "ok");
    }

    #[test]
    fn invalid_json_fails_to_deserialize() {
        // Valid IPC frame but invalid JSON content
        let garbage = b"not json at all";
        let mut buf = Vec::new();
        write_message(&mut buf, garbage).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded_bytes = read_message(&mut cursor).unwrap();
        let result = serde_json::from_slice::<DaemonRequest>(&decoded_bytes);
        assert!(result.is_err());
    }

    #[test]
    fn unknown_cmd_fails_to_deserialize() {
        let unknown = serde_json::json!({"cmd": "UnknownCommand", "foo": "bar"});
        let result = serde_json::from_value::<DaemonRequest>(unknown);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_json_via_socket() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("test-invalid.sock");
        let sock_path_clone = sock_path.clone();

        let server = std::thread::spawn(move || {
            let listener = UnixListener::bind(&sock_path_clone).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            // read_request should fail on invalid JSON
            let result = read_request(&mut stream);
            assert!(result.is_err());
        });

        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Client sends garbage through the socket
        let mut client = UnixStream::connect(&sock_path).unwrap();
        write_message(&mut client, b"not valid json").unwrap();
        drop(client);

        server.join().unwrap();
    }

    #[test]
    fn try_send_request_success() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("test-try.sock");
        let sock_path_clone = sock_path.clone();

        let server = std::thread::spawn(move || {
            let listener = UnixListener::bind(&sock_path_clone).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_request(&mut stream).unwrap();
            assert!(matches!(req, DaemonRequest::Ping));
            let resp = DaemonResponse::success_empty();
            write_response(&mut stream, &resp).unwrap();
        });

        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let result = try_send_request(&sock_path, &DaemonRequest::Ping);
        assert!(result.is_some());
        let resp = result.unwrap().unwrap();
        assert!(resp.ok);

        server.join().unwrap();
    }

    #[test]
    fn try_send_request_no_socket_returns_none() {
        let result = try_send_request(
            std::path::Path::new("/tmp/nonexistent-tsm-test.sock"),
            &DaemonRequest::Ping,
        );
        assert!(result.is_none());
    }

    #[test]
    fn try_send_request_stale_socket_returns_none() {
        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("stale.sock");
        // Create a file (not a socket listener) to simulate a stale socket
        std::fs::write(&sock_path, "stale").unwrap();
        let result = try_send_request(&sock_path, &DaemonRequest::Ping);
        assert!(result.is_none());
    }

    #[test]
    fn test_read_only_requests() {
        assert!(DaemonRequest::Status.is_read_only());
        assert!(DaemonRequest::Ping.is_read_only());
        assert!(DaemonRequest::Shutdown.is_read_only());
        assert!(DaemonRequest::Doctor {
            format: "text".into()
        }
        .is_read_only());
        assert!(DaemonRequest::Search {
            query: "q".into(),
            top_k: 5,
            format: "text".into(),
            include_content: None,
            after: None,
            before: None,
            recent: None,
            year: None,
            fallback: None,
            paths: None,
        }
        .is_read_only());
        // Refused-while-active control requests touch no DB on the daemon path.
        assert!(DaemonRequest::Rebuild.is_read_only());
        assert!(DaemonRequest::DictUpdate {
            threshold: 0,
            apply: true
        }
        .is_read_only());
    }

    #[test]
    fn test_write_requests() {
        assert!(!DaemonRequest::Index { files: vec![] }.is_read_only());
        assert!(!DaemonRequest::IngestSession {
            session_file: "s".into()
        }
        .is_read_only());
        assert!(!DaemonRequest::VectorFill { batch_size: 1 }.is_read_only());
        assert!(!DaemonRequest::ImportWordnet {
            wordnet_db: "w".into()
        }
        .is_read_only());
        // Intercepted before classification; classified write/control.
        assert!(!DaemonRequest::Reindex {
            kind: ReindexKind::All
        }
        .is_read_only());
        assert!(!DaemonRequest::Reload.is_read_only());
    }

    // ── Heartbeats and timeouts ──────────────────────────────────────

    const TEST_TIMEOUT: Duration = Duration::from_millis(400);
    const TEST_INTERVAL: Duration = Duration::from_millis(40);

    fn index_req() -> DaemonRequest {
        DaemonRequest::Index { files: vec![] }
    }

    /// The reported failure: an index outlasting the read timeout must finish
    /// without a client error, and report progress on the way.
    #[test]
    fn long_request_outlives_read_timeout_and_reports_progress() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let daemon = std::thread::spawn(move || {
            read_request(&mut server).unwrap();
            let resp = with_heartbeat(&server, TEST_INTERVAL, |on_progress| {
                on_progress(3, 10);
                std::thread::sleep(TEST_TIMEOUT * 3);
                DaemonResponse::success(serde_json::json!({"indexed": 10}))
            })
            .unwrap();
            write_response(&mut server, &resp).unwrap();
        });

        let mut beats = Vec::new();
        let resp = exchange(&mut client, &index_req(), TEST_TIMEOUT, &mut |b| {
            beats.push(*b)
        })
        .unwrap();

        assert_eq!(resp.payload.unwrap()["indexed"], 10);
        assert_eq!(beats.last().unwrap().progress, Some((3, 10)));
        daemon.join().unwrap();
    }

    #[test]
    fn silent_daemon_times_out_with_actionable_message() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let err = exchange(&mut client, &index_req(), TEST_TIMEOUT, &mut |_| {}).unwrap_err();
        assert!(err.is::<ResponseTimeout>());
        let msg = err.to_string();
        assert!(msg.contains("Timed out"), "{msg}");
        assert!(msg.contains("still be processing"), "{msg}");
        assert!(msg.contains("re-running"), "{msg}");
        assert!(!msg.contains("os error"), "{msg}");
    }

    #[test]
    fn short_request_still_detects_unresponsive_daemon() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let err =
            exchange(&mut client, &DaemonRequest::Ping, TEST_TIMEOUT, &mut |_| {}).unwrap_err();
        assert!(err.is::<ResponseTimeout>());
        let msg = err.to_string();
        assert!(msg.contains("may be hung"), "{msg}");
        assert!(!msg.contains("still be processing"), "{msg}");
    }

    #[test]
    fn closed_connection_is_not_reported_as_timeout() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let daemon = std::thread::spawn(move || {
            let mut server = server;
            read_request(&mut server).unwrap();
        });
        let err = exchange(&mut client, &index_req(), TEST_TIMEOUT, &mut |_| {}).unwrap_err();
        assert!(!err.is::<ResponseTimeout>());
        daemon.join().unwrap();
    }

    #[test]
    fn fast_request_sends_no_heartbeat() {
        let (mut client, server) = UnixStream::pair().unwrap();
        assert_eq!(
            with_heartbeat(&server, HEARTBEAT_INTERVAL, |_| 7).unwrap(),
            7
        );
        drop(server);
        assert!(read_message(&mut client).is_err(), "expected plain EOF");
    }

    #[test]
    fn heartbeat_to_departed_client_fails_after_work_completes() {
        let (client, server) = UnixStream::pair().unwrap();
        drop(client);
        let mut done = false;
        let result = with_heartbeat(&server, TEST_INTERVAL, |_| {
            std::thread::sleep(TEST_INTERVAL * 5);
            done = true;
        });
        assert!(result.is_err());
        assert!(done);
    }

    #[test]
    fn heartbeats_stop_when_work_panics() {
        let (_client, server) = UnixStream::pair().unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_heartbeat::<()>(&server, TEST_INTERVAL, |_| panic!("boom"))
        }));
        assert!(outcome.is_err());
    }
}
