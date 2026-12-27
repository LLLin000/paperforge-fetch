//! Thin CLI for PaperForge-fetch.

use clap::{Parser, Subcommand};
use paperforge_fetch::config::Config;
use paperforge_fetch::daemon::{DaemonConnection, DaemonOptions, DaemonRequest};
use paperforge_fetch::domain::{
    CacheTier, FetchOptions, ManualUnlockRequest, OutcomeStatus, PaperRef, PaperResult,
    ProviderContext, SessionStatusReport,
};
use paperforge_fetch::error::{FetchError, Result};
use paperforge_fetch::events::FetchProgressEvent;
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
use std::io::{IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "paperforge-fetch",
    version,
    about = "PaperForge full-text acquisition engine"
)]
struct Cli {
    /// Ignore saved preferences in `<data_dir>/config.env` (also honors PAPERFORGE_FETCH_NO_CONFIG=1).
    #[arg(long, global = true)]
    no_config: bool,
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
        /// Emit structured NDJSON progress events (`resolving`, `downloading`, `zotero_attaching`,
        /// `needs_chrome_login`, `done`, `failed`). Writes to stderr when combined with `--jsonl`.
        #[arg(long)]
        progress: bool,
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
        /// Target Zotero collection key or display name (e.g. `宫颈癌` or `ABCD1234`).
        /// Implies `--zotero-attach` when specified.
        #[arg(long = "zotero-collection", alias = "collection")]
        zotero_collection: Option<String>,
        /// Enable institutional publisher access (campus direct or school WebVPN).
        #[arg(long)]
        institution: bool,
        /// Send the fetch request to a running long-lived daemon instead of
        /// creating a local Fetcher.
        #[arg(long)]
        use_daemon: bool,
        #[arg(long, default_value = "127.0.0.1:18737")]
        daemon_addr: String,
        /// Watch stdin for a `cancel` line and gracefully shut down with exit code 130.
        #[arg(long)]
        cancel_stdin: bool,
    },
    /// Execute or resume a persistent publisher-scheduled batch job from any input file.
    Batch {
        /// Input file (.bib, .ris, .csv, .tsv, .xlsx, .jsonl, .txt, .md) unless `--resume` is used.
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
        /// Alternative flag form for the input file.
        #[arg(long = "input-file", alias = "input", value_name = "FILE")]
        input_file: Option<PathBuf>,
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
        /// Watch stdin for a `cancel` line and gracefully shut down with exit code 130.
        #[arg(long)]
        cancel_stdin: bool,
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
        /// Watch stdin for a `cancel` line and gracefully shut down with exit code 130.
        #[arg(long)]
        cancel_stdin: bool,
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
        #[arg(long, alias = "output-dir")]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        no_copy: bool,
        #[arg(long)]
        no_md: bool,
        #[arg(long)]
        browser_pdf: bool,
        #[arg(long)]
        json: bool,
        /// Watch stdin for a `cancel` line and gracefully shut down with exit code 130.
        #[arg(long)]
        cancel_stdin: bool,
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
        /// Watch stdin for a `cancel` line and gracefully shut down with exit code 130.
        #[arg(long)]
        cancel_stdin: bool,
    },
    /// Run the native zero-dependency MCP JSON-RPC 2.0 server (stdio default, or loopback Streamable HTTP with --http).
    Mcp {
        #[arg(long)]
        browser: bool,
        #[arg(long)]
        institution: bool,
        /// Serve MCP over loopback Streamable HTTP instead of stdio (default: 127.0.0.1:18739).
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "127.0.0.1:18739",
            value_name = "ADDR"
        )]
        http: Option<String>,
    },
    /// Search built-in and custom university WebVPN / CARSI / EZproxy presets.
    Schools {
        /// Optional filter by school ID, Chinese/English name, domain, or gateway kind (e.g. zju, 浙大, ezproxy, carsi).
        #[arg(value_name = "QUERY")]
        query: Option<String>,
        /// Output presets as JSON.
        #[arg(long)]
        json: bool,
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

const EXIT_CODE_CANCELLED: u8 = 130;

fn main() -> ExitCode {
    let no_config = std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--no-config");
    if !no_config && !env_flag_truthy("PAPERFORGE_FETCH_NO_CONFIG") {
        // Load saved non-secret preferences on the single main thread BEFORE
        // spawning any worker thread or Tokio runtime (avoids multi-threaded
        // `std::env::set_var` UB).
        load_saved_config_env();
    }
    let worker = std::thread::Builder::new()
        .name("paperforge-main".to_string())
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            // Parse CLI on the 64 MB worker stack (the expanded Command enum
            // can overflow Windows's 1 MB default main-thread stack in debug builds).
            let cli = Cli::parse();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            runtime.block_on(main_async(cli))
        })
        .expect("spawn main worker");
    worker.join().unwrap_or(ExitCode::FAILURE)
}

async fn main_async(cli: Cli) -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    match run(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("paperforge-fetch: {error}");
            ExitCode::FAILURE
        }
    }
}

fn env_flag_truthy(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn spawn_cancel_stdin_watcher(enabled: bool) -> CancellationToken {
    let token = CancellationToken::new();
    if enabled {
        let cancel = token.clone();
        let _ = std::thread::Builder::new()
            .name("paperforge-cancel-stdin".to_string())
            .spawn(move || {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                let mut reader = std::io::BufReader::new(stdin.lock());
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if line.trim().eq_ignore_ascii_case("cancel") {
                                cancel.cancel();
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
    }
    token
}

async fn finish_cancelled(fetcher: Option<&Fetcher>) -> ExitCode {
    if let Some(f) = fetcher {
        f.shutdown().await;
    }
    paperforge_fetch::ui_server::close_active_prompt();
    ExitCode::from(EXIT_CODE_CANCELLED)
}

fn emit_jsonl_result_now(result: &PaperResult) {
    if let Ok(line) = serde_json::to_string(result) {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        let _ = writeln!(lock, "{line}");
        let _ = lock.flush();
    }
}

fn emit_progress_event(event: &FetchProgressEvent, to_stderr: bool) {
    if let Ok(line) = serde_json::to_string(event) {
        if to_stderr {
            let stderr = std::io::stderr();
            let mut lock = stderr.lock();
            let _ = writeln!(lock, "{line}");
            let _ = lock.flush();
        } else {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let _ = writeln!(lock, "{line}");
            let _ = lock.flush();
        }
    }
}

fn saved_config_env_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.env")
}

async fn send_daemon_cancel(daemon_addr: &str, job_id: &str) {
    let cancel_req = DaemonRequest::ControlJob {
        id: serde_json::json!("cancel"),
        job_id: job_id.to_string(),
        command: "cancel".to_string(),
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        if let Ok(mut conn) = DaemonConnection::connect(daemon_addr).await {
            let _ = conn.send(&cancel_req).await;
        }
    })
    .await;
}

fn parse_config_env_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (k, v) = trimmed.split_once('=')?;
    let key = k.trim();
    if key.is_empty() {
        return None;
    }
    let raw_val = v.trim();
    let val = if raw_val.len() >= 2
        && ((raw_val.starts_with('"') && raw_val.ends_with('"'))
            || (raw_val.starts_with('\'') && raw_val.ends_with('\'')))
    {
        &raw_val[1..raw_val.len() - 1]
    } else {
        raw_val
    };
    Some((key, val))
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
        if let Some((key, val)) = parse_config_env_line(line) {
            if !is_forbidden_secret_key(key) && std::env::var_os(key).is_none() {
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

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Fetch {
            identifiers,
            input,
            output_dir,
            jsonl,
            progress,
            dry_run,
            browser,
            interactive,
            manual_timeout_secs,
            ensure_pdf,
            filename_template,
            report_dir,
            zotero_attach,
            zotero_collection,
            institution,
            use_daemon,
            daemon_addr,
            cancel_stdin,
        } => {
            let cancel = spawn_cancel_stdin_watcher(cancel_stdin);
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(None).await);
            }
            let do_zotero_attach = zotero_attach || zotero_collection.is_some();
            let progress_to_stderr = jsonl;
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
            let papers = tokio::select! {
                _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                res = read_inputs_universal(identifiers, input.as_deref(), &config) => res?,
            };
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
                if progress {
                    for paper in &papers_for_attach {
                        emit_progress_event(
                            &FetchProgressEvent::Resolving {
                                paper: paper.key(),
                                doi: paper.doi.clone(),
                            },
                            progress_to_stderr,
                        );
                    }
                }
                let mut connection = tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                    res = DaemonConnection::connect(&daemon_addr) => res?,
                };
                let req_job_id = Uuid::new_v4().to_string();
                let fetch_req = DaemonRequest::Fetch {
                    id: serde_json::json!(1),
                    papers,
                    job_id: Some(req_job_id.clone()),
                    interactive,
                };
                let response = tokio::select! {
                    _ = cancel.cancelled() => {
                        send_daemon_cancel(&daemon_addr, &req_job_id).await;
                        return Ok(finish_cancelled(None).await);
                    }
                    res = connection.send(&fetch_req) => res?,
                };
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
                if do_zotero_attach {
                    attach_results_to_zotero(
                        &mut results,
                        &papers_for_attach,
                        &zotero_base,
                        zotero_collection.as_deref(),
                        zotero_ensure_pdf,
                        progress.then_some(progress_to_stderr),
                    )
                    .await?;
                }
                if progress {
                    for (paper, result) in papers_for_attach.iter().zip(results.iter()) {
                        if let Some(login_ev) =
                            FetchProgressEvent::chrome_login_from_result(paper, result)
                        {
                            emit_progress_event(&login_ev, progress_to_stderr);
                        }
                        emit_progress_event(
                            &FetchProgressEvent::from_result(paper, result),
                            progress_to_stderr,
                        );
                    }
                }
                if let Some(rdir) = report_dir.as_deref() {
                    let (json_path, _) =
                        export::write_batch_reports(rdir, "download_results", &results)?;
                    eprintln!("report written: {}", json_path.display());
                }
                if !progress || jsonl {
                    print_results(results, jsonl)?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            let fetcher = Fetcher::new(config)?;
            if dry_run {
                for paper in &papers {
                    if cancel.is_cancelled() {
                        return Ok(finish_cancelled(Some(&fetcher)).await);
                    }
                    let check = tokio::select! {
                        _ = cancel.cancelled() => {
                            return Ok(finish_cancelled(Some(&fetcher)).await);
                        }
                        res = fetcher.check(paper) => res,
                    };
                    let line = serde_json::to_string(&check)?;
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    writeln!(lock, "{line}")?;
                    lock.flush()?;
                }
                fetcher.shutdown().await;
                return Ok(ExitCode::SUCCESS);
            }
            let job_id = Uuid::new_v4().to_string();
            let papers_for_attach = papers.clone();
            let options = FetchOptions {
                interactive_manual: interactive,
                cache_tier_hint: CacheTier::ColdNetwork,
                manual_timeout_secs,
                ..Default::default()
            };
            let emitted_logins = Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::<String>::new(),
            ));
            let progress_stop = CancellationToken::new();
            let progress_task = progress.then(|| {
                let mut rx = fetcher.events().subscribe();
                let stop = progress_stop.clone();
                let logins = emitted_logins.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => {
                                while let Ok(env) = rx.try_recv() {
                                    if let Some(ev) = FetchProgressEvent::from_runtime_event(&env.event) {
                                        if let FetchProgressEvent::NeedsChromeLogin { paper, .. } = &ev {
                                            if let Ok(mut set) = logins.lock() {
                                                set.insert(paper.clone());
                                            }
                                        }
                                        emit_progress_event(&ev, progress_to_stderr);
                                    }
                                }
                                break;
                            }
                            msg = rx.recv() => match msg {
                                Ok(env) => {
                                    if let Some(ev) = FetchProgressEvent::from_runtime_event(&env.event) {
                                        if let FetchProgressEvent::NeedsChromeLogin { paper, .. } = &ev {
                                            if let Ok(mut set) = logins.lock() {
                                                set.insert(paper.clone());
                                            }
                                        }
                                        emit_progress_event(&ev, progress_to_stderr);
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                })
            });
            let stream_jsonl = jsonl && !do_zotero_attach;
            let mut results = fetcher
                .fetch_many_with_options_streaming(
                    papers,
                    &job_id,
                    options,
                    cancel.clone(),
                    |res| {
                        if stream_jsonl {
                            emit_jsonl_result_now(res);
                        }
                    },
                )
                .await;
            if let Some(handle) = progress_task {
                progress_stop.cancel();
                let _ = handle.await;
            }
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(Some(&fetcher)).await);
            }
            fetcher.shutdown().await;
            if do_zotero_attach {
                attach_results_to_zotero(
                    &mut results,
                    &papers_for_attach,
                    &zotero_base,
                    zotero_collection.as_deref(),
                    zotero_ensure_pdf,
                    progress.then_some(progress_to_stderr),
                )
                .await?;
            }
            if progress {
                for (paper, result) in papers_for_attach.iter().zip(results.iter()) {
                    let already_emitted = emitted_logins
                        .lock()
                        .map(|s| s.contains(&paper.key()))
                        .unwrap_or(false);
                    if !already_emitted {
                        if let Some(login_ev) =
                            FetchProgressEvent::chrome_login_from_result(paper, result)
                        {
                            emit_progress_event(&login_ev, progress_to_stderr);
                        }
                    }
                    emit_progress_event(
                        &FetchProgressEvent::from_result(paper, result),
                        progress_to_stderr,
                    );
                }
            }
            if let Some(rdir) = report_dir.as_deref() {
                let (json_path, _) =
                    export::write_batch_reports(rdir, "download_results", &results)?;
                eprintln!("report written: {}", json_path.display());
            }
            if !stream_jsonl && (!progress || jsonl) {
                print_results(results, jsonl)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Batch {
            file,
            input_file,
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
            cancel_stdin,
        } => {
            let cancel = spawn_cancel_stdin_watcher(cancel_stdin);
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(None).await);
            }
            let file = match (file, input_file) {
                (Some(a), Some(b)) if a != b => {
                    return Err(FetchError::InvalidInput(
                        "specify either positional <FILE> or --input-file, not two different paths"
                            .into(),
                    ));
                }
                (Some(a), _) => Some(a),
                (None, b) => b,
            };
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
                let mut conn = tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                    res = DaemonConnection::connect(&daemon_addr) => res?,
                };
                if let Some(resume_id) = resume {
                    let control_req = DaemonRequest::ControlJob {
                        id: serde_json::json!(1),
                        job_id: resume_id.clone(),
                        command: "resume".into(),
                    };
                    let resp = tokio::select! {
                        _ = cancel.cancelled() => {
                            send_daemon_cancel(&daemon_addr, &resume_id).await;
                            return Ok(finish_cancelled(None).await);
                        }
                        res = conn.send(&control_req) => res?,
                    };
                    if !resp.ok {
                        return Err(FetchError::Provider(
                            resp.error.unwrap_or_else(|| "daemon resume failed".into()),
                        ));
                    }
                    let val = resp.result.unwrap_or_default();
                    if jsonl {
                        println!("{}", serde_json::to_string(&val)?);
                    } else {
                        println!("{}", serde_json::to_string_pretty(&val)?);
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                let path = file.ok_or_else(|| {
                    FetchError::InvalidInput(
                        "batch requires <FILE> / --input-file or --resume <JOB_ID>".into(),
                    )
                })?;
                let papers = tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                    res = read_inputs_universal(Vec::new(), Some(&path), &config) => res?,
                };
                let req_job_id = job_id.unwrap_or_else(|| Uuid::new_v4().to_string());
                let batch_req = DaemonRequest::BatchFetch {
                    id: serde_json::json!(1),
                    papers,
                    job_id: Some(req_job_id.clone()),
                    name,
                    interactive,
                };
                let resp = tokio::select! {
                    _ = cancel.cancelled() => {
                        send_daemon_cancel(&daemon_addr, &req_job_id).await;
                        return Ok(finish_cancelled(None).await);
                    }
                    res = conn.send(&batch_req) => res?,
                };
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
                } else if jsonl {
                    println!("{}", serde_json::to_string(&val)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&val)?);
                }
                return Ok(ExitCode::SUCCESS);
            }

            let out_report_dir = report_dir.unwrap_or_else(|| config.output_dir.clone());
            let fetcher = Fetcher::new(config)?;
            let mut streamed = false;
            let results = if let Some(resume_id) = resume {
                let pending = fetcher.job_manager().pending_papers_for_resume(&resume_id);
                if pending.is_empty() {
                    if !jsonl {
                        println!("job {resume_id} has no pending papers to resume");
                    } else if let Some(summary) = fetcher.job_manager().get_summary(&resume_id) {
                        println!("{}", serde_json::to_string(&summary)?);
                    }
                    fetcher.shutdown().await;
                    return Ok(ExitCode::SUCCESS);
                }
                let _ = fetcher.control_job(&resume_id, JobControlCommand::Resume);
                let opts = FetchOptions {
                    interactive_manual: interactive,
                    cache_tier_hint: CacheTier::ColdNetwork,
                    ..Default::default()
                };
                streamed = jsonl;
                let results = fetcher
                    .fetch_many_with_options_streaming(
                        pending,
                        &resume_id,
                        opts,
                        cancel.clone(),
                        |res| {
                            if jsonl {
                                emit_jsonl_result_now(res);
                            }
                        },
                    )
                    .await;
                fetcher.sync_results_to_job(&resume_id, &results);
                if cancel.is_cancelled() {
                    let _ = fetcher.control_job(&resume_id, JobControlCommand::Cancel);
                    return Ok(finish_cancelled(Some(&fetcher)).await);
                }
                let _ = fetcher.job_manager().finalize_job(&resume_id);
                results
            } else {
                let path = file.ok_or_else(|| {
                    FetchError::InvalidInput(
                        "batch requires <FILE> / --input-file or --resume <JOB_ID>".into(),
                    )
                })?;
                let papers = tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(Some(&fetcher)).await),
                    res = read_inputs_universal(Vec::new(), Some(&path), fetcher.config()) => res?,
                };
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
                if jsonl || cancel_stdin {
                    let record =
                        fetcher
                            .job_manager()
                            .create_job(job_id, name, papers.clone(), None)?;
                    let actual_job_id = record.job_id.clone();
                    streamed = jsonl;
                    let results = fetcher
                        .fetch_many_with_options_streaming(
                            papers,
                            &actual_job_id,
                            opts,
                            cancel.clone(),
                            |res| {
                                if jsonl {
                                    emit_jsonl_result_now(res);
                                }
                            },
                        )
                        .await;
                    fetcher.sync_results_to_job(&actual_job_id, &results);
                    if cancel.is_cancelled() {
                        let _ = fetcher.control_job(&actual_job_id, JobControlCommand::Cancel);
                        return Ok(finish_cancelled(Some(&fetcher)).await);
                    }
                    let summary_opt = fetcher
                        .job_manager()
                        .finalize_job(&actual_job_id)
                        .ok()
                        .or_else(|| fetcher.job_manager().get_summary(&actual_job_id));
                    if let Some(summary) = summary_opt {
                        eprintln!(
                            "batch job={} total={} ready={} failed={} manual_required={} skipped={}",
                            summary.job_id,
                            summary.total,
                            summary.ready_count,
                            summary.failed_count,
                            summary.manual_required_count,
                            summary.skipped_count
                        );
                    }
                    results
                } else {
                    let (summary, results) =
                        fetcher.fetch_batch_job(job_id, name, papers, opts).await?;
                    eprintln!(
                        "batch job={} total={} ready={} failed={} manual_required={} skipped={}",
                        summary.job_id,
                        summary.total,
                        summary.ready_count,
                        summary.failed_count,
                        summary.manual_required_count,
                        summary.skipped_count
                    );
                    results
                }
            };
            fetcher.shutdown().await;
            let (json_report, _) =
                export::write_batch_reports(&out_report_dir, "download_results", &results)?;
            eprintln!("report written: {}", json_report.display());
            if !streamed {
                print_results(results, jsonl)?;
            }
            Ok(ExitCode::SUCCESS)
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
            cancel_stdin,
        } => {
            let cancel = spawn_cancel_stdin_watcher(cancel_stdin);
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(None).await);
            }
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
            let resp = tokio::select! {
                _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                res = search::federated_search(&sq, &pctx) => res?,
            };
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
                write_search_identifiers_file(out_path, &lines)?;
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
                let job_id = Uuid::new_v4().to_string();
                let results = fetcher
                    .fetch_many_with_options_streaming(
                        papers,
                        &job_id,
                        opts,
                        cancel.clone(),
                        |_| {},
                    )
                    .await;
                if cancel.is_cancelled() {
                    return Ok(finish_cancelled(Some(&fetcher)).await);
                }
                fetcher.shutdown().await;
                print_results(results, false)?;
            }
            Ok(ExitCode::SUCCESS)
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
                return Ok(ExitCode::SUCCESS);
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
                                "{}\t{}\ttotal={}\tready={}\tfailed={}\tmanual={}\tskipped={}\t{}",
                                s.job_id,
                                s.state.as_str(),
                                s.total,
                                s.ready_count,
                                s.failed_count,
                                s.manual_required_count,
                                s.skipped_count,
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
            Ok(ExitCode::SUCCESS)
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
                refs.extend(load_job_papers_for_export(&mgr, jid)?);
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
            Ok(ExitCode::SUCCESS)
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
            cancel_stdin,
        } => {
            let cancel = spawn_cancel_stdin_watcher(cancel_stdin);
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(None).await);
            }
            let mut config = Config::from_env()?;
            if browser_pdf {
                config.browser_enabled = true;
            }
            let bundle_dir = out_dir.unwrap_or_else(|| config.output_dir.join("paperforge_bundle"));

            // If `--input` points to a `.jsonl` file containing serialized `PaperResult`
            // objects (with `status` + optional `artifact`), reuse them directly without
            // re-fetching. Otherwise treat `--input` as a normal identifier/reference file.
            let mut preloaded_results: Vec<PaperResult> = Vec::new();
            let mut remaining_input = input.as_deref();
            if let Some(path) = input.as_deref() {
                if let Some(loaded) = try_load_paper_results_jsonl(path)? {
                    preloaded_results = loaded;
                    remaining_input = None;
                }
            }

            let mut papers = if !identifiers.is_empty() || remaining_input.is_some() {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(None).await),
                    res = read_inputs_universal(identifiers, remaining_input, &config) => res?,
                }
            } else {
                Vec::new()
            };
            if let Some(jid) = job_id.as_deref() {
                let mgr = JobManager::open(&config.data_dir, None)?;
                papers.extend(load_job_papers_for_export(&mgr, jid)?);
            }
            if preloaded_results.is_empty() && papers.is_empty() {
                return Err(FetchError::InvalidInput(
                    "export-paperforge found no input papers, PaperResult JSONL, or job_id".into(),
                ));
            }
            let need_fetcher = !papers.is_empty() || browser_pdf;
            let fetcher_opt = if need_fetcher {
                Some(Fetcher::new(config)?)
            } else {
                None
            };
            let mut results = preloaded_results;
            if !papers.is_empty() {
                if let Some(fetcher) = fetcher_opt.as_ref() {
                    let fetched = fetcher
                        .fetch_many_with_options_streaming(
                            papers,
                            "cli-export-paperforge",
                            FetchOptions::default(),
                            cancel.clone(),
                            |_| {},
                        )
                        .await;
                    if cancel.is_cancelled() {
                        return Ok(finish_cancelled(fetcher_opt.as_ref()).await);
                    }
                    results.extend(fetched);
                }
            }
            let opts = ExportBundleOptions {
                copy_artifacts: !no_copy,
                extract_pdf_markdown: !no_md,
                prefer_browser_pdf: browser_pdf,
                discover_supplementary: true,
            };
            let bm = if browser_pdf {
                fetcher_opt.as_ref().map(|f| f.browser_manager().as_ref())
            } else {
                None
            };
            let bundle = tokio::select! {
                _ = cancel.cancelled() => return Ok(finish_cancelled(fetcher_opt.as_ref()).await),
                res = format_adapter::export_for_paperforge_with_options(
                    &results,
                    &bundle_dir,
                    &opts,
                    bm,
                ) => res?,
            };
            if let Some(fetcher) = fetcher_opt {
                fetcher.shutdown().await;
            }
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
            Ok(ExitCode::SUCCESS)
        }
        Command::RenderPdf {
            target,
            out,
            browser_pdf,
            json,
            cancel_stdin,
        } => {
            let cancel = spawn_cancel_stdin_watcher(cancel_stdin);
            if cancel.is_cancelled() {
                return Ok(finish_cancelled(None).await);
            }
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
                let res = tokio::select! {
                    _ = cancel.cancelled() => return Ok(finish_cancelled(Some(&fetcher)).await),
                    res = fetcher.fetch_paper_with_options(
                        paper.clone(),
                        "cli-render-pdf",
                        FetchOptions {
                            cache_tier_hint: CacheTier::ColdNetwork,
                            ..Default::default()
                        },
                    ) => res,
                };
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

            let rendered = tokio::select! {
                _ = cancel.cancelled() => return Ok(finish_cancelled(fetcher_opt.as_ref()).await),
                res = format_adapter::render_journal_pdf_to_path(
                    &canonical,
                    &default_out,
                    bm_opt.as_deref(),
                ) => res?,
            };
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
            Ok(ExitCode::SUCCESS)
        }
        Command::Mcp {
            browser,
            institution,
            http,
        } => {
            let mut config = Config::from_env()?;
            if browser {
                config.browser_enabled = true;
            }
            if institution {
                config.institution_enabled = true;
            }
            let fetcher = Arc::new(Fetcher::new(config.clone())?);
            let res = if let Some(addr) = http {
                paperforge_fetch::mcp::run_mcp_http(config, fetcher.clone(), &addr).await
            } else {
                paperforge_fetch::mcp::run_mcp_stdio(config, fetcher.clone()).await
            };
            fetcher.shutdown().await;
            res?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Schools { query, json } => {
            let config = Config::from_env()?;
            let presets = institution::search_school_presets_with_dir(
                query.as_deref(),
                Some(&config.data_dir),
            );
            if json {
                println!("{}", serde_json::to_string_pretty(&presets)?);
            } else {
                print_schools_table(&presets, query.as_deref());
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Init {
            mut school,
            mut output_dir,
            mut email,
            mut ensure_pdf,
            json,
        } => {
            let mut config = Config::from_env()?;
            let no_flags =
                school.is_none() && output_dir.is_none() && email.is_none() && !ensure_pdf && !json;
            let mut matched_preset: Option<institution::SchoolPreset> = None;

            if no_flags && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
                let interactive_choice = run_interactive_init_prompts(&config)?;
                output_dir = interactive_choice.output_dir;
                email = interactive_choice.email;
                ensure_pdf = interactive_choice.ensure_pdf;
                matched_preset = interactive_choice.preset;
                school = matched_preset.as_ref().map(|p| p.id.clone());
            }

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
            if matched_preset.is_none() {
                matched_preset = school.as_deref().and_then(|q| {
                    institution::search_school_presets_with_dir(Some(q), Some(&config.data_dir))
                        .into_iter()
                        .next()
                });
            }
            if let Some(preset) = &matched_preset {
                updates.push(("PAPERFORGE_FETCH_INSTITUTION_ENABLED", "1".into()));
                updates.push(("PAPERFORGE_FETCH_SCHOOL_ID", preset.id.clone()));
                updates.push(("PAPERFORGE_FETCH_SCHOOL_NAME", preset.name.clone()));
                updates.push(("PAPERFORGE_FETCH_WEBVPN_BASE", preset.webvpn_base.clone()));
                let kind_str = preset.kind.as_str();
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
                if let Some(key) = &preset.rewrite_key {
                    updates.push(("PAPERFORGE_FETCH_WEBVPN_REWRITE_KEY", key.clone()));
                }
                if let Some(iv) = &preset.rewrite_iv {
                    updates.push(("PAPERFORGE_FETCH_WEBVPN_REWRITE_IV", iv.clone()));
                }
                if let Some(login_url) = &preset.login_url {
                    updates.push(("PAPERFORGE_FETCH_WEBVPN_LOGIN_URL", login_url.clone()));
                }
            }
            std::fs::create_dir_all(&config.output_dir)?;
            std::fs::create_dir_all(&config.data_dir)?;
            let env_path = write_config_env_kv(&config.data_dir, &updates)?;
            let all_schools =
                institution::search_school_presets_with_dir(None, Some(&config.data_dir));
            let summary = serde_json::json!({
                "ok": true,
                "config_env": env_path,
                "output_dir": config.output_dir,
                "data_dir": config.data_dir,
                "school_preset": matched_preset,
                "available_schools_count": all_schools.len(),
                "available_schools": all_schools,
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
                    println!("Tip: run `paperforge-fetch schools <query>` or pass `--school <id>` (e.g. zju, pku, ezproxy) to pre-configure campus access.");
                }
                println!("Zero passwords stored. Next: `paperforge-fetch daemon --hud`");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ConfigCmd { action, key, value } => {
            let config = Config::from_env()?;
            let env_path = saved_config_env_path(&config.data_dir);
            match action.trim().to_ascii_lowercase().as_str() {
                "schools" => {
                    let presets = institution::search_school_presets_with_dir(
                        key.as_deref(),
                        Some(&config.data_dir),
                    );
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { json } => {
            Box::pin(doctor(json)).await?;
            Ok(ExitCode::SUCCESS)
        }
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
            paperforge_fetch::daemon::serve_with_options(config, &listen, options).await?;
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
                    let inst = InstitutionClient::new(&config)?;
                    inst.session_status_report(0, 0)
                }
            } else {
                let config = Config::from_env()?;
                let inst = InstitutionClient::new(&config)?;
                inst.session_status_report(0, 0)
            };
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print_sessions(&report);
            }
            Ok(ExitCode::SUCCESS)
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
                        timeout_secs: timeout_secs.map(|s| s.max(5)),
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
                return Ok(ExitCode::SUCCESS);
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
                Ok(ExitCode::SUCCESS)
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
                Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
    }
}

struct InteractiveInitChoice {
    output_dir: Option<PathBuf>,
    email: Option<String>,
    ensure_pdf: bool,
    preset: Option<institution::SchoolPreset>,
}

fn prompt_stderr_line(prompt: &str) -> Result<String> {
    let stderr = std::io::stderr();
    let mut err_lock = stderr.lock();
    write!(err_lock, "{prompt}")?;
    err_lock.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn run_interactive_init_prompts(config: &Config) -> Result<InteractiveInitChoice> {
    eprintln!("PaperForge-fetch interactive setup (zero passwords are asked for or stored).");
    let dir_input = prompt_stderr_line(&format!(
        "Output directory [{}]: ",
        config.output_dir.display()
    ))?;
    let output_dir = if dir_input.is_empty() {
        None
    } else {
        Some(PathBuf::from(dir_input))
    };

    let current_email = config.unpaywall_email.as_deref().unwrap_or("");
    let email_prompt = if current_email.is_empty() {
        "Contact email for Unpaywall/polite OA APIs (optional, Enter to skip): ".to_string()
    } else {
        format!("Contact email for Unpaywall/polite OA APIs [{current_email}]: ")
    };
    let email_input = prompt_stderr_line(&email_prompt)?;
    let email = if email_input.is_empty() {
        None
    } else {
        Some(email_input)
    };

    let school_kw = prompt_stderr_line(
        "Institutional access school keyword (e.g. zju, 北大, thu, ezproxy, carsi; Enter to skip): ",
    )?;
    let mut chosen_preset: Option<institution::SchoolPreset> = None;
    if !school_kw.is_empty() {
        let matches =
            institution::search_school_presets_with_dir(Some(&school_kw), Some(&config.data_dir));
        if matches.is_empty() {
            eprintln!(
                "No presets matched `{school_kw}`. You can run `paperforge-fetch schools` later."
            );
        } else {
            let shown = matches.len().min(10);
            eprintln!(
                "Matching school presets (showing {shown} of {}):",
                matches.len()
            );
            for (idx, preset) in matches.iter().take(shown).enumerate() {
                eprintln!(
                    "  {:>2}. {:<16} [{}] {} ({})",
                    idx + 1,
                    preset.id,
                    preset.kind.as_str(),
                    preset.name,
                    preset.webvpn_base
                );
            }
            let pick_raw = prompt_stderr_line("Select preset number [1, or 0 to skip]: ")?;
            let pick_idx = if pick_raw.is_empty() {
                1usize
            } else {
                pick_raw.parse::<usize>().unwrap_or(0)
            };
            if pick_idx >= 1 && pick_idx <= shown {
                chosen_preset = Some(matches[pick_idx - 1].clone());
            }
        }
    }

    let ensure_input =
        prompt_stderr_line("Auto-synthesize searchable PDF for JATS XML/HTML results? [y/N]: ")?;
    let ensure_pdf = matches!(
        ensure_input.to_ascii_lowercase().as_str(),
        "y" | "yes" | "1" | "true"
    );

    Ok(InteractiveInitChoice {
        output_dir,
        email,
        ensure_pdf,
        preset: chosen_preset,
    })
}

fn print_schools_table(presets: &[institution::SchoolPreset], query: Option<&str>) {
    if presets.is_empty() {
        if let Some(q) = query {
            println!("No school presets matched `{q}`.");
        } else {
            println!("No school presets available.");
        }
        return;
    }
    println!("{:<18} {:<10} {:<38} GATEWAY", "ID", "KIND", "NAME");
    println!("{}", "-".repeat(96));
    for p in presets {
        let gateway = if !p.webvpn_base.is_empty() {
            p.webvpn_base.as_str()
        } else if let Some(idp) = p.carsi_idp.as_deref() {
            idp
        } else {
            p.template.as_deref().unwrap_or("-")
        };
        println!(
            "{:<18} {:<10} {:<38} {}",
            p.id,
            p.kind.as_str(),
            p.name,
            gateway
        );
    }
    println!("\nTotal: {} preset(s)", presets.len());
}

/// Detect whether `path` is a `.jsonl` file containing serialized `PaperResult`
/// objects (e.g. output from `paperforge-fetch fetch --jsonl`).
/// Returns `Ok(Some(results))` when all non-empty lines are valid `PaperResult`
/// JSON objects with a `"status"` field, or `Ok(None)` when the file should be
/// parsed as identifiers/references instead.
fn try_load_paper_results_jsonl(path: &Path) -> Result<Option<Vec<PaperResult>>> {
    let is_jsonl = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
    if !is_jsonl {
        return Ok(None);
    }
    let content = std::fs::read_to_string(path)?;
    let mut results = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Ok(None);
        };
        let Some(obj) = val.as_object() else {
            return Ok(None);
        };
        if !obj.contains_key("status") {
            return Ok(None);
        }
        let Ok(pr) = serde_json::from_value::<PaperResult>(val) else {
            return Ok(None);
        };
        results.push(pr);
    }
    if results.is_empty() {
        Ok(None)
    } else {
        Ok(Some(results))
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
            if p.doi.is_none()
                && p.pmid.is_none()
                && p.pmcid.is_none()
                && p.arxiv_id.is_none()
                && p.title.is_some()
            {
                let mut parsed = input_parser::parse_text(p.title.as_deref().unwrap_or(trimmed));
                for it in &mut parsed.items {
                    it.raw = trimmed.to_string();
                }
                raw_items.extend(parsed.items);
            } else {
                direct_papers.push(p);
            }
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
                if !guide.open_url.is_empty() {
                    println!("  open: {}", guide.open_url);
                }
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
    emit_progress: Option<bool>,
) -> Result<()> {
    enum BatchMode {
        Api { collection_key: Option<String> },
        Connector,
        Offline { reason: String },
    }

    let client = ZoteroClient::new(base_url)?;
    let requested_collection = collection
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(ToString::to_string);

    // 3-tier batch handshake:
    // 1. Keep exact Tier 1 order (`collections` -> `probe` -> `authorize`) so
    //    Zotero 10+ shows the authorize dialog at most once per batch; if the
    //    named collection does not yet exist, auto-create it immediately after
    //    `authorize()` once `Zotero-Server-ID` and `Zotero-API-Key` are present.
    // 2. Fall back to Tier 2 built-in Zotero Connector (`/connector/*`) on
    //    404/405/403 or missing `Zotero-Server-ID` (Zotero 6/7/8).
    // 3. Fall back to Tier 3 local staging when Zotero desktop is not running.
    let mut needs_collection_create = false;
    let mut mode = match requested_collection.as_deref() {
        Some(col) => match client.find_collection_key(col).await {
            Ok(Some(key)) => BatchMode::Api {
                collection_key: Some(key),
            },
            Ok(None) => {
                needs_collection_create = true;
                BatchMode::Api {
                    collection_key: None,
                }
            }
            Err(err)
                if paperforge_fetch::zotero::is_api_fallback_error(&err)
                    || paperforge_fetch::zotero::is_connect_or_timeout_error(&err) =>
            {
                match client.connector_ping().await {
                    Ok(true) => BatchMode::Connector,
                    Ok(false) => BatchMode::Offline {
                        reason: "Zotero Connector ping returned non-2xx".into(),
                    },
                    Err(ping_err) => BatchMode::Offline {
                        reason: format!("Zotero desktop is not running ({ping_err})"),
                    },
                }
            }
            Err(err) => return Err(err),
        },
        None => BatchMode::Api {
            collection_key: None,
        },
    };

    if matches!(mode, BatchMode::Api { .. }) {
        let fallback_reason = match client.probe().await {
            Ok(server_id) if !server_id.is_empty() => {
                match client.authorize("PaperForge-fetch").await {
                    Ok(_) => None,
                    Err(err)
                        if paperforge_fetch::zotero::is_api_fallback_error(&err)
                            || paperforge_fetch::zotero::is_connect_or_timeout_error(&err) =>
                    {
                        Some(err.to_string())
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(_) => Some("Zotero-Server-ID missing; trying Zotero Connector".into()),
            Err(err)
                if paperforge_fetch::zotero::is_api_fallback_error(&err)
                    || paperforge_fetch::zotero::is_connect_or_timeout_error(&err) =>
            {
                Some(err.to_string())
            }
            Err(err) => return Err(err),
        };
        if let Some(reason) = fallback_reason {
            mode = match client.connector_ping().await {
                Ok(true) => {
                    tracing::info!(%reason, "switching Zotero writeback to Connector protocol (Zotero 6/7/8/10)");
                    BatchMode::Connector
                }
                Ok(false) => BatchMode::Offline {
                    reason: "Zotero Connector ping returned non-2xx".into(),
                },
                Err(ping_err) => BatchMode::Offline {
                    reason: format!("Zotero desktop is not running ({ping_err})"),
                },
            };
        } else if needs_collection_create {
            if let Some(col) = requested_collection.as_deref() {
                match client.create_collection(col).await {
                    Ok(new_key) => {
                        tracing::info!(collection = col, key = %new_key, "zotero: auto-created missing collection");
                        mode = BatchMode::Api {
                            collection_key: Some(new_key),
                        };
                    }
                    Err(err)
                        if paperforge_fetch::zotero::is_api_fallback_error(&err)
                            || paperforge_fetch::zotero::is_connect_or_timeout_error(&err) =>
                    {
                        mode = match client.connector_ping().await {
                            Ok(true) => BatchMode::Connector,
                            Ok(false) => BatchMode::Offline {
                                reason: "Zotero Connector ping returned non-2xx".into(),
                            },
                            Err(ping_err) => BatchMode::Offline {
                                reason: format!("Zotero desktop is not running ({ping_err})"),
                            },
                        };
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            collection = col,
                            "zotero: could not auto-create missing collection; saving to library root"
                        );
                    }
                }
            }
        }
    }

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
        let active_col = match &mode {
            BatchMode::Api { collection_key } => collection_key.clone(),
            BatchMode::Connector | BatchMode::Offline { .. } => requested_collection.clone(),
        };
        if let Some(to_stderr) = emit_progress {
            emit_progress_event(
                &FetchProgressEvent::ZoteroAttaching {
                    paper: paper.key(),
                    doi: result.doi.clone().or_else(|| paper.doi.clone()),
                    zotero_collection: active_col,
                },
                to_stderr,
            );
        }
        let canonical = result
            .format_info
            .as_ref()
            .and_then(|f| f.canonical_json_path.as_deref())
            .and_then(|p| paperforge_fetch::daemon::load_canonical_from_path(p, Some(paper)).ok())
            .or_else(|| {
                paperforge_fetch::daemon::load_canonical_from_path(&attach_path, Some(paper)).ok()
            });

        let outcome = match &mode {
            BatchMode::Api { collection_key } => {
                match client
                    .attach_artifact_with_canonical(
                        paper,
                        &attach_path,
                        canonical.as_ref(),
                        collection_key.as_deref(),
                    )
                    .await
                {
                    Ok(key) => Ok(paperforge_fetch::zotero::ZoteroWriteOutcome {
                        zotero_status: "attached_api".to_string(),
                        zotero_key: Some(key),
                        zotero_collection: collection_key.clone(),
                        message: None,
                    }),
                    Err(err) if paperforge_fetch::zotero::is_api_fallback_error(&err) => {
                        tracing::info!(
                            %err,
                            "zotero REST write unsupported; falling back to Connector protocol"
                        );
                        mode = BatchMode::Connector;
                        client
                            .attach_via_connector(
                                paper,
                                &attach_path,
                                canonical.as_ref(),
                                requested_collection.as_deref(),
                            )
                            .await
                    }
                    Err(err) if paperforge_fetch::zotero::is_connect_or_timeout_error(&err) => {
                        Ok(paperforge_fetch::zotero::staged_locally_outcome(
                            &attach_path,
                            requested_collection.clone(),
                            &format!("Zotero desktop disconnected ({err})"),
                        ))
                    }
                    Err(err) => Err(err),
                }
            }
            BatchMode::Connector => {
                client
                    .attach_via_connector(
                        paper,
                        &attach_path,
                        canonical.as_ref(),
                        requested_collection.as_deref(),
                    )
                    .await
            }
            BatchMode::Offline { reason } => Ok(paperforge_fetch::zotero::staged_locally_outcome(
                &attach_path,
                requested_collection.clone(),
                reason,
            )),
        };

        match outcome {
            Ok(out) => {
                result.zotero_status = Some(out.zotero_status.clone());
                result.zotero_key = out.zotero_key;
                result.zotero_collection = out.zotero_collection;
                if let Some(msg) = out.message {
                    if out.zotero_status == "staged_locally" {
                        eprintln!("zotero offline for {}: {msg}", paper.key());
                        result.message = Some(match &result.message {
                            Some(existing) => format!("{existing}; zotero: {msg}"),
                            None => format!("zotero: {msg}"),
                        });
                    }
                }
            }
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

fn compute_chrome_session_readiness(
    browser_available: bool,
    vault_summary: Option<&paperforge_fetch::session_vault::SessionVaultSummary>,
    webvpn_ticket_valid_or_unprobed: bool,
) -> (bool, usize) {
    let (school_count, publisher_count) = vault_summary
        .map(|summary| {
            let schools = summary
                .schools
                .iter()
                .filter(|s| s.cookie_count > 0 && matches!(s.state.as_str(), "valid" | "present"))
                .count();
            let publishers = summary
                .publishers
                .iter()
                .filter(|p| p.cookie_count > 0 && matches!(p.state.as_str(), "valid" | "present"))
                .count();
            (schools, publishers)
        })
        .unwrap_or((0, 0));
    let session_count = school_count
        + publisher_count
        + usize::from(webvpn_ticket_valid_or_unprobed && school_count == 0);
    (browser_available && session_count > 0, session_count)
}

/// Check whether `output_dir` is usable without creating any directory in CWD.
fn check_output_dir_readonly(path: &Path) -> (bool, Option<String>) {
    if path.exists() {
        if path.is_dir() {
            return (true, None);
        }
        return (
            false,
            Some(format!(
                "output path exists and is not a directory: {}",
                path.display()
            )),
        );
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    for ancestor in abs.ancestors().skip(1) {
        if ancestor.exists() {
            if ancestor.is_dir() {
                return (true, None);
            }
            return (
                false,
                Some(format!(
                    "ancestor of output_dir is not a directory: {}",
                    ancestor.display()
                )),
            );
        }
    }
    (true, None)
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
    // Read-only check: `doctor` must NEVER create `./out/` or `./out/.tmp/` in CWD.
    let (output_dir_ok, output_dir_error) = check_output_dir_readonly(&config.output_dir);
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
    let session_report = institution.session_status_report(0, 0);
    let webvpn_expired = session_report.webvpn_expired
        || webvpn_probe
            .as_ref()
            .is_some_and(|p| p.ticket_present && p.reachable && !p.session_valid);
    let campus_direct_ok = if webvpn_expired && !institution.campus_direct_verified() {
        Some(false)
    } else {
        session_report.campus_direct_ok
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
    let browser_executable =
        paperforge_fetch::browser::detect_browser_executable(config.browser_executable.as_deref());
    let browser_available = browser_executable.is_some();
    let vault_summary =
        paperforge_fetch::session_vault::SessionVault::open(config.session_vault_path())
            .ok()
            .map(|vault| vault.summary());
    let (chrome_session_ready, chrome_session_count) = compute_chrome_session_readiness(
        browser_available,
        vault_summary.as_ref(),
        institution.ticket_present() && !webvpn_expired,
    );
    let widget_path = paperforge_fetch::ui_server::native_widget_path();
    let widget_available = paperforge_fetch::ui_server::native_widget_available();
    let mut report = serde_json::json!({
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
    if let Some(obj) = report.as_object_mut() {
        obj.insert(
            "campus_direct_ok".into(),
            serde_json::json!(campus_direct_ok),
        );
        obj.insert("webvpn_expired".into(), serde_json::json!(webvpn_expired));
        obj.insert(
            "browser_detected".into(),
            serde_json::json!(browser_available),
        );
        obj.insert(
            "browser_available".into(),
            serde_json::json!(browser_available),
        );
        obj.insert(
            "chrome_session_ready".into(),
            serde_json::json!(chrome_session_ready),
        );
        obj.insert(
            "chrome_session_count".into(),
            serde_json::json!(chrome_session_count),
        );
        obj.insert(
            "browser_executable".into(),
            serde_json::json!(browser_executable),
        );
        obj.insert(
            "widget_available".into(),
            serde_json::json!(widget_available),
        );
        obj.insert("widget_path".into(), serde_json::json!(widget_path));
    }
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

fn load_job_papers_for_export(mgr: &JobManager, jid: &str) -> Result<Vec<PaperRef>> {
    let job = mgr
        .get_job(jid)
        .ok_or_else(|| FetchError::InvalidInput(format!("unknown job_id: {jid}")))?;
    let mut papers = Vec::with_capacity(job.order.len());
    for key in &job.order {
        if let Some(rec) = job.papers.get(key) {
            papers.push(rec.paper.clone());
        }
    }
    Ok(papers)
}

fn write_search_identifiers_file(out_path: &Path, lines: &[String]) -> Result<()> {
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, lines.join("\n"))?;
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn cli_parses_schools_batch_export_mcp_and_global_no_config() {
        let parsed = Cli::try_parse_from(["paperforge-fetch", "schools", "ezproxy", "--json"])
            .expect("parse schools");
        assert!(!parsed.no_config);
        match parsed.command {
            Command::Schools { query, json } => {
                assert_eq!(query.as_deref(), Some("ezproxy"));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = Cli::try_parse_from([
            "paperforge-fetch",
            "--no-config",
            "batch",
            "--input-file",
            "papers.xlsx",
            "--jsonl",
            "--cancel-stdin",
        ])
        .expect("parse batch --input-file");
        assert!(parsed.no_config);
        match parsed.command {
            Command::Batch {
                file,
                input_file,
                jsonl,
                cancel_stdin,
                ..
            } => {
                assert!(file.is_none());
                assert_eq!(input_file, Some(PathBuf::from("papers.xlsx")));
                assert!(jsonl);
                assert!(cancel_stdin);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = Cli::try_parse_from([
            "paperforge-fetch",
            "export-paperforge",
            "--input",
            "results.jsonl",
            "--output-dir",
            "./bundle",
            "--cancel-stdin",
        ])
        .expect("parse export-paperforge --output-dir");
        match parsed.command {
            Command::ExportPaperforge {
                input,
                out_dir,
                cancel_stdin,
                ..
            } => {
                assert_eq!(input, Some(PathBuf::from("results.jsonl")));
                assert_eq!(out_dir, Some(PathBuf::from("./bundle")));
                assert!(cancel_stdin);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = Cli::try_parse_from(["paperforge-fetch", "mcp", "--http"])
            .expect("parse mcp --http default");
        match parsed.command {
            Command::Mcp { http, .. } => {
                assert_eq!(http.as_deref(), Some("127.0.0.1:18739"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = Cli::try_parse_from(["paperforge-fetch", "mcp", "--http", "127.0.0.1:19999"])
            .expect("parse mcp --http custom");
        match parsed.command {
            Command::Mcp { http, .. } => {
                assert_eq!(http.as_deref(), Some("127.0.0.1:19999"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = Cli::try_parse_from(["paperforge-fetch", "mcp"]).expect("parse mcp stdio");
        match parsed.command {
            Command::Mcp { http, .. } => assert!(http.is_none()),
            other => panic!("unexpected command: {other:?}"),
        }

        for args in [
            vec![
                "paperforge-fetch",
                "fetch",
                "10.1000/test",
                "--cancel-stdin",
            ],
            vec!["paperforge-fetch", "search", "tendon", "--cancel-stdin"],
            vec!["paperforge-fetch", "render-pdf", "a.xml", "--cancel-stdin"],
        ] {
            assert!(
                Cli::try_parse_from(args.clone()).is_ok(),
                "expected valid CLI args: {args:?}"
            );
        }
    }

    #[test]
    fn export_paperforge_reuses_paper_result_jsonl_and_ignores_id_jsonl() {
        let dir = tempfile::TempDir::new().unwrap();
        let pr_path = dir.path().join("results.jsonl");
        let paper = PaperRef::parse_input("10.1038/nature12373").unwrap();
        let mut res = PaperResult::new(&paper);
        res.status = OutcomeStatus::FetchedOa;
        let line = serde_json::to_string(&res).unwrap();
        std::fs::write(&pr_path, format!("{line}\n")).unwrap();

        let loaded = try_load_paper_results_jsonl(&pr_path).unwrap();
        assert!(loaded.is_some());
        let items = loaded.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].doi.as_deref(), Some("10.1038/nature12373"));
        assert_eq!(items[0].status, OutcomeStatus::FetchedOa);

        // Plain identifier JSONL (no `status` field) should return None so
        // `read_inputs_universal` handles it as an input queue.
        let ids_path = dir.path().join("ids.jsonl");
        std::fs::write(&ids_path, "{\"doi\":\"10.1038/nature12373\"}\n").unwrap();
        assert!(try_load_paper_results_jsonl(&ids_path).unwrap().is_none());
    }

    #[test]
    fn parse_config_env_line_strips_matching_quotes_only() {
        assert_eq!(
            parse_config_env_line("FOO=\"bar baz\""),
            Some(("FOO", "bar baz"))
        );
        assert_eq!(
            parse_config_env_line("FOO = 'single quoted'"),
            Some(("FOO", "single quoted"))
        );
        assert_eq!(
            parse_config_env_line("FOO=\"mismatched'"),
            Some(("FOO", "\"mismatched'"))
        );
        assert_eq!(parse_config_env_line("FOO=plain"), Some(("FOO", "plain")));
        assert_eq!(parse_config_env_line("EMPTY=\"\""), Some(("EMPTY", "")));
        assert_eq!(parse_config_env_line("# COMMENT=1"), None);
        assert_eq!(parse_config_env_line("   "), None);
        assert_eq!(parse_config_env_line("=missing_key"), None);
    }

    #[test]
    fn write_search_identifiers_file_creates_nested_parent_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        let nested = dir.path().join("a").join("b").join("queue.txt");
        let lines = vec!["10.1038/nature12373".to_string(), "pmid:12345".to_string()];
        write_search_identifiers_file(&nested, &lines).unwrap();
        assert_eq!(
            std::fs::read_to_string(&nested).unwrap(),
            "10.1038/nature12373\npmid:12345"
        );
    }

    #[test]
    fn load_job_papers_for_export_errors_on_unknown_job_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let mgr = JobManager::open(dir.path(), None).unwrap();
        let err = load_job_papers_for_export(&mgr, "does-not-exist").unwrap_err();
        assert!(matches!(err, FetchError::InvalidInput(_)));
        assert!(err.to_string().contains("unknown job_id: does-not-exist"));
    }

    #[test]
    fn cli_parses_zotero_collection_alias_and_progress_flag() {
        let parsed = Cli::try_parse_from([
            "paperforge-fetch",
            "fetch",
            "10.1038/nature12373",
            "--zotero-collection",
            "宫颈癌",
            "--progress",
        ])
        .expect("parse fetch --zotero-collection --progress");
        match parsed.command {
            Command::Fetch {
                zotero_collection,
                progress,
                zotero_attach,
                ..
            } => {
                assert_eq!(zotero_collection.as_deref(), Some("宫颈癌"));
                assert!(progress);
                assert!(!zotero_attach);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let legacy = Cli::try_parse_from([
            "paperforge-fetch",
            "get",
            "10.1038/nature12373",
            "--collection",
            "ABCD1234",
            "--zotero-attach",
        ])
        .expect("parse get --collection");
        match legacy.command {
            Command::Fetch {
                zotero_collection,
                zotero_attach,
                progress,
                ..
            } => {
                assert_eq!(zotero_collection.as_deref(), Some("ABCD1234"));
                assert!(zotero_attach);
                assert!(!progress);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn doctor_chrome_session_readiness_checks_browser_and_sessions() {
        use paperforge_fetch::session_vault::{
            PublisherSessionSummary, SchoolSessionSummary, SessionVaultSummary,
        };
        let empty = SessionVaultSummary::default();
        assert_eq!(
            compute_chrome_session_readiness(false, Some(&empty), false),
            (false, 0)
        );
        assert_eq!(
            compute_chrome_session_readiness(true, Some(&empty), false),
            (false, 0)
        );
        assert_eq!(
            compute_chrome_session_readiness(true, Some(&empty), true),
            (true, 1)
        );
        assert_eq!(
            compute_chrome_session_readiness(false, Some(&empty), true),
            (false, 1)
        );

        let with_pub = SessionVaultSummary {
            publishers: vec![PublisherSessionSummary {
                publisher: "elsevier".into(),
                cookie_count: 3,
                state: "present".into(),
                ..Default::default()
            }],
            schools: vec![SchoolSessionSummary {
                school_id: "test".into(),
                cookie_count: 1,
                state: "expired".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            compute_chrome_session_readiness(true, Some(&with_pub), false),
            (true, 1)
        );
    }

    #[tokio::test]
    async fn attach_results_to_zotero_resolves_named_collection_via_mock_api() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http(stream: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if buf.len() - (end + 4) >= len {
                    break;
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        std::fs::write(pdf_file.path(), b"%PDF-1.4 fake test pdf").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let reply = |body: &str, extra_hdr: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra_hdr}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            // 1. GET /api/users/0/collections
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(
                req.starts_with("GET /api/users/0/collections HTTP/1.1"),
                "{req}"
            );
            let cols = r#"[{"key":"CERV1234","data":{"name":"宫颈癌","parentCollection":false}}]"#;
            s.write_all(reply(cols, "").as_bytes()).await.unwrap();
            drop(s);

            // 2. GET /api/ (probe)
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(req.starts_with("GET /api/ HTTP/1.1"), "{req}");
            s.write_all(reply("", "Zotero-Server-ID: srv123\r\n").as_bytes())
                .await
                .unwrap();
            drop(s);

            // 3. POST /api/local/authorize
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(
                req.starts_with("POST /api/local/authorize HTTP/1.1"),
                "{req}"
            );
            s.write_all(reply(r#"{"key":"mockkey"}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);

            // 4. POST /api/users/0/items (parent journalArticle)
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(req.starts_with("POST /api/users/0/items HTTP/1.1"), "{req}");
            assert!(
                req.contains(r#""collections":["CERV1234"]"#),
                "expected resolved collection key CERV1234 in payload: {req}"
            );
            s.write_all(reply(r#"{"success":{"0":"PARENT01"},"failed":{}}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);

            // 5. POST /api/users/0/items (child attachment)
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(req.starts_with("POST /api/users/0/items HTTP/1.1"), "{req}");
            assert!(req.contains(r#""parentItem":"PARENT01""#), "{req}");
            s.write_all(reply(r#"{"success":{"0":"ATTACH01"},"failed":{}}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);

            // 6. POST /api/users/0/items/ATTACH01/file (upload auth -> exists=1 short-circuit)
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http(&mut s).await;
            assert!(
                req.starts_with("POST /api/users/0/items/ATTACH01/file HTTP/1.1"),
                "{req}"
            );
            s.write_all(reply(r#"{"exists":1}"#, "").as_bytes())
                .await
                .unwrap();
            drop(s);
        });

        let paper = PaperRef {
            doi: Some("10.1000/cerv".into()),
            title: Some("Cervical MRI Study".into()),
            ..Default::default()
        };
        let mut results = vec![PaperResult {
            status: OutcomeStatus::FetchedOa,
            doi: paper.doi.clone(),
            artifact: Some(paperforge_fetch::domain::Artifact {
                path: pdf_file.path().to_path_buf(),
                sha256: "abc".into(),
                bytes: 22,
                format: paperforge_fetch::domain::Format::Pdf,
                version: None,
                source: paperforge_fetch::domain::ProviderId::EuropePmc,
                verification: Default::default(),
            }),
            ..PaperResult::new(&paper)
        }];

        attach_results_to_zotero(
            &mut results,
            &[paper],
            &format!("http://{addr}"),
            Some("宫颈癌"),
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(results[0].zotero_key.as_deref(), Some("PARENT01"));
        assert_eq!(results[0].zotero_collection.as_deref(), Some("CERV1234"));
        assert_eq!(results[0].zotero_status.as_deref(), Some("attached_api"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn attach_results_to_zotero_falls_back_to_connector_on_404() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_raw(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
            let mut buf = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if buf.len() - (end + 4) >= len {
                    return (head, buf[end + 4..end + 4 + len].to_vec());
                }
            }
        }

        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        let bytes = b"%PDF-1.4 zotero 7 connector".to_vec();
        let expected = bytes.clone();
        std::fs::write(pdf_file.path(), &bytes).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1. GET /api/users/0/collections -> 404 (Zotero 7/8)
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_raw(&mut s).await;
            assert!(
                head.starts_with("GET /api/users/0/collections HTTP/1.1"),
                "{head}"
            );
            s.write_all(
                b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
            drop(s);
            // 2. POST /connector/ping (batch probe)
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_raw(&mut s).await;
            assert!(head.starts_with("POST /connector/ping HTTP/1.1"), "{head}");
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 3. POST /connector/ping (per-item check)
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_raw(&mut s).await;
            assert!(head.starts_with("POST /connector/ping HTTP/1.1"), "{head}");
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 4. POST /connector/saveItems
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_raw(&mut s).await;
            assert!(
                head.starts_with("POST /connector/saveItems HTTP/1.1"),
                "{head}"
            );
            s.write_all(b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 5. POST /connector/getSelectedCollection
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_raw(&mut s).await;
            assert!(
                head.starts_with("POST /connector/getSelectedCollection HTTP/1.1"),
                "{head}"
            );
            let body = r#"{"targets":[{"id":"C9","name":"宫颈癌","level":1}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            drop(s);
            // 6. POST /connector/updateSession
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_http_raw(&mut s).await;
            assert!(
                head.starts_with("POST /connector/updateSession HTTP/1.1"),
                "{head}"
            );
            assert!(String::from_utf8_lossy(&body).contains(r#""target":"C9""#));
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
            // 7. POST /connector/saveAttachment
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_http_raw(&mut s).await;
            assert!(
                head.starts_with("POST /connector/saveAttachment HTTP/1.1"),
                "{head}"
            );
            assert_eq!(body, expected);
            s.write_all(b"HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(s);
        });

        let paper = PaperRef {
            doi: Some("10.1000/z7".into()),
            title: Some("Zotero 7 Study".into()),
            ..Default::default()
        };
        let mut results = vec![PaperResult {
            status: OutcomeStatus::FetchedOa,
            doi: paper.doi.clone(),
            artifact: Some(paperforge_fetch::domain::Artifact {
                path: pdf_file.path().to_path_buf(),
                sha256: "def".into(),
                bytes: bytes.len() as u64,
                format: paperforge_fetch::domain::Format::Pdf,
                version: None,
                source: paperforge_fetch::domain::ProviderId::EuropePmc,
                verification: Default::default(),
            }),
            ..PaperResult::new(&paper)
        }];

        attach_results_to_zotero(
            &mut results,
            &[paper],
            &format!("http://{addr}"),
            Some("宫颈癌"),
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            results[0].zotero_status.as_deref(),
            Some("attached_connector")
        );
        assert!(results[0].zotero_key.is_some());
        assert_eq!(results[0].zotero_collection.as_deref(), Some("宫颈癌"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn attach_results_to_zotero_stages_locally_when_closed() {
        let pdf_file = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        let bytes = b"%PDF-1.4 offline preserved".to_vec();
        std::fs::write(pdf_file.path(), &bytes).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let paper = PaperRef {
            doi: Some("10.1000/closed".into()),
            title: Some("Closed Zotero Paper".into()),
            ..Default::default()
        };
        let mut results = vec![PaperResult {
            status: OutcomeStatus::FetchedOa,
            doi: paper.doi.clone(),
            artifact: Some(paperforge_fetch::domain::Artifact {
                path: pdf_file.path().to_path_buf(),
                sha256: "ghi".into(),
                bytes: bytes.len() as u64,
                format: paperforge_fetch::domain::Format::Pdf,
                version: None,
                source: paperforge_fetch::domain::ProviderId::EuropePmc,
                verification: Default::default(),
            }),
            ..PaperResult::new(&paper)
        }];

        attach_results_to_zotero(
            &mut results,
            &[paper],
            &format!("http://{addr}"),
            None,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(results[0].zotero_status.as_deref(), Some("staged_locally"));
        assert!(results[0].zotero_key.is_none());
        assert_eq!(std::fs::read(pdf_file.path()).unwrap(), bytes);
    }
}
