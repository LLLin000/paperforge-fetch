//! Zero-dependency local HTTP/1.1 + Server-Sent Events (SSE) HUD server.
//!
//! Strictly bound to loopback (`127.0.0.1` / `::1`) with Host/Origin checks.
//! Pushes real-time `EventBus` state updates over `/events` so the HUD never
//! polls the daemon.

use crate::domain::{ManualUnlockRequest, PaperRef};
use crate::error::{FetchError, Result};
use crate::events::EventBus;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_CSS: &str = include_str!("../ui/app.css");
const APP_JS: &str = include_str!("../ui/app.js");

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(15);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);

/// Payload accepted by `POST /api/manual/start`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ManualStartRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub school_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl ManualStartRequest {
    pub fn into_unlock_request(self) -> ManualUnlockRequest {
        ManualUnlockRequest {
            action_id: self.action_id,
            paper: self
                .doi
                .as_deref()
                .and_then(|d| PaperRef::parse_input(d).ok()),
            doi: self.doi,
            url: self.url,
            publisher: self.publisher,
            channel: self.channel,
            scope: self.scope,
            school_type: self.school_type,
            timeout_secs: self.timeout_secs,
        }
    }
}

/// Async command bridge wired by the daemon so the UI server stays cleanly decoupled.
///
/// v2 handlers default to returning `not wired` so existing bridge implementations
/// compile without breaking while new capabilities are phased in.
pub trait UiCommandHandler: Send + Sync + 'static {
    fn fetch(
        &self,
        papers: Vec<PaperRef>,
        interactive: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>>;

    fn start_manual(
        &self,
        req: ManualStartRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>>;

    fn reload_auth(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>>;

    fn sessions(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>>;

    fn search(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async { Err(FetchError::Provider("search endpoint not wired".into())) })
    }

    fn parse_input(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async { Err(FetchError::Provider("parse-input endpoint not wired".into())) })
    }

    fn control_job(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async { Err(FetchError::Provider("jobs/control endpoint not wired".into())) })
    }

    fn export_citations(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async {
            Err(FetchError::Provider(
                "export/citations endpoint not wired".into(),
            ))
        })
    }

    fn export_paperforge(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async {
            Err(FetchError::Provider(
                "export/paperforge endpoint not wired".into(),
            ))
        })
    }

    fn render_pdf(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async {
            Err(FetchError::Provider(
                "render-pdf endpoint not wired".into(),
            ))
        })
    }
}

/// Lightweight read-only / snapshot-backed handler useful for standalone HUD previews and tests.
pub struct EventBusOnlyHandler {
    events: Arc<EventBus>,
}

impl EventBusOnlyHandler {
    pub fn new(events: Arc<EventBus>) -> Self {
        Self { events }
    }
}

impl UiCommandHandler for EventBusOnlyHandler {
    fn fetch(
        &self,
        papers: Vec<PaperRef>,
        _interactive: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            Ok(json!({
                "queued": papers.len(),
                "mode": "event_bus_only"
            }))
        })
    }

    fn start_manual(
        &self,
        req: ManualStartRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            Ok(json!({
                "accepted": true,
                "action_id": req.action_id,
                "channel": req.channel.unwrap_or_else(|| "browser".into()),
                "mode": "event_bus_only"
            }))
        })
    }

    fn reload_auth(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { Ok(json!({ "reloaded": true })) })
    }

    fn sessions(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        let snap = self.events.snapshot();
        Box::pin(async move {
            let entries: Vec<_> = snap.auth_sessions.values().cloned().collect();
            Ok(json!({
                "campus_direct_ok": entries.iter().find(|e| e.kind == "campus").and_then(|e| e.valid),
                "webvpn_kind": "wrd",
                "webvpn_base": "",
                "webvpn_ticket_present": snap.webvpn.ticket_present,
                "webvpn_valid": snap.webvpn.session_valid,
                "webvpn_state": snap.webvpn.state,
                "entries": entries,
                "browser_active_sessions": snap.browser.active_sessions,
                "browser_total_launches": snap.browser.launch_count,
            }))
        })
    }
}

#[derive(Debug, Deserialize)]
struct FetchApiBody {
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    identifiers: Vec<String>,
    #[serde(default)]
    papers: Vec<PaperRef>,
    #[serde(default = "default_true")]
    interactive: bool,
}

fn default_true() -> bool {
    true
}

/// Bind the UI HTTP/SSE listener, strictly enforcing a loopback address (`127.0.0.1` / `::1`).
pub async fn bind_ui_server(addr: &str) -> Result<(TcpListener, SocketAddr)> {
    let trimmed = addr.trim();
    if let Ok(parsed) = trimmed.parse::<SocketAddr>() {
        if !parsed.ip().is_loopback() {
            return Err(FetchError::Config(format!(
                "UI server must bind strictly to loopback (127.0.0.1), refusing {trimmed}"
            )));
        }
    } else if !trimmed.starts_with("localhost:") && !trimmed.starts_with("127.0.0.1:") {
        return Err(FetchError::Config(format!(
            "UI server must bind strictly to loopback (127.0.0.1), refusing {trimmed}"
        )));
    }

    let listener = TcpListener::bind(trimmed).await?;
    let bound = listener.local_addr()?;
    if !bound.ip().is_loopback() {
        return Err(FetchError::Config(format!(
            "UI server resolved to non-loopback address {bound}"
        )));
    }
    Ok((listener, bound))
}

/// Serve the HTTP/1.1 + SSE HUD server on a pre-bound loopback listener until `shutdown` becomes true.
pub async fn serve_ui_listener(
    listener: TcpListener,
    events: Arc<EventBus>,
    handler: Arc<dyn UiCommandHandler>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    if let Ok(addr) = listener.local_addr() {
        events.daemon_ui_ready(&default_hud_url(addr));
    }

    loop {
        if *shutdown.borrow() {
            break;
        }
        let accept_res = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => accepted,
        };

        let (stream, _) = match accept_res {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(error = %err, "ui_server accept error");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let events_c = events.clone();
        let handler_c = handler.clone();
        let shutdown_c = shutdown.clone();
        tokio::spawn(async move {
            let _ = handle_http_connection(stream, events_c, handler_c, shutdown_c).await;
        });
    }
    Ok(())
}

/// Convenience helper: bind a loopback UI server and spawn it as a background Tokio task.
pub async fn spawn_ui_server(
    addr: &str,
    events: Arc<EventBus>,
    handler: Arc<dyn UiCommandHandler>,
    shutdown: watch::Receiver<bool>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let (listener, bound) = bind_ui_server(addr).await?;
    let handle = tokio::spawn(async move {
        if let Err(err) = serve_ui_listener(listener, events, handler, shutdown).await {
            tracing::warn!(error = %err, "ui_server exited with error");
        }
    });
    Ok((bound, handle))
}

/// Build the default Floating HUD URL for a bound loopback address.
pub fn default_hud_url(addr: SocketAddr) -> String {
    format!("http://{addr}/?mode=hud")
}

/// Launch the HUD in a minimal frameless desktop app window (Edge/Chrome `--app=...`),
/// detached and never blocking the caller.
pub fn launch_hud_window(url: &str, width: u32, height: u32) -> Result<()> {
    let w = width.clamp(340, 1280);
    let h = height.clamp(180, 1080);
    let app_arg = format!("--app={url}");
    let size_arg = format!("--window-size={w},{h}");

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let candidates = windows_browser_candidates();
        for exe in candidates {
            if std::path::Path::new(&exe).exists() || !exe.contains('\\') {
                let mut cmd = Command::new(&exe);
                cmd.args([&app_arg, &size_arg, "--new-window"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(DETACHED_PROCESS);
                if cmd.spawn().is_ok() {
                    return Ok(());
                }
            }
        }
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let mac_browsers = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        for exe in mac_browsers {
            if std::path::Path::new(exe).exists() {
                if Command::new(exe)
                    .args([&app_arg, &size_arg, "--new-window"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
                {
                    return Ok(());
                }
            }
        }
        Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        return Ok(());
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for exe in [
            "google-chrome",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ] {
            if Command::new(exe)
                .args([&app_arg, &size_arg, "--new-window"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn windows_browser_candidates() -> Vec<String> {
    let mut list = vec![
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".to_string(),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".to_string(),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        list.push(format!(r"{local}\Google\Chrome\Application\chrome.exe"));
        list.push(format!(r"{local}\Microsoft\Edge\Application\msedge.exe"));
    }
    list.push("msedge.exe".to_string());
    list.push("chrome.exe".to_string());
    list
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Result<Option<HttpRequest>> {
    let mut request_line = String::new();
    let n = tokio::time::timeout(REQUEST_READ_TIMEOUT, reader.read_line(&mut request_line))
        .await
        .map_err(|_| FetchError::Timeout("http request header timeout".into()))??;
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line.trim().split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| FetchError::InvalidInput("missing HTTP method".into()))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or_else(|| FetchError::InvalidInput("missing HTTP target".into()))?;
    let path = raw_target.split('?').next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(REQUEST_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| FetchError::Timeout("http header timeout".into()))??;
        if read == 0 {
            break;
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(FetchError::InvalidInput("HTTP headers too large".into()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err(FetchError::InvalidInput(
            "HTTP body exceeds 8 MiB limit".into(),
        ));
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        tokio::time::timeout(REQUEST_READ_TIMEOUT, reader.read_exact(&mut body))
            .await
            .map_err(|_| FetchError::Timeout("http body timeout".into()))??;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let bare = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn is_loopback_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    let without_scheme = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"));
    match without_scheme {
        Some(rest) => {
            let host_port = rest.split('/').next().unwrap_or("");
            is_loopback_host(host_port)
        }
        None => false,
    }
}

fn parse_json_body(body: &[u8]) -> std::result::Result<Value, String> {
    if body.is_empty() {
        Ok(Value::Object(Default::default()))
    } else {
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))
    }
}

fn error_status(err: &FetchError) -> (u16, &'static str) {
    match err {
        FetchError::InvalidInput(_) | FetchError::Json(_) => (400, "Bad Request"),
        FetchError::Provider(msg) if msg.contains("not wired") => (501, "Not Implemented"),
        _ => (500, "Internal Server Error"),
    }
}

async fn dispatch_json_endpoint(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    res: Result<Value>,
) -> Result<()> {
    match res {
        Ok(val) => write_json_response(write_half, 200, "OK", &val).await,
        Err(err) => {
            let (code, reason) = error_status(&err);
            write_json_response(write_half, code, reason, &json!({ "error": err.to_string() })).await
        }
    }
}

async fn handle_http_connection(
    stream: TcpStream,
    events: Arc<EventBus>,
    handler: Arc<dyn UiCommandHandler>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let Some(req) = read_http_request(&mut reader).await? else {
        return Ok(());
    };

    // Guard against DNS rebinding
    if let Some(host) = req.headers.get("host") {
        if !is_loopback_host(host) {
            write_json_response(
                &mut write_half,
                403,
                "Forbidden",
                &json!({ "error": "non-loopback Host header rejected" }),
            )
            .await?;
            return Ok(());
        }
    }

    // Guard against cross-site POST CSRF
    if req.method == "POST" {
        if let Some(origin) = req.headers.get("origin") {
            if !is_loopback_origin(origin) {
                write_json_response(
                    &mut write_half,
                    403,
                    "Forbidden",
                    &json!({ "error": "cross-origin POST rejected" }),
                )
                .await?;
                return Ok(());
            }
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_static_response(
                &mut write_half,
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/app.css") => {
            write_static_response(&mut write_half, "text/css; charset=utf-8", APP_CSS.as_bytes())
                .await?;
        }
        ("GET", "/app.js") => {
            write_static_response(
                &mut write_half,
                "application/javascript; charset=utf-8",
                APP_JS.as_bytes(),
            )
            .await?;
        }
        ("GET", "/events") => {
            stream_sse(&mut write_half, events, shutdown).await?;
        }
        ("GET", "/api/health") => {
            write_json_response(
                &mut write_half,
                200,
                "OK",
                &json!({ "ok": true, "seq": events.current_seq() }),
            )
            .await?;
        }
        ("GET", "/api/snapshot") => {
            let snap = events.snapshot();
            let val = serde_json::to_value(snap)?;
            write_json_response(&mut write_half, 200, "OK", &val).await?;
        }
        ("GET", "/api/sessions") => {
            let res = handler.sessions().await;
            dispatch_json_endpoint(&mut write_half, res).await?;
        }
        ("POST", "/api/fetch") => {
            let parsed: std::result::Result<FetchApiBody, _> = serde_json::from_slice(&req.body);
            match parsed {
                Ok(mut body) => {
                    if let Some(single) = body.identifier.take() {
                        body.identifiers.push(single);
                    }
                    let mut papers = body.papers;
                    for raw in body.identifiers {
                        match PaperRef::parse_input(&raw) {
                            Ok(p) => papers.push(p),
                            Err(err) => {
                                write_json_response(
                                    &mut write_half,
                                    400,
                                    "Bad Request",
                                    &json!({ "error": err.to_string() }),
                                )
                                .await?;
                                return Ok(());
                            }
                        }
                    }
                    if papers.is_empty() {
                        write_json_response(
                            &mut write_half,
                            400,
                            "Bad Request",
                            &json!({ "error": "provide at least one identifier or paper" }),
                        )
                        .await?;
                        return Ok(());
                    }
                    let res = handler.fetch(papers, body.interactive).await;
                    dispatch_json_endpoint(&mut write_half, res).await?;
                }
                Err(err) => {
                    write_json_response(
                        &mut write_half,
                        400,
                        "Bad Request",
                        &json!({ "error": format!("invalid JSON: {err}") }),
                    )
                    .await?;
                }
            }
        }
        ("POST", "/api/manual/start") => {
            let manual_req: std::result::Result<ManualStartRequest, _> = if req.body.is_empty() {
                Ok(ManualStartRequest::default())
            } else {
                serde_json::from_slice(&req.body)
            };
            match manual_req {
                Ok(payload) => {
                    let res = handler.start_manual(payload).await;
                    dispatch_json_endpoint(&mut write_half, res).await?;
                }
                Err(err) => {
                    write_json_response(
                        &mut write_half,
                        400,
                        "Bad Request",
                        &json!({ "error": format!("invalid JSON: {err}") }),
                    )
                    .await?;
                }
            }
        }
        ("POST", "/api/auth/reload") => {
            let res = handler.reload_auth().await;
            dispatch_json_endpoint(&mut write_half, res).await?;
        }
        ("POST", "/api/search") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.search(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        ("POST", "/api/parse-input") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.parse_input(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        ("POST", "/api/jobs/control") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.control_job(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        ("POST", "/api/export/citations") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.export_citations(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        ("POST", "/api/export/paperforge") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.export_paperforge(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        ("POST", "/api/render-pdf") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.render_pdf(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(&mut write_half, 400, "Bad Request", &json!({ "error": msg }))
                    .await?;
            }
        },
        _ => {
            write_json_response(
                &mut write_half,
                404,
                "Not Found",
                &json!({ "error": format!("route not found: {} {}", req.method, req.path) }),
            )
            .await?;
        }
    }
    Ok(())
}

async fn write_static_response(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write.write_all(header.as_bytes()).await?;
    write.write_all(body).await?;
    write.flush().await?;
    Ok(())
}

async fn write_json_response(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    status: u16,
    reason: &str,
    value: &Value,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write.write_all(header.as_bytes()).await?;
    write.write_all(&body).await?;
    write.flush().await?;
    Ok(())
}

async fn stream_sse(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    events: Arc<EventBus>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let headers = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-transform\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n",
        "retry: 1500\n\n"
    );
    write.write_all(headers.as_bytes()).await?;

    // Subscribe BEFORE snapshotting so no events are missed between snapshot and stream.
    let mut rx = events.subscribe();
    let initial = events.snapshot();
    let initial_seq = initial.seq;
    let snap_json = serde_json::to_string(&initial)?;
    write_sse_frame(write, Some(initial_seq), "snapshot", &snap_json).await?;

    let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if write.write_all(b": keepalive\n\n").await.is_err() || write.flush().await.is_err() {
                    break;
                }
            }
            recv = rx.recv() => match recv {
                Ok(envelope) => {
                    if envelope.seq <= initial_seq {
                        continue;
                    }
                    let payload = serde_json::to_string(&envelope)?;
                    if write_sse_frame(write, Some(envelope.seq), "runtime", &payload).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let fresh = events.snapshot();
                    let payload = serde_json::to_string(&fresh)?;
                    if write_sse_frame(write, Some(fresh.seq), "snapshot", &payload).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    Ok(())
}

async fn write_sse_frame(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    id: Option<u64>,
    event_name: &str,
    data: &str,
) -> Result<()> {
    let mut buf = String::with_capacity(data.len() + 48);
    if let Some(seq) = id {
        buf.push_str(&format!("id: {seq}\n"));
    }
    buf.push_str(&format!("event: {event_name}\n"));
    for line in data.lines() {
        buf.push_str("data: ");
        buf.push_str(line);
        buf.push('\n');
    }
    buf.push('\n');
    write.write_all(buf.as_bytes()).await?;
    write.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PendingManualAction;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn refuses_non_loopback_bind() {
        let err = bind_ui_server("0.0.0.0:0").await.unwrap_err();
        assert!(err.to_string().contains("loopback"));
    }

    #[test]
    fn host_and_origin_guards_only_allow_loopback() {
        assert!(is_loopback_host("127.0.0.1:18738"));
        assert!(is_loopback_host("localhost:18738"));
        assert!(is_loopback_host("[::1]:18738"));
        assert!(!is_loopback_host("evil.example.com"));
        assert!(!is_loopback_host("192.168.1.5:18738"));

        assert!(is_loopback_origin("http://127.0.0.1:18738"));
        assert!(is_loopback_origin("http://localhost:8080"));
        assert!(!is_loopback_origin("https://attacker.tld"));
    }

    #[tokio::test]
    async fn serves_assets_snapshot_and_live_sse_without_polling() {
        let bus = Arc::new(EventBus::new());
        let handler: Arc<dyn UiCommandHandler> = Arc::new(EventBusOnlyHandler::new(bus.clone()));
        let (tx, rx) = watch::channel(false);
        let (addr, handle) = spawn_ui_server("127.0.0.1:0", bus.clone(), handler, rx)
            .await
            .unwrap();

        // 1. Static HTML asset
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(
            format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("Paperforge Fetch"));

        // 2. Unwired v2 endpoints return clean 501 JSON
        for (path, body) in [
            ("/api/search", b"{\"query\":\"knee mri\"}".as_slice()),
            ("/api/render-pdf", b"{\"doi\":\"10.1000/test\"}".as_slice()),
        ] {
            let mut s2 = TcpStream::connect(addr).await.unwrap();
            s2.write_all(
                format!(
                    "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            s2.write_all(body).await.unwrap();
            let mut resp2 = String::new();
            s2.read_to_string(&mut resp2).await.unwrap();
            assert!(
                resp2.starts_with("HTTP/1.1 501 Not Implemented"),
                "expected 501 for {path}, got {resp2}"
            );
        }

        // 3. SSE live push on manual_required
        let sse_stream = TcpStream::connect(addr).await.unwrap();
        let (r, mut w) = sse_stream.into_split();
        w.write_all(
            format!("GET /events HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut lines = BufReader::new(r).lines();

        let mut saw_snapshot = false;
        for _ in 0..20 {
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if line.starts_with("event: snapshot") {
                saw_snapshot = true;
                break;
            }
        }
        assert!(saw_snapshot, "SSE must emit initial snapshot immediately");

        bus.manual_required(PendingManualAction {
            action_id: "act_test_1".into(),
            paper_key: "doi:10.1016/j.test.2025.01".into(),
            doi: Some("10.1016/j.test.2025.01".into()),
            url: "https://www.sciencedirect.com/test".into(),
            publisher: Some("Elsevier".into()),
            channel: "browser".into(),
            scope: Some("publisher:elsevier".into()),
            reason: "institutional_sso".into(),
            solvable: true,
            instructions: Some("Sign in once".into()),
            created_at_ms: 1,
            timeout_secs: Some(120),
            state: "pending".into(),
        });

        let mut saw_manual = false;
        for _ in 0..20 {
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if line.contains("\"manual_required\"") && line.contains("act_test_1") {
                saw_manual = true;
                break;
            }
        }
        assert!(saw_manual, "SSE must stream manual_required live");

        let _ = tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
}
