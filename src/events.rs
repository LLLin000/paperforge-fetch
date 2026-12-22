//! Event-driven runtime state: a single source of truth for papers, hosts,
//! WebVPN/login, personal session vault, one-shot manual actions, and browser
//! lifecycle, pushed to daemon & UI SSE subscribers without polling.

use crate::domain::{
    CacheTier, JobSummary, OutcomeStatus, PendingManualAction, SessionHealthEntry, TaskTelemetry,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub ts_ms: u64,
    pub event: RuntimeEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeEvent {
    DaemonStarted {
        listen: String,
        version: String,
    },
    DaemonUiReady {
        ui_url: String,
    },
    DaemonStopping {
        reason: String,
    },
    PaperStatus {
        paper: String,
        doi: Option<String>,
        state: String,
        status: Option<String>,
        provider: Option<String>,
        path: Option<String>,
        message: Option<String>,
        elapsed_ms: Option<u64>,
    },
    TaskCompleted {
        paper: String,
        doi: Option<String>,
        status: OutcomeStatus,
        telemetry: TaskTelemetry,
    },
    RouteDecision {
        paper: String,
        route: String,
        provider: Option<String>,
        reason: String,
    },
    HostBlocked {
        host: String,
        until_epoch_ms: u64,
        reason: String,
    },
    HostUnblocked {
        host: String,
        until_epoch_ms: u64,
    },
    HostCooldown {
        host: String,
        publisher: Option<String>,
        route: Option<String>,
        until_epoch_ms: u64,
        reason: String,
        active: bool,
    },
    WebVpnStatus {
        state: String,
        ticket_present: bool,
        session_valid: Option<bool>,
        message: Option<String>,
    },
    AuthState {
        scope: String,
        label: String,
        kind: String,
        state: String,
        valid: Option<bool>,
        cookie_count: usize,
        base_url: Option<String>,
        message: Option<String>,
    },
    SessionVaultStatus {
        summary: Value,
    },
    BrowserStatus {
        state: String,
        current_doi: Option<String>,
        final_url: Option<String>,
        message: Option<String>,
    },
    BrowserMetrics {
        launch_count: u64,
        active_sessions: u32,
        interactive_active: bool,
    },
    LoginRequired {
        channel: String,
        target: Option<String>,
        doi: Option<String>,
        message: String,
    },
    ManualRequired {
        action_id: String,
        paper_key: String,
        doi: Option<String>,
        url: String,
        publisher: Option<String>,
        channel: String,
        scope: Option<String>,
        reason: String,
        solvable: bool,
        instructions: Option<String>,
        timeout_secs: Option<u64>,
    },
    ManualStarted {
        action_id: String,
        doi: Option<String>,
        scope: Option<String>,
        publisher: Option<String>,
        url: Option<String>,
        message: Option<String>,
    },
    ManualResolved {
        action_id: String,
        doi: Option<String>,
        scope: Option<String>,
        publisher: Option<String>,
        message: Option<String>,
    },
    ManualTimeout {
        action_id: String,
        doi: Option<String>,
        scope: Option<String>,
        message: Option<String>,
    },
    ManualDismissed {
        action_id: String,
        reason: String,
    },
    UnexpectedEvent {
        paper: String,
        doi: Option<String>,
        publisher: Option<String>,
        kind: String,
        detail: String,
    },
    PaperLifecycle {
        paper: String,
        doi: Option<String>,
        state: String,
        job_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    JobUpdated {
        job: JobSummary,
    },
    ManualGroupUpdated {
        action_id: String,
        scope: String,
        publisher: Option<String>,
        representative_url: String,
        waiting_dois: Vec<String>,
    },
    FormatAdapted {
        paper: String,
        doi: Option<String>,
        original_format: String,
        pdf_origin: Option<String>,
        synthesized_pdf_path: Option<String>,
        canonical_json_path: Option<String>,
        fulltext_md_path: Option<String>,
        paperforge_ready: bool,
    },
    DownloadProgress {
        paper: String,
        doi: Option<String>,
        provider: Option<String>,
        bytes_done: u64,
        bytes_total: Option<u64>,
        pct: Option<f64>,
    },
}

/// Compute download completion percentage rounded to 1 decimal place (`0.0..=100.0`).
pub fn compute_progress_pct(bytes_done: u64, bytes_total: Option<u64>) -> Option<f64> {
    let total = bytes_total?;
    if total == 0 {
        return None;
    }
    let raw = (bytes_done as f64 / total as f64) * 100.0;
    Some((raw.clamp(0.0, 100.0) * 10.0).round() / 10.0)
}

/// Structured machine-readable NDJSON progress event emitted by `--progress`.
/// Designed so PaperForge's Fetch Drawer renders crisp single-line status rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum FetchProgressEvent {
    Resolving {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
    },
    Downloading {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        bytes_done: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes_total: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pct: Option<f64>,
    },
    ZoteroAttaching {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zotero_collection: Option<String>,
    },
    NeedsChromeLogin {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        publisher: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Done {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        source_channel: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zotero_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zotero_collection: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zotero_status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pdf_path: Option<String>,
        elapsed_ms: u64,
    },
    Failed {
        paper: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doi: Option<String>,
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
}

impl FetchProgressEvent {
    /// Convert a live `RuntimeEvent` into a CLI NDJSON progress event when relevant.
    /// Terminal `Done`/`Failed` events are emitted explicitly after optional Zotero
    /// attachment so they carry the final `zotero_key` and `zotero_collection`.
    pub fn from_runtime_event(event: &RuntimeEvent) -> Option<Self> {
        match event {
            RuntimeEvent::PaperStatus {
                paper, doi, state, ..
            } if state == "resolving" => Some(Self::Resolving {
                paper: paper.clone(),
                doi: doi.clone(),
            }),
            RuntimeEvent::DownloadProgress {
                paper,
                doi,
                provider,
                bytes_done,
                bytes_total,
                pct,
            } => Some(Self::Downloading {
                paper: paper.clone(),
                doi: doi.clone(),
                provider: provider.clone(),
                bytes_done: *bytes_done,
                bytes_total: *bytes_total,
                pct: *pct,
            }),
            RuntimeEvent::ManualRequired {
                action_id,
                paper_key,
                doi,
                url,
                publisher,
                reason,
                solvable,
                ..
            } if *solvable => Some(Self::NeedsChromeLogin {
                paper: paper_key.clone(),
                doi: doi.clone(),
                url: url.clone(),
                action_id: Some(action_id.clone()),
                publisher: publisher.clone(),
                reason: Some(reason.clone()),
            }),
            RuntimeEvent::LoginRequired {
                channel,
                target,
                doi,
                message,
            } => {
                let url = target.as_deref().filter(|s| !s.trim().is_empty())?;
                let paper = doi
                    .as_deref()
                    .map(|d| format!("doi:{}", d.to_ascii_lowercase()))
                    .unwrap_or_else(|| channel.clone());
                Some(Self::NeedsChromeLogin {
                    paper,
                    doi: doi.clone(),
                    url: url.to_string(),
                    action_id: None,
                    publisher: None,
                    reason: Some(message.clone()),
                })
            }
            _ => None,
        }
    }

    /// Build the terminal `Done` or `Failed` progress event for a completed `PaperResult`.
    pub fn from_result(
        paper: &crate::domain::PaperRef,
        result: &crate::domain::PaperResult,
    ) -> Self {
        let paper_key = paper.key();
        let doi = result.doi.clone().or_else(|| paper.doi.clone());
        if result.status.is_success() {
            let source_channel = result
                .telemetry
                .route_used
                .clone()
                .or_else(|| result.source.map(|s| s.as_str().to_string()))
                .unwrap_or_else(|| "unknown".to_string());
            let pdf_path = result
                .artifact
                .as_ref()
                .filter(|a| a.format == crate::domain::Format::Pdf)
                .map(|a| a.path.display().to_string())
                .or_else(|| {
                    result
                        .format_info
                        .as_ref()
                        .and_then(|f| f.synthesized_pdf_path.as_ref())
                        .map(|p| p.display().to_string())
                })
                .or_else(|| {
                    result
                        .artifact
                        .as_ref()
                        .map(|a| a.path.display().to_string())
                });
            let elapsed_ms = result.telemetry.latency_ms.max(result.elapsed_ms);
            Self::Done {
                paper: paper_key,
                doi,
                source_channel,
                status: result.status.as_str().to_string(),
                zotero_key: result.zotero_key.clone(),
                zotero_collection: result.zotero_collection.clone(),
                zotero_status: result.zotero_status.clone(),
                pdf_path,
                elapsed_ms,
            }
        } else {
            let message = result
                .message
                .clone()
                .or_else(|| result.manual_download.as_ref().map(|g| g.summary.clone()))
                .unwrap_or_else(|| result.status.as_str().to_string());
            let url = result
                .manual_action
                .as_ref()
                .map(|a| a.url.clone())
                .or_else(|| result.manual_download.as_ref().map(|g| g.open_url.clone()));
            Self::Failed {
                paper: paper_key,
                doi,
                code: result.status.as_str().to_string(),
                message,
                url,
            }
        }
    }

    /// Build a `NeedsChromeLogin` event from a finished `PaperResult` when it stopped
    /// on a solvable login/challenge gate and carries a target URL.
    pub fn chrome_login_from_result(
        paper: &crate::domain::PaperRef,
        result: &crate::domain::PaperResult,
    ) -> Option<Self> {
        if !result.status.is_manual_solvable() {
            return None;
        }
        let doi = result.doi.clone().or_else(|| paper.doi.clone());
        if let Some(action) = &result.manual_action {
            if action.solvable && !action.url.trim().is_empty() {
                return Some(Self::NeedsChromeLogin {
                    paper: paper.key(),
                    doi,
                    url: action.url.clone(),
                    action_id: Some(action.action_id.clone()),
                    publisher: action.publisher.clone(),
                    reason: Some(action.reason.clone()),
                });
            }
        }
        let url = result
            .manual_download
            .as_ref()
            .map(|g| g.open_url.clone())
            .filter(|u| !u.trim().is_empty())?;
        Some(Self::NeedsChromeLogin {
            paper: paper.key(),
            doi,
            url,
            action_id: None,
            publisher: result
                .manual_download
                .as_ref()
                .and_then(|g| g.publisher.clone()),
            reason: result.message.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonSnapshot {
    pub listen: String,
    pub version: String,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PaperSnapshot {
    pub paper: String,
    pub doi: Option<String>,
    pub state: String,
    pub status: Option<String>,
    pub provider: Option<String>,
    pub path: Option<String>,
    pub message: Option<String>,
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TaskTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_pdf_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_json_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fulltext_md_path: Option<String>,
    #[serde(default)]
    pub paperforge_ready: bool,
    pub updated_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HostSnapshot {
    pub host: String,
    pub state: String,
    pub reason: String,
    pub until_epoch_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    pub updated_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebVpnSnapshot {
    pub state: String,
    pub ticket_present: bool,
    pub session_valid: Option<bool>,
    pub message: Option<String>,
    pub updated_seq: u64,
}

impl Default for WebVpnSnapshot {
    fn default() -> Self {
        Self {
            state: "unknown".into(),
            ticket_present: false,
            session_valid: None,
            message: None,
            updated_seq: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserSnapshot {
    pub state: String,
    pub current_doi: Option<String>,
    pub final_url: Option<String>,
    pub message: Option<String>,
    #[serde(default)]
    pub launch_count: u64,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub interactive_active: bool,
    pub updated_seq: u64,
}

impl Default for BrowserSnapshot {
    fn default() -> Self {
        Self {
            state: "stopped".into(),
            current_doi: None,
            final_url: None,
            message: None,
            launch_count: 0,
            active_sessions: 0,
            interactive_active: false,
            updated_seq: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonMetricsSnapshot {
    pub total_tasks: u64,
    pub succeeded_tasks: u64,
    pub cold_network_tasks: u64,
    pub warm_daemon_tasks: u64,
    pub warm_cache_hits: u64,
    pub local_reuses: u64,
    pub not_entitled_tasks: u64,
    pub manual_required_count: u64,
    pub manual_resolved_count: u64,
    pub manual_timeout_count: u64,
    pub unexpected_events_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RuntimeSnapshot {
    pub seq: u64,
    pub daemon: DaemonSnapshot,
    pub papers: HashMap<String, PaperSnapshot>,
    pub hosts: HashMap<String, HostSnapshot>,
    pub webvpn: WebVpnSnapshot,
    pub browser: BrowserSnapshot,
    #[serde(default)]
    pub auth_sessions: HashMap<String, SessionHealthEntry>,
    #[serde(default)]
    pub session_vault: Value,
    #[serde(default)]
    pub pending_manual_actions: HashMap<String, PendingManualAction>,
    #[serde(default)]
    pub manual_waiting_dois: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub jobs: HashMap<String, JobSummary>,
    #[serde(default)]
    pub metrics: DaemonMetricsSnapshot,
    pub recent_events: VecDeque<EventEnvelope>,
}

struct Inner {
    seq: AtomicU64,
    tx: broadcast::Sender<EventEnvelope>,
    snapshot: RwLock<RuntimeSnapshot>,
}

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<Inner>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            inner: Arc::new(Inner {
                seq: AtomicU64::new(0),
                tx,
                snapshot: RwLock::new(RuntimeSnapshot::default()),
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.inner.tx.subscribe()
    }

    pub fn current_seq(&self) -> u64 {
        self.inner.seq.load(Ordering::SeqCst)
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn webvpn_session_valid(&self) -> Option<bool> {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .webvpn
            .session_valid
    }

    pub fn browser_launch_count(&self) -> u64 {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .browser
            .launch_count
    }

    pub fn active_browser_sessions(&self) -> u32 {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .browser
            .active_sessions
    }

    pub fn get_manual_action(&self, action_id: &str) -> Option<PendingManualAction> {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pending_manual_actions
            .get(action_id)
            .cloned()
    }

    pub fn publish(&self, event: RuntimeEvent) -> EventEnvelope {
        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let envelope = EventEnvelope {
            seq,
            ts_ms: now_ms(),
            event,
        };
        {
            let mut snap = self
                .inner
                .snapshot
                .write()
                .unwrap_or_else(|e| e.into_inner());
            snap.seq = seq;
            match &envelope.event {
                RuntimeEvent::DaemonStarted { listen, version } => {
                    snap.daemon.listen = listen.clone();
                    snap.daemon.version = version.clone();
                    snap.daemon.started_at_ms = envelope.ts_ms;
                }
                RuntimeEvent::DaemonUiReady { ui_url } => {
                    snap.daemon.ui_url = Some(ui_url.clone());
                }
                RuntimeEvent::DaemonStopping { .. } => {
                    snap.browser.state = "stopped".into();
                    snap.browser.active_sessions = 0;
                    snap.browser.interactive_active = false;
                }
                RuntimeEvent::PaperStatus {
                    paper,
                    doi,
                    state,
                    status,
                    provider,
                    path,
                    message,
                    elapsed_ms,
                } => {
                    let prev = snap.papers.get(paper).cloned();
                    snap.papers.insert(
                        paper.clone(),
                        PaperSnapshot {
                            paper: paper.clone(),
                            doi: doi
                                .clone()
                                .or_else(|| prev.as_ref().and_then(|p| p.doi.clone())),
                            state: state.clone(),
                            status: status.clone(),
                            provider: provider.clone(),
                            path: path.clone(),
                            message: message.clone(),
                            elapsed_ms: *elapsed_ms,
                            telemetry: prev.as_ref().and_then(|p| p.telemetry.clone()),
                            manual_action_id: prev
                                .as_ref()
                                .and_then(|p| p.manual_action_id.clone()),
                            lanes: prev.as_ref().map(|p| p.lanes.clone()).unwrap_or_default(),
                            lifecycle_state: prev.as_ref().and_then(|p| p.lifecycle_state.clone()),
                            job_id: prev.as_ref().and_then(|p| p.job_id.clone()),
                            original_format: prev.as_ref().and_then(|p| p.original_format.clone()),
                            pdf_origin: prev.as_ref().and_then(|p| p.pdf_origin.clone()),
                            synthesized_pdf_path: prev
                                .as_ref()
                                .and_then(|p| p.synthesized_pdf_path.clone()),
                            canonical_json_path: prev
                                .as_ref()
                                .and_then(|p| p.canonical_json_path.clone()),
                            fulltext_md_path: prev
                                .as_ref()
                                .and_then(|p| p.fulltext_md_path.clone()),
                            paperforge_ready: prev.as_ref().is_some_and(|p| p.paperforge_ready),
                            updated_seq: seq,
                        },
                    );
                }
                RuntimeEvent::TaskCompleted {
                    paper,
                    doi,
                    status,
                    telemetry,
                } => {
                    let entry = snap
                        .papers
                        .entry(paper.clone())
                        .or_insert_with(|| PaperSnapshot {
                            paper: paper.clone(),
                            doi: doi.clone(),
                            state: "done".into(),
                            ..Default::default()
                        });
                    if entry.doi.is_none() {
                        entry.doi = doi.clone();
                    }
                    entry.status = Some(status.as_str().to_string());
                    entry.elapsed_ms = Some(telemetry.latency_ms);
                    entry.telemetry = Some(telemetry.clone());
                    entry.updated_seq = seq;

                    snap.metrics.total_tasks = snap.metrics.total_tasks.saturating_add(1);
                    if status.is_success() {
                        snap.metrics.succeeded_tasks =
                            snap.metrics.succeeded_tasks.saturating_add(1);
                    }
                    if status.is_not_entitled() {
                        snap.metrics.not_entitled_tasks =
                            snap.metrics.not_entitled_tasks.saturating_add(1);
                    }
                    match telemetry.cache_tier {
                        CacheTier::ColdNetwork => {
                            snap.metrics.cold_network_tasks =
                                snap.metrics.cold_network_tasks.saturating_add(1);
                        }
                        CacheTier::WarmDaemon => {
                            snap.metrics.warm_daemon_tasks =
                                snap.metrics.warm_daemon_tasks.saturating_add(1);
                        }
                        CacheTier::WarmCache => {
                            snap.metrics.warm_cache_hits =
                                snap.metrics.warm_cache_hits.saturating_add(1);
                        }
                        CacheTier::LocalReuse => {
                            snap.metrics.local_reuses = snap.metrics.local_reuses.saturating_add(1);
                        }
                    }
                }
                RuntimeEvent::RouteDecision { paper, route, .. } => {
                    if let Some(entry) = snap.papers.get_mut(paper) {
                        if !entry.lanes.iter().any(|l| l == route) {
                            entry.lanes.push(route.clone());
                        }
                        entry.updated_seq = seq;
                    }
                }
                RuntimeEvent::HostBlocked {
                    host,
                    until_epoch_ms,
                    reason,
                } => {
                    snap.hosts.insert(
                        host.clone(),
                        HostSnapshot {
                            host: host.clone(),
                            state: "blocked".into(),
                            reason: reason.clone(),
                            until_epoch_ms: Some(*until_epoch_ms),
                            publisher: None,
                            route: None,
                            updated_seq: seq,
                        },
                    );
                }
                RuntimeEvent::HostUnblocked {
                    host,
                    until_epoch_ms,
                } => {
                    let stale = snap
                        .hosts
                        .get(host)
                        .and_then(|h| h.until_epoch_ms)
                        .is_some_and(|current| current > *until_epoch_ms);
                    if !stale {
                        snap.hosts.remove(host);
                    }
                }
                RuntimeEvent::HostCooldown {
                    host,
                    publisher,
                    route,
                    until_epoch_ms,
                    reason,
                    active,
                } => {
                    let key = match route {
                        Some(r) if !r.is_empty() => format!("{host}@{r}"),
                        _ => host.clone(),
                    };
                    if *active {
                        snap.hosts.insert(
                            key,
                            HostSnapshot {
                                host: host.clone(),
                                state: "cooldown".into(),
                                reason: reason.clone(),
                                until_epoch_ms: Some(*until_epoch_ms),
                                publisher: publisher.clone(),
                                route: route.clone(),
                                updated_seq: seq,
                            },
                        );
                    } else {
                        snap.hosts.remove(&key);
                    }
                }
                RuntimeEvent::WebVpnStatus {
                    state,
                    ticket_present,
                    session_valid,
                    message,
                } => {
                    snap.webvpn = WebVpnSnapshot {
                        state: state.clone(),
                        ticket_present: *ticket_present,
                        session_valid: *session_valid,
                        message: message.clone(),
                        updated_seq: seq,
                    };
                }
                RuntimeEvent::AuthState {
                    scope,
                    label,
                    kind,
                    state,
                    valid,
                    cookie_count,
                    base_url,
                    message,
                } => {
                    snap.auth_sessions.insert(
                        scope.clone(),
                        SessionHealthEntry {
                            scope: scope.clone(),
                            label: label.clone(),
                            kind: kind.clone(),
                            state: state.clone(),
                            valid: *valid,
                            cookie_count: *cookie_count,
                            base_url: base_url.clone(),
                            updated_at_ms: Some(envelope.ts_ms),
                            message: message.clone(),
                        },
                    );
                }
                RuntimeEvent::SessionVaultStatus { summary } => {
                    snap.session_vault = summary.clone();
                }
                RuntimeEvent::BrowserStatus {
                    state,
                    current_doi,
                    final_url,
                    message,
                } => {
                    let prev_launch_count = snap.browser.launch_count;
                    let prev_active = snap.browser.active_sessions;
                    let prev_interactive = snap.browser.interactive_active;
                    let launch_count = if state == "launching" {
                        prev_launch_count.saturating_add(1)
                    } else {
                        prev_launch_count
                    };
                    let active_sessions = match state.as_str() {
                        "ready" | "busy" | "waiting_manual" | "interactive" => prev_active.max(1),
                        "stopped" | "exited" | "idle_closed" => 0,
                        _ => prev_active,
                    };
                    let interactive_active = match state.as_str() {
                        "waiting_manual" | "interactive" => true,
                        "stopped" | "exited" | "idle_closed" | "ready" => false,
                        _ => prev_interactive,
                    };
                    snap.browser = BrowserSnapshot {
                        state: state.clone(),
                        current_doi: current_doi.clone(),
                        final_url: final_url.clone(),
                        message: message.clone(),
                        launch_count,
                        active_sessions,
                        interactive_active,
                        updated_seq: seq,
                    };
                }
                RuntimeEvent::BrowserMetrics {
                    launch_count,
                    active_sessions,
                    interactive_active,
                } => {
                    snap.browser.launch_count = *launch_count;
                    snap.browser.active_sessions = *active_sessions;
                    snap.browser.interactive_active = *interactive_active;
                    snap.browser.updated_seq = seq;
                }
                RuntimeEvent::ManualRequired {
                    action_id,
                    paper_key,
                    doi,
                    url,
                    publisher,
                    channel,
                    scope,
                    reason,
                    solvable,
                    instructions,
                    timeout_secs,
                } => {
                    snap.metrics.manual_required_count =
                        snap.metrics.manual_required_count.saturating_add(1);
                    let action = PendingManualAction {
                        action_id: action_id.clone(),
                        paper_key: paper_key.clone(),
                        doi: doi.clone(),
                        url: url.clone(),
                        publisher: publisher.clone(),
                        channel: channel.clone(),
                        scope: scope.clone(),
                        reason: reason.clone(),
                        solvable: *solvable,
                        instructions: instructions.clone(),
                        created_at_ms: envelope.ts_ms,
                        timeout_secs: *timeout_secs,
                        state: "pending".into(),
                    };
                    snap.pending_manual_actions
                        .insert(action_id.clone(), action);
                    if let Some(p) = snap.papers.get_mut(paper_key) {
                        p.manual_action_id = Some(action_id.clone());
                        p.updated_seq = seq;
                    }
                }
                RuntimeEvent::ManualStarted { action_id, .. } => {
                    if let Some(action) = snap.pending_manual_actions.get_mut(action_id) {
                        action.state = "in_progress".into();
                    }
                    snap.browser.interactive_active = true;
                }
                RuntimeEvent::ManualResolved { action_id, .. } => {
                    snap.metrics.manual_resolved_count =
                        snap.metrics.manual_resolved_count.saturating_add(1);
                    snap.pending_manual_actions.remove(action_id);
                    snap.manual_waiting_dois.remove(action_id);
                    snap.browser.interactive_active = false;
                }
                RuntimeEvent::ManualTimeout { action_id, .. } => {
                    snap.metrics.manual_timeout_count =
                        snap.metrics.manual_timeout_count.saturating_add(1);
                    snap.pending_manual_actions.remove(action_id);
                    snap.manual_waiting_dois.remove(action_id);
                    snap.browser.interactive_active = false;
                }
                RuntimeEvent::ManualDismissed { action_id, .. } => {
                    snap.pending_manual_actions.remove(action_id);
                    snap.manual_waiting_dois.remove(action_id);
                }
                RuntimeEvent::UnexpectedEvent { .. } => {
                    snap.metrics.unexpected_events_count =
                        snap.metrics.unexpected_events_count.saturating_add(1);
                }
                RuntimeEvent::PaperLifecycle {
                    paper,
                    doi,
                    state,
                    job_id,
                    detail,
                } => {
                    let entry = snap
                        .papers
                        .entry(paper.clone())
                        .or_insert_with(|| PaperSnapshot {
                            paper: paper.clone(),
                            doi: doi.clone(),
                            state: state.clone(),
                            ..Default::default()
                        });
                    if entry.doi.is_none() {
                        entry.doi = doi.clone();
                    }
                    entry.lifecycle_state = Some(state.clone());
                    if job_id.is_some() {
                        entry.job_id = job_id.clone();
                    }
                    if let Some(msg) = detail {
                        entry.message = Some(msg.clone());
                    }
                    entry.updated_seq = seq;
                }
                RuntimeEvent::JobUpdated { job } => {
                    snap.jobs.insert(job.job_id.clone(), job.clone());
                }
                RuntimeEvent::ManualGroupUpdated {
                    action_id,
                    waiting_dois,
                    ..
                } => {
                    snap.manual_waiting_dois
                        .insert(action_id.clone(), waiting_dois.clone());
                }
                RuntimeEvent::FormatAdapted {
                    paper,
                    doi,
                    original_format,
                    pdf_origin,
                    synthesized_pdf_path,
                    canonical_json_path,
                    fulltext_md_path,
                    paperforge_ready,
                } => {
                    let entry = snap
                        .papers
                        .entry(paper.clone())
                        .or_insert_with(|| PaperSnapshot {
                            paper: paper.clone(),
                            doi: doi.clone(),
                            state: "done".into(),
                            ..Default::default()
                        });
                    if entry.doi.is_none() {
                        entry.doi = doi.clone();
                    }
                    entry.original_format = Some(original_format.clone());
                    entry.pdf_origin = pdf_origin.clone();
                    entry.synthesized_pdf_path = synthesized_pdf_path.clone();
                    entry.canonical_json_path = canonical_json_path.clone();
                    entry.fulltext_md_path = fulltext_md_path.clone();
                    entry.paperforge_ready = *paperforge_ready;
                    entry.updated_seq = seq;
                }
                RuntimeEvent::LoginRequired { .. } => {}
                RuntimeEvent::DownloadProgress { .. } => {
                    // Forward to live subscribers only; do not evict lifecycle
                    // events from the bounded recent_events ring buffer.
                    drop(snap);
                    let _ = self.inner.tx.send(envelope.clone());
                    return envelope;
                }
            }
            snap.recent_events.push_back(envelope.clone());
            while snap.recent_events.len() > 200 {
                snap.recent_events.pop_front();
            }
        }
        let _ = self.inner.tx.send(envelope.clone());
        envelope
    }

    pub fn daemon_started(&self, listen: &str) {
        self.publish(RuntimeEvent::DaemonStarted {
            listen: listen.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        });
    }

    pub fn daemon_ui_ready(&self, ui_url: &str) {
        self.publish(RuntimeEvent::DaemonUiReady {
            ui_url: ui_url.to_string(),
        });
    }

    pub fn daemon_stopping(&self, reason: &str) {
        self.publish(RuntimeEvent::DaemonStopping {
            reason: reason.to_string(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paper_status(
        &self,
        paper: String,
        doi: Option<String>,
        state: &str,
        status: Option<String>,
        provider: Option<String>,
        path: Option<String>,
        message: Option<String>,
        elapsed_ms: Option<u64>,
    ) {
        self.publish(RuntimeEvent::PaperStatus {
            paper,
            doi,
            state: state.to_string(),
            status,
            provider,
            path,
            message,
            elapsed_ms,
        });
    }

    pub fn task_completed(
        &self,
        paper: &str,
        doi: Option<&str>,
        status: OutcomeStatus,
        telemetry: TaskTelemetry,
    ) {
        self.publish(RuntimeEvent::TaskCompleted {
            paper: paper.to_string(),
            doi: doi.map(ToString::to_string),
            status,
            telemetry,
        });
    }

    pub fn route_decision(&self, paper: &str, route: &str, provider: Option<&str>, reason: &str) {
        self.publish(RuntimeEvent::RouteDecision {
            paper: paper.to_string(),
            route: route.to_string(),
            provider: provider.map(ToString::to_string),
            reason: reason.to_string(),
        });
    }

    pub fn host_blocked(&self, host: &str, until_epoch_ms: u64, reason: &str) {
        self.publish(RuntimeEvent::HostBlocked {
            host: host.to_string(),
            until_epoch_ms,
            reason: reason.to_string(),
        });
    }

    pub fn host_unblocked(&self, host: &str, until_epoch_ms: u64) {
        self.publish(RuntimeEvent::HostUnblocked {
            host: host.to_string(),
            until_epoch_ms,
        });
    }

    pub fn host_cooldown(
        &self,
        host: &str,
        publisher: Option<&str>,
        route: Option<&str>,
        until_epoch_ms: u64,
        reason: &str,
        active: bool,
    ) {
        self.publish(RuntimeEvent::HostCooldown {
            host: host.to_string(),
            publisher: publisher.map(ToString::to_string),
            route: route.map(ToString::to_string),
            until_epoch_ms,
            reason: reason.to_string(),
            active,
        });
    }

    pub fn webvpn_status(
        &self,
        state: &str,
        ticket_present: bool,
        session_valid: Option<bool>,
        message: Option<&str>,
    ) {
        self.publish(RuntimeEvent::WebVpnStatus {
            state: state.to_string(),
            ticket_present,
            session_valid,
            message: message.map(ToString::to_string),
        });
    }

    pub fn auth_state(&self, entry: SessionHealthEntry) {
        self.publish(RuntimeEvent::AuthState {
            scope: entry.scope,
            label: entry.label,
            kind: entry.kind,
            state: entry.state,
            valid: entry.valid,
            cookie_count: entry.cookie_count,
            base_url: entry.base_url,
            message: entry.message,
        });
    }

    pub fn session_vault_status(&self, summary: Value) {
        self.publish(RuntimeEvent::SessionVaultStatus { summary });
    }

    pub fn browser_status(
        &self,
        state: &str,
        current_doi: Option<&str>,
        final_url: Option<&str>,
        message: Option<&str>,
    ) {
        self.publish(RuntimeEvent::BrowserStatus {
            state: state.to_string(),
            current_doi: current_doi.map(ToString::to_string),
            final_url: final_url.map(ToString::to_string),
            message: message.map(ToString::to_string),
        });
    }

    pub fn browser_metrics(
        &self,
        launch_count: u64,
        active_sessions: u32,
        interactive_active: bool,
    ) {
        self.publish(RuntimeEvent::BrowserMetrics {
            launch_count,
            active_sessions,
            interactive_active,
        });
    }

    pub fn login_required(
        &self,
        channel: &str,
        target: Option<&str>,
        doi: Option<&str>,
        message: &str,
    ) {
        self.publish(RuntimeEvent::LoginRequired {
            channel: channel.to_string(),
            target: target.map(ToString::to_string),
            doi: doi.map(ToString::to_string),
            message: message.to_string(),
        });
    }

    pub fn manual_required(&self, action: PendingManualAction) -> EventEnvelope {
        self.publish(RuntimeEvent::ManualRequired {
            action_id: action.action_id,
            paper_key: action.paper_key,
            doi: action.doi,
            url: action.url,
            publisher: action.publisher,
            channel: action.channel,
            scope: action.scope,
            reason: action.reason,
            solvable: action.solvable,
            instructions: action.instructions,
            timeout_secs: action.timeout_secs,
        })
    }

    pub fn manual_started(
        &self,
        action_id: &str,
        doi: Option<&str>,
        scope: Option<&str>,
        publisher: Option<&str>,
        url: Option<&str>,
        message: Option<&str>,
    ) {
        self.publish(RuntimeEvent::ManualStarted {
            action_id: action_id.to_string(),
            doi: doi.map(ToString::to_string),
            scope: scope.map(ToString::to_string),
            publisher: publisher.map(ToString::to_string),
            url: url.map(ToString::to_string),
            message: message.map(ToString::to_string),
        });
    }

    pub fn manual_resolved(
        &self,
        action_id: &str,
        doi: Option<&str>,
        scope: Option<&str>,
        publisher: Option<&str>,
        message: Option<&str>,
    ) {
        self.publish(RuntimeEvent::ManualResolved {
            action_id: action_id.to_string(),
            doi: doi.map(ToString::to_string),
            scope: scope.map(ToString::to_string),
            publisher: publisher.map(ToString::to_string),
            message: message.map(ToString::to_string),
        });
    }

    pub fn manual_timeout(
        &self,
        action_id: &str,
        doi: Option<&str>,
        scope: Option<&str>,
        message: Option<&str>,
    ) {
        self.publish(RuntimeEvent::ManualTimeout {
            action_id: action_id.to_string(),
            doi: doi.map(ToString::to_string),
            scope: scope.map(ToString::to_string),
            message: message.map(ToString::to_string),
        });
    }

    pub fn manual_dismissed(&self, action_id: &str, reason: &str) {
        self.publish(RuntimeEvent::ManualDismissed {
            action_id: action_id.to_string(),
            reason: reason.to_string(),
        });
    }

    pub fn unexpected_event(
        &self,
        paper: &str,
        doi: Option<&str>,
        publisher: Option<&str>,
        kind: &str,
        detail: &str,
    ) {
        self.publish(RuntimeEvent::UnexpectedEvent {
            paper: paper.to_string(),
            doi: doi.map(ToString::to_string),
            publisher: publisher.map(ToString::to_string),
            kind: kind.to_string(),
            detail: detail.to_string(),
        });
    }

    pub fn paper_lifecycle(
        &self,
        paper: &str,
        doi: Option<&str>,
        state: &str,
        job_id: Option<&str>,
        detail: Option<&str>,
    ) {
        self.publish(RuntimeEvent::PaperLifecycle {
            paper: paper.to_string(),
            doi: doi.map(ToString::to_string),
            state: state.to_string(),
            job_id: job_id.map(ToString::to_string),
            detail: detail.map(ToString::to_string),
        });
    }

    pub fn job_updated(&self, job: JobSummary) {
        self.publish(RuntimeEvent::JobUpdated { job });
    }

    pub fn manual_group_updated(
        &self,
        action_id: &str,
        scope: &str,
        publisher: Option<&str>,
        representative_url: &str,
        waiting_dois: Vec<String>,
    ) {
        self.publish(RuntimeEvent::ManualGroupUpdated {
            action_id: action_id.to_string(),
            scope: scope.to_string(),
            publisher: publisher.map(ToString::to_string),
            representative_url: representative_url.to_string(),
            waiting_dois,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn format_adapted(
        &self,
        paper: &str,
        doi: Option<&str>,
        original_format: &str,
        pdf_origin: Option<&str>,
        synthesized_pdf_path: Option<&str>,
        canonical_json_path: Option<&str>,
        fulltext_md_path: Option<&str>,
        paperforge_ready: bool,
    ) {
        self.publish(RuntimeEvent::FormatAdapted {
            paper: paper.to_string(),
            doi: doi.map(ToString::to_string),
            original_format: original_format.to_string(),
            pdf_origin: pdf_origin.map(ToString::to_string),
            synthesized_pdf_path: synthesized_pdf_path.map(ToString::to_string),
            canonical_json_path: canonical_json_path.map(ToString::to_string),
            fulltext_md_path: fulltext_md_path.map(ToString::to_string),
            paperforge_ready,
        });
    }

    pub fn download_progress(
        &self,
        paper: &str,
        doi: Option<&str>,
        provider: Option<&str>,
        bytes_done: u64,
        bytes_total: Option<u64>,
    ) {
        let pct = compute_progress_pct(bytes_done, bytes_total);
        self.publish(RuntimeEvent::DownloadProgress {
            paper: paper.to_string(),
            doi: doi.map(ToString::to_string),
            provider: provider.map(ToString::to_string),
            bytes_done,
            bytes_total,
            pct,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_tracks_state_and_broadcasts() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.daemon_started("127.0.0.1:18737");
        bus.webvpn_status("valid", true, Some(true), Some("ok"));
        bus.browser_status("launching", Some("10.1/x"), None, Some("starting"));
        bus.browser_status("ready", Some("10.1/x"), Some("https://example.org"), None);
        bus.host_blocked("example.org", 10_000, "challenge");
        bus.host_unblocked("example.org", 10_000);
        bus.paper_status(
            "doi:10.1/x".into(),
            Some("10.1/x".into()),
            "done",
            Some("FOUND_LOCAL".into()),
            Some("local".into()),
            None,
            None,
            Some(1),
        );
        bus.manual_required(PendingManualAction {
            action_id: "act-1".into(),
            paper_key: "doi:10.1/x".into(),
            doi: Some("10.1/x".into()),
            url: "https://example.org/login".into(),
            publisher: Some("elsevier".into()),
            channel: "browser".into(),
            scope: Some("publisher:elsevier".into()),
            reason: "institutional_sso".into(),
            solvable: true,
            instructions: Some("Complete SSO once".into()),
            created_at_ms: 0,
            timeout_secs: Some(180),
            state: "pending".into(),
        });
        assert!(bus.get_manual_action("act-1").is_some());
        bus.manual_resolved(
            "act-1",
            Some("10.1/x"),
            Some("publisher:elsevier"),
            Some("elsevier"),
            Some("unlocked"),
        );
        bus.unexpected_event(
            "doi:10.1/x",
            Some("10.1/x"),
            Some("springer"),
            "http_406",
            "webvpn blocked",
        );
        bus.task_completed(
            "doi:10.1/x",
            Some("10.1/x"),
            OutcomeStatus::FetchedBrowser,
            TaskTelemetry {
                latency_ms: 420,
                cache_tier: CacheTier::WarmDaemon,
                route_used: Some("browser:manual_unlock".into()),
                publisher: Some("elsevier".into()),
                browser_opens: 1,
                manual_interventions: 1,
                unexpected_events: vec!["http_406".into()],
                coalesced: false,
            },
        );
        assert!(rx.try_recv().is_ok());
        let snap = bus.snapshot();
        assert_eq!(snap.daemon.listen, "127.0.0.1:18737");
        assert_eq!(snap.webvpn.session_valid, Some(true));
        assert_eq!(snap.browser.state, "ready");
        assert_eq!(snap.browser.launch_count, 1);
        assert_eq!(snap.browser.active_sessions, 1);
        assert!(snap.hosts.is_empty());
        assert!(snap.pending_manual_actions.is_empty());
        assert_eq!(snap.metrics.manual_required_count, 1);
        assert_eq!(snap.metrics.manual_resolved_count, 1);
        assert_eq!(snap.metrics.unexpected_events_count, 1);
        assert_eq!(snap.metrics.warm_daemon_tasks, 1);
        assert_eq!(snap.papers["doi:10.1/x"].state, "done");
        assert!(snap.seq >= 11);
    }

    #[test]
    fn progress_events_serialize_expected_schema_and_pct() {
        assert_eq!(compute_progress_pct(50, Some(200)), Some(25.0));
        assert_eq!(compute_progress_pct(1, Some(3)), Some(33.3));
        assert_eq!(compute_progress_pct(500, Some(200)), Some(100.0));
        assert_eq!(compute_progress_pct(50, Some(0)), None);
        assert_eq!(compute_progress_pct(50, None), None);

        let resolving = serde_json::to_value(FetchProgressEvent::Resolving {
            paper: "doi:10.1038/x".into(),
            doi: Some("10.1038/x".into()),
        })
        .unwrap();
        assert_eq!(resolving["stage"], "resolving");
        assert_eq!(resolving["paper"], "doi:10.1038/x");
        assert_eq!(resolving["doi"], "10.1038/x");

        let downloading = serde_json::to_value(FetchProgressEvent::Downloading {
            paper: "doi:10.1038/x".into(),
            doi: Some("10.1038/x".into()),
            provider: Some("europepmc".into()),
            bytes_done: 512,
            bytes_total: Some(1024),
            pct: compute_progress_pct(512, Some(1024)),
        })
        .unwrap();
        assert_eq!(downloading["stage"], "downloading");
        assert_eq!(downloading["bytes_done"], 512);
        assert_eq!(downloading["bytes_total"], 1024);
        assert_eq!(downloading["pct"], 50.0);

        let needs_login = serde_json::to_value(FetchProgressEvent::NeedsChromeLogin {
            paper: "doi:10.1016/s0140-6736(24)00001-1".into(),
            doi: Some("10.1016/s0140-6736(24)00001-1".into()),
            url: "https://www.sciencedirect.com/science/article/pii/S0140673624000011".into(),
            action_id: Some("act-42".into()),
            publisher: Some("elsevier".into()),
            reason: Some("institutional_sso".into()),
        })
        .unwrap();
        assert_eq!(needs_login["stage"], "needs_chrome_login");
        assert_eq!(
            needs_login["url"],
            "https://www.sciencedirect.com/science/article/pii/S0140673624000011"
        );
        assert_eq!(needs_login["action_id"], "act-42");

        let done = serde_json::to_value(FetchProgressEvent::Done {
            paper: "doi:10.1038/x".into(),
            doi: Some("10.1038/x".into()),
            source_channel: "europepmc".into(),
            status: "FETCHED_OA".into(),
            zotero_key: Some("ITEM1234".into()),
            zotero_collection: Some("CERV1234".into()),
            zotero_status: Some("attached_api".into()),
            pdf_path: Some("out/10.1038_x.pdf".into()),
            elapsed_ms: 420,
        })
        .unwrap();
        assert_eq!(done["stage"], "done");
        assert_eq!(done["source_channel"], "europepmc");
        assert_eq!(done["zotero_key"], "ITEM1234");
        assert_eq!(done["zotero_collection"], "CERV1234");
        assert_eq!(done["zotero_status"], "attached_api");
        assert_eq!(done["pdf_path"], "out/10.1038_x.pdf");

        let failed = serde_json::to_value(FetchProgressEvent::Failed {
            paper: "doi:10.1000/bad".into(),
            doi: Some("10.1000/bad".into()),
            code: "NOT_ENTITLED".into(),
            message: "institution lacks subscription".into(),
            url: None,
        })
        .unwrap();
        assert_eq!(failed["stage"], "failed");
        assert_eq!(failed["code"], "NOT_ENTITLED");
        assert_eq!(failed["message"], "institution lacks subscription");
        assert!(failed.get("url").is_none());
    }

    #[test]
    fn download_progress_streams_without_polluting_recent_events() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.download_progress("doi:10.1/x", Some("10.1/x"), Some("oa"), 1024, Some(4096));
        let env = rx.try_recv().expect("live subscriber gets progress");
        let mapped = FetchProgressEvent::from_runtime_event(&env.event).unwrap();
        assert_eq!(
            mapped,
            FetchProgressEvent::Downloading {
                paper: "doi:10.1/x".into(),
                doi: Some("10.1/x".into()),
                provider: Some("oa".into()),
                bytes_done: 1024,
                bytes_total: Some(4096),
                pct: Some(25.0),
            }
        );
        assert!(bus.snapshot().recent_events.is_empty());
    }
}
