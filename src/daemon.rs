use crate::config::Config;
use crate::domain::{
    CacheTier, FetchOptions, ManualUnlockRequest, PaperRef, PaperResult, ProviderContext,
    SessionStatusReport,
};
use crate::error::{FetchError, Result};
use crate::events::EventBus;
use crate::export::{self, CitationFormat, CitationRecord};
use crate::format_adapter::{self, ExportBundleOptions};
use crate::input_parser;
use crate::ledger::PendingRow;
use crate::ratelimit::RateLimiters;
use crate::router::Fetcher;
use crate::search::{self, SearchQuery, SearchSort, SearchSource};
use crate::state_machine::{JobControlCommand, LaneMask, PaperLifecycleState};
use crate::ui_server::{
    default_hud_url, launch_hud_window, spawn_ui_server, ManualStartRequest, UiCommandHandler,
};
use crate::zotero::ZoteroClient;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct DaemonOptions {
    /// Optional loopback bind address (e.g. `127.0.0.1:18738`) for the embedded HTTP/SSE HUD.
    pub ui_listen: Option<String>,
    /// Launch a detached frameless desktop HUD window once the UI server binds.
    pub open_hud: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping {
        id: Value,
    },
    Fetch {
        id: Value,
        papers: Vec<PaperRef>,
        #[serde(default)]
        job_id: Option<String>,
        #[serde(default)]
        interactive: bool,
    },
    /// Execute a persistent, publisher-scheduled batch job backed by `JobManager`.
    BatchFetch {
        id: Value,
        papers: Vec<PaperRef>,
        #[serde(default)]
        job_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        interactive: bool,
    },
    Check {
        id: Value,
        paper: PaperRef,
    },
    Pending {
        id: Value,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Latest event-driven runtime snapshot (papers, hosts, WebVPN, browser, manual actions, metrics).
    State {
        id: Value,
    },
    /// Ack with current snapshot, then stream every RuntimeEvent as JSON lines.
    Subscribe {
        id: Value,
    },
    /// Reload institutional/WebVPN & personal session vault credentials from disk/env immediately.
    ReloadAuth {
        id: Value,
    },
    /// Return aggregated campus/WebVPN/publisher session vault & browser health (zero secrets).
    SessionStatus {
        id: Value,
    },
    /// Federated academic search across OpenAlex/Crossref/PubMed/EuropePMC/arXiv/bioRxiv.
    Search {
        id: Value,
        query: String,
        #[serde(default)]
        year_from: Option<u16>,
        #[serde(default)]
        year_to: Option<u16>,
        #[serde(default)]
        oa_only: bool,
        #[serde(default)]
        journal: Option<String>,
        #[serde(default)]
        author: Option<String>,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        sort: Option<String>,
    },
    /// Universal input parser (DOI/URL/PMID/PMCID/arXiv/BibTeX/RIS/CSV/TSV/XLSX/text).
    ParseInput {
        id: Value,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        content_base64: Option<String>,
    },
    /// Inspect persistent batch job summaries (single job or all jobs).
    JobStatus {
        id: Value,
        #[serde(default)]
        job_id: Option<String>,
    },
    /// Control a persistent batch job (`pause` | `resume` | `cancel` | `retry_failed`).
    ControlJob {
        id: Value,
        job_id: String,
        command: String,
    },
    /// Export citations in BibTeX, RIS, CSL-JSON, or EndNote format.
    ExportCitations {
        id: Value,
        #[serde(default = "default_bib_format")]
        format: String,
        #[serde(default)]
        dois: Vec<String>,
        #[serde(default)]
        job_id: Option<String>,
        #[serde(default)]
        output_path: Option<String>,
    },
    /// Export a PaperForge bundle (`manifest.v2.json` + PDF + `canonical.json` + `fulltext.md`).
    ExportPaperforge {
        id: Value,
        #[serde(default)]
        job_id: Option<String>,
        #[serde(default)]
        dois: Vec<String>,
        #[serde(default)]
        output_dir: Option<String>,
        #[serde(default)]
        ensure_pdf: Option<bool>,
        #[serde(default)]
        extract_pdf_markdown: Option<bool>,
    },
    /// Render a journal-typeset selectable PDF from a local XML/HTML/MD/PDF file or DOI.
    RenderJournalPdf {
        id: Value,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        doi: Option<String>,
        #[serde(default)]
        paper: Option<PaperRef>,
        #[serde(default)]
        save_path: Option<String>,
    },
    /// Trigger a one-shot manual unlock (paper SSO/challenge or WebVPN login) and auto-continue.
    TriggerManualUnlock {
        id: Value,
        #[serde(default)]
        action_id: Option<String>,
        #[serde(default)]
        paper: Option<PaperRef>,
        #[serde(default)]
        doi: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        publisher: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        school_type: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    /// Confirm/trigger an existing pending manual action by `action_id`.
    ConfirmManualAction {
        id: Value,
        action_id: String,
    },
    /// Gracefully shut down the daemon, UI server, and all managed browser process trees.
    Shutdown {
        id: Value,
    },
}

fn default_bib_format() -> String {
    "bibtex".to_string()
}

impl DaemonRequest {
    fn id(&self) -> &Value {
        match self {
            Self::Ping { id }
            | Self::Fetch { id, .. }
            | Self::BatchFetch { id, .. }
            | Self::Check { id, .. }
            | Self::Pending { id, .. }
            | Self::State { id }
            | Self::Subscribe { id }
            | Self::ReloadAuth { id }
            | Self::SessionStatus { id }
            | Self::Search { id, .. }
            | Self::ParseInput { id, .. }
            | Self::JobStatus { id, .. }
            | Self::ControlJob { id, .. }
            | Self::ExportCitations { id, .. }
            | Self::ExportPaperforge { id, .. }
            | Self::RenderJournalPdf { id, .. }
            | Self::TriggerManualUnlock { id, .. }
            | Self::ConfirmManualAction { id, .. }
            | Self::Shutdown { id } => id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub id: Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_ns: u128,
}

fn stamp(path: &PathBuf) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime_ns = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(FileStamp {
        len: metadata.len(),
        mtime_ns,
    })
}

struct CacheEntry {
    result: PaperResult,
    stamp: FileStamp,
    checked_at: Instant,
}

struct State {
    fetcher: Arc<Fetcher>,
    events: Arc<EventBus>,
    cache: RwLock<HashMap<String, CacheEntry>>,
    results_by_key: RwLock<HashMap<String, PaperResult>>,
    job_results: RwLock<HashMap<String, Vec<PaperResult>>>,
    shutdown_tx: watch::Sender<bool>,
}

/// Warm entries are re-stated at most once per TTL; artifacts are immutable
/// outputs written by atomic rename, so this removes a per-request filesystem
/// syscall without serving a stale path for long.
const CACHE_REVALIDATE_TTL: Duration = Duration::from_secs(2);

impl State {
    fn clear_cache(&self) {
        self.cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn provider_context(&self) -> ProviderContext {
        let cfg = Arc::new(self.fetcher.config().clone());
        let client = crate::http::build_client().unwrap_or_else(|_| reqwest::Client::new());
        let limiter = Arc::new(RateLimiters::new(
            cfg.max_global_concurrency,
            cfg.max_host_concurrency,
            cfg.host_min_interval,
        ));
        ProviderContext {
            client,
            config: cfg,
            limiter,
        }
    }

    fn record_results(&self, job_id: Option<&str>, results: &[PaperResult]) {
        {
            let mut by_key = self
                .results_by_key
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for res in results {
                if let Some(doi) = &res.doi {
                    by_key.insert(format!("doi:{}", doi.to_ascii_lowercase()), res.clone());
                    by_key.insert(doi.to_ascii_lowercase(), res.clone());
                }
                if let Some(pmid) = &res.pmid {
                    by_key.insert(format!("pmid:{pmid}"), res.clone());
                }
                if let Some(pmcid) = &res.pmcid {
                    by_key.insert(format!("pmcid:{}", pmcid.to_ascii_lowercase()), res.clone());
                }
                if let Some(arxiv) = &res.arxiv_id {
                    by_key.insert(format!("arxiv:{arxiv}"), res.clone());
                }
            }
        }
        if let Some(jid) = job_id {
            self.job_results
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(jid.to_string(), results.to_vec());
        }
    }

    async fn fetch_papers(
        &self,
        papers: Vec<PaperRef>,
        job_id: String,
        interactive: bool,
    ) -> Vec<PaperResult> {
        let total = papers.len();
        let mut slots: Vec<Option<PaperResult>> = vec![None; total];
        let mut misses: Vec<(usize, PaperRef)> = Vec::new();
        {
            let cache = self.cache.read().unwrap_or_else(|e| e.into_inner());
            for (idx, paper) in papers.into_iter().enumerate() {
                let start = Instant::now();
                let key = paper.key();
                let hit = cache.get(&key).and_then(|entry| {
                    if entry.checked_at.elapsed() < CACHE_REVALIDATE_TTL {
                        return Some(entry.result.clone());
                    }
                    let current = entry.result.artifact.as_ref().and_then(|a| stamp(&a.path));
                    (current == Some(entry.stamp)).then(|| entry.result.clone())
                });
                if let Some(mut cached) = hit {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    cached.elapsed_ms = elapsed_ms;
                    cached.telemetry.latency_ms = elapsed_ms;
                    cached.telemetry.cache_tier = CacheTier::WarmCache;
                    cached.telemetry.browser_opens = 0;
                    cached.telemetry.manual_interventions = 0;
                    cached.telemetry.coalesced = false;
                    self.events.task_completed(
                        &key,
                        cached.doi.as_deref(),
                        cached.status,
                        cached.telemetry.clone(),
                    );
                    slots[idx] = Some(cached);
                } else {
                    misses.push((idx, paper));
                }
            }
        }
        tracing::debug!(total, misses = misses.len(), "daemon fetch cache check");
        if !misses.is_empty() {
            let batch: Vec<PaperRef> = misses.iter().map(|(_, p)| p.clone()).collect();
            let options = FetchOptions {
                interactive_manual: interactive,
                cache_tier_hint: CacheTier::WarmDaemon,
                ..Default::default()
            };
            let fetched = self
                .fetcher
                .fetch_many_with_options(batch, &job_id, options)
                .await;
            let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
            for ((idx, paper), result) in misses.into_iter().zip(fetched.into_iter()) {
                if let Some(artifact) = &result.artifact {
                    if let Some(s) = stamp(&artifact.path) {
                        cache.insert(
                            paper.key(),
                            CacheEntry {
                                result: result.clone(),
                                stamp: s,
                                checked_at: Instant::now(),
                            },
                        );
                    }
                }
                slots[idx] = Some(result);
            }
        }
        let results: Vec<PaperResult> = slots
            .into_iter()
            .map(|r| r.expect("every slot filled"))
            .collect();
        self.record_results(Some(&job_id), &results);
        results
    }

    async fn fetch_batch_job(
        &self,
        job_id: Option<String>,
        name: Option<String>,
        papers: Vec<PaperRef>,
        interactive: bool,
    ) -> Result<Value> {
        let options = FetchOptions {
            interactive_manual: interactive,
            cache_tier_hint: CacheTier::WarmDaemon,
            ..Default::default()
        };
        let (summary, results) = self
            .fetcher
            .fetch_batch_job(job_id, name, papers, options)
            .await?;
        {
            let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
            for res in &results {
                if let Some(artifact) = &res.artifact {
                    if let Some(s) = stamp(&artifact.path) {
                        let key = res
                            .doi
                            .as_deref()
                            .map(|d| format!("doi:{}", d.to_ascii_lowercase()))
                            .unwrap_or_else(|| "unknown".into());
                        if key != "unknown" {
                            cache.insert(
                                key,
                                CacheEntry {
                                    result: res.clone(),
                                    stamp: s,
                                    checked_at: Instant::now(),
                                },
                            );
                        }
                    }
                }
            }
        }
        self.record_results(Some(&summary.job_id), &results);
        Ok(json!({
            "job_id": summary.job_id,
            "summary": summary,
            "results": results,
        }))
    }

    async fn reload_auth(&self) -> Result<bool> {
        self.clear_cache();
        self.fetcher.reload_auth().await
    }

    async fn session_status(&self) -> SessionStatusReport {
        self.fetcher.session_status().await
    }

    async fn session_status_with_zotero(&self) -> Result<Value> {
        let report = self.session_status().await;
        let zotero_ok = ZoteroClient::new(&self.fetcher.config().zotero_base_url)
            .ok()
            .map(|c| async move {
                tokio::time::timeout(Duration::from_millis(600), c.probe())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .is_some_and(|id| !id.is_empty())
            });
        let zotero_ok = match zotero_ok {
            Some(fut) => fut.await,
            None => false,
        };
        let mut val = serde_json::to_value(&report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("zotero_ok".into(), Value::Bool(zotero_ok));
        }
        Ok(val)
    }

    async fn trigger_manual_unlock(&self, req: ManualUnlockRequest) -> Result<Value> {
        self.clear_cache();
        self.fetcher.trigger_manual_unlock(req).await
    }

    async fn confirm_manual_action(&self, action_id: &str) -> Result<Value> {
        self.clear_cache();
        self.fetcher.confirm_manual_action(action_id).await
    }

    async fn search(&self, params: Value) -> Result<Value> {
        let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| FetchError::InvalidInput("search requires non-empty `query`".into()))?
            .to_string();
        let sources = params
            .get("sources")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(parse_search_source)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sort = params
            .get("sort")
            .and_then(|v| v.as_str())
            .map(parse_search_sort)
            .unwrap_or_default();
        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, 100))
            .unwrap_or(25);
        let sq = SearchQuery {
            query,
            year_from: params
                .get("year_from")
                .and_then(|v| v.as_u64())
                .map(|y| y as u16),
            year_to: params
                .get("year_to")
                .and_then(|v| v.as_u64())
                .map(|y| y as u16),
            oa_only: params
                .get("oa_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            journal: params
                .get("journal")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            author: params
                .get("author")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            sources,
            limit,
            sort,
        };
        let pctx = self.provider_context();
        let resp = search::federated_search(&sq, &pctx).await?;
        Ok(serde_json::to_value(resp)?)
    }

    async fn parse_input(&self, params: Value) -> Result<Value> {
        let mut batch = if let Some(b64) = params.get("content_base64").and_then(|v| v.as_str()) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| FetchError::InvalidInput(format!("invalid base64 payload: {e}")))?;
            let filename = params.get("filename").and_then(|v| v.as_str());
            input_parser::parse_bytes(filename, &bytes)?
        } else if let Some(text) = params.get("text").and_then(|v| v.as_str()) {
            input_parser::parse_text(text)
        } else {
            return Err(FetchError::InvalidInput(
                "parse-input requires `text` or `content_base64`".into(),
            ));
        };

        // Optionally resolve title-only entries if explicitly requested.
        if params
            .get("resolve_metadata")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let pctx = self.provider_context();
            for item in &mut batch.items {
                if !item.has_primary_id() && item.title.is_some() {
                    if let Ok(Some(meta)) = search::resolve_parsed_item(item, &pctx).await {
                        if item.doi.is_none() {
                            item.doi = meta.doi;
                        }
                        if item.pmid.is_none() {
                            item.pmid = meta.pmid;
                        }
                        if item.pmcid.is_none() {
                            item.pmcid = meta.pmcid;
                        }
                        if item.arxiv_id.is_none() {
                            item.arxiv_id = meta.arxiv_id;
                        }
                        item.needs_metadata_resolution = false;
                    }
                }
            }
        }

        let mut val = serde_json::to_value(&batch)?;
        if let Some(items) = val.get_mut("items").and_then(|v| v.as_array_mut()) {
            for (idx, item_val) in items.iter_mut().enumerate() {
                if let Some(item) = batch.items.get(idx) {
                    let prediction = predict_quick_channel(item);
                    if let Some(obj) = item_val.as_object_mut() {
                        obj.insert("prediction".into(), Value::String(prediction.into()));
                    }
                }
            }
        }
        Ok(val)
    }

    async fn control_job(&self, params: Value) -> Result<Value> {
        let job_id = params
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| FetchError::InvalidInput("control_job requires `job_id`".into()))?
            .to_string();
        let cmd_raw = params
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .ok_or_else(|| FetchError::InvalidInput("control_job requires `command`".into()))?;
        let cmd = parse_job_control_command(cmd_raw)?;
        let summary = self.fetcher.control_job(&job_id, cmd)?;

        if matches!(cmd, JobControlCommand::Resume | JobControlCommand::RetryFailed) {
            let pending = self.fetcher.job_manager().pending_papers_for_resume(&job_id);
            if !pending.is_empty() {
                let fetcher = self.fetcher.clone();
                let jid = job_id.clone();
                let jobs_ref = self.fetcher.job_manager().clone();
                let events_ref = self.events.clone();
                tokio::spawn(async move {
                    for p in &pending {
                        let _ = jobs_ref.transition_paper(
                            &jid,
                            &p.key(),
                            PaperLifecycleState::RacingLanes,
                            Some(LaneMask::OPENALEX.union(LaneMask::UNPAYWALL)),
                            Some("resumed via daemon control_job".into()),
                            None,
                            None,
                        );
                        events_ref.paper_lifecycle(
                            &p.key(),
                            p.doi.as_deref(),
                            "racing_lanes",
                            Some(&jid),
                            Some("resumed"),
                        );
                    }
                    let opts = FetchOptions {
                        cache_tier_hint: CacheTier::WarmDaemon,
                        ..Default::default()
                    };
                    let _ = fetcher.fetch_many_with_options(pending, &jid, opts).await;
                    if let Some(s) = jobs_ref.get_summary(&jid) {
                        events_ref.job_updated(crate::domain::JobSummary {
                            job_id: s.job_id,
                            name: Some(s.name),
                            state: s.state.as_str().to_string(),
                            total: s.total,
                            counts: s.counts,
                            completed: s.completed_count,
                            failed: s.failed_count,
                            papers_per_sec: s.papers_per_sec,
                            eta_ms: s.eta_ms,
                            updated_at_ms: s.updated_at_ms,
                        });
                    }
                });
            }
        }

        Ok(serde_json::to_value(summary)?)
    }

    async fn export_citations(&self, params: Value) -> Result<Value> {
        let fmt_str = params
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("bibtex");
        let format = CitationFormat::from_str_loose(fmt_str)?;

        let mut refs: Vec<PaperRef> = Vec::new();
        if let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) {
            if let Some(job) = self.fetcher.job_manager().get_job(job_id) {
                for key in &job.order {
                    if let Some(rec) = job.papers.get(key) {
                        refs.push(rec.paper.clone());
                    }
                }
            } else if let Some(cached) = self
                .job_results
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(job_id)
            {
                for res in cached {
                    refs.push(paper_ref_from_result(res));
                }
            }
        }
        if let Some(dois) = params.get("dois").and_then(|v| v.as_array()) {
            for raw in dois.iter().filter_map(|v| v.as_str()) {
                if let Ok(pref) = PaperRef::parse_input(raw) {
                    refs.push(pref);
                }
            }
        }
        if refs.is_empty() {
            return Err(FetchError::InvalidInput(
                "export_citations requires `dois` or a valid `job_id`".into(),
            ));
        }

        let pctx = self.provider_context();
        let resolved = search::resolve_batch_metadata(&refs, &pctx)
            .await
            .unwrap_or_default();
        let mut by_key: HashMap<String, CitationRecord> = HashMap::new();
        for m in &resolved {
            by_key.insert(m.query_key.clone(), CitationRecord::from(m));
            if let Some(d) = &m.doi {
                by_key.insert(format!("doi:{}", d.to_ascii_lowercase()), CitationRecord::from(m));
            }
        }
        let records: Vec<CitationRecord> = refs
            .iter()
            .map(|r| {
                by_key
                    .get(&r.key())
                    .cloned()
                    .unwrap_or_else(|| CitationRecord::from(r))
            })
            .collect();

        let content = export::export_citations(&records, format);
        let filename = format!("paperforge-citations.{}", format.extension());
        if let Some(out_path) = params.get("output_path").and_then(|v| v.as_str()) {
            export::write_citations_file(std::path::Path::new(out_path), &records, format)?;
        }
        Ok(json!({
            "format": format,
            "filename": filename,
            "mime": format.mime_type(),
            "count": records.len(),
            "content": content,
        }))
    }

    async fn export_paperforge(&self, params: Value) -> Result<Value> {
        let ensure_pdf = params
            .get("ensure_pdf")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let extract_pdf_markdown = params
            .get("extract_pdf_markdown")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let bundle_dir = params
            .get("output_dir")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.fetcher.config().output_dir.join("paperforge_bundle"));

        let mut targets: Vec<PaperResult> = Vec::new();
        if let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) {
            if let Some(cached) = self
                .job_results
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(job_id)
                .cloned()
            {
                targets.extend(cached);
            } else if let Some(job) = self.fetcher.job_manager().get_job(job_id) {
                let by_key = self
                    .results_by_key
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                for key in &job.order {
                    if let Some(res) = by_key.get(key) {
                        targets.push(res.clone());
                    } else if let Some(rec) = job.papers.get(key) {
                        if let Some(path_str) = &rec.artifact_path {
                            let p = PathBuf::from(path_str);
                            if p.exists() {
                                targets.push(synthesized_local_result(&rec.paper, p));
                            }
                        }
                    }
                }
            }
        }
        if let Some(dois) = params.get("dois").and_then(|v| v.as_array()) {
            let mut missing_papers = Vec::new();
            {
                let by_key = self
                    .results_by_key
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                for raw in dois.iter().filter_map(|v| v.as_str()) {
                    let norm = raw.trim().to_ascii_lowercase();
                    if let Some(res) = by_key
                        .get(&norm)
                        .or_else(|| by_key.get(&format!("doi:{norm}")))
                    {
                        targets.push(res.clone());
                    } else if let Ok(pref) = PaperRef::parse_input(raw) {
                        missing_papers.push(pref);
                    }
                }
            }
            if !missing_papers.is_empty() {
                let fetched = self
                    .fetch_papers(missing_papers, Uuid::new_v4().to_string(), false)
                    .await;
                targets.extend(fetched);
            }
        }

        if targets.is_empty() {
            return Err(FetchError::InvalidInput(
                "export_paperforge found no matching fetched results".into(),
            ));
        }

        let opts = ExportBundleOptions {
            copy_artifacts: true,
            extract_pdf_markdown,
            prefer_browser_pdf: ensure_pdf && self.fetcher.config().browser_enabled,
            discover_supplementary: true,
        };
        let browser_ref = if opts.prefer_browser_pdf {
            Some(self.fetcher.browser_manager().as_ref())
        } else {
            None
        };
        let bundle =
            format_adapter::export_for_paperforge_with_options(&targets, &bundle_dir, &opts, browser_ref)
                .await?;
        let manifest_path = bundle_dir.join("paperforge-manifest.v2.json");
        Ok(json!({
            "manifest_path": manifest_path,
            "bundle_dir": bundle.bundle_dir,
            "count": bundle.items.len(),
            "skipped_count": bundle.skipped.len(),
            "items": bundle.items,
            "skipped": bundle.skipped,
        }))
    }

    async fn render_pdf(&self, params: Value) -> Result<Value> {
        let explicit_path = params
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let doi_opt = params
            .get("doi")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let paper_opt: Option<PaperRef> = params
            .get("paper")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .or_else(|| doi_opt.as_deref().and_then(|d| PaperRef::parse_input(d).ok()));
        let save_path = params
            .get("save_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let canonical = if let Some(path) = explicit_path {
            load_canonical_from_path(&path, paper_opt.as_ref())?
        } else {
            let lookup_key = paper_opt
                .as_ref()
                .map(|p| p.key())
                .or_else(|| doi_opt.as_deref().map(|d| format!("doi:{}", d.to_ascii_lowercase())))
                .ok_or_else(|| {
                    FetchError::InvalidInput("render_pdf requires `path`, `doi`, or `paper`".into())
                })?;

            // 1. Check in-memory results or EventBus snapshot for existing canonical/artifact path.
            let mut candidate_path: Option<PathBuf> = {
                let by_key = self
                    .results_by_key
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                by_key.get(&lookup_key).and_then(|r| {
                    r.format_info
                        .as_ref()
                        .and_then(|f| f.canonical_json_path.clone())
                        .or_else(|| r.artifact.as_ref().map(|a| a.path.clone()))
                })
            };
            if candidate_path.is_none() {
                let snap = self.events.snapshot();
                if let Some(ps) = snap.papers.get(&lookup_key) {
                    candidate_path = ps
                        .canonical_json_path
                        .as_deref()
                        .or(ps.path.as_deref())
                        .map(PathBuf::from);
                }
            }
            // 2. Otherwise fetch on demand if we have a PaperRef.
            if candidate_path.as_ref().is_none_or(|p| !p.is_file()) {
                let pref = paper_opt.clone().ok_or_else(|| {
                    FetchError::InvalidInput("render_pdf could not resolve a local file or PaperRef".into())
                })?;
                let fetched = self
                    .fetch_papers(vec![pref], Uuid::new_v4().to_string(), false)
                    .await;
                if let Some(first) = fetched.into_iter().next() {
                    candidate_path = first
                        .format_info
                        .as_ref()
                        .and_then(|f| f.canonical_json_path.clone())
                        .or_else(|| first.artifact.as_ref().map(|a| a.path.clone()));
                }
            }
            let path = candidate_path.ok_or_else(|| {
                FetchError::InvalidInput(format!("no verified artifact available for {lookup_key}"))
            })?;
            load_canonical_from_path(&path, paper_opt.as_ref())?
        };

        let browser_ref = if self.fetcher.config().browser_enabled {
            Some(self.fetcher.browser_manager().as_ref())
        } else {
            None
        };
        let rendered = if let Some(out) = save_path.as_deref() {
            format_adapter::render_journal_pdf_to_path(&canonical, out, browser_ref).await?
        } else {
            format_adapter::render_journal_pdf_bytes(&canonical, browser_ref).await?
        };
        let pdf_base64 = base64::engine::general_purpose::STANDARD.encode(&rendered.bytes);
        Ok(json!({
            "pdf_base64": pdf_base64,
            "filename": rendered.filename,
            "engine": rendered.engine.as_str(),
            "sha256": rendered.sha256,
            "bytes": rendered.bytes.len(),
            "save_path": save_path,
        }))
    }

    async fn handle(&self, req: DaemonRequest) -> DaemonResponse {
        let id = req.id().clone();
        let result: Result<Value> = match req {
            DaemonRequest::Ping { .. } => Ok(Value::String("pong".into())),
            DaemonRequest::Fetch {
                papers,
                job_id,
                interactive,
                ..
            } => {
                let job_id = job_id.unwrap_or_else(|| Uuid::new_v4().to_string());
                let results = self.fetch_papers(papers, job_id, interactive).await;
                serde_json::to_value(results).map_err(FetchError::from)
            }
            DaemonRequest::BatchFetch {
                papers,
                job_id,
                name,
                interactive,
                ..
            } => {
                self.fetch_batch_job(job_id, name, papers, interactive)
                    .await
            }
            DaemonRequest::Check { paper, .. } => {
                serde_json::to_value(self.fetcher.check(&paper).await).map_err(FetchError::from)
            }
            DaemonRequest::Pending { limit, .. } => self
                .fetcher
                .ledger()
                .list_pending(limit.unwrap_or(100))
                .and_then(|rows: Vec<PendingRow>| {
                    serde_json::to_value(rows).map_err(FetchError::from)
                }),
            DaemonRequest::State { .. } => {
                serde_json::to_value(self.events.snapshot()).map_err(FetchError::from)
            }
            DaemonRequest::Subscribe { .. } => Err(FetchError::InvalidInput(
                "subscribe is handled as a streaming connection".into(),
            )),
            DaemonRequest::ReloadAuth { .. } => self
                .reload_auth()
                .await
                .and_then(|value| serde_json::to_value(value).map_err(FetchError::from)),
            DaemonRequest::SessionStatus { .. } => {
                serde_json::to_value(self.session_status().await).map_err(FetchError::from)
            }
            DaemonRequest::Search {
                query,
                year_from,
                year_to,
                oa_only,
                journal,
                author,
                sources,
                limit,
                sort,
                ..
            } => {
                self.search(json!({
                    "query": query,
                    "year_from": year_from,
                    "year_to": year_to,
                    "oa_only": oa_only,
                    "journal": journal,
                    "author": author,
                    "sources": sources,
                    "limit": limit,
                    "sort": sort,
                }))
                .await
            }
            DaemonRequest::ParseInput {
                text,
                filename,
                content_base64,
                ..
            } => {
                self.parse_input(json!({
                    "text": text,
                    "filename": filename,
                    "content_base64": content_base64,
                }))
                .await
            }
            DaemonRequest::JobStatus { job_id, .. } => match job_id {
                Some(jid) => match self.fetcher.job_manager().get_summary(&jid) {
                    Some(sum) => serde_json::to_value(sum).map_err(FetchError::from),
                    None => Err(FetchError::InvalidInput(format!("unknown job_id: {jid}"))),
                },
                None => serde_json::to_value(self.fetcher.job_manager().list_summaries())
                    .map_err(FetchError::from),
            },
            DaemonRequest::ControlJob {
                job_id, command, ..
            } => self
                .control_job(json!({ "job_id": job_id, "command": command }))
                .await,
            DaemonRequest::ExportCitations {
                format,
                dois,
                job_id,
                output_path,
                ..
            } => {
                self.export_citations(json!({
                    "format": format,
                    "dois": dois,
                    "job_id": job_id,
                    "output_path": output_path,
                }))
                .await
            }
            DaemonRequest::ExportPaperforge {
                job_id,
                dois,
                output_dir,
                ensure_pdf,
                extract_pdf_markdown,
                ..
            } => {
                self.export_paperforge(json!({
                    "job_id": job_id,
                    "dois": dois,
                    "output_dir": output_dir,
                    "ensure_pdf": ensure_pdf,
                    "extract_pdf_markdown": extract_pdf_markdown,
                }))
                .await
            }
            DaemonRequest::RenderJournalPdf {
                path,
                doi,
                paper,
                save_path,
                ..
            } => {
                self.render_pdf(json!({
                    "path": path,
                    "doi": doi,
                    "paper": paper,
                    "save_path": save_path,
                }))
                .await
            }
            DaemonRequest::TriggerManualUnlock {
                action_id,
                paper,
                doi,
                url,
                publisher,
                channel,
                scope,
                school_type,
                timeout_secs,
                ..
            } => {
                let unlock_req = ManualUnlockRequest {
                    action_id,
                    paper,
                    doi,
                    url,
                    publisher,
                    channel,
                    scope,
                    school_type,
                    timeout_secs,
                };
                self.trigger_manual_unlock(unlock_req).await
            }
            DaemonRequest::ConfirmManualAction { action_id, .. } => {
                self.confirm_manual_action(&action_id).await
            }
            DaemonRequest::Shutdown { .. } => {
                let _ = self.shutdown_tx.send(true);
                Ok(json!({ "shutting_down": true }))
            }
        };
        match result {
            Ok(result) => DaemonResponse {
                id,
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => DaemonResponse {
                id,
                ok: false,
                result: None,
                error: Some(error.to_string()),
            },
        }
    }
}

struct DaemonUiBridge {
    state: Arc<State>,
}

impl UiCommandHandler for DaemonUiBridge {
    fn fetch(
        &self,
        papers: Vec<PaperRef>,
        interactive: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            self.state
                .fetch_batch_job(None, None, papers, interactive)
                .await
        })
    }

    fn start_manual(
        &self,
        req: ManualStartRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            self.state
                .trigger_manual_unlock(req.into_unlock_request())
                .await
        })
    }

    fn reload_auth(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            let present = self.state.reload_auth().await?;
            let sessions = self.state.session_status_with_zotero().await?;
            Ok(json!({
                "reloaded": present,
                "sessions": sessions,
            }))
        })
    }

    fn sessions(&self) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.session_status_with_zotero().await })
    }

    fn search(&self, params: Value) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.search(params).await })
    }

    fn parse_input(
        &self,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.parse_input(params).await })
    }

    fn control_job(
        &self,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.control_job(params).await })
    }

    fn export_citations(
        &self,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.export_citations(params).await })
    }

    fn export_paperforge(
        &self,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.export_paperforge(params).await })
    }

    fn render_pdf(
        &self,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.state.render_pdf(params).await })
    }
}

/// Extract a [`format_adapter::CanonicalFulltext`] from a local `.json` (canonical),
/// `.md` (Obsidian Clipper YAML Markdown), `.xml`/`.nxml` (JATS XML), `.html`/`.htm` (HTML),
/// or `.pdf` file.
pub fn load_canonical_from_path(
    path: &std::path::Path,
    expected: Option<&PaperRef>,
) -> Result<format_adapter::CanonicalFulltext> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "json" => {
            let bytes = std::fs::read(path)?;
            Ok(serde_json::from_slice(&bytes)?)
        }
        "md" | "markdown" => {
            let raw = std::fs::read_to_string(path)?;
            format_adapter::parse_clipper_markdown(&raw, expected)
        }
        "xml" | "nxml" => {
            format_adapter::extract_canonical(path, crate::domain::Format::JatsXml, expected)
        }
        "html" | "htm" | "xhtml" => {
            format_adapter::extract_canonical(path, crate::domain::Format::Html, expected)
        }
        _ => format_adapter::extract_canonical(path, crate::domain::Format::Pdf, expected),
    }
}

fn parse_search_source(raw: &str) -> Option<SearchSource> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "openalex" => Some(SearchSource::OpenAlex),
        "crossref" => Some(SearchSource::Crossref),
        "pubmed" => Some(SearchSource::PubMed),
        "europepmc" | "europe_pmc" => Some(SearchSource::EuropePmc),
        "arxiv" => Some(SearchSource::Arxiv),
        "biorxiv" => Some(SearchSource::Biorxiv),
        "medrxiv" => Some(SearchSource::Medrxiv),
        "semantic_scholar" | "s2" => Some(SearchSource::SemanticScholar),
        _ => None,
    }
}

fn parse_search_sort(raw: &str) -> SearchSort {
    match raw.trim().to_ascii_lowercase().as_str() {
        "citations" | "cited_by_count" => SearchSort::Citations,
        "year_desc" | "year" | "recent" => SearchSort::YearDesc,
        _ => SearchSort::Relevance,
    }
}

fn parse_job_control_command(raw: &str) -> Result<JobControlCommand> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pause" => Ok(JobControlCommand::Pause),
        "resume" => Ok(JobControlCommand::Resume),
        "cancel" => Ok(JobControlCommand::Cancel),
        "retry_failed" | "retry-failed" => Ok(JobControlCommand::RetryFailed),
        other => Err(FetchError::InvalidInput(format!(
            "unsupported job command `{other}` (expected pause|resume|cancel|retry_failed)"
        ))),
    }
}

fn predict_quick_channel(item: &input_parser::ParsedInputItem) -> &'static str {
    if item.arxiv_id.is_some() || item.pmcid.is_some() {
        return "oa_direct";
    }
    if let Some(url) = item.url.as_deref() {
        let lower = url.to_ascii_lowercase();
        if lower.contains("arxiv.org")
            || lower.contains("biorxiv.org")
            || lower.contains("medrxiv.org")
            || lower.contains("pmc.ncbi.nlm.nih.gov")
            || lower.contains("mdpi.com")
        {
            return "oa_direct";
        }
    }
    if let Some(doi) = item.doi.as_deref() {
        if doi.starts_with("10.3390/") || doi.starts_with("10.1101/") || doi.starts_with("10.48550/")
        {
            return "oa_direct";
        }
        return "needs_institution";
    }
    "unknown"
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

fn synthesized_local_result(paper: &PaperRef, path: PathBuf) -> PaperResult {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let format = match ext.as_str() {
        "xml" | "nxml" => crate::domain::Format::JatsXml,
        "html" | "htm" => crate::domain::Format::Html,
        _ => crate::domain::Format::Pdf,
    };
    let mut pr = PaperResult::new(paper);
    pr.status = crate::domain::OutcomeStatus::FoundLocal;
    pr.artifact = Some(crate::domain::Artifact {
        path,
        sha256: String::new(),
        bytes: 0,
        format,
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
    pr
}

/// Bind a listener and return its actual address (including an OS-assigned port).
pub async fn bind_daemon(addr: &str) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    Ok((listener, bound))
}

/// Serve concurrent persistent JSON-lines TCP clients until Ctrl+C or `Shutdown` request.
pub async fn serve(config: Config, addr: &str) -> Result<()> {
    let options = DaemonOptions {
        ui_listen: config.ui_listen.clone(),
        open_hud: false,
    };
    serve_with_options(config, addr, options).await
}

/// Serve the daemon with optional embedded HTTP/SSE HUD server and auto-launch flag.
pub async fn serve_with_options(config: Config, addr: &str, options: DaemonOptions) -> Result<()> {
    let (listener, bound) = bind_daemon(addr).await?;
    eprintln!("paperforge-fetch daemon listening on {bound}");
    serve_listener_with_options(config, listener, options).await
}

pub async fn serve_listener(config: Config, listener: TcpListener) -> Result<()> {
    serve_listener_with_options(config, listener, DaemonOptions::default()).await
}

pub async fn serve_listener_with_options(
    config: Config,
    listener: TcpListener,
    options: DaemonOptions,
) -> Result<()> {
    let fetcher = Fetcher::new(config)?;
    serve_with_fetcher(fetcher, listener, options).await
}

/// Serve a pre-constructed `Fetcher` (enabling deterministic mock-backend daemon tests).
pub async fn serve_with_fetcher(
    fetcher: Fetcher,
    listener: TcpListener,
    options: DaemonOptions,
) -> Result<()> {
    fetcher.prewarm_connections();
    let events = fetcher.events().clone();
    let institution = fetcher.institution().clone();
    let listen_addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    events.daemon_started(&listen_addr);
    if institution.is_webvpn() || institution.ticket_present() {
        let probe_events = events.clone();
        tokio::spawn(async move {
            let probe = institution.probe().await;
            let (state, session_valid) = if !probe.reachable {
                ("unreachable", None)
            } else if probe.session_valid {
                ("valid", Some(true))
            } else if !probe.ticket_present {
                ("missing", Some(false))
            } else {
                ("expired", Some(false))
            };
            probe_events.webvpn_status(
                state,
                probe.ticket_present,
                session_valid,
                probe.message.as_deref(),
            );
        });
    } else {
        events.webvpn_status(
            if institution.ticket_present() {
                "present"
            } else {
                "missing"
            },
            institution.ticket_present(),
            None,
            Some("direct mode / no WebVPN ticket loaded"),
        );
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = Arc::new(State {
        fetcher: Arc::new(fetcher),
        events: events.clone(),
        cache: RwLock::new(HashMap::new()),
        results_by_key: RwLock::new(HashMap::new()),
        job_results: RwLock::new(HashMap::new()),
        shutdown_tx: shutdown_tx.clone(),
    });

    let ui_task = if let Some(ui_addr) = options.ui_listen.as_deref() {
        let bridge: Arc<dyn UiCommandHandler> = Arc::new(DaemonUiBridge {
            state: state.clone(),
        });
        let (bound_ui, handle) =
            spawn_ui_server(ui_addr, events.clone(), bridge, shutdown_rx.clone()).await?;
        let hud_url = default_hud_url(bound_ui);
        events.daemon_ui_ready(&hud_url);
        eprintln!("paperforge-fetch HUD listening on {hud_url}");
        if options.open_hud {
            if let Err(err) = launch_hud_window(&hud_url, 540, 700) {
                tracing::warn!(error = %err, "failed to open floating HUD window");
            }
        }
        Some(handle)
    } else {
        None
    };

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut accept_err: Option<std::io::Error> = None;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let stream = tokio::select! {
            _ = &mut ctrl_c => {
                let _ = shutdown_tx.send(true);
                break;
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    accept_err = Some(error);
                    let _ = shutdown_tx.send(true);
                    break;
                }
            }
        };
        stream.set_nodelay(true)?;
        let state = state.clone();
        let conn_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, state, conn_shutdown).await;
        });
    }

    state.events.daemon_stopping("shutdown");
    state.fetcher.shutdown().await;
    state
        .events
        .webvpn_status("stopped", false, None, Some("daemon shutdown"));
    if let Some(handle) = ui_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    if let Some(error) = accept_err {
        return Err(error.into());
    }
    Ok(())
}

async fn handle_connection(
    stream: TcpStream,
    state: Arc<State>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        let request = match serde_json::from_str::<DaemonRequest>(&line) {
            Ok(request) => request,
            Err(error) => {
                let response = DaemonResponse {
                    id: Value::Null,
                    ok: false,
                    result: None,
                    error: Some(error.to_string()),
                };
                write_json_line(&mut write, &response).await?;
                continue;
            }
        };
        if let DaemonRequest::Subscribe { id } = request {
            let snapshot = state.events.snapshot();
            let ack = DaemonResponse {
                id,
                ok: true,
                result: Some(serde_json::json!({ "snapshot": snapshot })),
                error: None,
            };
            write_json_line(&mut write, &ack).await?;
            let mut rx = state.events.subscribe();
            loop {
                tokio::select! {
                    event = rx.recv() => match event {
                        Ok(event) => write_json_line(&mut write, &event).await?,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    incoming = lines.next_line() => {
                        let _ = incoming;
                        break;
                    }
                }
            }
            break;
        }
        let is_shutdown = matches!(request, DaemonRequest::Shutdown { .. });
        let response = state.handle(request).await;
        write_json_line(&mut write, &response).await?;
        if is_shutdown {
            break;
        }
    }
    Ok(())
}

async fn write_json_line<T: Serialize>(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    write.write_all(&bytes).await?;
    write.write_all(b"\n").await?;
    write.flush().await?;
    Ok(())
}

/// Send one request on a new TCP connection.
pub async fn request(addr: &str, req: &DaemonRequest) -> Result<DaemonResponse> {
    let mut connection = DaemonConnection::connect(addr).await?;
    connection.send(req).await
}

/// A reusable JSON-lines connection for multiple requests.
pub struct DaemonConnection {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl DaemonConnection {
    pub async fn connect(addr: &str) -> Result<Self> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        let (read, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(read),
            writer,
        })
    }

    pub async fn send(&mut self, req: &DaemonRequest) -> Result<DaemonResponse> {
        let request = serde_json::to_vec(req)?;
        self.writer.write_all(&request).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;
        let mut line = String::new();
        if self.reader.read_line(&mut line).await? == 0 {
            return Err(FetchError::Provider("daemon closed the connection".into()));
        }
        Ok(serde_json::from_str(&line)?)
    }
}
