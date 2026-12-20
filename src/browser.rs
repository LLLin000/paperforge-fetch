//! Real-Chromium browser resolution & one-shot manual unlock lane.
//!
//! Uses Chrome DevTools Protocol (`chromiumoxide`) event streams
//! (`EventLoadEventFired`, `EventFrameNavigated`, `EventNavigatedWithinDocument`,
//! `EventLifecycleEvent`, `EventResponseReceived`) — NO polling loops and NO
//! hardcoded multi-second sleeps.
//!
//! Strict compliance:
//! - Detects login, SSO, MFA, legal challenges, and genuine `NotEntitled` paywalls
//!   instead of bypassing them. Never solves CAPTCHAs or WAFs.
//! - On Windows/Unix, `close_browser` performs graceful close -> wait -> OS
//!   process-tree kill so ZERO orphan Chrome/Chromium child processes survive.

use crate::domain::Format;
use crate::error::{FetchError, Result};
use crate::session_vault::SavedCookie;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[cfg(feature = "browser")]
use chromiumoxide::{Browser, BrowserConfig, Handler};
#[cfg(feature = "browser")]
use futures_util::StreamExt;
use std::path::{Path, PathBuf};
#[cfg(feature = "browser")]
use tokio_util::sync::CancellationToken;

/// Return `true` only when the operator explicitly opted into `--no-sandbox`
/// (e.g., inside a containerized Linux environment lacking user namespaces).
#[cfg(any(feature = "browser", target_os = "windows"))]
pub(crate) fn browser_no_sandbox_requested() -> bool {
    browser_no_sandbox_env_value(
        std::env::var("PAPERFORGE_FETCH_BROWSER_NO_SANDBOX")
            .ok()
            .as_deref(),
    )
}

#[cfg(any(feature = "browser", target_os = "windows", test))]
fn browser_no_sandbox_env_value(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn find_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Detect a local Chromium-family browser executable (Chrome, Edge, Chromium,
/// or Brave). Works identically both with and without `--features browser`.
///
/// If `configured` is provided, only that path (or bare executable name on
/// `PATH`) is checked so diagnostics accurately report broken explicit paths.
pub fn detect_browser_executable(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        if path.as_os_str().is_empty() {
            // Fall through to auto-detection for empty path.
        } else if path.is_file() {
            return Some(path.to_path_buf());
        } else if path.components().count() == 1 {
            if let Some(name) = path.to_str() {
                if let Some(found) = find_executable_in_path(name) {
                    return Some(found);
                }
            }
            return None;
        } else {
            return None;
        }
    }

    #[cfg(feature = "browser")]
    {
        if let Ok(path) = chromiumoxide::detection::default_executable(
            chromiumoxide::detection::DetectionOptions::default(),
        ) {
            if path.is_file() {
                return Some(path);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut candidates = vec![
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"),
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
            candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
            candidates.push(base.join(r"Chromium\Application\chrome.exe"));
        }
        for path in candidates {
            if path.is_file() {
                return Some(path);
            }
        }
        for bin in ["chrome.exe", "msedge.exe", "chromium.exe", "brave.exe"] {
            if let Some(found) = find_executable_in_path(bin) {
                return Some(found);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    {
        let candidates = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        for path in candidates {
            let pb = PathBuf::from(path);
            if pb.is_file() {
                return Some(pb);
            }
        }
        for bin in [
            "google-chrome",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ] {
            if let Some(found) = find_executable_in_path(bin) {
                return Some(found);
            }
        }
        None
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for bin in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
        ] {
            if let Some(found) = find_executable_in_path(bin) {
                return Some(found);
            }
        }
        let candidates = [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
            "/snap/bin/chromium",
        ];
        for path in candidates {
            let pb = PathBuf::from(path);
            if pb.is_file() {
                return Some(pb);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserStatus {
    CandidateFound,
    NeedsLogin,
    Challenge,
    NotEntitled,
    Unsupported,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserResolution {
    pub status: BrowserStatus,
    pub final_url: Option<String>,
    pub pdf_url: Option<String>,
    pub title: Option<String>,
    pub message: Option<String>,
    #[serde(default)]
    pub html_available: bool,
}

/// Fulltext payload retrieved inside an authenticated browser session, along
/// with sanitized session cookies to persist into the personal SessionVault.
#[derive(Debug, Clone)]
pub struct BrowserDocument {
    pub bytes: Vec<u8>,
    pub format: Format,
    pub final_url: String,
    pub pdf_url: Option<String>,
    pub title: Option<String>,
    pub cookies: Vec<SavedCookie>,
}

/// Category of legitimate one-shot user intervention.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManualUnlockKind {
    PublisherSso,
    Challenge,
    WebVpnLogin,
}

impl ManualUnlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PublisherSso => "publisher_sso",
            Self::Challenge => "challenge",
            Self::WebVpnLogin => "webvpn_login",
        }
    }
}

/// Low-level result of running an interactive manual-unlock session in a browser.
#[derive(Debug, Clone)]
pub enum InteractiveUnlockResult {
    Fetched(BrowserDocument),
    NotEntitled(String),
    TimedOut(String),
    Cancelled(String),
    Failed(String),
}

/// Kill an OS process and its entire descendant tree so no orphaned Chrome
/// renderer/GPU/utility/crashpad processes survive.
pub async fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new("taskkill");
                cmd.args(["/F", "/T", "/PID", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW);
                let _ = cmd.status();
            }),
        )
        .await;
    }
    #[cfg(unix)]
    {
        let _ = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::task::spawn_blocking(move || {
                let pid_str = pid.to_string();
                let _ = std::process::Command::new("pkill")
                    .args(["-TERM", "-P", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                std::thread::sleep(Duration::from_millis(150));
                let _ = std::process::Command::new("pkill")
                    .args(["-KILL", "-P", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }),
        )
        .await;
    }
}

/// Check whether an OS PID is still alive (useful in lifecycle verification tests).
pub async fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new("tasklist");
                cmd.args(["/FI", &format!("PID eq {pid}"), "/NH"])
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW);
                match cmd.output() {
                    Ok(out) => {
                        let text = String::from_utf8_lossy(&out.stdout);
                        text.contains(&pid.to_string())
                    }
                    Err(_) => false,
                }
            }),
        )
        .await;
        matches!(res, Ok(Ok(true)))
    }
    #[cfg(unix)]
    {
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            }),
        )
        .await;
        matches!(res, Ok(Ok(true)))
    }
}

/// Close a spawned browser gracefully, wait for exit, force kill if needed,
/// and reap the full OS process tree so zero orphaned Chrome processes remain.
#[cfg(feature = "browser")]
pub async fn close_browser(browser: &mut Browser) {
    let pid = browser.get_mut_child().and_then(|c| c.inner.id());
    let _ = tokio::time::timeout(Duration::from_secs(2), browser.close()).await;
    let waited = tokio::time::timeout(Duration::from_secs(2), browser.wait()).await;
    let exited = matches!(waited, Ok(Ok(Some(_)))) || browser.try_wait().ok().flatten().is_some();
    if !exited {
        let _ = tokio::time::timeout(Duration::from_secs(2), browser.kill()).await;
    }
    if let Some(pid) = pid {
        kill_process_tree(pid).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), browser.wait()).await;
}

/// Launch one persistent Chromium process. The caller owns the returned
/// `Browser`/`Handler` and keeps a single CDP pump alive for many pages.
#[cfg(feature = "browser")]
pub async fn launch_browser_session(
    profile_dir: &Path,
    executable: Option<&Path>,
    headless: bool,
    timeout: Duration,
) -> Result<(Browser, Handler)> {
    std::fs::create_dir_all(profile_dir)
        .map_err(|e| FetchError::Provider(format!("browser: create profile dir: {e}")))?;
    let timeout = timeout.max(Duration::from_secs(30));
    // Do NOT ship Chromiumoxide's default `--enable-automation` flag or any
    // fingerprint-spoofing flags; keep only standard profile launch flags.
    let mut builder = BrowserConfig::builder()
        .disable_default_args()
        .user_data_dir(profile_dir)
        .launch_timeout(timeout.max(Duration::from_secs(20)))
        .request_timeout(timeout)
        .args(["no-first-run", "no-default-browser-check"]);
    #[cfg(target_os = "linux")]
    {
        builder = builder.arg("disable-dev-shm-usage");
    }
    if headless {
        builder = builder.new_headless_mode();
    } else {
        // Manual-unlock browser: compact, non-maximized window leaves a
        // stable column for the companion prompt instead of covering it.
        // Chromiumoxide always injects `--disable-extensions` when no
        // extension is configured, which makes Cloudflare/Turnstile render an
        // inert checkbox on some publishers. Load a tiny inert MV3 extension
        // so Chrome starts as a normal profile instead.
        let ext_dir = profile_dir
            .parent()
            .unwrap_or(profile_dir)
            .join("paperforge-browser-ext");
        let _ = std::fs::create_dir_all(&ext_dir);
        let manifest = ext_dir.join("manifest.json");
        if !manifest.exists() {
            let _ = std::fs::write(
                &manifest,
                r#"{"manifest_version":3,"name":"PaperForge Browser Session","version":"1.0"}"#,
            );
        }
        builder = builder
            .with_head()
            .window_size(700, 760)
            .arg(("window-position", "20,30"))
            .extension(ext_dir.to_string_lossy().to_string());
    }
    if let Some(ex) = detect_browser_executable(executable) {
        builder = builder.chrome_executable(ex);
    } else if let Some(ex) = executable {
        builder = builder.chrome_executable(ex);
    }
    if browser_no_sandbox_requested() {
        builder = builder.no_sandbox();
    }
    let config = builder
        .build()
        .map_err(|e| FetchError::Provider(format!("browser: config: {e}")))?;
    Browser::launch(config)
        .await
        .map_err(|e| FetchError::Provider(format!("browser: launch chrome: {e}")))
}

/// Resolve a DOI in an already-running persistent browser using event-driven
/// CDP navigation/lifecycle listeners. Never solves CAPTCHAs or bypasses WAFs.
#[cfg(feature = "browser")]
pub async fn resolve_with_browser(
    browser: &Browser,
    doi: &str,
    timeout: Duration,
) -> Result<BrowserResolution> {
    validate_doi(doi)?;
    let url = format!("https://doi.org/{}", doi.trim());
    Ok(run_resolve(browser, &url, timeout.max(Duration::from_secs(30))).await)
}

/// Launch real Chrome/Chromium with a persistent profile, resolve `doi`, and
/// cleanly close the full process tree before returning.
#[cfg(feature = "browser")]
pub async fn resolve_pdf_url(
    doi: &str,
    profile_dir: &Path,
    executable: Option<&Path>,
    headless: bool,
    timeout: Duration,
) -> Result<BrowserResolution> {
    let doi = doi.trim();
    validate_doi(doi)?;
    let timeout = timeout.max(Duration::from_secs(30));
    let url = format!("https://doi.org/{doi}");
    let (mut browser, handler) =
        launch_browser_session(profile_dir, executable, headless, timeout).await?;
    let handle = handler_task(handler);
    let res = run_resolve(&browser, &url, timeout).await;
    close_browser(&mut browser).await;
    handle.abort();
    Ok(res)
}

/// Navigate a real browser session to `url` (event-driven, zero hardcoded
/// sleeps), fetch the PDF inside that browser context, and clean up the process
/// tree before returning.
#[cfg(feature = "browser")]
pub async fn fetch_pdf_bytes(
    url: &str,
    profile_dir: &Path,
    executable: Option<&Path>,
    headless: bool,
    timeout: Duration,
) -> Result<Vec<u8>> {
    crate::providers::parse_url(url)
        .ok_or_else(|| FetchError::InvalidInput(format!("invalid browser URL: {url}")))?;
    let timeout = timeout.max(Duration::from_secs(30));
    let (mut browser, handler) =
        launch_browser_session(profile_dir, executable, headless, timeout).await?;
    let handle = handler_task(handler);
    let doc = fetch_document_with_session(&browser, url, timeout).await;
    close_browser(&mut browser).await;
    handle.abort();
    let doc = doc?;
    if doc.format != Format::Pdf || !crate::domain::looks_like_pdf(&doc.bytes) {
        return Err(FetchError::Provider(format!(
            "browser fetched non-PDF ({:?}, {} bytes) from {}",
            doc.format,
            doc.bytes.len(),
            doc.final_url
        )));
    }
    Ok(doc.bytes)
}

/// Open a visible persistent browser at `start_url`, wait (bounded) for the
/// user to log in and press Enter in the terminal, then return the captured
/// non-expired, non-empty cookies relevant to `start_url`'s host (falling back
/// to all live cookies when none match). Does NOT persist to the vault — the
/// CLI caller does that.
#[cfg(feature = "browser")]
pub async fn interactive_publisher_login(
    profile_dir: &Path,
    executable: Option<&Path>,
    start_url: &str,
    timeout: Duration,
) -> Result<Vec<SavedCookie>> {
    let parsed = crate::providers::parse_url(start_url).ok_or_else(|| {
        FetchError::InvalidInput(format!("invalid publisher login URL: {start_url}"))
    })?;
    if parsed.host_str().is_none() {
        return Err(FetchError::InvalidInput(format!(
            "publisher login URL has no host: {start_url}"
        )));
    }
    let timeout = timeout.max(Duration::from_secs(30));
    let (mut browser, handler) =
        launch_browser_session(profile_dir, executable, false, timeout).await?;
    let handle = handler_task(handler);
    let result: Result<Vec<SavedCookie>> = async {
        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| FetchError::Provider(format!("browser: create page: {e}")))?;
        page.goto(start_url)
            .await
            .map_err(|e| FetchError::Provider(format!("browser: open publisher login page: {e}")))?;
        eprintln!(
            "Log in to the publisher in the opened browser window, then return here and press Enter to save cookies (waiting up to {timeout:?})..."
        );
        let read = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        });
        match tokio::time::timeout(timeout, read).await {
            Err(_) => Err(FetchError::Timeout(format!(
                "publisher login timed out after {timeout:?} waiting for Enter"
            ))),
            Ok(Err(e)) => Err(FetchError::Provider(format!(
                "browser: wait for Enter failed: {e}"
            ))),
            Ok(Ok(Err(e))) => Err(FetchError::Io(e)),
            Ok(Ok(Ok(_))) => {
                let raw = browser
                    .get_cookies()
                    .await
                    .map_err(|e| FetchError::Provider(format!("browser: get cookies: {e}")))?;
                let mapped: Vec<SavedCookie> = raw
                    .into_iter()
                    .map(|c| SavedCookie {
                        name: c.name,
                        value: c.value,
                        domain: Some(c.domain),
                        path: Some(c.path),
                        expires_at_ms: if c.expires > 0.0 {
                            Some((c.expires * 1000.0) as u64)
                        } else {
                            None
                        },
                        secure: c.secure,
                        http_only: c.http_only,
                    })
                    .collect();
                Ok(filter_login_cookies(mapped, start_url, now_epoch_ms()))
            }
        }
    }
    .await;
    close_browser(&mut browser).await;
    handle.abort();
    result
}

#[cfg(not(feature = "browser"))]
pub async fn interactive_publisher_login(
    profile_dir: &Path,
    executable: Option<&Path>,
    start_url: &str,
    timeout: Duration,
) -> Result<Vec<SavedCookie>> {
    let _ = (profile_dir, executable, start_url, timeout);
    Err(FetchError::Config(
        "publisher login requires building with --features browser".into(),
    ))
}

#[cfg(feature = "browser")]
fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep non-empty, non-expired cookies relevant to `start_url`'s host (host +
/// parent suffix, subdomains included); if none are relevant, fall back to all
/// live cookies. Session cookies (`expires_at_ms` None/0) are kept.
pub fn filter_login_cookies(
    cookies: Vec<SavedCookie>,
    start_url: &str,
    now_ms: u64,
) -> Vec<SavedCookie> {
    let live: Vec<SavedCookie> = cookies
        .into_iter()
        .filter(|c| !c.value.trim().is_empty() && !c.is_expired(now_ms))
        .collect();
    let mut allowed: Vec<String> = Vec::new();
    if let Ok(parsed) = url::Url::parse(start_url) {
        if let Some(host) = parsed.host_str() {
            let h = host.to_ascii_lowercase();
            allowed.push(h.clone());
            let parts: Vec<&str> = h.split('.').collect();
            if parts.len() >= 2 {
                let parent = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
                if !allowed.contains(&parent) {
                    allowed.push(parent);
                }
            }
        }
    }
    if allowed.is_empty() {
        return live;
    }
    let mut relevant: Vec<SavedCookie> = Vec::new();
    let mut fallback: Vec<SavedCookie> = Vec::new();
    for cookie in live {
        let dom = cookie
            .domain
            .as_deref()
            .unwrap_or("")
            .trim_start_matches('.')
            .to_ascii_lowercase();
        let hit = allowed.iter().any(|a| {
            crate::session_vault::domain_matches_host(&dom, a)
                || crate::session_vault::domain_matches_host(a, &dom)
        });
        if hit {
            relevant.push(cookie.clone());
        }
        fallback.push(cookie);
    }
    if relevant.is_empty() {
        fallback
    } else {
        relevant
    }
}

/// Fetch raw PDF bytes inside an already-running browser session (backwards
/// compatible wrapper over `fetch_document_with_session`).
#[cfg(feature = "browser")]
pub async fn fetch_pdf_with_session(
    browser: &Browser,
    url: &str,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let doc = fetch_document_with_session(browser, url, timeout).await?;
    if doc.format != Format::Pdf || !crate::domain::looks_like_pdf(&doc.bytes) {
        return Err(FetchError::Provider(format!(
            "browser fetched non-PDF ({:?}, {} bytes) from {}",
            doc.format,
            doc.bytes.len(),
            doc.final_url
        )));
    }
    Ok(doc.bytes)
}

/// Render arbitrary verified HTML markup into a print-quality searchable PDF
/// via headless Chromium CDP `Page.printToPDF`. Uses `page.set_content` so no
/// external network requests are required.
#[cfg(feature = "browser")]
pub async fn print_html_to_pdf_with_browser(
    browser: &Browser,
    html: &str,
    timeout: Duration,
) -> Result<Vec<u8>> {
    use chromiumoxide::cdp::browser_protocol::page::PrintToPdfParams;
    if html.trim().is_empty() {
        return Err(FetchError::InvalidInput("empty HTML for printToPDF".into()));
    }
    let timeout = timeout.max(Duration::from_secs(20));
    tokio::time::timeout(timeout, async {
        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| FetchError::Browser(format!("printToPDF new_page: {e}")))?;
        let res = async {
            page.set_content(html)
                .await
                .map_err(|e| FetchError::Browser(format!("printToPDF set_content: {e}")))?;
            let params = PrintToPdfParams::builder()
                .print_background(true)
                .prefer_css_page_size(true)
                .display_header_footer(true)
                .header_template("<div style='width:100%;font-family:Arial,sans-serif;font-size:7pt;color:#64748b;padding:0 15mm;display:flex;justify-content:space-between;'><span class='title'></span><span>Paperforge Academic Reprint</span></div>")
                .footer_template("<div style='width:100%;font-family:Arial,sans-serif;font-size:7pt;color:#64748b;padding:0 15mm;display:flex;justify-content:space-between;border-top:0.4pt solid #e2e8f0;padding-top:3pt;'><span>Verified Fulltext Edition</span><span>Page <span class='pageNumber'></span> of <span class='totalPages'></span></span></div>")
                .build();
            let bytes = page
                .pdf(params)
                .await
                .map_err(|e| FetchError::Browser(format!("Page.printToPDF failed: {e}")))?;
            if !crate::domain::looks_like_pdf(&bytes) {
                return Err(FetchError::Browser("Page.printToPDF returned non-PDF".into()));
            }
            Ok(bytes)
        }
        .await;
        let _ = page.close().await;
        res
    })
    .await
    .map_err(|_| FetchError::Browser(format!("printToPDF timed out after {timeout:?}")))?
}

/// Fetch PDF (or verified HTML fulltext if no PDF is available) inside an
/// already-running authenticated browser session, using CDP load/lifecycle
/// events (no polling loops, no hardcoded sleeps). Also exports sanitized
/// domain cookies so callers can persist them into `SessionVault`.
#[cfg(feature = "browser")]
pub async fn fetch_document_with_session(
    browser: &Browser,
    url: &str,
    timeout: Duration,
) -> Result<BrowserDocument> {
    crate::providers::parse_url(url)
        .ok_or_else(|| FetchError::InvalidInput(format!("invalid browser URL: {url}")))?;
    let timeout = timeout.max(Duration::from_secs(30));
    tokio::time::timeout(timeout, async {
        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| FetchError::Provider(format!("browser: create page: {e}")))?;
        let outcome = async {
            let nav = navigate_and_settle(&page, url, timeout).await?;
            fetch_from_settled_page(browser, &page, &nav).await
        }
        .await;
        let _ = page.close().await;
        outcome
    })
    .await
    .map_err(|_| FetchError::Provider(format!("browser: timed out after {timeout:?}")))?
}

/// Bring the visible Chrome window owned by `pid` to the foreground and keep it
/// focused. Chrome is launched from a background/daemon process, so an OS
/// foreground lock can otherwise leave the verification page behind another app
/// even after CDP `Page.bringToFront`.
#[cfg(all(target_os = "windows", feature = "browser"))]
pub fn focus_visible_browser_window(pid: u32) {
    use std::ffi::c_void;

    type HWnd = *mut c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(HWnd, isize) -> i32>,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: HWnd, process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: HWnd) -> i32;
        fn GetWindowTextLengthW(hwnd: HWnd) -> i32;
        fn ShowWindow(hwnd: HWnd, cmd: i32) -> i32;
        fn BringWindowToTop(hwnd: HWnd) -> i32;
        fn SetForegroundWindow(hwnd: HWnd) -> i32;
        fn GetForegroundWindow() -> HWnd;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
        fn SetFocus(hwnd: HWnd) -> HWnd;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    struct FindCtx {
        pid: u32,
        hwnd: HWnd,
    }

    unsafe extern "system" fn find_window(hwnd: HWnd, lparam: isize) -> i32 {
        let ctx = unsafe { &mut *(lparam as *mut FindCtx) };
        let mut owner = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut owner as *mut u32);
        }
        if owner == ctx.pid
            && unsafe { IsWindowVisible(hwnd) } != 0
            && unsafe { GetWindowTextLengthW(hwnd) } > 0
        {
            ctx.hwnd = hwnd;
            return 0;
        }
        1
    }

    let mut ctx = FindCtx {
        pid,
        hwnd: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(find_window), (&mut ctx as *mut FindCtx) as isize);
    }
    if ctx.hwnd.is_null() {
        return;
    }
    unsafe {
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, std::ptr::null_mut())
        };
        let current_thread = GetCurrentThreadId();
        if foreground_thread != 0 && foreground_thread != current_thread {
            AttachThreadInput(current_thread, foreground_thread, 1);
        }
        ShowWindow(ctx.hwnd, 9); // SW_RESTORE
        BringWindowToTop(ctx.hwnd);
        SetForegroundWindow(ctx.hwnd);
        SetFocus(ctx.hwnd);
        if foreground_thread != 0 && foreground_thread != current_thread {
            AttachThreadInput(current_thread, foreground_thread, 0);
        }
    }
}

#[cfg(not(all(target_os = "windows", feature = "browser")))]
pub fn focus_visible_browser_window(_pid: u32) {}

/// Event-driven One-Shot Manual Unlock inside an already-running visible
/// persistent browser window.
///
/// Opens ONE tab at `url`, listens strictly to CDP navigation/load/lifecycle/
/// response events (NO polling), waits for the user to complete login/SSO/MFA/
/// challenge ONCE, immediately captures cookies, and fetches the PDF (or HTML
/// fulltext) inside that SAME authenticated session before returning.
#[cfg(feature = "browser")]
pub async fn interactive_manual_unlock(
    browser: &Browser,
    url: &str,
    scope_domains: &[String],
    kind: ManualUnlockKind,
    timeout: Duration,
    cancel: CancellationToken,
    browser_pid: Option<u32>,
) -> InteractiveUnlockResult {
    use chromiumoxide::cdp::browser_protocol::network::EventResponseReceived;
    use chromiumoxide::cdp::browser_protocol::page::{
        EventFrameNavigated, EventLifecycleEvent, EventLoadEventFired,
        EventNavigatedWithinDocument, SetLifecycleEventsEnabledParams,
    };

    if crate::providers::parse_url(url).is_none() {
        return InteractiveUnlockResult::Failed(format!("invalid manual unlock URL: {url}"));
    }

    let page = match browser.new_page("about:blank").await {
        Ok(p) => p,
        Err(e) => return InteractiveUnlockResult::Failed(format!("create browser page: {e}")),
    };

    let _ = page
        .execute(SetLifecycleEventsEnabledParams::new(true))
        .await;
    let Ok(mut load_events) = page.event_listener::<EventLoadEventFired>().await else {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed("subscribe CDP load events failed".into());
    };
    let Ok(mut nav_events) = page.event_listener::<EventFrameNavigated>().await else {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed("subscribe CDP frame navigation failed".into());
    };
    let Ok(mut spa_events) = page.event_listener::<EventNavigatedWithinDocument>().await else {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed("subscribe CDP SPA navigation failed".into());
    };
    let Ok(mut lifecycle_events) = page.event_listener::<EventLifecycleEvent>().await else {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed("subscribe CDP lifecycle events failed".into());
    };
    let Ok(mut response_events) = page.event_listener::<EventResponseReceived>().await else {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed("subscribe CDP response events failed".into());
    };

    if let Err(e) = page.goto(url).await {
        let _ = page.close().await;
        return InteractiveUnlockResult::Failed(format!("navigate to {url}: {e}"));
    }
    let _ = page.bring_to_front().await;
    if let Some(pid) = browser_pid {
        focus_visible_browser_window(pid);
    }

    let deadline = tokio::time::Instant::now() + timeout.max(Duration::from_secs(5));
    let mut detected_pdf_response_url: Option<String> = None;
    let mut pdf_nav_attempts = 0usize;
    let mut last_pdf_nav: Option<(String, tokio::time::Instant)> = None;

    let outcome = loop {
        // Event-driven plus a low-frequency safety tick: after a human solves
        // a challenge, late JS content or a failed in-page PDF fetch used to
        // leave the loop waiting for an event that never arrives.
        let should_inspect = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                break InteractiveUnlockResult::TimedOut(format!(
                    "manual unlock timed out after {}s without completion",
                    timeout.as_secs()
                ));
            }
            ev = load_events.next() => {
                if ev.is_none() {
                    break InteractiveUnlockResult::Failed("browser tab closed before unlock completed".into());
                }
                true
            }
            ev = nav_events.next() => {
                if ev.is_none() {
                    break InteractiveUnlockResult::Failed("browser tab closed before unlock completed".into());
                }
                false
            }
            ev = spa_events.next() => {
                if ev.is_none() {
                    break InteractiveUnlockResult::Failed("browser tab closed before unlock completed".into());
                }
                true
            }
            ev = lifecycle_events.next() => {
                match ev {
                    None => break InteractiveUnlockResult::Failed("browser lifecycle stream closed".into()),
                    Some(e) => matches!(
                        e.name.as_str(),
                        "load" | "networkIdle" | "networkAlmostIdle"
                    ),
                }
            }
            ev = response_events.next() => {
                match ev {
                    None => break InteractiveUnlockResult::Failed("browser network stream closed".into()),
                    Some(e) => {
                        let mime = e.response.mime_type.to_ascii_lowercase();
                        if mime.contains("application/pdf") {
                            detected_pdf_response_url = Some(e.response.url.clone());
                            true
                        } else {
                            false
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(1500)) => true,
        };

        if !should_inspect {
            continue;
        }

        let current_url = page
            .url()
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| url.to_string());

        if let Some(pdf_resp_url) = detected_pdf_response_url.clone() {
            if let Ok(bytes) = fetch_url_in_page(&page, &pdf_resp_url).await {
                if crate::domain::looks_like_pdf(&bytes) {
                    let cookies =
                        collect_relevant_cookies(browser, &current_url, scope_domains).await;
                    break InteractiveUnlockResult::Fetched(BrowserDocument {
                        bytes,
                        format: Format::Pdf,
                        final_url: current_url,
                        pdf_url: Some(pdf_resp_url),
                        title: None,
                        cookies,
                    });
                }
            }
        }

        let Ok(ex) = extract_dom(&page).await else {
            continue;
        };
        if ex.hard_block {
            break InteractiveUnlockResult::Failed(
                "host_blocked: site refused access without a solvable verification step".into(),
            );
        }
        let res = classify(&current_url, &ex);
        match res.status {
            BrowserStatus::NeedsLogin | BrowserStatus::Challenge => {
                // Still on login/SSO/MFA/challenge — keep waiting for user completion.
                continue;
            }
            BrowserStatus::NotEntitled => {
                // Confirmed paywall/no subscription — stop immediately!
                break InteractiveUnlockResult::NotEntitled(
                    res.message
                        .unwrap_or_else(|| "institution does not have subscription access".into()),
                );
            }
            BrowserStatus::CandidateFound => {
                let nav = SettledNavigation {
                    final_url: current_url.clone(),
                    direct_pdf_url: detected_pdf_response_url.clone().or(res.pdf_url.clone()),
                };
                match fetch_from_settled_page_with_domains(browser, &page, &nav, scope_domains)
                    .await
                {
                    Ok(doc) => break InteractiveUnlockResult::Fetched(doc),
                    Err(_) if kind == ManualUnlockKind::WebVpnLogin => {
                        // WebVPN portal finished login; wait if redirecting or return cookies if ready
                        continue;
                    }
                    Err(_) => {
                        // The page contains a PDF target but the in-page fetch was
                        // rejected (challenge/CORS). Navigate the real tab to it
                        // so a human can finish verification if needed.
                        if let Some(pdf_url) = nav.direct_pdf_url.clone() {
                            let now = tokio::time::Instant::now();
                            let fresh = last_pdf_nav
                                .as_ref()
                                .map(|(u, t)| {
                                    u != &pdf_url || now.duration_since(*t) > Duration::from_secs(8)
                                })
                                .unwrap_or(true);
                            if fresh && pdf_nav_attempts < 4 {
                                pdf_nav_attempts += 1;
                                last_pdf_nav = Some((pdf_url.clone(), now));
                                let _ = page.goto(pdf_url).await;
                            }
                        }
                        continue;
                    }
                }
            }
            BrowserStatus::Unsupported | BrowserStatus::Error => {
                // Intermediate redirect page (e.g. Elsevier `Redirecting`); wait for next CDP event.
                continue;
            }
        }
    };

    let _ = page.close().await;
    if matches!(outcome, InteractiveUnlockResult::Cancelled(_)) {
        crate::ui_server::close_active_prompt();
    }
    outcome
}

#[cfg(feature = "browser")]
fn url_looks_like_pdf(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    u.contains(".pdf")
        || u.contains("/pdf/")
        || u.contains("/pdfft")
        || u.contains("pdfdirect")
        || u.contains("pdf.sciencedirectassets.com")
        || u.contains("/content/pdf/")
        || u.contains("/article-pdf/")
}

#[cfg(feature = "browser")]
fn looks_like_challenge_or_login(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "just a moment",
        "请稍候",
        "安全验证",
        "checking your browser",
        "verify you",
        "are you a robot",
        "attention required",
        "cloudflare",
        "turnstile",
        "security verification",
        "captcha",
        "人机验证",
        "验证您是真人",
        "正在验证",
        "redirecting",
        "sign in",
        "sign-in",
        "signin",
        "log in",
        "login",
        "shibboleth",
        "openathens",
        "ezproxy",
        "oauth",
        "/sso",
        "sso/",
        "wayf",
        "/auth",
        "auth/",
        "idp",
        "登录",
        "认证",
        "统一身份",
        "机构登录",
        "access denied",
        "403 forbidden",
        "error 1020",
        "请求被拒绝",
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

#[cfg(feature = "browser")]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(feature = "browser")]
impl AbortOnDrop {
    fn abort(&self) {
        self.0.abort();
    }
}

#[cfg(feature = "browser")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "browser")]
enum ManualProbe {
    Fetched(BrowserDocument),
    Wait,
    Retry,
    NotEntitled(String),
    HardBlocked(String),
}

/// Attach CDP only after the human/challenge phase looks finished, inspect the
/// existing tab, and fetch the verified document. The connection is dropped
/// before returning so an unfinished challenge is never kept under CDP.
#[cfg(feature = "browser")]
async fn manual_probe_and_fetch(
    port: u16,
    current_url: &str,
    scope_domains: &[String],
    _kind: ManualUnlockKind,
) -> ManualProbe {
    use futures_util::StreamExt;

    let connect = tokio::time::timeout(
        Duration::from_secs(5),
        Browser::connect(format!("http://127.0.0.1:{port}")),
    )
    .await;
    let (mut browser, handler) = match connect {
        Ok(Ok(pair)) => pair,
        _ => return ManualProbe::Wait,
    };
    let handler_task = AbortOnDrop(tokio::spawn(async move {
        let mut handler = handler;
        while handler.next().await.is_some() {}
    }));

    let mut page_opt = None;
    for _ in 0..18 {
        let ft = browser.fetch_targets().await;
        if ft.is_ok() {
            // Give Handler time to process Target.attachedToTarget for existing tabs.
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        if let Ok(pages) = browser.pages().await {
            for page in pages {
                let url = page.url().await.ok().flatten().unwrap_or_default();
                if url == current_url {
                    page_opt = Some(page);
                    break;
                }
                if page_opt.is_none()
                    && !url.is_empty()
                    && !url.starts_with("chrome://")
                    && !url.starts_with("devtools://")
                {
                    page_opt = Some(page);
                }
            }
            if page_opt.is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let Some(page) = page_opt else {
        drop(browser);
        handler_task.abort();
        return ManualProbe::Retry;
    };

    if url_looks_like_pdf(current_url) {
        if let Ok(bytes) = fetch_url_in_page(&page, current_url).await {
            if crate::domain::looks_like_pdf(&bytes) {
                let cookies = collect_relevant_cookies(&browser, current_url, scope_domains).await;
                drop(page);
                drop(browser);
                handler_task.abort();
                return ManualProbe::Fetched(BrowserDocument {
                    bytes,
                    format: Format::Pdf,
                    final_url: current_url.to_string(),
                    pdf_url: Some(current_url.to_string()),
                    title: None,
                    cookies,
                });
            }
        }
    }

    let ex = match extract_dom(&page).await {
        Ok(ex) => ex,
        Err(_e) => {
            drop(page);
            drop(browser);
            handler_task.abort();
            return ManualProbe::Retry;
        }
    };
    if ex.hard_block {
        drop(page);
        drop(browser);
        handler_task.abort();
        return ManualProbe::HardBlocked(
            "host_blocked: site refused access without a solvable verification step".into(),
        );
    }
    let res = classify(current_url, &ex);
    let outcome = match res.status {
        BrowserStatus::NeedsLogin | BrowserStatus::Challenge => ManualProbe::Wait,
        BrowserStatus::NotEntitled => ManualProbe::NotEntitled(
            res.message
                .unwrap_or_else(|| "institution does not have subscription access".into()),
        ),
        BrowserStatus::CandidateFound => {
            let mut fetched = None;
            if let Some(pdf_url) = res.pdf_url.as_deref() {
                if let Ok(Ok(bytes)) =
                    tokio::time::timeout(Duration::from_secs(8), fetch_url_in_page(&page, pdf_url))
                        .await
                {
                    if crate::domain::looks_like_pdf(&bytes) {
                        let cookies =
                            collect_relevant_cookies(&browser, pdf_url, scope_domains).await;
                        fetched = Some(BrowserDocument {
                            bytes,
                            format: Format::Pdf,
                            final_url: current_url.to_string(),
                            pdf_url: Some(pdf_url.to_string()),
                            title: res.title.clone(),
                            cookies,
                        });
                    }
                }
            }
            if let Some(fetched) = fetched {
                ManualProbe::Fetched(fetched)
            } else if res.html_available {
                let nav = SettledNavigation {
                    final_url: current_url.to_string(),
                    direct_pdf_url: None,
                };
                match fetch_from_settled_page_with_domains(&browser, &page, &nav, scope_domains)
                    .await
                {
                    Ok(doc) => ManualProbe::Fetched(doc),
                    Err(_) => ManualProbe::Wait,
                }
            } else if let Some(pdf_url) = res.pdf_url.as_deref() {
                // The publisher PDF endpoint is often itself protected by a
                // challenge HTML page. Navigate the real tab there and detach
                // CDP immediately so the page can resolve normally.
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    page.execute(
                        chromiumoxide::cdp::browser_protocol::page::NavigateParams::new(pdf_url),
                    ),
                )
                .await;
                ManualProbe::Wait
            } else {
                ManualProbe::Retry
            }
        }
        BrowserStatus::Unsupported | BrowserStatus::Error => ManualProbe::Retry,
    };
    drop(page);
    drop(browser);
    handler_task.abort();
    tokio::time::sleep(Duration::from_millis(250)).await;
    outcome
}

/// Launch a normal visible Chrome instance WITHOUT any CDP WebSocket attached,
/// wait for the human to finish verification/login by polling only the local
/// `/json/list` HTTP endpoint, then attach CDP briefly to fetch and verify the
/// final document. Cloudflare/Turnstile and publisher challenges remain
/// responsive when no DevTools client is connected during the human step.
#[cfg(feature = "browser")]
pub async fn interactive_manual_unlock_plain(
    profile_dir: &Path,
    executable: Option<&Path>,
    url: &str,
    scope_domains: &[String],
    kind: ManualUnlockKind,
    timeout: Duration,
    cancel: CancellationToken,
) -> (InteractiveUnlockResult, u32) {
    if crate::providers::parse_url(url).is_none() {
        return (
            InteractiveUnlockResult::Failed(format!("invalid manual unlock URL: {url}")),
            0,
        );
    }
    let timeout = timeout.max(Duration::from_secs(5));
    if std::fs::create_dir_all(profile_dir).is_err() {
        return (
            InteractiveUnlockResult::Failed("browser: create profile dir failed".into()),
            0,
        );
    }
    let exe = match detect_browser_executable(executable) {
        Some(path) => path,
        None => {
            return (
                InteractiveUnlockResult::Failed(
                    "browser: no Chrome/Edge/Chromium executable detected".into(),
                ),
                0,
            )
        }
    };
    let port = match std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr()) {
        Ok(addr) => addr.port(),
        Err(err) => {
            return (
                InteractiveUnlockResult::Failed(format!("browser: pick debug port: {err}")),
                0,
            )
        }
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--window-size=700,760",
            "--window-position=20,30",
            "--new-window",
        ]);
    if browser_no_sandbox_requested() {
        cmd.arg("--no-sandbox");
    }
    cmd.arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return (
                InteractiveUnlockResult::Failed(format!("browser: launch chrome: {err}")),
                0,
            )
        }
    };
    let pid = child.id();
    struct KillOnDrop(u32);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.0 == 0 {
                return;
            }
            crate::ui_server::close_active_prompt();
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &self.0.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(0x0800_0000)
                    .spawn();
            }
            #[cfg(unix)]
            {
                let pid_str = self.0.to_string();
                let _ = std::process::Command::new("pkill")
                    .args(["-KILL", "-P", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
    }
    let mut kill_guard = KillOnDrop(pid);
    drop(child);
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            kill_process_tree(pid).await;
            kill_guard.0 = 0;
            return (
                InteractiveUnlockResult::Failed(format!("browser: local client: {err}")),
                1,
            );
        }
    };
    let endpoint = format!("http://127.0.0.1:{port}/json/list");

    async fn read_targets(
        client: &reqwest::Client,
        endpoint: &str,
    ) -> Option<Vec<(String, String, String)>> {
        let value: serde_json::Value = client.get(endpoint).send().await.ok()?.json().await.ok()?;
        let mut out = Vec::new();
        for target in value.as_array()? {
            if target.get("type").and_then(|v| v.as_str()) != Some("page") {
                continue;
            }
            let id = target
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let url = target
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let title = target
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if url.starts_with("chrome://")
                || url.starts_with("devtools://")
                || url.starts_with("chrome-untrusted://")
            {
                continue;
            }
            out.push((id, url, title));
        }
        Some(out)
    }

    async fn sleep_or_cancel(cancel: &CancellationToken, dur: Duration) -> bool {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => true,
            _ = tokio::time::sleep(dur) => false,
        }
    }

    // Wait for Chrome's local debugging endpoint to accept localhost HTTP.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut target_id: Option<String> = None;
    let mut focus_done = false;
    let mut last_focus_url = String::new();
    while tokio::time::Instant::now() < ready_deadline {
        if cancel.is_cancelled() {
            kill_process_tree(pid).await;
            kill_guard.0 = 0;
            crate::ui_server::close_active_prompt();
            return (
                InteractiveUnlockResult::Cancelled("manual unlock cancelled".into()),
                1,
            );
        }
        let targets = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                kill_process_tree(pid).await;
                kill_guard.0 = 0;
                crate::ui_server::close_active_prompt();
                return (
                    InteractiveUnlockResult::Cancelled("manual unlock cancelled".into()),
                    1,
                );
            }
            res = read_targets(&client, &endpoint) => res,
        };
        if let Some(targets) = targets {
            if let Some((id, target_url, _)) = targets.into_iter().next() {
                target_id = Some(id);
                if !focus_done || target_url != last_focus_url {
                    focus_visible_browser_window(pid);
                    focus_done = true;
                    last_focus_url = target_url;
                }
                break;
            }
        }
        if sleep_or_cancel(&cancel, Duration::from_millis(200)).await {
            kill_process_tree(pid).await;
            kill_guard.0 = 0;
            crate::ui_server::close_active_prompt();
            return (
                InteractiveUnlockResult::Cancelled("manual unlock cancelled".into()),
                1,
            );
        }
    }
    if target_id.is_none() {
        kill_process_tree(pid).await;
        kill_guard.0 = 0;
        crate::ui_server::close_active_prompt();
        return (
            InteractiveUnlockResult::Failed("browser: Chrome debug endpoint did not start".into()),
            1,
        );
    }

    let deadline = tokio::time::Instant::now() + timeout.saturating_sub(Duration::from_millis(400));
    let mut candidate_key: Option<(String, String)> = None;
    let mut candidate_since: Option<tokio::time::Instant> = None;
    let mut attempted: Option<(String, String)> = None;
    let mut failed_polls = 0u32;
    let outcome = loop {
        if cancel.is_cancelled() {
            break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
        }
        if tokio::time::Instant::now() >= deadline {
            break InteractiveUnlockResult::TimedOut(format!(
                "manual unlock timed out after {}s without completion",
                timeout.as_secs()
            ));
        }
        let targets = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            _ = tokio::time::sleep_until(deadline) => {
                break InteractiveUnlockResult::TimedOut(format!(
                    "manual unlock timed out after {}s without completion",
                    timeout.as_secs()
                ));
            }
            res = tokio::time::timeout(
                Duration::from_millis(1800),
                read_targets(&client, &endpoint),
            ) => match res {
                Ok(Some(targets)) => {
                    failed_polls = 0;
                    targets
                }
                _ => {
                    failed_polls += 1;
                    if failed_polls >= 8 {
                        break InteractiveUnlockResult::Failed(
                            "browser closed or debug endpoint stopped responding".into(),
                        );
                    }
                    if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
                        break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
                    }
                    continue;
                }
            }
        };
        let current = target_id
            .as_deref()
            .and_then(|id| targets.iter().find(|(tid, _, _)| tid == id))
            .cloned()
            .or_else(|| targets.into_iter().next());
        let Some((_id, current_url, title)) = current else {
            if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            continue;
        };
        if !focus_done || current_url != last_focus_url {
            focus_visible_browser_window(pid);
            focus_done = true;
            last_focus_url = current_url.clone();
        }
        let key = (current_url.clone(), title.clone());
        let lower = format!("{} {}", title, current_url).to_lowercase();
        let pdf_url_now = url_looks_like_pdf(&current_url);
        if looks_like_challenge_or_login(&lower) || (title.trim().is_empty() && !pdf_url_now) {
            candidate_key = None;
            candidate_since = None;
            if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            continue;
        }
        if candidate_key.as_ref() != Some(&key) {
            candidate_key = Some(key.clone());
            candidate_since = Some(tokio::time::Instant::now());
        }
        let pdf = url_looks_like_pdf(&current_url);
        let stable = candidate_since
            .map(|t| t.elapsed() >= Duration::from_millis(1100))
            .unwrap_or(false);
        if !pdf && !stable {
            if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            continue;
        }
        if attempted.as_ref() == Some(&key) {
            if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            continue;
        }
        attempted = Some(key);
        let probe_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
            }
            res = manual_probe_and_fetch(port, &current_url, scope_domains, kind) => res,
        };
        match probe_res {
            ManualProbe::Fetched(doc) => break InteractiveUnlockResult::Fetched(doc),
            ManualProbe::NotEntitled(reason) => break InteractiveUnlockResult::NotEntitled(reason),
            ManualProbe::HardBlocked(reason) => break InteractiveUnlockResult::Failed(reason),
            ManualProbe::Wait => {
                if sleep_or_cancel(&cancel, Duration::from_millis(550)).await {
                    break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
                }
            }
            ManualProbe::Retry => {
                attempted = None;
                candidate_since = Some(tokio::time::Instant::now());
                if sleep_or_cancel(&cancel, Duration::from_millis(1500)).await {
                    break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
                }
            }
        }
        if sleep_or_cancel(&cancel, Duration::from_millis(700)).await {
            break InteractiveUnlockResult::Cancelled("manual unlock cancelled".into());
        }
    };

    kill_process_tree(pid).await;
    kill_guard.0 = 0;
    if matches!(outcome, InteractiveUnlockResult::Cancelled(_)) {
        crate::ui_server::close_active_prompt();
    }
    (outcome, 1)
}

#[cfg(feature = "browser")]
struct SettledNavigation {
    final_url: String,
    direct_pdf_url: Option<String>,
}

/// Navigate `page` to `url` and wait for page load/networkIdle via CDP events.
/// Handles JS redirects (such as Elsevier's `Redirecting` hop) via event-driven
/// `EventFrameNavigated` reset without polling or fixed 6s sleeps.
#[cfg(feature = "browser")]
async fn navigate_and_settle(
    page: &chromiumoxide::Page,
    url: &str,
    timeout: Duration,
) -> Result<SettledNavigation> {
    use chromiumoxide::cdp::browser_protocol::network::EventResponseReceived;
    use chromiumoxide::cdp::browser_protocol::page::{
        EventFrameNavigated, EventLifecycleEvent, EventLoadEventFired,
        SetLifecycleEventsEnabledParams,
    };

    let _ = page
        .execute(SetLifecycleEventsEnabledParams::new(true))
        .await;
    let mut load_events = page
        .event_listener::<EventLoadEventFired>()
        .await
        .map_err(|e| FetchError::Provider(format!("browser: listen load: {e}")))?;
    let mut nav_events = page
        .event_listener::<EventFrameNavigated>()
        .await
        .map_err(|e| FetchError::Provider(format!("browser: listen nav: {e}")))?;
    let mut lifecycle_events = page
        .event_listener::<EventLifecycleEvent>()
        .await
        .map_err(|e| FetchError::Provider(format!("browser: listen lifecycle: {e}")))?;
    let mut response_events = page
        .event_listener::<EventResponseReceived>()
        .await
        .map_err(|e| FetchError::Provider(format!("browser: listen response: {e}")))?;

    page.goto(url)
        .await
        .map_err(|e| FetchError::Provider(format!("browser: navigate {url}: {e}")))?;

    let overall_deadline = tokio::time::Instant::now() + timeout;
    let mut direct_pdf_url: Option<String> = None;
    let mut saw_load = false;
    let mut settle_deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(overall_deadline) => break,
            _ = async {
                if let Some(d) = settle_deadline {
                    tokio::time::sleep_until(d).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                // Check if page is a transient JS redirect ("Redirecting...")
                if let Ok(ex) = extract_dom(page).await {
                    if ex.redirecting {
                        settle_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        continue;
                    }
                }
                break;
            }
            ev = load_events.next() => {
                if ev.is_none() { break; }
                saw_load = true;
                settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(500));
            }
            ev = nav_events.next() => {
                if ev.is_none() { break; }
                // A redirect / frame navigation happened; extend settle window.
                if saw_load {
                    settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(700));
                }
            }
            ev = lifecycle_events.next() => {
                match ev {
                    None => break,
                    Some(e) if (e.name == "networkIdle" || e.name == "networkAlmostIdle")
                        && saw_load => {
                            settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        }
                    _ => {}
                }
            }
            ev = response_events.next() => {
                if let Some(e) = ev {
                    if e.response.mime_type.to_ascii_lowercase().contains("application/pdf") {
                        direct_pdf_url = Some(e.response.url.clone());
                        settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(150));
                    }
                }
            }
        }
    }

    let final_url = page
        .url()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| url.to_string());
    Ok(SettledNavigation {
        final_url,
        direct_pdf_url,
    })
}

#[cfg(feature = "browser")]
async fn fetch_from_settled_page(
    browser: &Browser,
    page: &chromiumoxide::Page,
    nav: &SettledNavigation,
) -> Result<BrowserDocument> {
    fetch_from_settled_page_with_domains(browser, page, nav, &[]).await
}

#[cfg(feature = "browser")]
async fn fetch_from_settled_page_with_domains(
    browser: &Browser,
    page: &chromiumoxide::Page,
    nav: &SettledNavigation,
    scope_domains: &[String],
) -> Result<BrowserDocument> {
    let cookies = collect_relevant_cookies(browser, &nav.final_url, scope_domains).await;

    // 1. If CDP already observed a direct application/pdf response, fetch it directly.
    if let Some(pdf_url) = nav.direct_pdf_url.as_deref() {
        if let Ok(bytes) = fetch_url_in_page(page, pdf_url).await {
            if crate::domain::looks_like_pdf(&bytes) {
                return Ok(BrowserDocument {
                    bytes,
                    format: Format::Pdf,
                    final_url: nav.final_url.clone(),
                    pdf_url: Some(pdf_url.to_string()),
                    title: None,
                    cookies,
                });
            }
        }
    }

    // 2. Try fetching current URL directly in case it IS a PDF document.
    if nav.final_url.to_ascii_lowercase().contains(".pdf")
        || nav.final_url.to_ascii_lowercase().contains("/pdf/")
    {
        if let Ok(bytes) = fetch_url_in_page(page, &nav.final_url).await {
            if crate::domain::looks_like_pdf(&bytes) {
                return Ok(BrowserDocument {
                    bytes,
                    format: Format::Pdf,
                    final_url: nav.final_url.clone(),
                    pdf_url: Some(nav.final_url.clone()),
                    title: None,
                    cookies,
                });
            }
        }
    }

    // 3. Extract DOM links/state from the settled page.
    let ex = extract_dom(page)
        .await
        .map_err(|e| FetchError::Provider(format!("browser extract DOM: {e}")))?;
    let res = classify(&nav.final_url, &ex);
    if res.status == BrowserStatus::NotEntitled {
        return Err(FetchError::Provider(format!(
            "not_entitled: {}",
            res.message.unwrap_or_else(|| "paywall detected".into())
        )));
    }
    if res.status == BrowserStatus::NeedsLogin {
        return Err(FetchError::Provider(format!(
            "login required: {}",
            res.message.unwrap_or_else(|| "SSO/login page".into())
        )));
    }
    if res.status == BrowserStatus::Challenge {
        return Err(FetchError::Provider(format!(
            "challenge: {}",
            res.message.unwrap_or_else(|| "anti-bot challenge".into())
        )));
    }

    // 4. If a PDF URL was found in the DOM, fetch its bytes inside this session.
    if let Some(pdf_url) = res.pdf_url.as_deref() {
        if let Ok(bytes) = fetch_url_in_page(page, pdf_url).await {
            if crate::domain::looks_like_pdf(&bytes) {
                return Ok(BrowserDocument {
                    bytes,
                    format: Format::Pdf,
                    final_url: nav.final_url.clone(),
                    pdf_url: Some(pdf_url.to_string()),
                    title: res.title,
                    cookies,
                });
            }
        }
    }

    // 5. Fallback: if fulltext HTML is present in the authenticated page (e.g. Bone & Joint),
    // capture the HTML document so router can strictly verify it.
    if ex.html_fulltext {
        let html: String = page
            .evaluate_expression(
                "document.documentElement ? document.documentElement.outerHTML : ''",
            )
            .await
            .map_err(|e| FetchError::Provider(format!("browser capture HTML: {e}")))?
            .into_value()
            .map_err(|e| FetchError::Provider(format!("browser decode HTML: {e}")))?;
        if html.len() > 2000 {
            return Ok(BrowserDocument {
                bytes: html.into_bytes(),
                format: Format::Html,
                final_url: nav.final_url.clone(),
                pdf_url: None,
                title: res.title,
                cookies,
            });
        }
    }

    Err(FetchError::Provider(format!(
        "browser session on {} did not yield a PDF or verified HTML fulltext",
        nav.final_url
    )))
}

#[cfg(feature = "browser")]
async fn fetch_url_in_page(page: &chromiumoxide::Page, target_url: &str) -> Result<Vec<u8>> {
    let url_json = serde_json::to_string(target_url)?;
    let js = format!(
        r#"(async () => {{
          try {{
            const r = await fetch({url_json}, {{ credentials: 'include' }});
            const b = new Uint8Array(await r.arrayBuffer());
            let s = '';
            const chunk = 0x8000;
            for (let i = 0; i < b.length; i += chunk) {{
              s += String.fromCharCode.apply(null, b.subarray(i, i + chunk));
            }}
            return {{ ok: r.ok, status: r.status, type: r.headers.get('content-type') || '', len: b.length, data: btoa(s) }};
          }} catch (e) {{
            return {{ ok: false, status: 0, type: '', len: 0, data: '', error: String(e) }};
          }}
        }})()"#
    );
    let value: serde_json::Value = page
        .evaluate_expression(js)
        .await
        .map_err(|e| FetchError::Provider(format!("browser: evaluate fetch: {e}")))?
        .into_value()
        .map_err(|e| FetchError::Provider(format!("browser: decode fetch result: {e}")))?;

    if !value
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(FetchError::Provider(format!(
            "browser fetch failed: status={} type={} error={}",
            value
                .get("status")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        )));
    }
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| FetchError::Provider(format!("browser: invalid base64: {e}")))
}

#[cfg(feature = "browser")]
pub async fn collect_relevant_cookies(
    browser: &Browser,
    final_url: &str,
    scope_domains: &[String],
) -> Vec<SavedCookie> {
    let mut allowed: Vec<String> = scope_domains
        .iter()
        .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    if let Ok(parsed) = url::Url::parse(final_url) {
        if let Some(host) = parsed.host_str() {
            let h = host.to_ascii_lowercase();
            if !allowed.contains(&h) {
                allowed.push(h.clone());
            }
            // Also include parent registrable-like suffix (last two labels) for publisher subdomains
            let parts: Vec<&str> = h.split('.').collect();
            if parts.len() >= 2 {
                let parent = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
                if !allowed.contains(&parent) {
                    allowed.push(parent);
                }
            }
        }
    }
    let Ok(cookies) = browser.get_cookies().await else {
        return Vec::new();
    };
    cookies
        .into_iter()
        .filter(|c| {
            if allowed.is_empty() {
                return true;
            }
            let dom = c.domain.trim_start_matches('.').to_ascii_lowercase();
            allowed.iter().any(|a| {
                crate::session_vault::domain_matches_host(&dom, a)
                    || crate::session_vault::domain_matches_host(a, &dom)
            })
        })
        .map(|c| SavedCookie {
            name: c.name,
            value: c.value,
            domain: Some(c.domain),
            path: Some(c.path),
            expires_at_ms: if c.expires > 0.0 {
                Some((c.expires * 1000.0) as u64)
            } else {
                None
            },
            secure: c.secure,
            http_only: c.http_only,
        })
        .collect()
}

/// Spawn the CDP handler loop: chromiumoxide commands only make progress while
/// the `Handler` stream is polled.
#[cfg(feature = "browser")]
fn handler_task(handler: Handler) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut handler = handler;
        while handler.next().await.is_some() {}
    })
}

#[cfg(feature = "browser")]
async fn run_resolve(browser: &Browser, url: &str, timeout: Duration) -> BrowserResolution {
    let outcome: std::result::Result<std::result::Result<BrowserResolution, String>, _> =
        tokio::time::timeout(timeout, async {
            let page = browser
                .new_page("about:blank")
                .await
                .map_err(|e| format!("create page failed: {e}"))?;
            let res = match navigate_and_settle(&page, url, timeout).await {
                Ok(nav) => {
                    if let Some(pdf_url) = nav.direct_pdf_url {
                        BrowserResolution {
                            status: BrowserStatus::CandidateFound,
                            final_url: Some(nav.final_url),
                            pdf_url: Some(pdf_url),
                            title: None,
                            message: None,
                            html_available: false,
                        }
                    } else {
                        match extract_dom(&page).await {
                            Ok(ex) => classify(&nav.final_url, &ex),
                            Err(e) => error_resolution(
                                &format!("browser extraction failed: {e}"),
                                Some(nav.final_url),
                            ),
                        }
                    }
                }
                Err(e) => error_resolution(&e.to_string(), Some(url.to_string())),
            };
            let _ = page.close().await;
            Ok(res)
        })
        .await;

    match outcome {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => error_resolution(e.as_str(), Some(url.to_string())),
        Err(_) => error_resolution(
            &format!("browser timed out after {timeout:?}"),
            Some(url.to_string()),
        ),
    }
}

#[cfg(feature = "browser")]
async fn extract_dom(page: &chromiumoxide::Page) -> std::result::Result<DomExtraction, String> {
    page.evaluate_expression(EXTRACT_JS)
        .await
        .map_err(|e| e.to_string())?
        .into_value()
        .map_err(|e| e.to_string())
}

/// Filter out publisher templates, author guidelines, and supplementary files
/// (such as LWW/Wolters Kluwer `Author-Document.pdf`).
pub fn is_excluded_pdf_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("author-document.pdf")
        || lower.contains("author_document.pdf")
        || lower.contains("author-guidelines")
        || lower.contains("instructions-for-authors")
        || lower.contains("copyright-transfer")
        || lower.contains("cover-letter")
        || lower.contains("supplementary")
        || lower.contains("supplemental")
        || lower.contains("supporting-information")
}

/// Resolve a possibly-relative PDF URL against the final page URL, rejecting
/// known non-article templates.
pub fn resolve_pdf_url_raw(page_url: &str, pdf: Option<&str>) -> Option<String> {
    let pdf = pdf?.trim();
    if pdf.is_empty() {
        return None;
    }
    let resolved = if url::Url::parse(pdf).is_ok_and(|u| matches!(u.scheme(), "https" | "http")) {
        pdf.to_string()
    } else {
        url::Url::parse(page_url).ok()?.join(pdf).ok()?.to_string()
    };
    if is_excluded_pdf_url(&resolved) {
        return None;
    }
    Some(resolved)
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DomExtraction {
    #[serde(default)]
    pub pdf_url: Option<String>,
    #[serde(default)]
    pub login: bool,
    #[serde(default)]
    pub challenge: bool,
    /// Hard block (e.g. Access Denied / "you have been blocked") where no
    /// interactive verification widget is available; waiting will not help.
    #[serde(default)]
    pub hard_block: bool,
    #[serde(default)]
    pub not_entitled: bool,
    /// A real institutional session marker was observed ("Access provided by ...").
    #[serde(default)]
    pub institutional_access: bool,
    #[serde(default)]
    pub html_fulltext: bool,
    #[serde(default)]
    pub redirecting: bool,
    #[serde(default)]
    pub title: Option<String>,
}

/// Classify a DOM extraction into a `BrowserResolution`.
/// Priority:
/// 1. Login/SSO -> `NeedsLogin` (solvable via one-shot user action)
/// 2. Challenge -> `Challenge` (solvable via one-shot user verification)
/// 3. Valid PDF URL -> `CandidateFound`
/// 4. Genuine paywall / no institutional subscription -> `NotEntitled` (NEVER prompt login)
/// 5. Verified HTML fulltext body -> `CandidateFound` with `html_available: true`
/// 6. Otherwise -> `Unsupported`
pub fn classify(page_url: &str, ex: &DomExtraction) -> BrowserResolution {
    if ex.hard_block {
        return BrowserResolution {
            status: BrowserStatus::Error,
            final_url: Some(page_url.to_string()),
            pdf_url: None,
            title: ex.title.clone(),
            message: Some(
                "host_blocked: site refused access without a solvable verification step; wait or switch network and open the article manually"
                    .into(),
            ),
            html_available: false,
        };
    }
    if ex.login {
        return BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some(page_url.to_string()),
            pdf_url: None,
            title: ex.title.clone(),
            message: Some(
                "login or SSO page detected; one-shot institutional sign-in required".into(),
            ),
            html_available: false,
        };
    }
    if ex.challenge {
        return BrowserResolution {
            status: BrowserStatus::Challenge,
            final_url: Some(page_url.to_string()),
            pdf_url: None,
            title: ex.title.clone(),
            message: Some("human verification / anti-bot challenge detected; not bypassed".into()),
            html_available: false,
        };
    }
    if let Some(pdf) = resolve_pdf_url_raw(page_url, ex.pdf_url.as_deref()) {
        return BrowserResolution {
            status: BrowserStatus::CandidateFound,
            final_url: Some(page_url.to_string()),
            pdf_url: Some(pdf),
            title: ex.title.clone(),
            message: None,
            html_available: ex.html_fulltext,
        };
    }
    if ex.not_entitled {
        let msg = if ex.institutional_access {
            "institutional session is active (Access provided by ...), but this journal/article is not in the subscription (confirmed NOT_ENTITLED)"
        } else {
            "publisher paywall has no active institutional-access marker; either the school has no subscription or the login/VPN session was not applied (NOT_ENTITLED)"
        };
        return BrowserResolution {
            status: BrowserStatus::NotEntitled,
            final_url: Some(page_url.to_string()),
            pdf_url: None,
            title: ex.title.clone(),
            message: Some(msg.into()),
            html_available: false,
        };
    }
    if ex.html_fulltext {
        return BrowserResolution {
            status: BrowserStatus::CandidateFound,
            final_url: Some(page_url.to_string()),
            pdf_url: None,
            title: ex.title.clone(),
            message: Some("HTML fulltext article detected in browser session".into()),
            html_available: true,
        };
    }
    BrowserResolution {
        status: BrowserStatus::Unsupported,
        final_url: Some(page_url.to_string()),
        pdf_url: None,
        title: ex.title.clone(),
        message: Some("no citation_pdf_url meta, direct PDF link, or HTML fulltext found".into()),
        html_available: false,
    }
}

pub fn error_resolution(message: &str, final_url: Option<String>) -> BrowserResolution {
    BrowserResolution {
        status: BrowserStatus::Error,
        final_url,
        pdf_url: None,
        title: None,
        message: Some(message.to_string()),
        html_available: false,
    }
}

pub fn validate_doi(doi: &str) -> Result<()> {
    if doi.trim().is_empty() {
        return Err(FetchError::InvalidInput("DOI must be non-empty".into()));
    }
    Ok(())
}

/// Extracted via one CDP expression: PDF link (excluding author templates),
/// login/SSO/challenge/not-entitled markers, HTML fulltext signal, JS redirect
/// marker, and title.
#[cfg(feature = "browser")]
const EXTRACT_JS: &str = r#"(() => {
  const isExcluded = (u) => /author[-_]document\.pdf|author-guidelines|instructions-for-authors|supplementary|supplemental|supporting-information/i.test(u || '');
  const m = document.querySelector('meta[name="citation_pdf_url"]');
  let pdf = (m && m.content && !isExcluded(m.content)) ? m.content : null;
  if (!pdf) {
    // Prioritize explicit Download/View PDF links (critical for LWW/Wolters
    // Kluwer/JBJS/Ovid) and prefer a link matching the current article PII so
    // related-article PDF links cannot win by appearing earlier in the DOM.
    const piiMatch = location.pathname.match(/\/pii\/([A-Za-z0-9]+)/i);
    const pii = piiMatch ? piiMatch[1].toUpperCase() : '';
    let best = null;
    let bestScore = 0;
    for (const a of document.querySelectorAll('a[href]')) {
      const href = a.href || '';
      if (!href || isExcluded(href)) continue;
      const label = (a.innerText || a.getAttribute('aria-label') || a.title || '')
        .replace(/\s+/g, ' ').toLowerCase();
      const pdfHref = /\.pdf(\?|#|$)|\/pdf\/|\/epdf\/|pdfdirect|\/content\/pdf\/|\/article-pdf\/|\/doi\/pdf/i.test(href);
      if (!pdfHref && !label.includes('pdf')) continue;
      let score = 0;
      if (pii && href.toUpperCase().includes(pii)) score += 100;
      if (label.includes('download pdf') || label.includes('view pdf') || label.includes('full text pdf')) score += 20;
      else if (label.includes('pdf')) score += 5;
      if (pdfHref) score += 5;
      if (score > bestScore) {
        bestScore = score;
        best = href;
      }
    }
    if (best) pdf = best;
  }
  if (!pdf) {
    const link = document.querySelector('link[type="application/pdf"][href]');
    const linkHref = link ? (link.href || link.getAttribute('href') || '') : '';
    if (linkHref && !isExcluded(linkHref)) pdf = linkHref;
  }
  if (!pdf) {
    const obj = document.querySelector('object[data*=".pdf"]');
    const data = obj ? (obj.data || obj.getAttribute('data') || '') : '';
    if (data && !isExcluded(data)) pdf = data;
  }
  if (!pdf) {
    const emb = document.querySelector('embed[type="application/pdf"][src], embed[src*=".pdf"], iframe[src*=".pdf"]');
    const src = emb ? (emb.src || emb.getAttribute('src') || '') : '';
    if (src && !isExcluded(src)) pdf = src;
  }
  const url = location.href.toLowerCase();
  const title = document.title || '';
  const bodyText = document.body ? document.body.innerText.slice(0, 12000) : '';
  const text = (title + ' ' + bodyText).toLowerCase();
  const inUrl = /ezproxy|shibboleth|openathens|\/sso\b|\/login\b|sign[-_ ]?in|\/auth\b|auth\.|idp\b|wayf|oauth/.test(url);
  const hasPassword = !!document.querySelector('input[type=password]');
  const institutionalAccess = /access provided by\s+[a-z0-9\u4e00-\u9fff]/i.test(text)
    || /access through\s+[^\n]{1,80}(university|college|hospital|institute|library)/i.test(text)
    || /logged in (as|via)[^\n]{0,60}(institution|university|hospital|library)/i.test(text)
    || /访问由[^\n]{0,40}(大学|学院|医院|图书馆)/.test(text);
  const hasInstitutionLogin = /sign in via your institution|institutional sign in|access through your institution|sign in through your institution|institution login|select your institution|sign in to my account|机构登录|通过机构登录|登录机构/i.test(text);
  const loginText = /wengine-vpn|institutional sign in|sign in via your institution|shibboleth login/.test(text) && !pdf;
  const login = inUrl || hasPassword || loginText || (hasInstitutionLogin && !institutionalAccess && !pdf);
  const challenge = /just a moment|cloudflare|turnstile|recaptcha|hcaptcha|access denied|verify you( are)? (a )?human|checking your browser|unusual traffic|cf-browser-verification|attention required/i.test(text + ' ' + url);
  const hasInteractiveCaptcha = !!document.querySelector('iframe[src*="challenges.cloudflare.com"], iframe[src*="recaptcha"], iframe[src*="hcaptcha"], .cf-turnstile, #cf-turnstile, input[name="cf-turnstile-response"]');
  const hardBlockText = /sorry, you have been blocked|you are unable to access|access denied|error 1020|request blocked|the request could not be satisfied|unusual activity|automated queries|blocked by|403 forbidden|security check failed|please contact support|incapsula incident|imperva|akamai reference|could not be satisfied|checking your browser before accessing/i.test(text + ' ' + url);
  const hard_block = hardBlockText && !hasInteractiveCaptcha && !pdf;
  const notEntitled = !login && !challenge && !pdf && (institutionalAccess || !hasInstitutionLogin) && (
    /your institution does not have access|not subscribed to this|purchase pdf|buy this article|rent this article|purchase access|subscribe to read full|buy article|instant access to the full article pdf/i.test(text)
  );
  const articleEl = document.querySelector('article, .article-body, .article__body, #bodymatter, .fulltext-view');
  const articleLen = articleEl ? (articleEl.innerText || '').trim().length : 0;
  const htmlFulltext = !login && !challenge && !notEntitled && articleLen > 3500 &&
    /(introduction|methods|results|discussion|conclusion|references)/i.test(text);
  const redirecting = /^redirecting/i.test(title.trim()) || (bodyText.trim().length < 200 && /redirecting/i.test(text));
  return {
    pdf_url: pdf,
    login,
    challenge,
    hard_block,
    not_entitled: notEntitled,
    institutional_access: institutionalAccess,
    html_fulltext: htmlFulltext,
    redirecting,
    title: title || null
  };
})()"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_doi_rejected() {
        assert!(validate_doi("").is_err());
        assert!(validate_doi("   ").is_err());
        assert!(validate_doi("10.1000/xyz").is_ok());
    }

    #[test]
    fn relative_resolution_and_template_exclusion() {
        let got = resolve_pdf_url_raw("https://doi.org/10.1000/x", Some("/pdf/10.1000/x.pdf"));
        assert_eq!(got.as_deref(), Some("https://doi.org/pdf/10.1000/x.pdf"));

        // LWW/Wolters Kluwer Author-Document.pdf must be filtered out
        assert_eq!(
            resolve_pdf_url_raw(
                "https://journals.lww.com/jbjsjournal/article",
                Some("https://journals.lww.com/Author-Document.pdf")
            ),
            None
        );
    }

    #[test]
    fn absolute_passthrough() {
        let got = resolve_pdf_url_raw(
            "https://doi.org/10.1000/x",
            Some("https://publisher.org/x.pdf"),
        );
        assert_eq!(got.as_deref(), Some("https://publisher.org/x.pdf"));
    }

    #[test]
    fn empty_and_unresolvable() {
        assert_eq!(resolve_pdf_url_raw("https://doi.org/10.1000/x", None), None);
        assert_eq!(
            resolve_pdf_url_raw("https://doi.org/10.1000/x", Some("")),
            None
        );
        assert_eq!(resolve_pdf_url_raw("not a url", Some("/a.pdf")), None);
    }

    #[test]
    fn filter_login_cookies_relevant_live_only() {
        let mut expired = SavedCookie::simple("old", "v", Some(".publisher.org".into()), None);
        expired.expires_at_ms = Some(1_000);
        let session = SavedCookie::simple("sess", "v", Some("publisher.org".into()), None);
        let sub = SavedCookie::simple("sub", "v", Some("auth.publisher.org".into()), None);
        let other = SavedCookie::simple("other", "v", Some("elsewhere.example".into()), None);
        let empty = SavedCookie::simple("empty", "", Some("publisher.org".into()), None);
        let got = filter_login_cookies(
            vec![expired, session, sub, other, empty],
            "https://www.publisher.org/login",
            2_000_000,
        );
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["sess", "sub"]);
        // Fallback: no relevant cookie -> all live cookies.
        let got = filter_login_cookies(
            vec![SavedCookie::simple(
                "x",
                "v",
                Some("unrelated.example".into()),
                None,
            )],
            "https://www.publisher.org/login",
            2_000_000,
        );
        assert_eq!(got.len(), 1);
    }

    fn ex(
        pdf: Option<&str>,
        login: bool,
        challenge: bool,
        not_entitled: bool,
        html_fulltext: bool,
    ) -> DomExtraction {
        DomExtraction {
            pdf_url: pdf.map(str::to_string),
            login,
            challenge,
            hard_block: false,
            not_entitled,
            institutional_access: false,
            html_fulltext,
            redirecting: false,
            title: Some("T".into()),
        }
    }

    #[test]
    fn login_beats_challenge_and_pdf() {
        let r = classify(
            "https://publisher.org/sso",
            &ex(Some("/full.pdf"), true, true, false, false),
        );
        assert_eq!(r.status, BrowserStatus::NeedsLogin);
        assert!(r.pdf_url.is_none());
        assert!(r.message.is_some());
    }

    #[test]
    fn challenge_beats_pdf() {
        let r = classify(
            "https://publisher.org/challenge",
            &ex(Some("/full.pdf"), false, true, false, false),
        );
        assert_eq!(r.status, BrowserStatus::Challenge);
        assert!(r.pdf_url.is_none());
    }

    #[test]
    fn pdf_candidate_found() {
        let r = classify(
            "https://publisher.org/article",
            &ex(Some("/full.pdf"), false, false, false, false),
        );
        assert_eq!(r.status, BrowserStatus::CandidateFound);
        assert_eq!(r.pdf_url.as_deref(), Some("https://publisher.org/full.pdf"));
    }

    #[test]
    fn not_entitled_paywall_detected() {
        let r = classify(
            "https://publisher.org/article",
            &ex(None, false, false, true, false),
        );
        assert_eq!(r.status, BrowserStatus::NotEntitled);
        assert!(r.pdf_url.is_none());
    }

    #[test]
    fn html_fulltext_fallback_accepted() {
        let r = classify(
            "https://boneandjoint.org.uk/article/10.1302/x",
            &ex(None, false, false, false, true),
        );
        assert_eq!(r.status, BrowserStatus::CandidateFound);
        assert!(r.pdf_url.is_none());
        assert!(r.html_available);
    }

    #[test]
    fn no_pdf_is_unsupported() {
        let r = classify(
            "https://publisher.org/article",
            &ex(None, false, false, false, false),
        );
        assert_eq!(r.status, BrowserStatus::Unsupported);
        assert!(r.pdf_url.is_none());
    }

    #[test]
    fn error_resolution_shape() {
        let r = error_resolution("boom", None);
        assert_eq!(r.status, BrowserStatus::Error);
        assert_eq!(r.message.as_deref(), Some("boom"));
    }

    #[test]
    fn hard_host_block_is_not_treated_as_solvable_challenge() {
        let ex = DomExtraction {
            hard_block: true,
            challenge: true,
            title: Some("Access Denied".into()),
            ..Default::default()
        };
        let r = classify("https://publisher.example/article/pdf", &ex);
        assert_eq!(r.status, BrowserStatus::Error);
        assert!(r
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("host_blocked"));
    }

    #[test]
    fn not_entitled_reports_active_institution_session() {
        let mut ex = ex(None, false, false, true, false);
        ex.institutional_access = true;
        let r = classify("https://publisher.example/article", &ex);
        assert_eq!(r.status, BrowserStatus::NotEntitled);
        let msg = r.message.unwrap_or_default().to_ascii_lowercase();
        assert!(msg.contains("institutional session is active"));
        assert!(msg.contains("confirmed not_entitled"));
        ex.institutional_access = false;
        let r2 = classify("https://publisher.example/article", &ex);
        assert!(r2
            .message
            .unwrap_or_default()
            .contains("no active institutional-access marker"));
    }

    #[test]
    fn no_sandbox_is_opt_in_only() {
        assert!(!browser_no_sandbox_env_value(None));
        assert!(!browser_no_sandbox_env_value(Some("")));
        assert!(!browser_no_sandbox_env_value(Some("0")));
        assert!(!browser_no_sandbox_env_value(Some("false")));
        assert!(browser_no_sandbox_env_value(Some("1")));
        assert!(browser_no_sandbox_env_value(Some("true")));
    }

    #[test]
    fn detect_browser_executable_respects_configured_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_exe = dir.path().join("fake-chrome");
        std::fs::write(&fake_exe, b"bin").expect("write");
        assert_eq!(
            detect_browser_executable(Some(&fake_exe)).as_deref(),
            Some(fake_exe.as_path())
        );

        let missing = dir.path().join("does-not-exist-chrome");
        assert_eq!(detect_browser_executable(Some(&missing)), None);
    }

    #[cfg(feature = "browser")]
    #[ignore]
    #[tokio::test]
    async fn smoke_real_chrome() {
        let dir = std::env::temp_dir().join("paperforge-fetch-browser-test");
        let res = resolve_pdf_url(
            "10.1371/journal.pone.0171501",
            &dir,
            None,
            true,
            Duration::from_secs(90),
        )
        .await
        .unwrap();
        assert!(
            !matches!(res.status, BrowserStatus::Error),
            "unexpected error: {:?}",
            res.message
        );
        eprintln!("smoke result: {:?}", res);
    }
}
