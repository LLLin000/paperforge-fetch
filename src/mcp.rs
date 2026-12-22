//! Native zero-dependency Model Context Protocol (MCP) JSON-RPC 2.0 server
//! supporting both `stdio` and loopback Streamable HTTP (`--http`) transports.
//!
//! Exposes PaperForge-fetch's legal, entitlement-aware academic search,
//! reference parsing, citation expansion, parallel multi-lane fetch, FSM batch
//! job control, one-shot manual unlock, session vault health, citation export,
//! PaperForge multi-format bundle export, Zotero Local API attachment, and
//! diagnostics to AI agents (Claude Code, Cursor, Antigravity, Codex, etc.).
//!
//! Protocol notes:
//! - Transports: newline-delimited (or Content-Length framed) JSON-RPC 2.0 on
//!   stdin/stdout (default), or loopback Streamable HTTP (`POST /mcp`, `GET /health`).
//!   Logs go only to stderr via `tracing`.
//! - Compliance: strictly legal sources only; never bypasses CAPTCHAs/WAFs/
//!   paywalls, never stores passwords, and never exposes raw cookies/secrets.

use crate::config::Config;
use crate::domain::{
    CacheTier, FetchOptions, Format, ManualUnlockRequest, OutcomeStatus, PaperRef, PaperResult,
    ProviderContext,
};
use crate::error::{FetchError, Result};
use crate::export::{self, CitationFormat, CitationRecord};
use crate::format_adapter::{self, ExportBundleOptions};
use crate::input_parser;
use crate::institution::{self, InstitutionClient, InstitutionMode};
use crate::ledger::Ledger;
use crate::ratelimit::RateLimiters;
use crate::router::Fetcher;
use crate::search::{self, CitationDirection, SearchQuery, SearchSort, SearchSource};
use crate::state_machine::{JobControlCommand, JobManager, LaneMask, PaperLifecycleState};
use crate::zotero::ZoteroClient;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Read as _, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const SUPPORTED_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;

/// Shared execution context for MCP tool handlers.
pub struct McpContext {
    pub config: Arc<Config>,
    pub fetcher: Arc<Fetcher>,
    pub job_manager: Arc<JobManager>,
    pub http_client: reqwest::Client,
    pub limiter: Arc<RateLimiters>,
    pub results_cache: RwLock<HashMap<String, PaperResult>>,
}

impl McpContext {
    pub fn new(config: Config, fetcher: Arc<Fetcher>) -> Result<Self> {
        let job_manager = fetcher.job_manager().clone();
        Self::with_job_manager(config, fetcher, job_manager)
    }

    pub fn with_job_manager(
        config: Config,
        fetcher: Arc<Fetcher>,
        job_manager: Arc<JobManager>,
    ) -> Result<Self> {
        let http_client = crate::http::build_client_with_config(&config)?;
        let limiter = Arc::new(RateLimiters::new(
            config.max_global_concurrency,
            config.max_host_concurrency,
            config.host_min_interval,
        ));
        Ok(Self {
            config: Arc::new(config),
            fetcher,
            job_manager,
            http_client,
            limiter,
            results_cache: RwLock::new(HashMap::new()),
        })
    }

    pub fn provider_context(&self) -> ProviderContext {
        ProviderContext {
            client: self.http_client.clone(),
            config: self.config.clone(),
            limiter: self.limiter.clone(),
        }
    }

    fn cache_results(&self, results: &[PaperResult]) {
        let mut cache = self
            .results_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        for res in results {
            let key = result_key(res);
            cache.insert(key, res.clone());
            if let Some(doi) = &res.doi {
                cache.insert(format!("doi:{}", doi.to_ascii_lowercase()), res.clone());
            }
        }
    }

    fn get_cached_result(&self, key_or_doi: &str) -> Option<PaperResult> {
        let cache = self.results_cache.read().unwrap_or_else(|e| e.into_inner());
        let normalized = key_or_doi.trim().to_ascii_lowercase();
        cache
            .get(&normalized)
            .or_else(|| cache.get(&format!("doi:{normalized}")))
            .cloned()
    }
}

/// Frame read from MCP stdin (newline-delimited JSON or LSP Content-Length framed).
enum StdinFrame {
    Line(String),
    Framed(String),
}

/// Run the stdio JSON-RPC 2.0 MCP server loop until EOF.
pub async fn run_mcp_stdio(config: Config, fetcher: Arc<Fetcher>) -> Result<()> {
    let ctx = Arc::new(McpContext::new(config, fetcher)?);
    let (tx, mut rx) = mpsc::unbounded_channel::<std::result::Result<StdinFrame, String>>();

    // Read stdin on a dedicated OS thread so we do not require tokio's `io-std`
    // feature and avoid Windows pipe blocking on the async executor.
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = std::io::BufReader::new(stdin.lock());
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(len_str) = trimmed.strip_prefix("Content-Length:") {
                        let len: usize = match len_str.trim().parse() {
                            Ok(n) => n,
                            Err(_) => {
                                let _ = tx
                                    .send(Err(format!("invalid Content-Length header: {trimmed}")));
                                break;
                            }
                        };
                        loop {
                            line.clear();
                            match reader.read_line(&mut line) {
                                Ok(0) => break,
                                Ok(_) if line.trim().is_empty() => break,
                                Ok(_) => continue,
                                Err(e) => {
                                    let _ = tx.send(Err(e.to_string()));
                                    return;
                                }
                            }
                        }
                        let mut buf = vec![0u8; len];
                        if let Err(e) = reader.read_exact(&mut buf) {
                            let _ = tx.send(Err(e.to_string()));
                            break;
                        }
                        let payload = String::from_utf8_lossy(&buf).into_owned();
                        if tx.send(Ok(StdinFrame::Framed(payload))).is_err() {
                            break;
                        }
                    } else if tx.send(Ok(StdinFrame::Line(trimmed.to_string()))).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    break;
                }
            }
        }
    });

    let (responses_tx, mut responses_rx) = mpsc::unbounded_channel::<(String, bool)>();
    let writer = tokio::spawn(async move {
        while let Some((resp, framed)) = responses_rx.recv().await {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            if framed {
                write!(out, "Content-Length: {}\r\n\r\n{}", resp.len(), resp)?;
            } else {
                writeln!(out, "{resp}")?;
            }
            out.flush()?;
        }
        Ok::<(), std::io::Error>(())
    });
    let mut requests = tokio::task::JoinSet::new();
    let mut input_error = None;

    while let Some(msg) = rx.recv().await {
        let frame = match msg {
            Ok(frame) => frame,
            Err(err) => {
                input_error = Some(FetchError::InvalidInput(err));
                break;
            }
        };
        let (payload, framed) = match frame {
            StdinFrame::Framed(payload) => (payload, true),
            StdinFrame::Line(payload) => (payload, false),
        };
        let ctx = ctx.clone();
        let responses_tx = responses_tx.clone();
        requests.spawn(async move {
            if let Some(resp) = handle_mcp_line(&payload, &ctx).await {
                let _ = responses_tx.send((resp, framed));
            }
        });
    }

    while requests.join_next().await.is_some() {}
    drop(responses_tx);
    let write_result = writer
        .await
        .map_err(|e| FetchError::InvalidInput(e.to_string()))?;
    ctx.fetcher.shutdown().await;
    if let Some(err) = input_error {
        return Err(err);
    }
    write_result?;
    Ok(())
}

/// Validate that a bind address targets loopback only (`127.0.0.1`, `::1`, or `localhost`).
pub fn validate_loopback_addr(listen_addr: &str) -> Result<String> {
    let trimmed = listen_addr.trim();
    if trimmed.is_empty() {
        return Err(FetchError::Config(
            "MCP HTTP listen address cannot be empty".into(),
        ));
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        if sock.ip().is_loopback() {
            return Ok(sock.to_string());
        }
        return Err(FetchError::Config(format!(
            "MCP HTTP server only permits loopback bind addresses (127.0.0.1, ::1, localhost); refused `{trimmed}`"
        )));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        let port: u16 = port_str
            .parse()
            .map_err(|_| FetchError::Config(format!("invalid MCP HTTP port in `{trimmed}`")))?;
        let host_clean = host.trim().trim_start_matches('[').trim_end_matches(']');
        if host_clean.eq_ignore_ascii_case("localhost") {
            return Ok(format!("127.0.0.1:{port}"));
        }
        if let Ok(ip) = host_clean.parse::<std::net::IpAddr>() {
            if ip.is_loopback() {
                return Ok(SocketAddr::new(ip, port).to_string());
            }
        }
    }
    Err(FetchError::Config(format!(
        "MCP HTTP server only permits loopback bind addresses (127.0.0.1, ::1, localhost); refused `{trimmed}`"
    )))
}

/// Run the loopback-only Streamable HTTP MCP JSON-RPC 2.0 server until Ctrl-C.
///
/// Endpoints:
/// - `POST /mcp`: JSON-RPC 2.0 request (returns `200 OK` + `application/json`) or
///   notification (returns `202 Accepted`).
/// - `GET /health`: returns `{"ok":true,"transport":"streamable_http","protocol":"2024-11-05"}`.
pub async fn run_mcp_http(config: Config, fetcher: Arc<Fetcher>, listen_addr: &str) -> Result<()> {
    let validated = validate_loopback_addr(listen_addr)?;
    let listener = TcpListener::bind(&validated).await?;
    let bound = listener.local_addr()?;
    if !bound.ip().is_loopback() {
        return Err(FetchError::Config(format!(
            "refusing non-loopback bound address {bound}"
        )));
    }
    eprintln!("paperforge-fetch mcp http listening on http://{bound}/mcp");
    let ctx = Arc::new(McpContext::new(config, fetcher)?);
    let cancel = CancellationToken::new();
    let cancel_sig = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_sig.cancel();
        }
    });
    let res = serve_mcp_http_listener(listener, ctx.clone(), cancel).await;
    ctx.fetcher.shutdown().await;
    res
}

/// Serve MCP Streamable HTTP on an already-bound loopback `TcpListener` until `cancel` fires.
pub async fn serve_mcp_http_listener(
    listener: TcpListener,
    ctx: Arc<McpContext>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _peer)) => {
                        let ctx = ctx.clone();
                        tasks.spawn(async move {
                            let _ = handle_http_connection(stream, ctx).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "mcp http accept error");
                    }
                }
            }
        }
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn handle_http_connection(mut stream: TcpStream, ctx: Arc<McpContext>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            write_http_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "application/json",
                br#"{"error":"request headers too large"}"#,
                &[],
            )
            .await?;
            return Ok(());
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &buf[..header_end];
    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_http_response(
            &mut stream,
            400,
            "Bad Request",
            "application/json",
            br#"{"error":"empty HTTP request"}"#,
            &[],
        )
        .await?;
        return Ok(());
    };
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts.next().unwrap_or("");
    let raw_target = req_parts.next().unwrap_or("");
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut origin_header: Option<String> = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let name_lc = name.trim().to_ascii_lowercase();
            let val_trim = val.trim();
            match name_lc.as_str() {
                "content-length" => {
                    if let Ok(len) = val_trim.parse::<usize>() {
                        content_length = Some(len);
                    }
                }
                "transfer-encoding" => {
                    if val_trim.to_ascii_lowercase().contains("chunked") {
                        is_chunked = true;
                    }
                }
                "origin" => {
                    origin_header = Some(val_trim.to_string());
                }
                _ => {}
            }
        }
    }

    if let Some(origin) = origin_header.as_deref() {
        if !is_loopback_origin(origin) {
            write_http_response(
                &mut stream,
                403,
                "Forbidden",
                "application/json",
                br#"{"error":"forbidden non-loopback Origin header"}"#,
                &[],
            )
            .await?;
            return Ok(());
        }
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();

    if method.eq_ignore_ascii_case("GET") && path == "/health" {
        let payload = serde_json::to_vec(&json!({
            "ok": true,
            "transport": "streamable_http",
            "protocol": SUPPORTED_PROTOCOL_VERSION,
        }))?;
        write_http_response(&mut stream, 200, "OK", "application/json", &payload, &[]).await?;
        return Ok(());
    }

    if path == "/mcp" && method.eq_ignore_ascii_case("OPTIONS") {
        write_http_response(
            &mut stream,
            204,
            "No Content",
            "text/plain",
            b"",
            &[("Allow", "POST, OPTIONS")],
        )
        .await?;
        return Ok(());
    }

    if path != "/mcp" {
        write_http_response(
            &mut stream,
            404,
            "Not Found",
            "application/json",
            br#"{"error":"not found"}"#,
            &[],
        )
        .await?;
        return Ok(());
    }

    if !method.eq_ignore_ascii_case("POST") {
        write_http_response(
            &mut stream,
            405,
            "Method Not Allowed",
            "application/json",
            br#"{"error":"method not allowed; use POST /mcp"}"#,
            &[("Allow", "POST, OPTIONS")],
        )
        .await?;
        return Ok(());
    }

    let body_bytes = if is_chunked {
        match read_chunked_body(&mut stream, body).await {
            Ok(b) => b,
            Err(msg) => {
                let err = serde_json::to_vec(&json!({"error": msg}))?;
                write_http_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "application/json",
                    &err,
                    &[],
                )
                .await?;
                return Ok(());
            }
        }
    } else if let Some(expected) = content_length {
        if expected > MAX_HTTP_BODY_BYTES {
            write_http_response(
                &mut stream,
                413,
                "Payload Too Large",
                "application/json",
                br#"{"error":"request body too large"}"#,
                &[],
            )
            .await?;
            return Ok(());
        }
        while body.len() < expected {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(expected);
        body
    } else {
        body
    };

    let parsed: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            let mut err_resp = jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("JSON parse error: {err}"),
            );
            redact_mcp_value(&mut err_resp, ctx.config.openalex_api_key.as_deref());
            let payload = serde_json::to_vec(&err_resp)?;
            write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                &payload,
                &[("MCP-Protocol-Version", SUPPORTED_PROTOCOL_VERSION)],
            )
            .await?;
            return Ok(());
        }
    };

    if let Value::Array(batch) = parsed {
        let mut responses = Vec::new();
        for item in batch {
            if let Some(resp) = handle_mcp_request(item, &ctx).await {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            write_http_response(
                &mut stream,
                202,
                "Accepted",
                "application/json",
                b"",
                &[("MCP-Protocol-Version", SUPPORTED_PROTOCOL_VERSION)],
            )
            .await?;
        } else {
            let payload = serde_json::to_vec(&Value::Array(responses))?;
            write_http_response(
                &mut stream,
                200,
                "OK",
                "application/json",
                &payload,
                &[("MCP-Protocol-Version", SUPPORTED_PROTOCOL_VERSION)],
            )
            .await?;
        }
        return Ok(());
    }

    match handle_mcp_request(parsed, &ctx).await {
        Some(resp) => {
            let payload = serde_json::to_vec(&resp)?;
            write_http_response(
                &mut stream,
                200,
                "OK",
                "application/json",
                &payload,
                &[("MCP-Protocol-Version", SUPPORTED_PROTOCOL_VERSION)],
            )
            .await?;
        }
        None => {
            write_http_response(
                &mut stream,
                202,
                "Accepted",
                "application/json",
                b"",
                &[("MCP-Protocol-Version", SUPPORTED_PROTOCOL_VERSION)],
            )
            .await?;
        }
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    if clean.eq_ignore_ascii_case("localhost") {
        return true;
    }
    clean
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut raw: Vec<u8>,
) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if raw.len() > MAX_HTTP_BODY_BYTES {
                return Err("chunked request body too large".into());
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read error: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF in chunked body".into());
            }
            raw.extend_from_slice(&tmp[..n]);
        };
        let size_line = std::str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| "invalid chunk size header".to_string())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk size `{size_hex}`"))?;
        cursor = line_end + 2;
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > MAX_HTTP_BODY_BYTES {
            return Err("chunked request body exceeds limit".into());
        }
        while raw.len() < cursor + size + 2 {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read error: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF reading chunk payload".into());
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&raw[cursor..cursor + size]);
        cursor += size + 2;
    }
    Ok(out)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

/// Parse and handle one JSON-RPC 2.0 text line. Returns `None` for notifications.
pub async fn handle_mcp_line(line: &str, ctx: &McpContext) -> Option<String> {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            let mut err_resp = jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("JSON parse error: {err}"),
            );
            redact_mcp_value(&mut err_resp, ctx.config.openalex_api_key.as_deref());
            return serde_json::to_string(&err_resp).ok();
        }
    };
    let resp = handle_mcp_request(parsed, ctx).await?;
    serde_json::to_string(&resp).ok()
}

/// Handle one decoded JSON-RPC 2.0 message (`Value`).
/// Returns `None` for JSON-RPC notifications (messages without an `id`).
pub async fn handle_mcp_request(req: Value, ctx: &McpContext) -> Option<Value> {
    let mut response = handle_mcp_request_inner(req, ctx).await;
    if let Some(response) = &mut response {
        redact_mcp_value(response, ctx.config.openalex_api_key.as_deref());
    }
    response
}

async fn handle_mcp_request_inner(req: Value, ctx: &McpContext) -> Option<Value> {
    let obj = match req.as_object() {
        Some(o) => o,
        None => {
            return Some(jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "request must be a JSON object",
            ))
        }
    };

    let id = obj.get("id").cloned();
    let method = match obj.get("method").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            return id.map(|req_id| {
                jsonrpc_error(req_id, JSONRPC_INVALID_REQUEST, "missing string `method`")
            });
        }
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) never receive a response per JSON-RPC 2.0 & MCP spec.
    let req_id = match id {
        Some(v) if !v.is_null() => v,
        _ => {
            // Silently process standard MCP notifications.
            let _ = method;
            return None;
        }
    };

    let response = match method {
        "initialize" => handle_initialize(&params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tools_call(&params, ctx).await,
        _ => {
            return Some(jsonrpc_error(
                req_id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            ))
        }
    };

    Some(match response {
        Ok(result) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": result,
        }),
        Err((code, msg)) => jsonrpc_error(req_id, code, msg),
    })
}

fn redact_mcp_value(value: &mut Value, api_key: Option<&str>) {
    match value {
        Value::String(text) => {
            if text.contains("://") && url::Url::parse(text).is_ok() {
                *text = crate::http::redact_url(text);
            }
            if let Some(key) = api_key.filter(|key| !key.is_empty()) {
                *text = text.replace(key, "REDACTED");
                let encoded: String =
                    url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
                *text = text.replace(&encoded, "REDACTED");
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_mcp_value(value, api_key);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                redact_mcp_value(value, api_key);
            }
        }
        _ => {}
    }
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn handle_initialize(params: &Value) -> std::result::Result<Value, (i64, String)> {
    let client_proto = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or(SUPPORTED_PROTOCOL_VERSION);
    let negotiated = match client_proto {
        "2024-11-05" | "2025-03-26" | "2025-06-18" => client_proto,
        _ => SUPPORTED_PROTOCOL_VERSION,
    };

    Ok(json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": "paperforge-fetch",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "PaperForge-fetch is a 100% legal-only, entitlement-aware scholarly full-text acquisition engine. Use `search_papers` or `parse_references` to build verified queues, `fetch_papers` to race OA/TDM/institutional lanes, `get_job_status` / `control_job` to inspect/pause/resume/retry batch jobs, `trigger_manual_unlock` when a publisher requires a one-shot browser sign-in (never for NOT_ENTITLED), and `export_citations` / `export_paperforge` / `zotero_push` for downstream ingestion. Never attempt CAPTCHA/WAF/paywall bypasses or expose passwords."
    }))
}

async fn handle_tools_call(
    params: &Value,
    ctx: &McpContext,
) -> std::result::Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing tool `name`".to_string()))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome = match name {
        "search_papers" => tool_search_papers(&args, ctx).await,
        "parse_references" => tool_parse_references(&args, ctx).await,
        "expand_citations" => tool_expand_citations(&args, ctx).await,
        "fetch_papers" => tool_fetch_papers(&args, ctx).await,
        "get_job_status" => tool_get_job_status(&args, ctx),
        "control_job" => tool_control_job(&args, ctx).await,
        "session_status" => tool_session_status(&args, ctx).await,
        "trigger_manual_unlock" => tool_trigger_manual_unlock(&args, ctx).await,
        "export_citations" => tool_export_citations(&args, ctx).await,
        "export_paperforge" => tool_export_paperforge(&args, ctx).await,
        "zotero_push" => tool_zotero_push(&args, ctx).await,
        "schools" => tool_schools(&args, ctx),
        "doctor" => tool_doctor(ctx).await,
        other => return Err((JSONRPC_METHOD_NOT_FOUND, format!("unknown tool: {other}"))),
    };

    match outcome {
        Ok(payload) => {
            let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": text,
                }],
                "structuredContent": payload,
                "isError": false,
            }))
        }
        Err(err) => {
            let err_payload = json!({
                "error": err.to_string(),
                "tool": name,
            });
            let text =
                serde_json::to_string_pretty(&err_payload).unwrap_or_else(|_| err.to_string());
            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": text,
                }],
                "structuredContent": err_payload,
                "isError": true,
            }))
        }
    }
}

// ============================================================================
// Tool Definitions (JSON Schemas)
// ============================================================================

fn tool_definitions() -> Value {
    json!([
        {
            "name": "search_papers",
            "description": "Federated search across OpenAlex, Crossref, PubMed, Europe PMC, arXiv, bioRxiv/medRxiv, and Semantic Scholar with deduplication, filters, and OA/PMC availability hints.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query, keywords, or research topic" },
                    "year_from": { "type": "integer", "description": "Inclusive lower publication year bound" },
                    "year_to": { "type": "integer", "description": "Inclusive upper publication year bound" },
                    "oa_only": { "type": "boolean", "description": "Filter to open-access results when supported" },
                    "journal": { "type": "string", "description": "Optional journal/venue filter" },
                    "author": { "type": "string", "description": "Optional author name filter" },
                    "sources": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["openalex", "crossref", "pubmed", "europepmc", "arxiv", "biorxiv", "medrxiv", "semantic_scholar"]
                        },
                        "description": "Optional subset of search sources"
                    },
                    "limit": { "type": "integer", "default": 25, "description": "Maximum hits to return (1..100)" },
                    "sort": {
                        "type": "string",
                        "enum": ["relevance", "citations", "year_desc"],
                        "default": "relevance"
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "parse_references",
            "description": "Parse raw DOIs (including Chinese full-width forms), URLs, PMIDs, PMCIDs, arXiv IDs, APA/free-text reference lists, BibTeX, RIS, CSL-JSON, CSV, TSV, or base64-encoded .xlsx into normalized PaperRefs, with optional metadata resolution and pre-download channel prediction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Raw text, identifier list, BibTeX, RIS, CSV, or references" },
                    "file_path": { "type": "string", "description": "Local path to .bib, .ris, .csv, .tsv, .xlsx, .json, .jsonl, .txt, or .md" },
                    "content_base64": { "type": "string", "description": "Base64-encoded file bytes (e.g. .xlsx)" },
                    "filename_hint": { "type": "string", "description": "Filename hint when passing content_base64 (e.g. refs.xlsx)" },
                    "resolve_metadata": { "type": "boolean", "default": false, "description": "Resolve missing DOIs/metadata via bulk OpenAlex + Crossref" },
                    "predict_channels": { "type": "boolean", "default": false, "description": "Predict optimal legal acquisition channels (OA/PMC/TDM/Institution) prior to fetching" }
                }
            }
        },
        {
            "name": "expand_citations",
            "description": "Expand forward citing papers or backward reference lists from a seed DOI via OpenAlex.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doi": { "type": "string", "description": "Seed DOI (or doi.org URL)" },
                    "direction": {
                        "type": "string",
                        "enum": ["forward", "backward"],
                        "default": "forward"
                    },
                    "limit": { "type": "integer", "default": 25 }
                },
                "required": ["doi"]
            }
        },
        {
            "name": "fetch_papers",
            "description": "Fetch verified full texts (PDF/JATS XML/HTML) in parallel across legal OA, TDM, and institutional lanes with strict DOI/title verification, FSM job tracking, and publisher-grouped one-shot unlock support.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "identifiers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of DOIs, PMIDs, PMCIDs, arXiv IDs, URLs, or title:<text>"
                    },
                    "text": { "type": "string", "description": "Optional multi-line / BibTeX / RIS / reference text to parse and fetch" },
                    "file_path": { "type": "string", "description": "Optional file path (.bib/.ris/.csv/.xlsx/.txt) to parse and fetch" },
                    "job_id": { "type": "string", "description": "Optional explicit batch job ID" },
                    "job_name": { "type": "string", "description": "Optional human-readable batch job name" },
                    "interactive": { "type": "boolean", "default": false, "description": "Open at most 1 visible browser window if a solvable manual unlock is needed" },
                    "ensure_pdf": { "type": "boolean", "default": false, "description": "Synthesize searchable PDF from JATS XML / HTML fulltext for PaperForge compatibility" },
                    "allow_institution": { "type": "boolean", "description": "Override institutional campus/WebVPN routing" },
                    "allow_browser": { "type": "boolean", "description": "Override browser lane eligibility" }
                }
            }
        },
        {
            "name": "get_job_status",
            "description": "Inspect one batch job (by job_id) or list all persisted/running batch jobs with FSM state counts, throughput, ETA, and publisher-grouped unlock cards.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_id": { "type": "string", "description": "Optional job_id; omit to list all jobs" },
                    "include_papers": { "type": "boolean", "default": false, "description": "Include per-paper FSM state details when job_id is given" }
                }
            }
        },
        {
            "name": "control_job",
            "description": "Pause, resume, cancel, or retry failed papers in a persistent batch job.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_id": { "type": "string", "description": "Batch job ID" },
                    "command": {
                        "type": "string",
                        "enum": ["pause", "resume", "cancel", "retry_failed"]
                    },
                    "auto_execute": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true on resume/retry_failed, immediately execute remaining queued papers"
                    }
                },
                "required": ["job_id", "command"]
            }
        },
        {
            "name": "session_status",
            "description": "Inspect campus direct, WebVPN/CARSI/Shibboleth/EZproxy health, Personal Session Vault entries, and browser metrics (zero passwords or raw cookies exposed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "school_query": { "type": "string", "description": "Optional query to also return matching built-in school presets" }
                }
            }
        },
        {
            "name": "trigger_manual_unlock",
            "description": "Trigger a one-shot legal manual unlock (publisher SSO, WebVPN login, or pending action_id) in a single visible browser, persist cookies, and cascade waiting papers. Refuses confirmed NOT_ENTITLED with 0 browser launches.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action_id": { "type": "string" },
                    "doi": { "type": "string" },
                    "url": { "type": "string" },
                    "publisher": { "type": "string" },
                    "channel": { "type": "string", "enum": ["browser", "webvpn", "publisher_sso"] },
                    "scope": { "type": "string", "description": "Scope key e.g. publisher:elsevier or webvpn:zju" },
                    "timeout_secs": { "type": "integer" },
                    "job_id": { "type": "string", "description": "Optional batch job_id to cascade all waiting DOIs in this scope after unlock" }
                }
            }
        },
        {
            "name": "export_citations",
            "description": "Export normalized citations in BibTeX, RIS, CSL-JSON, or EndNote (.enw) format from DOIs, raw references, or a job_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": {
                        "type": "string",
                        "enum": ["bibtex", "ris", "csl-json", "endnote"],
                        "default": "bibtex"
                    },
                    "dois": { "type": "array", "items": { "type": "string" } },
                    "text": { "type": "string" },
                    "job_id": { "type": "string" },
                    "resolve_metadata": { "type": "boolean", "default": true },
                    "output_path": { "type": "string", "description": "Optional file path to write exported citations" }
                },
                "required": ["format"]
            }
        },
        {
            "name": "export_paperforge",
            "description": "Export verified artifacts and PaperForge manifest bundle (PDF, JATS XML/HTML canonical JSON & Markdown, and optional synthesized searchable PDF) for a job or list of DOIs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dois": { "type": "array", "items": { "type": "string" } },
                    "job_id": { "type": "string" },
                    "output_dir": { "type": "string", "description": "Optional target bundle directory (defaults to <output_dir>/paperforge_bundle)" },
                    "ensure_pdf": { "type": "boolean", "default": true },
                    "extract_pdf_markdown": { "type": "boolean", "default": true },
                    "prefer_browser_pdf": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "zotero_push",
            "description": "Attach verified downloaded PDFs and metadata to Zotero 10+ via its Local API (never edits Zotero SQLite directly).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dois": { "type": "array", "items": { "type": "string" } },
                    "job_id": { "type": "string" },
                    "collection_key": { "type": "string" }
                }
            }
        },
        {
            "name": "schools",
            "description": "Search built-in multi-school WRD WebVPN, CARSI, and EZproxy gateway presets (zero passwords stored).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional school name or ID filter (e.g. zju, thu, pku, ezproxy)" }
                }
            }
        },
        {
            "name": "doctor",
            "description": "Run PaperForge-fetch environment, ledger, API-key configuration, institutional/WebVPN probe, browser feature, and Zotero Local API diagnostics (zero secrets printed).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

// ============================================================================
// Tool Handlers
// ============================================================================

async fn tool_search_papers(args: &Value, ctx: &McpContext) -> Result<Value> {
    let query_str = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FetchError::InvalidInput("search_papers requires non-empty `query`".into()))?
        .to_string();

    let sources = args
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(parse_search_source)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let sort = args
        .get("sort")
        .and_then(|v| v.as_str())
        .map(parse_search_sort)
        .unwrap_or_default();

    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 100))
        .unwrap_or(25);

    let sq = SearchQuery {
        query: query_str,
        year_from: args
            .get("year_from")
            .and_then(|v| v.as_u64())
            .map(|y| y as u16),
        year_to: args
            .get("year_to")
            .and_then(|v| v.as_u64())
            .map(|y| y as u16),
        oa_only: args
            .get("oa_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        journal: args
            .get("journal")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        author: args
            .get("author")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        sources,
        limit,
        sort,
    };

    let pctx = ctx.provider_context();
    let resp = search::federated_search(&sq, &pctx).await?;
    Ok(serde_json::to_value(resp)?)
}

async fn tool_parse_references(args: &Value, ctx: &McpContext) -> Result<Value> {
    let batch = parse_batch_from_args(args)?;
    let resolve_metadata = args
        .get("resolve_metadata")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let predict = args
        .get("predict_channels")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let refs = input_parser::batch_to_paper_refs(&batch);

    if resolve_metadata || predict {
        let pctx = ctx.provider_context();
        let mut resolved = if !refs.is_empty() {
            search::resolve_batch_metadata(&refs, &pctx).await?
        } else {
            Vec::new()
        };

        // Resolve any title-only items missing identifiers.
        for item in &batch.items {
            if !item.has_primary_id() && item.title.is_some() {
                if let Ok(Some(meta)) = search::resolve_parsed_item(item, &pctx).await {
                    if !resolved
                        .iter()
                        .any(|r| r.doi.is_some() && r.doi == meta.doi)
                    {
                        resolved.push(meta);
                    }
                }
            }
        }

        let predictions = if predict {
            Some(search::predict_channels(&resolved, &ctx.config))
        } else {
            None
        };

        return Ok(json!({
            "detected_format": batch.detected_format,
            "warnings": batch.warnings,
            "count": batch.items.len(),
            "items": batch.items,
            "paper_refs": refs,
            "resolved": resolved,
            "channel_predictions": predictions,
        }));
    }

    Ok(json!({
        "detected_format": batch.detected_format,
        "warnings": batch.warnings,
        "count": batch.items.len(),
        "items": batch.items,
        "paper_refs": refs,
    }))
}

async fn tool_expand_citations(args: &Value, ctx: &McpContext) -> Result<Value> {
    let doi = args
        .get("doi")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FetchError::InvalidInput("expand_citations requires `doi`".into()))?;
    let direction = match args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("forward")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "backward" | "references" | "refs" => CitationDirection::BackwardReferences,
        _ => CitationDirection::ForwardCitations,
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 50))
        .unwrap_or(25);

    let pctx = ctx.provider_context();
    let resp = search::expand_citations(doi, direction, limit, &pctx).await?;
    Ok(serde_json::to_value(resp)?)
}

async fn tool_fetch_papers(args: &Value, ctx: &McpContext) -> Result<Value> {
    let papers = collect_papers_from_args(args)?;
    if papers.is_empty() {
        return Err(FetchError::InvalidInput(
            "fetch_papers requires `identifiers`, `text`, or `file_path`".into(),
        ));
    }

    let interactive = args
        .get("interactive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ensure_pdf = args
        .get("ensure_pdf")
        .and_then(|v| v.as_bool())
        .unwrap_or(ctx.config.ensure_pdf);

    let opts = FetchOptions {
        interactive_manual: interactive,
        cache_tier_hint: CacheTier::WarmDaemon,
        manual_timeout_secs: None,
        allow_browser: args.get("allow_browser").and_then(|v| v.as_bool()),
        allow_institution: args.get("allow_institution").and_then(|v| v.as_bool()),
        defer_manual_unlock: false,
    };

    let job_id_opt = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let job_name_opt = args
        .get("job_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let job = ctx.job_manager.create_job(
        job_id_opt,
        job_name_opt,
        papers.clone(),
        Some("legal_only".into()),
    )?;
    let job_id = job.job_id.clone();

    let mut results = ctx
        .fetcher
        .fetch_many_with_options(papers, &job_id, opts)
        .await;

    if ensure_pdf {
        for res in &mut results {
            if res.status.is_success() && res.format_info.is_none() {
                if let Ok(info) = format_adapter::adapt_result_for_paperforge(res, None, false) {
                    res.format_info = Some(info);
                }
            }
        }
    }

    ctx.cache_results(&results);

    for res in &results {
        sync_result_into_job(&ctx.job_manager, &job_id, res);
    }

    let summary = ctx.job_manager.get_summary(&job_id);
    let unlock_groups = ctx
        .job_manager
        .get_job(&job_id)
        .map(|j| j.unlock_groups.into_values().collect::<Vec<_>>())
        .unwrap_or_default();
    let report = export::build_batch_report(&results);

    Ok(json!({
        "job_id": job_id,
        "ensure_pdf": ensure_pdf,
        "summary": summary,
        "unlock_groups": unlock_groups,
        "batch_report": report,
        "results": results,
    }))
}

fn tool_get_job_status(args: &Value, ctx: &McpContext) -> Result<Value> {
    if let Some(job_id) = args.get("job_id").and_then(|v| v.as_str()) {
        let record = ctx
            .job_manager
            .get_job(job_id)
            .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
        let summary = ctx.job_manager.get_summary(job_id);
        let include_papers = args
            .get("include_papers")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let unlock_groups: Vec<_> = record.unlock_groups.values().cloned().collect();
        if include_papers {
            return Ok(json!({
                "summary": summary,
                "unlock_groups": unlock_groups,
                "job": record,
            }));
        }
        return Ok(json!({
            "summary": summary,
            "unlock_groups": unlock_groups,
        }));
    }

    let summaries = ctx.job_manager.list_summaries();
    Ok(json!({
        "count": summaries.len(),
        "jobs": summaries,
    }))
}

async fn tool_control_job(args: &Value, ctx: &McpContext) -> Result<Value> {
    let job_id = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FetchError::InvalidInput("control_job requires `job_id`".into()))?;
    let cmd_str = args
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .ok_or_else(|| FetchError::InvalidInput("control_job requires `command`".into()))?;

    let cmd = match cmd_str.to_ascii_lowercase().as_str() {
        "pause" => JobControlCommand::Pause,
        "resume" => JobControlCommand::Resume,
        "cancel" => JobControlCommand::Cancel,
        "retry_failed" | "retry-failed" => JobControlCommand::RetryFailed,
        other => {
            return Err(FetchError::InvalidInput(format!(
                "unsupported job command `{other}` (expected pause|resume|cancel|retry_failed)"
            )))
        }
    };

    let summary = ctx.job_manager.control_job(job_id, cmd)?;
    let pending = ctx.job_manager.pending_papers_for_resume(job_id);
    let auto_execute = args
        .get("auto_execute")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if auto_execute
        && matches!(
            cmd,
            JobControlCommand::Resume | JobControlCommand::RetryFailed
        )
        && !pending.is_empty()
    {
        for p in &pending {
            let _ = ctx.job_manager.transition_paper(
                job_id,
                &p.key(),
                PaperLifecycleState::RacingLanes,
                Some(LaneMask::OPENALEX.union(LaneMask::UNPAYWALL)),
                Some("resumed via MCP control_job".into()),
                None,
                None,
            );
        }
        let opts = FetchOptions {
            cache_tier_hint: CacheTier::WarmDaemon,
            ..Default::default()
        };
        let results = ctx
            .fetcher
            .fetch_many_with_options(pending, job_id, opts)
            .await;
        ctx.cache_results(&results);
        for res in &results {
            sync_result_into_job(&ctx.job_manager, job_id, res);
        }
        return Ok(json!({
            "summary": ctx.job_manager.get_summary(job_id).unwrap_or(summary),
            "executed": results.len(),
            "results": results,
        }));
    }

    Ok(json!({
        "summary": summary,
        "pending_count": pending.len(),
        "pending_papers": pending,
    }))
}

async fn tool_session_status(args: &Value, ctx: &McpContext) -> Result<Value> {
    let report = ctx.fetcher.session_status().await;
    let mut val = serde_json::to_value(report)?;
    if let Some(q) = args.get("school_query").and_then(|v| v.as_str()) {
        let presets =
            institution::search_school_presets_with_dir(Some(q), Some(&ctx.config.data_dir));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("school_presets".into(), serde_json::to_value(presets)?);
        }
    }
    Ok(val)
}

async fn tool_trigger_manual_unlock(args: &Value, ctx: &McpContext) -> Result<Value> {
    let req = ManualUnlockRequest {
        action_id: args
            .get("action_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        paper: args
            .get("doi")
            .and_then(|v| v.as_str())
            .and_then(|d| PaperRef::parse_input(d).ok()),
        doi: args
            .get("doi")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        url: args
            .get("url")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        publisher: args
            .get("publisher")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        channel: args
            .get("channel")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        scope: args
            .get("scope")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        school_type: args
            .get("school_type")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        timeout_secs: args.get("timeout_secs").and_then(|v| v.as_u64()),
    };

    let job_id_opt = args
        .get("job_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let scope_opt = req.scope.clone();
    let action_id_opt = req.action_id.clone();

    if let Some(job_id) = job_id_opt.as_deref() {
        if let Some(id_or_scope) = action_id_opt.as_deref().or(scope_opt.as_deref()) {
            let _ = ctx.job_manager.begin_scope_unlock(job_id, id_or_scope);
        }
    }

    let unlock_val = ctx.fetcher.trigger_manual_unlock(req).await?;

    // If tied to a batch job and scope unlocked successfully, cascade waiting DOIs in parallel.
    if let Some(job_id) = job_id_opt.as_deref() {
        let ok = unlock_val
            .get("ok")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| {
                unlock_val
                    .get("status")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| {
                        matches!(
                            s,
                            "FETCHED_BROWSER"
                                | "FETCHED_INSTITUTION"
                                | "FETCHED_OA"
                                | "FETCHED_TDM"
                                | "FOUND_LOCAL"
                        )
                    })
            });
        if ok {
            let waiting = if let Some(scope) = scope_opt.as_deref() {
                ctx.job_manager
                    .drain_waiting_for_scope(job_id, scope)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if !waiting.is_empty() {
                let opts = FetchOptions {
                    cache_tier_hint: CacheTier::WarmDaemon,
                    allow_institution: Some(true),
                    ..Default::default()
                };
                let cascaded = ctx
                    .fetcher
                    .fetch_many_with_options(waiting, job_id, opts)
                    .await;
                ctx.cache_results(&cascaded);
                for res in &cascaded {
                    sync_result_into_job(&ctx.job_manager, job_id, res);
                }
                return Ok(json!({
                    "unlock": unlock_val,
                    "cascaded_count": cascaded.len(),
                    "cascaded_results": cascaded,
                    "job_summary": ctx.job_manager.get_summary(job_id),
                }));
            }
        }
    }

    Ok(unlock_val)
}

async fn tool_export_citations(args: &Value, ctx: &McpContext) -> Result<Value> {
    let fmt_str = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("bibtex");
    let format = CitationFormat::from_str_loose(fmt_str)?;
    let resolve_meta = args
        .get("resolve_metadata")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let mut refs = Vec::new();
    if let Some(job_id) = args.get("job_id").and_then(|v| v.as_str()) {
        let job = ctx
            .job_manager
            .get_job(job_id)
            .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
        for key in &job.order {
            if let Some(rec) = job.papers.get(key) {
                refs.push(rec.paper.clone());
            }
        }
    }
    refs.extend(collect_papers_from_args(args)?);

    let mut records: Vec<CitationRecord> = Vec::new();
    if !refs.is_empty() {
        if resolve_meta {
            let pctx = ctx.provider_context();
            let resolved = search::resolve_batch_metadata(&refs, &pctx).await?;
            let mut by_key: HashMap<String, CitationRecord> = HashMap::new();
            for m in &resolved {
                by_key.insert(m.query_key.clone(), CitationRecord::from(m));
                if let Some(d) = &m.doi {
                    by_key.insert(
                        format!("doi:{}", d.to_ascii_lowercase()),
                        CitationRecord::from(m),
                    );
                }
            }
            for r in &refs {
                if let Some(rec) = by_key.get(&r.key()) {
                    records.push(rec.clone());
                } else {
                    records.push(CitationRecord::from(r));
                }
            }
        } else {
            records = refs.iter().map(CitationRecord::from).collect();
        }
    } else if let Some(text) = args.get("text").and_then(|v| v.as_str()) {
        let parsed = input_parser::parse_text(text);
        records = parsed.items.iter().map(CitationRecord::from).collect();
    }

    if records.is_empty() {
        return Err(FetchError::InvalidInput(
            "export_citations found no references from `dois`, `text`, or `job_id`".into(),
        ));
    }

    let content = export::export_citations(&records, format);
    let output_path = args.get("output_path").and_then(|v| v.as_str());
    if let Some(path) = output_path {
        export::write_citations_file(Path::new(path), &records, format)?;
    }

    Ok(json!({
        "format": format,
        "extension": format.extension(),
        "mime": format.mime_type(),
        "count": records.len(),
        "output_path": output_path,
        "content": content,
    }))
}

async fn tool_export_paperforge(args: &Value, ctx: &McpContext) -> Result<Value> {
    let ensure_pdf = args
        .get("ensure_pdf")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let extract_pdf_markdown = args
        .get("extract_pdf_markdown")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let prefer_browser_pdf = args
        .get("prefer_browser_pdf")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let bundle_dir = args
        .get("output_dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.config.output_dir.join("paperforge_bundle"));
    std::fs::create_dir_all(&bundle_dir)?;

    let mut targets: Vec<PaperResult> = Vec::new();
    if let Some(job_id) = args.get("job_id").and_then(|v| v.as_str()) {
        let job = ctx
            .job_manager
            .get_job(job_id)
            .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {job_id}")))?;
        for key in &job.order {
            if let Some(cached) = ctx.get_cached_result(key) {
                targets.push(cached);
            } else if let Some(rec) = job.papers.get(key) {
                if let Some(path_str) = &rec.artifact_path {
                    let path = PathBuf::from(path_str);
                    if path.exists() {
                        let mut pr = PaperResult::new(&rec.paper);
                        pr.status = OutcomeStatus::FoundLocal;
                        pr.artifact = Some(crate::domain::Artifact {
                            path,
                            sha256: String::new(),
                            bytes: 0,
                            format: infer_format_from_path(path_str),
                            version: None,
                            source: crate::domain::ProviderId::Local,
                            verification: crate::domain::Verification {
                                ok: true,
                                reason: "job artifact".into(),
                                pages: 0,
                                title_match: None,
                                has_text: true,
                            },
                        });
                        targets.push(pr);
                    }
                }
            }
        }
    }

    if let Some(dois) = args.get("dois").and_then(|v| v.as_array()) {
        for d in dois.iter().filter_map(|v| v.as_str()) {
            if let Some(cached) = ctx.get_cached_result(d) {
                targets.push(cached);
            } else if let Ok(pref) = PaperRef::parse_input(d) {
                let res = ctx
                    .fetcher
                    .fetch_paper_with_options(
                        pref,
                        "mcp-export-paperforge",
                        FetchOptions {
                            cache_tier_hint: CacheTier::WarmDaemon,
                            ..Default::default()
                        },
                    )
                    .await;
                ctx.cache_results(std::slice::from_ref(&res));
                targets.push(res);
            }
        }
    }

    let opts = ExportBundleOptions {
        copy_artifacts: true,
        extract_pdf_markdown,
        prefer_browser_pdf,
        discover_supplementary: true,
    };
    let bundle = format_adapter::export_for_paperforge_with_options(
        &targets,
        &bundle_dir,
        &opts,
        prefer_browser_pdf.then_some(ctx.fetcher.browser_manager().as_ref()),
    )
    .await?;

    Ok(json!({
        "ensure_pdf": ensure_pdf,
        "manifest_path": bundle.manifest_path,
        "count": bundle.count,
        "ready_count": bundle.ready_count,
        "synthesized_pdf_count": bundle.synthesized_pdf_count,
        "skipped_count": bundle.skipped.len(),
        "bundle": bundle,
    }))
}

async fn tool_zotero_push(args: &Value, ctx: &McpContext) -> Result<Value> {
    let collection = args
        .get("collection_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut items: Vec<(PaperRef, PathBuf)> = Vec::new();
    if let Some(dois) = args.get("dois").and_then(|v| v.as_array()) {
        for d in dois.iter().filter_map(|v| v.as_str()) {
            if let Some(cached) = ctx.get_cached_result(d) {
                if let Some(art) = &cached.artifact {
                    if art.verification.ok && art.path.exists() {
                        let pdf_path = format_adapter::resolve_zotero_pdf_path(&cached)
                            .unwrap_or_else(|_| art.path.clone());
                        let pref = PaperRef {
                            doi: cached.doi.clone(),
                            pmid: cached.pmid.clone(),
                            pmcid: cached.pmcid.clone(),
                            arxiv_id: cached.arxiv_id.clone(),
                            input: cached.input.clone(),
                            ..Default::default()
                        };
                        items.push((pref, pdf_path));
                    }
                }
            }
        }
    }
    if let Some(job_id) = args.get("job_id").and_then(|v| v.as_str()) {
        if let Some(job) = ctx.job_manager.get_job(job_id) {
            for key in &job.order {
                if let Some(rec) = job.papers.get(key) {
                    if let Some(path) = &rec.artifact_path {
                        let pb = PathBuf::from(path);
                        if pb.exists() {
                            items.push((rec.paper.clone(), pb));
                        }
                    }
                }
            }
        }
    }

    if items.is_empty() {
        return Err(FetchError::InvalidInput(
            "zotero_push found no verified local artifacts for the specified `dois` or `job_id`"
                .into(),
        ));
    }

    let zotero = ZoteroClient::new(&ctx.config.zotero_base_url)?;
    let mut attached = Vec::new();
    let mut staged = Vec::new();
    let mut errors = Vec::new();
    for (paper, path) in &items {
        match zotero
            .attach_with_fallback(paper, path, None, collection)
            .await
        {
            Ok(outcome) if outcome.zotero_status == "staged_locally" => staged.push(json!({
                "key": paper.key(),
                "doi": paper.doi,
                "zotero_status": outcome.zotero_status,
                "zotero_collection": outcome.zotero_collection,
                "message": outcome.message,
                "path": path,
            })),
            Ok(outcome) => attached.push(json!({
                "key": paper.key(),
                "doi": paper.doi,
                "zotero_key": outcome.zotero_key,
                "zotero_status": outcome.zotero_status,
                "zotero_collection": outcome.zotero_collection,
                "message": outcome.message,
                "path": path,
            })),
            Err(err) => errors.push(json!({
                "key": paper.key(),
                "doi": paper.doi,
                "error": err.to_string(),
            })),
        }
    }

    Ok(json!({
        "attached_count": attached.len(),
        "staged_count": staged.len(),
        "error_count": errors.len(),
        "attached": attached,
        "staged": staged,
        "errors": errors,
    }))
}

fn tool_schools(args: &Value, ctx: &McpContext) -> Result<Value> {
    let query = args.get("query").and_then(|v| v.as_str());
    let presets = institution::search_school_presets_with_dir(query, Some(&ctx.config.data_dir));
    Ok(json!({
        "count": presets.len(),
        "presets": presets,
    }))
}

async fn tool_doctor(ctx: &McpContext) -> Result<Value> {
    let cfg = &ctx.config;
    let ledger_ok = Ledger::open(&cfg.ledger_path()).is_ok();
    let output_dir_ok = std::fs::create_dir_all(&cfg.output_dir).is_ok();
    let browser_executable =
        crate::browser::detect_browser_executable(cfg.browser_executable.as_deref());
    let widget_path = crate::ui_server::native_widget_path();
    let widget_available = crate::ui_server::native_widget_available();
    let institution = InstitutionClient::new(cfg)?;
    let webvpn_probe = if cfg.institution_enabled
        || cfg.institution_mode != "direct"
        || institution.ticket_present()
    {
        Some(institution.probe().await)
    } else {
        None
    };

    let zotero_url = format!("{}/", cfg.zotero_base_url.trim_end_matches('/'));
    let zotero_probe = match ctx
        .http_client
        .get(&zotero_url)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
    {
        Ok(resp) => json!({
            "reachable": true,
            "status": resp.status().as_u16(),
        }),
        Err(err) => json!({
            "reachable": false,
            "error": err.to_string(),
        }),
    };

    Ok(json!({
        "ok": ledger_ok && output_dir_ok,
        "version": env!("CARGO_PKG_VERSION"),
        "compliance_mode": "legal_only",
        "output_dir": cfg.output_dir,
        "data_dir": cfg.data_dir,
        "output_dir_ok": output_dir_ok,
        "ledger_ok": ledger_ok,
        "session_vault_path": cfg.session_vault_path(),
        "school_id": cfg.school_id,
        "school_name": cfg.school_name,
        "openalex_key_configured": cfg.openalex_api_key.is_some(),
        "unpaywall_email_configured": cfg.unpaywall_email.is_some(),
        "elsevier_key_configured": cfg.elsevier_api_key.is_some(),
        "wiley_token_configured": cfg.wiley_tdm_token.is_some(),
        "springer_key_configured": cfg.springer_api_key.is_some(),
        "browser_enabled": cfg.browser_enabled,
        "browser_feature_built": cfg!(feature = "browser"),
        "browser_detected": browser_executable.is_some(),
        "browser_executable": browser_executable,
        "widget_available": widget_available,
        "widget_path": widget_path,
        "institution_enabled": cfg.institution_enabled,
        "institution_mode": cfg.institution_mode,
        "institution_effective_mode": match institution.effective_mode() {
            InstitutionMode::Auto => "auto",
            InstitutionMode::Direct => "direct",
            InstitutionMode::WebVpn => "webvpn",
        },
        "webvpn_kind": institution.webvpn_kind(),
        "webvpn_base": cfg.webvpn_base,
        "webvpn_ticket_present": institution.ticket_present(),
        "webvpn_probe": webvpn_probe,
        "ensure_pdf": cfg.ensure_pdf,
        "filename_template": cfg.filename_template,
        "network_proxy_configured": cfg.network_proxy.is_some(),
        "zotero": zotero_probe,
    }))
}

// ============================================================================
// Internal Helpers
// ============================================================================

fn parse_search_source(raw: &str) -> Option<SearchSource> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "openalex" => Some(SearchSource::OpenAlex),
        "crossref" => Some(SearchSource::Crossref),
        "pubmed" => Some(SearchSource::PubMed),
        "europepmc" | "europe_pmc" => Some(SearchSource::EuropePmc),
        "arxiv" => Some(SearchSource::Arxiv),
        "biorxiv" => Some(SearchSource::Biorxiv),
        "medrxiv" => Some(SearchSource::Medrxiv),
        "semantic_scholar" | "semanticscholar" | "s2" => Some(SearchSource::SemanticScholar),
        _ => None,
    }
}

fn parse_search_sort(raw: &str) -> SearchSort {
    match raw.trim().to_ascii_lowercase().as_str() {
        "citations" | "cited_by_count" => SearchSort::Citations,
        "year_desc" | "year" | "newest" => SearchSort::YearDesc,
        _ => SearchSort::Relevance,
    }
}

fn parse_batch_from_args(args: &Value) -> Result<input_parser::ParsedInputBatch> {
    if let Some(path) = args
        .get("file_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return input_parser::parse_file(Path::new(path));
    }
    if let Some(b64) = args
        .get("content_base64")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| FetchError::InvalidInput(format!("invalid base64 payload: {e}")))?;
        let hint = args.get("filename_hint").and_then(|v| v.as_str());
        return input_parser::parse_bytes(hint, &bytes);
    }
    if let Some(text) = args
        .get("text")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(input_parser::parse_text(text));
    }
    Err(FetchError::InvalidInput(
        "expected one of `text`, `file_path`, or `content_base64`".into(),
    ))
}

fn collect_papers_from_args(args: &Value) -> Result<Vec<PaperRef>> {
    let mut papers = Vec::new();
    if let Some(arr) = args
        .get("identifiers")
        .or_else(|| args.get("dois"))
        .and_then(|v| v.as_array())
    {
        for val in arr {
            if let Some(s) = val.as_str() {
                let batch = input_parser::parse_text(s);
                if !batch.items.is_empty() {
                    papers.extend(input_parser::batch_to_paper_refs(&batch));
                } else if let Ok(p) = PaperRef::parse_input(s) {
                    papers.push(p);
                }
            }
        }
    }
    if args.get("text").and_then(|v| v.as_str()).is_some()
        || args.get("file_path").and_then(|v| v.as_str()).is_some()
        || args
            .get("content_base64")
            .and_then(|v| v.as_str())
            .is_some()
    {
        let batch = parse_batch_from_args(args)?;
        papers.extend(input_parser::batch_to_paper_refs(&batch));
    }
    Ok(papers)
}

fn result_key(res: &PaperResult) -> String {
    PaperRef {
        doi: res.doi.clone(),
        pmid: res.pmid.clone(),
        pmcid: res.pmcid.clone(),
        arxiv_id: res.arxiv_id.clone(),
        input: res.input.clone(),
        ..Default::default()
    }
    .key()
}

fn infer_format_from_path(path: &str) -> Format {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".xml") {
        Format::JatsXml
    } else if lower.ends_with(".html") || lower.ends_with(".htm") {
        Format::Html
    } else {
        Format::Pdf
    }
}

fn sync_result_into_job(jm: &JobManager, job_id: &str, res: &PaperResult) {
    let key = result_key(res);
    let art_path = res
        .artifact
        .as_ref()
        .map(|a| a.path.to_string_lossy().to_string());

    if res.status.is_success() {
        let _ = jm.transition_paper_with_artifact(
            job_id,
            &key,
            PaperLifecycleState::Ready,
            None,
            res.message.clone(),
            None,
            None,
            art_path,
        );
    } else if res.status == OutcomeStatus::NotEntitled {
        let _ = jm.transition_paper(
            job_id,
            &key,
            PaperLifecycleState::NotEntitled,
            None,
            res.message.clone(),
            Some("not_entitled".into()),
            res.next_action.clone(),
        );
    } else if res.status.is_manual_solvable() {
        if let Some(ma) = &res.manual_action {
            let _ = jm.register_manual_required(
                job_id,
                &key,
                ma.scope.as_deref(),
                &ma.channel,
                &ma.reason,
                &ma.url,
            );
        } else {
            let _ = jm.transition_paper(
                job_id,
                &key,
                PaperLifecycleState::ManualRequired,
                Some(LaneMask::MANUAL_UNLOCK),
                res.message.clone(),
                Some("manual_required".into()),
                res.next_action.clone(),
            );
        }
    } else {
        let _ = jm.transition_paper(
            job_id,
            &key,
            PaperLifecycleState::Failed,
            None,
            res.message.clone(),
            Some(res.status.as_str().to_ascii_lowercase()),
            res.next_action.clone(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_manager::{MockBrowserBackend, MockManualBehavior};
    use tempfile::TempDir;

    fn test_ctx() -> (TempDir, McpContext) {
        let dir = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = true;
        cfg.manual_unlock_enabled = true;
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        let fetcher = Arc::new(Fetcher::with_browser_backend(cfg.clone(), backend).unwrap());
        let ctx = McpContext::new(cfg, fetcher).unwrap();
        assert!(Arc::ptr_eq(&ctx.job_manager, ctx.fetcher.job_manager()));
        (dir, ctx)
    }

    #[test]
    fn mcp_parse_response_redacts_openalex_credentials() {
        let secret = "mcp-test-openalex-secret";
        let mut cfg = Config::default();
        cfg.openalex_api_key = Some(secret.into());
        let mut response = json!({
            "result": {
                "structuredContent": {
                    "resolved": [{
                        "candidates": [{
                            "url": format!("https://content.openalex.org/x.pdf?api_key={secret}")
                        }]
                    }]
                },
                "content": [{
                    "type": "text",
                    "text": format!(
                        "{{\"resolved\":[{{\"url\":\"https://content.openalex.org/x.pdf?api_key={secret}\"}}]}}"
                    )
                }]
            },
            "error": { "message": format!("failed for api_key={secret}") }
        });
        redact_mcp_value(&mut response, cfg.openalex_api_key.as_deref());
        let serialized = serde_json::to_string(&response).unwrap();
        assert!(!serialized.contains(secret));
        assert!(serialized.contains("REDACTED"));
    }

    #[tokio::test]
    async fn initialize_ping_and_notification() {
        let (_dir, ctx) = test_ctx();

        // Notification returns None
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_mcp_request(notif, &ctx).await.is_none());

        // Initialize
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "clientInfo": { "name": "test-agent", "version": "1.0" }
            }
        });
        let init_resp = handle_mcp_request(init_req, &ctx).await.unwrap();
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(
            init_resp["result"]["serverInfo"]["name"],
            "paperforge-fetch"
        );

        // Ping
        let ping_req = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
        let ping_resp = handle_mcp_request(ping_req, &ctx).await.unwrap();
        assert_eq!(ping_resp["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_exposes_all_core_tools() {
        let (_dir, ctx) = test_ctx();
        let resp = handle_mcp_request(
            json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}),
            &ctx,
        )
        .await
        .unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "search_papers",
            "parse_references",
            "expand_citations",
            "fetch_papers",
            "get_job_status",
            "control_job",
            "session_status",
            "trigger_manual_unlock",
            "export_citations",
            "export_paperforge",
            "zotero_push",
            "schools",
            "doctor",
        ] {
            assert!(names.contains(&expected), "missing MCP tool {expected}");
        }
    }

    #[tokio::test]
    async fn parse_references_and_export_citations_roundtrip() {
        let (_dir, ctx) = test_ctx();

        let parse_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "parse_references",
                "arguments": {
                    "text": "10.1038/nature12373\ndoi：１０．１０１６／ｊ．ｓｕｒｇｅ．２０１７．０４．００４。\nPMID:12345678\narXiv:2301.00001"
                }
            }
        });
        let resp = handle_mcp_request(parse_req, &ctx).await.unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["count"], 4);
        assert_eq!(sc["items"][0]["doi"], "10.1038/nature12373");
        assert_eq!(sc["items"][1]["doi"], "10.1016/j.surge.2017.04.004");
        assert_eq!(sc["items"][2]["pmid"], "12345678");
        assert_eq!(sc["items"][3]["arxiv_id"], "2301.00001");

        // Export BibTeX & RIS without network
        for (fmt, marker) in [
            ("bibtex", "@article{"),
            ("ris", "TY  - JOUR"),
            ("csl-json", "article-journal"),
            ("endnote", "%0 Journal Article"),
        ] {
            let exp_req = json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "export_citations",
                    "arguments": {
                        "format": fmt,
                        "resolve_metadata": false,
                        "dois": ["10.1038/nature12373"]
                    }
                }
            });
            let exp_resp = handle_mcp_request(exp_req, &ctx).await.unwrap();
            assert_eq!(exp_resp["result"]["isError"], false);
            let content = exp_resp["result"]["structuredContent"]["content"]
                .as_str()
                .unwrap();
            assert!(
                content.contains(marker),
                "missing {marker} in {fmt}: {content}"
            );
        }
    }

    #[tokio::test]
    async fn job_status_and_control_job_over_mcp() {
        let (_dir, ctx) = test_ctx();
        let papers = vec![
            PaperRef::parse_input("10.1038/nature12373").unwrap(),
            PaperRef::parse_input("10.1016/j.surge.2017.04.004").unwrap(),
        ];
        ctx.job_manager
            .create_job(
                Some("job_mcp_1".into()),
                Some("MCP Test".into()),
                papers,
                None,
            )
            .unwrap();

        let status_resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "get_job_status",
                    "arguments": { "job_id": "job_mcp_1", "include_papers": true }
                }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(status_resp["result"]["isError"], false);
        assert_eq!(
            status_resp["result"]["structuredContent"]["summary"]["total"],
            2
        );

        let pause_resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "control_job",
                    "arguments": { "job_id": "job_mcp_1", "command": "pause" }
                }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            pause_resp["result"]["structuredContent"]["summary"]["state"],
            "paused"
        );
    }

    #[tokio::test]
    async fn doctor_schools_and_not_entitled_guard() {
        let (_dir, ctx) = test_ctx();

        let schools_resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "schools", "arguments": { "query": "zju" } }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            schools_resp["result"]["structuredContent"]["count"]
                .as_u64()
                .unwrap()
                >= 1
        );

        let doc_resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "doctor", "arguments": {} }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            doc_resp["result"]["structuredContent"]["compliance_mode"],
            "legal_only"
        );

        // Mark a DOI NOT_ENTITLED and verify trigger_manual_unlock refuses with 0 launches
        ctx.fetcher
            .browser_manager()
            .mark_not_entitled("10.1016/j.locked.2024.01");
        let unlock_resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "trigger_manual_unlock",
                    "arguments": { "doi": "10.1016/j.locked.2024.01", "channel": "browser" }
                }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(unlock_resp["result"]["isError"], true);
        assert_eq!(ctx.fetcher.browser_manager().launch_count(), 0);
    }

    #[tokio::test]
    async fn export_paperforge_synthesizes_jats_bundle() {
        let (dir, ctx) = test_ctx();
        let xml_path = dir.path().join("sample.xml");
        let jats = r#"<article>
            <front>
                <article-meta>
                    <article-id pub-id-type="doi">10.1002/adhm.201400760</article-id>
                    <title-group><article-title>Biodegradable Hydrogel Scaffold Study</article-title></title-group>
                </article-meta>
            </front>
            <body>
                <sec><title>Introduction</title><p>Tissue engineering scaffolds provide structural support for cellular proliferation and differentiation in vivo.</p></sec>
            </body>
        </article>"#;
        std::fs::write(&xml_path, jats).unwrap();

        let paper = PaperRef::parse_input("10.1002/adhm.201400760").unwrap();
        let mut res = PaperResult::new(&paper);
        res.status = OutcomeStatus::FetchedOa;
        res.artifact = Some(crate::domain::Artifact {
            path: xml_path,
            sha256: "abc".into(),
            bytes: jats.len() as u64,
            format: Format::JatsXml,
            version: Some(crate::domain::Version::Published),
            source: crate::domain::ProviderId::NcbiPmc,
            verification: crate::domain::Verification {
                ok: true,
                reason: "jats ok".into(),
                pages: 1,
                title_match: Some(true),
                has_text: true,
            },
        });
        ctx.cache_results(&[res]);

        let bundle_dir = dir.path().join("pf_bundle");
        let resp = handle_mcp_request(
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "export_paperforge",
                    "arguments": {
                        "dois": ["10.1002/adhm.201400760"],
                        "output_dir": bundle_dir.to_string_lossy()
                    }
                }
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(resp["result"]["isError"], false, "resp: {resp}");
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["count"], 1);
        assert_eq!(sc["synthesized_pdf_count"], 1);
        let manifest_path = PathBuf::from(sc["manifest_path"].as_str().unwrap());
        assert!(manifest_path.exists());
    }

    #[test]
    fn loopback_addr_guard_rejects_external_interfaces() {
        assert!(validate_loopback_addr("127.0.0.1:18739").is_ok());
        assert!(validate_loopback_addr("localhost:18739").is_ok());
        assert!(validate_loopback_addr("[::1]:18739").is_ok());
        assert!(validate_loopback_addr("0.0.0.0:18739").is_err());
        assert!(validate_loopback_addr("192.168.1.5:18739").is_err());
        assert!(validate_loopback_addr("").is_err());
    }

    #[tokio::test]
    async fn mcp_streamable_http_end_to_end() {
        let (_dir, ctx) = test_ctx();
        let ctx = Arc::new(ctx);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server = tokio::spawn(async move {
            serve_mcp_http_listener(listener, server_ctx, server_cancel)
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // 1. GET /health
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        let health_json: Value = health.json().await.unwrap();
        assert_eq!(health_json["ok"], true);
        assert_eq!(health_json["transport"], "streamable_http");
        assert_eq!(health_json["protocol"], "2024-11-05");

        // 2. POST /mcp initialize
        let init_resp = client
            .post(format!("{base}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2024-11-05" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), 200);
        let init_json: Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["id"], 1);
        assert_eq!(
            init_json["result"]["serverInfo"]["name"],
            "paperforge-fetch"
        );

        // 3. POST /mcp notification -> 202 Accepted
        let notif_resp = client
            .post(format!("{base}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), 202);

        // 4. POST /mcp tools/list + tools/call (schools & doctor)
        let list_resp = client
            .post(format!("{base}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), 200);
        let list_json: Value = list_resp.json().await.unwrap();
        assert!(list_json["result"]["tools"].as_array().unwrap().len() >= 10);

        let schools_resp = client
            .post(format!("{base}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "schools", "arguments": { "query": "ezproxy" } }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(schools_resp.status(), 200);
        let schools_json: Value = schools_resp.json().await.unwrap();
        assert_eq!(schools_json["result"]["isError"], false);
        assert!(
            schools_json["result"]["structuredContent"]["count"]
                .as_u64()
                .unwrap()
                >= 1
        );

        let doctor_resp = client
            .post(format!("{base}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "doctor", "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(doctor_resp.status(), 200);
        let doctor_json: Value = doctor_resp.json().await.unwrap();
        assert_eq!(
            doctor_json["result"]["structuredContent"]["compliance_mode"],
            "legal_only"
        );

        // 5. Reject non-loopback Origin header
        let bad_origin = client
            .post(format!("{base}/mcp"))
            .header("Origin", "https://evil.example")
            .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), 403);

        // 6. Unknown path -> 404
        let not_found = client.get(format!("{base}/nope")).send().await.unwrap();
        assert_eq!(not_found.status(), 404);

        cancel.cancel();
        server.await.unwrap();
    }
}
