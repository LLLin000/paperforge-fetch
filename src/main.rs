//! Thin CLI for PaperForge-fetch.

use clap::{Parser, Subcommand};
use paperforge_fetch::config::Config;
use paperforge_fetch::daemon::{DaemonConnection, DaemonOptions, DaemonRequest};
use paperforge_fetch::domain::{
    CacheTier, FetchOptions, ManualUnlockRequest, OutcomeStatus, PaperRef, PaperResult,
    ProviderContext, SessionStatusReport,
};
use paperforge_fetch::error::{FetchError, Result};
use paperforge_fetch::export::{self, CitationFormat, CitationRecord};
use paperforge_fetch::format_adapter::{self, ExportBundleOptions};
use paperforge_fetch::input_parser;
use paperforge_fetch::institution::{self, InstitutionClient};
use paperforge_fetch::ledger::Ledger;
use paperforge_fetch::ratelimit::RateLimiters;
use paperforge_fetch::router::Fetcher;
use paperforge_fetch::search::{self, SearchQuery, SearchSort, SearchSource};
use paperforge_fetch::state_machine::{JobControlCommand, JobManager};
use paperforge_fetch::ui_server::launch_hud_window;
use paperforge_fetch::zotero::ZoteroClient;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "paperforge-fetch",
    version,
    about = "PaperForge full-text acquisition engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fetch full text from DOIs, URLs, PMIDs, PMCIDs, arXiv IDs, titles, or .bib/.ris/.csv/.xlsx/.txt files.
    #[command(alias = "get")]
    Fetch {
        #[arg(value_name = "IDENTIFIER")]
        identifiers: Vec<String>,
        #[arg(long, alias = "input-file")]
        input: Option<PathBuf>,
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Emit one final JSON object per line (includes full TaskTelemetry & manual_action).
        #[arg(long)]
        jsonl: bool,
        /// Resolve and show candidates without downloading.
        #[arg(long)]
        dry_run: bool,
        /// Enable the real-Chromium browser fallback (requires --features browser build).
        #[arg(long)]
        browser: bool,
        /// Enable one-shot interactive manual unlock (opens at most 1 browser window if solvable;
        /// never triggers on NOT_ENTITLED).
        #[arg(long, alias = "manual")]
        interactive: bool,
        /// Explicit timeout in seconds when waiting for one-shot manual unlock.
        #[arg(long)]
        manual_timeout_secs: Option<u64>,
        /// Automatically synthesize a searchable PDF + canonical.json + fulltext.md for JATS/HTML results.
        #[arg(long, alias = "md")]
        ensure_pdf: bool,
        /// Custom tidy filename template (e.g. `{first_author}_{year}_{short_title}_{doi}`).
        #[arg(long)]
        filename_template: Option<String>,
        /// Write `download_results.json` and `.csv` report into this directory.
        #[arg(long)]
        report_dir: Option<PathBuf>,
        /// Attach verified PDFs to Zotero 10+ via Local API (prompts once for authorization).
        #[arg(long)]
        zotero_attach: bool,
        /// Optional Zotero collection key for --zotero-attach.
        #[arg(long)]
        collection: Option<String>,
        /// Enable institutional publisher access (campus direct or school WebVPN).
        #[arg(long)]
        institution: bool,
        /// Send the fetch request to a running long-lived daemon instead of
        /// creating a local Fetcher.
        #[arg(long)]
        use_daemon: bool,
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
    },
    /// Execute or resume a persistent publisher-scheduled batch job from any input file.
    Batch {
        /// Input file (.bib, .ris, .csv, .tsv, .xlsx, .jsonl, .txt, .md) unless `--resume` is used.
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// Resume an existing interrupted batch job by job_id.
        #[arg(long)]
        resume: Option<String>,
        #[arg(long)]
        output_dir: Option<PathBuf>,
        #[arg(long)]
        report_dir: Option<PathBuf>,
        #[arg(long)]
        browser: bool,
        #[arg(long, alias = "manual")]
        interactive: bool,
        #[arg(long)]
        institution: bool,
        #[arg(long)]
        ensure_pdf: bool,
        #[arg(long)]
        jsonl: bool,
        #[arg(long)]
        use_daemon: bool,
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
    },
    /// Federated academic search across OpenAlex, Crossref, PubMed, Europe PMC, arXiv, and bioRxiv/medRxiv.
    Search {
        #[arg(value_name = "QUERY")]
        query: String,
        #[arg(long)]
        year_from: Option<u16>,
        #[arg(long)]
        year_to: Option<u16>,
        #[arg(long)]
        oa: bool,
        #[arg(long)]
        journal: Option<String>,
        #[arg(long)]
        author: Option<String>,
        /// Comma-separated sources: openalex,crossref,pubmed,europepmc,arxiv,biorxiv,medrxiv,semantic_scholar
        #[arg(long)]
        sources: Option<String>,
        #[arg(long, default_value = "relevance")]
        sort: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Write resolved identifiers to a queue file (one DOI/ID per line).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Immediately fetch the discovered papers.
        #[arg(long)]
        fetch: bool,
        #[arg(long)]
        json: bool,
    },
    /// List or control persistent batch jobs (list, status, pause, resume, cancel, retry-failed).
    Jobs {
        /// Action: list | status | pause | resume | cancel | retry-failed
        #[arg(default_value = "list")]
        action: String,
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long)]
        use_daemon: bool,
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        #[arg(long)]
        json: bool,
    },
    /// Export citations to BibTeX (.bib), RIS (.ris), CSL-JSON (.json), or EndNote (.enw).
    ExportCitations {
        #[arg(value_name = "IDENTIFIER")]
        identifiers: Vec<String>,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long, default_value = "bib")]
        format: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Export a PaperForge bundle (manifest.v2.json + native/synthesized PDF + canonical.json + fulltext.md).
    ExportPaperforge {
        #[arg(value_name = "IDENTIFIER")]
        identifiers: Vec<String>,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        no_copy: bool,
        #[arg(long)]
        no_md: bool,
        #[arg(long)]
        browser_pdf: bool,
        #[arg(long)]
        json: bool,
    },
    /// Render a journal-typeset selectable PDF from a local XML/HTML/MD/JSON/PDF file or DOI.
    RenderPdf {
        /// Local file path (.xml, .html, .md, .canonical.json, .pdf) or DOI/PMID/arXiv identifier.
        #[arg(value_name = "FILE_OR_DOI")]
        target: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        browser_pdf: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run the native zero-dependency MCP stdio JSON-RPC 2.0 server (logs strictly to stderr).
    Mcp {
        #[arg(long)]
        browser: bool,
        #[arg(long)]
        institution: bool,
    },
    /// One-time onboarding setup wizard (selects school preset, directories, email; zero passwords).
    Init {
        #[arg(long)]
        school: Option<String>,
        #[arg(long)]
        output_dir: Option<PathBuf>,
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        ensure_pdf: bool,
        #[arg(long)]
        json: bool,
    },
    /// View or update non-secret preferences in `<data_dir>/config.env`.
    #[command(name = "config")]
    ConfigCmd {
        /// Subcommand: show | get | set | schools
        #[arg(default_value = "show")]
        action: String,
        key: Option<String>,
        value: Option<String>,
    },
    /// Resolve OA candidates without downloading.
    Check {
        #[arg(value_name = "IDENTIFIER")]
        identifiers: Vec<String>,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Check configuration, directories, ledger, session vault, and optional Zotero Local API.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// List non-terminal results from the ledger.
    Pending {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Run the long-lived TCP JSONL daemon (persistent HTTP/DB/session/result caches + Floating HUD).
    Daemon {
        #[arg(long, default_value = "127.0.0.1:18737")]
        listen: String,
        /// Bind port on 127.0.0.1 for the embedded HTTP/SSE Floating HUD server.
        #[arg(long, default_value_t = 18738)]
        ui_port: u16,
        /// Disable the embedded HTTP/SSE HUD server.
        #[arg(long)]
        no_ui: bool,
        /// Automatically launch the frameless Floating HUD window on startup (detached).
        #[arg(long)]
        hud: bool,
    },
    /// Open the minimalist Floating HUD window attached to a running daemon.
    #[command(alias = "ui")]
    Hud {
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        /// Explicit HUD URL override (otherwise auto-discovered from daemon state).
        #[arg(long)]
        ui_url: Option<String>,
        #[arg(long, default_value_t = 540)]
        width: u32,
        #[arg(long, default_value_t = 700)]
        height: u32,
    },
    /// Inspect personal session vault, campus/WebVPN health, and browser metrics (zero secrets).
    Sessions {
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        /// Force local inspection without querying a running daemon.
        #[arg(long)]
        local: bool,
        #[arg(long)]
        json: bool,
    },
    /// Trigger a one-shot manual unlock (by pending action_id, DOI/URL, or `--channel webvpn`).
    Unlock {
        #[arg(long)]
        action_id: Option<String>,
        #[arg(long)]
        doi: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        timeout_secs: Option<u64>,
        #[arg(long)]
        use_daemon: bool,
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        #[arg(long)]
        json: bool,
    },
    /// Gracefully shut down a running daemon and clean up all managed browser process trees.
    Shutdown {
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
    },
    /// Open a real Chrome window for one-time school WebVPN login and save the
    /// gateway ticket cookie (requires `--features browser` build).
    WebvpnLogin {
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        #[arg(long)]
        browser_executable: Option<PathBuf>,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        headless: bool,
    },
    /// Open a real Chrome window to log in to a publisher site and save its
    /// session cookies to the vault (requires `--features browser` build).
    #[command(alias = "browser-login")]
    PublisherLogin {
        #[arg(value_name = "URL")]
        url: String,
        #[arg(long)]
        publisher: Option<String>,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        #[arg(long)]
        browser_executable: Option<PathBuf>,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Check school WebVPN/campus institutional session state.
    WebvpnProbe {
        #[arg(long)]
        json: bool,
    },
    /// Read the latest event-driven runtime snapshot from the daemon.
    State {
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let worker = std::thread::Builder::new()
        .name("paperforge-main".to_string())
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            runtime.block_on(main_async())
        })
        .expect("spawn main worker");
    worker.join().unwrap_or(ExitCode::FAILURE)
}

async fn main_async() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    load_saved_config_env();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("paperforge-fetch: {error}");
            ExitCode::FAILURE
        }
    }
}

fn saved_config_env_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.env")
}

fn load_saved_config_env() {
    let Ok(cfg) = Config::from_env() else {
        return;
    };
    let path = saved_config_env_path(&cfg.data_dir);
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() && !is_forbidden_secret_key(key) && std::env::var_os(key).is_none() {
                std::env::set_var(key, val);
            }
        }
    }
}

fn is_forbidden_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password") || lower.contains("passwd") || lower.contains("pwd")
}

fn write_config_env_kv(data_dir: &Path, updates: &[(&str, String)]) -> Result<PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    let path = saved_config_env_path(data_dir);
    let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    if let Ok(existing) = std::fs::read_to_string(&path) {
        for line in existing.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                if let Some((k, v)) = trimmed.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
    }
    for (k, v) in updates {
        if is_forbidden_secret_key(k) {
            return Err(FetchError::Config(format!(
                "refusing to store password-like key `{k}`"
            )));
        }
        map.insert((*k).to_string(), v.clone());
    }
    let mut out =
        String::from("# PaperForge-fetch non-secret preferences (never stores passwords)\n");
    for (k, v) in map {
        out.push_str(&format!("{k}={v}\n"));
    }
    std::fs::write(&path, out)?;
    Ok(path)
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Fetch {
            identifiers,
            input,
            output_dir,
            jsonl,
            dry_run,
            browser,
            interactive,
            manual_timeout_secs,
            ensure_pdf,
            filename_template,
            report_dir,
            zotero_attach,
            collection,
            institution,
            use_daemon,
            daemon_addr,
        } => {
            let mut config = Config::from_env()?;
            if let Some(dir) = output_dir {
                config.output_dir = dir;
            }
            if browser || interactive {
                config.browser_enabled = true;
            }
            if interactive {
                config.manual_unlock_enabled = true;
            }
            if let Some(secs) = manual_timeout_secs {
                config.manual_unlock_timeout = std::time::Duration::from_secs(secs.max(5));
            }
            if ensure_pdf {
                config.ensure_pdf = true;
            }
            if let Some(tmpl) = filename_template {
                config.filename_template = Some(tmpl);
            }
            if institution {
                config.institution_enabled = true;
            }
            let zotero_base = config.zotero_base_url.clone();
            let zotero_ensure_pdf = config.ensure_pdf;
            let papers = read_inputs_universal(identifiers, input.as_deref(), &config).await?;
            if papers.is_empty() {
                return Err(FetchError::InvalidInput("no identifiers supplied".into()));
            }
            if use_daemon {
                if dry_run {
                    return Err(FetchError::Config(
                        "--dry-run cannot be combined with --use-daemon".into(),
                    ));
                }
                let papers_for_attach = papers.clone();
                let mut connection = DaemonConnection::connect(&daemon_addr).await?;
                let response = connection
                    .send(&DaemonRequest::Fetch {
                        id: serde_json::json!(1),
                        papers,
                        job_id: Some(Uuid::new_v4().to_string()),
                        interactive,
                    })
                    .await?;
                if !response.ok {
                    return Err(FetchError::Provider(
                        response
                            .error
                            .unwrap_or_else(|| "daemon request failed".to_string()),
                    ));
                }
                let mut results: Vec<PaperResult> =
                    serde_json::from_value(response.result.ok_or_else(|| {
                        FetchError::Provider("daemon returned no result".into())
                    })?)?;
                if zotero_attach {
                    attach_results_to_zotero(
                        &mut results,
                        &papers_for_attach,
                        &zotero_base,
                        collection.as_deref(),
                        zotero_ensure_pdf,
                    )
                    .await?;
                }
                if let Some(rdir) = report_dir.as_deref() {
                    let (json_path, _) =
                        export::write_batch_reports(rdir, "download_results", &results)?;
                    eprintln!("report written: {}", json_path.display());
                }
                print_results(results, jsonl)?;
                return Ok(());
            }
            let fetcher = Fetcher::new(config)?;
            if dry_run {
                for paper in &papers {
                    let check = fetcher.check(paper).await;
                    println!("{}", serde_json::to_string(&check)?);
                }
                fetcher.shutdown().await;
                return Ok(());
            }
            let job_id = Uuid::new_v4().to_string();
            let papers_for_attach = papers.clone();
            let options = FetchOptions {
                interactive_manual: interactive,
                cache_tier_hint: CacheTier::ColdNetwork,
                manual_timeout_secs,
                ..Default::default()
            };
            let mut results = fetcher
                .fetch_many_with_options(papers, &job_id, options)
                .await;
            fetcher.shutdown().await;
            if zotero_attach {
                attach_results_to_zotero(
                    &mut results,
                    &papers_for_attach,
                    &zotero_base,
                    collection.as_deref(),
                    zotero_ensure_pdf,
                )
                .await?;
            }
            if let Some(rdir) = report_dir.as_deref() {
                let (json_path, _) =
                    export::write_batch_reports(rdir, "download_results", &results)?;
                eprintln!("report written: {}", json_path.display());
            }
            print_results(results, jsonl)
        }
        Command::Batch {
            file,
            job_id,
            name,
            resume,
            output_dir,
            report_dir,
            browser,
            interactive,
            institution,
            ensure_pdf,
            jsonl,
            use_daemon,
            daemon_addr,
        } => {
            let mut config = Config::from_env()?;
            if let Some(dir) = output_dir {
                config.output_dir = dir;
            }
            if browser || interactive {
                config.browser_enabled = true;
            }
            if interactive {
                config.manual_unlock_enabled = true;
            }
            if institution {
                config.institution_enabled = true;
            }
            if ensure_pdf {
                config.ensure_pdf = true;
            }

            if use_daemon {
                let mut conn = DaemonConnection::connect(&daemon_addr).await?;
                if let Some(resume_id) = resume {
                    let resp = conn
                        .send(&DaemonRequest::ControlJob {
                            id: serde_json::json!(1),
                            job_id: resume_id,
                            command: "resume".into(),
                        })
                        .await?;
                    if !resp.ok {
                        return Err(FetchError::Provider(
                            resp.error.unwrap_or_else(|| "daemon resume failed".into()),
                        ));
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&resp.result.unwrap_or_default())?
                    );
                    return Ok(());
                }
                let path = file.ok_or_else(|| {
                    FetchError::InvalidInput("batch requires <FILE> or --resume <JOB_ID>".into())
                })?;
                let papers = read_inputs_universal(Vec::new(), Some(&path), &config).await?;
                let resp = conn
                    .send(&DaemonRequest::BatchFetch {
                        id: serde_json::json!(1),
                        papers,
                        job_id,
                        name,
                        interactive,
                    })
                    .await?;
                if !resp.ok {
                    return Err(FetchError::Provider(
                        resp.error
                            .unwrap_or_else(|| "daemon batch fetch failed".into()),
                    ));
                }
                let val = resp.result.unwrap_or_default();
                if let Some(results) = val
                    .get("results")
                    .and_then(|v| serde_json::from_value::<Vec<PaperResult>>(v.clone()).ok())
                {
                    if let Some(rdir) = report_dir.as_deref() {
                        let (jp, _) =
                            export::write_batch_reports(rdir, "download_results", &results)?;
                        eprintln!("report written: {}", jp.display());
                    }
                    print_results(results, jsonl)?;
                } else {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                }
                return Ok(());
            }

            let out_report_dir = report_dir.unwrap_or_else(|| config.output_dir.clone());
            let fetcher = Fetcher::new(config)?;
            let results = if let Some(resume_id) = resume {
                let pending = fetcher.job_manager().pending_papers_for_resume(&resume_id);
                if pending.is_empty() {
                    println!("job {resume_id} has no pending papers to resume");
                    fetcher.shutdown().await;
                    return Ok(());
                }
                let _ = fetcher.control_job(&resume_id, JobControlCommand::Resume);
                let opts = FetchOptions {
                    interactive_manual: interactive,
                    cache_tier_hint: CacheTier::ColdNetwork,
                    ..Default::default()
                };
                let results = fetcher
                    .fetch_many_with_options(pending, &resume_id, opts)
                    .await;
                fetcher.sync_results_to_job(&resume_id, &results);
                results
            } else {
                let path = file.ok_or_else(|| {
                    FetchError::InvalidInput("batch requires <FILE> or --resume <JOB_ID>".into())
                })?;
                let papers =
                    read_inputs_universal(Vec::new(), Some(&path), fetcher.config()).await?;
                if papers.is_empty() {
                    fetcher.shutdown().await;
                    return Err(FetchError::InvalidInput(
                        "no papers parsed from input".into(),
                    ));
                }
                let opts = FetchOptions {
                    interactive_manual: interactive,
                    cache_tier_hint: CacheTier::ColdNetwork,
                    ..Default::default()
                };
                let (summary, results) =
                    fetcher.fetch_batch_job(job_id, name, papers, opts).await?;
                eprintln!(
                    "batch job={} total={} ready={} failed={} manual_required={}",
                    summary.job_id,
                    summary.total,
                    summary.ready_count,
                    summary.failed_count,
                    summary.manual_required_count
                );
                results
            };
            fetcher.shutdown().await;
            let (json_report, _) =
                export::write_batch_reports(&out_report_dir, "download_results", &results)?;
            eprintln!("report written: {}", json_report.display());
            print_results(results, jsonl)
        }
        Command::Search {
            query,
            year_from,
            year_to,
            oa,
            journal,
            author,
            sources,
            sort,
            limit,
            out,
            fetch,
            json,
        } => {
            let config = Config::from_env()?;
            let pctx = build_provider_context(&config)?;
            let parsed_sources = sources
                .as_deref()
                .map(|s| {
                    s.split(',')
                        .filter_map(parse_search_source_cli)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let sq = SearchQuery {
                query,
                year_from,
                year_to,
                oa_only: oa,
                journal,
                author,
                sources: parsed_sources,
                limit: limit.clamp(1, 100),
                sort: parse_search_sort_cli(&sort),
            };
            let resp = search::federated_search(&sq, &pctx).await?;
            if let Some(out_path) = out.as_deref() {
                let mut lines = Vec::new();
                for hit in &resp.hits {
                    if let Some(doi) = &hit.doi {
                        lines.push(doi.clone());
                    } else if let Some(pmid) = &hit.pmid {
                        lines.push(format!("pmid:{pmid}"));
                    } else if let Some(pmcid) = &hit.pmcid {
                        lines.push(pmcid.clone());
                    } else if let Some(arxiv) = &hit.arxiv_id {
                        lines.push(format!("arxiv:{arxiv}"));
                    } else if !hit.title.is_empty() {
                        lines.push(format!("title:{}", hit.title));
                    }
                }
                std::fs::write(out_path, lines.join("\n"))?;
                eprintln!(
                    "wrote {} identifiers to {}",
                    lines.len(),
                    out_path.display()
                );
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!(
                    "Search: {} hits (total ~{}, {}ms)",
                    resp.hits.len(),
                    resp.total_estimated,
                    resp.elapsed_ms
                );
                for (i, hit) in resp.hits.iter().enumerate() {
                    let id = hit
                        .doi
                        .as_deref()
                        .or(hit.pmid.as_deref())
                        .or(hit.arxiv_id.as_deref())
                        .unwrap_or("-");
                    println!(
                        "{:>2}. [{:?}] ({}) {} | {}",
                        i + 1,
                        hit.availability,
                        hit.year
                            .map(|y| y.to_string())
                            .unwrap_or_else(|| "?".into()),
                        id,
                        hit.title
                    );
                }
            }
            if fetch && !resp.hits.is_empty() {
                let papers: Vec<PaperRef> = resp.hits.iter().map(|h| h.to_paper_ref()).collect();
                let fetcher = Fetcher::new(config)?;
                let opts = FetchOptions {
                    cache_tier_hint: CacheTier::ColdNetwork,
                    ..Default::default()
                };
                let (_, results) = fetcher
                    .fetch_batch_job(None, Some(format!("search:{}", sq.query)), papers, opts)
                    .await?;
                fetcher.shutdown().await;
                print_results(results, false)?;
            }
            Ok(())
        }
        Command::Jobs {
            action,
            job_id,
            use_daemon,
            daemon_addr,
            json,
        } => {
            let act = action.trim().to_ascii_lowercase();
            if use_daemon {
                let mut conn = DaemonConnection::connect(&daemon_addr).await?;
                let req = match act.as_str() {
                    "list" | "status" => DaemonRequest::JobStatus {
                        id: serde_json::json!(1),
                        job_id,
                    },
                    "pause" | "resume" | "cancel" | "retry-failed" | "retry_failed" => {
                        let jid = job_id.ok_or_else(|| {
                            FetchError::InvalidInput(format!("jobs {act} requires --job-id"))
                        })?;
                        DaemonRequest::ControlJob {
                            id: serde_json::json!(1),
                            job_id: jid,
                            command: act,
                        }
                    }
                    other => {
                        return Err(FetchError::InvalidInput(format!(
                            "unknown jobs action `{other}`"
                        )));
                    }
                };
                let resp = conn.send(&req).await?;
                if !resp.ok {
                    return Err(FetchError::Provider(
                        resp.error
                            .unwrap_or_else(|| "daemon jobs command failed".into()),
                    ));
                }
                let val = resp.result.unwrap_or_default();
                println!("{}", serde_json::to_string_pretty(&val)?);
                return Ok(());
            }

            let config = Config::from_env()?;
            let mgr = JobManager::open(&config.data_dir, None)?;
            match act.as_str() {
                "list" => {
                    let summaries = mgr.list_summaries();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&summaries)?);
                    } else if summaries.is_empty() {
                        println!("no persisted batch jobs");
                    } else {
                        for s in summaries {
                            println!(
                                "{}\t{:?}\ttotal={}\tready={}\tfailed={}\tmanual={}\t{}",
                                s.job_id,
                                s.state,
                                s.total,
                                s.ready_count,
                                s.failed_count,
                                s.manual_required_count,
                                s.name
                            );
                        }
                    }
                }
                "status" => {
                    let jid = job_id.ok_or_else(|| {
                        FetchError::InvalidInput("jobs status requires --job-id".into())
                    })?;
                    let sum = mgr.get_summary(&jid).ok_or_else(|| {
                        FetchError::InvalidInput(format!("unknown job_id: {jid}"))
                    })?;
                    println!("{}", serde_json::to_string_pretty(&sum)?);
                }
                "pause" | "resume" | "cancel" | "retry-failed" | "retry_failed" => {
                    let jid = job_id.ok_or_else(|| {
                        FetchError::InvalidInput(format!("jobs {act} requires --job-id"))
                    })?;
                    let cmd = match act.as_str() {
                        "pause" => JobControlCommand::Pause,
                        "resume" => JobControlCommand::Resume,
                        "cancel" => JobControlCommand::Cancel,
                        _ => JobControlCommand::RetryFailed,
                    };
                    let sum = mgr.control_job(&jid, cmd)?;
                    println!("{}", serde_json::to_string_pretty(&sum)?);
                }
                other => {
                    return Err(FetchError::InvalidInput(format!(
                        "unknown jobs action `{other}`"
                    )));
                }
            }
            Ok(())
        }
        Command::ExportCitations {
            identifiers,
            input,
            job_id,
            format,
            out,
        } => {
            let config = Config::from_env()?;
            let fmt = CitationFormat::from_str_loose(&format)?;
            let mut refs = if !identifiers.is_empty() || input.is_some() {
                read_inputs_universal(identifiers, input.as_deref(), &config).await?
            } else {
                Vec::new()
            };
            if let Some(jid) = job_id.as_deref() {
                let mgr = JobManager::open(&config.data_dir, None)?;
                if let Some(job) = mgr.get_job(jid) {
                    for key in &job.order {
                        if let Some(rec) = job.papers.get(key) {
                            refs.push(rec.paper.clone());
                        }
                    }
                }
            }
            if refs.is_empty() {
                return Err(FetchError::InvalidInput(
                    "export-citations found no references".into(),
                ));
            }
            let pctx = build_provider_context(&config)?;
            let resolved = search::resolve_batch_metadata(&refs, &pctx)
                .await
                .unwrap_or_default();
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
            let records: Vec<CitationRecord> = refs
                .iter()
                .map(|r| {
                    by_key
                        .get(&r.key())
                        .cloned()
                        .unwrap_or_else(|| CitationRecord::from(r))
                })
                .collect();
            if let Some(out_path) = out.as_deref() {
                export::write_citations_file(out_path, &records, fmt)?;
                println!("{}", out_path.display());
            } else {
                print!("{}", export::export_citations(&records, fmt));
            }
            Ok(())
        }
        Command::ExportPaperforge {
            identifiers,
            input,
            job_id,
            out_dir,
            no_copy,
            no_md,
            browser_pdf,
            json,
        } => {
            let mut config = Config::from_env()?;
            if browser_pdf {
                config.browser_enabled = true;
            }
            let bundle_dir = out_dir.unwrap_or_else(|| config.output_dir.join("paperforge_bundle"));
            let mut papers = if !identifiers.is_empty() || input.is_some() {
                read_inputs_universal(identifiers, input.as_deref(), &config).await?
            } else {
                Vec::new()
            };
            if let Some(jid) = job_id.as_deref() {
                let mgr = JobManager::open(&config.data_dir, None)?;
                if let Some(job) = mgr.get_job(jid) {
                    for key in &job.order {
                        if let Some(rec) = job.papers.get(key) {
                            papers.push(rec.paper.clone());
                        }
                    }
                }
            }
            if papers.is_empty() {
                return Err(FetchError::InvalidInput(
                    "export-paperforge found no input papers or job_id".into(),
                ));
            }
            let fetcher = Fetcher::new(config)?;
            let results = fetcher.fetch_many(papers, "cli-export-paperforge").await;
            let opts = ExportBundleOptions {
                copy_artifacts: !no_copy,
                extract_pdf_markdown: !no_md,
                prefer_browser_pdf: browser_pdf,
                discover_supplementary: true,
            };
            let bm = if browser_pdf {
                Some(fetcher.browser_manager().as_ref())
            } else {
                None
            };
            let bundle = format_adapter::export_for_paperforge_with_options(
                &results,
                &bundle_dir,
                &opts,
                bm,
            )
            .await?;
            fetcher.shutdown().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&bundle)?);
            } else {
                println!(
                    "PaperForge bundle exported: {} items ({} skipped) -> {}",
                    bundle.items.len(),
                    bundle.skipped.len(),
                    bundle_dir.join("paperforge-manifest.v2.json").display()
                );
            }
            Ok(())
        }
        Command::RenderPdf {
            target,
            out,
            browser_pdf,
            json,
        } => {
            let mut config = Config::from_env()?;
            if browser_pdf {
                config.browser_enabled = true;
            }
            let target_path = PathBuf::from(&target);
            let (canonical, default_out, bm_opt, fetcher_opt) = if target_path.is_file() {
                let canonical =
                    paperforge_fetch::daemon::load_canonical_from_path(&target_path, None)?;
                let out_path = out.unwrap_or_else(|| target_path.with_extension("journal.pdf"));
                if browser_pdf {
                    let fetcher = Fetcher::new(config)?;
                    (
                        canonical,
                        out_path,
                        Some(fetcher.browser_manager().clone()),
                        Some(fetcher),
                    )
                } else {
                    (canonical, out_path, None, None)
                }
            } else {
                let paper = PaperRef::parse_input(&target)?;
                let fetcher = Fetcher::new(config)?;
                let res = fetcher
                    .fetch_paper_with_options(
                        paper.clone(),
                        "cli-render-pdf",
                        FetchOptions {
                            cache_tier_hint: CacheTier::ColdNetwork,
                            ..Default::default()
                        },
                    )
                    .await;
                let source_path = res
                    .format_info
                    .as_ref()
                    .and_then(|f| f.canonical_json_path.clone())
                    .or_else(|| res.artifact.as_ref().map(|a| a.path.clone()))
                    .ok_or_else(|| {
                        FetchError::Provider(format!(
                            "failed to fetch `{target}` ({}): {}",
                            res.status.as_str(),
                            res.message.unwrap_or_default()
                        ))
                    })?;
                let canonical =
                    paperforge_fetch::daemon::load_canonical_from_path(&source_path, Some(&paper))?;
                let out_path = out.unwrap_or_else(|| {
                    fetcher
                        .config()
                        .output_dir
                        .join(format!("{}.journal.pdf", paper.safe_filename()))
                });
                let bm = if browser_pdf {
                    Some(fetcher.browser_manager().clone())
                } else {
                    None
                };
                (canonical, out_path, bm, Some(fetcher))
            };

            let rendered = format_adapter::render_journal_pdf_to_path(
                &canonical,
                &default_out,
                bm_opt.as_deref(),
            )
            .await?;
            if let Some(fetcher) = fetcher_opt {
                fetcher.shutdown().await;
            }
            if json {
                let payload = serde_json::json!({
                    "path": default_out,
                    "filename": rendered.filename,
                    "engine": rendered.engine.as_str(),
                    "sha256": rendered.sha256,
                    "bytes": rendered.bytes.len(),
                    "verification": rendered.verification,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "Rendered journal PDF ({}, {} bytes) -> {}",
                    rendered.engine.as_str(),
                    rendered.bytes.len(),
                    default_out.display()
                );
            }
            Ok(())
        }
        Command::Mcp {
            browser,
            institution,
        } => {
            let mut config = Config::from_env()?;
            if browser {
                config.browser_enabled = true;
            }
            if institution {
                config.institution_enabled = true;
            }
            let fetcher = Arc::new(Fetcher::new(config.clone())?);
            let res = paperforge_fetch::mcp::run_mcp_stdio(config, fetcher.clone()).await;
            fetcher.shutdown().await;
            res
        }
        Command::Init {
            school,
            output_dir,
            email,
            ensure_pdf,
            json,
        } => {
            let mut config = Config::from_env()?;
            let mut updates: Vec<(&str, String)> = Vec::new();
            if let Some(dir) = output_dir {
                config.output_dir = dir.clone();
                updates.push(("PAPERFORGE_FETCH_OUTPUT_DIR", dir.display().to_string()));
            }
            if let Some(em) = email {
                updates.push(("UNPAYWALL_EMAIL", em));
            }
            if ensure_pdf {
                updates.push(("PAPERFORGE_FETCH_ENSURE_PDF", "1".into()));
            }
            let matched_preset = school.as_deref().and_then(|q| {
                institution::search_school_presets(Some(q))
                    .into_iter()
                    .next()
            });
            if let Some(preset) = &matched_preset {
                updates.push(("PAPERFORGE_FETCH_INSTITUTION_ENABLED", "1".into()));
                updates.push(("PAPERFORGE_FETCH_SCHOOL_ID", preset.id.clone()));
                updates.push(("PAPERFORGE_FETCH_SCHOOL_NAME", preset.name.clone()));
                updates.push(("PAPERFORGE_FETCH_WEBVPN_BASE", preset.webvpn_base.clone()));
                let kind_str = match preset.kind {
                    institution::WebVpnKind::Wrd => "wrd",
                    institution::WebVpnKind::EzProxy => "ezproxy",
                    institution::WebVpnKind::Carsi => "carsi",
                    institution::WebVpnKind::Shibboleth => "shibboleth",
                    institution::WebVpnKind::Custom => "custom",
                };
                updates.push(("PAPERFORGE_FETCH_WEBVPN_KIND", kind_str.into()));
                if let Some(tmpl) = &preset.template {
                    updates.push(("PAPERFORGE_FETCH_WEBVPN_TEMPLATE", tmpl.clone()));
                }
                if let Some(idp) = &preset.carsi_idp {
                    updates.push(("PAPERFORGE_FETCH_CARSI_IDP", idp.clone()));
                }
                if let Some(style) = &preset.url_style {
                    updates.push(("PAPERFORGE_FETCH_WEBVPN_URL_STYLE", style.clone()));
                }
            }
            std::fs::create_dir_all(&config.output_dir)?;
            std::fs::create_dir_all(&config.data_dir)?;
            let env_path = write_config_env_kv(&config.data_dir, &updates)?;
            let summary = serde_json::json!({
                "ok": true,
                "config_env": env_path,
                "output_dir": config.output_dir,
                "data_dir": config.data_dir,
                "school_preset": matched_preset,
                "available_schools": institution::search_school_presets(None),
                "password_stored": false,
                "next_steps": [
                    "Start daemon + HUD: paperforge-fetch daemon --hud",
                    "Optional one-time WebVPN sign-in: paperforge-fetch webvpn-login",
                    "Run MCP server: paperforge-fetch mcp"
                ]
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Initialized PaperForge-fetch preferences -> {}",
                    env_path.display()
                );
                if let Some(p) = matched_preset {
                    println!("Configured school preset: {} ({})", p.name, p.webvpn_base);
                } else {
                    println!("Tip: pass `--school zju` (or `--school carsi` / `--school ezproxy`) to pre-configure campus access.");
                }
                println!("Zero passwords stored. Next: `paperforge-fetch daemon --hud`");
            }
            Ok(())
        }
        Command::ConfigCmd { action, key, value } => {
            let config = Config::from_env()?;
            let env_path = saved_config_env_path(&config.data_dir);
            match action.trim().to_ascii_lowercase().as_str() {
                "schools" => {
                    let presets = institution::search_school_presets(key.as_deref());
                    println!("{}", serde_json::to_string_pretty(&presets)?);
                }
                "show" => {
                    let content = std::fs::read_to_string(&env_path).unwrap_or_default();
                    if content.is_empty() {
                        println!("# no config.env yet at {}", env_path.display());
                    } else {
                        print!("{content}");
                    }
                }
                "get" => {
                    let k = key.ok_or_else(|| {
                        FetchError::InvalidInput("config get requires <KEY>".into())
                    })?;
                    let v = std::env::var(&k).unwrap_or_default();
                    println!("{v}");
                }
                "set" => {
                    let k = key.ok_or_else(|| {
                        FetchError::InvalidInput("config set requires <KEY> <VALUE>".into())
                    })?;
                    let v = value.ok_or_else(|| {
                        FetchError::InvalidInput("config set requires <KEY> <VALUE>".into())
                    })?;
                    let path = write_config_env_kv(&config.data_dir, &[(&k, v)])?;
                    println!("updated {} in {}", k, path.display());
                }
                other => {
                    return Err(FetchError::InvalidInput(format!(
                        "unknown config action `{other}` (expected show|get|set|schools)"
                    )));
                }
            }
            Ok(())
        }
        Command::Check {
            identifiers,
            input,
            json,
        } => {
            let config = Config::from_env()?;
            let papers = read_inputs_universal(identifiers, input.as_deref(), &config).await?;
            if papers.is_empty() {
                return Err(FetchError::InvalidInput("no identifiers supplied".into()));
            }
            let fetcher = Fetcher::new(config)?;
            for paper in papers {
                let check = fetcher.check(&paper).await;
                if json {
                    println!("{}", serde_json::to_string(&check)?);
                } else {
                    println!(
                        "{}\t{} candidates\t{}",
                        paper.key(),
                        check.candidates.len(),
                        check.message.unwrap_or_default()
                    );
                }
            }
            fetcher.shutdown().await;
            Ok(())
        }
        Command::Doctor { json } => Box::pin(doctor(json)).await,
        Command::Daemon {
            listen,
            ui_port,
            no_ui,
            hud,
        } => {
            let config = Config::from_env()?;
            let ui_listen = if no_ui {
                None
            } else {
                config
                    .ui_listen
                    .clone()
                    .or_else(|| Some(format!("127.0.0.1:{ui_port}")))
            };
            let options = DaemonOptions {
                ui_listen,
                open_hud: hud,
            };
            paperforge_fetch::daemon::serve_with_options(config, &listen, options).await
        }
        Command::Hud {
            daemon_addr,
            ui_url,
            width,
            height,
        } => {
            let target_url = if let Some(url) = ui_url {
                url
            } else if let Ok(Ok(mut conn)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                DaemonConnection::connect(&daemon_addr),
            )
            .await
            {
                let resp = conn
                    .send(&DaemonRequest::State {
                        id: serde_json::json!("hud-discover"),
                    })
                    .await?;
                resp.result
                    .and_then(|v| v["daemon"]["ui_url"].as_str().map(ToString::to_string))
                    .unwrap_or_else(|| "http://127.0.0.1:18738/?mode=hud".to_string())
            } else {
                return Err(FetchError::Config(format!(
                    "daemon not reachable at {daemon_addr}; start it first with `paperforge-fetch daemon --hud`"
                )));
            };
            launch_hud_window(&target_url, width, height)?;
            println!("{target_url}");
            Ok(())
        }
        Command::Sessions {
            daemon_addr,
            local,
            json,
        } => {
            let report: SessionStatusReport = if !local {
                if let Ok(Ok(mut conn)) = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    DaemonConnection::connect(&daemon_addr),
                )
                .await
                {
                    let resp = conn
                        .send(&DaemonRequest::SessionStatus {
                            id: serde_json::json!("sessions"),
                        })
                        .await?;
                    if !resp.ok {
                        return Err(FetchError::Provider(
                            resp.error
                                .unwrap_or_else(|| "daemon session_status failed".into()),
                        ));
                    }
                    serde_json::from_value(resp.result.ok_or_else(|| {
                        FetchError::Provider("daemon returned no session status".into())
                    })?)?
                } else {
                    let config = Config::from_env()?;
                    let fetcher = Fetcher::new(config)?;
                    let r = fetcher.session_status().await;
                    fetcher.shutdown().await;
                    r
                }
            } else {
                let config = Config::from_env()?;
                let fetcher = Fetcher::new(config)?;
                let r = fetcher.session_status().await;
                fetcher.shutdown().await;
                r
            };
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print_sessions(&report);
            }
            Ok(())
        }
        Command::Unlock {
            action_id,
            doi,
            url,
            channel,
            timeout_secs,
            use_daemon,
            daemon_addr,
            json,
        } => {
            let paper = doi.as_deref().and_then(|d| PaperRef::parse_input(d).ok());
            if use_daemon {
                let mut conn = DaemonConnection::connect(&daemon_addr).await?;
                let resp = conn
                    .send(&DaemonRequest::TriggerManualUnlock {
                        id: serde_json::json!("unlock"),
                        action_id,
                        paper,
                        doi,
                        url,
                        publisher: None,
                        channel,
                        scope: None,
                        school_type: None,
                        timeout_secs,
                    })
                    .await?;
                if !resp.ok {
                    return Err(FetchError::Provider(
                        resp.error
                            .unwrap_or_else(|| "daemon manual unlock failed".into()),
                    ));
                }
                let val = resp.result.unwrap_or(serde_json::Value::Null);
                if json {
                    println!("{}", serde_json::to_string(&val)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                }
                return Ok(());
            }
            let mut config = Config::from_env()?;
            config.browser_enabled = true;
            config.manual_unlock_enabled = true;
            if let Some(secs) = timeout_secs {
                config.manual_unlock_timeout = std::time::Duration::from_secs(secs.max(5));
            }
            let fetcher = Fetcher::new(config)?;
            let req = ManualUnlockRequest {
                action_id,
                paper,
                doi,
                url,
                publisher: None,
                channel,
                scope: None,
                school_type: None,
                timeout_secs,
            };
            let val = fetcher.trigger_manual_unlock(req).await?;
            fetcher.shutdown().await;
            if json {
                println!("{}", serde_json::to_string(&val)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            Ok(())
        }
        Command::Shutdown { daemon_addr } => {
            let mut conn = DaemonConnection::connect(&daemon_addr).await?;
            let resp = conn
                .send(&DaemonRequest::Shutdown {
                    id: serde_json::json!("shutdown"),
                })
                .await?;
            if !resp.ok {
                return Err(FetchError::Provider(
                    resp.error
                        .unwrap_or_else(|| "daemon shutdown failed".into()),
                ));
            }
            println!("daemon shutting down ({daemon_addr})");
            Ok(())
        }
        Command::WebvpnLogin {
            timeout_secs,
            browser_executable,
            profile_dir,
            headless,
        } => {
            #[cfg(feature = "browser")]
            {
                let mut config = Config::from_env()?;
                if let Some(profile_dir) = profile_dir {
                    config.webvpn_profile_dir_override = Some(profile_dir);
                }
                let path = paperforge_fetch::institution::interactive_webvpn_login(
                    &config,
                    std::time::Duration::from_secs(timeout_secs),
                    browser_executable.as_deref(),
                    headless,
                )
                .await?;
                let daemon_addr = std::env::var("PAPERFORGE_FETCH_DAEMON_ADDR")
                    .unwrap_or_else(|_| "127.0.0.1:18737".to_string());
                if let Ok(Ok(mut connection)) = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    DaemonConnection::connect(&daemon_addr),
                )
                .await
                {
                    let _ = connection
                        .send(&DaemonRequest::ReloadAuth {
                            id: serde_json::json!("webvpn-login"),
                        })
                        .await;
                }
                println!("{}", path.display());
                Ok(())
            }
            #[cfg(not(feature = "browser"))]
            {
                let _ = (timeout_secs, browser_executable, profile_dir, headless);
                Err(FetchError::Config(
                    "webvpn-login requires building with `--features browser`".into(),
                ))
            }
        }
        Command::PublisherLogin {
            url: login_url,
            publisher,
            timeout_secs,
            browser_executable,
            profile_dir,
            json,
        } => {
            #[cfg(feature = "browser")]
            {
                let config = Config::from_env()?;
                let parsed = url::Url::parse(&login_url).map_err(|e| {
                    FetchError::InvalidInput(format!(
                        "invalid publisher login URL `{login_url}`: {e}"
                    ))
                })?;
                let host = parsed
                    .host_str()
                    .ok_or_else(|| {
                        FetchError::InvalidInput(format!(
                            "publisher login URL has no host: {login_url}"
                        ))
                    })?
                    .to_ascii_lowercase();
                let publisher_label = publisher.unwrap_or_else(|| host.clone());
                let mut domains = vec![host.clone()];
                let parts: Vec<&str> = host.split('.').collect();
                if parts.len() >= 2 {
                    let parent = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
                    if !domains.contains(&parent) {
                        domains.push(parent);
                    }
                }
                let profile_dir = profile_dir.unwrap_or_else(|| config.browser_profile_dir());
                let cookies = paperforge_fetch::browser::interactive_publisher_login(
                    &profile_dir,
                    browser_executable.as_deref(),
                    &login_url,
                    std::time::Duration::from_secs(timeout_secs),
                )
                .await?;
                if cookies.is_empty() {
                    return Err(FetchError::Auth(
                        "no valid publisher cookies captured after login".into(),
                    ));
                }
                let cookie_count = cookies.len();
                let vault_path = config.session_vault_path();
                let vault = paperforge_fetch::session_vault::SessionVault::open(vault_path)?;
                let summary = vault.upsert_publisher_cookies(
                    &publisher_label,
                    &publisher_label,
                    domains,
                    cookies,
                    "browser_publisher_login",
                    Some(true),
                    Some("persisted after interactive publisher browser login"),
                )?;
                let daemon_addr = std::env::var("PAPERFORGE_FETCH_DAEMON_ADDR")
                    .unwrap_or_else(|_| "127.0.0.1:18737".to_string());
                if let Ok(Ok(mut connection)) = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    DaemonConnection::connect(&daemon_addr),
                )
                .await
                {
                    let _ = connection
                        .send(&DaemonRequest::ReloadAuth {
                            id: serde_json::json!("publisher-login"),
                        })
                        .await;
                }
                if json {
                    println!(
                        "{}",
                        serde_json::to_string(&serde_json::json!({
                            "ok": true,
                            "publisher": publisher_label,
                            "cookies_saved": cookie_count,
                            "vault_path": summary.vault_path.clone(),
                            "summary": summary,
                        }))?
                    );
                } else {
                    println!(
                        "publisher login saved {cookie_count} cookie(s) for {publisher_label} to {}",
                        summary.vault_path
                    );
                }
                Ok(())
            }
            #[cfg(not(feature = "browser"))]
            {
                let _ = (
                    login_url,
                    publisher,
                    timeout_secs,
                    browser_executable,
                    profile_dir,
                    json,
                );
                Err(FetchError::Config(
                    "publisher-login requires building with --features browser".into(),
                ))
            }
        }
        Command::State { daemon_addr, json } => {
            let mut connection = DaemonConnection::connect(&daemon_addr).await?;
            let response = connection
                .send(&DaemonRequest::State {
                    id: serde_json::json!(1),
                })
                .await?;
            if !response.ok {
                return Err(FetchError::Provider(
                    response
                        .error
                        .unwrap_or_else(|| "daemon state request failed".to_string()),
                ));
            }
            let result = response
                .result
                .ok_or_else(|| FetchError::Provider("daemon returned no state".into()))?;
            if json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            Ok(())
        }
        Command::WebvpnProbe { json } => {
            let config = Config::from_env()?;
            let institution = InstitutionClient::new(&config)?;
            let probe = institution.probe().await;
            if json {
                println!("{}", serde_json::to_string(&probe)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&probe)?);
            }
            if !probe.session_valid {
                return Err(FetchError::Config(
                    probe
                        .message
                        .unwrap_or_else(|| "WebVPN session is not valid".to_string()),
                ));
            }
            Ok(())
        }
        Command::Pending { json, limit } => {
            let config = Config::from_env()?;
            let ledger = Ledger::open(&config.ledger_path())?;
            let pending = ledger.list_pending(limit)?;
            if json {
                for row in pending {
                    println!("{}", serde_json::to_string(&row)?);
                }
            } else if pending.is_empty() {
                println!("no pending results");
            } else {
                for row in pending {
                    println!("{}\t{}\t{}", row.paper_key, row.status, row.input);
                }
            }
            Ok(())
        }
    }
}

fn build_provider_context(config: &Config) -> Result<ProviderContext> {
    let client = paperforge_fetch::http::build_client_with_config(config)?;
    let limiter = Arc::new(RateLimiters::new(
        config.max_global_concurrency,
        config.max_host_concurrency,
        config.host_min_interval,
    ));
    Ok(ProviderContext {
        client,
        config: Arc::new(config.clone()),
        limiter,
    })
}

fn parse_search_source_cli(raw: &str) -> Option<SearchSource> {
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

fn parse_search_sort_cli(raw: &str) -> SearchSort {
    match raw.trim().to_ascii_lowercase().as_str() {
        "citations" | "cited_by_count" => SearchSort::Citations,
        "year_desc" | "year" | "recent" => SearchSort::YearDesc,
        _ => SearchSort::Relevance,
    }
}

async fn read_inputs_universal(
    identifiers: Vec<String>,
    input: Option<&Path>,
    config: &Config,
) -> Result<Vec<PaperRef>> {
    let mut raw_items: Vec<input_parser::ParsedInputItem> = Vec::new();
    let mut direct_papers: Vec<PaperRef> = Vec::new();

    for raw in identifiers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            let mut paper: PaperRef = serde_json::from_str(trimmed)?;
            if paper.input.is_none() {
                paper.input = Some(trimmed.to_string());
            }
            direct_papers.push(paper);
        } else if let Ok(p) = PaperRef::parse_input(trimmed) {
            direct_papers.push(p);
        } else {
            let parsed = input_parser::parse_text(trimmed);
            raw_items.extend(parsed.items);
        }
    }

    if let Some(path) = input {
        let batch = input_parser::parse_file(path)?;
        raw_items.extend(batch.items);
    }

    if raw_items
        .iter()
        .any(|it| !it.has_primary_id() && it.title.is_some())
    {
        if let Ok(pctx) = build_provider_context(config) {
            for item in &mut raw_items {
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
    }

    direct_papers.extend(input_parser::items_to_paper_refs(&raw_items));

    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut papers: Vec<PaperRef> = Vec::new();
    for paper in direct_papers {
        let key = paper.key();
        if let Some(&index) = seen.get(&key) {
            let existing = &mut papers[index];
            if existing.title.is_none() {
                existing.title = paper.title;
            }
            if existing.year.is_none() {
                existing.year = paper.year;
            }
            if existing.pmid.is_none() {
                existing.pmid = paper.pmid;
            }
            if existing.pmcid.is_none() {
                existing.pmcid = paper.pmcid;
            }
            if existing.arxiv_id.is_none() {
                existing.arxiv_id = paper.arxiv_id;
            }
        } else {
            seen.insert(key, papers.len());
            papers.push(paper);
        }
    }
    Ok(papers)
}

fn print_sessions(report: &SessionStatusReport) {
    println!(
        "WebVPN: {} ({}) state={} ticket_present={} valid={:?}",
        report.webvpn_kind,
        report.webvpn_base,
        report.webvpn_state,
        report.webvpn_ticket_present,
        report.webvpn_valid
    );
    println!(
        "Browser: active_sessions={} total_launches={}",
        report.browser_active_sessions, report.browser_total_launches
    );
    if let Some(vault_path) = &report.vault_path {
        println!("Vault: {vault_path}");
    }
    if report.entries.is_empty() {
        println!("Saved sessions: (none)");
    } else {
        for entry in &report.entries {
            println!(
                "  - {:<18} kind={:<9} state={:<10} cookies={:<3} {}",
                entry.scope,
                entry.kind,
                entry.state,
                entry.cookie_count,
                entry.message.as_deref().unwrap_or("")
            );
        }
    }
}

fn print_results(results: Vec<PaperResult>, jsonl: bool) -> Result<()> {
    for result in results {
        if jsonl {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            let id = result
                .doi
                .as_deref()
                .or(result.pmid.as_deref())
                .or(result.pmcid.as_deref())
                .unwrap_or("-");
            let path = result
                .artifact
                .as_ref()
                .map(|a| a.path.display().to_string())
                .unwrap_or_default();
            let t = &result.telemetry;
            let route = t
                .route_used
                .as_deref()
                .or_else(|| result.source.map(|s| s.as_str()))
                .unwrap_or("-");
            let ms = if t.latency_ms > 0 {
                t.latency_ms
            } else {
                result.elapsed_ms
            };
            println!(
                "{:<18} {:<30} tier={:<12} route={:<20} {:>5}ms browsers={} manual={} unexpected={} {}",
                result.status.as_str(),
                id,
                t.cache_tier.as_str(),
                route,
                ms,
                t.browser_opens,
                t.manual_interventions,
                t.unexpected_events.len(),
                path
            );
            if let Some(fmt) = &result.format_info {
                if let Some(pdf) = &fmt.synthesized_pdf_path {
                    println!(
                        "  [PaperForge] origin={} pdf={} md={}",
                        fmt.pdf_origin.as_deref().unwrap_or("-"),
                        pdf.display(),
                        fmt.fulltext_md_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                }
            }
            if !t.unexpected_events.is_empty() {
                println!("  unexpected: {}", t.unexpected_events.join(", "));
            }
            if result.status == OutcomeStatus::NotEntitled {
                println!(
                    "  [NOT_ENTITLED] Institution lacks subscription for this item (cannot be unlocked by login)."
                );
            } else if let Some(action) = &result.manual_action {
                if action.solvable {
                    println!(
                        "  [SOLVABLE 1-STEP UNLOCK] action={} publisher={} reason={} url={}",
                        action.action_id,
                        action.publisher.as_deref().unwrap_or("unknown"),
                        action.reason,
                        action.url
                    );
                    println!(
                        "  next: rerun with `--interactive` or `paperforge-fetch unlock --action-id {}`",
                        action.action_id
                    );
                }
            }
            if let Some(guide) = &result.manual_download {
                println!("  [HOW TO GET] {} — {}", guide.reason_kind, guide.summary);
                println!("  open: {}", guide.open_url);
                for alt in &guide.alternate_urls {
                    println!("  try:  {alt}");
                }
                for step in &guide.steps {
                    println!("  - {step}");
                }
                if let Some(cmd) = &guide.one_click_command {
                    println!("  one-click: {cmd}");
                }
            }
        }
    }
    Ok(())
}

async fn attach_results_to_zotero(
    results: &mut [PaperResult],
    papers: &[PaperRef],
    base_url: &str,
    collection: Option<&str>,
    ensure_pdf: bool,
) -> Result<()> {
    let client = ZoteroClient::new(base_url)?;
    let server_id = client.probe().await?;
    if server_id.is_empty() {
        return Err(FetchError::Zotero(
            "Zotero-Server-ID missing; Zotero 10+ Local API is required".into(),
        ));
    }
    client.authorize("PaperForge-fetch").await?;
    for (result, paper) in results.iter_mut().zip(papers.iter()) {
        let attach_path = if ensure_pdf {
            match format_adapter::resolve_zotero_pdf_path(result) {
                Ok(p) => p,
                Err(_) => {
                    let Some(artifact) = &result.artifact else {
                        continue;
                    };
                    artifact.path.clone()
                }
            }
        } else {
            let Some(artifact) = &result.artifact else {
                continue;
            };
            artifact.path.clone()
        };
        let canonical = result
            .format_info
            .as_ref()
            .and_then(|f| f.canonical_json_path.as_deref())
            .and_then(|p| paperforge_fetch::daemon::load_canonical_from_path(p, Some(paper)).ok())
            .or_else(|| {
                paperforge_fetch::daemon::load_canonical_from_path(&attach_path, Some(paper)).ok()
            });
        match client
            .attach_artifact_with_canonical(paper, &attach_path, canonical.as_ref(), collection)
            .await
        {
            Ok(key) => result.zotero_key = Some(key),
            Err(error) => {
                eprintln!("zotero attach failed for {}: {error}", paper.key());
                result.message = Some(match &result.message {
                    Some(message) => format!("{message}; zotero: {error}"),
                    None => format!("zotero: {error}"),
                });
            }
        }
    }
    Ok(())
}

async fn doctor(json: bool) -> Result<()> {
    let config = Config::from_env()?;
    let data_dir_result = std::fs::create_dir_all(&config.data_dir);
    let data_dir_ok = data_dir_result.is_ok();
    let data_dir_error = data_dir_result.err().map(|error| error.to_string());
    let (ledger_ok, ledger_error) = if data_dir_ok {
        match Ledger::open(&config.ledger_path()) {
            Ok(_) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        }
    } else {
        (
            false,
            Some("data directory could not be created".to_string()),
        )
    };
    let output_dir_result = std::fs::create_dir_all(&config.output_dir);
    let output_dir_ok = output_dir_result.is_ok();
    let output_dir_error = output_dir_result.err().map(|error| error.to_string());
    let client = paperforge_fetch::http::build_client_with_config(&config)?;
    let institution = InstitutionClient::new(&config)?;
    let webvpn_probe = if config.institution_enabled
        || config.institution_mode != "direct"
        || institution.ticket_present()
    {
        Some(institution.probe().await)
    } else {
        None
    };
    let zotero_url = format!("{}/", config.zotero_base_url.trim_end_matches('/'));
    let zotero_probe = match client
        .get(&zotero_url)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
    {
        Ok(response) => {
            let server_id = response
                .headers()
                .get("zotero-server-id")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            serde_json::json!({"reachable": true, "status": response.status().as_u16(), "server_id": server_id})
        }
        Err(error) => serde_json::json!({"reachable": false, "error": error.to_string()}),
    };
    let report = serde_json::json!({
        "ok": data_dir_ok && ledger_ok && output_dir_ok,
        "version": env!("CARGO_PKG_VERSION"),
        "output_dir": config.output_dir,
        "data_dir": config.data_dir,
        "data_dir_ok": data_dir_ok,
        "data_dir_error": data_dir_error,
        "output_dir_ok": output_dir_ok,
        "output_dir_error": output_dir_error,
        "ledger_ok": ledger_ok,
        "ledger_error": ledger_error,
        "session_vault_path": config.session_vault_path(),
        "school_id": config.school_id,
        "school_name": config.school_name,
        "manual_unlock_enabled": config.manual_unlock_enabled,
        "manual_unlock_timeout_secs": config.manual_unlock_timeout.as_secs(),
        "ensure_pdf": config.ensure_pdf,
        "filename_template": config.filename_template,
        "ui_listen": config.ui_listen,
        "openalex_key_configured": config.openalex_api_key.is_some(),
        "unpaywall_email_configured": config.unpaywall_email.is_some(),
        "elsevier_key_configured": config.elsevier_api_key.is_some(),
        "wiley_token_configured": config.wiley_tdm_token.is_some(),
        "springer_key_configured": config.springer_api_key.is_some(),
        "browser_enabled": config.browser_enabled,
        "browser_feature_built": cfg!(feature = "browser"),
        "browser_timeout_secs": config.browser_timeout.as_secs(),
        "browser_idle_timeout_secs": config.browser_idle_timeout.as_secs(),
        "institution_enabled": config.institution_enabled,
        "institution_mode": config.institution_mode,
        "webvpn_kind": institution.webvpn_kind(),
        "webvpn_login_url": institution.login_url(),
        "webvpn_probe_url": institution.probe_url(),
        "institution_effective_mode": match institution.effective_mode() {
            paperforge_fetch::institution::InstitutionMode::Auto => "auto",
            paperforge_fetch::institution::InstitutionMode::Direct => "direct",
            paperforge_fetch::institution::InstitutionMode::WebVpn => "webvpn",
        },
        "webvpn_base": config.webvpn_base,
        "webvpn_ticket_present": institution.ticket_present(),
        "webvpn_ticket_file": config.webvpn_ticket_path(),
        "webvpn_probe": webvpn_probe,
        "max_cost_usd": config.max_cost_usd,
        "automated_deadline_secs": config.automated_deadline.as_secs(),
        "route_timeout_secs": config.route_timeout.as_secs(),
        "zotero": zotero_probe,
    });
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    if report["ok"].as_bool() != Some(true) {
        return Err(FetchError::Config("doctor found failing checks".into()));
    }
    Ok(())
}
