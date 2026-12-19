#![allow(clippy::field_reassign_with_default)]

use paperforge_fetch::config::Config;
use paperforge_fetch::daemon::{bind_daemon, serve_listener, DaemonConnection, DaemonRequest};
use paperforge_fetch::domain::PaperRef;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[tokio::test]
async fn persistent_connection_handles_multiple_requests() {
    let temp = TempDir::new().unwrap();
    let mut config = Config::default();
    config.data_dir = temp.path().join("data");
    config.output_dir = temp.path().join("out");
    let (listener, addr) = bind_daemon("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(serve_listener(config, listener));

    let mut client = DaemonConnection::connect(&addr.to_string()).await.unwrap();
    for id in [1, 2] {
        let response = client
            .send(&DaemonRequest::Ping { id: json!(id) })
            .await
            .unwrap();
        assert_eq!(response.id, json!(id));
        assert!(response.ok);
        assert_eq!(response.result, Some(json!("pong")));
    }
    server.abort();
}

#[tokio::test]
async fn reload_auth_updates_daemon_state_without_restart() {
    let temp = TempDir::new().unwrap();
    let mut config = Config::default();
    config.data_dir = temp.path().join("data");
    config.output_dir = temp.path().join("out");
    config.institution_enabled = true;
    let cookie_path = temp.path().join("webvpn.json");
    config.webvpn_ticket_file = Some(cookie_path.clone());
    let (listener, addr) = bind_daemon("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(serve_listener(config, listener));
    let mut client = DaemonConnection::connect(&addr.to_string()).await.unwrap();

    let initial = client
        .send(&DaemonRequest::ReloadAuth {
            id: json!("reload-0"),
        })
        .await
        .unwrap();
    assert!(initial.ok);
    assert_eq!(initial.result, Some(json!(false)));

    paperforge_fetch::institution::save_cookie_file(
        &cookie_path,
        &[paperforge_fetch::institution::SavedCookie::simple(
            "wengine_vpn_ticketwebvpn_zju_edu_cn",
            "daemon-reloaded-ticket",
            None,
            Some("/".into()),
        )],
    )
    .unwrap();

    let reloaded = client
        .send(&DaemonRequest::ReloadAuth {
            id: json!("reload-1"),
        })
        .await
        .unwrap();
    assert!(reloaded.ok, "{reloaded:?}");
    assert_eq!(reloaded.result, Some(json!(true)));

    let state = client
        .send(&DaemonRequest::State {
            id: json!("state-1"),
        })
        .await
        .unwrap();
    assert!(state.ok);
    let snapshot = state.result.unwrap();
    assert_eq!(snapshot["webvpn"]["ticket_present"], true);
    assert_eq!(snapshot["webvpn"]["state"], "reloaded");
    server.abort();
}

#[tokio::test]
async fn state_snapshot_and_subscription_receive_events() {
    let temp = TempDir::new().unwrap();
    let mut config = Config::default();
    config.data_dir = temp.path().join("data");
    config.output_dir = temp.path().join("out");
    let (listener, addr) = bind_daemon("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(serve_listener(config, listener));

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write
        .write_all(b"{\"method\":\"subscribe\",\"id\":\"sub-1\"}\n")
        .await
        .unwrap();
    write.flush().await.unwrap();
    let ack_line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ack: serde_json::Value = serde_json::from_str(&ack_line).unwrap();
    assert_eq!(ack["ok"], true);
    assert!(ack["result"]["snapshot"]["daemon"].is_object());

    let mut client = DaemonConnection::connect(&addr.to_string()).await.unwrap();
    let response = client
        .send(&DaemonRequest::Fetch {
            id: json!(2),
            papers: vec![PaperRef::default()],
            job_id: Some("event-test".into()),
            interactive: false,
        })
        .await
        .unwrap();
    assert!(response.ok);

    let mut saw_paper_event = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten();
        let Some(line) = line else {
            break;
        };
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        if event["event"]["type"] == "paper_status" {
            saw_paper_event = true;
            break;
        }
    }
    assert!(
        saw_paper_event,
        "expected paper_status event on subscription"
    );

    let state = client
        .send(&DaemonRequest::State { id: json!(3) })
        .await
        .unwrap();
    assert!(state.ok);
    let snapshot = state.result.unwrap();
    assert!(snapshot["seq"].as_u64().unwrap_or(0) >= 1);
    assert!(snapshot["papers"]["unknown"].is_object());
    assert!(snapshot["daemon"]["listen"].is_string());
    server.abort();
}

fn build_daemon_test_pdf(title: &str, doi: &str) -> Vec<u8> {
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
                    [(b"Font".to_vec(), Object::Dictionary(fonts.clone()))]
                        .into_iter()
                        .collect::<Dictionary>(),
                ),
            ),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    let safe_title = title.replace('(', "[").replace(')', "]");
    doc.add_page_contents(
        page,
        format!("BT /F1 12 Tf 72 720 Td ({safe_title} {doi} Verified study content) Tj ET")
            .into_bytes(),
    )
    .expect("add page contents");
    let page2 = doc.add_object(Object::Dictionary(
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
    doc.add_page_contents(
        page2,
        b"BT /F1 12 Tf 72 720 Td (Introduction We report the methods and results of the verified study in detail across the full article body.) Tj ET"
            .to_vec(),
    )
    .expect("add page 2 contents");
    let pages = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
            (b"Count".to_vec(), 2.into()),
            (
                b"Kids".to_vec(),
                Object::Array(vec![Object::Reference(page), Object::Reference(page2)]),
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
    doc.save_to(&mut out).expect("save pdf");
    out
}

/// Criterion (e): Daemon events, RuntimeSnapshot, embedded HTTP/SSE `/events`,
/// `TriggerManualUnlock` / `ConfirmManualAction`, `SessionStatus`, `CacheTier::WarmCache`
/// vs `WarmDaemon`, and clean `Shutdown` leaving 0 active browser sessions.
#[tokio::test]
async fn daemon_http_sse_manual_unlock_telemetry_warm_cache_and_shutdown() {
    use paperforge_fetch::browser::{BrowserDocument, BrowserResolution, BrowserStatus};
    use paperforge_fetch::browser_manager::{MockBrowserBackend, MockManualBehavior};
    use paperforge_fetch::daemon::{serve_with_fetcher, DaemonOptions};
    use paperforge_fetch::domain::{CacheTier, Format, OutcomeStatus, PaperResult};
    use paperforge_fetch::router::Fetcher;
    use paperforge_fetch::session_vault::SavedCookie;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    // Tiny offline OA mock server returning empty OA results so requests route to mock browser
    let mock_oa = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_oa_addr = mock_oa.local_addr().unwrap();
    let oa_task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = mock_oa.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                let body = br#"{"records":[],"best_oa_location":null,"oa_locations":[],"list":{"entry":[]},"has_content":{"pdf":false},"locations":[]}"#;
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
    let base = format!("http://{mock_oa_addr}");
    let mut config = Config::default();
    config.data_dir = temp.path().join("data");
    config.output_dir = temp.path().join("out");
    config.openalex_api_base = base.clone();
    config.unpaywall_base = base.clone();
    config.europepmc_base = base.clone();
    config.ncbi_pmc_base = format!("{base}/idconv");
    config.ncbi_eutils_base = format!("{base}/eutils");
    config.unpaywall_email = Some("test@example.org".into());
    config.host_min_interval = Duration::ZERO;
    config.browser_enabled = true;
    config.browser_headless = false;
    config.publisher_direct_enabled = false;
    // Deferred HUD mode: non-interactive Fetch registers PendingManualAction
    // rather than auto-popping a browser; HUD /api/manual/start triggers it once.
    config.manual_unlock_enabled = false;
    config.manual_unlock_timeout = Duration::from_secs(5);

    let doi = "10.1016/j.sse.001";
    let pdf = build_daemon_test_pdf("HUD SSE Verified Paper", doi);
    let doc = BrowserDocument {
        bytes: pdf,
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SSE1".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SSE1/pdfft".into()),
        title: Some("HUD SSE Verified Paper".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "sse-session-cookie",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(25),
        document: doc,
    }));
    backend.set_resolve(
        doi,
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/SSE1".into()),
            pdf_url: None,
            title: Some("Sign in".into()),
            message: Some("Elsevier SSO required".into()),
            html_available: false,
        },
    );

    let fetcher = Fetcher::with_browser_backend(config, backend.clone()).unwrap();
    let (listener, daemon_addr) = bind_daemon("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(serve_with_fetcher(
        fetcher,
        listener,
        DaemonOptions {
            ui_listen: Some("127.0.0.1:0".into()),
            open_hud: false,
        },
    ));

    let mut client = DaemonConnection::connect(&daemon_addr.to_string())
        .await
        .unwrap();

    // Wait briefly for daemon_ui_ready to populate ui_url in RuntimeSnapshot
    let mut ui_url = None;
    for _ in 0..20 {
        let state = client
            .send(&DaemonRequest::State { id: json!("st-ui") })
            .await
            .unwrap();
        if let Some(url) = state
            .result
            .as_ref()
            .and_then(|r| r["daemon"]["ui_url"].as_str())
        {
            ui_url = Some(url.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let ui_url = ui_url.expect("daemon should publish ui_url in RuntimeSnapshot");
    let parsed_ui = url::Url::parse(&ui_url).unwrap();
    let ui_host = format!(
        "{}:{}",
        parsed_ui.host_str().unwrap(),
        parsed_ui.port().unwrap()
    );

    // Connect an SSE subscriber to GET /events (zero polling!)
    let sse_stream = TcpStream::connect(&ui_host).await.unwrap();
    let (sse_read, mut sse_write) = sse_stream.into_split();
    sse_write
        .write_all(
            format!("GET /events HTTP/1.1\r\nHost: {ui_host}\r\nAccept: text/event-stream\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    sse_write.flush().await.unwrap();
    let mut sse_lines = BufReader::new(sse_read).lines();

    // Drain HTTP status + headers and verify initial `event: snapshot` frame arrives immediately
    let mut saw_initial_snapshot = false;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < init_deadline {
        let line = tokio::time::timeout(Duration::from_secs(2), sse_lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if line == "event: snapshot" {
            saw_initial_snapshot = true;
            break;
        }
    }
    assert!(
        saw_initial_snapshot,
        "SSE /events must push initial snapshot"
    );

    // Step 1: Non-interactive daemon Fetch -> registers PendingManualAction, pushes manual_required over SSE
    let mut paper = PaperRef::parse_input(doi).unwrap();
    paper.title = Some("HUD SSE Verified Paper".into());
    let fetch1 = client
        .send(&DaemonRequest::Fetch {
            id: json!("f1"),
            papers: vec![paper.clone()],
            job_id: Some("job-sse-1".into()),
            interactive: false,
        })
        .await
        .unwrap();
    assert!(fetch1.ok);
    let results1: Vec<PaperResult> = serde_json::from_value(fetch1.result.unwrap()).unwrap();
    assert_eq!(results1.len(), 1);
    assert_eq!(
        results1[0].status,
        OutcomeStatus::NeedsLogin,
        "result: {:?}",
        results1[0]
    );
    let action_id = results1[0]
        .manual_action
        .as_ref()
        .expect("pending manual action")
        .action_id
        .clone();

    // Step 2: Confirm via HTTP POST /api/manual/start (exact same endpoint the Floating HUD button calls!)
    let http = reqwest::Client::new();
    let post_resp = http
        .post(format!("http://{ui_host}/api/manual/start"))
        .header("Origin", format!("http://{ui_host}"))
        .json(&json!({ "action_id": action_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 200);
    let unlock_json: serde_json::Value = post_resp.json().await.unwrap();
    let unlocked: PaperResult = serde_json::from_value(unlock_json).unwrap();
    assert_eq!(unlocked.status, OutcomeStatus::FetchedBrowser);
    assert!(unlocked.artifact.as_ref().is_some_and(|a| a.path.is_file()));
    assert_eq!(unlocked.telemetry.manual_interventions, 1);

    // Step 3: Read SSE stream -> must have received `manual_required` and `manual_resolved` without polling!
    let mut saw_manual_required = false;
    let mut saw_manual_resolved = false;
    let sse_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < sse_deadline
        && !(saw_manual_required && saw_manual_resolved)
    {
        match tokio::time::timeout(Duration::from_millis(500), sse_lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(payload) = line.strip_prefix("data: ") {
                    if payload.contains("\"type\":\"manual_required\"") {
                        saw_manual_required = true;
                    }
                    if payload.contains("\"type\":\"manual_resolved\"") {
                        saw_manual_resolved = true;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(saw_manual_required, "SSE must stream manual_required");
    assert!(saw_manual_resolved, "SSE must stream manual_resolved");

    // Step 4: Re-fetch same paper via daemon -> first fetch hits LocalReuse, second hits WarmCache (0 browsers, 0 manual)
    let fetch2 = client
        .send(&DaemonRequest::Fetch {
            id: json!("f2"),
            papers: vec![paper.clone()],
            job_id: Some("job-sse-2".into()),
            interactive: false,
        })
        .await
        .unwrap();
    assert!(fetch2.ok);
    let results2: Vec<PaperResult> = serde_json::from_value(fetch2.result.unwrap()).unwrap();
    assert_eq!(results2[0].status, OutcomeStatus::FoundLocal);
    assert_eq!(results2[0].telemetry.cache_tier, CacheTier::LocalReuse);
    assert_eq!(results2[0].telemetry.browser_opens, 0);

    let fetch3 = client
        .send(&DaemonRequest::Fetch {
            id: json!("f3"),
            papers: vec![paper],
            job_id: Some("job-sse-3".into()),
            interactive: false,
        })
        .await
        .unwrap();
    assert!(fetch3.ok);
    let results3: Vec<PaperResult> = serde_json::from_value(fetch3.result.unwrap()).unwrap();
    assert_eq!(results3[0].telemetry.cache_tier, CacheTier::WarmCache);
    assert_eq!(results3[0].telemetry.browser_opens, 0);
    assert_eq!(results3[0].telemetry.manual_interventions, 0);

    // Step 5: SessionStatus & GET /api/sessions expose secret-free health
    let sess = client
        .send(&DaemonRequest::SessionStatus {
            id: json!("sess-1"),
        })
        .await
        .unwrap();
    assert!(sess.ok);
    let sess_str = serde_json::to_string(&sess.result).unwrap();
    assert!(
        !sess_str.contains("sse-session-cookie"),
        "SessionStatus must never leak cookie values"
    );
    assert!(sess_str.contains("sciencedirect.com"));

    // Step 6: Graceful Shutdown stops daemon + UI server + browser sessions cleanly
    let shut = client
        .send(&DaemonRequest::Shutdown {
            id: json!("shut-1"),
        })
        .await
        .unwrap();
    assert!(shut.ok);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("daemon should exit cleanly on Shutdown")
        .unwrap()
        .unwrap();
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        0,
        "Shutdown must leave 0 active browser sessions"
    );
    oa_task.abort();
}

/// MegaSwarm v2 HUD HTTP & Daemon SSE integration test:
/// verifies `/api/search`, `/api/parse-input`, `/api/jobs/control`, `/api/export/citations`,
/// `/api/export/paperforge`, and live SSE `job_updated` / `paper_lifecycle` / `manual_group_updated`
/// without any frontend polling.
#[tokio::test]
async fn daemon_v2_hud_endpoints_search_parse_jobs_export_and_sse_streaming() {
    use paperforge_fetch::browser::{BrowserDocument, BrowserResolution, BrowserStatus};
    use paperforge_fetch::browser_manager::{MockBrowserBackend, MockManualBehavior};
    use paperforge_fetch::daemon::{serve_with_fetcher, DaemonOptions};
    use paperforge_fetch::domain::{Format, PaperResult};
    use paperforge_fetch::router::Fetcher;
    use paperforge_fetch::session_vault::SavedCookie;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    // Local mock server serving empty OA hits + JATS XML for one paper so FormatAdapted also fires!
    let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock.local_addr().unwrap();
    let mock_task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = mock.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = tokio::io::AsyncReadExt::read(&mut s, &mut buf)
                    .await
                    .unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path = target.split('?').next().unwrap_or("/");
                let base = format!("http://{mock_addr}");
                let (ctype, body): (&str, Vec<u8>) = if path == "/works" {
                    let j = serde_json::json!({
                        "meta": { "count": 1 },
                        "results": [{
                            "doi": "https://doi.org/10.1000/v2.xml",
                            "display_name": "Daemon v2 Search Paper",
                            "publication_year": 2024,
                            "cited_by_count": 12,
                            "open_access": { "is_oa": true, "oa_url": format!("{base}/v2.xml") },
                            "best_oa_location": { "url_for_pdf": format!("{base}/v2.xml") },
                            "oa_locations": []
                        }]
                    });
                    ("application/json", j.to_string().into_bytes())
                } else if path == "/idconv"
                    && target.to_ascii_lowercase().contains("10.1000%2fv2.xml")
                {
                    (
                        "application/json",
                        br#"{"records":[{"pmcid":"PMC888001"}]}"#.to_vec(),
                    )
                } else if path == "/eutils/efetch.fcgi" {
                    (
                        "application/xml",
                        br#"<?xml version="1.0"?><article><front><article-meta><article-id pub-id-type="doi">10.1000/v2.xml</article-id><title-group><article-title>Daemon v2 Search Paper</article-title></title-group></article-meta></front><body><sec><title>Results</title><p>Verified JATS body for 10.1000/v2.xml in daemon v2 SSE test. This report describes the methods, results, and discussion of the verified daemon integration workflow in sufficient detail for full-text indexing.</p></sec></body></article>"#.to_vec(),
                    )
                } else {
                    (
                        "application/json",
                        br#"{"records":[],"best_oa_location":null,"oa_locations":[],"list":{"entry":[]},"has_content":{"pdf":false},"locations":[]}"#.to_vec(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(&body).await;
                let _ = s.shutdown().await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let base = format!("http://{mock_addr}");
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
    cfg.ensure_pdf = true;
    cfg.publisher_direct_enabled = false;

    let doc = BrowserDocument {
        bytes: build_daemon_test_pdf("Grouped SSE Paper", "10.1016/j.hud.v2"),
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SV2".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SV2/pdfft".into()),
        title: Some("Grouped SSE Paper".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "hud-v2-cookie",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(15),
        document: doc,
    }));
    backend.set_resolve(
        "10.1016/j.hud.v2",
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/SV2".into()),
            pdf_url: None,
            title: Some("Sign in".into()),
            message: Some("Elsevier SSO required".into()),
            html_available: false,
        },
    );

    let fetcher = Fetcher::with_browser_backend(cfg, backend).unwrap();
    let (listener, daemon_addr) = bind_daemon("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(serve_with_fetcher(
        fetcher,
        listener,
        DaemonOptions {
            ui_listen: Some("127.0.0.1:0".into()),
            open_hud: false,
        },
    ));

    let mut client = DaemonConnection::connect(&daemon_addr.to_string())
        .await
        .unwrap();
    let mut ui_url = None;
    for _ in 0..20 {
        let state = client
            .send(&DaemonRequest::State { id: json!("st-v2") })
            .await
            .unwrap();
        if let Some(u) = state
            .result
            .as_ref()
            .and_then(|r| r["daemon"]["ui_url"].as_str())
        {
            ui_url = Some(u.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let parsed_ui = url::Url::parse(&ui_url.expect("ui_url")).unwrap();
    let ui_host = format!(
        "{}:{}",
        parsed_ui.host_str().unwrap(),
        parsed_ui.port().unwrap()
    );
    let ui_origin = format!("http://{ui_host}");

    // Subscribe to SSE /events
    let sse_stream = TcpStream::connect(&ui_host).await.unwrap();
    let (sse_read, mut sse_write) = sse_stream.into_split();
    sse_write
        .write_all(
            format!("GET /events HTTP/1.1\r\nHost: {ui_host}\r\nAccept: text/event-stream\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    sse_write.flush().await.unwrap();
    let mut sse_lines = BufReader::new(sse_read).lines();

    let http = reqwest::Client::new();

    // 1. POST /api/search
    let search_resp = http
        .post(format!("{ui_origin}/api/search"))
        .header("Origin", &ui_origin)
        .json(&json!({ "query": "daemon v2", "sources": ["openalex"], "limit": 5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(search_resp.status(), 200);
    let search_json: serde_json::Value = search_resp.json().await.unwrap();
    assert_eq!(search_json["hits"][0]["doi"], "10.1000/v2.xml");

    // 2. POST /api/parse-input (BibTeX + prediction field)
    let parse_resp = http
        .post(format!("{ui_origin}/api/parse-input"))
        .header("Origin", &ui_origin)
        .json(&json!({ "text": "10.1000/v2.xml\n10.1016/j.hud.v2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(parse_resp.status(), 200);
    let parse_json: serde_json::Value = parse_resp.json().await.unwrap();
    assert_eq!(parse_json["items"].as_array().unwrap().len(), 2);
    assert!(parse_json["items"][0]["prediction"].is_string());

    // 3. BatchFetch via daemon (1 JATS XML paper + 1 NeedsLogin paper)
    let mut p_xml = PaperRef::parse_input("10.1000/v2.xml").unwrap();
    p_xml.title = Some("Daemon v2 Search Paper".into());
    let p_login = PaperRef::parse_input("10.1016/j.hud.v2").unwrap();
    let batch_resp = client
        .send(&DaemonRequest::BatchFetch {
            id: json!("bf-1"),
            papers: vec![p_xml, p_login],
            job_id: Some("job-hud-v2".into()),
            name: Some("HUD v2 Batch".into()),
            interactive: false,
        })
        .await
        .unwrap();
    assert!(batch_resp.ok, "{batch_resp:?}");
    let batch_val = batch_resp.result.unwrap();
    let batch_results: Vec<PaperResult> =
        serde_json::from_value(batch_val["results"].clone()).unwrap();
    assert_eq!(batch_results.len(), 2);
    assert!(batch_results
        .iter()
        .any(|r| r.format_info.as_ref().is_some_and(|fi| fi.paperforge_ready)));

    // 4. POST /api/jobs/control (pause then cancel)
    let ctrl_resp = http
        .post(format!("{ui_origin}/api/jobs/control"))
        .header("Origin", &ui_origin)
        .json(&json!({ "job_id": "job-hud-v2", "command": "pause" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ctrl_resp.status(), 200);

    // 5. POST /api/export/citations
    let cite_resp = http
        .post(format!("{ui_origin}/api/export/citations"))
        .header("Origin", &ui_origin)
        .json(&json!({ "format": "bib", "dois": ["10.1000/v2.xml"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(cite_resp.status(), 200);
    let cite_json: serde_json::Value = cite_resp.json().await.unwrap();
    assert!(cite_json["content"]
        .as_str()
        .unwrap()
        .contains("10.1000/v2.xml"));

    // 6. POST /api/export/paperforge
    let pf_resp = http
        .post(format!("{ui_origin}/api/export/paperforge"))
        .header("Origin", &ui_origin)
        .json(&json!({ "dois": ["10.1000/v2.xml"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(pf_resp.status(), 200);
    let pf_json: serde_json::Value = pf_resp.json().await.unwrap();
    assert_eq!(pf_json["count"], 1);
    assert!(std::path::Path::new(pf_json["manifest_path"].as_str().unwrap()).is_file());

    // 6b. POST /api/render-pdf (live Journal PDF preview bytes from JATS XML DOI)
    let rpdf_resp = http
        .post(format!("{ui_origin}/api/render-pdf"))
        .header("Origin", &ui_origin)
        .json(&json!({ "doi": "10.1000/v2.xml" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rpdf_resp.status(), 200);
    let rpdf_json: serde_json::Value = rpdf_resp.json().await.unwrap();
    let b64 = rpdf_json["pdf_base64"].as_str().expect("pdf_base64");
    assert!(!b64.is_empty());
    use base64::Engine as _;
    let pdf_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    // 7. Verify SSE pushed job_updated, paper_lifecycle, format_adapted, and manual_group_updated!
    let mut saw_job = false;
    let mut saw_lifecycle = false;
    let mut saw_format = false;
    let mut saw_group = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline
        && !(saw_job && saw_lifecycle && saw_format && saw_group)
    {
        match tokio::time::timeout(Duration::from_millis(400), sse_lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(payload) = line.strip_prefix("data: ") {
                    if payload.contains("\"type\":\"job_updated\"") {
                        saw_job = true;
                    }
                    if payload.contains("\"type\":\"paper_lifecycle\"") {
                        saw_lifecycle = true;
                    }
                    if payload.contains("\"type\":\"format_adapted\"") {
                        saw_format = true;
                    }
                    if payload.contains("\"type\":\"manual_group_updated\"") {
                        saw_group = true;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(saw_job, "expected SSE job_updated");
    assert!(saw_lifecycle, "expected SSE paper_lifecycle");
    assert!(saw_format, "expected SSE format_adapted");
    assert!(saw_group, "expected SSE manual_group_updated");

    let shut = client
        .send(&DaemonRequest::Shutdown {
            id: json!("shut-v2"),
        })
        .await
        .unwrap();
    assert!(shut.ok);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    mock_task.abort();
}
