#![allow(clippy::field_reassign_with_default)]

use paperforge_fetch::browser::{BrowserDocument, BrowserResolution, BrowserStatus};
use paperforge_fetch::browser_manager::{MockBrowserBackend, MockManualBehavior};
use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{FetchOptions, Format, OutcomeStatus, PaperRef};
use paperforge_fetch::events::EventBus;
use paperforge_fetch::mcp::{handle_mcp_request, McpContext};
use paperforge_fetch::router::Fetcher;
use paperforge_fetch::session_vault::SavedCookie;
use paperforge_fetch::state_machine::{
    JobControlCommand, JobManager, JobState, LaneMask, PaperLifecycleState,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn build_pdf(title: &str, doi: &str) -> Vec<u8> {
    use lopdf::{Dictionary, Document, Object};
    let mut doc = Document::new();
    let font = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Font".to_vec())),
            (b"Subtype".to_vec(), Object::Name(b"Type1".to_vec())),
            (b"BaseFont".to_vec(), Object::Name(b"Helvetica".to_vec())),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    let fonts = [(b"F1".to_vec(), Object::Reference(font))]
        .into_iter()
        .collect::<Dictionary>();
    let page = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
            (
                b"MediaBox".to_vec(),
                Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
            (
                b"Resources".to_vec(),
                Object::Dictionary(
                    [(b"Font".to_vec(), Object::Dictionary(fonts))]
                        .into_iter()
                        .collect::<Dictionary>(),
                ),
            ),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    let safe = title.replace('(', "[").replace(')', "]");
    doc.add_page_contents(
        page,
        format!(
            "BT /F1 12 Tf 72 720 Td ({safe} {doi} Verified study content Introduction Methods Results Discussion of the full article.) Tj ET"
        )
        .into_bytes(),
    )
    .unwrap();
    let pages = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
            (b"Count".to_vec(), 1.into()),
            (
                b"Kids".to_vec(),
                Object::Array(vec![Object::Reference(page)]),
            ),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    let catalog = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(pages)),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    doc.trailer.set(b"Root", Object::Reference(catalog));
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[test]
fn fsm_transitions_checkpoint_reload_and_job_controls() {
    assert!(PaperLifecycleState::Queued.can_transition_to(PaperLifecycleState::ResolvingMetadata));
    assert!(!PaperLifecycleState::Queued.can_transition_to(PaperLifecycleState::Downloading));
    assert!(!PaperLifecycleState::Ready.can_transition_to(PaperLifecycleState::RacingLanes));
    assert!(!PaperLifecycleState::NotEntitled.can_transition_to(PaperLifecycleState::Unlocking));

    let temp = TempDir::new().unwrap();
    let events = Arc::new(EventBus::new());
    let jm = JobManager::open(temp.path(), Some(events)).unwrap();

    let papers: Vec<PaperRef> = (1..=4)
        .map(|i| PaperRef::parse_input(&format!("10.1016/j.fsm.{i}")).unwrap())
        .collect();
    jm.create_job(
        Some("job-ckpt".into()),
        Some("FSM Test".into()),
        papers.clone(),
        None,
    )
    .unwrap();

    // Paper 1 -> Ready; Paper 2 -> Failed; Paper 3 -> ManualRequired; Paper 4 -> stays RacingLanes (in-flight)
    jm.transition_paper(
        "job-ckpt",
        &papers[0].key(),
        PaperLifecycleState::Ready,
        Some(LaneMask::OPENALEX),
        Some("ok".into()),
        None,
        None,
    )
    .unwrap();
    jm.transition_paper(
        "job-ckpt",
        &papers[1].key(),
        PaperLifecycleState::RacingLanes,
        Some(LaneMask::OPENALEX),
        None,
        None,
        None,
    )
    .unwrap();
    jm.transition_paper(
        "job-ckpt",
        &papers[1].key(),
        PaperLifecycleState::Failed,
        None,
        Some("network_error".into()),
        Some("NETWORK_ERROR".into()),
        Some("retry_later".into()),
    )
    .unwrap();
    jm.transition_paper(
        "job-ckpt",
        &papers[2].key(),
        PaperLifecycleState::RacingLanes,
        Some(LaneMask::INSTITUTION),
        None,
        None,
        None,
    )
    .unwrap();
    jm.register_manual_required(
        "job-ckpt",
        &papers[2].key(),
        Some("publisher:elsevier"),
        "browser",
        "Elsevier SSO required",
        "https://www.sciencedirect.com/p3",
    )
    .unwrap();
    jm.transition_paper(
        "job-ckpt",
        &papers[3].key(),
        PaperLifecycleState::RacingLanes,
        Some(LaneMask::INSTITUTION),
        None,
        None,
        None,
    )
    .unwrap();

    // Pause -> Resume -> RetryFailed
    let paused = jm
        .control_job("job-ckpt", JobControlCommand::Pause)
        .unwrap();
    assert_eq!(paused.state, JobState::Paused);
    let resumed = jm
        .control_job("job-ckpt", JobControlCommand::Resume)
        .unwrap();
    assert_eq!(resumed.state, JobState::Running);
    let retried = jm
        .control_job("job-ckpt", JobControlCommand::RetryFailed)
        .unwrap();
    assert_eq!(retried.failed_count, 0);

    // Reload checkpoint in a fresh JobManager (simulates daemon restart!)
    let jm2 = JobManager::open(temp.path(), None).unwrap();
    let reloaded = jm2.get_job("job-ckpt").expect("checkpoint must persist");
    assert_eq!(
        reloaded.papers[&papers[0].key()].state,
        PaperLifecycleState::Ready
    );
    // In-flight RacingLanes paper 4 was reset cleanly to Queued on restart
    assert_eq!(
        reloaded.papers[&papers[3].key()].state,
        PaperLifecycleState::Queued
    );
    let resume_list = jm2.pending_papers_for_resume("job-ckpt");
    assert!(!resume_list.iter().any(|p| p.key() == papers[0].key()));
    assert!(resume_list.iter().any(|p| p.key() == papers[3].key()));

    let cancelled = jm2
        .control_job("job-ckpt", JobControlCommand::Cancel)
        .unwrap();
    assert_eq!(cancelled.state, JobState::Cancelled);
}

#[test]
fn thousand_paper_incremental_checkpoints_survive_restart() {
    let temp = TempDir::new().unwrap();
    let jm = JobManager::open(temp.path(), None).unwrap();
    let papers: Vec<PaperRef> = (0..1000)
        .map(|i| PaperRef::parse_input(&format!("10.5555/soak.{i:04}")).unwrap())
        .collect();
    jm.create_job(
        Some("job-soak".into()),
        Some("1000 paper soak".into()),
        papers.clone(),
        None,
    )
    .unwrap();
    for paper in &papers {
        jm.transition_paper(
            "job-soak",
            &paper.key(),
            PaperLifecycleState::RacingLanes,
            Some(LaneMask::OPENALEX),
            None,
            None,
            None,
        )
        .unwrap();
        jm.transition_paper(
            "job-soak",
            &paper.key(),
            PaperLifecycleState::Ready,
            Some(LaneMask::OPENALEX),
            Some("ok".into()),
            None,
            None,
        )
        .unwrap();
    }
    let reloaded = JobManager::open(temp.path(), None).unwrap();
    let job = reloaded.get_job("job-soak").expect("soak job reloads");
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.papers.len(), 1000);
    assert!(job
        .papers
        .values()
        .all(|p| p.state == PaperLifecycleState::Ready));
    assert!(reloaded.pending_papers_for_resume("job-soak").is_empty());
}

/// Collapses 4 same-publisher Elsevier DOIs into ONE grouped unlock card, then unlocks
/// paper 1 once -> cascades remaining 3 with 0 additional browser launches!
#[tokio::test]
async fn publisher_grouped_unlock_collapses_four_dois_and_cascades_zero_extra_browsers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let oa_task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = br#"{"results":[],"records":[],"best_oa_location":null,"oa_locations":[],"list":{"entry":[]},"has_content":{"pdf":false},"locations":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(body).await;
                let _ = s.shutdown().await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let base = format!("http://{addr}");
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    cfg.openalex_api_base = base.clone();
    cfg.unpaywall_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.unpaywall_email = Some("test@example.org".into());
    cfg.host_min_interval = Duration::ZERO;
    cfg.browser_enabled = true;
    cfg.browser_headless = false;
    cfg.manual_unlock_enabled = false;
    cfg.manual_unlock_timeout = Duration::from_secs(5);
    cfg.publisher_direct_enabled = false;

    let dois = [
        "10.1016/j.group.001",
        "10.1016/j.group.002",
        "10.1016/j.group.003",
        "10.1016/j.group.004",
    ];
    let doc1 = BrowserDocument {
        bytes: build_pdf("Group Unlock Paper", "10.1016/j.group.001"),
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SG1".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SG1/pdfft".into()),
        title: Some("Group Unlock Paper".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "group-cookie-valid",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };

    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(20),
        document: doc1,
    }));
    for (i, d) in dois.iter().enumerate() {
        backend.set_resolve(
            d,
            BrowserResolution {
                status: BrowserStatus::NeedsLogin,
                final_url: Some(format!(
                    "https://www.sciencedirect.com/science/article/pii/SG{}",
                    i + 1
                )),
                pdf_url: None,
                title: Some("Sign in".into()),
                message: Some("Elsevier SSO required".into()),
                html_available: false,
            },
        );
    }

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).unwrap();
    let papers: Vec<PaperRef> = dois
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let mut p = PaperRef::parse_input(d).unwrap();
            p.title = Some(format!("Group Unlock Paper {}", i + 1));
            p
        })
        .collect();

    let (summary, results) = fetcher
        .fetch_batch_job(
            Some("job-grouped".into()),
            Some("Elsevier Grouped Batch".into()),
            papers.clone(),
            FetchOptions {
                interactive_manual: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(summary.total, 4);
    assert!(results
        .iter()
        .all(|r| r.status == OutcomeStatus::NeedsLogin));
    assert_eq!(
        backend.manual_calls.load(Ordering::SeqCst),
        0,
        "non-interactive batch must not auto-pop browser"
    );

    // RuntimeSnapshot must collapse all 4 DOIs under the single grouped manual_waiting_dois list!
    let snap = fetcher.events().snapshot();
    assert_eq!(
        snap.pending_manual_actions.len(),
        1,
        "4 same-scope DOIs must collapse into ONE PendingManualAction card: {:?}",
        snap.pending_manual_actions
    );
    let action_id = snap.pending_manual_actions.keys().next().unwrap().clone();
    let waiting = snap
        .manual_waiting_dois
        .get(&action_id)
        .expect("manual_waiting_dois populated");
    assert_eq!(
        waiting.len(),
        4,
        "all 4 waiting DOIs must be listed: {waiting:?}"
    );

    // Now configure backend so subsequent fetches on the unlocked session return CandidateFound + PDFs
    let doc_cascade = BrowserDocument {
        bytes: build_pdf("Group Unlock Paper", "10.1016/j.group.001"),
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SG2".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SG2/pdfft".into()),
        title: Some("Group Unlock Paper".into()),
        cookies: vec![],
    };
    backend.set_fetch_document(doc_cascade);
    for (i, d) in dois.iter().enumerate() {
        backend.set_resolve(
            d,
            BrowserResolution {
                status: BrowserStatus::CandidateFound,
                final_url: Some(format!(
                    "https://www.sciencedirect.com/science/article/pii/SG{}",
                    i + 1
                )),
                pdf_url: Some(format!(
                    "https://www.sciencedirect.com/science/article/pii/SG{}/pdfft",
                    i + 1
                )),
                title: Some("Group Unlock Paper".into()),
                message: None,
                html_available: false,
            },
        );
    }

    let launches_before = backend.launches.load(Ordering::SeqCst);
    let unlock_val = fetcher.confirm_manual_action(&action_id).await.unwrap();
    assert_eq!(unlock_val["ok"], true, "unlock_val={unlock_val}");
    assert_eq!(
        unlock_val["cascaded_count"], 3,
        "remaining 3 DOIs must cascade automatically"
    );
    let unlocked: paperforge_fetch::PaperResult =
        serde_json::from_value(unlock_val["result"].clone()).unwrap();
    assert_eq!(unlocked.status, OutcomeStatus::FetchedBrowser);

    let cascaded: Vec<paperforge_fetch::PaperResult> =
        serde_json::from_value(unlock_val["cascaded_results"].clone()).unwrap();
    assert_eq!(cascaded.len(), 3);
    for c in &cascaded {
        assert_eq!(
            c.status,
            OutcomeStatus::FetchedBrowser,
            "cascaded paper failed: {c:?}"
        );
        assert_eq!(c.telemetry.manual_interventions, 0);
        assert_eq!(c.telemetry.browser_opens, 0);
    }

    // At most 1 visible browser launch for the entire 4-paper unlock + cascade!
    let launches_after = backend.launches.load(Ordering::SeqCst);
    assert!(
        launches_after.saturating_sub(launches_before) <= 1,
        "grouped unlock + cascade must open at most 1 browser (before={launches_before}, after={launches_after})"
    );
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);

    fetcher.shutdown().await;
    oa_task.abort();
}

#[tokio::test]
async fn mcp_jsonrpc_server_covers_all_core_tools() {
    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
    let fetcher = Arc::new(Fetcher::with_browser_backend(cfg.clone(), backend).unwrap());
    let ctx = McpContext::new(cfg, fetcher.clone()).unwrap();

    // 1. initialize
    let init = handle_mcp_request(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
        &ctx,
    )
    .await
    .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

    // 2. notification returns None
    let notif = handle_mcp_request(
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        &ctx,
    )
    .await;
    assert!(notif.is_none());

    // 3. tools/list
    let list = handle_mcp_request(
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        &ctx,
    )
    .await
    .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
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

    // 4. parse_references -> export_citations -> schools -> doctor -> session_status
    let parsed = handle_mcp_request(
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "parse_references", "arguments": { "text": "10.1007/s11914-017-0384-x\nPMID: 123456" } }
        }),
        &ctx,
    )
    .await
    .unwrap();
    assert_ne!(parsed["result"]["isError"], true);
    let parsed_payload: Value =
        serde_json::from_str(parsed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed_payload["items"].as_array().unwrap().len(), 2);

    let schools = handle_mcp_request(
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "schools", "arguments": {"query": "zju"}}}),
        &ctx,
    )
    .await
    .unwrap();
    let schools_txt = schools["result"]["content"][0]["text"].as_str().unwrap();
    assert!(schools_txt.contains("zju"));

    let doctor = handle_mcp_request(
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "doctor", "arguments": {}}}),
        &ctx,
    )
    .await
    .unwrap();
    let doc_txt = doctor["result"]["content"][0]["text"].as_str().unwrap();
    assert!(doc_txt.contains("session_vault"));

    fetcher.shutdown().await;
}
