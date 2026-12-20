//! Persistent browser lifecycle manager and event-driven One-Shot Manual Unlock
//! state machine.
//!
//! Guarantees:
//! - Reuses at most ONE persistent browser session across papers (never spawns
//!   a browser per request or spams windows on concurrent/retried DOIs).
//! - Pluggable `BrowserBackend` trait so real Chromium (`ChromiumBackend` under
//!   `--features browser`) and deterministic tests (`MockBrowserBackend`) run
//!   the exact same state machine, coalescing, idle timer, and telemetry.
//! - One-shot manual unlock:
//!   - NEVER triggered for confirmed `NOT_ENTITLED` papers.
//!   - Coalesces concurrent requests on the same publisher/school scope onto a
//!     single visible persistent-profile browser session.
//!   - Persists captured session cookies (never passwords) to `SessionVault`
//!     upon completion and fetches PDF/HTML fulltext inside that SAME session.
//!   - Enforces explicit timeout -> emits `manual_timeout`, never hangs.
//! - Thorough lifecycle management: idle auto-close, graceful close -> wait ->
//!   OS process-tree kill, daemon shutdown cleanup, and exact launch/session
//!   counters fed into `EventBus` (`browser_status` + `browser_metrics`).

use crate::browser::{
    BrowserDocument, BrowserResolution, BrowserStatus, InteractiveUnlockResult, ManualUnlockKind,
};
use crate::config::Config;
use crate::domain::{ManualUnlockRequest, PendingManualAction, SessionHealthEntry};
use crate::error::{FetchError, Result};
use crate::events::{now_ms, EventBus};
use crate::session_vault::{canonical_publisher_key, SessionVault};
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const BLOCKED_DOI_TTL: Duration = Duration::from_secs(600);
const LAUNCH_BACKOFF: Duration = Duration::from_secs(30);

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque handle representing one running browser process/session.
pub trait ManagedBrowserSession: Send + Sync + 'static {
    fn is_exited(&self) -> bool;
    fn is_visible(&self) -> bool;
    fn as_any(&self) -> &dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any + Send>;
}

/// Pluggable browser engine abstraction for both real Chromium CDP and
/// deterministic mock harnesses.
pub trait BrowserBackend: Send + Sync + 'static {
    fn launch_session<'a>(
        &'a self,
        profile_dir: &'a Path,
        executable: Option<&'a Path>,
        headless: bool,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Box<dyn ManagedBrowserSession>>>;

    fn resolve<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        doi: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserResolution>>;

    fn fetch_document<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        url: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserDocument>>;

    fn interactive_manual_unlock<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        url: &'a str,
        scope_domains: &'a [String],
        kind: ManualUnlockKind,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, InteractiveUnlockResult>;

    /// Render an HTML document (or HTML file/markup) to a print-quality searchable
    /// PDF using headless Chrome CDP `Page.printToPDF`. Returns `Err` when
    /// browser rendering is unavailable or fails so callers can fall back to
    /// pure-Rust `lopdf` PDF synthesis.
    fn print_html_to_pdf<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        html: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;

    fn close_session<'a>(&'a self, session: Box<dyn ManagedBrowserSession>) -> BoxFuture<'a, ()>;

    /// True only for the real visible-browser backend that can show a
    /// companion prompt window alongside the one-shot unlock browser.
    fn prompt_capable(&self) -> bool {
        false
    }

    /// True when the backend runs visible manual unlocks in a standalone
    /// Chrome process that stays CDP-detached until the human finishes.
    fn supports_standalone_manual_unlock(&self) -> bool {
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn manual_unlock_standalone<'a>(
        &'a self,
        _profile_dir: &'a Path,
        _executable: Option<&'a Path>,
        _url: &'a str,
        _scope_domains: &'a [String],
        _kind: ManualUnlockKind,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, (InteractiveUnlockResult, u32)> {
        Box::pin(async {
            (
                InteractiveUnlockResult::Failed("standalone manual unlock unsupported".into()),
                0,
            )
        })
    }
}

/// Real Chromium CDP backend (compiled with `--features browser`).
#[cfg(feature = "browser")]
pub struct ChromiumBackend;

#[cfg(feature = "browser")]
struct ChromiumSession {
    browser: tokio::sync::Mutex<chromiumoxide::Browser>,
    abort: tokio::task::AbortHandle,
    exited: Arc<AtomicBool>,
    visible: bool,
    pid: Option<u32>,
}

#[cfg(feature = "browser")]
impl ManagedBrowserSession for ChromiumSession {
    fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst) || self.abort.is_finished()
    }

    fn is_visible(&self) -> bool {
        self.visible
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any + Send> {
        self
    }
}

#[cfg(feature = "browser")]
impl BrowserBackend for ChromiumBackend {
    fn prompt_capable(&self) -> bool {
        true
    }

    fn supports_standalone_manual_unlock(&self) -> bool {
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn manual_unlock_standalone<'a>(
        &'a self,
        profile_dir: &'a Path,
        executable: Option<&'a Path>,
        url: &'a str,
        scope_domains: &'a [String],
        kind: ManualUnlockKind,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, (InteractiveUnlockResult, u32)> {
        Box::pin(async move {
            crate::browser::interactive_manual_unlock_plain(
                profile_dir,
                executable,
                url,
                scope_domains,
                kind,
                timeout,
                cancel,
            )
            .await
        })
    }
    fn launch_session<'a>(
        &'a self,
        profile_dir: &'a Path,
        executable: Option<&'a Path>,
        headless: bool,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Box<dyn ManagedBrowserSession>>> {
        Box::pin(async move {
            use futures_util::StreamExt;
            let (mut browser, handler) =
                crate::browser::launch_browser_session(profile_dir, executable, headless, timeout)
                    .await?;
            let pid = browser
                .get_mut_child()
                .and_then(|child| child.as_mut_inner().id());
            let exited = Arc::new(AtomicBool::new(false));
            let exited_flag = exited.clone();
            let handler_task = tokio::spawn(async move {
                let mut handler = handler;
                while handler.next().await.is_some() {}
                exited_flag.store(true, Ordering::SeqCst);
            });
            let abort = handler_task.abort_handle();
            Ok(Box::new(ChromiumSession {
                browser: tokio::sync::Mutex::new(browser),
                abort,
                exited,
                visible: !headless,
                pid,
            }) as Box<dyn ManagedBrowserSession>)
        })
    }

    fn resolve<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        doi: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserResolution>> {
        Box::pin(async move {
            let cs = session
                .as_any()
                .downcast_ref::<ChromiumSession>()
                .ok_or_else(|| FetchError::Browser("unexpected browser session type".into()))?;
            let browser = cs.browser.lock().await;
            crate::browser::resolve_with_browser(&browser, doi, timeout).await
        })
    }

    fn fetch_document<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        url: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserDocument>> {
        Box::pin(async move {
            let cs = session
                .as_any()
                .downcast_ref::<ChromiumSession>()
                .ok_or_else(|| FetchError::Browser("unexpected browser session type".into()))?;
            let browser = cs.browser.lock().await;
            crate::browser::fetch_document_with_session(&browser, url, timeout).await
        })
    }

    fn interactive_manual_unlock<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        url: &'a str,
        scope_domains: &'a [String],
        kind: ManualUnlockKind,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, InteractiveUnlockResult> {
        Box::pin(async move {
            let Some(cs) = session.as_any().downcast_ref::<ChromiumSession>() else {
                return InteractiveUnlockResult::Failed("unexpected browser session type".into());
            };
            let browser = cs.browser.lock().await;
            crate::browser::interactive_manual_unlock(
                &browser,
                url,
                scope_domains,
                kind,
                timeout,
                cancel,
                cs.pid,
            )
            .await
        })
    }

    fn print_html_to_pdf<'a>(
        &'a self,
        session: &'a dyn ManagedBrowserSession,
        html: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            let cs = session
                .as_any()
                .downcast_ref::<ChromiumSession>()
                .ok_or_else(|| FetchError::Browser("unexpected browser session type".into()))?;
            let browser = cs.browser.lock().await;
            crate::browser::print_html_to_pdf_with_browser(&browser, html, timeout).await
        })
    }

    fn close_session<'a>(&'a self, session: Box<dyn ManagedBrowserSession>) -> BoxFuture<'a, ()> {
        let downcast = session.into_any().downcast::<ChromiumSession>().ok();
        Box::pin(async move {
            if let Some(cs) = downcast {
                let mut browser = cs.browser.lock().await;
                crate::browser::close_browser(&mut browser).await;
                cs.abort.abort();
                cs.exited.store(true, Ordering::SeqCst);
            }
        })
    }
}

/// Fallback backend when built without `--features browser`.
#[cfg(not(feature = "browser"))]
struct UnavailableBackend;

#[cfg(not(feature = "browser"))]
impl BrowserBackend for UnavailableBackend {
    fn launch_session<'a>(
        &'a self,
        _profile_dir: &'a Path,
        _executable: Option<&'a Path>,
        _headless: bool,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Box<dyn ManagedBrowserSession>>> {
        Box::pin(async {
            Err(FetchError::Browser(
                "real Chromium backend requires building with `--features browser`".into(),
            ))
        })
    }

    fn resolve<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        _doi: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserResolution>> {
        Box::pin(async {
            Err(FetchError::Browser(
                "real Chromium backend requires building with `--features browser`".into(),
            ))
        })
    }

    fn fetch_document<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        _url: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserDocument>> {
        Box::pin(async {
            Err(FetchError::Browser(
                "real Chromium backend requires building with `--features browser`".into(),
            ))
        })
    }

    fn interactive_manual_unlock<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        _url: &'a str,
        _scope_domains: &'a [String],
        _kind: ManualUnlockKind,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, InteractiveUnlockResult> {
        Box::pin(async {
            InteractiveUnlockResult::Failed(
                "real Chromium backend requires building with `--features browser`".into(),
            )
        })
    }

    fn print_html_to_pdf<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        _html: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async {
            Err(FetchError::Browser(
                "real Chromium printToPDF requires building with `--features browser`".into(),
            ))
        })
    }

    fn close_session<'a>(&'a self, _session: Box<dyn ManagedBrowserSession>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Specification for a one-shot manual unlock request.
#[derive(Debug, Clone)]
pub struct ManualUnlockTask {
    pub action_id: Option<String>,
    pub paper_key: String,
    pub doi: Option<String>,
    pub url: String,
    pub publisher: Option<String>,
    pub channel: String,
    pub scope: String,
    pub scope_domains: Vec<String>,
    pub kind: ManualUnlockKind,
    pub reason: String,
    pub timeout: Duration,
}

impl ManualUnlockTask {
    pub fn from_request(req: &ManualUnlockRequest, default_timeout: Duration) -> Self {
        let doi = req
            .doi
            .clone()
            .or_else(|| req.paper.as_ref().and_then(|p| p.doi.clone()));
        let url = req
            .url
            .clone()
            .or_else(|| doi.as_deref().map(|d| format!("https://doi.org/{d}")))
            .unwrap_or_default();
        let host = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        let publisher = req.publisher.clone().or_else(|| host.clone());
        let channel = req.channel.clone().unwrap_or_else(|| "browser".to_string());
        let kind = match channel.to_ascii_lowercase().as_str() {
            "webvpn" => ManualUnlockKind::WebVpnLogin,
            "challenge" => ManualUnlockKind::Challenge,
            _ => ManualUnlockKind::PublisherSso,
        };
        let scope = req.scope.clone().unwrap_or_else(|| {
            if kind == ManualUnlockKind::WebVpnLogin {
                format!(
                    "webvpn:{}",
                    req.school_type
                        .as_deref()
                        .or(host.as_deref())
                        .unwrap_or("default")
                )
            } else {
                format!(
                    "publisher:{}",
                    canonical_publisher_key(
                        publisher
                            .as_deref()
                            .or(host.as_deref())
                            .unwrap_or("unknown")
                    )
                )
            }
        });
        let scope_domains = host.into_iter().collect();
        let paper_key = req
            .paper
            .as_ref()
            .map(|p| p.key())
            .or_else(|| {
                doi.as_deref()
                    .map(|d| format!("doi:{}", d.to_ascii_lowercase()))
            })
            .unwrap_or_else(|| scope.clone());
        let timeout = req
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(default_timeout);
        Self {
            action_id: req.action_id.clone(),
            paper_key,
            doi,
            url,
            publisher,
            channel,
            scope,
            scope_domains,
            kind,
            reason: "one-shot user authentication or verification required".to_string(),
            timeout,
        }
    }

    pub fn to_pending_action(&self, action_id: &str) -> PendingManualAction {
        let publisher_label = self.publisher.as_deref().unwrap_or("the publisher");
        let instructions = match self.kind {
            ManualUnlockKind::WebVpnLogin => format!(
                "Sign in once to your school WebVPN ({publisher_label}). PaperForge-fetch will save the gateway session cookie and continue automatically."
            ),
            ManualUnlockKind::Challenge => format!(
                "Complete the one-time human verification check on {publisher_label} in the opened browser window. PaperForge-fetch will download and verify the PDF automatically."
            ),
            ManualUnlockKind::PublisherSso => format!(
                "Sign in once via your institution on {publisher_label}. PaperForge-fetch will download the PDF inside that same session and reuse cookies for future papers."
            ),
        };
        PendingManualAction {
            action_id: action_id.to_string(),
            paper_key: self.paper_key.clone(),
            doi: self.doi.clone(),
            url: self.url.clone(),
            publisher: self.publisher.clone(),
            channel: self.channel.clone(),
            scope: Some(self.scope.clone()),
            reason: self.reason.clone(),
            solvable: true,
            instructions: Some(instructions),
            created_at_ms: now_ms(),
            timeout_secs: Some(self.timeout.as_secs()),
            state: "pending".to_string(),
        }
    }
}

/// Outcome of the One-Shot Manual Unlock State Machine.
#[derive(Debug, Clone)]
pub enum ManualUnlockOutcome {
    Fetched {
        document: BrowserDocument,
        action_id: String,
        browser_opens: u32,
        manual_interventions: u32,
        reused_session: bool,
        persisted_cookies: usize,
    },
    NotEntitled {
        reason: String,
        browser_opens: u32,
    },
    TimedOut {
        action_id: String,
        reason: String,
        browser_opens: u32,
        manual_interventions: u32,
    },
    Failed {
        action_id: String,
        reason: String,
        browser_opens: u32,
    },
}

/// Live browser lifecycle counters for telemetry & RuntimeSnapshot.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct BrowserStats {
    pub total_launches: u64,
    pub active_sessions: u32,
    pub manual_interventions: u64,
    pub interactive_active: bool,
    pub unexpected_events: u64,
}

struct BrowserCounters {
    total_launches: AtomicU64,
    active_sessions: AtomicU32,
    manual_interventions: AtomicU64,
    interactive_active: AtomicBool,
    unexpected_events: AtomicU64,
}

impl Default for BrowserCounters {
    fn default() -> Self {
        Self {
            total_launches: AtomicU64::new(0),
            active_sessions: AtomicU32::new(0),
            manual_interventions: AtomicU64::new(0),
            interactive_active: AtomicBool::new(false),
            unexpected_events: AtomicU64::new(0),
        }
    }
}

impl BrowserCounters {
    fn snapshot(&self) -> BrowserStats {
        BrowserStats {
            total_launches: self.total_launches.load(Ordering::SeqCst),
            active_sessions: self.active_sessions.load(Ordering::SeqCst),
            manual_interventions: self.manual_interventions.load(Ordering::SeqCst),
            interactive_active: self.interactive_active.load(Ordering::SeqCst),
            unexpected_events: self.unexpected_events.load(Ordering::SeqCst),
        }
    }
}

#[derive(Clone)]
enum ScopeBroadcast {
    Unlocked {
        action_id: String,
        persisted_cookies: usize,
    },
    NotEntitled(String),
    TimedOut {
        action_id: String,
        reason: String,
    },
    Failed {
        action_id: String,
        reason: String,
    },
}

struct ManualCoordinator {
    /// Pending HUD/deferred manual actions by `action_id`.
    pending: Mutex<HashMap<String, (PendingManualAction, ManualUnlockTask)>>,
    /// Deduplication map from `scope` -> `action_id` so concurrent DOIs on the
    /// same publisher produce at most ONE pending action card.
    scope_to_pending: Mutex<HashMap<String, String>>,
    /// In-flight manual unlocks by `scope` so concurrent requests coalesce onto
    /// a single browser window and never spam multiple browsers.
    in_flight_scopes: Mutex<HashMap<String, Arc<watch::Sender<Option<ScopeBroadcast>>>>>,
    /// Serializes visible interactive manual-unlock windows globally (at most 1 at a time).
    global_manual_lock: Arc<tokio::sync::Mutex<()>>,
    /// Confirmed NOT_ENTITLED DOIs — manual unlock MUST refuse these immediately.
    not_entitled_dois: Mutex<HashSet<String>>,
}

impl Default for ManualCoordinator {
    fn default() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            scope_to_pending: Mutex::new(HashMap::new()),
            in_flight_scopes: Mutex::new(HashMap::new()),
            global_manual_lock: Arc::new(tokio::sync::Mutex::new(())),
            not_entitled_dois: Mutex::new(HashSet::new()),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum BrowserCommand {
    Resolve {
        doi: String,
        deadline: Option<tokio::time::Instant>,
        reply: oneshot::Sender<Result<BrowserResolution>>,
    },
    FetchDocument {
        url: String,
        deadline: Option<tokio::time::Instant>,
        reply: oneshot::Sender<Result<(BrowserDocument, u32)>>,
    },
    PrintHtmlToPdf {
        html: String,
        deadline: Option<tokio::time::Instant>,
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    RunManualUnlock {
        task: ManualUnlockTask,
        cancel: CancellationToken,
        reply: oneshot::Sender<(InteractiveUnlockResult, u32)>,
    },
    ResetAuth,
    ClearScopeGates,
    BackoffExpired {
        generation: u64,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Clone)]
pub struct BrowserManager {
    tx: mpsc::Sender<BrowserCommand>,
    config: Arc<Config>,
    events: Arc<EventBus>,
    vault: Arc<SessionVault>,
    stats: Arc<BrowserCounters>,
    manual: Arc<ManualCoordinator>,
    shutdown_token: CancellationToken,
    prompt_capable: bool,
}

impl BrowserManager {
    /// Start the persistent browser actor using the default backend
    /// (`ChromiumBackend` when compiled with `--features browser`).
    pub fn start(config: &Config, events: Arc<EventBus>) -> Self {
        let vault = Arc::new(
            SessionVault::open(config.session_vault_path()).unwrap_or_else(|_| {
                SessionVault::open(std::env::temp_dir().join("paperforge-vault.json"))
                    .expect("temp vault")
            }),
        );
        Self::start_with_vault(config, events, vault)
    }

    pub fn start_with_vault(
        config: &Config,
        events: Arc<EventBus>,
        vault: Arc<SessionVault>,
    ) -> Self {
        #[cfg(feature = "browser")]
        let backend: Arc<dyn BrowserBackend> = Arc::new(ChromiumBackend);
        #[cfg(not(feature = "browser"))]
        let backend: Arc<dyn BrowserBackend> = Arc::new(UnavailableBackend);
        Self::with_backend(config, events, vault, backend)
    }

    /// Start the browser manager with an injected `BrowserBackend` (e.g.,
    /// `MockBrowserBackend` for deterministic tests without Chrome).
    pub fn with_backend(
        config: &Config,
        events: Arc<EventBus>,
        vault: Arc<SessionVault>,
        backend: Arc<dyn BrowserBackend>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let actor_tx = tx.clone();
        let config_arc = Arc::new(config.clone());
        let stats = Arc::new(BrowserCounters::default());
        let manual = Arc::new(ManualCoordinator::default());
        let shutdown_token = CancellationToken::new();
        let prompt_capable = backend.prompt_capable();

        let actor_config = config_arc.clone();
        let actor_events = events.clone();
        let actor_vault = vault.clone();
        let actor_stats = stats.clone();
        tokio::spawn(async move {
            browser_actor(
                rx,
                actor_tx,
                actor_config,
                actor_events,
                actor_vault,
                actor_stats,
                backend,
            )
            .await;
        });

        Self {
            tx,
            config: config_arc,
            events,
            vault,
            stats,
            manual,
            shutdown_token,
            prompt_capable,
        }
    }

    /// True when the real visible Chromium backend is available to show a
    /// manual-assist prompt alongside the unlock browser.
    pub fn prompt_capable(&self) -> bool {
        self.prompt_capable
    }

    pub fn session_vault(&self) -> &Arc<SessionVault> {
        &self.vault
    }

    pub fn stats(&self) -> BrowserStats {
        self.stats.snapshot()
    }

    pub fn launch_count(&self) -> u64 {
        self.stats.total_launches.load(Ordering::SeqCst)
    }

    pub fn active_sessions(&self) -> u32 {
        self.stats.active_sessions.load(Ordering::SeqCst)
    }

    pub fn manual_interventions(&self) -> u64 {
        self.stats.manual_interventions.load(Ordering::SeqCst)
    }

    /// Record a DOI as confirmed `NOT_ENTITLED` so the one-shot manual unlock
    /// state machine will NEVER open a browser for it.
    pub fn mark_not_entitled(&self, doi: &str) {
        let key = doi.trim().to_ascii_lowercase();
        if !key.is_empty() {
            self.manual
                .not_entitled_dois
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key);
        }
    }

    pub fn is_not_entitled(&self, doi: &str) -> bool {
        let key = doi.trim().to_ascii_lowercase();
        self.manual
            .not_entitled_dois
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
    }

    async fn send_command(
        &self,
        cmd: BrowserCommand,
        deadline: Option<tokio::time::Instant>,
        what: &str,
    ) -> Result<()> {
        match deadline {
            Some(d) => tokio::time::timeout_at(d, self.tx.send(cmd))
                .await
                .map_err(|_| FetchError::Browser(format!("browser {what} timed out")))?
                .map_err(|_| FetchError::Browser("browser manager stopped".into())),
            None => self
                .tx
                .send(cmd)
                .await
                .map_err(|_| FetchError::Browser("browser manager stopped".into())),
        }
    }

    pub async fn resolve(&self, doi: &str) -> Result<BrowserResolution> {
        self.resolve_inner(doi, None).await
    }

    /// Like [`Self::resolve`] but bounded by an absolute deadline covering
    /// BOTH queue wait in the actor and backend execution. On expiry the
    /// reply receiver is dropped, which makes the actor cancel the queued
    /// or in-flight work instead of blocking later commands.
    pub async fn resolve_until(
        &self,
        doi: &str,
        deadline: tokio::time::Instant,
    ) -> Result<BrowserResolution> {
        self.resolve_inner(doi, Some(deadline)).await
    }

    async fn resolve_inner(
        &self,
        doi: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<BrowserResolution> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_command(
            BrowserCommand::Resolve {
                doi: doi.to_string(),
                deadline,
                reply: reply_tx,
            },
            deadline,
            "resolve",
        )
        .await?;
        let res = match deadline {
            Some(d) => tokio::time::timeout_at(d, reply_rx)
                .await
                .map_err(|_| FetchError::Browser(format!("browser resolve timed out for {doi}")))?
                .map_err(|_| FetchError::Browser("browser manager dropped request".into()))??,
            None => reply_rx
                .await
                .map_err(|_| FetchError::Browser("browser manager dropped request".into()))??,
        };
        if res.status == BrowserStatus::NotEntitled {
            self.mark_not_entitled(doi);
        }
        Ok(res)
    }

    pub async fn fetch_pdf(&self, url: &str) -> Result<Vec<u8>> {
        let doc = self.fetch_document(url).await?;
        if doc.format != crate::domain::Format::Pdf || !crate::domain::looks_like_pdf(&doc.bytes) {
            return Err(FetchError::Browser(format!(
                "browser session fetched non-PDF ({:?}, {} bytes) from {}",
                doc.format,
                doc.bytes.len(),
                doc.final_url
            )));
        }
        Ok(doc.bytes)
    }

    pub async fn fetch_document(&self, url: &str) -> Result<BrowserDocument> {
        let (doc, _opens) = self.fetch_document_with_opens(url).await?;
        Ok(doc)
    }

    pub async fn fetch_document_with_opens(&self, url: &str) -> Result<(BrowserDocument, u32)> {
        self.fetch_document_with_opens_inner(url, None).await
    }

    /// Like [`Self::fetch_document_with_opens`] but bounded by an absolute
    /// deadline covering BOTH queue wait and backend execution; see
    /// [`Self::resolve_until`].
    pub async fn fetch_document_with_opens_until(
        &self,
        url: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(BrowserDocument, u32)> {
        self.fetch_document_with_opens_inner(url, Some(deadline))
            .await
    }

    async fn fetch_document_with_opens_inner(
        &self,
        url: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(BrowserDocument, u32)> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_command(
            BrowserCommand::FetchDocument {
                url: url.to_string(),
                deadline,
                reply: reply_tx,
            },
            deadline,
            "fetch_document",
        )
        .await?;
        match deadline {
            Some(d) => tokio::time::timeout_at(d, reply_rx)
                .await
                .map_err(|_| {
                    FetchError::Browser(format!("browser fetch_document timed out for {url}"))
                })?
                .map_err(|_| FetchError::Browser("browser manager dropped request".into()))?,
            None => reply_rx
                .await
                .map_err(|_| FetchError::Browser("browser manager dropped request".into()))?,
        }
    }

    /// Render verified HTML markup into a print-quality searchable PDF using the
    /// single persistent managed browser session (`Page.printToPDF` via CDP).
    /// Returns an error if `--features browser` is disabled or Chrome is unavailable
    /// so `@format-paperforge` can cleanly fall back to pure-Rust `lopdf` synthesis.
    pub async fn print_html_to_pdf(&self, html: &str) -> Result<Vec<u8>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_command(
            BrowserCommand::PrintHtmlToPdf {
                html: html.to_string(),
                deadline: None,
                reply: reply_tx,
            },
            None,
            "print_html_to_pdf",
        )
        .await?;
        reply_rx
            .await
            .map_err(|_| FetchError::Browser("browser manager dropped request".into()))?
    }

    /// Register a deferred one-shot manual unlock action (used when running in
    /// daemon/HUD mode so NO browser window pops up uninvited). Deduplicates
    /// concurrent requests on the same publisher/school scope to a single card.
    pub fn register_pending_manual(&self, task: ManualUnlockTask) -> PendingManualAction {
        let scope = task.scope.clone();
        {
            let scope_map = self
                .manual
                .scope_to_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing_id) = scope_map.get(&scope) {
                let pending = self
                    .manual
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some((action, _)) = pending.get(existing_id) {
                    return action.clone();
                }
            }
        }
        let action_id = task
            .action_id
            .clone()
            .unwrap_or_else(|| format!("man-{}", Uuid::new_v4().simple()));
        let action = task.to_pending_action(&action_id);
        {
            let mut pending = self
                .manual
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert(action_id.clone(), (action.clone(), task));
        }
        {
            let mut scope_map = self
                .manual
                .scope_to_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            scope_map.insert(scope, action_id);
        }
        self.events.manual_required(action.clone());
        action
    }

    pub fn pending_manual_task(&self, action_id: &str) -> Option<ManualUnlockTask> {
        self.manual
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(action_id)
            .map(|(_, task)| task.clone())
    }

    /// Trigger a previously registered pending manual action (e.g., when the
    /// user clicks "Unlock Once in Browser" in the Floating HUD).
    pub async fn trigger_pending_manual(&self, action_id: &str) -> Result<ManualUnlockOutcome> {
        let task = self.pending_manual_task(action_id).ok_or_else(|| {
            FetchError::InvalidInput(format!("unknown manual action_id: {action_id}"))
        })?;
        Ok(self.manual_unlock_and_fetch(task).await)
    }

    pub async fn manual_unlock_from_request(
        &self,
        req: &ManualUnlockRequest,
    ) -> ManualUnlockOutcome {
        self.manual_unlock_from_request_cancellable(req, CancellationToken::new())
            .await
    }

    pub async fn manual_unlock_from_request_cancellable(
        &self,
        req: &ManualUnlockRequest,
        cancel: CancellationToken,
    ) -> ManualUnlockOutcome {
        if let Some(action_id) = req.action_id.as_deref() {
            if let Some(mut task) = self.pending_manual_task(action_id) {
                if let Some(secs) = req.timeout_secs {
                    task.timeout = Duration::from_secs(secs.max(1));
                }
                return self.manual_unlock_and_fetch_cancellable(task, cancel).await;
            }
        }
        let task = ManualUnlockTask::from_request(req, self.config.manual_unlock_timeout);
        self.manual_unlock_and_fetch_cancellable(task, cancel).await
    }

    /// Execute the **One-Shot Manual Unlock State Machine**:
    /// 1. Refuses confirmed `NOT_ENTITLED` immediately with 0 browser opens.
    /// 2. Coalesces concurrent requests on the same scope so at most ONE
    ///    visible browser window is ever opened.
    /// 3. If the scope already has a persisted valid session and an active
    ///    browser can fetch directly without prompting, returns with
    ///    `manual_interventions = 0, reused_session = true`.
    /// 4. Otherwise opens/reuses ONE visible persistent-profile browser,
    ///    waits event-driven for user completion once, persists cookies into
    ///    `SessionVault`, and fetches the verified-ready document in that SAME
    ///    session.
    pub async fn manual_unlock_and_fetch(&self, task: ManualUnlockTask) -> ManualUnlockOutcome {
        self.manual_unlock_and_fetch_cancellable(task, CancellationToken::new())
            .await
    }

    pub async fn manual_unlock_and_fetch_cancellable(
        &self,
        task: ManualUnlockTask,
        caller_cancel: CancellationToken,
    ) -> ManualUnlockOutcome {
        if caller_cancel.is_cancelled() {
            crate::ui_server::close_active_prompt();
            return ManualUnlockOutcome::Failed {
                action_id: task.action_id.unwrap_or_default(),
                reason: "manual unlock cancelled".into(),
                browser_opens: 0,
            };
        }

        // Guard 1: NEVER trigger manual unlock on confirmed NOT_ENTITLED!
        let lower_reason = task.reason.to_ascii_lowercase();
        if lower_reason.contains("not_entitled")
            || lower_reason.contains("not entitled")
            || task.doi.as_deref().is_some_and(|d| self.is_not_entitled(d))
        {
            return ManualUnlockOutcome::NotEntitled {
                reason: "confirmed NOT_ENTITLED; manual unlock suppressed".into(),
                browser_opens: 0,
            };
        }

        // Guard 2: If this publisher scope ALREADY has a valid persisted session
        // in SessionVault, try fetching directly first with 0 manual interventions!
        let publisher_key = task
            .publisher
            .as_deref()
            .or_else(|| task.scope.strip_prefix("publisher:"))
            .unwrap_or(&task.scope);
        if task.kind != ManualUnlockKind::WebVpnLogin
            && self.vault.has_valid_publisher_session(publisher_key)
        {
            let fetched = tokio::select! {
                biased;
                _ = caller_cancel.cancelled() => {
                    crate::ui_server::close_active_prompt();
                    return ManualUnlockOutcome::Failed {
                        action_id: task.action_id.unwrap_or_default(),
                        reason: "manual unlock cancelled".into(),
                        browser_opens: 0,
                    };
                }
                res = self.fetch_document_with_opens(&task.url) => res,
            };
            if let Ok((doc, opens)) = fetched {
                let action_id = task
                    .action_id
                    .clone()
                    .unwrap_or_else(|| format!("reuse-{}", Uuid::new_v4().simple()));
                return ManualUnlockOutcome::Fetched {
                    document: doc,
                    action_id,
                    browser_opens: opens,
                    manual_interventions: 0,
                    reused_session: true,
                    persisted_cookies: 0,
                };
            }
        }

        let scope = task.scope.clone();

        // Guard 3: Coalesce concurrent manual unlocks for the SAME scope so we
        // NEVER open multiple visible browsers for concurrent DOIs!
        let existing_waiter = {
            let mut in_flight = self
                .manual
                .in_flight_scopes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(sender) = in_flight.get(&scope) {
                Some(sender.subscribe())
            } else {
                let (tx, _) = watch::channel(None);
                in_flight.insert(scope.clone(), Arc::new(tx));
                None
            }
        };

        if let Some(mut rx) = existing_waiter {
            let broadcast = loop {
                if let Some(outcome) = rx.borrow().clone() {
                    break outcome;
                }
                let changed = tokio::select! {
                    biased;
                    _ = caller_cancel.cancelled() => {
                        return ManualUnlockOutcome::Failed {
                            action_id: task.action_id.unwrap_or_default(),
                            reason: "manual unlock cancelled".into(),
                            browser_opens: 0,
                        };
                    }
                    res = rx.changed() => res,
                };
                if changed.is_err() {
                    return ManualUnlockOutcome::Failed {
                        action_id: task.action_id.unwrap_or_default(),
                        reason: "coalesced manual unlock channel closed".into(),
                        browser_opens: 0,
                    };
                }
            };
            return match broadcast {
                ScopeBroadcast::Unlocked {
                    action_id,
                    persisted_cookies,
                } => {
                    // Scope is now unlocked and cookies persisted! Fetch this
                    // paper's own URL inside the SAME authenticated session
                    // with 0 new manual interventions and 0 new browser launches.
                    match self.fetch_document_with_opens(&task.url).await {
                        Ok((document, opens)) => ManualUnlockOutcome::Fetched {
                            document,
                            action_id,
                            browser_opens: opens,
                            manual_interventions: 0,
                            reused_session: true,
                            persisted_cookies,
                        },
                        Err(err) => ManualUnlockOutcome::Failed {
                            action_id,
                            reason: format!(
                                "post-unlock coalesced fetch failed: {}",
                                self.vault.redact_secrets(&err.to_string())
                            ),
                            browser_opens: 0,
                        },
                    }
                }
                ScopeBroadcast::NotEntitled(reason) => ManualUnlockOutcome::NotEntitled {
                    reason,
                    browser_opens: 0,
                },
                ScopeBroadcast::TimedOut { action_id, reason } => ManualUnlockOutcome::TimedOut {
                    action_id,
                    reason,
                    browser_opens: 0,
                    manual_interventions: 0,
                },
                ScopeBroadcast::Failed { action_id, reason } => ManualUnlockOutcome::Failed {
                    action_id,
                    reason,
                    browser_opens: 0,
                },
            };
        }

        // We are the leader for `scope`. Ensure we ALWAYS clean up `in_flight_scopes`
        // and notify all coalesced waiters when finished.
        let result = self.run_leader_manual_unlock(task, caller_cancel).await;
        let broadcast = match &result {
            ManualUnlockOutcome::Fetched {
                action_id,
                persisted_cookies,
                ..
            } => ScopeBroadcast::Unlocked {
                action_id: action_id.clone(),
                persisted_cookies: *persisted_cookies,
            },
            ManualUnlockOutcome::NotEntitled { reason, .. } => {
                ScopeBroadcast::NotEntitled(reason.clone())
            }
            ManualUnlockOutcome::TimedOut {
                action_id, reason, ..
            } => ScopeBroadcast::TimedOut {
                action_id: action_id.clone(),
                reason: reason.clone(),
            },
            ManualUnlockOutcome::Failed {
                action_id, reason, ..
            } => ScopeBroadcast::Failed {
                action_id: action_id.clone(),
                reason: reason.clone(),
            },
        };
        if let Some(sender) = self
            .manual
            .in_flight_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&scope)
        {
            sender.send_replace(Some(broadcast));
        }
        result
    }

    async fn run_leader_manual_unlock(
        &self,
        task: ManualUnlockTask,
        caller_cancel: CancellationToken,
    ) -> ManualUnlockOutcome {
        // Acquire global lock so at most ONE visible interactive unlock is active at once.
        let _global_guard = tokio::select! {
            biased;
            _ = caller_cancel.cancelled() => {
                crate::ui_server::close_active_prompt();
                return ManualUnlockOutcome::Failed {
                    action_id: task.action_id.unwrap_or_default(),
                    reason: "manual unlock cancelled".into(),
                    browser_opens: 0,
                };
            }
            guard = self.manual.global_manual_lock.lock() => guard,
        };

        let action = self.register_pending_manual(task.clone());
        let action_id = action.action_id.clone();
        if caller_cancel.is_cancelled() {
            self.remove_pending_action(&action_id, &task.scope);
            self.events
                .manual_dismissed(&action_id, "manual unlock cancelled");
            crate::ui_server::close_active_prompt();
            return ManualUnlockOutcome::Failed {
                action_id,
                reason: "manual unlock cancelled".into(),
                browser_opens: 0,
            };
        }

        self.stats
            .manual_interventions
            .fetch_add(1, Ordering::SeqCst);
        self.stats.interactive_active.store(true, Ordering::SeqCst);
        self.events.manual_started(
            &action_id,
            task.doi.as_deref(),
            Some(&task.scope),
            task.publisher.as_deref(),
            Some(&task.url),
            Some("opened visible browser window for one-shot unlock"),
        );

        let effective_cancel = self.shutdown_token.child_token();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        if self
            .tx
            .send(BrowserCommand::RunManualUnlock {
                task: task.clone(),
                cancel: effective_cancel.clone(),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            self.stats.interactive_active.store(false, Ordering::SeqCst);
            self.remove_pending_action(&action_id, &task.scope);
            return ManualUnlockOutcome::Failed {
                action_id,
                reason: "browser manager stopped".into(),
                browser_opens: 0,
            };
        }

        let (unlock_res, browser_opens) = tokio::select! {
            biased;
            _ = caller_cancel.cancelled() => {
                effective_cancel.cancel();
                crate::ui_server::close_active_prompt();
                match tokio::time::timeout(Duration::from_secs(3), &mut reply_rx).await {
                    Ok(Ok(pair)) => pair,
                    _ => (
                        InteractiveUnlockResult::Cancelled("manual unlock cancelled".into()),
                        0,
                    ),
                }
            }
            res = &mut reply_rx => match res {
                Ok(pair) => pair,
                Err(_) => (
                    InteractiveUnlockResult::Failed("browser manager dropped manual unlock".into()),
                    0,
                ),
            }
        };

        self.stats.interactive_active.store(false, Ordering::SeqCst);
        self.remove_pending_action(&action_id, &task.scope);
        let snap = self.stats.snapshot();
        self.events.browser_metrics(
            snap.total_launches,
            snap.active_sessions,
            snap.interactive_active,
        );

        match unlock_res {
            InteractiveUnlockResult::Fetched(doc) => {
                let persisted_cookies = self.persist_unlocked_cookies(&task, &doc);
                let _ = self.tx.send(BrowserCommand::ClearScopeGates).await;
                self.events.manual_resolved(
                    &action_id,
                    task.doi.as_deref(),
                    Some(&task.scope),
                    task.publisher.as_deref(),
                    Some("one-shot unlock succeeded; document fetched and session persisted"),
                );
                ManualUnlockOutcome::Fetched {
                    document: doc,
                    action_id,
                    browser_opens,
                    manual_interventions: 1,
                    reused_session: false,
                    persisted_cookies,
                }
            }
            InteractiveUnlockResult::NotEntitled(reason) => {
                if let Some(doi) = task.doi.as_deref() {
                    self.mark_not_entitled(doi);
                }
                self.events.manual_dismissed(&action_id, &reason);
                ManualUnlockOutcome::NotEntitled {
                    reason,
                    browser_opens,
                }
            }
            InteractiveUnlockResult::TimedOut(reason) => {
                self.stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
                self.events.manual_timeout(
                    &action_id,
                    task.doi.as_deref(),
                    Some(&task.scope),
                    Some(&reason),
                );
                self.events.unexpected_event(
                    &task.paper_key,
                    task.doi.as_deref(),
                    task.publisher.as_deref(),
                    "manual_timeout",
                    &reason,
                );
                ManualUnlockOutcome::TimedOut {
                    action_id,
                    reason,
                    browser_opens,
                    manual_interventions: 1,
                }
            }
            InteractiveUnlockResult::Cancelled(reason) => {
                self.events.manual_dismissed(&action_id, &reason);
                ManualUnlockOutcome::Failed {
                    action_id,
                    reason,
                    browser_opens,
                }
            }
            InteractiveUnlockResult::Failed(reason) => {
                let redacted = self.vault.redact_secrets(&reason);
                self.stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
                self.events.manual_dismissed(&action_id, &redacted);
                self.events.unexpected_event(
                    &task.paper_key,
                    task.doi.as_deref(),
                    task.publisher.as_deref(),
                    "manual_unlock_error",
                    &redacted,
                );
                ManualUnlockOutcome::Failed {
                    action_id,
                    reason: redacted,
                    browser_opens,
                }
            }
        }
    }

    fn persist_unlocked_cookies(&self, task: &ManualUnlockTask, doc: &BrowserDocument) -> usize {
        if doc.cookies.is_empty() {
            return 0;
        }
        let cookie_count = doc.cookies.len();
        if task.kind == ManualUnlockKind::WebVpnLogin {
            let host = url::Url::parse(&doc.final_url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_else(|| "webvpn".to_string());
            let school_id = task
                .scope
                .strip_prefix("webvpn:")
                .unwrap_or(&host)
                .to_string();
            let base = url::Url::parse(&doc.final_url)
                .ok()
                .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or(&host)))
                .unwrap_or_else(|| self.config.webvpn_base.clone());
            if let Ok(summary) = self.vault.upsert_school_cookies(
                &school_id,
                task.publisher.as_deref().unwrap_or(&host),
                &self.config.webvpn_kind,
                &base,
                &host,
                doc.cookies.clone(),
                Some(true),
                Some("persisted after one-shot WebVPN unlock"),
            ) {
                if let Ok(val) = serde_json::to_value(summary) {
                    self.events.session_vault_status(val);
                }
                self.events.auth_state(SessionHealthEntry {
                    scope: format!("webvpn:{school_id}"),
                    label: task.publisher.clone().unwrap_or(host),
                    kind: "webvpn".to_string(),
                    state: "valid".to_string(),
                    valid: Some(true),
                    cookie_count,
                    base_url: Some(base),
                    updated_at_ms: Some(now_ms()),
                    message: Some("session persisted".to_string()),
                });
            }
        } else {
            let publisher = task
                .publisher
                .as_deref()
                .or_else(|| task.scope.strip_prefix("publisher:"))
                .unwrap_or("publisher");
            let mut domains = task.scope_domains.clone();
            if let Ok(parsed) = url::Url::parse(&doc.final_url) {
                if let Some(host) = parsed.host_str() {
                    domains.push(host.to_ascii_lowercase());
                }
            }
            if let Ok(summary) = self.vault.upsert_publisher_cookies(
                publisher,
                task.publisher.as_deref().unwrap_or(publisher),
                domains,
                doc.cookies.clone(),
                "browser_unlock",
                Some(true),
                Some("persisted after one-shot browser unlock"),
            ) {
                if let Ok(val) = serde_json::to_value(summary) {
                    self.events.session_vault_status(val);
                }
                let canonical = canonical_publisher_key(publisher);
                self.events.auth_state(SessionHealthEntry {
                    scope: format!("publisher:{canonical}"),
                    label: task.publisher.clone().unwrap_or_else(|| canonical.clone()),
                    kind: "publisher".to_string(),
                    state: "valid".to_string(),
                    valid: Some(true),
                    cookie_count,
                    base_url: Some(doc.final_url.clone()),
                    updated_at_ms: Some(now_ms()),
                    message: Some("cookies persisted for future papers".to_string()),
                });
            }
        }
        cookie_count
    }

    fn remove_pending_action(&self, action_id: &str, scope: &str) {
        self.manual
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(action_id);
        let mut scope_map = self
            .manual
            .scope_to_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if scope_map.get(scope).map(String::as_str) == Some(action_id) {
            scope_map.remove(scope);
        }
    }

    pub async fn reset_auth(&self) {
        self.manual
            .not_entitled_dois
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let _ = self.tx.send(BrowserCommand::ResetAuth).await;
    }

    /// Cleanly cancel any in-flight manual unlock, dismiss pending actions,
    /// close the active Chromium process tree, and wait until the actor exits.
    pub async fn shutdown(&self) {
        self.shutdown_token.cancel();
        let pending_ids: Vec<String> = {
            let mut pending = self
                .manual
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let ids = pending.keys().cloned().collect();
            pending.clear();
            ids
        };
        self.manual
            .scope_to_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        for id in pending_ids {
            self.events.manual_dismissed(&id, "daemon shutdown");
        }
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(BrowserCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

struct ActiveSession {
    handle: Box<dyn ManagedBrowserSession>,
    visible: bool,
}

enum AwaitOutcome<T> {
    Done(T),
    /// Reply receiver dropped (caller gave up); in-flight future was dropped.
    CallerGone,
    /// Operation deadline (min of caller deadline and configured cap) hit.
    TimedOut,
}

/// Absolute bound for one actor phase: `now + cap`, clamped to the caller's
/// deadline when present.
fn op_deadline(cap: Duration, deadline: Option<tokio::time::Instant>) -> tokio::time::Instant {
    let cap_deadline = tokio::time::Instant::now() + cap;
    match deadline {
        Some(d) => cap_deadline.min(d),
        None => cap_deadline,
    }
}

/// Backend timeout parameter: configured cap clamped to remaining caller time.
fn bounded_timeout(cap: Duration, deadline: Option<tokio::time::Instant>) -> Duration {
    match deadline {
        Some(d) => cap.min(d.saturating_duration_since(tokio::time::Instant::now())),
        None => cap,
    }
}

fn deadline_passed(deadline: Option<tokio::time::Instant>) -> bool {
    deadline.is_some_and(|d| tokio::time::Instant::now() >= d)
}

async fn await_cancellable<Fut>(
    fut: Fut,
    closed: impl Future<Output = ()> + Send,
    deadline: tokio::time::Instant,
) -> AwaitOutcome<Fut::Output>
where
    Fut: Future + Send,
{
    tokio::select! {
        biased;
        _ = closed => AwaitOutcome::CallerGone,
        _ = tokio::time::sleep_until(deadline) => AwaitOutcome::TimedOut,
        out = fut => AwaitOutcome::Done(out),
    }
}

#[allow(clippy::too_many_arguments)]
async fn browser_actor(
    mut rx: mpsc::Receiver<BrowserCommand>,
    tx: mpsc::Sender<BrowserCommand>,
    config: Arc<Config>,
    events: Arc<EventBus>,
    vault: Arc<SessionVault>,
    stats: Arc<BrowserCounters>,
    backend: Arc<dyn BrowserBackend>,
) {
    let mut session: Option<ActiveSession> = None;
    let mut blocked_dois: HashMap<String, (BrowserStatus, BrowserResolution, Instant)> =
        HashMap::new();
    let mut load_backoff_until: Option<Instant> = None;
    let mut launch_generation: u64 = 0;

    loop {
        let idle_deadline = tokio::time::Instant::now() + config.browser_idle_timeout;
        let can_idle_close = session.is_some() && !stats.interactive_active.load(Ordering::SeqCst);
        tokio::select! {
            biased;
            command = rx.recv() => {
                let Some(command) = command else { break; };
                match command {
                    BrowserCommand::Resolve { doi, deadline, mut reply } => {
                        if reply.is_closed() || deadline_passed(deadline) {
                            events.browser_status(
                                "error",
                                Some(&doi),
                                None,
                                Some("browser resolve cancelled before start; caller dropped or deadline exceeded"),
                            );
                            continue;
                        }
                        let key = doi.trim().to_ascii_lowercase();
                        let now = Instant::now();
                        blocked_dois.retain(|_, (_, _, at)| now.duration_since(*at) < BLOCKED_DOI_TTL);
                        if let Some((status, resolution, _)) = blocked_dois.get(&key) {
                            events.browser_status(
                                match status {
                                    BrowserStatus::NeedsLogin => "needs_login",
                                    BrowserStatus::Challenge => "challenge",
                                    BrowserStatus::NotEntitled => "not_entitled",
                                    _ => "gated",
                                },
                                Some(&doi),
                                resolution.final_url.as_deref(),
                                resolution.message.as_deref(),
                            );
                            let _ = reply.send(Ok(resolution.clone()));
                            continue;
                        }

                        match await_cancellable(
                            ensure_session(
                                &mut session,
                                &mut load_backoff_until,
                                &mut launch_generation,
                                &tx,
                                &config,
                                &events,
                                &stats,
                                &backend,
                                config.browser_headless,
                                Some(&doi),
                                None,
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(Ok(_opens)) => {}
                            AwaitOutcome::Done(Err(err)) => {
                                let _ = reply.send(Err(err));
                                continue;
                            }
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    Some(&doi),
                                    None,
                                    Some("browser resolve cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    Some(&doi),
                                    None,
                                    Some("browser resolve timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(format!(
                                        "browser resolve timed out for {doi}"
                                    ))));
                                }
                                continue;
                            }
                        }

                        let Some(current) = session.as_ref() else { continue; };
                        events.browser_status("busy", Some(&doi), None, None);
                        let result = match await_cancellable(
                            backend.resolve(
                                current.handle.as_ref(),
                                &doi,
                                bounded_timeout(config.browser_timeout, deadline),
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(r) => r,
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    Some(&doi),
                                    None,
                                    Some("browser resolve cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    Some(&doi),
                                    None,
                                    Some("browser resolve timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(format!(
                                        "browser resolve timed out for {doi}"
                                    ))));
                                }
                                continue;
                            }
                        };
                        match result {
                            Ok(resolution) => {
                                let state = match resolution.status {
                                    BrowserStatus::CandidateFound => "ready",
                                    BrowserStatus::NeedsLogin => "needs_login",
                                    BrowserStatus::Challenge => "challenge",
                                    BrowserStatus::NotEntitled => "not_entitled",
                                    BrowserStatus::Unsupported => "unsupported",
                                    BrowserStatus::Error => "error",
                                };
                                events.browser_status(
                                    state,
                                    Some(&doi),
                                    resolution.final_url.as_deref(),
                                    resolution.message.as_deref(),
                                );
                                match resolution.status {
                                    BrowserStatus::NeedsLogin => {
                                        blocked_dois.insert(
                                            key,
                                            (
                                                BrowserStatus::NeedsLogin,
                                                resolution.clone(),
                                                Instant::now(),
                                            ),
                                        );
                                        events.login_required(
                                            "browser",
                                            resolution.final_url.as_deref(),
                                            Some(&doi),
                                            resolution.message.as_deref().unwrap_or(
                                                "browser session requires one-shot login",
                                            ),
                                        );
                                    }
                                    BrowserStatus::Challenge => {
                                        stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
                                        blocked_dois.insert(
                                            key,
                                            (
                                                BrowserStatus::Challenge,
                                                resolution.clone(),
                                                Instant::now(),
                                            ),
                                        );
                                        events.unexpected_event(
                                            &format!("doi:{}", doi.to_ascii_lowercase()),
                                            Some(&doi),
                                            None,
                                            "browser_challenge",
                                            resolution
                                                .message
                                                .as_deref()
                                                .unwrap_or("anti-bot challenge detected"),
                                        );
                                    }
                                    BrowserStatus::NotEntitled => {
                                        blocked_dois.insert(
                                            key,
                                            (
                                                BrowserStatus::NotEntitled,
                                                resolution.clone(),
                                                Instant::now(),
                                            ),
                                        );
                                    }
                                    BrowserStatus::Error
                                        if current.handle.is_exited() => {
                                            session = None;
                                            stats.active_sessions.store(0, Ordering::SeqCst);
                                            emit_metrics(&events, &stats);
                                        }
                                    _ => {}
                                }
                                let _ = reply.send(Ok(resolution));
                            }
                            Err(error) => {
                                let msg = vault.redact_secrets(&error.to_string());
                                stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
                                events.browser_status("error", Some(&doi), None, Some(&msg));
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    BrowserCommand::FetchDocument { url, deadline, mut reply } => {
                        if reply.is_closed() || deadline_passed(deadline) {
                            events.browser_status(
                                "error",
                                None,
                                Some(&url),
                                Some("browser fetch cancelled before start; caller dropped or deadline exceeded"),
                            );
                            continue;
                        }
                        let opens = match await_cancellable(
                            ensure_session(
                                &mut session,
                                &mut load_backoff_until,
                                &mut launch_generation,
                                &tx,
                                &config,
                                &events,
                                &stats,
                                &backend,
                                config.browser_headless,
                                None,
                                Some(&url),
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(Ok(opens)) => opens,
                            AwaitOutcome::Done(Err(err)) => {
                                let _ = reply.send(Err(err));
                                continue;
                            }
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    None,
                                    Some(&url),
                                    Some("browser fetch cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    None,
                                    Some(&url),
                                    Some("browser fetch timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(format!(
                                        "browser fetch_document timed out for {url}"
                                    ))));
                                }
                                continue;
                            }
                        };
                        let Some(current) = session.as_ref() else { continue; };
                        events.browser_status(
                            "busy",
                            None,
                            Some(&url),
                            Some("fetching document inside authenticated browser session"),
                        );
                        let fetch_result = match await_cancellable(
                            backend.fetch_document(
                                current.handle.as_ref(),
                                &url,
                                bounded_timeout(config.browser_timeout, deadline),
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(r) => r,
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    None,
                                    Some(&url),
                                    Some("browser fetch cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    None,
                                    Some(&url),
                                    Some("browser fetch timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(format!(
                                        "browser fetch_document timed out for {url}"
                                    ))));
                                }
                                continue;
                            }
                        };
                        match fetch_result
                        {
                            Ok(doc) => {
                                events.browser_status(
                                    "ready",
                                    None,
                                    Some(&doc.final_url),
                                    Some("authenticated browser fetch succeeded"),
                                );
                                let _ = reply.send(Ok((doc, opens)));
                            }
                            Err(error) => {
                                let msg = vault.redact_secrets(&error.to_string());
                                events.browser_status("error", None, Some(&url), Some(&msg));
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    BrowserCommand::PrintHtmlToPdf { html, deadline, mut reply } => {
                        if reply.is_closed() || deadline_passed(deadline) {
                            events.browser_status(
                                "error",
                                None,
                                None,
                                Some("browser print cancelled before start; caller dropped or deadline exceeded"),
                            );
                            continue;
                        }
                        match await_cancellable(
                            ensure_session(
                                &mut session,
                                &mut load_backoff_until,
                                &mut launch_generation,
                                &tx,
                                &config,
                                &events,
                                &stats,
                                &backend,
                                true, // headless for printToPDF rendering
                                None,
                                None,
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(Ok(_opens)) => {}
                            AwaitOutcome::Done(Err(err)) => {
                                let _ = reply.send(Err(err));
                                continue;
                            }
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    None,
                                    None,
                                    Some("browser print cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    None,
                                    None,
                                    Some("browser print timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(
                                        "browser print_html_to_pdf timed out".into(),
                                    )));
                                }
                                continue;
                            }
                        }
                        let Some(current) = session.as_ref() else { continue; };
                        let res = match await_cancellable(
                            backend.print_html_to_pdf(
                                current.handle.as_ref(),
                                &html,
                                bounded_timeout(config.browser_timeout, deadline),
                            ),
                            reply.closed(),
                            op_deadline(config.browser_timeout, deadline),
                        )
                        .await
                        {
                            AwaitOutcome::Done(r) => r,
                            AwaitOutcome::CallerGone => {
                                events.browser_status(
                                    "error",
                                    None,
                                    None,
                                    Some("browser print cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    None,
                                    None,
                                    Some("browser print timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send(Err(FetchError::Browser(
                                        "browser print_html_to_pdf timed out".into(),
                                    )));
                                }
                                continue;
                            }
                        };
                        let _ = reply.send(res);
                    }
                    BrowserCommand::RunManualUnlock {
                        task,
                        cancel,
                        mut reply,
                    } => {
                        if reply.is_closed() {
                            cancel.cancel();
                            events.browser_status(
                                "stopped",
                                task.doi.as_deref(),
                                Some(&task.url),
                                Some("manual unlock cancelled before start; caller dropped"),
                            );
                            continue;
                        }
                        if backend.supports_standalone_manual_unlock() {
                            if let Some(old) = session.take() {
                                let _ = tokio::time::timeout(
                                    config.browser_timeout,
                                    backend.close_session(old.handle),
                                )
                                .await;
                                stats.active_sessions.store(0, Ordering::SeqCst);
                                emit_metrics(&events, &stats);
                            }
                            events.browser_status(
                                "waiting_manual",
                                task.doi.as_deref(),
                                Some(&task.url),
                                Some("waiting for one-shot user completion in browser window"),
                            );
                            emit_metrics(&events, &stats);
                            let backend_cancel = cancel.clone();
                            let mut caller_gone = false;
                            let (outcome, opens) = match await_cancellable(
                                backend.manual_unlock_standalone(
                                    &config.browser_profile_dir(),
                                    config.browser_executable.as_deref(),
                                    &task.url,
                                    &task.scope_domains,
                                    task.kind,
                                    task.timeout,
                                    backend_cancel,
                                ),
                                reply.closed(),
                                op_deadline(task.timeout, None),
                            )
                            .await
                            {
                                AwaitOutcome::Done(pair) => pair,
                                AwaitOutcome::CallerGone => {
                                    caller_gone = true;
                                    cancel.cancel();
                                    (
                                        InteractiveUnlockResult::Cancelled(
                                            "caller dropped manual unlock".into(),
                                        ),
                                        0,
                                    )
                                }
                                AwaitOutcome::TimedOut => (
                                    InteractiveUnlockResult::TimedOut(format!(
                                        "manual unlock timed out after {}ms",
                                        task.timeout.as_millis()
                                    )),
                                    0,
                                ),
                            };
                            events.browser_status(
                                if matches!(
                                    outcome,
                                    InteractiveUnlockResult::Failed(_)
                                        | InteractiveUnlockResult::Cancelled(_)
                                        | InteractiveUnlockResult::TimedOut(_)
                                ) {
                                    "stopped"
                                } else {
                                    "ready"
                                },
                                task.doi.as_deref(),
                                Some(&task.url),
                                Some("manual unlock flow finished"),
                            );
                            emit_metrics(&events, &stats);
                            if !caller_gone {
                                let _ = reply.send((outcome, opens));
                            }
                            continue;
                        }
                        // Manual unlock REQUIRES a visible browser (`headless = false`).
                        // If a headless session is currently open, close it cleanly first so
                        // we still maintain AT MOST ONE browser process on the machine!
                        if let Some(existing) = session.as_ref() {
                            if !existing.visible || existing.handle.is_exited() {
                                if let Some(old) = session.take() {
                                    let _ = tokio::time::timeout(
                                        config.browser_timeout,
                                        backend.close_session(old.handle),
                                    )
                                    .await;
                                    stats.active_sessions.store(0, Ordering::SeqCst);
                                    emit_metrics(&events, &stats);
                                }
                            }
                        }
                        let opens = match await_cancellable(
                            ensure_session(
                                &mut session,
                                &mut load_backoff_until,
                                &mut launch_generation,
                                &tx,
                                &config,
                                &events,
                                &stats,
                                &backend,
                                false, // visible window for one-shot manual unlock!
                                task.doi.as_deref(),
                                Some(&task.url),
                            ),
                            reply.closed(),
                            op_deadline(task.timeout, None),
                        )
                        .await
                        {
                            AwaitOutcome::Done(Ok(opens)) => opens,
                            AwaitOutcome::Done(Err(err)) => {
                                let _ = reply.send((
                                    InteractiveUnlockResult::Failed(err.to_string()),
                                    0,
                                ));
                                continue;
                            }
                            AwaitOutcome::CallerGone => {
                                cancel.cancel();
                                events.browser_status(
                                    "stopped",
                                    task.doi.as_deref(),
                                    Some(&task.url),
                                    Some("manual unlock cancelled; caller dropped"),
                                );
                                continue;
                            }
                            AwaitOutcome::TimedOut => {
                                events.browser_status(
                                    "error",
                                    task.doi.as_deref(),
                                    Some(&task.url),
                                    Some("manual unlock timed out"),
                                );
                                if !reply.is_closed() {
                                    let _ = reply.send((
                                        InteractiveUnlockResult::TimedOut(format!(
                                            "manual unlock timed out after {}ms",
                                            task.timeout.as_millis()
                                        )),
                                        0,
                                    ));
                                }
                                continue;
                            }
                        };
                        let Some(current) = session.as_ref() else {
                            if !reply.is_closed() {
                                let _ = reply.send((
                                    InteractiveUnlockResult::Failed(
                                        "no active browser session".into(),
                                    ),
                                    opens,
                                ));
                            }
                            continue;
                        };
                        events.browser_status(
                            "waiting_manual",
                            task.doi.as_deref(),
                            Some(&task.url),
                            Some("waiting for one-shot user completion in browser window"),
                        );
                        emit_metrics(&events, &stats);

                        let backend_cancel = cancel.clone();
                        let mut caller_gone = false;
                        let outcome = match await_cancellable(
                            backend.interactive_manual_unlock(
                                current.handle.as_ref(),
                                &task.url,
                                &task.scope_domains,
                                task.kind,
                                task.timeout,
                                backend_cancel,
                            ),
                            reply.closed(),
                            op_deadline(task.timeout, None),
                        )
                        .await
                        {
                            AwaitOutcome::Done(o) => o,
                            AwaitOutcome::CallerGone => {
                                caller_gone = true;
                                cancel.cancel();
                                InteractiveUnlockResult::Cancelled(
                                    "caller dropped manual unlock".into(),
                                )
                            }
                            AwaitOutcome::TimedOut => InteractiveUnlockResult::TimedOut(
                                format!(
                                    "manual unlock timed out after {}ms",
                                    task.timeout.as_millis()
                                ),
                            ),
                        };

                        // On timeout or cancellation, close the visible interactive browser
                        // cleanly if the user's normal mode is headless so no stray window lingers.
                        if matches!(
                            outcome,
                            InteractiveUnlockResult::TimedOut(_)
                                | InteractiveUnlockResult::Cancelled(_)
                        ) && config.browser_headless
                        {
                            if let Some(old) = session.take() {
                                let _ = tokio::time::timeout(
                                    config.browser_timeout,
                                    backend.close_session(old.handle),
                                )
                                .await;
                                stats.active_sessions.store(0, Ordering::SeqCst);
                            }
                            events.browser_status(
                                "stopped",
                                task.doi.as_deref(),
                                None,
                                Some("closed interactive browser after manual timeout/cancel"),
                            );
                        } else {
                            events.browser_status(
                                "ready",
                                task.doi.as_deref(),
                                Some(&task.url),
                                Some("manual unlock flow finished"),
                            );
                        }
                        emit_metrics(&events, &stats);
                        if !caller_gone {
                            let _ = reply.send((outcome, opens));
                        }
                    }
                    BrowserCommand::ResetAuth => {
                        blocked_dois.clear();
                        load_backoff_until = None;
                        events.browser_status("ready", None, None, Some("browser auth gates cleared"));
                    }
                    BrowserCommand::ClearScopeGates => {
                        // Clear NeedsLogin/Challenge gates (preserve NotEntitled gates!).
                        blocked_dois.retain(|_, (status, _, _)| *status == BrowserStatus::NotEntitled);
                    }
                    BrowserCommand::BackoffExpired { generation } => {
                        if generation == launch_generation && load_backoff_until.is_some() {
                            load_backoff_until = None;
                            events.browser_status(
                                "stopped",
                                None,
                                None,
                                Some("browser launch backoff expired"),
                            );
                        }
                    }
                    BrowserCommand::Shutdown { reply } => {
                        if let Some(current) = session.take() {
                            backend.close_session(current.handle).await;
                        }
                        stats.active_sessions.store(0, Ordering::SeqCst);
                        stats.interactive_active.store(false, Ordering::SeqCst);
                        events.browser_status(
                            "stopped",
                            None,
                            None,
                            Some("browser manager shutdown; all browser processes closed"),
                        );
                        emit_metrics(&events, &stats);
                        let _ = reply.send(());
                        break;
                    }
                }
            }
            _ = tokio::time::sleep_until(idle_deadline), if can_idle_close => {
                if let Some(current) = session.take() {
                    backend.close_session(current.handle).await;
                    stats.active_sessions.store(0, Ordering::SeqCst);
                    events.browser_status(
                        "idle_closed",
                        None,
                        None,
                        Some("persistent browser closed cleanly after idle timeout"),
                    );
                    emit_metrics(&events, &stats);
                }
            }
        }
    }

    if let Some(current) = session.take() {
        backend.close_session(current.handle).await;
        stats.active_sessions.store(0, Ordering::SeqCst);
        emit_metrics(&events, &stats);
    }
}

#[allow(clippy::too_many_arguments)]
async fn ensure_session(
    session: &mut Option<ActiveSession>,
    load_backoff_until: &mut Option<Instant>,
    launch_generation: &mut u64,
    tx: &mpsc::Sender<BrowserCommand>,
    config: &Config,
    events: &EventBus,
    stats: &BrowserCounters,
    backend: &Arc<dyn BrowserBackend>,
    headless: bool,
    doi: Option<&str>,
    url: Option<&str>,
) -> Result<u32> {
    if session.as_ref().is_some_and(|s| s.handle.is_exited()) {
        if let Some(old) = session.take() {
            backend.close_session(old.handle).await;
        }
        stats.active_sessions.store(0, Ordering::SeqCst);
        stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
        events.browser_status(
            "exited",
            doi,
            url,
            Some("browser exited unexpectedly; relaunching on demand"),
        );
        emit_metrics(events, stats);
    }
    if session.is_some() {
        return Ok(0);
    }
    if let Some(until) = *load_backoff_until {
        if Instant::now() < until {
            let remaining = until.saturating_duration_since(Instant::now());
            events.browser_status(
                "launch_backoff",
                doi,
                url,
                Some("browser launch failed recently; waiting before retry"),
            );
            return Err(FetchError::Browser(format!(
                "browser launch backoff active for {}s",
                remaining.as_secs().max(1)
            )));
        }
        *load_backoff_until = None;
    }

    events.browser_status(
        "launching",
        doi,
        url,
        Some(if headless {
            "starting persistent headless Chromium"
        } else {
            "starting single visible persistent Chromium window"
        }),
    );

    match backend
        .launch_session(
            &config.browser_profile_dir(),
            config.browser_executable.as_deref(),
            headless,
            config.browser_timeout,
        )
        .await
    {
        Ok(handle) => {
            stats.total_launches.fetch_add(1, Ordering::SeqCst);
            stats.active_sessions.store(1, Ordering::SeqCst);
            *session = Some(ActiveSession {
                visible: handle.is_visible(),
                handle,
            });
            events.browser_status(
                "ready",
                doi,
                url,
                Some("persistent Chromium ready; reusing across subsequent pages"),
            );
            emit_metrics(events, stats);
            Ok(1)
        }
        Err(error) => {
            *load_backoff_until = Some(Instant::now() + LAUNCH_BACKOFF);
            *launch_generation += 1;
            let generation = *launch_generation;
            let timer_tx = tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(LAUNCH_BACKOFF).await;
                let _ = timer_tx
                    .send(BrowserCommand::BackoffExpired { generation })
                    .await;
            });
            stats.unexpected_events.fetch_add(1, Ordering::SeqCst);
            events.browser_status("error", doi, url, Some(&error.to_string()));
            emit_metrics(events, stats);
            Err(error)
        }
    }
}

fn emit_metrics(events: &EventBus, stats: &BrowserCounters) {
    let s = stats.snapshot();
    events.browser_metrics(s.total_launches, s.active_sessions, s.interactive_active);
}

// ============================================================================
// Deterministic Mock Browser Backend (available unconditionally for tests!)
// ============================================================================

/// Scriptable behavior for `MockBrowserBackend` used by deterministic unit &
/// integration tests (no Chrome required).
#[derive(Clone)]
pub enum MockManualBehavior {
    /// Simulate user completing login/challenge after `delay`, returning `doc`.
    SucceedAfter {
        delay: Duration,
        document: BrowserDocument,
    },
    /// Simulate user landing on a genuine paywall (`NOT_ENTITLED`).
    NotEntitled(String),
    /// Simulate user never completing the manual action -> waits until timeout/cancel.
    NeverComplete,
    /// Immediate error.
    Fail(String),
}

struct MockSession {
    visible: bool,
    exited: AtomicBool,
}

impl ManagedBrowserSession for MockSession {
    fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    fn is_visible(&self) -> bool {
        self.visible
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any + Send> {
        self
    }
}

/// Deterministic mock implementation of `BrowserBackend` with exact counters
/// for launches, closes, active sessions, resolves, fetches, and manual unlocks.
pub struct MockBrowserBackend {
    pub launches: AtomicU64,
    pub visible_launches: AtomicU64,
    pub closes: AtomicU64,
    pub active: AtomicU32,
    pub manual_calls: AtomicU64,
    pub fetch_calls: AtomicU64,
    pub resolve_calls: AtomicU64,
    resolve_map: Mutex<HashMap<String, BrowserResolution>>,
    default_resolve: Mutex<BrowserResolution>,
    fetch_doc: Mutex<Option<BrowserDocument>>,
    manual_behavior: Mutex<MockManualBehavior>,
    /// One-shot delays (taken by the next resolve/fetch call) so tests can
    /// prove the actor cancels in-flight work on dropped/timed-out replies.
    resolve_delay: Mutex<Option<Duration>>,
    fetch_delay: Mutex<Option<Duration>>,
}

impl MockBrowserBackend {
    pub fn new(manual_behavior: MockManualBehavior) -> Self {
        Self {
            launches: AtomicU64::new(0),
            visible_launches: AtomicU64::new(0),
            closes: AtomicU64::new(0),
            active: AtomicU32::new(0),
            manual_calls: AtomicU64::new(0),
            fetch_calls: AtomicU64::new(0),
            resolve_calls: AtomicU64::new(0),
            resolve_delay: Mutex::new(None),
            fetch_delay: Mutex::new(None),
            resolve_map: Mutex::new(HashMap::new()),
            default_resolve: Mutex::new(BrowserResolution {
                status: BrowserStatus::NeedsLogin,
                final_url: Some("https://www.sciencedirect.com/login".into()),
                pdf_url: None,
                title: Some("Sign in".into()),
                message: Some("institutional SSO login required".into()),
                html_available: false,
            }),
            fetch_doc: Mutex::new(None),
            manual_behavior: Mutex::new(manual_behavior),
        }
    }

    pub fn set_resolve(&self, doi: &str, res: BrowserResolution) {
        self.resolve_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(doi.trim().to_ascii_lowercase(), res);
    }

    pub fn set_fetch_document(&self, doc: BrowserDocument) {
        *self.fetch_doc.lock().unwrap_or_else(|e| e.into_inner()) = Some(doc);
    }

    pub fn set_manual_behavior(&self, behavior: MockManualBehavior) {
        *self
            .manual_behavior
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = behavior;
    }

    pub fn set_resolve_delay(&self, delay: Duration) {
        *self.resolve_delay.lock().unwrap_or_else(|e| e.into_inner()) = Some(delay);
    }

    pub fn set_fetch_delay(&self, delay: Duration) {
        *self.fetch_delay.lock().unwrap_or_else(|e| e.into_inner()) = Some(delay);
    }
}

impl BrowserBackend for MockBrowserBackend {
    fn launch_session<'a>(
        &'a self,
        _profile_dir: &'a Path,
        _executable: Option<&'a Path>,
        headless: bool,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Box<dyn ManagedBrowserSession>>> {
        Box::pin(async move {
            self.launches.fetch_add(1, Ordering::SeqCst);
            if !headless {
                self.visible_launches.fetch_add(1, Ordering::SeqCst);
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(MockSession {
                visible: !headless,
                exited: AtomicBool::new(false),
            }) as Box<dyn ManagedBrowserSession>)
        })
    }

    fn resolve<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        doi: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserResolution>> {
        let key = doi.trim().to_ascii_lowercase();
        let res = self
            .resolve_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .unwrap_or_else(|| {
                self.default_resolve
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let delay = self
            .resolve_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Box::pin(async move {
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            Ok(res)
        })
    }

    fn fetch_document<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        url: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<BrowserDocument>> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        let doc = self
            .fetch_doc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let url = url.to_string();
        let delay = self
            .fetch_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Box::pin(async move {
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            match doc {
                Some(mut d) => {
                    if d.final_url.is_empty() {
                        d.final_url = url;
                    }
                    Ok(d)
                }
                None => Err(FetchError::Browser(format!(
                    "mock fetch_document not configured for {url}"
                ))),
            }
        })
    }

    fn interactive_manual_unlock<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        _url: &'a str,
        _scope_domains: &'a [String],
        _kind: ManualUnlockKind,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, InteractiveUnlockResult> {
        self.manual_calls.fetch_add(1, Ordering::SeqCst);
        let behavior = self
            .manual_behavior
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Box::pin(async move {
            match behavior {
                MockManualBehavior::SucceedAfter { delay, document } => {
                    tokio::select! {
                        _ = cancel.cancelled() => InteractiveUnlockResult::Cancelled("cancelled".into()),
                        _ = tokio::time::sleep(timeout) => InteractiveUnlockResult::TimedOut(
                            format!("timed out after {}s", timeout.as_secs())
                        ),
                        _ = tokio::time::sleep(delay) => InteractiveUnlockResult::Fetched(document),
                    }
                }
                MockManualBehavior::NotEntitled(reason) => {
                    InteractiveUnlockResult::NotEntitled(reason)
                }
                MockManualBehavior::NeverComplete => {
                    tokio::select! {
                        _ = cancel.cancelled() => InteractiveUnlockResult::Cancelled("cancelled".into()),
                        _ = tokio::time::sleep(timeout) => InteractiveUnlockResult::TimedOut(
                            format!("manual unlock timed out after {}ms", timeout.as_millis())
                        ),
                    }
                }
                MockManualBehavior::Fail(msg) => InteractiveUnlockResult::Failed(msg),
            }
        })
    }

    fn print_html_to_pdf<'a>(
        &'a self,
        _session: &'a dyn ManagedBrowserSession,
        html: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        let len = html.len();
        Box::pin(async move {
            if len == 0 {
                return Err(FetchError::InvalidInput("empty HTML for printToPDF".into()));
            }
            Ok(b"%PDF-1.4\n%MockPrintToPDF\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF".to_vec())
        })
    }

    fn close_session<'a>(&'a self, session: Box<dyn ManagedBrowserSession>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(ms) = session.into_any().downcast::<MockSession>() {
                ms.exited.store(true, Ordering::SeqCst);
            }
            self.closes.fetch_add(1, Ordering::SeqCst);
            self.active.fetch_sub(1, Ordering::SeqCst);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Format;
    use crate::session_vault::SavedCookie;

    fn sample_pdf_doc(url: &str) -> BrowserDocument {
        BrowserDocument {
            bytes: b"%PDF-1.4\nfake verified test pdf content".to_vec(),
            format: Format::Pdf,
            final_url: url.to_string(),
            pdf_url: Some(format!("{url}/pdf")),
            title: Some("Sample Paper".into()),
            cookies: vec![SavedCookie::simple(
                "sd_session",
                "elsevier-valid-cookie-12345",
                Some(".sciencedirect.com".into()),
                Some("/".into()),
            )],
        }
    }

    fn make_task(doi: &str, url: &str, timeout: Duration) -> ManualUnlockTask {
        ManualUnlockTask {
            action_id: None,
            paper_key: format!("doi:{doi}"),
            doi: Some(doi.to_string()),
            url: url.to_string(),
            publisher: Some("sciencedirect.com".into()),
            channel: "browser".into(),
            scope: "publisher:sciencedirect.com".into(),
            scope_domains: vec!["sciencedirect.com".into()],
            kind: ManualUnlockKind::PublisherSso,
            reason: "institutional_sso".into(),
            timeout,
        }
    }

    #[tokio::test]
    async fn one_shot_unlock_persists_session_and_reuses_for_second_paper() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.browser_headless = false;
        config.browser_idle_timeout = Duration::from_secs(30);

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let doc1 = sample_pdf_doc("https://www.sciencedirect.com/science/article/pii/S1");
        let doc2 = sample_pdf_doc("https://www.sciencedirect.com/science/article/pii/S2");

        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
            delay: Duration::from_millis(25),
            document: doc1.clone(),
        }));
        backend.set_fetch_document(doc2.clone());

        let mgr =
            BrowserManager::with_backend(&config, events.clone(), vault.clone(), backend.clone());

        // Paper 1: triggers ONE visible browser launch + ONE manual unlock, fetches in same session, persists cookies.
        let out1 = mgr
            .manual_unlock_and_fetch(make_task(
                "10.1016/j.test.1",
                "https://www.sciencedirect.com/science/article/pii/S1",
                Duration::from_secs(5),
            ))
            .await;
        match out1 {
            ManualUnlockOutcome::Fetched {
                browser_opens,
                manual_interventions,
                reused_session,
                persisted_cookies,
                document,
                ..
            } => {
                assert_eq!(browser_opens, 1);
                assert_eq!(manual_interventions, 1);
                assert!(!reused_session);
                assert_eq!(persisted_cookies, 1);
                assert!(document.bytes.starts_with(b"%PDF-"));
            }
            other => panic!("expected Fetched, got {other:?}"),
        }
        assert!(vault.has_valid_publisher_session("sciencedirect.com"));

        // Paper 2 on SAME publisher: 0 additional browser launches, 0 manual interventions!
        let out2 = mgr
            .manual_unlock_and_fetch(make_task(
                "10.1016/j.test.2",
                "https://www.sciencedirect.com/science/article/pii/S2",
                Duration::from_secs(5),
            ))
            .await;
        match out2 {
            ManualUnlockOutcome::Fetched {
                browser_opens,
                manual_interventions,
                reused_session,
                ..
            } => {
                assert_eq!(browser_opens, 0);
                assert_eq!(manual_interventions, 0);
                assert!(reused_session);
            }
            other => panic!("expected reused Fetched, got {other:?}"),
        }

        assert_eq!(backend.launches.load(Ordering::SeqCst), 1);
        assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);
        assert_eq!(events.snapshot().metrics.manual_resolved_count, 1);

        mgr.shutdown().await;
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
        assert_eq!(backend.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_requests_on_same_publisher_open_at_most_one_browser() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.browser_headless = false;

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let doc = sample_pdf_doc("https://www.sciencedirect.com/science/article/pii/S10");
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
            delay: Duration::from_millis(80),
            document: doc.clone(),
        }));
        backend.set_fetch_document(doc);

        let mgr = BrowserManager::with_backend(&config, events.clone(), vault, backend.clone());

        let t1 = make_task(
            "10.1016/j.c.1",
            "https://www.sciencedirect.com/science/article/pii/S10",
            Duration::from_secs(5),
        );
        let t2 = make_task(
            "10.1016/j.c.2",
            "https://www.sciencedirect.com/science/article/pii/S11",
            Duration::from_secs(5),
        );
        let t3 = make_task(
            "10.1016/j.c.3",
            "https://www.sciencedirect.com/science/article/pii/S12",
            Duration::from_secs(5),
        );

        let (r1, r2, r3) = tokio::join!(
            mgr.manual_unlock_and_fetch(t1),
            mgr.manual_unlock_and_fetch(t2),
            mgr.manual_unlock_and_fetch(t3),
        );
        assert!(matches!(r1, ManualUnlockOutcome::Fetched { .. }));
        assert!(matches!(r2, ManualUnlockOutcome::Fetched { .. }));
        assert!(matches!(r3, ManualUnlockOutcome::Fetched { .. }));

        // Strictly AT MOST 1 browser launch and 1 manual unlock for all 3 concurrent DOIs!
        assert_eq!(backend.launches.load(Ordering::SeqCst), 1);
        assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);

        mgr.shutdown().await;
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn manual_timeout_returns_cleanly_without_hanging() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.browser_headless = true;

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        let mgr = BrowserManager::with_backend(&config, events.clone(), vault, backend.clone());

        let out = mgr
            .manual_unlock_and_fetch(make_task(
                "10.1016/j.timeout.1",
                "https://www.sciencedirect.com/science/article/pii/TIMEOUT",
                Duration::from_millis(80),
            ))
            .await;
        assert!(matches!(out, ManualUnlockOutcome::TimedOut { .. }));
        assert_eq!(events.snapshot().metrics.manual_timeout_count, 1);
        // Because normal mode is headless, visible interactive window closed cleanly on timeout!
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);

        mgr.shutdown().await;
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn not_entitled_never_launches_browser() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        let mgr = BrowserManager::with_backend(&config, events, vault, backend.clone());

        mgr.mark_not_entitled("10.1016/j.paywall.1");
        let out = mgr
            .manual_unlock_and_fetch(make_task(
                "10.1016/j.paywall.1",
                "https://www.sciencedirect.com/science/article/pii/PAYWALL",
                Duration::from_secs(5),
            ))
            .await;
        assert!(matches!(
            out,
            ManualUnlockOutcome::NotEntitled {
                browser_opens: 0,
                ..
            }
        ));
        assert_eq!(backend.launches.load(Ordering::SeqCst), 0);
        assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 0);

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn idle_auto_close_cleans_up_browser_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.browser_idle_timeout = Duration::from_millis(80);

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        backend.set_resolve(
            "10.1000/idle",
            BrowserResolution {
                status: BrowserStatus::CandidateFound,
                final_url: Some("https://example.org/paper".into()),
                pdf_url: Some("https://example.org/paper.pdf".into()),
                title: Some("Idle Test".into()),
                message: None,
                html_available: false,
            },
        );
        let mgr = BrowserManager::with_backend(&config, events.clone(), vault, backend.clone());

        let _ = mgr.resolve("10.1000/idle").await.unwrap();
        assert_eq!(backend.active.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
        assert_eq!(backend.closes.load(Ordering::SeqCst), 1);
        assert_eq!(events.snapshot().browser.state, "idle_closed");

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_cancels_inflight_manual_unlock_and_leaves_zero_active() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();

        let events = Arc::new(EventBus::new());
        let vault = Arc::new(SessionVault::open(config.session_vault_path()).unwrap());
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        let mgr = BrowserManager::with_backend(&config, events, vault, backend.clone());

        let mgr_clone = mgr.clone();
        let handle = tokio::spawn(async move {
            mgr_clone
                .manual_unlock_and_fetch(make_task(
                    "10.1016/j.cancel.1",
                    "https://www.sciencedirect.com/science/article/pii/CANCEL",
                    Duration::from_secs(60),
                ))
                .await
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        mgr.shutdown().await;

        let out = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("shutdown should cancel manual unlock immediately")
            .unwrap();
        assert!(matches!(out, ManualUnlockOutcome::Failed { .. }));
        assert_eq!(backend.active.load(Ordering::SeqCst), 0);
        assert_eq!(
            backend.launches.load(Ordering::SeqCst),
            backend.closes.load(Ordering::SeqCst)
        );
    }

    fn test_mgr() -> (tempfile::TempDir, BrowserManager, Arc<MockBrowserBackend>) {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        config.browser_headless = true;
        config.browser_idle_timeout = Duration::from_secs(60);
        let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
        let mgr = BrowserManager::with_backend(
            &config,
            Arc::new(EventBus::new()),
            Arc::new(SessionVault::open(config.session_vault_path()).unwrap()),
            backend.clone(),
        );
        (dir, mgr, backend)
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not met within deadline");
    }

    #[tokio::test]
    async fn dropped_fetch_frees_actor_for_next_command() {
        let (_dir, mgr, backend) = test_mgr();
        let url = "https://example.org/paper.pdf";
        backend.set_fetch_document(sample_pdf_doc(url));
        backend.set_fetch_delay(Duration::from_secs(10));

        let mgr2 = mgr.clone();
        let handle = tokio::spawn(async move { mgr2.fetch_document_with_opens(url).await });
        wait_until(|| backend.fetch_calls.load(Ordering::SeqCst) >= 1).await;
        handle.abort();

        let (doc, _) =
            tokio::time::timeout(Duration::from_secs(2), mgr.fetch_document_with_opens(url))
                .await
                .expect("actor must be freed by dropped fetch")
                .unwrap();
        assert!(doc.bytes.starts_with(b"%PDF-"));

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn resolve_until_times_out_including_queue_wait_and_frees_actor() {
        let (_dir, mgr, backend) = test_mgr();
        backend.set_resolve_delay(Duration::from_secs(10));

        let mgr2 = mgr.clone();
        let slow = tokio::spawn(async move { mgr2.resolve("10.1/slow").await });
        wait_until(|| backend.resolve_calls.load(Ordering::SeqCst) >= 1).await;

        // Queued behind the slow resolve: must time out on queue wait alone.
        let start = Instant::now();
        let err = mgr
            .resolve_until(
                "10.1/queued",
                tokio::time::Instant::now() + Duration::from_millis(100),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got {err}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "queue-wait timeout took too long: {:?}",
            start.elapsed()
        );

        slow.abort();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            mgr.resolve_until(
                "10.1/fast",
                tokio::time::Instant::now() + Duration::from_secs(2),
            ),
        )
        .await
        .expect("actor must be freed after cancellation")
        .unwrap();
        assert_eq!(res.status, BrowserStatus::NeedsLogin);

        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn fetch_document_with_opens_until_times_out_and_frees_actor() {
        let (_dir, mgr, backend) = test_mgr();
        let url = "https://example.org/slow.pdf";
        backend.set_fetch_document(sample_pdf_doc(url));
        backend.set_fetch_delay(Duration::from_secs(10));

        let start = Instant::now();
        let err = mgr
            .fetch_document_with_opens_until(
                url,
                tokio::time::Instant::now() + Duration::from_millis(100),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got {err}"
        );
        assert!(start.elapsed() < Duration::from_secs(2));

        let (doc, _) = tokio::time::timeout(
            Duration::from_secs(2),
            mgr.fetch_document_with_opens_until(
                url,
                tokio::time::Instant::now() + Duration::from_secs(2),
            ),
        )
        .await
        .expect("actor must be freed after timed-out fetch")
        .unwrap();
        assert!(doc.bytes.starts_with(b"%PDF-"));

        mgr.shutdown().await;
    }
}
