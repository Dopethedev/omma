//! Minimal, secure Streamable HTTP transport for the OMMA MCP server.
//!
//! Bridges HTTP/1.1 `POST /mcp` (and `DELETE /mcp`, `GET /health`) directly
//! onto `rmcp::serve_server` via `tokio::io::duplex` — zero extra HTTP crate
//! dependencies. Enforces loopback `Origin` validation to prevent DNS-rebinding
//! attacks from browsers.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::mcp::OmmaServer;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_SESSIONS: usize = 64;
const SESSION_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
const IO_TIMEOUT: Duration = Duration::from_secs(60);

struct HttpSession {
    tx: tokio::io::WriteHalf<DuplexStream>,
    rx: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    last_used: Instant,
}

type SessionMap = Arc<Mutex<HashMap<String, Arc<Mutex<HttpSession>>>>>;

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn serve(config: Config, addr: &str) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| Error::Mcp(format!("cannot start runtime: {err}")))?;
    runtime.block_on(serve_async(config, addr))
}

pub async fn serve_async(config: Config, addr: &str) -> Result<()> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| Error::Mcp(format!("cannot bind HTTP MCP listener on {addr}: {err}")))?;
    serve_on_listener(config, listener).await
}

/// Run the Streamable HTTP server on an already-bound listener (also used by tests).
pub async fn serve_on_listener(config: Config, listener: TcpListener) -> Result<()> {
    let local_addr = listener
        .local_addr()
        .map_err(|err| Error::Mcp(format!("cannot inspect listener address: {err}")))?;
    eprintln!("omma mcp: listening on http://{local_addr}/mcp");

    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|err| Error::Mcp(format!("accept failed: {err}")))?;
        let config = config.clone();
        let sessions = Arc::clone(&sessions);
        tokio::spawn(async move {
            let _ = handle_connection(stream, config, sessions).await;
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    config: Config,
    sessions: SessionMap,
) -> Result<()> {
    let request = match tokio::time::timeout(IO_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(Some(req))) => req,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err((status, msg))) => {
            write_response(
                &mut stream,
                status,
                "text/plain; charset=utf-8",
                None,
                msg.as_bytes(),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            write_response(
                &mut stream,
                408,
                "text/plain; charset=utf-8",
                None,
                b"request timeout",
            )
            .await;
            return Ok(());
        }
    };

    // Guard against browser DNS-rebinding attacks: if an Origin header is
    // supplied, only loopback origins are permitted.
    if let Some(origin) = request.header("origin")
        && !is_loopback_origin(origin)
    {
        write_response(
            &mut stream,
            403,
            "application/json",
            None,
            br#"{"error":"forbidden origin"}"#,
        )
        .await;
        return Ok(());
    }

    let path = request.path.split('?').next().unwrap_or(&request.path);
    match (request.method.as_str(), path) {
        ("GET", "/health") => {
            let body = serde_json::json!({
                "status": "ok",
                "tool": "omma",
                "version": env!("CARGO_PKG_VERSION"),
                "transport": "streamable-http",
            })
            .to_string();
            write_response(&mut stream, 200, "application/json", None, body.as_bytes()).await;
            Ok(())
        }
        ("DELETE", "/mcp" | "/") => {
            if let Some(id) = request.header("mcp-session-id") {
                sessions.lock().await.remove(id);
            }
            write_response(&mut stream, 204, "text/plain", None, b"").await;
            Ok(())
        }
        ("POST", "/mcp" | "/") => {
            handle_mcp_post(&mut stream, request, config, sessions).await;
            Ok(())
        }
        (_, "/mcp" | "/") => {
            write_response(
                &mut stream,
                405,
                "text/plain; charset=utf-8",
                None,
                b"method not allowed; use POST or DELETE",
            )
            .await;
            Ok(())
        }
        _ => {
            write_response(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                None,
                b"not found",
            )
            .await;
            Ok(())
        }
    }
}

async fn handle_mcp_post(
    stream: &mut TcpStream,
    request: HttpRequest,
    config: Config,
    sessions: SessionMap,
) {
    let payload: serde_json::Value = match serde_json::from_slice(&request.body) {
        Ok(val) => val,
        Err(err) => {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("parse error: {err}") }
            })
            .to_string();
            write_response(stream, 400, "application/json", None, body.as_bytes()).await;
            return;
        }
    };

    let method = payload.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let request_id = payload.get("id").cloned();
    let wants_sse = request
        .header("accept")
        .is_some_and(|a| a.to_ascii_lowercase().contains("text/event-stream"));

    // Resolve or create session.
    let (session_id, session_arc) = if method == "initialize" {
        prune_idle_sessions(&sessions).await;
        let count = sessions.lock().await.len();
        if count >= MAX_SESSIONS {
            write_response(
                stream,
                503,
                "application/json",
                None,
                br#"{"error":"too many active MCP sessions"}"#,
            )
            .await;
            return;
        }
        let id = new_session_id();
        let session = spawn_session(config);
        let arc = Arc::new(Mutex::new(session));
        sessions.lock().await.insert(id.clone(), Arc::clone(&arc));
        (id, arc)
    } else {
        let Some(id) = request.header("mcp-session-id").map(str::to_string) else {
            write_response(
                stream,
                400,
                "application/json",
                None,
                br#"{"error":"missing Mcp-Session-Id header; call initialize first"}"#,
            )
            .await;
            return;
        };
        let found = sessions.lock().await.get(&id).cloned();
        match found {
            Some(arc) => (id, arc),
            None => {
                write_response(
                    stream,
                    404,
                    "application/json",
                    None,
                    br#"{"error":"unknown or expired MCP session"}"#,
                )
                .await;
                return;
            }
        }
    };

    let mut line = match serde_json::to_string(&payload) {
        Ok(s) => s,
        Err(_) => {
            write_response(stream, 500, "application/json", None, b"{}").await;
            return;
        }
    };
    line.push('\n');

    let mut session = session_arc.lock().await;
    session.last_used = Instant::now();

    if session.tx.write_all(line.as_bytes()).await.is_err() || session.tx.flush().await.is_err() {
        drop(session);
        sessions.lock().await.remove(&session_id);
        write_response(
            stream,
            500,
            "application/json",
            None,
            br#"{"error":"MCP session closed"}"#,
        )
        .await;
        return;
    }

    // Notifications (no `id`) receive 202 Accepted without waiting for a reply.
    let Some(expected_id) = request_id else {
        write_response(stream, 202, "application/json", Some(&session_id), b"").await;
        return;
    };

    // Read JSON-RPC frames until the response matching `expected_id` arrives.
    let mut frames: Vec<String> = Vec::new();
    let final_frame = loop {
        let mut buf = String::new();
        match tokio::time::timeout(Duration::from_secs(300), session.rx.read_line(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                drop(session);
                sessions.lock().await.remove(&session_id);
                write_response(
                    stream,
                    500,
                    "application/json",
                    None,
                    br#"{"error":"MCP session terminated unexpectedly"}"#,
                )
                .await;
                return;
            }
            Err(_) => {
                write_response(
                    stream,
                    504,
                    "application/json",
                    Some(&session_id),
                    br#"{"error":"MCP request timed out"}"#,
                )
                .await;
                return;
            }
            Ok(Ok(_)) => {
                let trimmed = buf.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: serde_json::Value = match serde_json::from_str(&trimmed) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if parsed.get("id") == Some(&expected_id) {
                    break trimmed;
                }
                frames.push(trimmed);
            }
        }
    };

    if wants_sse && !frames.is_empty() {
        let mut sse = String::new();
        for note in frames {
            sse.push_str("event: message\ndata: ");
            sse.push_str(&note);
            sse.push_str("\n\n");
        }
        sse.push_str("event: message\ndata: ");
        sse.push_str(&final_frame);
        sse.push_str("\n\n");
        write_response(
            stream,
            200,
            "text/event-stream",
            Some(&session_id),
            sse.as_bytes(),
        )
        .await;
    } else {
        write_response(
            stream,
            200,
            "application/json",
            Some(&session_id),
            final_frame.as_bytes(),
        )
        .await;
    }
}

fn spawn_session(config: Config) -> HttpSession {
    let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
    let (client_rx, client_tx) = tokio::io::split(client_stream);
    tokio::spawn(async move {
        if let Ok(running) = rmcp::serve_server(OmmaServer::new(config), server_stream).await {
            let _ = running.waiting().await;
        }
    });
    HttpSession {
        tx: client_tx,
        rx: BufReader::new(client_rx),
        last_used: Instant::now(),
    }
}

async fn prune_idle_sessions(sessions: &SessionMap) {
    let now = Instant::now();
    let mut map = sessions.lock().await;
    let mut stale = Vec::new();
    for (id, arc) in map.iter() {
        if let Ok(guard) = arc.try_lock()
            && now.duration_since(guard.last_used) > SESSION_IDLE_TTL
        {
            stale.push(id.clone());
        }
    }
    for id in stale {
        map.remove(&id);
    }
}

fn new_session_id() -> String {
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u128(nanos ^ 0x9e37_79b9_7f4a_7c15);
    h2.write_u64(seq.wrapping_mul(0x517c_c1b7_2722_0a95));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn is_loopback_origin(origin: &str) -> bool {
    let raw = origin.trim();
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    crate::vision::is_loopback(authority)
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<Option<HttpRequest>, (u16, String)> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err((431, "request headers too large".to_string()));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|err| (400, format!("read error: {err}")))?;
        if n == 0 {
            if raw.is_empty() {
                return Ok(None);
            }
            return Err((400, "unexpected EOF in HTTP headers".to_string()));
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &raw[..header_end];
    let header_text = std::str::from_utf8(header_bytes)
        .map_err(|_| (400, "non-UTF-8 HTTP headers".to_string()))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_string()))?
        .to_string();
    let path = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP path".to_string()))?
        .to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let mut body = raw[header_end + 4..].to_vec();
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    if is_chunked {
        let decoded = read_chunked_body(stream, body).await?;
        body = decoded;
    } else if let Some(len_str) = headers.get("content-length") {
        let content_length: usize = len_str
            .parse()
            .map_err(|_| (400, "invalid Content-Length".to_string()))?;
        if content_length > MAX_BODY_BYTES {
            return Err((413, "request body exceeds 64 MiB limit".to_string()));
        }
        while body.len() < content_length {
            let need = content_length - body.len();
            let mut buf = vec![0u8; need.min(16384)];
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|err| (400, format!("body read error: {err}")))?;
            if n == 0 {
                return Err((400, "unexpected EOF in HTTP body".to_string()));
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(content_length);
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
) -> std::result::Result<Vec<u8>, (u16, String)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        while !buf[cursor..].windows(2).any(|w| w == b"\r\n") {
            let mut tmp = [0u8; 4096];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|err| (400, format!("chunk read error: {err}")))?;
            if n == 0 {
                return Err((400, "unexpected EOF in chunked body".to_string()));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let rel = buf[cursor..].windows(2).position(|w| w == b"\r\n").unwrap();
        let size_line = std::str::from_utf8(&buf[cursor..cursor + rel])
            .map_err(|_| (400, "invalid chunk size".to_string()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len =
            usize::from_str_radix(size_hex, 16).map_err(|_| (400, "bad chunk size".to_string()))?;
        cursor += rel + 2;
        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err((413, "chunked request body exceeds 64 MiB limit".to_string()));
        }
        while buf.len() - cursor < chunk_len + 2 {
            let mut tmp = [0u8; 4096];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|err| (400, format!("chunk payload read error: {err}")))?;
            if n == 0 {
                return Err((400, "unexpected EOF in chunk payload".to_string()));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }
    Ok(out)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    session_id: Option<&str>,
    body: &[u8],
) {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(id) = session_id {
        head.push_str(&format!("Mcp-Session-Id: {id}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.flush().await;
}
