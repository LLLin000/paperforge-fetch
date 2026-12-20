//! Zero-dependency local HTTP/1.1 + Server-Sent Events (SSE) HUD server.
//!
//! Strictly bound to loopback (`127.0.0.1` / `::1`) with Host/Origin checks.
//! Pushes real-time `EventBus` state updates over `/events` so the HUD never
//! polls the daemon.

use crate::domain::{ManualUnlockRequest, PaperRef, PendingManualAction};
use crate::error::{FetchError, Result};
use crate::events::EventBus;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_CSS: &str = include_str!("../ui/app.css");
const APP_JS: &str = include_str!("../ui/app.js");
const MANUAL_PROMPT_HTML: &str = include_str!("../ui/manual_prompt.html");

const PROMPT_WIDTH: i32 = 420;
#[cfg(target_os = "windows")]
const PROMPT_COLLAPSED_HEIGHT: i32 = 76;
const PROMPT_EXPANDED_HEIGHT: i32 = 600;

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

    fn search(&self, _params: Value) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async { Err(FetchError::Provider("search endpoint not wired".into())) })
    }

    fn parse_input(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async {
            Err(FetchError::Provider(
                "parse-input endpoint not wired".into(),
            ))
        })
    }

    fn control_job(
        &self,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async {
            Err(FetchError::Provider(
                "jobs/control endpoint not wired".into(),
            ))
        })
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
        Box::pin(async { Err(FetchError::Provider("render-pdf endpoint not wired".into())) })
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

/// Build the JSON state consumed by the companion manual-assist prompt page.
///
/// `total` is the batch size the caller started with; once a JobSummary exists
/// it supplies the authoritative counts. Snapshot paper entries provide the
/// live per-paper progress while an unmanaged CLI fetch is running.
pub fn build_manual_prompt_state(
    events: &EventBus,
    action: &PendingManualAction,
    title: Option<&str>,
    job_id: Option<&str>,
    total: usize,
) -> Value {
    let snap = events.snapshot();
    let current = snap.pending_manual_actions.get(&action.action_id);
    let active = current.is_some();
    let shown = current.unwrap_or(action);
    let mut entries: Vec<_> = snap
        .papers
        .values()
        .filter(|p| {
            job_id
                .map(|jid| p.job_id.as_deref() == Some(jid))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    entries.sort_by_key(|p| std::cmp::Reverse(p.updated_seq));

    let (mut effective_total, mut completed, mut ready, mut failed, mut manual, mut not_entitled) = (
        total.max(entries.len()),
        0usize,
        0usize,
        0usize,
        0usize,
        0usize,
    );
    if let Some(jid) = job_id {
        if let Some(job) = snap.jobs.get(jid) {
            effective_total = job.total.max(entries.len());
            completed = job.completed;
            failed = job.failed;
            for (key, count) in &job.counts {
                match key.as_str() {
                    "ready" => ready = *count,
                    "manual_required" | "unlocking" => manual = *count,
                    "not_entitled" => not_entitled = *count,
                    _ => {}
                }
            }
        }
    }
    let count_by_state = |wanted: &[&str]| -> usize {
        entries
            .iter()
            .filter(|p| wanted.contains(&p.lifecycle_state.as_deref().unwrap_or(p.state.as_str())))
            .count()
    };
    if ready == 0 {
        ready = count_by_state(&["ready"]);
    }
    if manual == 0 {
        manual = count_by_state(&["manual_required", "unlocking"]).max(if active { 1 } else { 0 });
    }
    if failed == 0 {
        failed = count_by_state(&["failed", "cancelled"]);
    }
    if not_entitled == 0 {
        not_entitled = count_by_state(&["not_entitled"]);
    }
    if completed == 0 {
        completed = ready + failed + not_entitled;
    }
    let terminal = ready + failed + manual + not_entitled;
    let running = effective_total.saturating_sub(terminal);
    let recent: Vec<Value> = entries
        .iter()
        .take(8)
        .map(|p| {
            json!({
                "paper": p.paper,
                "doi": p.doi,
                "state": p.lifecycle_state.as_deref().unwrap_or(p.state.as_str()),
                "message": p.message,
            })
        })
        .collect();
    let waiting_count = snap
        .manual_waiting_dois
        .get(&action.action_id)
        .map(Vec::len)
        .unwrap_or(0);
    json!({
        "active": active,
        "action": {
            "action_id": shown.action_id,
            "paper_key": shown.paper_key,
            "doi": shown.doi,
            "url": shown.url,
            "publisher": shown.publisher,
            "channel": shown.channel,
            "scope": shown.scope,
            "reason": shown.reason,
            "instructions": shown.instructions,
            "state": shown.state,
        },
        "title": title.or(shown.doi.as_deref()),
        "progress": {
            "total": effective_total,
            "completed": completed,
            "ready": ready,
            "running": running,
            "manual": manual,
            "failed": failed,
            "not_entitled": not_entitled,
            "active": running > 0,
        },
        "waiting_count": waiting_count,
        "recent": recent,
    })
}

/// Open a small companion prompt window next to the one-shot unlock browser.
///
/// The page polls a loopback-only `/state` endpoint so the user sees the
/// article, why manual action is needed, and the batch's live progress. The
/// server shuts down shortly after the action leaves the pending map.
pub async fn launch_manual_assist_prompt(
    events: Arc<EventBus>,
    action: PendingManualAction,
    title: Option<String>,
    job_id: Option<String>,
    total: usize,
) -> Result<()> {
    close_active_prompt();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let server_events = events.clone();
    let server_action = action.clone();
    let server_title = title.clone();
    let server_job = job_id.clone();
    let action_id = action.action_id.clone();
    let stop = Arc::new(AtomicBool::new(false));
    *ACTIVE_PROMPT_STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop.clone());
    let server_stop = stop.clone();
    let expanded = Arc::new(AtomicBool::new(false));
    let server_expanded = expanded.clone();
    tokio::spawn(async move {
        let mut finished_ticks = 0usize;
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if server_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if server_events.get_manual_action(&action_id).is_some() {
                        finished_ticks = 0;
                    } else {
                        finished_ticks += 1;
                        if finished_ticks >= 6 {
                            server_stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let ev = server_events.clone();
                    let act = server_action.clone();
                    let title = server_title.clone();
                    let job = server_job.clone();
                    let layout = server_expanded.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let mut raw = Vec::new();
                        loop {
                            let Ok(n) = stream.read(&mut buf).await else { return; };
                            if n == 0 || raw.len() > MAX_HEADER_BYTES { break; }
                            raw.extend_from_slice(&buf[..n]);
                            if raw.windows(4).any(|w| w == b"\r\n\r\n") { break; }
                        }
                        let req = String::from_utf8_lossy(&raw);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, ctype, body) = if path.starts_with("/state") {
                            let state = build_manual_prompt_state(
                                &ev,
                                &act,
                                title.as_deref(),
                                job.as_deref(),
                                total,
                            );
                            ("200 OK", "application/json; charset=utf-8", state.to_string())
                        } else if path.starts_with("/layout") {
                            let want = path.contains("expanded=1") || path.contains("expanded=true");
                            layout.store(want, Ordering::SeqCst);
                            ("204 No Content", "text/plain; charset=utf-8", String::new())
                        } else if path.starts_with("/favicon.ico") {
                            ("204 No Content", "text/plain", String::new())
                        } else {
                            ("200 OK", "text/html; charset=utf-8", MANUAL_PROMPT_HTML.to_string())
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            }
        }
    });
    let state_url = format!("http://{addr}/state");
    #[cfg(target_os = "windows")]
    {
        if let Some(pid) = spawn_native_widget(&state_url) {
            ACTIVE_PROMPT_PID.store(pid, Ordering::SeqCst);
            return Ok(());
        }
        tracing::warn!(
            "native NSH widget binary (paperforge-widget.exe) not found; falling back to embedded browser prompt window"
        );
        eprintln!(
            "paperforge-fetch: warning: native widget binary (paperforge-widget.exe) not found; falling back to embedded browser prompt window"
        );
        launch_prompt_window(&format!("http://{addr}/"), stop, expanded)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = spawn_native_widget(&state_url);
        launch_prompt_window(&format!("http://{addr}/"), stop, expanded)
    }
}

/// Locate the companion native manual-assist widget executable (`paperforge-widget.exe`
/// on Windows), checking `PAPERFORGE_WIDGET_BIN` first and then a sibling next to the
/// current executable. Returns `None` if unavailable or on non-Windows platforms.
pub fn native_widget_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let exe = match std::env::var_os("PAPERFORGE_WIDGET_BIN") {
            Some(val) if !val.is_empty() => std::path::PathBuf::from(val),
            _ => std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("paperforge-widget.exe")))?,
        };
        exe.is_file().then_some(exe)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Return `true` when the companion native widget executable is present on disk.
pub fn native_widget_available() -> bool {
    native_widget_path().is_some()
}

#[cfg(target_os = "windows")]
fn spawn_native_widget(state_url: &str) -> Option<u32> {
    let exe = native_widget_path()?;
    let child = Command::new(exe)
        .env("PAPERFORGE_STATE_URL", state_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    // One-shot placement on the primary monitor's top-right corner. No
    // continuous watcher: after this the user may drag the widget freely and
    // hover resize preserves that position.
    std::thread::spawn(move || {
        for _ in 0..50 {
            if let Some(hwnd) = win32_window::find_window_for_pid(pid) {
                std::thread::sleep(Duration::from_millis(120));
                win32_window::place_prompt_top_right(hwnd);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    Some(pid)
}

#[cfg(not(target_os = "windows"))]
fn spawn_native_widget(_state_url: &str) -> Option<u32> {
    None
}

/// Launch the HUD in a minimal frameless desktop app window (Edge/Chrome `--app=...`),
/// detached and never blocking the caller.
pub fn launch_hud_window(url: &str, width: u32, height: u32) -> Result<()> {
    launch_window_inner(url, width, height, None)
}

#[derive(Clone)]
struct PromptControl {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    stop: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    expanded: Arc<AtomicBool>,
}

fn launch_prompt_window(url: &str, stop: Arc<AtomicBool>, expanded: Arc<AtomicBool>) -> Result<()> {
    #[cfg(target_os = "windows")]
    let height = PROMPT_COLLAPSED_HEIGHT as u32;
    #[cfg(not(target_os = "windows"))]
    let height = PROMPT_EXPANDED_HEIGHT as u32;
    launch_window_inner(
        url,
        PROMPT_WIDTH as u32,
        height,
        Some(PromptControl { stop, expanded }),
    )
}

#[cfg(target_os = "windows")]
static ACTIVE_PROMPT_HWND: AtomicIsize = AtomicIsize::new(0);
#[cfg(target_os = "windows")]
static ACTIVE_PROMPT_PID: AtomicU32 = AtomicU32::new(0);
static ACTIVE_PROMPT_STOP: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
#[cfg(target_os = "windows")]
static PROMPT_COUNTER: AtomicU64 = AtomicU64::new(0);
static PROMPT_LAUNCH_LOCK: Mutex<()> = Mutex::new(());

fn launch_window_inner(
    url: &str,
    width: u32,
    height: u32,
    prompt: Option<PromptControl>,
) -> Result<()> {
    let w = width.clamp(340, 1280);
    let h = height.clamp(76, 1080);
    let app_arg = format!("--app={url}");
    let size_arg = format!("--window-size={w},{h}");
    let is_prompt = prompt.is_some();
    let _prompt_launch_guard = if is_prompt {
        Some(PROMPT_LAUNCH_LOCK.lock().unwrap_or_else(|e| e.into_inner()))
    } else {
        None
    };

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        win32_window::ensure_dpi_aware();

        let profile = if is_prompt {
            let n = PROMPT_COUNTER.fetch_add(1, Ordering::SeqCst);
            std::env::temp_dir().join(format!("paperforge-prompt-{}-{n}", std::process::id()))
        } else {
            std::env::temp_dir().join("paperforge-hud-profile")
        };
        let profile_arg = format!("--user-data-dir={}", profile.display());
        let position_arg = if is_prompt {
            let (px, py) = win32_window::prompt_initial_position(w as i32, h as i32);
            format!("--window-position={px},{py}")
        } else {
            "--window-position=40,40".to_string()
        };
        let prompt_control = prompt.clone();
        if is_prompt {
            // Hard single-window contract: close any previous prompt window
            // (including stale windows from earlier runs) before opening one.
            let old = ACTIVE_PROMPT_HWND.swap(0, Ordering::SeqCst);
            if old != 0 {
                close_window(old as *mut std::ffi::c_void);
            }
            let old_pid = ACTIVE_PROMPT_PID.swap(0, Ordering::SeqCst);
            if old_pid != 0 {
                kill_process_tree(old_pid);
            }
            close_prompt_windows();
        }
        let candidates = windows_browser_candidates();
        for exe in candidates {
            if std::path::Path::new(&exe).exists() || !exe.contains('\\') {
                let mut cmd = Command::new(&exe);
                if crate::browser::browser_no_sandbox_requested() {
                    cmd.arg("--no-sandbox");
                }
                cmd.args([
                    &app_arg,
                    &size_arg,
                    &profile_arg,
                    position_arg.as_str(),
                    "--new-window",
                    "--no-first-run",
                    "--disable-features=TranslateUI",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
                if let Ok(child) = cmd.spawn() {
                    if let Some(controller) = prompt_control.clone() {
                        ACTIVE_PROMPT_PID.store(child.id(), Ordering::SeqCst);
                        start_prompt_widget_watcher(child.id(), controller);
                    }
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
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let mac_browsers = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        for exe in mac_browsers {
            if std::path::Path::new(exe).exists()
                && Command::new(exe)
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
        Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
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
    // Prefer Chrome first: it is also the browser used for visible manual
    // unlock, and a dedicated prompt profile guarantees a separate visible
    // window instead of silently attaching to an existing Edge process.
    let mut list = vec![
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".to_string(),
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".to_string(),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        list.push(format!(r"{local}\Google\Chrome\Application\chrome.exe"));
        list.push(format!(r"{local}\Microsoft\Edge\Application\msedge.exe"));
    }
    list.push("msedge.exe".to_string());
    list.push("chrome.exe".to_string());
    list
}

#[cfg(target_os = "windows")]
#[allow(clippy::upper_case_acronyms)]
mod win32_window {
    use std::ffi::c_void;
    type HWND = *mut c_void;
    type LPARAM = isize;

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            callback: Option<unsafe extern "system" fn(HWND, LPARAM) -> i32>,
            lparam: LPARAM,
        ) -> i32;
        fn IsWindowVisible(hwnd: HWND) -> i32;
        fn IsWindow(hwnd: HWND) -> i32;
        fn GetClassNameW(hwnd: HWND, buffer: *mut u16, max_count: i32) -> i32;
        fn GetWindowTextW(hwnd: HWND, buffer: *mut u16, max_count: i32) -> i32;
        fn GetWindowRect(hwnd: HWND, rect: *mut Rect) -> i32;
        fn GetWindowLongW(hwnd: HWND, index: i32) -> i32;
        fn SetWindowLongW(hwnd: HWND, index: i32, new_long: i32) -> i32;
        fn SetLayeredWindowAttributes(hwnd: HWND, key: u32, alpha: u8, flags: u32) -> i32;
        fn SetWindowPos(
            hwnd: HWND,
            insert_after: HWND,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: HWND, process_id: *mut u32) -> u32;
        fn GetDpiForSystem() -> u32;
        fn PostMessageW(hwnd: HWND, msg: u32, wparam: usize, lparam: LPARAM) -> i32;
        fn MonitorFromWindow(hwnd: HWND, flags: u32) -> *mut c_void;
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
        fn SetProcessDPIAware() -> i32;
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            attribute: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
    }

    unsafe fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    unsafe fn title(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    unsafe fn rect(hwnd: HWND) -> Option<Rect> {
        let mut r = Rect::default();
        if GetWindowRect(hwnd, &mut r) == 0 {
            return None;
        }
        if r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some(r)
    }

    fn window_pid(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        pid
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let out = &mut *(lparam as *mut Vec<isize>);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let class = class_name(hwnd);
        if !class.starts_with("Chrome_WidgetWin") {
            return 1;
        }
        if rect(hwnd).is_none() {
            return 1;
        }
        let _ = title(hwnd);
        out.push(hwnd as isize);
        1
    }

    pub fn ensure_dpi_aware() {
        unsafe {
            if SetProcessDpiAwarenessContext(-4) == 0 {
                let _ = SetProcessDPIAware();
            }
        }
    }

    pub fn collect_chrome_windows() -> Vec<isize> {
        let mut out: Vec<isize> = Vec::new();
        unsafe {
            EnumWindows(Some(enum_proc), &mut out as *mut _ as LPARAM);
        }
        out
    }

    pub fn close_all_prompt_windows() {
        for h in collect_chrome_windows() {
            let t = unsafe { title(h as *mut c_void) };
            if t.contains("PaperForge ·") || t.contains("需要你完成一步") {
                close_window(h as *mut c_void);
            }
        }
    }

    pub fn close_window(hwnd: *mut c_void) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            if IsWindow(hwnd) != 0 {
                let _ = PostMessageW(hwnd, 0x0010, 0, 0); // WM_CLOSE
            }
        }
    }

    fn window_rect(hwnd: *mut c_void) -> Option<Rect> {
        unsafe { rect(hwnd) }
    }

    fn window_pid_pub(hwnd: *mut c_void) -> u32 {
        window_pid(hwnd)
    }

    pub fn prompt_initial_position(width: i32, height: i32) -> (i32, i32) {
        unsafe {
            let screen_w = GetSystemMetrics(0).max(width + 32);
            let screen_h = GetSystemMetrics(1).max(height + 32);
            let x = (screen_w - width - 16).max(0);
            let y = 16.min((screen_h - height).max(0));
            (x, y)
        }
    }

    pub fn find_window_for_pid(pid: u32) -> Option<isize> {
        struct Search {
            pid: u32,
            best: isize,
            area: i64,
        }
        unsafe extern "system" fn proc(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let state = &mut *(lparam as *mut Search);
            if window_pid(hwnd) != state.pid {
                return 1;
            }
            if let Some(r) = rect(hwnd) {
                let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
                if area > state.area {
                    state.area = area;
                    state.best = hwnd as isize;
                }
            }
            1
        }
        let mut search = Search {
            pid,
            best: 0,
            area: 0,
        };
        unsafe {
            EnumWindows(Some(proc), &mut search as *mut _ as LPARAM);
        }
        (search.best != 0).then_some(search.best)
    }

    pub fn place_prompt_top_right(hwnd: isize) {
        ensure_dpi_aware();
        let work = work_area(std::ptr::null_mut());
        let dpi = unsafe { GetDpiForSystem() };
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let width = (super::PROMPT_WIDTH as f32 * scale).round() as i32;
        let height = (super::PROMPT_COLLAPSED_HEIGHT as f32 * scale).round() as i32;
        let margin = (16.0 * scale).round() as i32;
        let x = (work.right - width - margin).max(work.left);
        let y = (work.top + margin).max(work.top);
        unsafe {
            let _ = SetWindowPos(
                hwnd as *mut c_void,
                usize::MAX as *mut c_void,
                x,
                y,
                width,
                height,
                0x0010 | 0x0040, // SWP_NOACTIVATE | SWP_SHOWWINDOW
            );
        }
    }

    pub fn style_prompt_window(hwnd: *mut c_void) {
        const GWL_STYLE: i32 = -16;
        const GWL_EXSTYLE: i32 = -20;
        const WS_POPUP: i32 = 0x8000_0000u32 as i32;
        const WS_VISIBLE: i32 = 0x1000_0000;
        const WS_CAPTION: i32 = 0x00C0_0000;
        const WS_THICKFRAME: i32 = 0x0004_0000;
        const WS_SYSMENU: i32 = 0x0008_0000;
        const WS_MINIMIZEBOX: i32 = 0x0002_0000;
        const WS_MAXIMIZEBOX: i32 = 0x0001_0000;
        const WS_BORDER: i32 = 0x0080_0000;
        const WS_DLGFRAME: i32 = 0x0040_0000;
        const WS_EX_APPWINDOW: i32 = 0x0004_0000;
        const WS_EX_LAYERED: i32 = 0x0008_0000;
        const WS_EX_TOOLWINDOW: i32 = 0x0000_0080;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_FRAMECHANGED: u32 = 0x0020;
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            let framed = WS_CAPTION
                | WS_THICKFRAME
                | WS_SYSMENU
                | WS_MINIMIZEBOX
                | WS_MAXIMIZEBOX
                | WS_BORDER
                | WS_DLGFRAME;
            SetWindowLongW(hwnd, GWL_STYLE, (style & !framed) | WS_POPUP | WS_VISIBLE);
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            SetWindowLongW(
                hwnd,
                GWL_EXSTYLE,
                (ex_style & !WS_EX_APPWINDOW) | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            );
            // Subtle glass translucency; CSS supplies the frosted surface.
            let _ = SetLayeredWindowAttributes(hwnd, 0, 242, 0x02);
            // Rounded corners on Windows 11; ignored on older Windows.
            let corner: i32 = 2;
            let _ = DwmSetWindowAttribute(hwnd, 33, &corner as *const i32 as *const c_void, 4);
            let _ = SetWindowPos(
                hwnd,
                usize::MAX as *mut c_void,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_prompt_bounds(hwnd: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_SHOWWINDOW: u32 = 0x0040;
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                usize::MAX as *mut c_void,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    fn work_area(hwnd: *mut c_void) -> Rect {
        unsafe {
            let mon = MonitorFromWindow(hwnd, 2); // MONITOR_DEFAULTTONEAREST
            if !mon.is_null() {
                let mut info = MonitorInfo {
                    cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                    rc_monitor: Rect::default(),
                    rc_work: Rect::default(),
                    dw_flags: 0,
                };
                if GetMonitorInfoW(mon, &mut info) != 0
                    && info.rc_work.right > info.rc_work.left
                    && info.rc_work.bottom > info.rc_work.top
                {
                    return info.rc_work;
                }
            }
            Rect {
                left: 0,
                top: 0,
                right: GetSystemMetrics(0),
                bottom: GetSystemMetrics(1),
            }
        }
    }

    fn window_area(hwnd: isize) -> i64 {
        window_rect(hwnd as *mut c_void)
            .map(|r| (r.right - r.left).max(0) as i64 * (r.bottom - r.top).max(0) as i64)
            .unwrap_or(0)
    }

    pub fn terminate_process_tree(pid: u32) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    pub fn run_prompt_widget_watcher(prompt_pid: u32, control: super::PromptControl) {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut prompt_hwnd: isize = 0;
        let mut styled = false;
        loop {
            if control.stop.load(Ordering::SeqCst) {
                if prompt_hwnd != 0 {
                    close_window(prompt_hwnd as *mut c_void);
                }
                std::thread::sleep(Duration::from_millis(250));
                terminate_process_tree(prompt_pid);
                break;
            }
            if started.elapsed() > Duration::from_secs(900) {
                break;
            }
            let windows = collect_chrome_windows();
            if prompt_hwnd == 0 {
                prompt_hwnd = windows
                    .iter()
                    .copied()
                    .filter(|h| window_pid_pub(*h as *mut c_void) == prompt_pid)
                    .max_by_key(|h| window_area(*h))
                    .unwrap_or(0);
                if prompt_hwnd != 0 {
                    super::ACTIVE_PROMPT_HWND.store(prompt_hwnd, Ordering::SeqCst);
                }
            }
            if prompt_hwnd != 0 && !windows.contains(&prompt_hwnd) {
                break;
            }
            if prompt_hwnd != 0 {
                if !styled {
                    style_prompt_window(prompt_hwnd as *mut c_void);
                    styled = true;
                }
                let expanded = control.expanded.load(Ordering::SeqCst);
                let width = super::PROMPT_WIDTH;
                let height = if expanded {
                    super::PROMPT_EXPANDED_HEIGHT
                } else {
                    super::PROMPT_COLLAPSED_HEIGHT
                };
                let work = work_area(prompt_hwnd as *mut c_void);
                let x = (work.right - width - 16).max(work.left);
                let y = (work.top + 16).max(work.top);
                let needs_resize = window_rect(prompt_hwnd as *mut c_void)
                    .map(|r| {
                        (r.right - r.left - width).abs() > 2
                            || (r.bottom - r.top - height).abs() > 2
                            || (r.left - x).abs() > 2
                            || (r.top - y).abs() > 2
                    })
                    .unwrap_or(true);
                if needs_resize {
                    set_prompt_bounds(prompt_hwnd as *mut c_void, x, y, width, height);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if prompt_hwnd != 0 {
            super::ACTIVE_PROMPT_HWND
                .compare_exchange(prompt_hwnd, 0, Ordering::SeqCst, Ordering::SeqCst)
                .ok();
        }
        super::ACTIVE_PROMPT_PID
            .compare_exchange(prompt_pid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
        terminate_process_tree(prompt_pid);
    }
}

#[cfg(target_os = "windows")]
fn close_window(hwnd: *mut std::ffi::c_void) {
    win32_window::close_window(hwnd);
}

#[cfg(target_os = "windows")]
fn close_prompt_windows() {
    win32_window::close_all_prompt_windows();
}

#[cfg(target_os = "windows")]
fn kill_process_tree(pid: u32) {
    win32_window::terminate_process_tree(pid);
}

/// Close any active companion prompt window right away (used when a manual
/// action reaches any terminal outcome, so no stale window survives).
pub fn close_active_prompt() {
    if let Some(stop) = ACTIVE_PROMPT_STOP
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        stop.store(true, Ordering::SeqCst);
    }
    #[cfg(target_os = "windows")]
    {
        let hwnd = ACTIVE_PROMPT_HWND.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            close_window(hwnd as *mut std::ffi::c_void);
        }
        let pid = ACTIVE_PROMPT_PID.swap(0, Ordering::SeqCst);
        if pid != 0 {
            kill_process_tree(pid);
        }
        close_prompt_windows();
    }
}

#[cfg(target_os = "windows")]
fn start_prompt_widget_watcher(prompt_pid: u32, control: PromptControl) {
    std::thread::spawn(move || {
        win32_window::run_prompt_widget_watcher(prompt_pid, control);
    });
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

    let mut parts = request_line.split_whitespace();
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
            write_json_response(
                write_half,
                code,
                reason,
                &json!({ "error": err.to_string() }),
            )
            .await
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
            write_static_response(
                &mut write_half,
                "text/css; charset=utf-8",
                APP_CSS.as_bytes(),
            )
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
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
                .await?;
            }
        },
        ("POST", "/api/parse-input") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.parse_input(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
                .await?;
            }
        },
        ("POST", "/api/jobs/control") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.control_job(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
                .await?;
            }
        },
        ("POST", "/api/export/citations") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.export_citations(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
                .await?;
            }
        },
        ("POST", "/api/export/paperforge") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.export_paperforge(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
                .await?;
            }
        },
        ("POST", "/api/render-pdf") => match parse_json_body(&req.body) {
            Ok(payload) => {
                let res = handler.render_pdf(payload).await;
                dispatch_json_endpoint(&mut write_half, res).await?;
            }
            Err(msg) => {
                write_json_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    &json!({ "error": msg }),
                )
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
    use crate::domain::{JobSummary, PendingManualAction};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn manual_prompt_state_reports_article_and_live_batch_progress() {
        let bus = EventBus::new();
        let action = PendingManualAction {
            action_id: "man-prompt-1".into(),
            paper_key: "doi:10.1016/j.test.2025.01".into(),
            doi: Some("10.1016/j.test.2025.01".into()),
            url: "https://www.sciencedirect.com/science/article/pii/S1".into(),
            publisher: Some("Elsevier".into()),
            channel: "publisher_sso".into(),
            scope: Some("publisher:elsevier".into()),
            reason: "Need institutional SSO".into(),
            solvable: true,
            instructions: Some("Sign in with your institution once.".into()),
            created_at_ms: 1,
            timeout_secs: Some(180),
            state: "pending".into(),
        };
        bus.manual_required(action.clone());
        bus.job_updated(JobSummary {
            job_id: "job-prompt".into(),
            name: Some("Batch".into()),
            state: "running".into(),
            total: 3,
            counts: [
                ("ready".to_string(), 1usize),
                ("manual_required".to_string(), 1),
                ("racing_lanes".to_string(), 1),
            ]
            .into_iter()
            .collect(),
            completed: 1,
            failed: 0,
            papers_per_sec: 0.0,
            eta_ms: None,
            updated_at_ms: 2,
        });
        bus.paper_lifecycle(
            "doi:10.1016/j.test.2025.01",
            Some("10.1016/j.test.2025.01"),
            "manual_required",
            Some("job-prompt"),
            Some("Need institutional SSO"),
        );
        let state = build_manual_prompt_state(
            &bus,
            &action,
            Some("A Clinical Study"),
            Some("job-prompt"),
            3,
        );
        assert_eq!(state["active"], true);
        assert_eq!(state["title"], "A Clinical Study");
        assert_eq!(state["progress"]["total"], 3);
        assert_eq!(state["progress"]["completed"], 1);
        assert_eq!(state["progress"]["ready"], 1);
        assert_eq!(state["progress"]["manual"], 1);
        assert_eq!(state["progress"]["running"], 1);
        assert_eq!(state["recent"][0]["doi"], "10.1016/j.test.2025.01");
        assert!(MANUAL_PROMPT_HTML.contains("需要你完成一步操作"));
        assert!(MANUAL_PROMPT_HTML.contains("fetch(\"/state\""));
        assert!(MANUAL_PROMPT_HTML.contains("当前批次进度"));
    }

    #[tokio::test]
    async fn refuses_non_loopback_bind() {
        let err = bind_ui_server("0.0.0.0:0").await.unwrap_err();
        assert!(err.to_string().contains("loopback"));
    }

    #[test]
    fn native_widget_path_respects_env_and_existence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nonexistent-widget.exe");
        let prev = std::env::var_os("PAPERFORGE_WIDGET_BIN");
        std::env::set_var("PAPERFORGE_WIDGET_BIN", &missing);
        assert!(native_widget_path().is_none());
        assert!(!native_widget_available());

        #[cfg(target_os = "windows")]
        {
            let existing = dir.path().join("paperforge-widget.exe");
            std::fs::write(&existing, b"stub").expect("write");
            std::env::set_var("PAPERFORGE_WIDGET_BIN", &existing);
            assert_eq!(native_widget_path().as_deref(), Some(existing.as_path()));
            assert!(native_widget_available());
        }

        match prev {
            Some(v) => std::env::set_var("PAPERFORGE_WIDGET_BIN", v),
            None => std::env::remove_var("PAPERFORGE_WIDGET_BIN"),
        }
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
