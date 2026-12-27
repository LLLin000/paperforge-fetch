//! Entitlement-aware, fail-fast parallel acquisition router.
//!
//! Lane discipline:
//! 0. Local verified artifact reuse (stat-keyed ledger cache; 0 network).
//! 1. Concurrent OA discovery (OpenAlex, Unpaywall, EuropePMC) + TDM APIs +
//!    independent institutional routes (campus direct & WebVPN dual routes),
//!    guided by the publisher policy registry (`providers::publishers`).
//! 2. NCBI PMC JATS XML fallback (with sequential HTML reader fallback only
//!    when `<body>` is missing; PMC PoW HTML never cools down the host).
//! 3. Optional authenticated browser session lane (reusing a single persistent
//!    Chromium instance via `BrowserManager`, never triggered on `NOT_ENTITLED`).
//! 4. One-shot manual unlock (interactive or HUD-deferred `PendingManualAction`)
//!    for solvable SSO/MFA/WebVPN/legal-challenge states, strictly refusing
//!    confirmed `NOT_ENTITLED`.

use crate::browser::{BrowserDocument, BrowserResolution, BrowserStatus, ManualUnlockKind};
use crate::browser_manager::{
    BrowserBackend, BrowserManager, ManualUnlockOutcome, ManualUnlockTask,
};
use crate::config::Config;
use crate::domain::*;
use crate::error::{FetchError, Result};
use crate::events::EventBus;
use crate::export::{format_paper_path, PaperNamingMetadata};
use crate::http::{
    describe_reqwest_error, extract_pdf_url_with_telemetry, host_from_url, is_pmc_pow_page,
    is_tls_handshake_eof, looks_like_caj, prewarm_hosts, redact_url,
};
use crate::institution::{InstitutionClient, InstitutionMode};
use crate::ledger::Ledger;
use crate::providers;
use crate::providers::publishers::{
    self, classify_elsevier_els_status, classify_http_failure, classify_publisher,
    extract_pmcid_from_url, is_confirmed_not_entitled_html, is_js_redirect_page,
    is_sso_or_login_prompt_html, linkinghub_to_sciencedirect, policy_for, publisher_fast_urls,
    AccessDecision, ElsevierStatusClass, PublisherId,
};
use crate::ratelimit::RateLimiters;
use crate::search::{resolve_batch_metadata, ResolvedPaperMetadata};
use crate::session_vault::SessionVault;
use crate::state_machine::{
    schedule_by_publisher, JobControlCommand, JobManager, JobSummary as StateJobSummary, LaneMask,
    PaperLifecycleState,
};
use crate::verify;
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_RACE_CANDIDATES: usize = 4;
const VERIFY_CONCURRENCY: usize = 8;
const RECENT_RESULT_TTL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckResult {
    pub paper: PaperRef,
    pub candidates: Vec<Candidate>,
    pub attempts: Vec<Attempt>,
    pub next_action: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
struct ManualOpportunity {
    url: String,
    publisher: PublisherId,
    channel: String,
    kind: ManualUnlockKind,
    reason: String,
    scope: String,
    scope_domains: Vec<String>,
}

#[derive(Debug)]
enum DownloadOutcome {
    Success {
        artifact: Artifact,
        unexpected_events: Vec<(String, String)>,
    },
    Failure {
        status: AttemptStatus,
        outcome: OutcomeStatus,
        http_status: Option<u16>,
        reason: String,
        next_action: Option<String>,
        unexpected_events: Vec<(String, String)>,
        confirmed_not_entitled: bool,
        webvpn_egress_blocked_host: Option<String>,
        manual_opportunity: Option<ManualOpportunity>,
    },
}

impl DownloadOutcome {
    fn simple_failure(
        status: AttemptStatus,
        outcome: OutcomeStatus,
        http_status: Option<u16>,
        reason: String,
        next_action: Option<String>,
    ) -> Self {
        Self::Failure {
            status,
            outcome,
            http_status,
            reason,
            next_action,
            unexpected_events: Vec::new(),
            confirmed_not_entitled: false,
            webvpn_egress_blocked_host: None,
            manual_opportunity: None,
        }
    }
}

struct TaskTracker {
    paper_key: String,
    doi: Option<String>,
    publisher: PublisherId,
    cache_tier: CacheTier,
    route_used: Option<String>,
    browser_opens: u32,
    manual_interventions: u32,
    unexpected_events: Vec<String>,
    coalesced: bool,
    confirmed_not_entitled: Option<String>,
    doi_not_found: bool,
    manual_opportunity: Option<ManualOpportunity>,
}

impl TaskTracker {
    fn new(paper: &PaperRef, options: &FetchOptions) -> Self {
        let publisher = classify_publisher(paper.doi.as_deref(), None);
        Self {
            paper_key: paper.key(),
            doi: paper.doi.clone(),
            publisher,
            cache_tier: options.cache_tier_hint,
            route_used: None,
            browser_opens: 0,
            manual_interventions: 0,
            unexpected_events: Vec::new(),
            coalesced: false,
            confirmed_not_entitled: None,
            doi_not_found: false,
            manual_opportunity: None,
        }
    }

    fn refine_publisher(&mut self, url: &str) {
        let detected = classify_publisher(self.doi.as_deref(), Some(url));
        if detected != PublisherId::Unknown
            && (self.publisher == PublisherId::Unknown || detected != PublisherId::Pmc)
        {
            self.publisher = detected;
        }
    }

    fn record_unexpected(&mut self, events: &EventBus, kind: &str, detail: &str) {
        let tag = if detail.is_empty() {
            kind.to_string()
        } else {
            format!("{kind}: {detail}")
        };
        if !self.unexpected_events.iter().any(|e| e == &tag) {
            self.unexpected_events.push(tag);
        }
        events.unexpected_event(
            &self.paper_key,
            self.doi.as_deref(),
            Some(self.publisher.as_str()),
            kind,
            detail,
        );
    }

    fn note_manual(&mut self, opportunity: ManualOpportunity) {
        if self.manual_opportunity.is_none() {
            self.manual_opportunity = Some(opportunity);
        }
    }

    fn to_telemetry(&self, latency_ms: u64) -> TaskTelemetry {
        TaskTelemetry {
            latency_ms,
            cache_tier: self.cache_tier,
            route_used: self.route_used.clone(),
            publisher: Some(self.publisher.as_str().to_string()),
            browser_opens: self.browser_opens,
            manual_interventions: self.manual_interventions,
            unexpected_events: self.unexpected_events.clone(),
            coalesced: self.coalesced,
        }
    }
}

struct InflightGuard<'a> {
    fetcher: &'a Fetcher,
    key: String,
    notify: Option<Arc<watch::Sender<bool>>>,
}

impl<'a> InflightGuard<'a> {
    fn finish(&mut self) {
        if let Some(notify) = self.notify.take() {
            self.fetcher
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
            notify.send_replace(true);
        }
    }
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

struct TempGuard {
    path: Option<PathBuf>,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

#[derive(Clone)]
pub struct Fetcher {
    config: Arc<Config>,
    client: reqwest::Client,
    cookie_jar: Arc<reqwest::cookie::Jar>,
    tdm_client: reqwest::Client,
    limiter: Arc<RateLimiters>,
    ledger: Arc<Ledger>,
    vault: Arc<SessionVault>,
    institution: Arc<InstitutionClient>,
    events: Arc<EventBus>,
    jobs: Arc<JobManager>,
    browser_manager: Arc<BrowserManager>,
    verify_sem: Arc<Semaphore>,
    cost_spent_usd: Arc<std::sync::Mutex<f64>>,
    /// Set once a Springer Nature `/xmldata/jats` call returns 401/403 while
    /// `/openaccess/jats` accepts the key, so subsequent DOIs skip the paid
    /// endpoint and avoid wasted 403 round-trips.
    springer_oa_only: Arc<std::sync::atomic::AtomicBool>,
    inflight: Arc<std::sync::Mutex<HashMap<String, Arc<watch::Sender<bool>>>>>,
    recent_results: Arc<std::sync::Mutex<HashMap<String, (PaperResult, Instant)>>>,
    manual_auto_active: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    manual_auto_notify: Arc<tokio::sync::Notify>,
    manual_auto_results: Arc<std::sync::Mutex<HashMap<String, PaperResult>>>,
    manual_auto_serial: Arc<tokio::sync::Mutex<()>>,
}

impl Fetcher {
    pub fn new(config: Config) -> Result<Self> {
        let vault = Arc::new(SessionVault::open(config.session_vault_path())?);
        let events = Arc::new(EventBus::new());
        let browser_manager = Arc::new(BrowserManager::start_with_vault(
            &config,
            events.clone(),
            vault.clone(),
        ));
        Self::build_with_components(config, events, vault, browser_manager)
    }

    /// Construct a `Fetcher` with an injected `BrowserBackend` (for
    /// deterministic mock tests without launching a real Chromium binary).
    pub fn with_browser_backend(config: Config, backend: Arc<dyn BrowserBackend>) -> Result<Self> {
        let vault = Arc::new(SessionVault::open(config.session_vault_path())?);
        let events = Arc::new(EventBus::new());
        let browser_manager = Arc::new(BrowserManager::with_backend(
            &config,
            events.clone(),
            vault.clone(),
            backend,
        ));
        Self::build_with_components(config, events, vault, browser_manager)
    }

    fn build_with_components(
        config: Config,
        events: Arc<EventBus>,
        vault: Arc<SessionVault>,
        browser_manager: Arc<BrowserManager>,
    ) -> Result<Self> {
        let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
        vault.populate_cookie_jar(&cookie_jar);
        let client = crate::http::build_client_with_jar_config(cookie_jar.clone(), &config)?;
        let tdm_client = crate::http::build_no_redirect_client_with_config(&config)?;
        let limiter = Arc::new(RateLimiters::new(
            config.max_global_concurrency,
            config.max_host_concurrency,
            config.host_min_interval,
        ));
        limiter.set_host_interval("pmc.ncbi.nlm.nih.gov", Duration::from_millis(1500));
        limiter.set_host_interval("eutils.ncbi.nlm.nih.gov", Duration::from_millis(600));
        limiter.set_host_interval("www.ebi.ac.uk", Duration::from_millis(1000));
        let ledger = Arc::new(Ledger::open(&config.ledger_path())?);
        let jobs = Arc::new(JobManager::open(&config.data_dir, Some(events.clone()))?);
        let institution = Arc::new(InstitutionClient::new_with_vault(
            &config,
            Some(events.clone()),
            vault.clone(),
        )?);
        let webvpn_host = institution.webvpn_host().to_string();
        const MAX_RESTORED_COOLDOWN_SECS: u64 = 15 * 60;
        for (host, until_epoch, reason) in ledger.active_cooldowns(now_epoch_secs())? {
            // Never restore a global cooldown on the WebVPN gateway host, or
            // for hosts that already have a valid authenticated session cookie.
            if host.eq_ignore_ascii_case(&webvpn_host) || vault.has_valid_publisher_session(&host) {
                continue;
            }
            let remaining = (until_epoch.saturating_sub(now_epoch_secs()).max(1) as u64)
                .min(MAX_RESTORED_COOLDOWN_SECS);
            limiter.block_host(&host, Duration::from_secs(remaining), &reason);
            let until_ms = (now_epoch_secs().saturating_add(remaining as i64).max(0) as u64)
                .saturating_mul(1000);
            events.host_blocked(&host, until_ms, &reason);
            let pub_id = publishers::classify_publisher_host(&host).map(PublisherId::as_str);
            events.host_cooldown(&host, pub_id, Some("direct"), until_ms, &reason, true);
        }
        if let Ok(summary_val) = serde_json::to_value(vault.summary()) {
            events.session_vault_status(summary_val);
        }
        Ok(Self {
            config: Arc::new(config),
            client,
            cookie_jar,
            tdm_client,
            limiter,
            ledger,
            vault,
            institution,
            events,
            jobs,
            browser_manager,
            verify_sem: Arc::new(Semaphore::new(VERIFY_CONCURRENCY)),
            cost_spent_usd: Arc::new(std::sync::Mutex::new(0.0)),
            springer_oa_only: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inflight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            recent_results: Arc::new(std::sync::Mutex::new(HashMap::new())),
            manual_auto_active: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            manual_auto_notify: Arc::new(tokio::sync::Notify::new()),
            manual_auto_results: Arc::new(std::sync::Mutex::new(HashMap::new())),
            manual_auto_serial: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn institution(&self) -> &InstitutionClient {
        &self.institution
    }

    pub fn events(&self) -> &Arc<EventBus> {
        &self.events
    }

    pub fn job_manager(&self) -> &Arc<JobManager> {
        &self.jobs
    }

    pub fn browser_manager(&self) -> &Arc<BrowserManager> {
        &self.browser_manager
    }

    pub fn session_vault(&self) -> &Arc<SessionVault> {
        &self.vault
    }

    /// True once this `Fetcher` has learned that `SPRINGER_API_KEY` only
    /// grants access to the free `/openaccess/jats` endpoint.
    pub fn springer_oa_only(&self) -> bool {
        self.springer_oa_only
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn sync_vault_cookies(&self) {
        self.vault.populate_cookie_jar(&self.cookie_jar);
    }

    fn persist_browser_cookies(&self, paper: &PaperRef, doc: &BrowserDocument) {
        if doc.cookies.is_empty() {
            return;
        }
        let Some(host) = url::Url::parse(&doc.final_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        else {
            return;
        };
        let publisher = classify_publisher(paper.doi.as_deref(), Some(&doc.final_url));
        let key = if publisher != PublisherId::Unknown {
            publisher.as_str().to_string()
        } else {
            crate::session_vault::canonical_publisher_key(&host)
        };
        let mut domains = vec![host.clone()];
        let parts: Vec<&str> = host.split('.').collect();
        if parts.len() >= 2 {
            let parent = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
            if !domains.contains(&parent) {
                domains.push(parent);
            }
        }
        if let Ok(summary) = self.vault.upsert_publisher_cookies(
            &key,
            publisher.display_name(),
            domains,
            doc.cookies.clone(),
            "browser_session",
            Some(true),
            Some("persisted after browser document fetch"),
        ) {
            if let Ok(val) = serde_json::to_value(summary) {
                self.events.session_vault_status(val);
            }
            self.sync_vault_cookies();
        }
    }

    /// Control a persistent batch job (`Pause` / `Resume` / `Cancel` / `RetryFailed`).
    pub fn control_job(&self, job_id: &str, cmd: JobControlCommand) -> Result<StateJobSummary> {
        let summary = self.jobs.control_job(job_id, cmd)?;
        self.events.job_updated(to_domain_job_summary(&summary));
        Ok(summary)
    }

    fn cost_spent_usd(&self) -> f64 {
        *self
            .cost_spent_usd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn add_cost_usd(&self, usd: f64) {
        if usd.is_finite() && usd > 0.0 {
            let mut spent = self
                .cost_spent_usd
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *spent += usd;
        }
    }

    fn provider_context(&self) -> ProviderContext {
        ProviderContext {
            client: self.client.clone(),
            config: self.config.clone(),
            limiter: self.limiter.clone(),
        }
    }

    /// Best-effort bounded metadata lookup used only when a downloaded PDF
    /// lacks a printed DOI and the caller supplied only a DOI (no title).
    /// Enables title-based identity verification without slowing happy paths.
    async fn lookup_title_for_verification(&self, paper: &PaperRef) -> Option<String> {
        if paper.title.is_some() || paper.doi.is_none() {
            return None;
        }
        let mut probe = paper.clone();
        if probe.input.is_none() {
            probe.input = paper.doi.clone();
        }
        let ctx = self.provider_context();
        let papers = vec![probe];
        let resolved = tokio::time::timeout(
            Duration::from_secs(3),
            resolve_batch_metadata(&papers, &ctx),
        )
        .await
        .ok()?
        .ok()?;
        let mut enriched = paper.clone();
        enrich_paper_from_metadata(&mut enriched, resolved.first()?);
        enriched.title.filter(|t| !t.trim().is_empty())
    }

    /// Resolve candidates without downloading or writing the ledger.
    pub async fn check(&self, paper: &PaperRef) -> CheckResult {
        let ctx = self.provider_context();
        let (mut candidates, mut attempts, errors) =
            resolve_all(paper, &ctx, self.config.route_timeout).await;
        dedupe_and_sort(&mut candidates);
        for candidate in &mut candidates {
            candidate.url = redact_url(&candidate.url);
        }
        for attempt in &mut attempts {
            if !attempt.url.is_empty() {
                attempt.url = redact_url(&attempt.url);
            }
        }
        let next_action = if candidates.is_empty() {
            Some("retry_later".to_string())
        } else {
            None
        };
        let message = if candidates.is_empty() {
            Some(if errors.is_empty() {
                "no OA candidate resolved".to_string()
            } else {
                errors.join("; ")
            })
        } else {
            None
        };
        CheckResult {
            paper: paper.clone(),
            candidates,
            attempts,
            next_action,
            message,
        }
    }

    pub fn clear_result_cache(&self) {
        self.recent_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub async fn shutdown(&self) {
        self.browser_manager.shutdown().await;
        // Remove empty `.tmp/` staging directory if no active files remain.
        let _ = std::fs::remove_dir(self.config.temp_dir());
    }

    pub async fn reload_auth(&self) -> Result<bool> {
        self.clear_result_cache();
        self.limiter.clear_all_cooldowns();
        let _ = self.ledger.clear_all_cooldowns();
        let _ = self.ledger.clear_all_negative();
        self.browser_manager.reset_auth().await;
        self.sync_vault_cookies();
        self.institution.reload_auth().await
    }

    /// Best-effort non-blocking DNS/TLS/HTTP2 connection pre-warming for
    /// high-frequency OA & institutional metadata hosts (saves ~150-400ms on
    /// first cold fetch in daemon mode).
    pub fn prewarm_connections(&self) {
        let mut urls = vec![
            format!(
                "{}/works?per-page=1",
                self.config.openalex_api_base.trim_end_matches('/')
            ),
            self.config.unpaywall_base.clone(),
            "https://doi.org".to_string(),
            self.config.europepmc_base.clone(),
            self.config.ncbi_eutils_base.clone(),
        ];
        if self.config.institution_enabled && self.institution.webvpn_ready() {
            urls.push(self.institution.webvpn_base().to_string());
        }
        prewarm_hosts(self.client.clone(), urls);
    }

    /// Aggregate secret-free personal session vault, campus/WebVPN, and browser
    /// lifecycle health report for CLI, daemon JSONL, and Floating HUD.
    pub async fn session_status(&self) -> SessionStatusReport {
        self.institution.session_status_report(
            self.browser_manager.active_sessions(),
            self.browser_manager.launch_count(),
        )
    }

    /// Confirm/execute a pending manual action by `action_id` (used by HUD & daemon).
    pub async fn confirm_manual_action(&self, action_id: &str) -> Result<serde_json::Value> {
        let pending = self.events.get_manual_action(action_id);
        let req = ManualUnlockRequest {
            action_id: Some(action_id.to_string()),
            doi: pending.as_ref().and_then(|a| a.doi.clone()),
            url: pending.as_ref().map(|a| a.url.clone()),
            publisher: pending.as_ref().and_then(|a| a.publisher.clone()),
            channel: pending.as_ref().map(|a| a.channel.clone()),
            scope: pending.as_ref().and_then(|a| a.scope.clone()),
            timeout_secs: pending.as_ref().and_then(|a| a.timeout_secs),
            ..Default::default()
        };
        self.trigger_manual_unlock(req).await
    }

    /// Trigger a one-shot manual unlock from CLI, Daemon JSONL, or Floating HUD.
    ///
    /// - For `channel == "webvpn"`, performs single-flight interactive WebVPN
    ///   login, reloads the vault/jar, and if a paper/DOI is present immediately
    ///   re-fetches and verifies the paper.
    /// - For publisher SSO / legal challenge, invokes `BrowserManager`'s
    ///   one-shot unlock state machine, persists captured cookies into
    ///   `SessionVault` + `InstitutionClient`, strictly verifies the downloaded
    ///   document, and returns the resulting `PaperResult` JSON.
    /// - Refuses confirmed `NOT_ENTITLED` with 0 browser launches.
    pub async fn trigger_manual_unlock(
        &self,
        req: ManualUnlockRequest,
    ) -> Result<serde_json::Value> {
        self.trigger_manual_unlock_cancellable(req, CancellationToken::new())
            .await
    }

    pub async fn trigger_manual_unlock_cancellable(
        &self,
        req: ManualUnlockRequest,
        cancel: CancellationToken,
    ) -> Result<serde_json::Value> {
        if cancel.is_cancelled() {
            crate::ui_server::close_active_prompt();
            return Err(FetchError::Provider("manual unlock cancelled".into()));
        }
        let pending_task = req
            .action_id
            .as_deref()
            .and_then(|id| self.browser_manager.pending_manual_task(id));
        let pending_meta = req
            .action_id
            .as_deref()
            .and_then(|id| self.events.get_manual_action(id));

        let channel = req
            .channel
            .clone()
            .or_else(|| pending_task.as_ref().map(|t| t.channel.clone()))
            .or_else(|| pending_meta.as_ref().map(|a| a.channel.clone()))
            .unwrap_or_else(|| "browser".to_string());

        let timeout = req
            .timeout_secs
            .map(Duration::from_secs)
            .or_else(|| pending_task.as_ref().map(|t| t.timeout))
            .unwrap_or(self.config.manual_unlock_timeout);

        // Channel 1: One-shot WebVPN login
        if channel.eq_ignore_ascii_case("webvpn") {
            let action_id = req
                .action_id
                .clone()
                .unwrap_or_else(|| format!("webvpn-{}", Uuid::new_v4().simple()));
            let scope = format!("webvpn:{}", self.institution.school_id());
            let login_url = self.institution.login_url();
            self.events.manual_started(
                &action_id,
                req.doi.as_deref(),
                Some(&scope),
                Some(self.institution.school_name()),
                Some(&login_url),
                Some("opening one-shot WebVPN login browser"),
            );
            let login_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    crate::ui_server::close_active_prompt();
                    Err(FetchError::Provider("manual unlock cancelled".into()))
                }
                res = self.institution.login_webvpn_once(timeout) => res,
            };
            match login_res {
                Ok(_path) => {
                    self.clear_result_cache();
                    self.limiter.clear_all_cooldowns();
                    let _ = self.ledger.clear_all_cooldowns();
                    let _ = self.ledger.clear_all_negative();
                    let probe = self.institution.probe().await;
                    self.events.manual_resolved(
                        &action_id,
                        req.doi.as_deref(),
                        Some(&scope),
                        Some(self.institution.school_name()),
                        Some("WebVPN session unlocked and persisted"),
                    );
                    if let Some(paper) = paper_from_manual_request(&req, pending_task.as_ref()) {
                        let opts = FetchOptions {
                            cache_tier_hint: CacheTier::WarmDaemon,
                            allow_institution: Some(true),
                            defer_manual_unlock: true,
                            ..Default::default()
                        };
                        let mut result = self
                            .fetch_paper_with_options(paper, "manual-webvpn", opts)
                            .await;
                        result.telemetry.manual_interventions =
                            result.telemetry.manual_interventions.saturating_add(1);
                        return Ok(serde_json::json!({
                            "ok": result.status.is_success(),
                            "channel": "webvpn",
                            "probe": probe,
                            "result": result,
                        }));
                    }
                    return Ok(serde_json::json!({
                        "ok": probe.session_valid || probe.ticket_present,
                        "channel": "webvpn",
                        "probe": probe,
                    }));
                }
                Err(error) => {
                    self.events.manual_timeout(
                        &action_id,
                        req.doi.as_deref(),
                        Some(&scope),
                        Some(&error.to_string()),
                    );
                    return Err(error);
                }
            }
        }

        // Guard: NEVER launch browser for confirmed NOT_ENTITLED
        let doi = req
            .doi
            .clone()
            .or_else(|| req.paper.as_ref().and_then(|p| p.doi.clone()))
            .or_else(|| pending_task.as_ref().and_then(|t| t.doi.clone()))
            .or_else(|| pending_meta.as_ref().and_then(|a| a.doi.clone()));
        if doi
            .as_deref()
            .is_some_and(|d| self.browser_manager.is_not_entitled(d))
        {
            return Err(FetchError::NotEntitled {
                publisher: req.publisher.clone().or_else(|| {
                    doi.as_deref()
                        .map(|d| classify_publisher(Some(d), None).as_str().to_string())
                }),
                reason: "confirmed NOT_ENTITLED; manual unlock is suppressed".to_string(),
            });
        }

        let started = Instant::now();
        let mut paper =
            paper_from_manual_request(&req, pending_task.as_ref()).unwrap_or_else(|| PaperRef {
                doi: doi.clone(),
                input: doi.clone().or_else(|| req.url.clone()),
                ..Default::default()
            });
        // Hydrate identity metadata (title/DOI) from the job record that enqueued
        // this manual action, so verification does not lose the expected title.
        if paper.title.is_none() || paper.doi.is_none() {
            let lookup_key = pending_meta
                .as_ref()
                .map(|a| a.paper_key.clone())
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| paper.key());
            'hydrate: for summary in self.jobs.list_summaries() {
                let Some(job) = self.jobs.get_job(&summary.job_id) else {
                    continue;
                };
                if let Some(rec) = job.papers.get(&lookup_key) {
                    if paper.title.is_none() {
                        paper.title = rec.paper.title.clone();
                    }
                    if paper.doi.is_none() {
                        paper.doi = rec.paper.doi.clone();
                    }
                    break 'hydrate;
                }
            }
        }
        let mut tracker = TaskTracker::new(
            &paper,
            &FetchOptions {
                cache_tier_hint: CacheTier::WarmDaemon,
                ..Default::default()
            },
        );
        if let Some(url) = req.url.as_deref() {
            tracker.refine_publisher(url);
        }

        let outcome = self
            .browser_manager
            .manual_unlock_from_request_cancellable(&req, cancel.clone())
            .await;
        let unlocked_scope = req
            .scope
            .clone()
            .or_else(|| pending_task.as_ref().map(|t| t.scope.clone()))
            .or_else(|| pending_meta.as_ref().and_then(|a| a.scope.clone()))
            .unwrap_or_else(|| format!("publisher:{}", tracker.publisher.as_str()));
        let succeeded = matches!(outcome, ManualUnlockOutcome::Fetched { .. });
        let result = self
            .finalize_manual_outcome(&paper, "manual-unlock", outcome, &mut tracker, started)
            .await;

        // Publisher-Grouped Unlock Cascade: when 1 unlock succeeds for `scope`,
        // immediately sync the representative unlocked paper into matching active
        // jobs (so it transitions to Ready) and drain + cascade ALL remaining
        // waiting papers in that publisher group in parallel using the freshly
        // persisted SessionVault cookies (0 extra browser opens, 0 extra manual
        // interventions)!
        if succeeded && !cancel.is_cancelled() {
            let cascaded = self
                .cascade_unlocked_scope(&unlocked_scope, &paper, &result)
                .await;
            if !cascaded.is_empty() {
                return Ok(serde_json::json!({
                    "ok": result.status.is_success(),
                    "result": result,
                    "scope": unlocked_scope,
                    "cascaded_count": cascaded.len(),
                    "cascaded_results": cascaded,
                }));
            }
        } else {
            let rep_key = paper.key();
            for job_summary in self.jobs.list_summaries() {
                if self
                    .jobs
                    .get_job(&job_summary.job_id)
                    .is_some_and(|j| j.papers.contains_key(&rep_key))
                {
                    let _ = self.sync_job_paper_result(&job_summary.job_id, &paper, &result);
                }
            }
        }
        Ok(serde_json::to_value(result)?)
    }

    async fn cascade_unlocked_scope(
        &self,
        scope: &str,
        representative_paper: &PaperRef,
        representative_result: &PaperResult,
    ) -> Vec<PaperResult> {
        let exclude_paper_key = representative_paper.key();
        let mut waiting: Vec<(String, PaperRef)> = Vec::new();
        for job_summary in self.jobs.list_summaries() {
            if let Ok(papers) = self
                .jobs
                .drain_waiting_for_scope(&job_summary.job_id, scope)
            {
                let mut touched_rep = false;
                for p in papers {
                    if p.key() == exclude_paper_key {
                        touched_rep = true;
                    } else {
                        waiting.push((job_summary.job_id.clone(), p));
                    }
                }
                if touched_rep
                    || self
                        .jobs
                        .get_job(&job_summary.job_id)
                        .is_some_and(|j| j.papers.contains_key(&exclude_paper_key))
                {
                    let _ = self.sync_job_paper_result(
                        &job_summary.job_id,
                        representative_paper,
                        representative_result,
                    );
                }
            }
        }
        if waiting.is_empty() {
            return Vec::new();
        }
        self.institution.sync_vault_into_jar();
        let concurrency = self.config.max_batch_concurrency.max(1);
        stream::iter(waiting)
            .map(|(job_id, paper)| async move {
                let opts = FetchOptions {
                    interactive_manual: false,
                    defer_manual_unlock: true,
                    cache_tier_hint: CacheTier::WarmDaemon,
                    allow_institution: None,
                    allow_browser: None,
                    ..Default::default()
                };
                let res = self
                    .fetch_paper_with_options(paper.clone(), &job_id, opts)
                    .await;
                let _ = self.sync_job_paper_result(&job_id, &paper, &res);
                res
            })
            .buffer_unordered(concurrency)
            .collect()
            .await
    }

    fn recent_result(&self, key: &str) -> Option<PaperResult> {
        let mut recent = self
            .recent_results
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((result, at)) = recent.get(key) {
            if at.elapsed() <= RECENT_RESULT_TTL {
                return Some(result.clone());
            }
            recent.remove(key);
        }
        None
    }

    fn remember_result(&self, key: &str, result: PaperResult) {
        if result.artifact.is_some() {
            return;
        }
        let mut recent = self
            .recent_results
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if recent.len() > 512 {
            recent.retain(|_, (_, at)| at.elapsed() <= RECENT_RESULT_TTL);
        }
        recent.insert(key.to_string(), (result, Instant::now()));
    }

    pub async fn fetch_paper(&self, paper: PaperRef, job_id: &str) -> PaperResult {
        self.fetch_paper_with_options(paper, job_id, FetchOptions::default())
            .await
    }

    pub async fn fetch_paper_with_options(
        &self,
        paper: PaperRef,
        job_id: &str,
        options: FetchOptions,
    ) -> PaperResult {
        if self.institution.sync_auth_if_changed() {
            self.clear_result_cache();
            self.limiter.clear_all_cooldowns();
            let _ = self.ledger.clear_all_cooldowns();
            let _ = self.ledger.clear_all_negative();
        }
        let key = paper.key();
        // Do not serve cached negative results when the caller explicitly asks
        // for interactive manual unlock!
        if !options.interactive_manual {
            if let Some(mut result) = self.recent_result(&key) {
                result.telemetry.cache_tier = CacheTier::WarmCache;
                result.telemetry.latency_ms = 0;
                result.elapsed_ms = 0;
                return result;
            }
        }
        let waiter = {
            let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(notify) = inflight.get(&key) {
                Some(notify.clone())
            } else {
                let (tx, _) = watch::channel(false);
                inflight.insert(key.clone(), Arc::new(tx));
                None
            }
        };
        if let Some(notify) = waiter {
            let mut rx = notify.subscribe();
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
            if let Some(mut result) = self.recent_result(&key) {
                result.telemetry.cache_tier = CacheTier::WarmCache;
                result.telemetry.coalesced = true;
                return result;
            }
            let mut result = Box::pin(self.fetch_paper_with_options(paper, job_id, options)).await;
            result.telemetry.coalesced = true;
            return result;
        }
        let mut guard = InflightGuard {
            fetcher: self,
            key: key.clone(),
            notify: Some(
                self.inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| {
                        let (tx, _) = watch::channel(false);
                        Arc::new(tx)
                    }),
            ),
        };
        let result = self.fetch_paper_inner(paper, job_id, options, None).await;
        self.remember_result(&key, result.clone());
        guard.finish();
        result
    }

    pub async fn fetch_many(&self, papers: Vec<PaperRef>, job_id: &str) -> Vec<PaperResult> {
        self.fetch_many_with_options(papers, job_id, FetchOptions::default())
            .await
    }

    pub async fn fetch_many_with_options(
        &self,
        papers: Vec<PaperRef>,
        job_id: &str,
        options: FetchOptions,
    ) -> Vec<PaperResult> {
        self.fetch_many_with_options_streaming(
            papers,
            job_id,
            options,
            CancellationToken::new(),
            |_| {},
        )
        .await
    }

    /// Execute a batch fetch with true per-paper streaming and external cancellation.
    ///
    /// Each completed `PaperResult` is passed to `on_result(&res)` immediately as
    /// it finishes in `buffer_unordered` (never buffered until batch end), except
    /// items deferred to batch manual unlock which are emitted once their unlock
    /// and retry/cascade finishes. Cancelling `cancel` aborts metadata prefetch,
    /// in-flight downloads, and interactive manual unlocks promptly, killing any
    /// standalone Chrome process tree and closing any active prompt window.
    pub async fn fetch_many_with_options_streaming<F>(
        &self,
        papers: Vec<PaperRef>,
        job_id: &str,
        options: FetchOptions,
        cancel: CancellationToken,
        on_result: F,
    ) -> Vec<PaperResult>
    where
        F: FnMut(&PaperResult) + Send,
    {
        self.execute_batch_job_streaming(job_id, papers, options, cancel, on_result)
            .await
    }

    /// Shared batch executor used by CLI, Daemon, HUD, and MCP:
    /// one pause/resume/cancel-aware execution path with bounded,
    /// cancellable metadata prefetch, true streaming emission, and
    /// per-paper checkpoint sync.
    async fn execute_batch_job_streaming<F>(
        &self,
        job_id: &str,
        papers: Vec<PaperRef>,
        options: FetchOptions,
        external_cancel: CancellationToken,
        mut on_result: F,
    ) -> Vec<PaperResult>
    where
        F: FnMut(&PaperResult) + Send,
    {
        if papers.is_empty() {
            return Vec::new();
        }
        let total = papers.len();
        let auto_manual = options.interactive_manual || self.config.manual_unlock_enabled;
        let mut worker_options = options.clone();
        worker_options.interactive_manual = false;
        worker_options.defer_manual_unlock = true;
        if auto_manual && self.jobs.get_job(job_id).is_none() {
            let _ = self.jobs.create_job(
                Some(job_id.to_string()),
                Some("interactive batch".to_string()),
                papers.clone(),
                None,
            );
            if let Some(sum) = self.jobs.get_summary(job_id) {
                self.events.job_updated(to_domain_job_summary(&sum));
            }
        }
        let batch_actions: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let institution_enabled = options
            .allow_institution
            .unwrap_or(self.config.institution_enabled);
        let explicit_institution =
            institution_enabled && self.institution.requested_mode() != InstitutionMode::Auto;

        // Combine external cancellation (e.g. `--cancel-stdin` / Ctrl+C) with
        // any persistent JobManager cancellation token so either cancels the
        // entire batch, standalone Chrome unlock, and active prompt window.
        let job_cancel = self.jobs.cancellation_token(job_id);
        let batch_cancel = CancellationToken::new();
        if external_cancel.is_cancelled()
            || job_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            batch_cancel.cancel();
        }
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _cancel_bridge_guard = CancelOnDrop(batch_cancel.clone());
        {
            let ext = external_cancel.clone();
            let combined = batch_cancel.clone();
            let jc = job_cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = combined.cancelled() => {}
                    _ = ext.cancelled() => {
                        combined.cancel();
                        crate::ui_server::close_active_prompt();
                    }
                    _ = async {
                        if let Some(tok) = jc {
                            tok.cancelled().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        combined.cancel();
                        crate::ui_server::close_active_prompt();
                    }
                }
            });
        }

        // Bulk metadata prefetch: bounded and cancellable so a slow metadata
        // service cannot nail the whole batch to a barrier before downloads.
        let prefetch_map: Arc<HashMap<String, ResolvedPaperMetadata>> = if total >= 2
            && !explicit_institution
            && !batch_cancel.is_cancelled()
        {
            let ctx = self.provider_context();
            let budget = self
                .config
                .route_timeout
                .min(std::time::Duration::from_secs(3));
            let resolved = tokio::select! {
                biased;
                _ = batch_cancel.cancelled() => None,
                res = tokio::time::timeout(budget, resolve_batch_metadata(&papers, &ctx)) => {
                    res.ok().and_then(Result::ok)
                }
            };
            match resolved {
                Some(items) => {
                    let mut map = HashMap::with_capacity(items.len());
                    for item in items {
                        if let Some(ref doi) = item.doi {
                            map.insert(format!("doi:{}", doi.to_ascii_lowercase()), item.clone());
                        }
                        map.insert(item.query_key.clone(), item);
                    }
                    Arc::new(map)
                }
                None => Arc::new(HashMap::new()),
            }
        } else {
            Arc::new(HashMap::new())
        };

        let concurrency = self.config.max_batch_concurrency.max(1);
        let jid = job_id.to_string();
        let mut work_stream = stream::iter(papers.into_iter().enumerate())
            .map(|(idx, mut paper)| {
                let opts = worker_options.clone();
                let cancel = batch_cancel.clone();
                let jid = jid.clone();
                let batch_actions = batch_actions.clone();
                let prefetch = prefetch_map.get(&paper.key()).cloned();
                if let Some(ref meta) = prefetch {
                    enrich_paper_from_metadata(&mut paper, meta);
                }
                async move {
                    let key = paper.key();
                    let can_run = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => false,
                        resumed = self.jobs.wait_if_paused(&jid) => resumed,
                    };
                    if !can_run || cancel.is_cancelled() {
                        let cancelled = self.cancelled_result(&jid, &paper);
                        let _ = self.sync_job_paper_result(&jid, &paper, &cancelled);
                        return (idx, cancelled, false);
                    }
                    let _ = self.jobs.transition_paper(
                        &jid,
                        &key,
                        PaperLifecycleState::ResolvingMetadata,
                        Some(LaneMask::OPENALEX),
                        None,
                        None,
                        None,
                    );
                    self.events.paper_lifecycle(
                        &key,
                        paper.doi.as_deref(),
                        "resolving_metadata",
                        Some(&jid),
                        None,
                    );
                    let fetch = self.fetch_paper_with_prefetch(paper.clone(), &jid, opts, prefetch);
                    tokio::pin!(fetch);
                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => self.cancelled_result(&jid, &paper),
                        result = &mut fetch => result,
                    };
                    let _ = self.sync_job_paper_result(&jid, &paper, &res);
                    let mut deferred = false;
                    if auto_manual && !cancel.is_cancelled() {
                        if let Some(action) =
                            res.manual_action.as_ref().filter(|action| action.solvable)
                        {
                            let action = action.clone();
                            batch_actions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(action.action_id.clone());
                            let _ = self
                                .spawn_auto_manual_unlock(
                                    action,
                                    &jid,
                                    &paper,
                                    total,
                                    cancel.clone(),
                                )
                                .await;
                            deferred = true;
                        }
                    }
                    (idx, res, deferred)
                }
            })
            .buffer_unordered(concurrency);

        let mut indexed: Vec<(usize, PaperResult)> = Vec::with_capacity(total);
        let mut deferred_indices: HashSet<usize> = HashSet::new();
        while let Some((idx, res, deferred)) = work_stream.next().await {
            if deferred {
                deferred_indices.insert(idx);
            } else if !batch_cancel.is_cancelled()
                && res.message.as_deref() != Some("job cancelled")
            {
                on_result(&res);
            }
            indexed.push((idx, res));
        }

        let action_ids: Vec<String> = batch_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        if !action_ids.is_empty() {
            self.wait_auto_manual_actions(&action_ids, &batch_cancel)
                .await;
        }
        if batch_cancel.is_cancelled() {
            crate::ui_server::close_active_prompt();
        }
        let mut auto_results = self.take_auto_manual_results(job_id);
        for (idx, result) in indexed.iter_mut() {
            if !deferred_indices.contains(idx) {
                continue;
            }
            let key = paper_ref_from_result(result).key();
            if let Some(new_result) = auto_results.remove(&key) {
                *result = new_result;
            }
            if !batch_cancel.is_cancelled() && result.message.as_deref() != Some("job cancelled") {
                on_result(result);
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        indexed.into_iter().map(|(_, r)| r).collect()
    }

    fn auto_result_key(job_id: &str, paper_key: &str) -> String {
        format!("{job_id}\u{1f}{paper_key}")
    }

    /// Start a solvable manual unlock in the background so batch workers keep
    /// running other downloads. Only when the real browser backend is present
    /// do we also open the companion prompt explaining the paper and progress.
    async fn spawn_auto_manual_unlock(
        &self,
        action: PendingManualAction,
        job_id: &str,
        paper: &PaperRef,
        total: usize,
        cancel: CancellationToken,
    ) -> bool {
        if !action.solvable || cancel.is_cancelled() {
            return false;
        }
        {
            let mut active = self.manual_auto_active.lock().await;
            if !active.insert(action.action_id.clone()) {
                return false;
            }
        }
        let fetcher = self.clone();
        let action_id = action.action_id.clone();
        let job = job_id.to_string();
        let title = paper.title.clone();
        tokio::spawn(async move {
            let serial_guard = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                guard = fetcher.manual_auto_serial.lock() => Some(guard),
            };
            if let Some(_serial) = serial_guard {
                if !cancel.is_cancelled() {
                    if fetcher.browser_manager.prompt_capable() {
                        if let Err(err) = crate::ui_server::launch_manual_assist_prompt(
                            fetcher.events.clone(),
                            action.clone(),
                            title,
                            Some(job.clone()),
                            total,
                        )
                        .await
                        {
                            tracing::warn!(
                                error = %err,
                                "failed to launch manual assist prompt window"
                            );
                        }
                    }
                    let request = ManualUnlockRequest {
                        action_id: Some(action.action_id.clone()),
                        ..Default::default()
                    };
                    if let Ok(value) = fetcher
                        .trigger_manual_unlock_cancellable(request, cancel.clone())
                        .await
                    {
                        let mut store = fetcher
                            .manual_auto_results
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let mut store_result = |result: PaperResult| {
                            let key =
                                Self::auto_result_key(&job, &paper_ref_from_result(&result).key());
                            store.insert(key, result);
                        };
                        if value.get("status").is_some() {
                            if let Ok(result) = serde_json::from_value::<PaperResult>(value.clone())
                            {
                                store_result(result);
                            }
                        } else if let Some(result) = value
                            .get("result")
                            .and_then(|v| serde_json::from_value::<PaperResult>(v.clone()).ok())
                        {
                            store_result(result);
                        }
                        if let Some(items) =
                            value.get("cascaded_results").and_then(|v| v.as_array())
                        {
                            for item in items {
                                if let Ok(result) =
                                    serde_json::from_value::<PaperResult>(item.clone())
                                {
                                    store_result(result);
                                }
                            }
                        }
                    }
                }
                crate::ui_server::close_active_prompt();
            } else {
                crate::ui_server::close_active_prompt();
            }
            fetcher.manual_auto_active.lock().await.remove(&action_id);
            fetcher.manual_auto_notify.notify_waiters();
        });
        true
    }

    async fn wait_auto_manual_actions(&self, action_ids: &[String], cancel: &CancellationToken) {
        let wanted: std::collections::HashSet<&str> =
            action_ids.iter().map(String::as_str).collect();
        let mut cancel_deadline: Option<tokio::time::Instant> = None;
        loop {
            let notified = self.manual_auto_notify.notified();
            let pending = {
                let active = self.manual_auto_active.lock().await;
                active.iter().any(|id| wanted.contains(id.as_str()))
            };
            if !pending {
                break;
            }
            if cancel.is_cancelled() {
                crate::ui_server::close_active_prompt();
                let deadline = *cancel_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(3));
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
            }
            // `notify_waiters` does not retain a permit; use a short timeout so a
            // completion racing between the check and await cannot stall the batch.
            let _ = tokio::time::timeout(std::time::Duration::from_millis(150), notified).await;
        }
    }

    fn take_auto_manual_results(&self, job_id: &str) -> HashMap<String, PaperResult> {
        let prefix = format!("{job_id}\u{1f}");
        let mut store = self
            .manual_auto_results
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys: Vec<String> = store
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        let mut out = HashMap::with_capacity(keys.len());
        for key in keys {
            if let Some(result) = store.remove(&key) {
                out.insert(key[prefix.len()..].to_string(), result);
            }
        }
        out
    }

    /// Execute a persistent, publisher-scheduled, pause/resume/cancel-capable
    /// batch job backed by `JobManager` (`state_machine.rs`) with bulk metadata
    /// prefetch and publisher-grouped one-shot unlock coalescing.
    pub async fn fetch_batch_job(
        &self,
        job_id: Option<String>,
        name: Option<String>,
        papers: Vec<PaperRef>,
        options: FetchOptions,
    ) -> Result<(StateJobSummary, Vec<PaperResult>)> {
        let scheduled = schedule_by_publisher(papers);
        let record = self
            .jobs
            .create_job(job_id, name, scheduled.clone(), None)?;
        let actual_job_id = record.job_id.clone();
        if let Some(sum) = self.jobs.get_summary(&actual_job_id) {
            self.events.job_updated(to_domain_job_summary(&sum));
        }

        let results = self
            .fetch_many_with_options_streaming(
                scheduled,
                &actual_job_id,
                options,
                CancellationToken::new(),
                |_| {},
            )
            .await;
        let summary = self
            .jobs
            .finalize_job(&actual_job_id)
            .ok()
            .or_else(|| self.jobs.get_summary(&actual_job_id))
            .unwrap_or_else(|| record.summary(crate::events::now_ms()));
        self.events.job_updated(to_domain_job_summary(&summary));
        Ok((summary, results))
    }

    pub fn sync_results_to_job(&self, job_id: &str, results: &[PaperResult]) {
        for result in results {
            let paper = paper_ref_from_result(result);
            let _ = self.sync_job_paper_result(job_id, &paper, result);
        }
        if let Some(sum) = self.jobs.get_summary(job_id) {
            self.events.job_updated(to_domain_job_summary(&sum));
        }
    }

    fn cancelled_result(&self, job_id: &str, paper: &PaperRef) -> PaperResult {
        let mut result = PaperResult::new(paper);
        result.status = OutcomeStatus::Timeout;
        result.message = Some("job cancelled".to_string());
        self.record_result(job_id, paper, &result);
        result
    }

    pub(crate) fn sync_job_paper_result(
        &self,
        job_id: &str,
        paper: &PaperRef,
        result: &PaperResult,
    ) -> Result<()> {
        let key = paper.key();
        if result.message.as_deref() == Some("job cancelled") {
            let _ = self.jobs.transition_paper(
                job_id,
                &key,
                PaperLifecycleState::Cancelled,
                None,
                Some("job cancelled".to_string()),
                None,
                None,
            );
            self.events.paper_lifecycle(
                &key,
                paper.doi.as_deref(),
                "cancelled",
                Some(job_id),
                Some("job cancelled"),
            );
        } else if result.status.is_success() {
            let artifact_path = result
                .artifact
                .as_ref()
                .map(|a| a.path.display().to_string());
            let _ = self.jobs.transition_paper_with_artifact(
                job_id,
                &key,
                PaperLifecycleState::Ready,
                None,
                None,
                None,
                None,
                artifact_path,
            );
            self.events.paper_lifecycle(
                &key,
                paper.doi.as_deref(),
                "ready",
                Some(job_id),
                result.source.map(|s| s.as_str()),
            );
        } else if result.status.is_not_entitled() {
            let _ = self.jobs.transition_paper(
                job_id,
                &key,
                PaperLifecycleState::NotEntitled,
                None,
                result.message.clone(),
                Some("not_entitled".to_string()),
                result.next_action.clone(),
            );
            self.events.paper_lifecycle(
                &key,
                paper.doi.as_deref(),
                "not_entitled",
                Some(job_id),
                result.message.as_deref(),
            );
        } else if let Some(ref action) = result.manual_action {
            if let Ok(enq) = self.jobs.register_manual_required(
                job_id,
                &key,
                action.scope.as_deref(),
                &action.channel,
                &action.reason,
                &action.url,
            ) {
                self.events.manual_group_updated(
                    &action.action_id,
                    &enq.group.scope,
                    Some(&enq.group.publisher),
                    &enq.group.representative_url,
                    enq.group.waiting_dois.clone(),
                );
            }
            self.events.paper_lifecycle(
                &key,
                paper.doi.as_deref(),
                "manual_required",
                Some(job_id),
                Some(&action.reason),
            );
        } else {
            let _ = self.jobs.transition_paper(
                job_id,
                &key,
                PaperLifecycleState::Failed,
                None,
                result.message.clone(),
                Some(result.status.as_str().to_ascii_lowercase()),
                result.next_action.clone(),
            );
            self.events.paper_lifecycle(
                &key,
                paper.doi.as_deref(),
                "failed",
                Some(job_id),
                result.message.as_deref(),
            );
        }
        if let Some(sum) = self.jobs.get_summary(job_id) {
            self.events.job_updated(to_domain_job_summary(&sum));
        }
        Ok(())
    }

    async fn fetch_paper_with_prefetch(
        &self,
        paper: PaperRef,
        job_id: &str,
        options: FetchOptions,
        prefetch: Option<ResolvedPaperMetadata>,
    ) -> PaperResult {
        if self.institution.sync_auth_if_changed() {
            self.clear_result_cache();
            self.limiter.clear_all_cooldowns();
            let _ = self.ledger.clear_all_cooldowns();
            let _ = self.ledger.clear_all_negative();
        }
        let key = paper.key();
        if !options.interactive_manual {
            if let Some(mut result) = self.recent_result(&key) {
                result.telemetry.cache_tier = CacheTier::WarmCache;
                result.telemetry.latency_ms = 0;
                result.elapsed_ms = 0;
                return result;
            }
        }
        let waiter = {
            let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(notify) = inflight.get(&key) {
                Some(notify.clone())
            } else {
                let (tx, _) = watch::channel(false);
                inflight.insert(key.clone(), Arc::new(tx));
                None
            }
        };
        if let Some(notify) = waiter {
            let mut rx = notify.subscribe();
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
            if let Some(mut result) = self.recent_result(&key) {
                result.telemetry.cache_tier = CacheTier::WarmCache;
                result.telemetry.coalesced = true;
                return result;
            }
            let mut result = Box::pin(self.fetch_paper_with_options(paper, job_id, options)).await;
            result.telemetry.coalesced = true;
            return result;
        }
        let mut guard = InflightGuard {
            fetcher: self,
            key: key.clone(),
            notify: Some(
                self.inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| {
                        let (tx, _) = watch::channel(false);
                        Arc::new(tx)
                    }),
            ),
        };
        let result = self
            .fetch_paper_inner(paper, job_id, options, prefetch)
            .await;
        self.remember_result(&key, result.clone());
        guard.finish();
        result
    }

    async fn fetch_paper_inner(
        &self,
        paper: PaperRef,
        job_id: &str,
        options: FetchOptions,
        prefetch: Option<ResolvedPaperMetadata>,
    ) -> PaperResult {
        let started = Instant::now();
        let mut result = PaperResult::new(&paper);
        let mut tracker = TaskTracker::new(&paper, &options);
        self.events.paper_status(
            paper.key(),
            paper.doi.clone(),
            "resolving",
            None,
            None,
            None,
            None,
            None,
        );

        // Lane 0: Local verified artifact wins with 0 network and 0 browser opens.
        if let Some(artifact) = self.local_artifact(&paper).await {
            tracker.cache_tier = CacheTier::LocalReuse;
            tracker.route_used = Some("local".to_string());
            result.status = OutcomeStatus::FoundLocal;
            result.source = Some(ProviderId::Local);
            result.format_info = Some(FormatAdaptationInfo {
                original_format: Some(artifact.format),
                pdf_origin: (artifact.format == Format::Pdf
                    && !artifact
                        .path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with(".rendered.pdf")))
                .then(|| "native_publisher_pdf".to_string()),
                synthesized_pdf_path: None,
                canonical_json_path: None,
                fulltext_md_path: None,
                paperforge_ready: artifact.format == Format::Pdf
                    && !artifact
                        .path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with(".rendered.pdf")),
                si_paths: Vec::new(),
            });
            result.artifact = Some(artifact);
            result.elapsed_ms = started.elapsed().as_millis() as u64;
            result.telemetry = tracker.to_telemetry(result.elapsed_ms);
            self.record_result(job_id, &paper, &result);
            return result;
        }

        let institution_enabled = options
            .allow_institution
            .unwrap_or(self.config.institution_enabled);
        let browser_enabled = options.allow_browser.unwrap_or(self.config.browser_enabled);
        let interactive_manual = !options.defer_manual_unlock
            && (options.interactive_manual || self.config.manual_unlock_enabled);

        // Lane 1: Resolve OA fast providers, TDM APIs, and institutional routes concurrently.
        let ctx = self.provider_context();
        let deadline = tokio::time::Instant::now() + self.config.automated_deadline;
        let mut errors: Vec<String> = Vec::new();
        let mut terminal: Vec<OutcomeStatus> = Vec::new();
        let mut next_action: Option<String> = None;
        let mut failure_messages: Vec<String> = Vec::new();
        let mut tried_urls: HashSet<String> = HashSet::new();
        let mut webvpn_to_direct: HashMap<String, String> = HashMap::new();
        let explicit_institution = institution_enabled
            && paper.doi.is_some()
            && self.institution.requested_mode() != InstitutionMode::Auto;
        let mut fast_has_ncbi_pmc = false;
        let mut combined_candidates: Vec<Candidate> = Vec::new();

        if explicit_institution {
            self.collect_institution_candidates(
                &paper,
                &mut combined_candidates,
                &mut webvpn_to_direct,
                &mut terminal,
                &mut next_action,
                &mut failure_messages,
                &mut tracker,
            )
            .await;
            dedupe_and_sort(&mut combined_candidates);
            if let Some(artifact) = self
                .race_candidates(
                    &paper,
                    job_id,
                    &mut result,
                    combined_candidates,
                    deadline,
                    &mut tried_urls,
                    &mut webvpn_to_direct,
                    &mut terminal,
                    &mut next_action,
                    &mut failure_messages,
                    &mut tracker,
                )
                .await
            {
                return self
                    .finish_success(job_id, &paper, result, artifact, started, &mut tracker)
                    .await;
            }
        } else {
            // Stream each provider's candidates directly into the download race:
            // a fast OpenAlex/PMC/Unpaywall hit starts downloading immediately
            // instead of waiting for slower metadata providers or prefetch barriers.
            let prefetch_has_candidates =
                prefetch.as_ref().is_some_and(|m| !m.candidates.is_empty());
            let mut initial = providers::preprints::resolve_fast_preprints(&paper);
            if self.config.publisher_direct_enabled {
                initial.extend(oa_publisher_direct_candidates(&paper));
            }
            let mut resolvers: FuturesUnordered<ResolveFuture> = FuturesUnordered::new();
            let mut resolver_count = 0usize;

            if prefetch_has_candidates {
                if let Some(meta) = prefetch.as_ref() {
                    initial.extend(meta.candidates.clone());
                }
                push_provider_resolver(
                    &mut resolvers,
                    &mut resolver_count,
                    ProviderId::Unpaywall,
                    paper.clone(),
                    ctx.clone(),
                    self.config.route_timeout,
                );
                push_provider_resolver(
                    &mut resolvers,
                    &mut resolver_count,
                    ProviderId::Elsevier,
                    paper.clone(),
                    ctx.clone(),
                    self.config.route_timeout,
                );
                // Always race NCBI efetch JATS XML: it resolves PMCID from DOI
                // itself and often succeeds when PMC PDF endpoints hit PoW.
                if paper.doi.is_some() || paper.pmid.is_some() || paper.pmcid.is_some() {
                    push_provider_resolver(
                        &mut resolvers,
                        &mut resolver_count,
                        ProviderId::NcbiPmc,
                        paper.clone(),
                        ctx.clone(),
                        self.config.route_timeout,
                    );
                }
            } else if paper.doi.is_none() && (paper.pmid.is_some() || paper.pmcid.is_some()) {
                for provider in [ProviderId::EuropePmc, ProviderId::NcbiPmc] {
                    push_provider_resolver(
                        &mut resolvers,
                        &mut resolver_count,
                        provider,
                        paper.clone(),
                        ctx.clone(),
                        self.config.route_timeout,
                    );
                }
            } else {
                let mut ids = vec![
                    ProviderId::OpenAlex,
                    ProviderId::Unpaywall,
                    ProviderId::Elsevier,
                ];
                if paper.doi.is_some() || paper.pmid.is_some() || paper.pmcid.is_some() {
                    ids.push(ProviderId::NcbiPmc);
                }
                for provider in ids {
                    push_provider_resolver(
                        &mut resolvers,
                        &mut resolver_count,
                        provider,
                        paper.clone(),
                        ctx.clone(),
                        self.config.route_timeout,
                    );
                }
            }
            if institution_enabled && paper.doi.is_some() {
                let institution = self.institution.clone();
                let inst_paper = paper.clone();
                let client = self.client.clone();
                resolvers.push(Box::pin(async move {
                    ResolveEvent::Institution(institution.candidates(&inst_paper, &client).await)
                }));
                resolver_count += 1;
            }
            if let Some(artifact) = self
                .race_candidates_streaming(
                    &paper,
                    job_id,
                    &mut result,
                    initial,
                    resolvers,
                    resolver_count,
                    deadline,
                    &mut tried_urls,
                    &mut webvpn_to_direct,
                    &mut terminal,
                    &mut next_action,
                    &mut failure_messages,
                    &mut tracker,
                    &mut errors,
                    &mut fast_has_ncbi_pmc,
                )
                .await
            {
                return self
                    .finish_success(job_id, &paper, result, artifact, started, &mut tracker)
                    .await;
            }
        }

        // Lane 2: NCBI PMC + Europe PMC JATS XML fallback (OA/auto mode only, when Lane 1 did not succeed).
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if !explicit_institution
            && !remaining.is_zero()
            && (paper.doi.is_some() || paper.pmid.is_some() || paper.pmcid.is_some())
        {
            let timeout = self.config.route_timeout.min(remaining);
            let mut lane2_outputs = Vec::new();
            if !fast_has_ncbi_pmc {
                let (ncbi_out, epmc_out) = tokio::join!(
                    run_provider(
                        ProviderId::NcbiPmc,
                        providers::ncbi_pmc::resolve(&paper, &ctx),
                        timeout,
                    ),
                    run_provider(
                        ProviderId::EuropePmc,
                        providers::europepmc::resolve(&paper, &ctx),
                        timeout,
                    ),
                );
                lane2_outputs.push(ncbi_out);
                lane2_outputs.push(epmc_out);
            } else if paper.doi.is_some() {
                lane2_outputs.push(
                    run_provider(
                        ProviderId::EuropePmc,
                        providers::europepmc::resolve(&paper, &ctx),
                        timeout,
                    )
                    .await,
                );
            }
            let (mut epmc_candidates, epmc_attempts, epmc_errors) =
                collect_provider_outputs(lane2_outputs);
            for attempt in &epmc_attempts {
                result.attempts.push(attempt.clone());
                self.record_attempt(job_id, &paper, attempt);
            }
            errors.extend(epmc_errors);
            dedupe_and_sort(&mut epmc_candidates);
            if let Some(artifact) = self
                .race_candidates(
                    &paper,
                    job_id,
                    &mut result,
                    epmc_candidates,
                    deadline,
                    &mut tried_urls,
                    &mut webvpn_to_direct,
                    &mut terminal,
                    &mut next_action,
                    &mut failure_messages,
                    &mut tracker,
                )
                .await
            {
                return self
                    .finish_success(job_id, &paper, result, artifact, started, &mut tracker)
                    .await;
            }
        }

        // Check whether a DOI with zero OA/TDM/institutional hits actually exists
        // in the DOI Handle Registry so nonexistent DOIs (e.g. 10.9999/nonexistent)
        // terminate cleanly as `NOT_FOUND` instead of `NETWORK_ERROR` / futile retries.
        let has_real_access_signal = tracker.confirmed_not_entitled.is_some()
            || terminal.iter().any(|s| {
                matches!(
                    s,
                    OutcomeStatus::NotEntitled
                        | OutcomeStatus::BlockedByHost
                        | OutcomeStatus::Challenge
                        | OutcomeStatus::VerifyRejected
                )
            });
        if !tracker.doi_not_found && !has_real_access_signal {
            if let Some(doi) = paper.doi.as_deref() {
                if matches!(
                    crate::institution::resolve_doi_target(doi, &self.client, &self.config).await,
                    crate::institution::DoiTargetResolution::NotFound
                ) {
                    tracker.doi_not_found = true;
                    tracker.manual_opportunity = None;
                    terminal.push(OutcomeStatus::NotFound);
                    failure_messages
                        .push(format!("DOI {doi} not found in doi.org handle registry"));
                    next_action = Some("verify_doi".to_string());
                }
            }
        }

        // Guard: if genuine institutional non-entitlement or nonexistent DOI is
        // already confirmed, NEVER invoke browser lane or one-shot manual unlock!
        let confirmed_not_entitled = tracker.confirmed_not_entitled.is_some()
            || paper
                .doi
                .as_deref()
                .is_some_and(|d| self.browser_manager.is_not_entitled(d));

        // Lane 3: Authenticated persistent browser session lane (opt-in, never on NOT_ENTITLED / NOT_FOUND).
        if browser_enabled && !confirmed_not_entitled && !tracker.doi_not_found {
            if deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero()
            {
                terminal.push(OutcomeStatus::Timeout);
                failure_messages
                    .push("automated deadline exceeded before browser lane".to_string());
                tracker.record_unexpected(
                    &self.events,
                    "automated_deadline_exceeded",
                    "deadline reached before browser resolution",
                );
            } else if let Some(doi) = paper.doi.as_deref() {
                self.events.route_decision(
                    &paper.key(),
                    "browser_session",
                    Some("browser"),
                    "attempting authenticated persistent browser session",
                );
                let launches_before = self.browser_manager.launch_count();
                // Queue wait and browser execution both count against the same
                // absolute automated deadline.
                let resolution = match tokio::time::timeout_at(
                    deadline,
                    self.browser_manager.resolve_until(doi, deadline),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => {
                        terminal.push(OutcomeStatus::Timeout);
                        failure_messages
                            .push("automated deadline exceeded during browser resolve".to_string());
                        tracker.record_unexpected(
                            &self.events,
                            "automated_deadline_exceeded",
                            "browser resolve hit absolute deadline",
                        );
                        Ok(BrowserResolution {
                            status: BrowserStatus::Error,
                            final_url: None,
                            pdf_url: None,
                            title: None,
                            message: Some("automated deadline exceeded".to_string()),
                            html_available: false,
                        })
                    }
                };
                let launches_delta = self
                    .browser_manager
                    .launch_count()
                    .saturating_sub(launches_before) as u32;
                tracker.browser_opens = tracker.browser_opens.saturating_add(launches_delta);

                match resolution {
                    Ok(res) => {
                        if let Some(ref url) = res.final_url {
                            tracker.refine_publisher(url);
                        }
                        let attempt_status = match res.status {
                            BrowserStatus::Challenge => AttemptStatus::Blocked,
                            BrowserStatus::NotEntitled => AttemptStatus::Rejected,
                            BrowserStatus::Error => AttemptStatus::NetworkError,
                            _ => AttemptStatus::Skipped,
                        };
                        let attempt = Attempt {
                            provider: ProviderId::Browser,
                            url: redact_url(res.final_url.as_deref().unwrap_or("")),
                            status: attempt_status,
                            http_status: None,
                            elapsed_ms: 0,
                            bytes: 0,
                            reason: res.message.clone().unwrap_or_default(),
                        };
                        result.attempts.push(attempt.clone());
                        self.record_attempt(job_id, &paper, &attempt);

                        match res.status {
                            BrowserStatus::CandidateFound => {
                                let target_url = res.pdf_url.clone().or_else(|| {
                                    res.html_available.then(|| res.final_url.clone()).flatten()
                                });
                                if let Some(target_url) = target_url {
                                    match tokio::time::timeout_at(
                                        deadline,
                                        self.browser_manager
                                            .fetch_document_with_opens_until(&target_url, deadline),
                                    )
                                    .await
                                    {
                                        Err(_) => {
                                            terminal.push(OutcomeStatus::Timeout);
                                            failure_messages.push(
                                                "automated deadline exceeded during browser document fetch"
                                                    .to_string(),
                                            );
                                            tracker.record_unexpected(
                                                &self.events,
                                                "automated_deadline_exceeded",
                                                "browser document fetch hit absolute deadline",
                                            );
                                        }
                                        Ok(Ok((doc, opens))) => {
                                            tracker.browser_opens =
                                                tracker.browser_opens.saturating_add(opens);
                                            self.institution.sync_vault_into_jar();
                                            let outcome = self
                                                .verify_and_save_browser_document(
                                                    &paper,
                                                    doc,
                                                    ProviderId::Browser,
                                                )
                                                .await;
                                            match outcome {
                                                DownloadOutcome::Success { artifact, .. } => {
                                                    tracker.route_used =
                                                        Some("browser:session".to_string());
                                                    return self
                                                        .finish_success(
                                                            job_id,
                                                            &paper,
                                                            result,
                                                            artifact,
                                                            started,
                                                            &mut tracker,
                                                        )
                                                        .await;
                                                }
                                                DownloadOutcome::Failure {
                                                    status,
                                                    outcome,
                                                    reason,
                                                    ..
                                                } => {
                                                    let a = Attempt {
                                                        provider: ProviderId::Browser,
                                                        url: redact_url(&target_url),
                                                        status,
                                                        http_status: Some(200),
                                                        elapsed_ms: 0,
                                                        bytes: 0,
                                                        reason: reason.clone(),
                                                    };
                                                    result.attempts.push(a.clone());
                                                    self.record_attempt(job_id, &paper, &a);
                                                    terminal.push(outcome);
                                                    failure_messages.push(reason);
                                                }
                                            }
                                        }
                                        Ok(Err(error)) => {
                                            let msg = error.to_string();
                                            tracker.record_unexpected(
                                                &self.events,
                                                "browser_fetch_error",
                                                &msg,
                                            );
                                            failure_messages.push(format!("browser fetch: {msg}"));
                                        }
                                    }
                                }
                            }
                            BrowserStatus::NotEntitled => {
                                let msg = res.message.unwrap_or_else(|| {
                                    "browser confirmed institution lacks subscription".to_string()
                                });
                                self.browser_manager.mark_not_entitled(doi);
                                tracker.confirmed_not_entitled = Some(msg.clone());
                                tracker.manual_opportunity = None;
                                terminal.push(OutcomeStatus::NotEntitled);
                                failure_messages.push(msg);
                                next_action = Some("request_author".to_string());
                            }
                            BrowserStatus::NeedsLogin => {
                                let target_url = res
                                    .final_url
                                    .clone()
                                    .unwrap_or_else(|| format!("https://doi.org/{doi}"));
                                let target_url =
                                    linkinghub_to_sciencedirect(&target_url).unwrap_or(target_url);
                                let msg = res.message.clone().unwrap_or_else(|| {
                                    "browser session requires institutional login".to_string()
                                });
                                tracker.note_manual(build_manual_opportunity(
                                    &target_url,
                                    tracker.publisher,
                                    "publisher_sso",
                                    ManualUnlockKind::PublisherSso,
                                    &msg,
                                ));
                                terminal.push(OutcomeStatus::NeedsLogin);
                                failure_messages.push(msg);
                                if next_action.is_none() {
                                    next_action = Some("login".to_string());
                                }
                            }
                            BrowserStatus::Challenge => {
                                let target_url = res
                                    .final_url
                                    .clone()
                                    .unwrap_or_else(|| format!("https://doi.org/{doi}"));
                                let msg = res
                                    .message
                                    .clone()
                                    .unwrap_or_else(|| "browser verification challenge requires one-time human action".to_string());
                                tracker.record_unexpected(&self.events, "browser_challenge", &msg);
                                tracker.note_manual(build_manual_opportunity(
                                    &target_url,
                                    tracker.publisher,
                                    "challenge",
                                    ManualUnlockKind::Challenge,
                                    &msg,
                                ));
                                terminal.push(OutcomeStatus::Challenge);
                                failure_messages.push(msg);
                                if next_action.is_none() {
                                    next_action = Some("login".to_string());
                                }
                            }
                            BrowserStatus::Unsupported => {
                                if let Some(message) = res.message {
                                    failure_messages.push(message);
                                }
                                terminal.push(OutcomeStatus::NoOaVersion);
                            }
                            BrowserStatus::Error => {
                                if let Some(message) = res.message {
                                    tracker.record_unexpected(
                                        &self.events,
                                        "browser_error",
                                        &message,
                                    );
                                    failure_messages.push(format!("browser: {message}"));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        tracker.record_unexpected(&self.events, "browser_error", &msg);
                        failure_messages.push(format!("browser: {msg}"));
                    }
                }
            }
        }

        // Lane 4: One-Shot Manual Unlock (ONLY for solvable conditions; NEVER for confirmed NOT_ENTITLED or NOT_FOUND).
        let still_not_entitled = tracker.confirmed_not_entitled.is_some()
            || paper
                .doi
                .as_deref()
                .is_some_and(|d| self.browser_manager.is_not_entitled(d));

        if !still_not_entitled && !tracker.doi_not_found {
            if let Some(opp) = tracker
                .manual_opportunity
                .clone()
                .filter(|opp| self.manual_opportunity_is_solvable(opp))
            {
                let manual_timeout = options
                    .manual_timeout_secs
                    .map(Duration::from_secs)
                    .unwrap_or(self.config.manual_unlock_timeout);

                if interactive_manual {
                    // One-shot WebVPN login integrated directly into fetch!
                    if opp.kind == ManualUnlockKind::WebVpnLogin && institution_enabled {
                        tracker.manual_interventions =
                            tracker.manual_interventions.saturating_add(1);
                        self.events.route_decision(
                            &paper.key(),
                            "manual_webvpn_login",
                            Some("institution_webvpn"),
                            "invoking one-shot WebVPN login",
                        );
                        match self.institution.login_webvpn_once(manual_timeout).await {
                            Ok(_) => {
                                let mut retry_candidates = Vec::new();
                                let mut retry_map = HashMap::new();
                                self.collect_institution_candidates(
                                    &paper,
                                    &mut retry_candidates,
                                    &mut retry_map,
                                    &mut terminal,
                                    &mut next_action,
                                    &mut failure_messages,
                                    &mut tracker,
                                )
                                .await;
                                let retry_deadline =
                                    tokio::time::Instant::now() + self.config.automated_deadline;
                                let mut retry_tried = HashSet::new();
                                if let Some(artifact) = self
                                    .race_candidates(
                                        &paper,
                                        job_id,
                                        &mut result,
                                        retry_candidates,
                                        retry_deadline,
                                        &mut retry_tried,
                                        &mut retry_map,
                                        &mut terminal,
                                        &mut next_action,
                                        &mut failure_messages,
                                        &mut tracker,
                                    )
                                    .await
                                {
                                    return self
                                        .finish_success(
                                            job_id,
                                            &paper,
                                            result,
                                            artifact,
                                            started,
                                            &mut tracker,
                                        )
                                        .await;
                                }
                            }
                            Err(error) => {
                                terminal.push(OutcomeStatus::ManualTimeout);
                                failure_messages
                                    .push(format!("WebVPN one-shot login failed: {error}"));
                                next_action = Some("login".to_string());
                            }
                        }
                    } else {
                        // One-shot Publisher SSO / Legal Challenge unlock in single persistent browser
                        self.events.route_decision(
                            &paper.key(),
                            "manual_unlock",
                            Some("browser"),
                            &opp.reason,
                        );
                        let task = ManualUnlockTask {
                            action_id: None,
                            paper_key: paper.key(),
                            doi: paper.doi.clone(),
                            url: opp.url.clone(),
                            publisher: Some(opp.publisher.as_str().to_string()),
                            channel: opp.channel.clone(),
                            scope: opp.scope.clone(),
                            scope_domains: opp.scope_domains.clone(),
                            kind: opp.kind,
                            reason: opp.reason.clone(),
                            timeout: manual_timeout,
                        };
                        let outcome = self.browser_manager.manual_unlock_and_fetch(task).await;
                        return self
                            .finalize_manual_outcome_into(
                                &paper,
                                job_id,
                                result,
                                outcome,
                                &mut tracker,
                                started,
                            )
                            .await;
                    }
                } else {
                    // Non-interactive / HUD mode: NEVER pop a browser uninvited;
                    // register a single deduplicated PendingManualAction card!
                    let task = ManualUnlockTask {
                        action_id: None,
                        paper_key: paper.key(),
                        doi: paper.doi.clone(),
                        url: opp.url.clone(),
                        publisher: Some(opp.publisher.as_str().to_string()),
                        channel: opp.channel.clone(),
                        scope: opp.scope.clone(),
                        scope_domains: opp.scope_domains.clone(),
                        kind: opp.kind,
                        reason: opp.reason.clone(),
                        timeout: manual_timeout,
                    };
                    let pending = self.browser_manager.register_pending_manual(task);
                    result.manual_action = Some(pending);
                }
            }
        }

        let status =
            choose_terminal_status(&terminal, &result.attempts, &paper, still_not_entitled);
        result.status = status;
        if status.is_not_entitled() || status == OutcomeStatus::NotFound {
            result.manual_action = None;
        }
        result.next_action =
            next_action.or_else(|| default_next_action(status, &paper).map(str::to_string));
        result.message = Some(if failure_messages.is_empty() {
            if errors.is_empty() {
                "no lawful open-access candidate found".to_string()
            } else {
                errors.join("; ")
            }
        } else if errors.is_empty() {
            failure_messages.join("; ")
        } else {
            format!(
                "{}; providers: {}",
                failure_messages.join("; "),
                errors.join("; ")
            )
        });
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        result.telemetry = tracker.to_telemetry(result.elapsed_ms);
        self.ensure_manual_action_for_failure(&paper, &mut result);
        populate_failure_diagnostics(&mut result);
        self.record_result(job_id, &paper, &result);
        result
    }

    fn manual_opportunity_is_solvable(&self, opp: &ManualOpportunity) -> bool {
        if opp.kind == ManualUnlockKind::WebVpnLogin {
            return self.config.institution_enabled;
        }
        // A REST/API endpoint (Europe PMC fullTextXML, NCBI eutils, OpenAlex,
        // Unpaywall, Crossref, ...) is not a human-interactive page. Opening
        // it in a visible browser cannot solve a host cooldown and would hold
        // the manual queue for the full timeout.
        let lower = opp.url.to_ascii_lowercase();
        let host = host_from_url(&opp.url)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let non_interactive = lower.contains("/webservices/rest/")
            || lower.contains("/eutils/")
            || lower.contains("/api/")
            || host.ends_with("ebi.ac.uk")
            || host == "eutils.ncbi.nlm.nih.gov"
            || host.contains("openalex.org")
            || host.contains("unpaywall.org")
            || host.contains("crossref.org")
            || host.contains("semanticscholar.org")
            || host.starts_with("api.")
            || host.starts_with("www.ebi.");
        if non_interactive {
            return false;
        }
        crate::providers::publishers::policy_for(opp.publisher).supports_one_shot_browser_unlock
    }

    fn ensure_manual_action_for_failure(&self, paper: &PaperRef, result: &mut PaperResult) {
        if result.status.is_success()
            || result.status.is_not_entitled()
            || matches!(
                result.status,
                OutcomeStatus::RateLimited | OutcomeStatus::NotFound | OutcomeStatus::Unsupported
            )
            || result.manual_action.is_some()
        {
            return;
        }
        let msg = result.message.as_deref().unwrap_or("").to_ascii_lowercase();
        if msg.contains("host_blocked")
            || msg.contains("cooldown")
            || is_rate_limit_cooldown_reason(&msg)
        {
            return;
        }
        let publisher = classify_publisher(paper.doi.as_deref(), None);
        if !failure_is_solvable_manual(result.status, publisher) {
            return;
        }
        let Some(open_url) = paper
            .doi
            .as_deref()
            .map(|d| format!("https://doi.org/{d}"))
            .or_else(|| {
                paper
                    .input
                    .as_deref()
                    .filter(|v| v.starts_with("http://") || v.starts_with("https://"))
                    .map(str::to_string)
            })
            .or_else(|| {
                paper
                    .pmcid
                    .as_deref()
                    .map(|p| format!("https://pmc.ncbi.nlm.nih.gov/articles/{p}/"))
            })
        else {
            // Never fabricate a bogus manual_action (such as scholar.google.com)
            // when there is no concrete paper/publisher URL to unlock.
            return;
        };
        let kind = if msg.contains("proof-of-work")
            || msg.contains("challenge")
            || msg.contains("captcha")
        {
            ManualUnlockKind::Challenge
        } else {
            ManualUnlockKind::PublisherSso
        };
        let host = host_from_url(&open_url);
        let scope = format!("publisher:{}", publisher.as_str());
        let task = ManualUnlockTask {
            action_id: None,
            paper_key: paper.key(),
            doi: paper.doi.clone(),
            url: open_url,
            publisher: Some(publisher.as_str().to_string()),
            channel: "browser".to_string(),
            scope,
            scope_domains: host.into_iter().collect(),
            kind,
            reason: result
                .message
                .clone()
                .unwrap_or_else(|| "manual acquisition required".to_string()),
            timeout: self.config.manual_unlock_timeout,
        };
        result.manual_action = Some(self.browser_manager.register_pending_manual(task));
    }

    async fn finalize_manual_outcome(
        &self,
        paper: &PaperRef,
        job_id: &str,
        outcome: ManualUnlockOutcome,
        tracker: &mut TaskTracker,
        started: Instant,
    ) -> PaperResult {
        let result = PaperResult::new(paper);
        self.finalize_manual_outcome_into(paper, job_id, result, outcome, tracker, started)
            .await
    }

    async fn finalize_manual_outcome_into(
        &self,
        paper: &PaperRef,
        job_id: &str,
        mut result: PaperResult,
        outcome: ManualUnlockOutcome,
        tracker: &mut TaskTracker,
        started: Instant,
    ) -> PaperResult {
        match outcome {
            ManualUnlockOutcome::Fetched {
                document,
                browser_opens,
                manual_interventions,
                reused_session,
                ..
            } => {
                tracker.browser_opens = tracker.browser_opens.saturating_add(browser_opens);
                tracker.manual_interventions = tracker
                    .manual_interventions
                    .saturating_add(manual_interventions);
                self.institution.sync_vault_into_jar();
                if let Some(host) = host_from_url(&document.final_url) {
                    if self.limiter.unblock_host(&host) {
                        let _ = self.ledger.clear_cooldown(&host);
                        self.events.host_cooldown(
                            &host,
                            Some(tracker.publisher.as_str()),
                            Some("direct"),
                            0,
                            "unlocked via one-shot manual action",
                            false,
                        );
                    }
                }
                self.clear_result_cache();
                let _ = self.ledger.clear_negative_for_paper(&paper.key());

                let final_url = document.final_url.clone();
                let verified = self
                    .verify_and_save_browser_document(paper, document, ProviderId::Browser)
                    .await;
                match verified {
                    DownloadOutcome::Success { artifact, .. } => {
                        let attempt = Attempt {
                            provider: ProviderId::Browser,
                            url: redact_url(&final_url),
                            status: AttemptStatus::Success,
                            http_status: Some(200),
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            bytes: artifact.bytes,
                            reason: if reused_session {
                                "verified via reused browser session".to_string()
                            } else {
                                "verified via one-shot manual unlock".to_string()
                            },
                        };
                        result.attempts.push(attempt.clone());
                        self.record_attempt(job_id, paper, &attempt);
                        tracker.route_used = Some(
                            if reused_session {
                                "browser:session_reuse"
                            } else {
                                "browser:manual_unlock"
                            }
                            .to_string(),
                        );
                        self.finish_success(job_id, paper, result, artifact, started, tracker)
                            .await
                    }
                    DownloadOutcome::Failure {
                        status,
                        outcome,
                        reason,
                        ..
                    } => {
                        let attempt = Attempt {
                            provider: ProviderId::Browser,
                            url: redact_url(&final_url),
                            status,
                            http_status: Some(200),
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            bytes: 0,
                            reason: reason.clone(),
                        };
                        result.attempts.push(attempt.clone());
                        self.record_attempt(job_id, paper, &attempt);
                        result.status = outcome;
                        result.message = Some(reason);
                        result.next_action =
                            default_next_action(outcome, paper).map(str::to_string);
                        result.elapsed_ms = started.elapsed().as_millis() as u64;
                        result.telemetry = tracker.to_telemetry(result.elapsed_ms);
                        self.ensure_manual_action_for_failure(paper, &mut result);
                        populate_failure_diagnostics(&mut result);
                        self.record_result(job_id, paper, &result);
                        result
                    }
                }
            }
            ManualUnlockOutcome::NotEntitled {
                reason,
                browser_opens,
            } => {
                tracker.browser_opens = tracker.browser_opens.saturating_add(browser_opens);
                if let Some(doi) = paper.doi.as_deref() {
                    self.browser_manager.mark_not_entitled(doi);
                }
                result.status = OutcomeStatus::NotEntitled;
                result.manual_action = None;
                result.next_action = Some("request_author".to_string());
                result.message = Some(reason);
                result.elapsed_ms = started.elapsed().as_millis() as u64;
                result.telemetry = tracker.to_telemetry(result.elapsed_ms);
                populate_failure_diagnostics(&mut result);
                self.record_result(job_id, paper, &result);
                result
            }
            ManualUnlockOutcome::TimedOut {
                reason,
                browser_opens,
                manual_interventions,
                ..
            } => {
                tracker.browser_opens = tracker.browser_opens.saturating_add(browser_opens);
                tracker.manual_interventions = tracker
                    .manual_interventions
                    .saturating_add(manual_interventions);
                result.status = OutcomeStatus::ManualTimeout;
                result.next_action = Some("login".to_string());
                result.message = Some(reason);
                result.elapsed_ms = started.elapsed().as_millis() as u64;
                result.telemetry = tracker.to_telemetry(result.elapsed_ms);
                self.ensure_manual_action_for_failure(paper, &mut result);
                populate_failure_diagnostics(&mut result);
                self.record_result(job_id, paper, &result);
                result
            }
            ManualUnlockOutcome::Failed {
                reason,
                browser_opens,
                ..
            } => {
                tracker.browser_opens = tracker.browser_opens.saturating_add(browser_opens);
                let host_blocked = reason.to_ascii_lowercase().contains("host_blocked");
                if host_blocked {
                    result.status = OutcomeStatus::BlockedByHost;
                    result.next_action = Some("manual_open".to_string());
                    result.manual_action = None;
                } else {
                    result.status = OutcomeStatus::NeedsLogin;
                    result.next_action = Some("login".to_string());
                }
                result.message = Some(reason);
                result.elapsed_ms = started.elapsed().as_millis() as u64;
                result.telemetry = tracker.to_telemetry(result.elapsed_ms);
                if !host_blocked {
                    self.ensure_manual_action_for_failure(paper, &mut result);
                }
                populate_failure_diagnostics(&mut result);
                self.record_result(job_id, paper, &result);
                result
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn collect_institution_candidates(
        &self,
        paper: &PaperRef,
        combined_candidates: &mut Vec<Candidate>,
        webvpn_to_direct: &mut HashMap<String, String>,
        terminal: &mut Vec<OutcomeStatus>,
        next_action: &mut Option<String>,
        failure_messages: &mut Vec<String>,
        tracker: &mut TaskTracker,
    ) {
        let res = self.institution.candidates(paper, &self.client).await;
        self.apply_institution_result(
            paper,
            res,
            combined_candidates,
            webvpn_to_direct,
            terminal,
            next_action,
            failure_messages,
            tracker,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_institution_result(
        &self,
        paper: &PaperRef,
        inst_res: Result<Vec<Candidate>>,
        combined_candidates: &mut Vec<Candidate>,
        webvpn_to_direct: &mut HashMap<String, String>,
        terminal: &mut Vec<OutcomeStatus>,
        next_action: &mut Option<String>,
        failure_messages: &mut Vec<String>,
        tracker: &mut TaskTracker,
    ) {
        match inst_res {
            Ok(mut candidates) => {
                // Enrich candidates with publisher policy fast paths (Elsevier
                // LinkingHub -> ScienceDirect, Nature/Springer, SAGE, RSNA, JOSPT, MDPI).
                if let Some(doi) = paper.doi.as_deref() {
                    let landing_url = candidates
                        .iter()
                        .find(|c| c.provider == ProviderId::Institution)
                        .map(|c| c.url.clone());
                    if let Some(ref url) = landing_url {
                        tracker.refine_publisher(url);
                    }
                    let pub_id = tracker.publisher;
                    let policy = policy_for(pub_id);
                    let include_direct = matches!(
                        self.institution.requested_mode(),
                        InstitutionMode::Auto | InstitutionMode::Direct
                    );
                    let include_webvpn = matches!(
                        self.institution.requested_mode(),
                        InstitutionMode::Auto | InstitutionMode::WebVpn
                    ) && self.institution.webvpn_ready();

                    let extras = publisher_fast_urls(pub_id, doi, landing_url.as_deref());
                    for (url, format, priority) in extras {
                        let url_host = host_from_url(&url).unwrap_or_default();
                        if include_direct {
                            candidates.push(Candidate {
                                provider: ProviderId::Institution,
                                url: url.clone(),
                                version: Some(Version::Published),
                                format,
                                priority,
                                route_cost: RouteCost::RequiresAuth,
                            });
                        }
                        if include_webvpn
                            && !self.institution.is_publisher_webvpn_blocked(&url_host)
                        {
                            if let Ok(wrapped) = self.institution.rewrite_url(&url) {
                                webvpn_to_direct.insert(wrapped.clone(), url.clone());
                                candidates.push(Candidate {
                                    provider: ProviderId::InstitutionWebVpn,
                                    url: wrapped,
                                    version: Some(Version::Published),
                                    format,
                                    priority: if policy.prefer_direct_over_webvpn {
                                        priority.saturating_add(4)
                                    } else {
                                        priority.saturating_add(1)
                                    },
                                    route_cost: RouteCost::RequiresAuth,
                                });
                            }
                        }
                    }

                    // Also record direct fallback URLs for every WebVPN candidate emitted
                    // by InstitutionClient so a WebVPN 406 can immediately fall back to
                    // campus direct even when only WebVPN was originally attempted.
                    let direct_urls: Vec<String> = candidates
                        .iter()
                        .filter(|c| c.provider == ProviderId::Institution)
                        .map(|c| c.url.clone())
                        .collect();
                    for cand in &candidates {
                        if cand.provider == ProviderId::InstitutionWebVpn
                            && !webvpn_to_direct.contains_key(&cand.url)
                        {
                            if let Some(matching_direct) = direct_urls.iter().find(|d| {
                                self.institution.rewrite_url(d).is_ok_and(|w| w == cand.url)
                            }) {
                                webvpn_to_direct.insert(cand.url.clone(), matching_direct.clone());
                            } else {
                                webvpn_to_direct.insert(
                                    cand.url.clone(),
                                    landing_url
                                        .clone()
                                        .unwrap_or_else(|| format!("https://doi.org/{doi}")),
                                );
                            }
                        }
                    }

                    // Apply publisher preference for direct over WebVPN (e.g., Springer)
                    if policy.prefer_direct_over_webvpn {
                        for cand in &mut candidates {
                            if cand.provider == ProviderId::InstitutionWebVpn {
                                cand.priority = cand.priority.saturating_add(5);
                            }
                        }
                    }
                }

                if self.emit_institution_route_decisions(paper, &mut candidates) {
                    terminal.push(OutcomeStatus::NeedsLogin);
                    if next_action.is_none() {
                        *next_action = Some("login".to_string());
                    }
                    tracker.note_manual(ManualOpportunity {
                        url: self.institution.login_url(),
                        publisher: tracker.publisher,
                        channel: "webvpn".to_string(),
                        kind: ManualUnlockKind::WebVpnLogin,
                        reason: "WebVPN session expired or missing; complete one-shot login"
                            .to_string(),
                        scope: format!("webvpn:{}", self.institution.school_id()),
                        scope_domains: vec![self.institution.webvpn_host().to_string()],
                    });
                }
                combined_candidates.extend(candidates);
            }
            Err(FetchError::NotFound(msg)) => {
                tracker.doi_not_found = true;
                tracker.manual_opportunity = None;
                terminal.push(OutcomeStatus::NotFound);
                failure_messages.push(msg);
                *next_action = Some("verify_doi".to_string());
            }
            Err(FetchError::AuthExpired(msg)) => {
                failure_messages.push(format!("auth_expired: {msg}"));
                terminal.push(OutcomeStatus::NeedsLogin);
                if next_action.is_none() {
                    *next_action = Some("login".to_string());
                }
                tracker.note_manual(ManualOpportunity {
                    url: self.institution.login_url(),
                    publisher: tracker.publisher,
                    channel: "webvpn".to_string(),
                    kind: ManualUnlockKind::WebVpnLogin,
                    reason: format!("auth_expired: {msg}"),
                    scope: format!("webvpn:{}", self.institution.school_id()),
                    scope_domains: vec![self.institution.webvpn_host().to_string()],
                });
            }
            Err(error) => {
                failure_messages.push(format!("institution: {error}"));
                if self.institution.needs_login() {
                    terminal.push(OutcomeStatus::NeedsLogin);
                    if next_action.is_none() {
                        *next_action = Some("login".to_string());
                    }
                    tracker.note_manual(ManualOpportunity {
                        url: self.institution.login_url(),
                        publisher: tracker.publisher,
                        channel: "webvpn".to_string(),
                        kind: ManualUnlockKind::WebVpnLogin,
                        reason: error.to_string(),
                        scope: format!("webvpn:{}", self.institution.school_id()),
                        scope_domains: vec![self.institution.webvpn_host().to_string()],
                    });
                } else if next_action.is_none() {
                    *next_action = Some("library_access".to_string());
                }
            }
        }
    }

    fn emit_institution_route_decisions(
        &self,
        paper: &PaperRef,
        candidates: &mut Vec<Candidate>,
    ) -> bool {
        let webvpn_invalid = self.events.webvpn_session_valid() == Some(false)
            || self.institution.session_valid() == Some(false);
        for candidate in candidates.iter() {
            let route = if candidate.provider == ProviderId::InstitutionWebVpn {
                "institution_webvpn"
            } else {
                "institution_direct"
            };
            self.events.route_decision(
                &paper.key(),
                route,
                Some(candidate.provider.as_str()),
                if candidate.provider == ProviderId::InstitutionWebVpn && webvpn_invalid {
                    "skipped: WebVPN session marked expired"
                } else {
                    "selected for institutional access"
                },
            );
        }
        if webvpn_invalid {
            candidates.retain(|c| c.provider != ProviderId::InstitutionWebVpn);
        }
        candidates.is_empty() && (self.institution.needs_login() || webvpn_invalid)
    }

    async fn finish_success(
        &self,
        job_id: &str,
        paper: &PaperRef,
        mut result: PaperResult,
        artifact: Artifact,
        started: Instant,
        tracker: &mut TaskTracker,
    ) -> PaperResult {
        if artifact.source == ProviderId::InstitutionWebVpn {
            self.institution
                .mark_session_valid("WebVPN route succeeded");
        } else if artifact.source == ProviderId::Institution {
            self.institution.mark_campus_direct_verified();
        }
        result.status = match artifact.source {
            ProviderId::Elsevier | ProviderId::Wiley | ProviderId::Springer => {
                OutcomeStatus::FetchedTdm
            }
            ProviderId::Institution | ProviderId::InstitutionWebVpn => {
                OutcomeStatus::FetchedInstitution
            }
            ProviderId::Browser | ProviderId::Obscura => OutcomeStatus::FetchedBrowser,
            _ => OutcomeStatus::FetchedOa,
        };
        if tracker.route_used.is_none() {
            tracker.route_used = Some(route_label_for_provider(artifact.source));
        }
        let original_format = artifact.format;
        result.source = Some(artifact.source);
        result.format_info = Some(FormatAdaptationInfo {
            original_format: Some(original_format),
            pdf_origin: (original_format == Format::Pdf)
                .then(|| "native_publisher_pdf".to_string()),
            synthesized_pdf_path: None,
            canonical_json_path: None,
            fulltext_md_path: None,
            paperforge_ready: original_format == Format::Pdf,
            si_paths: Vec::new(),
        });
        result.artifact = Some(artifact);

        if original_format != Format::Pdf || self.config.ensure_pdf {
            let res_snapshot = result.clone();
            let adapted = tokio::task::spawn_blocking(move || {
                crate::format_adapter::adapt_result_for_paperforge(&res_snapshot, None, false)
            })
            .await;
            match adapted {
                Ok(Ok(info)) => {
                    let orig_fmt_str = match info.original_format.unwrap_or(original_format) {
                        Format::Pdf => "pdf",
                        Format::JatsXml => "jats_xml",
                        Format::Html => "html",
                    };
                    let synth_str = info
                        .synthesized_pdf_path
                        .as_ref()
                        .map(|p| p.display().to_string());
                    let canon_str = info
                        .canonical_json_path
                        .as_ref()
                        .map(|p| p.display().to_string());
                    let md_str = info
                        .fulltext_md_path
                        .as_ref()
                        .map(|p| p.display().to_string());
                    self.events.format_adapted(
                        &paper.key(),
                        paper.doi.as_deref(),
                        orig_fmt_str,
                        info.pdf_origin.as_deref(),
                        synth_str.as_deref(),
                        canon_str.as_deref(),
                        md_str.as_deref(),
                        info.paperforge_ready,
                    );
                    result.format_info = Some(info);
                }
                Ok(Err(err)) => {
                    tracker.record_unexpected(
                        &self.events,
                        "format_adapt_failed",
                        &err.to_string(),
                    );
                }
                Err(err) => {
                    tracker.record_unexpected(
                        &self.events,
                        "format_adapt_join_error",
                        &err.to_string(),
                    );
                }
            }
        }

        result.manual_action = None;
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        result.telemetry = tracker.to_telemetry(result.elapsed_ms);
        self.record_result(job_id, paper, &result);
        result
    }

    fn resolve_output_path(&self, paper: &PaperRef, format: Format) -> PathBuf {
        let ext = match format {
            Format::Pdf => "pdf",
            Format::JatsXml => "xml",
            Format::Html => "html",
        };
        if let Some(template) = self.config.filename_template.as_deref() {
            let trimmed = template.trim();
            if !trimmed.is_empty() {
                let meta = PaperNamingMetadata::from(paper);
                return format_paper_path(&self.config.output_dir, Some(trimmed), &meta, ext);
            }
        }
        let mut path = self.config.output_path(paper);
        if ext != "pdf" {
            path.set_extension(ext);
        }
        path
    }

    #[allow(clippy::too_many_arguments)]
    async fn race_candidates(
        &self,
        paper: &PaperRef,
        job_id: &str,
        result: &mut PaperResult,
        candidates: Vec<Candidate>,
        deadline: tokio::time::Instant,
        tried_urls: &mut HashSet<String>,
        webvpn_to_direct: &mut HashMap<String, String>,
        terminal: &mut Vec<OutcomeStatus>,
        next_action: &mut Option<String>,
        failure_messages: &mut Vec<String>,
        tracker: &mut TaskTracker,
    ) -> Option<Artifact> {
        let mut errors = Vec::new();
        let mut fast_has_ncbi_pmc = false;
        self.race_candidates_streaming(
            paper,
            job_id,
            result,
            candidates,
            FuturesUnordered::new(),
            0,
            deadline,
            tried_urls,
            webvpn_to_direct,
            terminal,
            next_action,
            failure_messages,
            tracker,
            &mut errors,
            &mut fast_has_ncbi_pmc,
        )
        .await
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    async fn race_candidates_streaming(
        &self,
        paper: &PaperRef,
        job_id: &str,
        result: &mut PaperResult,
        candidates: Vec<Candidate>,
        mut resolvers: FuturesUnordered<ResolveFuture>,
        mut resolver_count: usize,
        deadline: tokio::time::Instant,
        tried_urls: &mut HashSet<String>,
        webvpn_to_direct: &mut HashMap<String, String>,
        terminal: &mut Vec<OutcomeStatus>,
        next_action: &mut Option<String>,
        failure_messages: &mut Vec<String>,
        tracker: &mut TaskTracker,
        errors: &mut Vec<String>,
        fast_has_ncbi_pmc: &mut bool,
    ) -> Option<Artifact> {
        let mut pending: Vec<Candidate> = Vec::new();
        for candidate in candidates {
            enqueue_pending(&mut pending, tried_urls, candidate);
        }
        sort_pending(&mut pending);
        let cancel = CancellationToken::new();
        let mut in_flight: FuturesUnordered<
            Pin<Box<dyn Future<Output = (Candidate, Attempt, DownloadOutcome)> + Send + '_>>,
        > = FuturesUnordered::new();
        let mut webvpn_in_flight = 0usize;

        loop {
            // Circuit-break expired WebVPN immediately so remaining WebVPN candidates
            // are pruned instead of retrying multiple times per DOI.
            if self.institution.session_valid() == Some(false) {
                pending.retain(|c| c.provider != ProviderId::InstitutionWebVpn);
            }
            while in_flight.len() < MAX_RACE_CANDIDATES {
                // While WebVPN session validity is still unknown, allow at most 1
                // in-flight WebVPN probe so an expired ticket fails once, never 4x.
                let defer_webvpn =
                    self.institution.session_valid().is_none() && webvpn_in_flight > 0;
                let Some(candidate) = pop_pending_filtered(&mut pending, defer_webvpn) else {
                    break;
                };
                if candidate.provider == ProviderId::InstitutionWebVpn {
                    webvpn_in_flight += 1;
                }
                in_flight.push(self.spawn_download(candidate, paper.clone(), &cancel));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                terminal.push(OutcomeStatus::Timeout);
                failure_messages.push("automated deadline exceeded".to_string());
                tracker.record_unexpected(
                    &self.events,
                    "automated_deadline_exceeded",
                    "deadline reached while racing candidates",
                );
                cancel.cancel();
                break;
            }
            if in_flight.is_empty() && resolver_count == 0 {
                break;
            }
            let download = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    terminal.push(OutcomeStatus::Timeout);
                    failure_messages.push("automated deadline exceeded".to_string());
                    tracker.record_unexpected(
                        &self.events,
                        "automated_deadline_exceeded",
                        "deadline reached while racing candidates",
                    );
                    cancel.cancel();
                    break;
                }
                event = resolvers.next(), if resolver_count > 0 => {
                    let Some(event) = event else {
                        resolver_count = 0;
                        continue;
                    };
                    resolver_count -= 1;
                    match event {
                        ResolveEvent::Provider((mut found, attempt)) => {
                            if let Some(attempt) = attempt {
                                if !attempt.reason.is_empty() {
                                    errors.push(format!(
                                        "{}: {}",
                                        attempt.provider.as_str(),
                                        attempt.reason
                                    ));
                                }
                                result.attempts.push(attempt.clone());
                                self.record_attempt(job_id, paper, &attempt);
                            }
                            adjust_tdm_priorities(&mut found, tracker.publisher);
                            for candidate in found {
                                if candidate.provider == ProviderId::NcbiPmc {
                                    *fast_has_ncbi_pmc = true;
                                }
                                enqueue_pending(&mut pending, tried_urls, candidate);
                            }
                            sort_pending(&mut pending);
                        }
                        ResolveEvent::Institution(inst_res) => {
                            let mut inst_candidates = Vec::new();
                            self.apply_institution_result(
                                paper,
                                inst_res,
                                &mut inst_candidates,
                                &mut *webvpn_to_direct,
                                terminal,
                                next_action,
                                failure_messages,
                                tracker,
                            );
                            for candidate in inst_candidates {
                                enqueue_pending(&mut pending, tried_urls, candidate);
                            }
                            sort_pending(&mut pending);
                        }
                    }
                    continue;
                }
                download = in_flight.next(), if !in_flight.is_empty() => download,
            };
            let Some((candidate, attempt, outcome)) = download else {
                continue;
            };
            if candidate.provider == ProviderId::InstitutionWebVpn {
                webvpn_in_flight = webvpn_in_flight.saturating_sub(1);
                if self.institution.session_valid() == Some(false) {
                    pending.retain(|c| c.provider != ProviderId::InstitutionWebVpn);
                }
            }

            result.attempts.push(attempt.clone());
            self.record_attempt(job_id, paper, &attempt);

            match outcome {
                DownloadOutcome::Success {
                    artifact,
                    unexpected_events,
                } => {
                    for (kind, detail) in unexpected_events {
                        tracker.record_unexpected(&self.events, &kind, &detail);
                    }
                    cancel.cancel();
                    return Some(artifact);
                }
                DownloadOutcome::Failure {
                    outcome,
                    http_status: _,
                    reason,
                    next_action: action,
                    unexpected_events,
                    confirmed_not_entitled,
                    webvpn_egress_blocked_host,
                    manual_opportunity,
                    ..
                } => {
                    for (kind, detail) in unexpected_events {
                        tracker.record_unexpected(&self.events, &kind, &detail);
                    }
                    if confirmed_not_entitled {
                        tracker.confirmed_not_entitled = Some(reason.clone());
                    }
                    if let Some(opp) = manual_opportunity {
                        tracker.note_manual(opp);
                    }

                    // Springer / publisher WebVPN 406 egress block: NEVER poison
                    // WebVPN globally; record per-publisher host block and
                    // immediately enqueue campus-direct fallback!
                    if let Some(blocked_upstream_host) = webvpn_egress_blocked_host {
                        let direct_fallback =
                            webvpn_to_direct.get(&candidate.url).cloned().or_else(|| {
                                paper.doi.as_deref().map(|d| format!("https://doi.org/{d}"))
                            });
                        if let Some(ref direct_url) = direct_fallback {
                            if let Some(direct_host) = host_from_url(direct_url) {
                                self.institution
                                    .mark_publisher_webvpn_blocked(&direct_host, &reason);
                            }
                        }
                        self.institution
                            .mark_publisher_webvpn_blocked(&blocked_upstream_host, &reason);
                        if let Some(direct_url) = direct_fallback {
                            if tried_urls.insert(direct_url.clone()) {
                                self.events.route_decision(
                                    &paper.key(),
                                    "institution_direct_fallback",
                                    Some("institution"),
                                    "WebVPN egress returned HTTP 406; falling back to campus direct",
                                );
                                pending.push(Candidate {
                                    provider: ProviderId::Institution,
                                    url: direct_url,
                                    version: candidate.version,
                                    format: candidate.format,
                                    priority: candidate.priority.saturating_sub(1),
                                    route_cost: RouteCost::RequiresAuth,
                                });
                            }
                        }
                    }

                    // PMC JATS XML missing <body> -> sequential reader HTML fallback
                    let needs_pmc_html = candidate.provider == ProviderId::NcbiPmc
                        && candidate.format == Format::JatsXml
                        && reason.contains("missing <body>");
                    if needs_pmc_html {
                        if let Some(pmcid) = pmcid_from_efetch_url(&candidate.url) {
                            let ctx = self.provider_context();
                            if let Some(html) =
                                crate::providers::ncbi_pmc::html_candidate_for_pmcid(&pmcid, &ctx)
                            {
                                if tried_urls.insert(html.url.clone()) {
                                    pending.push(html);
                                }
                            }
                        }
                    }

                    // PMC PDF returned PoW HTML -> enqueue eutils JATS XML if we know PMCID
                    if reason.contains("PMC proof-of-work") {
                        if let Some(pmcid) = extract_pmcid_from_url(&candidate.url) {
                            let ctx = self.provider_context();
                            if let Some(xml_cand) =
                                crate::providers::ncbi_pmc::candidate_for_pmcid(&pmcid, &ctx)
                            {
                                if tried_urls.insert(xml_cand.url.clone()) {
                                    pending.push(xml_cand);
                                }
                            }
                        }
                    }

                    terminal.push(outcome);
                    failure_messages.push(reason);
                    if next_action.is_none() {
                        *next_action = action;
                    }
                    sort_pending(&mut pending);
                }
            }
        }
        cancel.cancel();
        None
    }

    fn spawn_download<'a>(
        &'a self,
        candidate: Candidate,
        paper: PaperRef,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = (Candidate, Attempt, DownloadOutcome)> + Send + 'a>> {
        let cancel = cancel.clone();
        Box::pin(async move {
            let (attempt, outcome) = self
                .download_candidate(candidate.clone(), paper, cancel)
                .await;
            (candidate, attempt, outcome)
        })
    }

    async fn download_candidate(
        &self,
        candidate: Candidate,
        paper: PaperRef,
        cancel: CancellationToken,
    ) -> (Attempt, DownloadOutcome) {
        let started = Instant::now();
        let redacted = redact_url(&candidate.url);
        if candidate.provider == ProviderId::InstitutionWebVpn && !self.institution.webvpn_ready() {
            let reason =
                "auth_expired: institutional WebVPN session is missing or expired (circuit-broken)"
                    .to_string();
            let attempt = Attempt {
                provider: candidate.provider,
                url: redacted,
                status: AttemptStatus::Skipped,
                http_status: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
                bytes: 0,
                reason: reason.clone(),
            };
            return (
                attempt,
                DownloadOutcome::Failure {
                    status: AttemptStatus::Skipped,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: None,
                    reason,
                    next_action: Some("login".to_string()),
                    unexpected_events: vec![(
                        "auth_expired".to_string(),
                        "WebVPN circuit-broken for run".to_string(),
                    )],
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: Some(ManualOpportunity {
                        url: self.institution.login_url(),
                        publisher: classify_publisher(paper.doi.as_deref(), Some(&candidate.url)),
                        channel: "webvpn".to_string(),
                        kind: ManualUnlockKind::WebVpnLogin,
                        reason: "auth_expired: WebVPN session expired".to_string(),
                        scope: format!("webvpn:{}", self.institution.school_id()),
                        scope_domains: vec![self.institution.webvpn_host().to_string()],
                    }),
                },
            );
        }
        let host = host_from_url(&candidate.url).unwrap_or_else(|| "unknown".to_string());
        let pub_id = classify_publisher(paper.doi.as_deref(), Some(&candidate.url));
        let policy = policy_for(pub_id);
        let interval = match candidate.provider {
            ProviderId::Wiley | ProviderId::Springer => Duration::from_millis(400),
            ProviderId::Elsevier => Duration::from_millis(500),
            ProviderId::NcbiPmc => Duration::from_millis(350),
            _ => self
                .config
                .host_min_interval
                .max(Duration::from_millis(policy.min_request_interval_ms)),
        };
        let interval = if host == "pmc.ncbi.nlm.nih.gov" {
            interval.max(Duration::from_millis(1500))
        } else if host.ends_with("ncbi.nlm.nih.gov") {
            interval.max(Duration::from_millis(350))
        } else if host.eq_ignore_ascii_case(self.institution.webvpn_host()) {
            interval.max(Duration::from_millis(300))
        } else {
            interval
        };

        let permit = match self.limiter.acquire_with_interval(&host, interval).await {
            Ok(p) => p,
            Err(FetchError::HostBlocked { secs, reason, .. })
                if is_rate_limit_cooldown_reason(&reason) =>
            {
                let attempt = Attempt {
                    provider: candidate.provider,
                    url: redacted,
                    status: AttemptStatus::RateLimited,
                    http_status: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    bytes: 0,
                    reason: format!("host rate-limited cooldown {}s: {}", secs, reason),
                };
                return (
                    attempt,
                    DownloadOutcome::simple_failure(
                        AttemptStatus::RateLimited,
                        OutcomeStatus::RateLimited,
                        None,
                        format!("host {host} rate-limited cooldown for {secs}s ({reason})"),
                        Some("retry_later".to_string()),
                    ),
                );
            }
            Err(FetchError::HostBlocked { secs, reason, .. }) => {
                let attempt = Attempt {
                    provider: candidate.provider,
                    url: redacted,
                    status: AttemptStatus::Blocked,
                    http_status: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    bytes: 0,
                    reason: format!("host blocked {}s: {}", secs, reason),
                };
                let opp = policy.supports_one_shot_browser_unlock.then(|| {
                    build_manual_opportunity(
                        &candidate.url,
                        pub_id,
                        "challenge",
                        ManualUnlockKind::Challenge,
                        &format!("host {host} is in challenge cooldown ({secs}s remaining)"),
                    )
                });
                return (
                    attempt,
                    DownloadOutcome::Failure {
                        status: AttemptStatus::Blocked,
                        outcome: OutcomeStatus::BlockedByHost,
                        http_status: None,
                        reason: format!("host {host} blocked for {secs}s"),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events: vec![(
                            "host_cooldown_hit".to_string(),
                            format!("{host} ({secs}s)"),
                        )],
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: opp,
                    },
                );
            }
            Err(FetchError::RateLimited(reason)) => {
                let attempt = Attempt {
                    provider: candidate.provider,
                    url: redacted,
                    status: AttemptStatus::RateLimited,
                    http_status: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    bytes: 0,
                    reason: reason.clone(),
                };
                return (
                    attempt,
                    DownloadOutcome::simple_failure(
                        AttemptStatus::RateLimited,
                        OutcomeStatus::RateLimited,
                        None,
                        reason,
                        Some("retry_later".to_string()),
                    ),
                );
            }
            Err(error) => {
                let attempt = Attempt {
                    provider: candidate.provider,
                    url: redacted,
                    status: AttemptStatus::NetworkError,
                    http_status: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    bytes: 0,
                    reason: error.to_string(),
                };
                return (
                    attempt,
                    DownloadOutcome::simple_failure(
                        AttemptStatus::NetworkError,
                        OutcomeStatus::NetworkError,
                        None,
                        error.to_string(),
                        Some("retry_later".to_string()),
                    ),
                );
            }
        };

        let outcome = tokio::select! {
            _ = cancel.cancelled() => DownloadOutcome::simple_failure(
                AttemptStatus::Cancelled,
                OutcomeStatus::Timeout,
                None,
                "cancelled after another candidate succeeded".to_string(),
                None,
            ),
            result = tokio::time::timeout(
                if candidate.provider == ProviderId::Browser {
                    self.config.browser_timeout.max(self.config.route_timeout)
                } else {
                    self.config.route_timeout
                },
                self.download_inner(&candidate, &paper),
            ) => {
                match result {
                    Ok(outcome) => outcome,
                    Err(_) => DownloadOutcome::Failure {
                        status: AttemptStatus::Timeout,
                        outcome: OutcomeStatus::Timeout,
                        http_status: None,
                        reason: format!("route timed out after {}s", self.config.route_timeout.as_secs()),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events: vec![(
                            "route_timeout".to_string(),
                            format!("{host} after {}s", self.config.route_timeout.as_secs()),
                        )],
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    },
                }
            }
        };
        drop(permit);

        let attempt = match &outcome {
            DownloadOutcome::Success { artifact, .. } => Attempt {
                provider: candidate.provider,
                url: redacted,
                status: AttemptStatus::Success,
                http_status: Some(200),
                elapsed_ms: started.elapsed().as_millis() as u64,
                bytes: artifact.bytes,
                reason: format!("verified via {}", artifact.source.as_str()),
            },
            DownloadOutcome::Failure {
                status,
                http_status,
                reason,
                ..
            } => Attempt {
                provider: candidate.provider,
                url: redacted,
                status: *status,
                http_status: *http_status,
                elapsed_ms: started.elapsed().as_millis() as u64,
                bytes: 0,
                reason: reason.clone(),
            },
        };
        (attempt, outcome)
    }

    async fn send_download_request(
        &self,
        candidate: &Candidate,
        initial_url: &str,
    ) -> Result<reqwest::Response> {
        self.send_download_request_with_referer(candidate, initial_url, None)
            .await
    }

    async fn send_download_request_with_referer(
        &self,
        candidate: &Candidate,
        initial_url: &str,
        referer: Option<&str>,
    ) -> Result<reqwest::Response> {
        let accept = match candidate.format {
            Format::Pdf => "application/pdf,*/*",
            Format::JatsXml => "application/xml,text/xml,*/*",
            Format::Html => "text/html,application/xhtml+xml,*/*",
        };
        let is_tdm = matches!(
            candidate.provider,
            ProviderId::Elsevier | ProviderId::Wiley | ProviderId::Springer
        );
        let mut url = initial_url.to_string();
        if candidate.provider == ProviderId::InstitutionWebVpn {
            url = self.institution.prepare_url(&url)?;
        }
        if candidate.provider == ProviderId::Springer {
            if self
                .springer_oa_only
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                if let Some(oa_url) = crate::providers::tdm::springer_oa_fallback_url(&url) {
                    url = oa_url;
                }
            }
            let key =
                self.config.springer_api_key.as_deref().ok_or_else(|| {
                    FetchError::Config("SPRINGER_API_KEY is not configured".into())
                })?;
            let mut parsed = url::Url::parse(&url)?;
            parsed.query_pairs_mut().append_pair("api_key", key);
            url = parsed.to_string();
        }

        let mut request = if is_tdm {
            self.tdm_client.get(&url)
        } else if is_institution_provider(candidate.provider) {
            self.institution.http_for_downloads().get(&url)
        } else {
            self.client.get(&url)
        }
        .header("Accept", accept);
        if let Some(referer) = referer {
            request = request.header(reqwest::header::REFERER, referer);
        }
        match candidate.provider {
            ProviderId::Elsevier => {
                let key = self.config.elsevier_api_key.as_deref().ok_or_else(|| {
                    FetchError::Config("ELSEVIER_API_KEY is not configured".into())
                })?;
                request = request.header("X-ELS-APIKey", key);
                if let Some(token) = &self.config.elsevier_insttoken {
                    request = request.header("X-ELS-Insttoken", token);
                }
            }
            ProviderId::Wiley => {
                let token = self.config.wiley_tdm_token.as_deref().ok_or_else(|| {
                    FetchError::Config("WILEY_TDM_TOKEN is not configured".into())
                })?;
                request = request.header("Wiley-TDM-Client-Token", token);
            }
            _ => {}
        }
        let response = request.send().await?;
        if is_tdm && response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| FetchError::Provider("TDM redirect without Location".into()))?;
            let next_url = url::Url::parse(&url)?.join(location)?.to_string();
            drop(response);
            return self
                .client
                .get(&next_url)
                .header("Accept", accept)
                .send()
                .await
                .map_err(FetchError::Http);
        }
        Ok(response)
    }

    async fn download_inner(&self, candidate: &Candidate, paper: &PaperRef) -> DownloadOutcome {
        self.download_inner_with_pow(candidate, paper, true).await
    }

    async fn download_inner_with_pow(
        &self,
        candidate: &Candidate,
        paper: &PaperRef,
        allow_pow_retry: bool,
    ) -> DownloadOutcome {
        if candidate.provider == ProviderId::Browser {
            return self.download_browser_inner(candidate, paper).await;
        }
        let mut unexpected_events: Vec<(String, String)> = Vec::new();
        let host = host_from_url(&candidate.url).unwrap_or_else(|| "unknown".to_string());
        let pub_id = classify_publisher(paper.doi.as_deref(), Some(&candidate.url));

        if candidate.route_cost == RouteCost::Metered
            && self.cost_spent_usd() >= self.config.max_cost_usd
        {
            return DownloadOutcome::simple_failure(
                AttemptStatus::Skipped,
                OutcomeStatus::RateLimited,
                None,
                "configured OpenAlex/content cost budget reached".to_string(),
                Some("raise_budget".to_string()),
            );
        }

        let mut response = match self.send_download_request(candidate, &candidate.url).await {
            Ok(r) => r,
            Err(FetchError::Http(error)) => {
                let is_timeout = error.is_timeout();
                let desc = describe_reqwest_error(error);
                let kind = if is_timeout {
                    "request_timeout"
                } else if is_tls_handshake_eof(&desc) {
                    "tls_handshake_eof"
                } else {
                    "network_connect_error"
                };
                unexpected_events.push((kind.to_string(), format!("{host}: {desc}")));
                let opp = (!is_timeout && is_tls_handshake_eof(&desc)).then(|| {
                    build_manual_opportunity(
                        &candidate.url,
                        pub_id,
                        "publisher_sso",
                        ManualUnlockKind::PublisherSso,
                        &format!(
                            "{} TLS handshake failed; try authenticated browser route",
                            pub_id.display_name()
                        ),
                    )
                });
                return DownloadOutcome::Failure {
                    status: if is_timeout {
                        AttemptStatus::Timeout
                    } else {
                        AttemptStatus::NetworkError
                    },
                    outcome: if is_timeout {
                        OutcomeStatus::Timeout
                    } else {
                        OutcomeStatus::NetworkError
                    },
                    http_status: None,
                    reason: format!("request failed: {desc}"),
                    next_action: Some("retry_later".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: opp,
                };
            }
            Err(FetchError::AuthExpired(msg)) => {
                unexpected_events.push(("auth_expired".to_string(), msg.clone()));
                return DownloadOutcome::Failure {
                    status: AttemptStatus::Skipped,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: None,
                    reason: format!("auth_expired: {msg}"),
                    next_action: Some("login".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: Some(ManualOpportunity {
                        url: self.institution.login_url(),
                        publisher: pub_id,
                        channel: "webvpn".to_string(),
                        kind: ManualUnlockKind::WebVpnLogin,
                        reason: format!("auth_expired: {msg}"),
                        scope: format!("webvpn:{}", self.institution.school_id()),
                        scope_domains: vec![self.institution.webvpn_host().to_string()],
                    }),
                };
            }
            Err(error) => {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::NetworkError,
                    OutcomeStatus::NetworkError,
                    None,
                    error.to_string(),
                    Some("configure_tdm_key".to_string()),
                );
            }
        };

        let mut status = response.status();
        // Springer Nature dual-endpoint fallback: when `/xmldata/jats` (paid
        // Full Text API) returns 401/403 or 5xx, transparently retry the free
        // `/openaccess/jats` endpoint. When triggered by 401/403 and
        // `/openaccess/jats` accepts the key, cache `springer_oa_only` so future
        // DOIs skip `/xmldata/jats` with zero wasted round-trip.
        let is_springer_auth_reject = matches!(status.as_u16(), 401 | 403);
        let is_springer_server_err = status.is_server_error();
        if candidate.provider == ProviderId::Springer
            && (is_springer_auth_reject || is_springer_server_err)
            && !self
                .springer_oa_only
                .load(std::sync::atomic::Ordering::Relaxed)
            && !candidate.url.contains("/openaccess/jats")
            && !response.url().path().contains("/openaccess/jats")
        {
            if let Some(oa_url) = crate::providers::tdm::springer_oa_fallback_url(&candidate.url) {
                let prev_code = status.as_u16();
                let oa_candidate = Candidate {
                    url: oa_url.clone(),
                    ..candidate.clone()
                };
                match self.send_download_request(&oa_candidate, &oa_url).await {
                    Ok(oa_resp) => {
                        let oa_code = oa_resp.status().as_u16();
                        if is_springer_auth_reject && !matches!(oa_code, 401 | 403) {
                            self.springer_oa_only
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        unexpected_events.push((
                            "springer_oa_fallback".to_string(),
                            format!("{prev_code} -> /openaccess/jats ({oa_code})"),
                        ));
                        tracing::info!(
                            doi = paper.doi.as_deref().unwrap_or(""),
                            prev_status = prev_code,
                            oa_status = oa_code,
                            "springer TDM returned {prev_code}; fell back to /openaccess/jats ({oa_code})"
                        );
                        response = oa_resp;
                        status = response.status();
                    }
                    Err(err) => {
                        tracing::debug!(%err, "springer /openaccess/jats fallback request failed");
                    }
                }
            }
        }
        if status.is_success() {
            if let Some(resp_host) = host_from_url(response.url().as_str()) {
                self.limiter.record_success(&resp_host);
            }
        }
        let els_status_header = response
            .headers()
            .get("x-els-status")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);

        // Explicit Elsevier X-ELS-Status parsing even on HTTP 200 (limited to first page).
        if status.is_success() && candidate.provider == ProviderId::Elsevier {
            if let Some(ref els_status) = els_status_header {
                match classify_elsevier_els_status(els_status) {
                    ElsevierStatusClass::NotEntitled => {
                        unexpected_events.push((
                            "elsevier_x_els_not_entitled".to_string(),
                            els_status.clone(),
                        ));
                        return DownloadOutcome::Failure {
                            status: AttemptStatus::Rejected,
                            outcome: OutcomeStatus::NotEntitled,
                            http_status: Some(status.as_u16()),
                            reason: format!("Elsevier entitlement: {els_status}"),
                            next_action: Some("library_access".to_string()),
                            unexpected_events,
                            confirmed_not_entitled: true,
                            webvpn_egress_blocked_host: None,
                            manual_opportunity: None,
                        };
                    }
                    ElsevierStatusClass::AuthError => {
                        return DownloadOutcome::Failure {
                            status: AttemptStatus::HttpError,
                            outcome: OutcomeStatus::NotEntitled,
                            http_status: Some(status.as_u16()),
                            reason: format!("Elsevier TDM auth error: {els_status}"),
                            next_action: Some("configure_tdm_key".to_string()),
                            unexpected_events,
                            confirmed_not_entitled: false,
                            webvpn_egress_blocked_host: None,
                            manual_opportunity: None,
                        };
                    }
                    ElsevierStatusClass::RateLimited => {
                        return DownloadOutcome::simple_failure(
                            AttemptStatus::RateLimited,
                            OutcomeStatus::RateLimited,
                            Some(status.as_u16()),
                            format!("Elsevier TDM rate limit: {els_status}"),
                            Some("retry_later".to_string()),
                        );
                    }
                    ElsevierStatusClass::Entitled | ElsevierStatusClass::NotFound => {}
                }
            }
        }

        if status.is_success() && candidate.route_cost == RouteCost::Metered {
            let header_cost = response
                .headers()
                .get("x-ratelimit-cost-usd")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok())
                .or_else(|| {
                    response
                        .headers()
                        .get("x-credits-cost")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|credits| credits as f64 / 10_000.0)
                })
                .unwrap_or(0.01);
            self.add_cost_usd(header_cost);
        }

        // Handle HTML landing pages returned for PDF candidates
        if status.is_success() && candidate.format == Format::Pdf && is_html_response(&response) {
            let final_base = response.url().as_str().to_string();
            let final_pub = classify_publisher(paper.doi.as_deref(), Some(&final_base));
            let max_html = 4 * 1024 * 1024u64;
            if response.content_length().is_some_and(|len| len > max_html) {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::Rejected,
                    OutcomeStatus::VerifyRejected,
                    Some(status.as_u16()),
                    "HTML landing page exceeds 4MB".to_string(),
                    None,
                );
            }
            let html = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    let desc = describe_reqwest_error(error);
                    unexpected_events.push(("network_read_error".to_string(), desc.clone()));
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::NetworkError,
                        outcome: OutcomeStatus::NetworkError,
                        http_status: Some(status.as_u16()),
                        reason: format!("HTML landing page read failed: {desc}"),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
            };
            if is_pmc_pow_page(&html) {
                let pow_host = host_from_url(&final_base).unwrap_or_else(|| host.clone());
                if allow_pow_retry {
                    if let Some((name, value)) = crate::http::solve_pmc_pow_cookie(&html) {
                        if let Ok(parsed) = url::Url::parse(&final_base) {
                            self.cookie_jar
                                .add_cookie_str(&format!("{name}={value}"), &parsed);
                            unexpected_events
                                .push(("pmc_pow_solved".to_string(), pow_host.clone()));
                            return Box::pin(self.download_inner_with_pow(candidate, paper, false))
                                .await;
                        }
                    }
                }
                unexpected_events.push(("pmc_pow_interstitial".to_string(), pow_host));
                return DownloadOutcome::Failure {
                    status: AttemptStatus::Blocked,
                    outcome: OutcomeStatus::Challenge,
                    http_status: Some(status.as_u16()),
                    reason: "PMC proof-of-work download page instead of PDF".to_string(),
                    next_action: Some("retry_later".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                };
            }

            // Detect WebVPN gateway login redirect vs publisher SSO login vs JS Redirecting
            let final_host = host_from_url(&final_base).unwrap_or_else(|| host.clone());
            if is_institution_provider(candidate.provider)
                && (final_base.to_ascii_lowercase().contains("/login")
                    || crate::institution::looks_like_login_page(&html))
            {
                if candidate.provider == ProviderId::InstitutionWebVpn
                    && final_host.eq_ignore_ascii_case(self.institution.webvpn_host())
                {
                    self.institution.mark_session_expired(
                        paper.doi.as_deref(),
                        "WebVPN login required; complete one-shot WebVPN login",
                    );
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::HttpError,
                        outcome: OutcomeStatus::NeedsLogin,
                        http_status: Some(status.as_u16()),
                        reason:
                            "auth_expired: WebVPN session expired; one-shot WebVPN login required"
                                .to_string(),
                        next_action: Some("login".to_string()),
                        unexpected_events: vec![("auth_expired".to_string(), final_host)],
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: Some(ManualOpportunity {
                            url: self.institution.login_url(),
                            publisher: final_pub,
                            channel: "webvpn".to_string(),
                            kind: ManualUnlockKind::WebVpnLogin,
                            reason: "auth_expired: WebVPN session expired".to_string(),
                            scope: format!("webvpn:{}", self.institution.school_id()),
                            scope_domains: vec![self.institution.webvpn_host().to_string()],
                        }),
                    };
                }
                self.events.login_required(
                    "institution",
                    Some(&final_base),
                    paper.doi.as_deref(),
                    "institutional login required",
                );
                let unlock_url =
                    linkinghub_to_sciencedirect(&final_base).unwrap_or_else(|| final_base.clone());
                return DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: Some(status.as_u16()),
                    reason: "institutional login or SSO session required".to_string(),
                    next_action: Some("login".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: Some(build_manual_opportunity(
                        &unlock_url,
                        final_pub,
                        policy_for(final_pub).manual_channel,
                        ManualUnlockKind::PublisherSso,
                        "institutional SSO login required",
                    )),
                };
            }

            // Detect ScienceDirect / Elsevier JS `Redirecting` interstitial
            if is_js_redirect_page(&html) {
                unexpected_events
                    .push(("js_redirect_detected".to_string(), redact_url(&final_base)));
                let unlock_url =
                    linkinghub_to_sciencedirect(&final_base).unwrap_or_else(|| final_base.clone());
                return DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: Some(status.as_u16()),
                    reason: format!(
                        "{} returned JS redirect/OAuth page; one-shot browser unlock required",
                        final_pub.display_name()
                    ),
                    next_action: Some("login".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: Some(build_manual_opportunity(
                        &unlock_url,
                        final_pub,
                        "publisher_sso",
                        ManualUnlockKind::PublisherSso,
                        "ScienceDirect/publisher JS redirect requires browser session",
                    )),
                };
            }

            let html_text = String::from_utf8_lossy(&html);
            let extracted = extract_pdf_url_with_telemetry(&html_text, &final_base);
            for tmpl in &extracted.filtered_templates {
                unexpected_events.push(("template_pdf_filtered".to_string(), tmpl.clone()));
            }
            let Some(next_url) = extracted.url.filter(|u| u != &final_base) else {
                if challenge_markers(&html) {
                    return self.challenge_failure(
                        &final_host,
                        &final_base,
                        final_pub,
                        candidate.provider,
                        Some(status.as_u16()),
                        "challenge page",
                        unexpected_events,
                    );
                }
                if is_confirmed_not_entitled_html(&html) {
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::Rejected,
                        outcome: OutcomeStatus::NotEntitled,
                        http_status: Some(status.as_u16()),
                        reason: format!(
                            "{} page confirms no institutional subscription",
                            final_pub.display_name()
                        ),
                        next_action: Some("request_author".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: true,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
                if is_sso_or_login_prompt_html(&final_base, &html) {
                    let html_attempt = self
                        .save_html_artifact(
                            paper,
                            html.to_vec(),
                            candidate.provider,
                            candidate.version,
                            status.as_u16(),
                            unexpected_events.clone(),
                        )
                        .await;
                    if matches!(
                        html_attempt,
                        DownloadOutcome::Success { .. }
                            | DownloadOutcome::Failure {
                                outcome: OutcomeStatus::NotEntitled,
                                ..
                            }
                    ) {
                        return html_attempt;
                    }
                    let unlock_url = linkinghub_to_sciencedirect(&final_base)
                        .unwrap_or_else(|| final_base.clone());
                    let manual_opportunity =
                        is_institution_provider(candidate.provider).then(|| {
                            build_manual_opportunity(
                                &unlock_url,
                                final_pub,
                                policy_for(final_pub).manual_channel,
                                ManualUnlockKind::PublisherSso,
                                "institutional SSO login required",
                            )
                        });
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::HttpError,
                        outcome: OutcomeStatus::NeedsLogin,
                        http_status: Some(status.as_u16()),
                        reason: format!(
                            "{} requires institutional SSO login",
                            final_pub.display_name()
                        ),
                        next_action: Some("login".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity,
                    };
                }
                // Accept verified HTML fulltext (e.g., Bone & Joint) when PDF is unavailable!
                return self
                    .save_html_artifact(
                        paper,
                        html.to_vec(),
                        candidate.provider,
                        candidate.version,
                        status.as_u16(),
                        unexpected_events,
                    )
                    .await;
            };

            let followed = Candidate {
                url: next_url.clone(),
                ..candidate.clone()
            };
            response = match self
                .send_download_request_with_referer(&followed, &next_url, Some(&final_base))
                .await
            {
                Ok(r) => r,
                Err(FetchError::Http(error)) => {
                    let is_timeout = error.is_timeout();
                    let desc = describe_reqwest_error(error);
                    unexpected_events.push((
                        if is_tls_handshake_eof(&desc) {
                            "tls_handshake_eof"
                        } else {
                            "network_followup_error"
                        }
                        .to_string(),
                        desc.clone(),
                    ));
                    return DownloadOutcome::Failure {
                        status: if is_timeout {
                            AttemptStatus::Timeout
                        } else {
                            AttemptStatus::NetworkError
                        },
                        outcome: if is_timeout {
                            OutcomeStatus::Timeout
                        } else {
                            OutcomeStatus::NetworkError
                        },
                        http_status: None,
                        reason: format!("PDF follow-up request failed: {desc}"),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
                Err(error) => {
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::NetworkError,
                        outcome: OutcomeStatus::NetworkError,
                        http_status: None,
                        reason: format!("PDF follow-up request failed: {error}"),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
            };
            let follow_status = response.status();
            if !follow_status.is_success() {
                let code = follow_status.as_u16();
                let follow_final = response.url().as_str().to_string();
                let cf_chal = has_cf_mitigated_challenge(&response);
                let retry_after = response.headers().get("retry-after").cloned();
                let body = response.bytes().await.unwrap_or_default();
                return self.handle_non_success_response(
                    candidate,
                    paper,
                    code,
                    &follow_final,
                    None,
                    cf_chal,
                    retry_after.as_ref(),
                    &body,
                    unexpected_events,
                );
            }
            if is_html_response(&response) {
                let follow_final_url = response.url().as_str().to_string();
                let follow_actual_host = host_from_url(&follow_final_url)
                    .or_else(|| host_from_url(&next_url))
                    .unwrap_or_else(|| "unknown".to_string());
                let follow_pub = classify_publisher(paper.doi.as_deref(), Some(&follow_final_url));
                let bytes = response.bytes().await.unwrap_or_default();
                if is_pmc_pow_page(&bytes) {
                    if allow_pow_retry {
                        if let Some((name, value)) = crate::http::solve_pmc_pow_cookie(&bytes) {
                            if let Ok(parsed) = url::Url::parse(&follow_final_url) {
                                self.cookie_jar
                                    .add_cookie_str(&format!("{name}={value}"), &parsed);
                                unexpected_events.push((
                                    "pmc_pow_solved".to_string(),
                                    follow_actual_host.clone(),
                                ));
                                return Box::pin(
                                    self.download_inner_with_pow(&followed, paper, false),
                                )
                                .await;
                            }
                        }
                    }
                    unexpected_events
                        .push(("pmc_pow_interstitial".to_string(), follow_actual_host));
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::Blocked,
                        outcome: OutcomeStatus::Challenge,
                        http_status: Some(follow_status.as_u16()),
                        reason: "PMC proof-of-work download page instead of PDF".to_string(),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
                if challenge_markers(&bytes) {
                    return self.challenge_failure(
                        &follow_actual_host,
                        &follow_final_url,
                        follow_pub,
                        candidate.provider,
                        Some(follow_status.as_u16()),
                        "challenge page",
                        unexpected_events,
                    );
                }
                let follow_base = follow_final_url;
                let bytes_text = String::from_utf8_lossy(&bytes);
                let extracted2 = extract_pdf_url_with_telemetry(&bytes_text, &follow_base);
                for tmpl in &extracted2.filtered_templates {
                    unexpected_events.push(("template_pdf_filtered".to_string(), tmpl.clone()));
                }
                if let Some(next2) = extracted2.url.filter(|u| u != &follow_base) {
                    let follow_host =
                        host_from_url(&next2).unwrap_or_else(|| "unknown".to_string());
                    if let Ok(_permit) = self.limiter.acquire(&follow_host).await {
                        let candidate2 = Candidate {
                            url: next2.clone(),
                            ..followed.clone()
                        };
                        match self
                            .send_download_request_with_referer(
                                &candidate2,
                                &next2,
                                Some(&follow_base),
                            )
                            .await
                        {
                            Ok(resp2)
                                if resp2.status().is_success() && !is_html_response(&resp2) =>
                            {
                                response = resp2;
                            }
                            Ok(resp2) if resp2.status().is_success() => {
                                let status2 = resp2.status().as_u16();
                                let bytes2 = resp2.bytes().await.unwrap_or_default();
                                return self
                                    .save_html_artifact(
                                        paper,
                                        bytes2.to_vec(),
                                        candidate.provider,
                                        candidate.version,
                                        status2,
                                        unexpected_events,
                                    )
                                    .await;
                            }
                            Ok(resp2) => {
                                let code2 = resp2.status().as_u16();
                                let final2 = resp2.url().as_str().to_string();
                                let cf2 = has_cf_mitigated_challenge(&resp2);
                                let ra2 = resp2.headers().get("retry-after").cloned();
                                let body2 = resp2.bytes().await.unwrap_or_default();
                                return self.handle_non_success_response(
                                    &candidate2,
                                    paper,
                                    code2,
                                    &final2,
                                    None,
                                    cf2,
                                    ra2.as_ref(),
                                    &body2,
                                    unexpected_events,
                                );
                            }
                            Err(error) => {
                                return DownloadOutcome::Failure {
                                    status: AttemptStatus::NetworkError,
                                    outcome: OutcomeStatus::NetworkError,
                                    http_status: Some(follow_status.as_u16()),
                                    reason: format!("PDF secondary follow-up failed: {error}"),
                                    next_action: Some("retry_later".to_string()),
                                    unexpected_events,
                                    confirmed_not_entitled: false,
                                    webvpn_egress_blocked_host: None,
                                    manual_opportunity: None,
                                };
                            }
                        }
                    } else {
                        return DownloadOutcome::simple_failure(
                            AttemptStatus::Blocked,
                            OutcomeStatus::BlockedByHost,
                            Some(follow_status.as_u16()),
                            format!("host {follow_host} blocked for secondary PDF follow-up"),
                            Some("retry_later".to_string()),
                        );
                    }
                } else {
                    return self
                        .save_html_artifact(
                            paper,
                            bytes.to_vec(),
                            candidate.provider,
                            candidate.version,
                            follow_status.as_u16(),
                            unexpected_events,
                        )
                        .await;
                }
            }
        }

        if !status.is_success() {
            let code = status.as_u16();
            let final_url = response.url().as_str().to_string();
            let cf_chal = has_cf_mitigated_challenge(&response);
            let retry_after = response.headers().get("retry-after").cloned();
            let body = response.bytes().await.unwrap_or_default();
            return self.handle_non_success_response(
                candidate,
                paper,
                code,
                &final_url,
                els_status_header.as_deref(),
                cf_chal,
                retry_after.as_ref(),
                &body,
                unexpected_events,
            );
        }

        if let Some(len) = response.content_length() {
            if len > self.config.max_download_bytes {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::Rejected,
                    OutcomeStatus::VerifyRejected,
                    Some(200),
                    format!("content-length {len} exceeds limit"),
                    None,
                );
            }
        }

        let temp_dir = self.config.temp_dir();
        if let Err(error) = tokio::fs::create_dir_all(&temp_dir).await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(200),
                format!("cannot create temp directory: {error}"),
                None,
            );
        }
        let temp_path = temp_dir.join(format!("{}.part", Uuid::new_v4()));
        let mut guard = TempGuard::new(temp_path.clone());
        let mut file = match tokio::fs::File::create(&temp_path).await {
            Ok(f) => f,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A concurrent losing race arm's TempGuard::drop may have removed the
                // empty `.tmp` directory between `create_dir_all` and `File::create`.
                let _ = tokio::fs::create_dir_all(&temp_dir).await;
                match tokio::fs::File::create(&temp_path).await {
                    Ok(f) => f,
                    Err(retry_err) => {
                        return DownloadOutcome::simple_failure(
                            AttemptStatus::NetworkError,
                            OutcomeStatus::NetworkError,
                            Some(200),
                            format!("cannot create temp file: {retry_err}"),
                            None,
                        );
                    }
                }
            }
            Err(error) => {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::NetworkError,
                    OutcomeStatus::NetworkError,
                    Some(200),
                    format!("cannot create temp file: {error}"),
                    None,
                );
            }
        };

        let response_url = response.url().as_str().to_string();
        let content_disposition = response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let response_bytes_total = response.content_length();
        let paper_key = paper.key();
        let paper_doi = paper.doi.as_deref();
        let provider_label = candidate.provider.as_str();
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut last_progress_bytes = 0u64;
        let mut last_progress_at: Option<Instant> = None;
        let mut prefix: Vec<u8> = Vec::new();
        let mut header_checked = false;

        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(error) => {
                    let is_timeout = error.is_timeout();
                    let desc = describe_reqwest_error(error);
                    unexpected_events.push(("stream_read_error".to_string(), desc.clone()));
                    return DownloadOutcome::Failure {
                        status: if is_timeout {
                            AttemptStatus::Timeout
                        } else {
                            AttemptStatus::NetworkError
                        },
                        outcome: if is_timeout {
                            OutcomeStatus::Timeout
                        } else {
                            OutcomeStatus::NetworkError
                        },
                        http_status: Some(200),
                        reason: format!("stream error: {desc}"),
                        next_action: Some("retry_later".to_string()),
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
            };
            total = total.saturating_add(chunk.len() as u64);
            if total > self.config.max_download_bytes {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::Rejected,
                    OutcomeStatus::VerifyRejected,
                    Some(200),
                    "download exceeded size limit".to_string(),
                    None,
                );
            }
            if prefix.len() < 4096 {
                let want = 4096 - prefix.len();
                prefix.extend_from_slice(&chunk[..chunk.len().min(want)]);
            }
            if !header_checked && candidate.format == Format::Pdf && prefix.len() >= 5 {
                if !looks_like_pdf(&prefix) {
                    if looks_like_caj(&response_url, content_disposition.as_deref(), &prefix) {
                        unexpected_events.push((
                            "caj_format_detected".to_string(),
                            format!("{host} returned CAJ format (never renamed to PDF)"),
                        ));
                        return DownloadOutcome::Failure {
                            status: AttemptStatus::Rejected,
                            outcome: OutcomeStatus::Unsupported,
                            http_status: Some(200),
                            reason: "CNKI CAJ format returned; keeping .caj boundary (never renamed to .pdf)".to_string(),
                            next_action: Some("select_pdf_version".to_string()),
                            unexpected_events,
                            confirmed_not_entitled: false,
                            webvpn_egress_blocked_host: None,
                            manual_opportunity: None,
                        };
                    }
                    if is_pmc_pow_page(&prefix) {
                        if allow_pow_retry {
                            if let Some((name, value)) = crate::http::solve_pmc_pow_cookie(&prefix)
                            {
                                if let Ok(parsed) = url::Url::parse(&response_url) {
                                    self.cookie_jar
                                        .add_cookie_str(&format!("{name}={value}"), &parsed);
                                    unexpected_events
                                        .push(("pmc_pow_solved".to_string(), host.clone()));
                                    return Box::pin(
                                        self.download_inner_with_pow(candidate, paper, false),
                                    )
                                    .await;
                                }
                            }
                        }
                        unexpected_events.push(("pmc_pow_interstitial".to_string(), host.clone()));
                        return DownloadOutcome::Failure {
                            status: AttemptStatus::Blocked,
                            outcome: OutcomeStatus::Challenge,
                            http_status: Some(200),
                            reason: "PMC proof-of-work download page instead of PDF".to_string(),
                            next_action: Some("retry_later".to_string()),
                            unexpected_events,
                            confirmed_not_entitled: false,
                            webvpn_egress_blocked_host: None,
                            manual_opportunity: None,
                        };
                    }
                    if challenge_markers(&prefix) {
                        return self.challenge_failure(
                            &host,
                            &response_url,
                            pub_id,
                            candidate.provider,
                            Some(200),
                            "challenge page",
                            unexpected_events,
                        );
                    }
                    unexpected_events.push((
                        "unexpected_non_pdf".to_string(),
                        format!("{host} returned non-PDF payload"),
                    ));
                    return DownloadOutcome::Failure {
                        status: AttemptStatus::Rejected,
                        outcome: OutcomeStatus::VerifyRejected,
                        http_status: Some(200),
                        reason: "response is not a PDF (missing %PDF- magic)".to_string(),
                        next_action: None,
                        unexpected_events,
                        confirmed_not_entitled: false,
                        webvpn_egress_blocked_host: None,
                        manual_opportunity: None,
                    };
                }
                header_checked = true;
            }
            if let Err(error) = file.write_all(&chunk).await {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::NetworkError,
                    OutcomeStatus::NetworkError,
                    Some(200),
                    format!("write failed: {error}"),
                    None,
                );
            }
            hasher.update(&chunk);
            let now = Instant::now();
            let should_emit = match last_progress_at {
                None => true,
                Some(prev) => {
                    now.duration_since(prev) >= Duration::from_millis(100)
                        || total.saturating_sub(last_progress_bytes) >= 64 * 1024
                }
            };
            if should_emit {
                self.events.download_progress(
                    &paper_key,
                    paper_doi,
                    Some(provider_label),
                    total,
                    response_bytes_total,
                );
                last_progress_bytes = total;
                last_progress_at = Some(now);
            }
        }
        if total > 0 && last_progress_bytes != total {
            self.events.download_progress(
                &paper_key,
                paper_doi,
                Some(provider_label),
                total,
                response_bytes_total.or(Some(total)),
            );
        }

        if let Err(error) = file.flush().await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(200),
                format!("flush failed: {error}"),
                None,
            );
        }
        drop(file);

        if total == 0 {
            return DownloadOutcome::simple_failure(
                AttemptStatus::Rejected,
                OutcomeStatus::VerifyRejected,
                Some(200),
                "empty response".to_string(),
                None,
            );
        }
        if candidate.format == Format::Pdf && !looks_like_pdf(&prefix) {
            return DownloadOutcome::simple_failure(
                AttemptStatus::Rejected,
                OutcomeStatus::VerifyRejected,
                Some(200),
                "response is not a PDF".to_string(),
                None,
            );
        }

        let verify_path = temp_path.clone();
        let verify_paper = paper.clone();
        let source_url = candidate.url.clone();
        let format = candidate.format;
        let _verify_permit = self.verify_sem.acquire().await;
        let mut verification = tokio::task::spawn_blocking(move || match format {
            Format::Pdf => {
                verify::verify_pdf_with_source_url(&verify_path, &verify_paper, Some(&source_url))
            }
            Format::JatsXml => verify::verify_jats_xml(&verify_path, &verify_paper),
            Format::Html => verify::verify_html(&verify_path, &verify_paper),
        })
        .await
        .unwrap_or_else(|error| Verification {
            ok: false,
            reason: format!("verification task failed: {error}"),
            pages: 0,
            title_match: None,
            has_text: false,
        });

        if !verification.ok
            && matches!(candidate.format, Format::Pdf | Format::JatsXml)
            && verification.reason == "expected identifier required"
        {
            if let Some(title) = self.lookup_title_for_verification(paper).await {
                let mut retry_paper = paper.clone();
                retry_paper.title = Some(title);
                let retry_path = temp_path.clone();
                let retry_source = candidate.url.clone();
                let retry_fmt = candidate.format;
                let retry = tokio::task::spawn_blocking(move || match retry_fmt {
                    Format::Pdf => verify::verify_pdf_with_source_url(
                        &retry_path,
                        &retry_paper,
                        Some(&retry_source),
                    ),
                    Format::JatsXml => verify::verify_jats_xml(&retry_path, &retry_paper),
                    Format::Html => verify::verify_html(&retry_path, &retry_paper),
                })
                .await
                .unwrap_or_else(|error| Verification {
                    ok: false,
                    reason: format!("verification task failed: {error}"),
                    pages: 0,
                    title_match: None,
                    has_text: false,
                });
                if retry.ok {
                    verification = retry;
                }
            }
        }

        if !verification.ok {
            let (attempt_status, outcome, next_action, confirmed_not_entitled) =
                classify_verification_failure(
                    candidate.format,
                    &verification.reason,
                    Some(&prefix),
                );
            unexpected_events.push((
                if outcome == OutcomeStatus::VerifyRejected {
                    "verify_rejected"
                } else {
                    "verify_classified_access_wall"
                }
                .to_string(),
                verification.reason.clone(),
            ));
            return DownloadOutcome::Failure {
                status: attempt_status,
                outcome,
                http_status: Some(200),
                reason: verification.reason.clone(),
                next_action,
                unexpected_events,
                confirmed_not_entitled,
                webvpn_egress_blocked_host: None,
                manual_opportunity: None,
            };
        }

        let final_path = self.resolve_output_path(paper, candidate.format);
        if let Some(parent) = final_path.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::NetworkError,
                    OutcomeStatus::NetworkError,
                    Some(200),
                    format!("cannot create output directory: {error}"),
                    None,
                );
            }
        }
        if let Err(error) = tokio::fs::rename(&temp_path, &final_path).await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(200),
                format!("cannot finalize output file: {error}"),
                None,
            );
        }
        guard.defuse();
        let _ = std::fs::remove_dir(&temp_dir);

        let sha256 = hex::encode(hasher.finalize());
        let mtime_ns = tokio::fs::metadata(&final_path)
            .await
            .ok()
            .and_then(|meta| modified_ns(&meta))
            .unwrap_or(0);
        let _ = self.ledger.put_local_cache(
            &paper.key(),
            candidate.format,
            &final_path,
            total,
            mtime_ns,
            &sha256,
            candidate.version,
            &verification,
        );
        let artifact = Artifact {
            path: final_path,
            sha256,
            bytes: total,
            format: candidate.format,
            version: candidate.version,
            source: candidate.provider,
            verification,
        };
        DownloadOutcome::Success {
            artifact,
            unexpected_events,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_non_success_response(
        &self,
        candidate: &Candidate,
        paper: &PaperRef,
        code: u16,
        final_url: &str,
        els_status_header: Option<&str>,
        cf_mitigated_challenge: bool,
        retry_after: Option<&reqwest::header::HeaderValue>,
        body: &[u8],
        mut unexpected_events: Vec<(String, String)>,
    ) -> DownloadOutcome {
        let response_host = host_from_url(final_url).unwrap_or_else(|| "unknown".to_string());
        let pub_id = classify_publisher(paper.doi.as_deref(), Some(final_url));
        let webvpn_host = self.institution.webvpn_host();

        let decision = classify_http_failure(
            candidate.provider,
            pub_id,
            code,
            final_url,
            els_status_header,
            cf_mitigated_challenge,
            body,
            Some(webvpn_host),
        );

        match decision {
            AccessDecision::PmcPowInterstitial => {
                unexpected_events.push(("pmc_pow_interstitial".to_string(), response_host));
                DownloadOutcome::Failure {
                    status: AttemptStatus::Blocked,
                    outcome: OutcomeStatus::Challenge,
                    http_status: Some(code),
                    reason: "PMC proof-of-work download page instead of PDF".to_string(),
                    next_action: Some("retry_later".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                }
            }
            AccessDecision::WebVpnEgressBlocked { reason } => {
                // CRITICAL: NEVER poison the WebVPN gateway host or mark WebVPN expired!
                unexpected_events.push((
                    "http_406_webvpn_egress_blocked".to_string(),
                    format!("{} ({})", pub_id.as_str(), code),
                ));
                self.institution
                    .mark_session_valid("publisher blocked WebVPN egress IP (HTTP 406)");
                let upstream_host = paper
                    .doi
                    .as_deref()
                    .map(|d| {
                        classify_publisher(Some(d), Some(final_url))
                            .as_str()
                            .to_string()
                    })
                    .unwrap_or_else(|| response_host.clone());
                DownloadOutcome::Failure {
                    status: AttemptStatus::Blocked,
                    outcome: OutcomeStatus::BlockedByHost,
                    http_status: Some(code),
                    reason,
                    next_action: Some("direct_or_login".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: Some(upstream_host),
                    manual_opportunity: None,
                }
            }
            AccessDecision::EgressNotInstitutional { reason } => {
                unexpected_events.push((
                    "egress_not_institutional".to_string(),
                    format!("{} ({})", pub_id.as_str(), code),
                ));
                let unlock_url =
                    linkinghub_to_sciencedirect(final_url).unwrap_or_else(|| final_url.to_string());
                DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: Some(code),
                    reason,
                    next_action: Some("check_campus_network".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: Some(build_manual_opportunity(
                        &unlock_url,
                        pub_id,
                        "publisher_sso",
                        ManualUnlockKind::PublisherSso,
                        "egress IP is off-campus; check proxy/VPN or unlock via campus WebVPN/CARSI",
                    )),
                }
            }
            AccessDecision::RateLimited { reason } => {
                let wait = parse_retry_after(retry_after);
                let cooldown = Duration::from_secs(wait.unwrap_or(60).clamp(1, 3600));
                let block_reason = format!("HTTP {code}");
                if !response_host.eq_ignore_ascii_case(webvpn_host) {
                    self.limiter
                        .record_rate_limit(&response_host, wait.map(Duration::from_secs));
                    let tripped = self
                        .limiter
                        .record_host_block(&response_host, &block_reason);
                    if tripped {
                        unexpected_events.push((
                            "host_circuit_breaker_tripped".to_string(),
                            response_host.clone(),
                        ));
                    }
                    self.block_host_with_events(&response_host, pub_id, cooldown, &block_reason);
                    let _ = self.ledger.set_cooldown(
                        &response_host,
                        cooldown_deadline_secs(cooldown.as_secs()),
                        &block_reason,
                    );
                }
                unexpected_events.push((format!("http_{code}_rate_limited"), response_host));
                DownloadOutcome::Failure {
                    status: AttemptStatus::RateLimited,
                    outcome: OutcomeStatus::RateLimited,
                    http_status: Some(code),
                    reason,
                    next_action: Some("retry_later".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                }
            }
            AccessDecision::Challenge {
                reason,
                solvable_manually,
            } => {
                let mut out = self.challenge_failure(
                    &response_host,
                    final_url,
                    pub_id,
                    candidate.provider,
                    Some(code),
                    &reason,
                    unexpected_events,
                );
                if let DownloadOutcome::Failure {
                    ref mut manual_opportunity,
                    ..
                } = out
                {
                    if !solvable_manually {
                        *manual_opportunity = None;
                    }
                }
                out
            }
            AccessDecision::NeedsLogin {
                channel,
                reason,
                solvable_manually,
                is_js_redirect,
            } => {
                if channel == "webvpn" {
                    self.institution
                        .mark_session_expired(paper.doi.as_deref(), &reason);
                }
                if is_js_redirect {
                    unexpected_events.push(("js_redirect_detected".to_string(), response_host));
                } else {
                    unexpected_events.push((format!("http_{code}_needs_login"), response_host));
                }
                let unlock_url = if channel == "webvpn" {
                    self.institution.login_url()
                } else {
                    linkinghub_to_sciencedirect(final_url).unwrap_or_else(|| final_url.to_string())
                };
                let opp = solvable_manually.then(|| {
                    if channel == "webvpn" {
                        ManualOpportunity {
                            url: unlock_url,
                            publisher: pub_id,
                            channel: "webvpn".to_string(),
                            kind: ManualUnlockKind::WebVpnLogin,
                            reason: reason.clone(),
                            scope: format!("webvpn:{}", self.institution.school_id()),
                            scope_domains: vec![webvpn_host.to_string()],
                        }
                    } else {
                        build_manual_opportunity(
                            &unlock_url,
                            pub_id,
                            &channel,
                            ManualUnlockKind::PublisherSso,
                            &reason,
                        )
                    }
                });
                DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: OutcomeStatus::NeedsLogin,
                    http_status: Some(code),
                    reason,
                    next_action: Some("login".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: opp,
                }
            }
            AccessDecision::NotEntitled {
                reason,
                next_action,
            } => {
                let confirmed = next_action != "configure_tdm_key";
                if confirmed {
                    unexpected_events.push((
                        "confirmed_not_entitled".to_string(),
                        format!("{}: HTTP {code}", pub_id.as_str()),
                    ));
                }
                DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: OutcomeStatus::NotEntitled,
                    http_status: Some(code),
                    reason,
                    next_action: Some(next_action.to_string()),
                    unexpected_events,
                    confirmed_not_entitled: confirmed,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                }
            }
            AccessDecision::NotFound { reason } => DownloadOutcome::Failure {
                status: AttemptStatus::HttpError,
                outcome: OutcomeStatus::NoOaVersion,
                http_status: Some(code),
                reason,
                next_action: Some("retry_later".to_string()),
                unexpected_events,
                confirmed_not_entitled: false,
                webvpn_egress_blocked_host: None,
                manual_opportunity: None,
            },
            AccessDecision::OtherHttpError { reason } => {
                unexpected_events.push((format!("http_{code}_error"), response_host));
                DownloadOutcome::Failure {
                    status: AttemptStatus::HttpError,
                    outcome: if code == 403 {
                        OutcomeStatus::NoOaVersion
                    } else {
                        OutcomeStatus::VerifyRejected
                    },
                    http_status: Some(code),
                    reason,
                    next_action: Some("retry_later".to_string()),
                    unexpected_events,
                    confirmed_not_entitled: false,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                }
            }
        }
    }

    async fn download_browser_inner(
        &self,
        candidate: &Candidate,
        paper: &PaperRef,
    ) -> DownloadOutcome {
        match self
            .browser_manager
            .fetch_document_with_opens(&candidate.url)
            .await
        {
            Ok((doc, _opens)) => {
                self.institution.sync_vault_into_jar();
                self.verify_and_save_browser_document(paper, doc, candidate.provider)
                    .await
            }
            Err(error) => {
                let message = error.to_string();
                let lower = message.to_ascii_lowercase();
                let (status, outcome, next_action) = if lower.contains("not entitled") {
                    (
                        AttemptStatus::Rejected,
                        OutcomeStatus::NotEntitled,
                        Some("request_author".to_string()),
                    )
                } else if lower.contains("login")
                    || lower.contains("401")
                    || lower.contains("403")
                    || lower.contains("sso")
                {
                    (
                        AttemptStatus::HttpError,
                        OutcomeStatus::NeedsLogin,
                        Some("login".to_string()),
                    )
                } else if lower.contains("challenge") || lower.contains("captcha") {
                    (
                        AttemptStatus::Blocked,
                        OutcomeStatus::BlockedByHost,
                        Some("retry_later".to_string()),
                    )
                } else {
                    (
                        AttemptStatus::NetworkError,
                        OutcomeStatus::NetworkError,
                        Some("retry_later".to_string()),
                    )
                };
                DownloadOutcome::Failure {
                    status,
                    outcome,
                    http_status: Some(200),
                    reason: format!("browser fetch: {message}"),
                    next_action,
                    unexpected_events: vec![("browser_fetch_error".to_string(), message)],
                    confirmed_not_entitled: outcome == OutcomeStatus::NotEntitled,
                    webvpn_egress_blocked_host: None,
                    manual_opportunity: None,
                }
            }
        }
    }

    async fn verify_and_save_browser_document(
        &self,
        paper: &PaperRef,
        doc: BrowserDocument,
        source: ProviderId,
    ) -> DownloadOutcome {
        self.persist_browser_cookies(paper, &doc);
        if doc.bytes.len() as u64 > self.config.max_download_bytes {
            return DownloadOutcome::simple_failure(
                AttemptStatus::Rejected,
                OutcomeStatus::VerifyRejected,
                Some(200),
                "browser document exceeds download size limit".into(),
                None,
            );
        }
        match doc.format {
            Format::Pdf => {
                if !looks_like_pdf(&doc.bytes) {
                    return DownloadOutcome::simple_failure(
                        AttemptStatus::Rejected,
                        OutcomeStatus::VerifyRejected,
                        Some(200),
                        "browser response is not a PDF".into(),
                        None,
                    );
                }
                self.save_verified_bytes(
                    paper,
                    doc.bytes,
                    Format::Pdf,
                    source,
                    None,
                    200,
                    Vec::new(),
                )
                .await
            }
            Format::Html => {
                self.save_html_artifact(paper, doc.bytes, source, None, 200, Vec::new())
                    .await
            }
            Format::JatsXml => {
                self.save_verified_bytes(
                    paper,
                    doc.bytes,
                    Format::JatsXml,
                    source,
                    None,
                    200,
                    Vec::new(),
                )
                .await
            }
        }
    }

    async fn save_html_artifact(
        &self,
        paper: &PaperRef,
        html: Vec<u8>,
        source: ProviderId,
        version: Option<Version>,
        http_status: u16,
        unexpected_events: Vec<(String, String)>,
    ) -> DownloadOutcome {
        self.save_verified_bytes(
            paper,
            html,
            Format::Html,
            source,
            version,
            http_status,
            unexpected_events,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn save_verified_bytes(
        &self,
        paper: &PaperRef,
        bytes: Vec<u8>,
        format: Format,
        source: ProviderId,
        version: Option<Version>,
        http_status: u16,
        mut unexpected_events: Vec<(String, String)>,
    ) -> DownloadOutcome {
        let temp_dir = self.config.temp_dir();
        if let Err(error) = tokio::fs::create_dir_all(&temp_dir).await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(http_status),
                format!("cannot create temp directory: {error}"),
                None,
            );
        }
        let temp_path = temp_dir.join(format!("{}.part", Uuid::new_v4()));
        let mut guard = TempGuard::new(temp_path.clone());
        if let Err(error) = tokio::fs::write(&temp_path, &bytes).await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(http_status),
                format!("cannot write temp file: {error}"),
                None,
            );
        }
        let verify_path = temp_path.clone();
        let verify_paper = paper.clone();
        let _verify_permit = self.verify_sem.acquire().await;
        let verification = tokio::task::spawn_blocking(move || match format {
            Format::Pdf => verify::verify_pdf(&verify_path, &verify_paper),
            Format::JatsXml => verify::verify_jats_xml(&verify_path, &verify_paper),
            Format::Html => verify::verify_html(&verify_path, &verify_paper),
        })
        .await
        .unwrap_or_else(|error| Verification {
            ok: false,
            reason: format!("verification task failed: {error}"),
            pages: 0,
            title_match: None,
            has_text: false,
        });
        if !verification.ok {
            let (attempt_status, outcome, next_action, confirmed_not_entitled) =
                classify_verification_failure(format, &verification.reason, Some(&bytes));
            unexpected_events.push((
                if outcome == OutcomeStatus::VerifyRejected {
                    "verify_rejected"
                } else {
                    "verify_classified_access_wall"
                }
                .to_string(),
                verification.reason.clone(),
            ));
            return DownloadOutcome::Failure {
                status: attempt_status,
                outcome,
                http_status: Some(http_status),
                reason: verification.reason.clone(),
                next_action,
                unexpected_events,
                confirmed_not_entitled,
                webvpn_egress_blocked_host: None,
                manual_opportunity: None,
            };
        }

        let final_path = self.resolve_output_path(paper, format);
        if let Some(parent) = final_path.parent() {
            if let Err(error) = tokio::fs::create_dir_all(parent).await {
                return DownloadOutcome::simple_failure(
                    AttemptStatus::NetworkError,
                    OutcomeStatus::NetworkError,
                    Some(http_status),
                    format!("cannot create output directory: {error}"),
                    None,
                );
            }
        }
        if let Err(error) = tokio::fs::rename(&temp_path, &final_path).await {
            return DownloadOutcome::simple_failure(
                AttemptStatus::NetworkError,
                OutcomeStatus::NetworkError,
                Some(http_status),
                format!("cannot finalize output: {error}"),
                None,
            );
        }
        guard.defuse();
        let _ = std::fs::remove_dir(&temp_dir);

        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let sha256 = hex::encode(hasher.finalize());
        let bytes_len = bytes.len() as u64;
        let mtime_ns = tokio::fs::metadata(&final_path)
            .await
            .ok()
            .and_then(|meta| modified_ns(&meta))
            .unwrap_or(0);
        let _ = self.ledger.put_local_cache(
            &paper.key(),
            format,
            &final_path,
            bytes_len,
            mtime_ns,
            &sha256,
            version,
            &verification,
        );
        DownloadOutcome::Success {
            artifact: Artifact {
                path: final_path,
                sha256,
                bytes: bytes_len,
                format,
                version,
                source,
                verification,
            },
            unexpected_events,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn challenge_failure(
        &self,
        host: &str,
        url: &str,
        pub_id: PublisherId,
        provider: ProviderId,
        http_status: Option<u16>,
        context: &str,
        mut unexpected_events: Vec<(String, String)>,
    ) -> DownloadOutcome {
        if host.ends_with("ncbi.nlm.nih.gov") {
            unexpected_events.push(("ncbi_challenge_page".to_string(), host.to_string()));
            return DownloadOutcome::Failure {
                status: AttemptStatus::Blocked,
                outcome: OutcomeStatus::Challenge,
                http_status,
                reason: format!("NCBI challenge page instead of PDF from {host} ({context})"),
                next_action: Some("retry_later".to_string()),
                unexpected_events,
                confirmed_not_entitled: false,
                webvpn_egress_blocked_host: None,
                manual_opportunity: None,
            };
        }
        if host == "hdl.handle.net" || host == "doi.org" || host == "dx.doi.org" {
            unexpected_events.push(("redirector_challenge".to_string(), host.to_string()));
            return DownloadOutcome::Failure {
                status: AttemptStatus::Blocked,
                outcome: OutcomeStatus::Challenge,
                http_status,
                reason: format!("redirector challenge page from {host} ({context})"),
                next_action: Some("retry_later".to_string()),
                unexpected_events,
                confirmed_not_entitled: false,
                webvpn_egress_blocked_host: None,
                manual_opportunity: None,
            };
        }

        // CRITICAL: Never poison the WebVPN gateway host when one publisher challenges!
        let is_webvpn_gateway = host.eq_ignore_ascii_case(self.institution.webvpn_host())
            || provider == ProviderId::InstitutionWebVpn;
        let policy = policy_for(pub_id);
        if !is_webvpn_gateway && policy.host_cooldown_on_challenge_secs > 0 {
            let tripped = self
                .limiter
                .record_host_block(host, "challenge page returned");
            if tripped {
                unexpected_events
                    .push(("host_circuit_breaker_tripped".to_string(), host.to_string()));
            }
            let cooldown = Duration::from_secs(policy.host_cooldown_on_challenge_secs);
            self.block_host_with_events(host, pub_id, cooldown, "challenge page returned");
            let _ = self.ledger.set_cooldown(
                host,
                cooldown_deadline_secs(cooldown.as_secs()),
                "challenge page returned",
            );
        }
        unexpected_events.push((
            match http_status {
                Some(code) => format!("http_{code}_challenge"),
                None => "challenge_interstitial".to_string(),
            },
            host.to_string(),
        ));
        let opp = policy.supports_one_shot_browser_unlock.then(|| {
            build_manual_opportunity(
                url,
                pub_id,
                "challenge",
                ManualUnlockKind::Challenge,
                &format!(
                    "{} returned verification challenge on {host}",
                    pub_id.display_name()
                ),
            )
        });
        DownloadOutcome::Failure {
            status: AttemptStatus::Blocked,
            outcome: OutcomeStatus::BlockedByHost,
            http_status,
            reason: format!("challenge page instead of PDF from {host}"),
            next_action: Some("retry_later".to_string()),
            unexpected_events,
            confirmed_not_entitled: false,
            webvpn_egress_blocked_host: None,
            manual_opportunity: opp,
        }
    }

    async fn local_artifact(&self, paper: &PaperRef) -> Option<Artifact> {
        let key = paper.key();
        for (format, extension) in [
            (Format::Pdf, "pdf"),
            (Format::JatsXml, "xml"),
            (Format::Html, "html"),
        ] {
            let mut path = self.config.output_path(paper);
            if extension == "pdf"
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".rendered.pdf"))
            {
                continue;
            }
            if extension != "pdf" {
                path.set_extension(extension);
            }
            let metadata = match tokio::fs::metadata(&path).await {
                Ok(meta) if meta.is_file() => meta,
                _ => continue,
            };
            let size = metadata.len();
            let mtime_ns = modified_ns(&metadata).unwrap_or(0);
            let path_string = path.to_string_lossy().to_string();
            if let Ok(Some(entry)) = self.ledger.get_local_cache(&key, format) {
                if entry.path == path_string
                    && entry.size == size
                    && entry.mtime_ns == mtime_ns
                    && entry.verification.ok
                {
                    return Some(Artifact {
                        path,
                        sha256: entry.sha256,
                        bytes: size,
                        format,
                        version: entry.version,
                        source: ProviderId::Local,
                        verification: entry.verification,
                    });
                }
            }
            let bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            let verify_paper = paper.clone();
            let computed = tokio::task::spawn_blocking(move || {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let verification = match format {
                    Format::Pdf => verify::verify_pdf_bytes(&bytes, &verify_paper),
                    Format::JatsXml => verify::verify_jats_xml_bytes(&bytes, &verify_paper),
                    Format::Html => verify::verify_html_bytes(&bytes, &verify_paper),
                };
                (
                    verification,
                    hex::encode(hasher.finalize()),
                    bytes.len() as u64,
                )
            })
            .await
            .ok()?;
            let (verification, sha256, bytes_len) = computed;
            if !verification.ok {
                continue;
            }
            let _ = self.ledger.put_local_cache(
                &key,
                format,
                &path,
                size,
                mtime_ns,
                &sha256,
                None,
                &verification,
            );
            return Some(Artifact {
                path,
                sha256,
                bytes: bytes_len,
                format,
                version: None,
                source: ProviderId::Local,
                verification,
            });
        }
        None
    }

    fn record_attempt(&self, job_id: &str, paper: &PaperRef, attempt: &Attempt) {
        if let Err(error) = self.ledger.record_attempt(job_id, &paper.key(), attempt) {
            tracing::warn!(%error, "ledger record_attempt failed");
        }
    }

    fn record_result(&self, job_id: &str, paper: &PaperRef, result: &PaperResult) {
        if let Err(error) = self.ledger.record_result(job_id, paper, result) {
            tracing::warn!(%error, "ledger record_result failed");
        }
        let status_str = Some(result.status.as_str().to_string());
        self.events.paper_status(
            paper.key(),
            paper.doi.clone(),
            "done",
            status_str,
            result.source.map(|p| p.as_str().to_string()),
            result
                .artifact
                .as_ref()
                .map(|a| a.path.display().to_string()),
            result.message.clone(),
            Some(result.elapsed_ms),
        );
        self.events.task_completed(
            &paper.key(),
            paper.doi.as_deref(),
            result.status,
            result.telemetry.clone(),
        );
    }

    fn block_host_with_events(
        &self,
        host: &str,
        pub_id: PublisherId,
        cooldown: Duration,
        reason: &str,
    ) {
        self.limiter.block_host(host, cooldown, reason);
        let until_secs = cooldown_deadline_secs(cooldown.as_secs()).max(0) as u64;
        let until_ms = until_secs.saturating_mul(1000);
        self.events.host_blocked(host, until_ms, reason);
        self.events.host_cooldown(
            host,
            Some(pub_id.as_str()),
            Some("direct"),
            until_ms,
            reason,
            true,
        );
        let events = self.events.clone();
        let host = host.to_string();
        let pub_str = pub_id.as_str().to_string();
        tokio::spawn(async move {
            tokio::time::sleep(cooldown).await;
            events.host_unblocked(&host, until_ms);
            events.host_cooldown(
                &host,
                Some(&pub_str),
                Some("direct"),
                until_ms,
                "expired",
                false,
            );
        });
    }
}

fn failure_is_solvable_manual(status: OutcomeStatus, publisher: PublisherId) -> bool {
    matches!(
        status,
        OutcomeStatus::NeedsLogin
            | OutcomeStatus::ManualRequired
            | OutcomeStatus::Challenge
            | OutcomeStatus::BlockedByHost
            | OutcomeStatus::ManualTimeout
    ) && crate::providers::publishers::policy_for(publisher).supports_one_shot_browser_unlock
}

fn build_manual_opportunity(
    url: &str,
    publisher: PublisherId,
    channel: &str,
    kind: ManualUnlockKind,
    reason: &str,
) -> ManualOpportunity {
    let host = host_from_url(url);
    let scope = format!("publisher:{}", publisher.as_str());
    ManualOpportunity {
        url: url.to_string(),
        publisher,
        channel: channel.to_string(),
        kind,
        reason: reason.to_string(),
        scope,
        scope_domains: host.into_iter().collect(),
    }
}

fn enrich_paper_from_metadata(paper: &mut PaperRef, meta: &ResolvedPaperMetadata) {
    if paper.doi.is_none() {
        paper.doi = meta.doi.clone();
    }
    if paper.pmid.is_none() {
        paper.pmid = meta.pmid.clone();
    }
    if paper.pmcid.is_none() {
        paper.pmcid = meta.pmcid.clone();
    }
    if paper.arxiv_id.is_none() {
        paper.arxiv_id = meta.arxiv_id.clone();
    }
    if paper.title.is_none() {
        paper.title = meta.title.clone();
    }
    if paper.year.is_none() {
        paper.year = meta.year;
    }
}

fn to_domain_job_summary(s: &StateJobSummary) -> JobSummary {
    JobSummary {
        job_id: s.job_id.clone(),
        name: Some(s.name.clone()),
        state: s.state.as_str().to_string(),
        total: s.total,
        counts: s.counts.clone(),
        completed: s.completed_count,
        failed: s.failed_count,
        papers_per_sec: s.papers_per_sec,
        eta_ms: s.eta_ms,
        updated_at_ms: s.updated_at_ms,
    }
}

fn populate_failure_diagnostics(result: &mut PaperResult) {
    if result.status.is_success() {
        return;
    }
    let msg_lower = result.message.as_deref().unwrap_or("").to_ascii_lowercase();
    let is_unsupported_input = result.status == OutcomeStatus::Unsupported
        && !(msg_lower.contains("not entitled")
            || msg_lower.contains("not subscribed")
            || msg_lower.contains("does not have access"));
    result.manual_download = if is_unsupported_input {
        None
    } else {
        Some(build_manual_download_guide(result))
    };
    result.source_failures = result
        .attempts
        .iter()
        .filter(|a| a.status != AttemptStatus::Success && a.status != AttemptStatus::Cancelled)
        .map(|a| SourceFailure {
            provider: a.provider.as_str().to_string(),
            stage: Some("download".to_string()),
            error_type: if a.reason.starts_with("auth_expired:") {
                "auth_expired".to_string()
            } else {
                format!("{:?}", a.status).to_ascii_lowercase()
            },
            http_status: a.http_status,
            reason: a.reason.clone(),
            next_action: result.next_action.clone(),
        })
        .collect();
    result.agent_hint = Some(match result.status {
        OutcomeStatus::NotEntitled => {
            "Confirmed NOT_ENTITLED: do NOT retry or trigger manual login; suggest ILL or author request."
                .to_string()
        }
        OutcomeStatus::NotFound => {
            "Confirmed NOT_FOUND: identifier was not found in Crossref, OpenAlex, PubMed, or the DOI handle registry; ask the user to verify the DOI/PMID and do not retry."
                .to_string()
        }
        OutcomeStatus::Unsupported => {
            "Unrecognized or unsupported paper identifier; supply a valid DOI, PMID, PMCID, arXiv ID, or exact paper title."
                .to_string()
        }
        OutcomeStatus::NeedsLogin | OutcomeStatus::ManualRequired | OutcomeStatus::Challenge => {
            "Solvable via one-shot manual unlock (trigger_manual_unlock) using the user's real browser."
                .to_string()
        }
        OutcomeStatus::ManualTimeout => {
            "One-shot manual unlock timed out; user may retry unlock when ready.".to_string()
        }
        OutcomeStatus::NetworkError | OutcomeStatus::Timeout | OutcomeStatus::RateLimited => {
            "Transient network/rate-limit issue; retry later or try alternate campus/WebVPN route."
                .to_string()
        }
        OutcomeStatus::BlockedByHost => {
            if msg_lower.contains("cooldown") {
                "Host/API is cooling down after rate limiting; this is NOT a human verification task. Wait and retry later."
                    .to_string()
            } else {
                "Host temporarily blocked direct requests; check manual guidance or retry later."
                    .to_string()
            }
        }
        _ => "Check DOI/title metadata or try institutional access / OA search.".to_string(),
    });
}

/// Map a verification rejection to the true semantic `OutcomeStatus`.
///
/// When HTML verification rejects a page specifically because it is a login/SSO
/// wall, confirmed paywall, or anti-bot challenge page, classify it as
/// `NeedsLogin` / `NotEntitled` / `Challenge` rather than `VerifyRejected` so
/// downstream status and `manual_download.reason_kind` never disagree.
fn classify_verification_failure(
    format: Format,
    reason: &str,
    raw_bytes: Option<&[u8]>,
) -> (AttemptStatus, OutcomeStatus, Option<String>, bool) {
    if format == Format::Html {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("login or paywall teaser") {
            if raw_bytes.is_some_and(is_confirmed_not_entitled_html) {
                return (
                    AttemptStatus::Rejected,
                    OutcomeStatus::NotEntitled,
                    Some("request_author".to_string()),
                    true,
                );
            }
            return (
                AttemptStatus::HttpError,
                OutcomeStatus::NeedsLogin,
                Some("login".to_string()),
                false,
            );
        }
        if lower.contains("browser verification page")
            || lower.contains("challenge or access-denied page")
        {
            return (
                AttemptStatus::Blocked,
                OutcomeStatus::Challenge,
                Some("login".to_string()),
                false,
            );
        }
    }
    (
        AttemptStatus::Rejected,
        OutcomeStatus::VerifyRejected,
        None,
        false,
    )
}

fn build_manual_download_guide(result: &PaperResult) -> ManualDownloadGuide {
    let publisher = classify_publisher(result.doi.as_deref(), None);
    let is_not_found = result.status == OutcomeStatus::NotFound;
    let open_url = if is_not_found {
        // Never direct the user to open a non-existent DOI URL as if it were downloadable.
        String::new()
    } else if let Some(doi) = result.doi.as_deref() {
        format!("https://doi.org/{doi}")
    } else if let Some(input) = result
        .input
        .as_deref()
        .filter(|v| v.starts_with("http://") || v.starts_with("https://"))
    {
        input.to_string()
    } else if let Some(pmcid) = result.pmcid.as_deref() {
        format!("https://pmc.ncbi.nlm.nih.gov/articles/{pmcid}/")
    } else if let Some(pmid) = result.pmid.as_deref() {
        format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/")
    } else if let Some(arxiv) = result.arxiv_id.as_deref() {
        format!("https://arxiv.org/abs/{arxiv}")
    } else {
        String::new()
    };
    let mut alternate_urls = Vec::new();
    if !is_not_found {
        if let Some(doi) = result.doi.as_deref() {
            for (url, _, _) in publisher_fast_urls(publisher, doi, None) {
                if !alternate_urls.contains(&url) && url != open_url {
                    alternate_urls.push(url);
                }
            }
        }
        if let Some(pmcid) = result.pmcid.as_deref() {
            let pmc_url = format!("https://pmc.ncbi.nlm.nih.gov/articles/{pmcid}/");
            if !alternate_urls.contains(&pmc_url) && pmc_url != open_url {
                alternate_urls.push(pmc_url);
            }
        }
        if let Some(pmid) = result.pmid.as_deref() {
            let pubmed_url = format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/");
            if !alternate_urls.contains(&pubmed_url) && pubmed_url != open_url {
                alternate_urls.push(pubmed_url);
            }
        }
    }
    let msg = result.message.clone().unwrap_or_default();
    let msg_lower = msg.to_ascii_lowercase();
    let is_host_cooldown = msg_lower.contains("cooldown")
        && (msg_lower.contains("host ")
            || msg_lower.contains("rate")
            || msg_lower.contains("api ")
            || result.attempts.iter().any(|a| {
                a.provider != ProviderId::Browser
                    && matches!(
                        a.status,
                        AttemptStatus::Blocked | AttemptStatus::RateLimited
                    )
            }));
    // Anchor `reason_kind` strictly on `result.status` first so status and
    // `manual_download.reason_kind` can NEVER disagree (for example,
    // `VERIFY_REJECTED` must always map to `"verification_rejected"`, never
    // `"login_required"`).
    let reason_kind = match result.status {
        OutcomeStatus::NotEntitled => "not_subscribed",
        OutcomeStatus::NotFound => "not_found",
        OutcomeStatus::NeedsLogin => "login_required",
        OutcomeStatus::ManualRequired => {
            if msg_lower.contains("proof-of-work")
                || msg_lower.contains("challenge")
                || msg_lower.contains("captcha")
            {
                "anti_bot_challenge"
            } else if msg_lower.contains("login") || msg_lower.contains("sso") {
                "login_required"
            } else {
                "manual_required"
            }
        }
        OutcomeStatus::ManualTimeout => "login_required",
        OutcomeStatus::Challenge => "anti_bot_challenge",
        OutcomeStatus::BlockedByHost => {
            if is_host_cooldown {
                "host_cooldown"
            } else if msg_lower.contains("proof-of-work")
                || msg_lower.contains("challenge")
                || msg_lower.contains("captcha")
            {
                "anti_bot_challenge"
            } else {
                "host_blocked"
            }
        }
        OutcomeStatus::VerifyRejected => "verification_rejected",
        OutcomeStatus::NetworkError | OutcomeStatus::Timeout | OutcomeStatus::RateLimited => {
            if is_host_cooldown {
                "host_cooldown"
            } else {
                "network_or_rate_limit"
            }
        }
        OutcomeStatus::NoOaVersion | OutcomeStatus::Unsupported
            if msg_lower.contains("not entitled")
                || msg_lower.contains("not subscribed")
                || msg_lower.contains("does not have access") =>
        {
            "not_subscribed"
        }
        OutcomeStatus::Unsupported => "unsupported_input",
        _ => "manual_acquisition_required",
    };
    let requires_institution_login = matches!(
        reason_kind,
        "login_required" | "anti_bot_challenge" | "manual_required"
    );
    let summary = match reason_kind {
        "host_cooldown" => {
            "The upstream publisher/API host is cooling down after rate limiting; no human verification can fix this and no browser was opened. Retry later."
                .to_string()
        }
        "not_subscribed" => {
            "No institutional subscription was detected for this article; signing in again will not unlock it."
                .to_string()
        }
        "not_found" => {
            "The supplied identifier was not found in Crossref, OpenAlex, PubMed, or the DOI handle registry; verify the DOI/PMID before retrying."
                .to_string()
        }
        "unsupported_input" => {
            "The supplied input could not be recognized as a paper identifier or matched to an academic work."
                .to_string()
        }
        "login_required" => {
            "The publisher requires an institutional login or authorized campus session to download the PDF."
                .to_string()
        }
        "manual_required" => {
            "One-shot manual browser sign-in or verification is required before the PDF can be downloaded."
                .to_string()
        }
        "anti_bot_challenge" => {
            "The publisher or PMC requires an interactive browser verification before the PDF can be retrieved."
                .to_string()
        }
        "host_blocked" => {
            "The site directly refused this network/IP (Access Denied or blocked) with no solvable verification widget; wait or switch network and open the page manually."
                .to_string()
        }
        "verification_rejected" => {
            "A file was downloaded but failed full-text verification, so it was not saved as the article."
                .to_string()
        }
        "network_or_rate_limit" => {
            "The download failed because of a network, timeout, or rate-limit condition; retry later."
                .to_string()
        }
        _ => "Automatic download could not complete; open the publisher page to retrieve the PDF manually."
            .to_string(),
    };
    let mut steps: Vec<String> = Vec::new();
    match reason_kind {
        "host_cooldown" => {
            steps.push(
                "Wait for the host/API cooldown to expire (usually 1-15 minutes), then retry with lower concurrency."
                    .to_string(),
            );
            steps.push(
                "No manual browser action is required. If it keeps happening, use campus network/WebVPN or add a legitimate API key."
                    .to_string(),
            );
        }
        "not_found" => {
            steps.push(
                "Verify the DOI, PMID, PMCID, or arXiv ID for typos or formatting errors (it was not found in Crossref, OpenAlex, PubMed, or the DOI handle registry)."
                    .to_string(),
            );
            steps.push(
                "If you only have the article title or citation, search by exact title instead of the invalid identifier."
                    .to_string(),
            );
        }
        "unsupported_input" => {
            steps.push(
                "Provide a valid DOI, PMID, PMCID, arXiv ID, publisher URL, or exact article title."
                    .to_string(),
            );
        }
        "not_subscribed" => {
            if !open_url.is_empty() {
                steps.push(format!(
                    "Open {open_url} in a browser to confirm the article page and available access options."
                ));
            }
            steps.push(
                "If your school/institution is not subscribed, use library document delivery/interlibrary loan or contact the authors; signing in again will not unlock it."
                    .to_string(),
            );
        }
        "login_required" | "manual_required" => {
            if !open_url.is_empty() {
                steps.push(format!(
                    "Open {open_url}, sign in through your institution/library proxy, then click the PDF download link."
                ));
            }
            steps.push(
                "Or use the one-click unlock command below; the dedicated browser session will be reused for future articles."
                    .to_string(),
            );
        }
        "anti_bot_challenge" => {
            if !open_url.is_empty() {
                steps.push(format!(
                    "Open {open_url} in a real browser and complete the institutional login or challenge once."
                ));
            }
            steps.push(
                "After download starts, let PaperForge persist the session cookie so the HTTP fast path can reuse it."
                    .to_string(),
            );
        }
        "host_blocked" => {
            if !open_url.is_empty() {
                steps.push(format!(
                    "Open {open_url} in your normal browser (not the automated profile) to confirm whether the site shows Access Denied / blocked / error 1020."
                ));
            }
            steps.push(
                "Wait 10-30 minutes or switch network (campus network / WebVPN / personal hotspot) and retry; this block cannot be solved by completing a captcha."
                    .to_string(),
            );
            steps.push(
                "If the article page loads but PDF is paywalled, use institutional access or library document delivery."
                    .to_string(),
            );
        }
        "network_or_rate_limit" => {
            if open_url.is_empty() {
                steps.push(
                    "Wait briefly for upstream rate limiting or network recovery, then retry."
                        .to_string(),
                );
            } else {
                steps.push(format!(
                    "Retry later or open {open_url} directly in a browser while the network/host recovers."
                ));
            }
        }
        _ => {
            if open_url.is_empty() {
                steps.push(
                    "Verify the paper identifier or search by DOI/PMID/arXiv ID to retrieve the PDF manually."
                        .to_string(),
                );
            } else {
                steps.push(format!(
                    "Open {open_url} in a browser and use the publisher PDF link or your institutional access."
                ));
            }
        }
    }
    if let Some(alt) = alternate_urls.first() {
        steps.push(format!("Direct publisher/alternate URL to try: {alt}"));
    }
    let one_click_command = if let Some(action) = &result.manual_action {
        action
            .solvable
            .then(|| format!("paperforge-fetch unlock --action-id {}", action.action_id))
    } else if matches!(
        reason_kind,
        "login_required" | "anti_bot_challenge" | "manual_required"
    ) {
        result
            .doi
            .as_deref()
            .map(|d| format!("paperforge-fetch unlock --doi {d} --timeout-secs 180"))
    } else {
        None
    };
    ManualDownloadGuide {
        reason_kind: reason_kind.to_string(),
        summary,
        open_url,
        alternate_urls,
        steps,
        requires_institution_login,
        publisher: (publisher != PublisherId::Unknown).then(|| publisher.as_str().to_string()),
        one_click_command,
    }
}

fn paper_from_manual_request(
    req: &ManualUnlockRequest,
    pending_task: Option<&ManualUnlockTask>,
) -> Option<PaperRef> {
    if let Some(paper) = &req.paper {
        return Some(paper.clone());
    }
    let doi = req
        .doi
        .clone()
        .or_else(|| pending_task.and_then(|t| t.doi.clone()));
    doi.and_then(|d| PaperRef::parse_input(&d).ok())
}

fn route_label_for_provider(provider: ProviderId) -> String {
    match provider {
        ProviderId::Local => "local".to_string(),
        ProviderId::Elsevier | ProviderId::Wiley | ProviderId::Springer => {
            format!("tdm:{}", provider.as_str())
        }
        ProviderId::Institution => "institution:direct".to_string(),
        ProviderId::InstitutionWebVpn => "institution:webvpn".to_string(),
        ProviderId::Browser | ProviderId::Obscura => "browser:session".to_string(),
        _ => format!("oa:{}", provider.as_str()),
    }
}

fn adjust_tdm_priorities(candidates: &mut [Candidate], publisher: PublisherId) {
    for cand in candidates.iter_mut() {
        let mismatch = match cand.provider {
            ProviderId::Elsevier => {
                publisher != PublisherId::Unknown && publisher != PublisherId::Elsevier
            }
            ProviderId::Wiley => {
                publisher != PublisherId::Unknown && publisher != PublisherId::Wiley
            }
            ProviderId::Springer => {
                publisher != PublisherId::Unknown && publisher != PublisherId::Springer
            }
            _ => false,
        };
        if mismatch {
            cand.priority = cand.priority.max(85);
        }
    }
}

fn has_cf_mitigated_challenge(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("challenge"))
}

fn is_institution_provider(provider: ProviderId) -> bool {
    matches!(
        provider,
        ProviderId::Institution | ProviderId::InstitutionWebVpn
    )
}

fn pmcid_from_efetch_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    url.query_pairs().find_map(|(key, value)| {
        if key == "id" {
            Some(value.into_owned())
        } else {
            None
        }
    })
}

fn modified_ns(meta: &std::fs::Metadata) -> Option<u64> {
    let modified = meta.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(duration.as_nanos() as u64)
}

type ProviderOutcome = (Vec<Candidate>, Option<Attempt>);
type ResolveFuture = Pin<Box<dyn Future<Output = ResolveEvent> + Send + 'static>>;

enum ResolveEvent {
    Provider(ProviderOutcome),
    Institution(Result<Vec<Candidate>>),
}

async fn call_provider(
    provider: ProviderId,
    paper: &PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    match provider {
        ProviderId::OpenAlex => providers::openalex::resolve(paper, ctx).await,
        ProviderId::EuropePmc => providers::europepmc::resolve(paper, ctx).await,
        ProviderId::NcbiPmc => providers::ncbi_pmc::resolve(paper, ctx).await,
        ProviderId::Unpaywall => providers::unpaywall::resolve(paper, ctx).await,
        ProviderId::Elsevier => providers::tdm::resolve(paper, ctx).await,
        _ => Ok(Vec::new()),
    }
}

/// Publisher-hosted direct PDF URLs that work without institutional auth
/// (notably Springer's cookie-redirect PDF endpoint). Tried alongside OA
/// providers; verification still enforces identity and body completeness.
fn oa_publisher_direct_candidates(paper: &PaperRef) -> Vec<Candidate> {
    let Some(doi) = paper.doi.as_deref() else {
        return Vec::new();
    };
    let publisher = classify_publisher(Some(doi), None);
    if matches!(
        publisher,
        PublisherId::Unknown | PublisherId::Pmc | PublisherId::CnLegal
    ) {
        return Vec::new();
    }
    publisher_fast_urls(publisher, doi, None)
        .into_iter()
        .map(|(url, format, priority)| Candidate {
            provider: ProviderId::PublisherDirect,
            url,
            version: Some(Version::Published),
            format,
            priority,
            route_cost: RouteCost::Free,
        })
        .collect()
}

fn push_provider_resolver(
    resolvers: &mut FuturesUnordered<ResolveFuture>,
    count: &mut usize,
    provider: ProviderId,
    paper: PaperRef,
    ctx: ProviderContext,
    timeout: Duration,
) {
    resolvers.push(Box::pin(async move {
        let outcome = run_provider(provider, call_provider(provider, &paper, &ctx), timeout).await;
        ResolveEvent::Provider(outcome)
    }));
    *count += 1;
}

fn enqueue_pending(
    pending: &mut Vec<Candidate>,
    tried_urls: &mut HashSet<String>,
    candidate: Candidate,
) {
    if tried_urls.insert(candidate.url.clone()) {
        pending.push(candidate);
    }
}

fn sort_pending(pending: &mut [Candidate]) {
    pending.sort_by_key(|c| (c.priority, c.version.unwrap_or(Version::Unknown).rank()));
}

fn pop_pending_filtered(pending: &mut Vec<Candidate>, skip_webvpn: bool) -> Option<Candidate> {
    if pending.is_empty() {
        return None;
    }
    let mut best: Option<usize> = None;
    for idx in 0..pending.len() {
        if skip_webvpn && pending[idx].provider == ProviderId::InstitutionWebVpn {
            continue;
        }
        let a = (
            pending[idx].priority,
            pending[idx].version.unwrap_or(Version::Unknown).rank(),
        );
        let better = match best {
            None => true,
            Some(best_idx) => {
                let b = (
                    pending[best_idx].priority,
                    pending[best_idx].version.unwrap_or(Version::Unknown).rank(),
                );
                a < b
            }
        };
        if better {
            best = Some(idx);
        }
    }
    best.map(|idx| pending.swap_remove(idx))
}

fn is_rate_limit_cooldown_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("rate-limit")
        || lower.contains("too many requests")
        || lower.contains("http 503")
}

async fn run_provider<F>(provider: ProviderId, future: F, timeout: Duration) -> ProviderOutcome
where
    F: Future<Output = Result<Vec<Candidate>>>,
{
    let started = Instant::now();
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(candidates)) => (candidates, None),
        Ok(Err(error)) => {
            let (status, http_status, reason) = match &error {
                FetchError::HostBlocked { reason, .. } if is_rate_limit_cooldown_reason(reason) => {
                    (AttemptStatus::RateLimited, Some(429), error.to_string())
                }
                FetchError::HostBlocked { .. } => (AttemptStatus::Blocked, None, error.to_string()),
                FetchError::RateLimited(_) => {
                    (AttemptStatus::RateLimited, Some(429), error.to_string())
                }
                _ => (AttemptStatus::NetworkError, None, error.to_string()),
            };
            (
                Vec::new(),
                Some(Attempt {
                    provider,
                    url: String::new(),
                    status,
                    http_status,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    bytes: 0,
                    reason,
                }),
            )
        }
        Err(_) => (
            Vec::new(),
            Some(Attempt {
                provider,
                url: String::new(),
                status: AttemptStatus::Timeout,
                http_status: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
                bytes: 0,
                reason: "provider metadata route timed out".to_string(),
            }),
        ),
    }
}

fn collect_provider_outputs(
    outputs: Vec<ProviderOutcome>,
) -> (Vec<Candidate>, Vec<Attempt>, Vec<String>) {
    let mut candidates = Vec::new();
    let mut attempts = Vec::new();
    let mut errors = Vec::new();
    for (found, attempt) in outputs {
        candidates.extend(found);
        if let Some(attempt) = attempt {
            if !attempt.reason.is_empty() {
                errors.push(format!("{}: {}", attempt.provider.as_str(), attempt.reason));
            }
            attempts.push(attempt);
        }
    }
    (candidates, attempts, errors)
}

async fn resolve_all(
    paper: &PaperRef,
    ctx: &ProviderContext,
    timeout: Duration,
) -> (Vec<Candidate>, Vec<Attempt>, Vec<String>) {
    let (oa_result, epmc_result, ncbi_result, upw_result, tdm_result) = tokio::join!(
        run_provider(
            ProviderId::OpenAlex,
            providers::openalex::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::EuropePmc,
            providers::europepmc::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::NcbiPmc,
            providers::ncbi_pmc::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::Unpaywall,
            providers::unpaywall::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::Elsevier,
            providers::tdm::resolve(paper, ctx),
            timeout
        ),
    );
    collect_provider_outputs(vec![
        oa_result,
        epmc_result,
        ncbi_result,
        upw_result,
        tdm_result,
    ])
}

#[allow(dead_code)]
async fn resolve_fast(
    paper: &PaperRef,
    ctx: &ProviderContext,
    timeout: Duration,
) -> (Vec<Candidate>, Vec<Attempt>, Vec<String>) {
    if paper.doi.is_none() && (paper.pmid.is_some() || paper.pmcid.is_some()) {
        let (epmc_result, ncbi_result) = tokio::join!(
            run_provider(
                ProviderId::EuropePmc,
                providers::europepmc::resolve(paper, ctx),
                timeout
            ),
            run_provider(
                ProviderId::NcbiPmc,
                providers::ncbi_pmc::resolve(paper, ctx),
                timeout
            ),
        );
        return collect_provider_outputs(vec![epmc_result, ncbi_result]);
    }
    if paper.pmid.is_some() || paper.pmcid.is_some() {
        let (oa_result, upw_result, tdm_result, ncbi_result) = tokio::join!(
            run_provider(
                ProviderId::OpenAlex,
                providers::openalex::resolve(paper, ctx),
                timeout
            ),
            run_provider(
                ProviderId::Unpaywall,
                providers::unpaywall::resolve(paper, ctx),
                timeout
            ),
            run_provider(
                ProviderId::Elsevier,
                providers::tdm::resolve(paper, ctx),
                timeout
            ),
            run_provider(
                ProviderId::NcbiPmc,
                providers::ncbi_pmc::resolve(paper, ctx),
                timeout
            ),
        );
        return collect_provider_outputs(vec![oa_result, upw_result, tdm_result, ncbi_result]);
    }
    let (oa_result, upw_result, tdm_result) = tokio::join!(
        run_provider(
            ProviderId::OpenAlex,
            providers::openalex::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::Unpaywall,
            providers::unpaywall::resolve(paper, ctx),
            timeout
        ),
        run_provider(
            ProviderId::Elsevier,
            providers::tdm::resolve(paper, ctx),
            timeout
        ),
    );
    collect_provider_outputs(vec![oa_result, upw_result, tdm_result])
}

fn canonical_url_key(raw: &str) -> String {
    raw.trim()
        .trim_end_matches('/')
        .strip_prefix("https://")
        .or_else(|| raw.trim().trim_end_matches('/').strip_prefix("http://"))
        .unwrap_or(raw.trim().trim_end_matches('/'))
        .to_ascii_lowercase()
}

fn dedupe_and_sort(candidates: &mut Vec<Candidate>) {
    let mut deduped: Vec<Candidate> = Vec::with_capacity(candidates.len());
    for candidate in candidates.drain(..) {
        let key = canonical_url_key(&candidate.url);
        if let Some(existing) = deduped
            .iter_mut()
            .find(|c| canonical_url_key(&c.url) == key)
        {
            if (existing.url.starts_with("http://") && candidate.url.starts_with("https://"))
                || candidate.priority < existing.priority
            {
                *existing = candidate;
            }
            continue;
        }
        deduped.push(candidate);
    }
    deduped.sort_by_key(|c| (c.priority, c.version.unwrap_or(Version::Unknown).rank()));
    *candidates = deduped;
}

fn paper_ref_from_result(res: &PaperResult) -> PaperRef {
    PaperRef {
        doi: res.doi.clone(),
        pmid: res.pmid.clone(),
        pmcid: res.pmcid.clone(),
        arxiv_id: res.arxiv_id.clone(),
        title: None,
        year: None,
        input: res.input.clone(),
    }
}

fn choose_terminal_status(
    terminal: &[OutcomeStatus],
    attempts: &[Attempt],
    paper: &PaperRef,
    confirmed_not_entitled: bool,
) -> OutcomeStatus {
    if terminal.contains(&OutcomeStatus::ManualTimeout) {
        return OutcomeStatus::ManualTimeout;
    }
    if confirmed_not_entitled {
        return OutcomeStatus::NotEntitled;
    }
    if terminal.contains(&OutcomeStatus::NotFound) {
        return OutcomeStatus::NotFound;
    }
    let has_real_block_attempt = attempts.iter().any(|a| {
        a.status == AttemptStatus::Blocked
            && a.http_status != Some(429)
            && !is_rate_limit_cooldown_reason(&a.reason)
    });
    let has_rate_limit_attempt = attempts.iter().any(|a| {
        a.status == AttemptStatus::RateLimited
            || a.http_status == Some(429)
            || (a.status == AttemptStatus::Blocked && is_rate_limit_cooldown_reason(&a.reason))
    });
    if !terminal.is_empty() {
        for wanted in [
            OutcomeStatus::BlockedByHost,
            OutcomeStatus::ManualRequired,
            OutcomeStatus::NeedsLogin,
            OutcomeStatus::Challenge,
            OutcomeStatus::RateLimited,
            OutcomeStatus::NetworkError,
            OutcomeStatus::Timeout,
            OutcomeStatus::VerifyRejected,
            OutcomeStatus::NotEntitled,
            OutcomeStatus::NoOaVersion,
        ] {
            if terminal.contains(&wanted) {
                if wanted == OutcomeStatus::BlockedByHost
                    && !attempts.is_empty()
                    && has_rate_limit_attempt
                    && !has_real_block_attempt
                {
                    return OutcomeStatus::RateLimited;
                }
                return wanted;
            }
        }
    }
    if has_real_block_attempt {
        return OutcomeStatus::BlockedByHost;
    }
    if has_rate_limit_attempt {
        return OutcomeStatus::RateLimited;
    }
    if attempts
        .iter()
        .any(|a| a.status == AttemptStatus::NetworkError)
    {
        return OutcomeStatus::NetworkError;
    }
    if attempts.iter().any(|a| a.status == AttemptStatus::Timeout) {
        return OutcomeStatus::Timeout;
    }
    if paper.doi.is_none()
        && paper.pmid.is_none()
        && paper.pmcid.is_none()
        && paper.arxiv_id.is_none()
    {
        return OutcomeStatus::Unsupported;
    }
    OutcomeStatus::NoOaVersion
}

fn default_next_action(status: OutcomeStatus, paper: &PaperRef) -> Option<&'static str> {
    match status {
        OutcomeStatus::BlockedByHost
        | OutcomeStatus::RateLimited
        | OutcomeStatus::Timeout
        | OutcomeStatus::NetworkError => Some("retry_later"),
        OutcomeStatus::Unsupported => Some("provide_doi"),
        OutcomeStatus::NotFound => Some("verify_doi"),
        OutcomeStatus::NeedsLogin
        | OutcomeStatus::ManualRequired
        | OutcomeStatus::ManualTimeout
        | OutcomeStatus::Challenge => Some("login"),
        OutcomeStatus::NoOaVersion | OutcomeStatus::NotEntitled | OutcomeStatus::VerifyRejected => {
            if paper.doi.is_none() {
                Some("provide_doi")
            } else {
                Some("request_author")
            }
        }
        _ => None,
    }
}

fn is_html_response(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            let lower = ct.to_ascii_lowercase();
            lower.contains("text/html") || lower.contains("application/xhtml")
        })
        .unwrap_or(false)
}

fn parse_retry_after(value: Option<&reqwest::header::HeaderValue>) -> Option<u64> {
    value
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

pub fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn cooldown_deadline_secs(secs: u64) -> i64 {
    now_epoch_secs().saturating_add(secs as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_filename_is_stable() {
        let p = PaperRef::parse_input("10.1000/ABC_123").unwrap();
        assert_eq!(p.doi.as_deref(), Some("10.1000/abc_123"));
        assert_eq!(p.safe_filename(), "10.1000_abc_123");
    }

    #[test]
    fn title_hash_key_is_deterministic() {
        let a = PaperRef::parse_input("title:Shoulder repair outcomes").unwrap();
        let b = PaperRef::parse_input("title:shoulder repair outcomes").unwrap();
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn terminal_status_priority_prefers_block_and_respects_confirmed_not_entitled() {
        let paper = PaperRef::parse_input("10.1000/example").unwrap();
        let status = choose_terminal_status(
            &[OutcomeStatus::VerifyRejected, OutcomeStatus::BlockedByHost],
            &[],
            &paper,
            false,
        );
        assert_eq!(status, OutcomeStatus::BlockedByHost);

        let not_entitled = choose_terminal_status(
            &[OutcomeStatus::NeedsLogin, OutcomeStatus::NotEntitled],
            &[],
            &paper,
            true,
        );
        assert_eq!(not_entitled, OutcomeStatus::NotEntitled);
    }

    #[test]
    fn tdm_priority_demotes_non_matching_publisher() {
        let mut cands = vec![
            Candidate {
                provider: ProviderId::Elsevier,
                url: "https://api.elsevier.com/content/article/doi/10.1007/x".into(),
                version: Some(Version::Published),
                format: Format::Pdf,
                priority: 50,
                route_cost: RouteCost::RequiresAuth,
            },
            Candidate {
                provider: ProviderId::Springer,
                url: "https://api.springernature.com/xmldata/jats?q=doi:10.1007/x".into(),
                version: Some(Version::Published),
                format: Format::JatsXml,
                priority: 60,
                route_cost: RouteCost::RequiresAuth,
            },
        ];
        adjust_tdm_priorities(&mut cands, PublisherId::Springer);
        dedupe_and_sort(&mut cands);
        assert_eq!(cands[0].provider, ProviderId::Springer);
        assert_eq!(cands[1].provider, ProviderId::Elsevier);
    }

    #[test]
    fn failure_solvable_gate_rejects_pmc_and_nonsolvable_statuses() {
        use crate::providers::publishers::PublisherId;
        assert!(!failure_is_solvable_manual(
            OutcomeStatus::Challenge,
            PublisherId::Pmc
        ));
        assert!(!failure_is_solvable_manual(
            OutcomeStatus::VerifyRejected,
            PublisherId::Elsevier
        ));
        assert!(!failure_is_solvable_manual(
            OutcomeStatus::NotEntitled,
            PublisherId::Elsevier
        ));
        assert!(failure_is_solvable_manual(
            OutcomeStatus::NeedsLogin,
            PublisherId::Elsevier
        ));
        assert!(failure_is_solvable_manual(
            OutcomeStatus::BlockedByHost,
            PublisherId::Wiley
        ));
    }

    #[test]
    fn oa_publisher_direct_candidates_cover_springer_and_wiley() {
        let springer = PaperRef::parse_input("10.1007/s11999-009-1151-9").unwrap();
        let candidates = oa_publisher_direct_candidates(&springer);
        assert!(candidates.iter().any(|c| {
            c.provider == ProviderId::PublisherDirect
                && c.url == "https://link.springer.com/content/pdf/10.1007/s11999-009-1151-9.pdf"
        }));

        let wiley = PaperRef::parse_input("10.1002/test.12345").unwrap();
        let candidates = oa_publisher_direct_candidates(&wiley);
        assert!(candidates.iter().any(|c| {
            c.provider == ProviderId::PublisherDirect
                && c.url
                    .contains("onlinelibrary.wiley.com/doi/pdf/10.1002/test.12345")
        }));
    }

    #[test]
    fn oa_publisher_direct_candidates_cover_major_publishers() {
        let cases = [
            ("10.1177/0000000000000001", "journals.sagepub.com/doi/pdf/"),
            ("10.1080/0000000000000001", "tandfonline.com/doi/pdf/"),
            ("10.1148/radiol.0000000001", "pubs.rsna.org/doi/pdf/"),
            ("10.2519/jospt.0000.0001", "jospt.org/doi/pdf/"),
            ("10.1145/0000000.0000001", "dl.acm.org/doi/pdf/"),
            ("10.1021/acs.0000001", "pubs.acs.org/doi/pdf/"),
            ("10.1061/test.0000001", "ascelibrary.org/doi/pdf/"),
            (
                "10.1098/rspb.0000.0001",
                "royalsocietypublishing.org/doi/pdf/",
            ),
            ("10.1126/science.0000001", "science.org/doi/pdf/"),
        ];
        for (doi, expected) in cases {
            let paper = PaperRef::parse_input(doi).unwrap();
            let candidates = oa_publisher_direct_candidates(&paper);
            assert!(
                candidates.iter().any(|c| {
                    c.provider == ProviderId::PublisherDirect && c.url.contains(expected)
                }),
                "missing direct candidate for {doi}: {candidates:?}"
            );
        }
        // Unknown / non-direct publishers must not synthesize URLs.
        let unknown = PaperRef::parse_input("10.9999/unknown.1").unwrap();
        assert!(oa_publisher_direct_candidates(&unknown).is_empty());
    }

    #[test]
    fn failure_guide_surfaces_pmc_page_and_unlock_for_challenge() {
        let mut result = PaperResult {
            doi: Some("10.1136/ard.53.6.359".into()),
            pmcid: Some("PMC1005350".into()),
            status: OutcomeStatus::Challenge,
            message: Some("PMC proof-of-work download page instead of PDF".into()),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut result);
        let guide = result.manual_download.expect("guide");
        assert_eq!(guide.reason_kind, "anti_bot_challenge");
        assert!(guide.requires_institution_login);
        assert!(guide
            .alternate_urls
            .iter()
            .any(|u| u.contains("pmc.ncbi.nlm.nih.gov/articles/PMC1005350")));
        assert!(guide
            .one_click_command
            .as_deref()
            .is_some_and(|c| c.contains("unlock --doi")));
    }

    #[test]
    fn verify_rejected_never_produces_login_required_reason_kind() {
        for msg in [
            "HTML is a login or paywall teaser page",
            "institutional SSO page returned",
            "PMC proof-of-work download page instead of PDF",
            "XML body is empty or not substantive",
            "expected identifier required",
            "response is not a PDF (missing %PDF- magic)",
        ] {
            let mut result = PaperResult {
                doi: Some("10.1302/0301-620x.84b1.0840001".into()),
                status: OutcomeStatus::VerifyRejected,
                message: Some(msg.into()),
                ..Default::default()
            };
            populate_failure_diagnostics(&mut result);
            let guide = result.manual_download.expect("guide");
            assert_eq!(
                guide.reason_kind, "verification_rejected",
                "VERIFY_REJECTED with message {msg:?} must never mismatch reason_kind"
            );
            assert!(!guide.requires_institution_login);
        }
    }

    #[test]
    fn classify_verification_failure_maps_html_access_walls_accurately() {
        let (_, outcome_login, _, not_entitled_login) = classify_verification_failure(
            Format::Html,
            "HTML is a login or paywall teaser page",
            Some(b"<html><body>Sign in via your institution</body></html>"),
        );
        assert_eq!(outcome_login, OutcomeStatus::NeedsLogin);
        assert!(!not_entitled_login);

        let (_, outcome_unsub, _, not_entitled_unsub) = classify_verification_failure(
            Format::Html,
            "HTML is a login or paywall teaser page",
            Some(
                b"<html><body>Your institution does not have access to this article.</body></html>",
            ),
        );
        assert_eq!(outcome_unsub, OutcomeStatus::NotEntitled);
        assert!(not_entitled_unsub);

        let (_, outcome_chal, _, _) = classify_verification_failure(
            Format::Html,
            "HTML is a challenge or access-denied page",
            Some(b"<html><body>Just a moment...</body></html>"),
        );
        assert_eq!(outcome_chal, OutcomeStatus::Challenge);

        let (_, outcome_bad_pdf, _, _) =
            classify_verification_failure(Format::Pdf, "PDF has 0 pages", None);
        assert_eq!(outcome_bad_pdf, OutcomeStatus::VerifyRejected);

        let (_, outcome_bad_xml, _, _) = classify_verification_failure(
            Format::JatsXml,
            "XML body is empty or not substantive",
            None,
        );
        assert_eq!(outcome_bad_xml, OutcomeStatus::VerifyRejected);
    }

    #[tokio::test]
    async fn fetch_many_streaming_respects_cancellation_promptly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        let fetcher = Fetcher::new(cfg).expect("fetcher");

        let papers = vec![
            PaperRef::parse_input("10.1000/cancel-1").unwrap(),
            PaperRef::parse_input("10.1000/cancel-2").unwrap(),
        ];
        let cancel = CancellationToken::new();
        cancel.cancel();

        let mut streamed = 0usize;
        let results = fetcher
            .fetch_many_with_options_streaming(
                papers,
                "job-cancel-test",
                FetchOptions::default(),
                cancel,
                |_| {
                    streamed += 1;
                },
            )
            .await;
        assert_eq!(results.len(), 2);
        assert_eq!(streamed, 0);
        assert!(results
            .iter()
            .all(|r| r.message.as_deref() == Some("job cancelled")));
    }

    #[tokio::test]
    async fn fetch_many_streaming_emits_results_immediately_as_they_complete() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.contains("slow") {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    let body = b"{}";
                    let resp = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                });
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        cfg.publisher_direct_enabled = false;
        cfg.openalex_api_key = Some("dummy-key".to_string());
        cfg.unpaywall_email = Some("test@example.org".to_string());
        cfg.openalex_api_base = base.clone();
        cfg.unpaywall_base = base.clone();
        cfg.europepmc_base = base.clone();
        cfg.ncbi_pmc_base = format!("{base}/idconv");
        cfg.ncbi_eutils_base = format!("{base}/eutils");
        cfg.elsevier_base = base.clone();
        cfg.wiley_base = base.clone();
        cfg.springer_base = base.clone();
        cfg.host_min_interval = Duration::ZERO;
        cfg.max_batch_concurrency = 2;
        cfg.max_host_concurrency = 4;
        let fetcher = Fetcher::new(cfg).expect("fetcher");

        let slow = PaperRef::parse_input("10.9999/slow").unwrap();
        let fast = PaperRef::parse_input("10.9999/fast").unwrap();
        let mut emitted: Vec<(Option<String>, Instant)> = Vec::new();
        let results = fetcher
            .fetch_many_with_options_streaming(
                vec![slow, fast],
                "job-stream-test",
                FetchOptions::default(),
                CancellationToken::new(),
                |res| {
                    emitted.push((res.doi.clone(), Instant::now()));
                },
            )
            .await;
        server.abort();

        assert_eq!(results.len(), 2);
        // Returned Vec preserves original input order (slow, fast)
        assert_eq!(results[0].doi.as_deref(), Some("10.9999/slow"));
        assert_eq!(results[1].doi.as_deref(), Some("10.9999/fast"));
        // Streaming callback fired immediately when `fast` finished, BEFORE `slow`!
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].0.as_deref(), Some("10.9999/fast"));
        assert_eq!(emitted[1].0.as_deref(), Some("10.9999/slow"));
        assert!(
            emitted[1].1.duration_since(emitted[0].1) >= Duration::from_millis(150),
            "expected immediate streaming before slow paper finished, delta={:?}",
            emitted[1].1.duration_since(emitted[0].1)
        );
    }

    #[test]
    fn failure_guide_distinguishes_not_subscribed_and_login() {
        let mut not_subscribed = PaperResult {
            doi: Some("10.1016/j.test.2020.1".into()),
            status: OutcomeStatus::NotEntitled,
            message: Some("No institutional subscription".into()),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut not_subscribed);
        let guide = not_subscribed.manual_download.expect("guide");
        assert_eq!(guide.reason_kind, "not_subscribed");
        assert!(guide.open_url.contains("doi.org/10.1016/j.test.2020.1"));
        assert!(guide
            .steps
            .iter()
            .any(|s| s.contains("not subscribed") || s.contains("interlibrary")));
        assert!(guide.one_click_command.is_none());

        let mut login = PaperResult {
            doi: Some("10.1007/s11999-009-1151-9".into()),
            status: OutcomeStatus::NeedsLogin,
            message: Some("publisher requires institutional login".into()),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut login);
        let guide = login.manual_download.expect("guide");
        assert_eq!(guide.reason_kind, "login_required");
        assert!(guide.requires_institution_login);
        assert!(guide
            .alternate_urls
            .iter()
            .any(|u| u.contains("link.springer.com/content/pdf/")));
        assert!(guide
            .one_click_command
            .as_deref()
            .is_some_and(|c| c.contains("unlock --doi")));
    }

    #[test]
    fn failure_guide_marks_api_cooldown_as_non_manual() {
        let mut result = PaperResult {
            doi: Some("10.1007/s00167-012-2009-3".into()),
            status: OutcomeStatus::BlockedByHost,
            message: Some("host www.ebi.ac.uk is in challenge cooldown (59s remaining)".into()),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut result);
        let guide = result.manual_download.expect("guide");
        assert_eq!(guide.reason_kind, "host_cooldown");
        assert!(!guide.requires_institution_login);
        assert!(guide.one_click_command.is_none());
        assert!(guide
            .steps
            .iter()
            .any(|s| s.contains("No manual browser action")));
    }

    fn make_springer_jats_response(doi: &str, title: &str) -> String {
        let body = "This clinical validation study evaluates multi-center diagnostic accuracy and image reconstruction performance using prospective magnetic resonance imaging cohorts. ".repeat(3);
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<response>
  <apiMessage>This XML was provided by Springer Nature</apiMessage>
  <query>doi:{doi}</query>
  <records>
    <article>
      <front>
        <article-meta>
          <article-id pub-id-type="doi">{doi}</article-id>
          <title-group><article-title>{title}</article-title></title-group>
        </article-meta>
      </front>
      <body><sec><title>Results</title><p>{body}</p></sec></body>
    </article>
  </records>
</response>"#
        )
    }

    async fn spawn_springer_mock(
        mode: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let paths_bg = paths.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let paths_req = paths_bg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    paths_req.lock().unwrap().push(path.clone());
                    let doi = path
                        .split("q=doi:")
                        .nth(1)
                        .and_then(|s| s.split('&').next())
                        .unwrap_or("10.1007/s10001-024-00001-1");
                    let (status_line, content_type, body) = match mode {
                        "fulltext_ok" => (
                            "200 OK",
                            "application/xml",
                            make_springer_jats_response(doi, "Fulltext Springer Article"),
                        ),
                        "oa_only" => {
                            if path.starts_with("/xmldata/jats") {
                                (
                                    "403 Forbidden",
                                    "application/json",
                                    r#"{"message":"not entitled to fulltext"}"#.to_string(),
                                )
                            } else {
                                (
                                    "200 OK",
                                    "application/xml",
                                    make_springer_jats_response(doi, "OA Springer Article"),
                                )
                            }
                        }
                        "invalid_both" => (
                            "401 Unauthorized",
                            "application/json",
                            r#"{"message":"invalid api key"}"#.to_string(),
                        ),
                        _ => ("404 Not Found", "text/plain", "not found".to_string()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), paths)
    }

    #[tokio::test]
    async fn springer_fulltext_key_succeeds_on_xmldata_without_fallback() {
        let (base, paths) = spawn_springer_mock("fulltext_ok").await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        cfg.springer_api_key = Some("FULLTEXT_KEY".into());
        cfg.springer_base = base.clone();
        let fetcher = Fetcher::new(cfg).unwrap();

        let paper = PaperRef {
            doi: Some("10.1007/s10001-024-00001-1".into()),
            title: Some("Fulltext Springer Article".into()),
            ..Default::default()
        };
        let cand = Candidate {
            provider: ProviderId::Springer,
            url: format!("{base}/xmldata/jats?q=doi:10.1007/s10001-024-00001-1"),
            version: Some(Version::Published),
            format: Format::JatsXml,
            priority: 60,
            route_cost: RouteCost::RequiresAuth,
        };
        let outcome = fetcher.download_inner(&cand, &paper).await;
        assert!(
            matches!(outcome, DownloadOutcome::Success { .. }),
            "expected success, got {outcome:?}"
        );
        assert!(!fetcher.springer_oa_only());
        let recorded = paths.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].starts_with("/xmldata/jats?"));
        assert!(recorded[0].contains("api_key=FULLTEXT_KEY"));
    }

    #[tokio::test]
    async fn springer_oa_only_key_falls_back_and_caches_for_next_doi() {
        let (base, paths) = spawn_springer_mock("oa_only").await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        cfg.springer_api_key = Some("OA_ONLY_KEY".into());
        cfg.springer_base = base.clone();
        let fetcher = Fetcher::new(cfg).unwrap();

        // 1st DOI: /xmldata/jats returns 403 -> transparent fallback to /openaccess/jats -> 200 OK
        let paper1 = PaperRef {
            doi: Some("10.1038/s41586-024-00001-x".into()),
            title: Some("OA Springer Article".into()),
            ..Default::default()
        };
        let cand1 = Candidate {
            provider: ProviderId::Springer,
            url: format!("{base}/xmldata/jats?q=doi:10.1038/s41586-024-00001-x"),
            version: Some(Version::Published),
            format: Format::JatsXml,
            priority: 60,
            route_cost: RouteCost::RequiresAuth,
        };
        let out1 = fetcher.download_inner(&cand1, &paper1).await;
        assert!(
            matches!(out1, DownloadOutcome::Success { .. }),
            "expected OA fallback success, got {out1:?}"
        );
        assert!(fetcher.springer_oa_only(), "should cache springer_oa_only");
        {
            let recorded = paths.lock().unwrap().clone();
            assert_eq!(
                recorded.len(),
                2,
                "expected 403 then OA retry: {recorded:?}"
            );
            assert!(recorded[0].starts_with("/xmldata/jats?"));
            assert!(recorded[1].starts_with("/openaccess/jats?"));
        }

        // 2nd DOI: skips /xmldata/jats completely, goes straight to /openaccess/jats!
        paths.lock().unwrap().clear();
        let paper2 = PaperRef {
            doi: Some("10.1186/s12885-024-00002-2".into()),
            title: Some("OA Springer Article".into()),
            ..Default::default()
        };
        let cand2 = Candidate {
            provider: ProviderId::Springer,
            url: format!("{base}/xmldata/jats?q=doi:10.1186/s12885-024-00002-2"),
            version: Some(Version::Published),
            format: Format::JatsXml,
            priority: 60,
            route_cost: RouteCost::RequiresAuth,
        };
        let out2 = fetcher.download_inner(&cand2, &paper2).await;
        assert!(
            matches!(out2, DownloadOutcome::Success { .. }),
            "expected cached OA success, got {out2:?}"
        );
        let recorded2 = paths.lock().unwrap().clone();
        assert_eq!(
            recorded2.len(),
            1,
            "second DOI must skip /xmldata/jats: {recorded2:?}"
        );
        assert!(recorded2[0].starts_with("/openaccess/jats?"));
    }

    #[tokio::test]
    async fn springer_invalid_key_on_both_endpoints_does_not_cache_oa_only() {
        let (base, paths) = spawn_springer_mock("invalid_both").await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        cfg.springer_api_key = Some("BAD_KEY".into());
        cfg.springer_base = base.clone();
        let fetcher = Fetcher::new(cfg).unwrap();

        let paper = PaperRef {
            doi: Some("10.1057/s41286-024-00003-3".into()),
            ..Default::default()
        };
        let cand = Candidate {
            provider: ProviderId::Springer,
            url: format!("{base}/xmldata/jats?q=doi:10.1057/s41286-024-00003-3"),
            version: Some(Version::Published),
            format: Format::JatsXml,
            priority: 60,
            route_cost: RouteCost::RequiresAuth,
        };
        let out = fetcher.download_inner(&cand, &paper).await;
        assert!(matches!(out, DownloadOutcome::Failure { .. }));
        assert!(!fetcher.springer_oa_only());
        assert_eq!(paths.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn http_429_rate_limit_emits_rate_limited_and_never_fabricates_scholar_manual_action() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.data_dir = dir.path().join("data");
        cfg.output_dir = dir.path().join("out");
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        let fetcher = Fetcher::new(cfg).unwrap();

        let paper = PaperRef {
            title: Some("Rate Limited Title Only Paper".into()),
            input: Some("Rate Limited Title Only Paper".into()),
            ..Default::default()
        };
        let attempts = vec![
            Attempt {
                provider: ProviderId::OpenAlex,
                url: String::new(),
                status: AttemptStatus::RateLimited,
                http_status: Some(429),
                elapsed_ms: 15,
                bytes: 0,
                reason: "rate limited by api.openalex.org".into(),
            },
            Attempt {
                provider: ProviderId::OpenAlex,
                url: String::new(),
                status: AttemptStatus::Blocked,
                http_status: None,
                elapsed_ms: 2,
                bytes: 0,
                reason: "host api.openalex.org blocked for 58s: HTTP 429".into(),
            },
        ];

        // Even if a stale BlockedByHost sneaks into `terminal`, attempts only saw HTTP 429.
        let status =
            choose_terminal_status(&[OutcomeStatus::BlockedByHost], &attempts, &paper, false);
        assert_eq!(status, OutcomeStatus::RateLimited);

        let mut result = PaperResult {
            input: paper.input.clone(),
            status,
            attempts,
            message: Some("openalex: rate limited (HTTP 429)".into()),
            ..Default::default()
        };
        fetcher.ensure_manual_action_for_failure(&paper, &mut result);
        assert!(
            result.manual_action.is_none(),
            "HTTP 429 must never emit a manual_action: {:?}",
            result.manual_action
        );

        // Even if status were BlockedByHost with no concrete URL, never fabricate scholar.google.com.
        let mut no_url_blocked = PaperResult {
            input: Some("Unresolved Title".into()),
            status: OutcomeStatus::BlockedByHost,
            message: Some("access denied".into()),
            ..Default::default()
        };
        fetcher.ensure_manual_action_for_failure(&paper, &mut no_url_blocked);
        assert!(
            no_url_blocked.manual_action.is_none(),
            "must never emit bogus scholar.google.com manual_action: {:?}",
            no_url_blocked.manual_action
        );
    }

    #[test]
    fn unsupported_garbage_input_omits_manual_download_and_never_emits_bare_doi_url() {
        let mut result = PaperResult {
            input: Some("not-a-paper-at-all-xyz123!!!".into()),
            status: OutcomeStatus::Unsupported,
            message: Some("no lawful open-access candidate found".into()),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut result);
        assert!(
            result.manual_download.is_none(),
            "Unsupported garbage input must omit manual_download: {:?}",
            result.manual_download
        );
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(
            !serialized.contains("https://doi.org/"),
            "serialized Unsupported result must never contain bare https://doi.org/: {serialized}"
        );
    }

    #[test]
    fn not_found_doi_does_not_suggest_opening_nonexistent_url() {
        let mut result = PaperResult {
            doi: Some("10.9999/does-not-exist-12345".into()),
            input: Some("10.9999/does-not-exist-12345".into()),
            status: OutcomeStatus::NotFound,
            message: Some(
                "DOI 10.9999/does-not-exist-12345 not found in doi.org handle registry".into(),
            ),
            ..Default::default()
        };
        populate_failure_diagnostics(&mut result);
        let guide = result.manual_download.expect("not_found guide");
        assert_eq!(guide.reason_kind, "not_found");
        assert!(
            guide.open_url.is_empty(),
            "NotFound must not provide a downloadable open_url: {}",
            guide.open_url
        );
        assert!(guide.alternate_urls.is_empty());
        assert!(guide.one_click_command.is_none());
        assert!(
            guide.summary.contains("Crossref")
                && guide.summary.contains("OpenAlex")
                && guide.summary.contains("PubMed"),
            "NotFound summary should mention Crossref/OpenAlex/PubMed: {}",
            guide.summary
        );
        assert!(
            guide
                .steps
                .iter()
                .any(|s| s.contains("Verify") && s.contains("DOI")),
            "NotFound steps should ask user to verify DOI/PMID: {:?}",
            guide.steps
        );
        assert!(
            !guide
                .steps
                .iter()
                .any(|s| s.contains("Open ") && s.contains("doi.org")),
            "NotFound steps must never tell user to open nonexistent DOI URL: {:?}",
            guide.steps
        );
    }
}
