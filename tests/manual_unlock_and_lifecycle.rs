#![allow(clippy::field_reassign_with_default)]

use paperforge_fetch::browser::{
    is_process_alive, kill_process_tree, BrowserDocument, BrowserResolution, BrowserStatus,
    ManualUnlockKind,
};
use paperforge_fetch::browser_manager::{
    BrowserManager, ManualUnlockOutcome, ManualUnlockTask, MockBrowserBackend, MockManualBehavior,
};
use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{
    CacheTier, FetchOptions, Format, ManualUnlockRequest, OutcomeStatus, PaperRef,
};
use paperforge_fetch::error::FetchError;
use paperforge_fetch::events::{EventBus, RuntimeEvent};
use paperforge_fetch::router::Fetcher;
use paperforge_fetch::session_vault::{SavedCookie, SessionVault};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn build_valid_pdf(title: &str, doi: &str) -> Vec<u8> {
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
    let safe_title = title.replace('(', "[").replace(')', "]");
    let body = format!(
        "{safe_title} {doi} Background methods results conclusion clinical outcomes verified study text"
    );
    doc.add_page_contents(
        page,
        format!("BT /F1 12 Tf 72 720 Td ({body}) Tj ET").into_bytes(),
    )
    .expect("add page contents");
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
    doc.save_to(&mut out).expect("save pdf");
    out
}

/// Local mock HTTP server that returns empty OA responses and optionally serves
/// an Elsevier TDM `X-ELS-Status` response (not-entitled) so tests never touch
/// the real internet.
struct OfflineMockApi {
    addr: std::net::SocketAddr,
    _task: tokio::task::JoinHandle<()>,
}

impl OfflineMockApi {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut raw = Vec::new();
                    loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() > 16_384 {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = target.split('?').next().unwrap_or("/");

                    let (status, extra_headers, ctype, body): (&str, &str, &str, Vec<u8>) = if path
                        .starts_with("/elsevier-not-entitled/")
                    {
                        (
                            "200 OK",
                            "X-ELS-Status: RESOURCE_NOT_FOUND - LIMITED_TO_FIRST_PAGE\r\n",
                            "application/pdf",
                            b"%PDF-1.4\nfirst page only".to_vec(),
                        )
                    } else if path.starts_with("/works/") {
                        (
                                "200 OK",
                                "",
                                "application/json",
                                br#"{"has_content":{"pdf":false},"best_oa_location":null,"locations":[]}"#.to_vec(),
                            )
                    } else if path == "/idconv" {
                        (
                            "200 OK",
                            "",
                            "application/json",
                            br#"{"records":[]}"#.to_vec(),
                        )
                    } else if path == "/search" {
                        (
                            "200 OK",
                            "",
                            "application/json",
                            br#"{"list":{"entry":[]}}"#.to_vec(),
                        )
                    } else if path.starts_with("/v2/") {
                        (
                            "200 OK",
                            "",
                            "application/json",
                            br#"{"best_oa_location":null,"oa_locations":[]}"#.to_vec(),
                        )
                    } else {
                        ("404 Not Found", "", "text/plain", b"not found".to_vec())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { addr, _task: task }
    }

    fn base_config(&self, temp: &TempDir) -> Config {
        let base = format!("http://{}", self.addr);
        let mut cfg = Config::default();
        cfg.output_dir = temp.path().join("out");
        cfg.data_dir = temp.path().join("data");
        cfg.openalex_api_key = None;
        cfg.unpaywall_email = Some("test@example.org".into());
        cfg.openalex_api_base = base.clone();
        cfg.unpaywall_base = base.clone();
        cfg.europepmc_base = base.clone();
        cfg.ncbi_pmc_base = format!("{base}/idconv");
        cfg.ncbi_eutils_base = format!("{base}/eutils");
        cfg.elsevier_base = format!("{base}/elsevier-not-entitled");
        cfg.host_min_interval = Duration::ZERO;
        cfg.route_timeout = Duration::from_secs(3);
        cfg.automated_deadline = Duration::from_secs(6);
        cfg.browser_enabled = true;
        cfg.browser_headless = true;
        cfg.browser_timeout = Duration::from_secs(5);
        cfg.browser_idle_timeout = Duration::from_secs(30);
        cfg.manual_unlock_enabled = true;
        cfg.manual_unlock_timeout = Duration::from_secs(3);
        cfg.institution_enabled = false;
        cfg.publisher_direct_enabled = false;
        cfg
    }
}

/// Criterion (a): One-shot manual unlock succeeds -> downloads & strictly verifies PDF
/// inside the SAME authenticated session -> persists cookies to SessionVault ->
/// 2nd paper on the SAME publisher succeeds with 0 browser opens and 0 manual actions.
#[tokio::test]
async fn one_shot_manual_unlock_verifies_pdf_persists_auth_and_reuses_for_second_paper() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    // Deferred HUD mode: manual_unlock_enabled=false so non-interactive fetches
    // register a PendingManualAction instead of popping a browser uninvited.
    cfg.manual_unlock_enabled = false;
    cfg.browser_headless = false;

    let doi1 = "10.1016/j.manual.001";
    let doi2 = "10.1016/j.manual.002";
    let pdf1 = build_valid_pdf("Rotator Cuff Repair Clinical Outcomes", doi1);
    let pdf2 = build_valid_pdf("Tendon Regeneration Second Paper", doi2);

    let secret_cookie = "sd-secret-session-token-987654";
    let doc1 = BrowserDocument {
        bytes: pdf1,
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/S0001".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/S0001/pdfft".into()),
        title: Some("Rotator Cuff Repair Clinical Outcomes".into()),
        cookies: vec![
            SavedCookie::simple(
                "sd_session",
                secret_cookie,
                Some(".sciencedirect.com".into()),
                Some("/".into()),
            ),
            // Password-like cookie keys must be rejected by SessionVault!
            SavedCookie::simple(
                "user_password",
                "must-never-be-saved",
                Some(".sciencedirect.com".into()),
                Some("/".into()),
            ),
        ],
    };
    let doc2 = BrowserDocument {
        bytes: pdf2,
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/S0002".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/S0002/pdfft".into()),
        title: Some("Tendon Regeneration Second Paper".into()),
        cookies: vec![],
    };

    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(30),
        document: doc1,
    }));
    backend.set_resolve(
        doi1,
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/S0001".into()),
            pdf_url: None,
            title: Some("Sign in".into()),
            message: Some("Elsevier institutional SSO required".into()),
            html_available: false,
        },
    );
    backend.set_resolve(
        doi2,
        BrowserResolution {
            status: BrowserStatus::CandidateFound,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/S0002".into()),
            pdf_url: Some("https://www.sciencedirect.com/science/article/pii/S0002/pdfft".into()),
            title: Some("Tendon Regeneration Second Paper".into()),
            message: None,
            html_available: false,
        },
    );
    backend.set_fetch_document(doc2);

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).expect("fetcher");
    let mut rx = fetcher.events().subscribe();

    // Paper 1: interactive one-shot manual unlock
    let mut p1 = PaperRef::parse_input(doi1).unwrap();
    p1.title = Some("Rotator Cuff Repair Clinical Outcomes".into());
    let opts = FetchOptions {
        interactive_manual: true,
        cache_tier_hint: CacheTier::ColdNetwork,
        ..Default::default()
    };
    let res1 = fetcher
        .fetch_paper_with_options(p1, "job-1", opts.clone())
        .await;
    assert_eq!(res1.status, OutcomeStatus::FetchedBrowser, "res1={res1:?}");
    let art1 = res1.artifact.as_ref().expect("verified artifact 1");
    assert!(art1.path.is_file());
    assert!(art1.verification.ok);
    assert_eq!(res1.telemetry.manual_interventions, 1);
    assert!(res1.telemetry.browser_opens >= 1);
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);

    // SessionVault persisted publisher cookies (and stripped password-like names) without leaking values
    let vault = fetcher.session_vault();
    assert!(vault.has_valid_publisher_session("sciencedirect.com"));
    let summary_json = serde_json::to_string(&vault.summary()).unwrap();
    assert!(!summary_json.contains(secret_cookie));
    assert!(!summary_json.contains("must-never-be-saved"));

    // Verify manual_required -> manual_started -> manual_resolved events were pushed
    let mut saw_required = false;
    let mut saw_started = false;
    let mut saw_resolved = false;
    while let Ok(env) = rx.try_recv() {
        match env.event {
            RuntimeEvent::ManualRequired { .. } => saw_required = true,
            RuntimeEvent::ManualStarted { .. } => saw_started = true,
            RuntimeEvent::ManualResolved { .. } => saw_resolved = true,
            _ => {}
        }
    }
    assert!(saw_required, "expected manual_required event");
    assert!(saw_started, "expected manual_started event");
    assert!(saw_resolved, "expected manual_resolved event");

    let launches_after_p1 = backend.launches.load(Ordering::SeqCst);

    // Paper 2 on SAME publisher: must succeed with 0 extra browser opens & 0 manual actions!
    let mut p2 = PaperRef::parse_input(doi2).unwrap();
    p2.title = Some("Tendon Regeneration Second Paper".into());
    let res2 = fetcher.fetch_paper_with_options(p2, "job-2", opts).await;
    assert_eq!(res2.status, OutcomeStatus::FetchedBrowser, "res2={res2:?}");
    let art2 = res2.artifact.as_ref().expect("verified artifact 2");
    assert!(art2.path.is_file());
    assert!(art2.verification.ok);
    assert_eq!(
        res2.telemetry.browser_opens, 0,
        "2nd paper must open 0 new browsers"
    );
    assert_eq!(
        res2.telemetry.manual_interventions, 0,
        "2nd paper must need 0 manual actions"
    );
    assert_eq!(
        backend.launches.load(Ordering::SeqCst),
        launches_after_p1,
        "no additional browser launch for 2nd paper"
    );
    assert_eq!(
        backend.manual_calls.load(Ordering::SeqCst),
        1,
        "no additional manual unlock call for 2nd paper"
    );

    fetcher.shutdown().await;
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

/// Deferred HUD mode: non-interactive fetch registers PendingManualAction without
/// popping a visible browser; confirming that action_id unlocks once & saves PDF.
#[tokio::test]
async fn deferred_manual_unlock_registers_pending_action_then_confirms_cleanly() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    // Deferred HUD mode: manual_unlock_enabled=false so non-interactive fetches
    // register a PendingManualAction instead of popping a browser uninvited.
    cfg.manual_unlock_enabled = false;
    cfg.browser_headless = false;

    let doi = "10.1016/j.deferred.001";
    let pdf = build_valid_pdf("Deferred Unlock Clinical Study", doi);
    let doc = BrowserDocument {
        bytes: pdf,
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SDEF1".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SDEF1/pdfft".into()),
        title: Some("Deferred Unlock Clinical Study".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "deferred-cookie-ok",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };

    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(20),
        document: doc,
    }));
    backend.set_resolve(
        doi,
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/SDEF1".into()),
            pdf_url: None,
            title: Some("Login".into()),
            message: Some("SSO needed".into()),
            html_available: false,
        },
    );

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).expect("fetcher");
    let mut paper = PaperRef::parse_input(doi).unwrap();
    paper.title = Some("Deferred Unlock Clinical Study".into());

    // Non-interactive fetch: MUST NOT call interactive_manual_unlock yet
    let first = fetcher
        .fetch_paper_with_options(
            paper,
            "job-def",
            FetchOptions {
                interactive_manual: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(first.status, OutcomeStatus::NeedsLogin, "first={first:?}");
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 0);
    let pending = first
        .manual_action
        .as_ref()
        .expect("should emit solvable PendingManualAction");
    assert!(pending.solvable);
    assert!(fetcher
        .events()
        .snapshot()
        .pending_manual_actions
        .contains_key(&pending.action_id));

    // User clicks "Unlock Once in Browser" -> confirm_manual_action(action_id)
    let confirmed_json = fetcher
        .confirm_manual_action(&pending.action_id)
        .await
        .expect("confirm manual action");
    let confirmed: paperforge_fetch::PaperResult =
        serde_json::from_value(confirmed_json).expect("PaperResult json");
    assert_eq!(confirmed.status, OutcomeStatus::FetchedBrowser);
    assert!(confirmed
        .artifact
        .as_ref()
        .is_some_and(|a| a.path.is_file()));
    assert_eq!(confirmed.telemetry.manual_interventions, 1);
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);
    assert!(
        !fetcher
            .events()
            .snapshot()
            .pending_manual_actions
            .contains_key(&pending.action_id),
        "pending manual action should be cleared after resolution"
    );

    fetcher.shutdown().await;
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
}

/// Criterion (b): User does not complete manual action -> explicit timeout returns
/// MANUAL_TIMEOUT cleanly without hanging and closes interactive browser.
#[tokio::test]
async fn manual_timeout_returns_explicit_status_without_hanging() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    cfg.manual_unlock_timeout = Duration::from_secs(1);

    let doi = "10.1016/j.timeout.001";
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
    backend.set_resolve(
        doi,
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/STOUT".into()),
            pdf_url: None,
            title: Some("Sign in".into()),
            message: Some("SSO needed".into()),
            html_available: false,
        },
    );

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).expect("fetcher");
    let mut rx = fetcher.events().subscribe();
    let paper = PaperRef::parse_input(doi).unwrap();

    let started = Instant::now();
    let res = fetcher
        .fetch_paper_with_options(
            paper,
            "job-timeout",
            FetchOptions {
                interactive_manual: true,
                manual_timeout_secs: Some(1),
                ..Default::default()
            },
        )
        .await;
    let elapsed = started.elapsed();

    assert_eq!(res.status, OutcomeStatus::ManualTimeout, "res={res:?}");
    assert!(res.artifact.is_none());
    assert_eq!(res.next_action.as_deref(), Some("login"));
    assert!(
        elapsed < Duration::from_secs(4),
        "manual timeout must return promptly without hanging (took {elapsed:?})"
    );
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        0,
        "interactive browser should close cleanly after timeout"
    );

    let mut saw_timeout = false;
    while let Ok(env) = rx.try_recv() {
        if matches!(env.event, RuntimeEvent::ManualTimeout { .. }) {
            saw_timeout = true;
        }
    }
    assert!(saw_timeout, "expected manual_timeout event");
    assert!(fetcher.events().snapshot().metrics.manual_timeout_count >= 1);

    fetcher.shutdown().await;
}

/// Criterion (c): NOT_ENTITLED NEVER triggers manual unlock or browser launch.
#[tokio::test]
async fn not_entitled_never_triggers_manual_unlock_or_browser_launch() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    cfg.elsevier_api_key = Some("valid-tdm-key".into());
    cfg.browser_enabled = true;
    cfg.manual_unlock_enabled = true;

    let doi = "10.1016/j.notentitled.001";
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(10),
        document: BrowserDocument {
            bytes: build_valid_pdf("Should Never Be Used", doi),
            format: Format::Pdf,
            final_url: "https://www.sciencedirect.com/never".into(),
            pdf_url: None,
            title: None,
            cookies: vec![],
        },
    }));

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).expect("fetcher");
    let paper = PaperRef::parse_input(doi).unwrap();

    // Even with interactive_manual = true and browser_enabled = true,
    // confirmed Elsevier X-ELS-Status not-entitled must NEVER launch browser or manual unlock!
    let res = fetcher
        .fetch_paper_with_options(
            paper,
            "job-ne",
            FetchOptions {
                interactive_manual: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(res.status, OutcomeStatus::NotEntitled, "res={res:?}");
    assert!(res.artifact.is_none());
    assert!(
        res.manual_action.is_none(),
        "NOT_ENTITLED must never attach a PendingManualAction"
    );
    assert_eq!(res.telemetry.browser_opens, 0);
    assert_eq!(res.telemetry.manual_interventions, 0);
    assert_eq!(
        backend.launches.load(Ordering::SeqCst),
        0,
        "confirmed NOT_ENTITLED must open 0 browsers"
    );
    assert_eq!(
        backend.manual_calls.load(Ordering::SeqCst),
        0,
        "confirmed NOT_ENTITLED must trigger 0 manual unlocks"
    );

    // Explicitly calling trigger_manual_unlock after marking NOT_ENTITLED must also refuse with 0 launches!
    fetcher.browser_manager().mark_not_entitled(doi);
    let err = fetcher
        .trigger_manual_unlock(ManualUnlockRequest {
            doi: Some(doi.into()),
            url: Some("https://www.sciencedirect.com/science/article/pii/SNE".into()),
            ..Default::default()
        })
        .await
        .expect_err("trigger_manual_unlock must reject confirmed NOT_ENTITLED");
    assert!(matches!(err, FetchError::NotEntitled { .. }), "err={err:?}");
    assert_eq!(backend.launches.load(Ordering::SeqCst), 0);

    fetcher.shutdown().await;
}

/// Criterion (d): Browser lifecycle — at most 1 browser opened for concurrent/same-site
/// requests, idle close works cleanly, shutdown leaves 0 active sessions and 0 orphan OS processes.
#[tokio::test]
async fn browser_lifecycle_single_launch_idle_close_and_zero_orphan_shutdown() {
    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.browser_headless = false;
    cfg.browser_idle_timeout = Duration::from_millis(180);

    let events = Arc::new(EventBus::new());
    let vault = Arc::new(SessionVault::open(cfg.session_vault_path()).unwrap());
    let doc = BrowserDocument {
        bytes: build_valid_pdf("Coalesced Paper", "10.1016/j.coal.1"),
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SC1".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SC1/pdfft".into()),
        title: Some("Coalesced Paper".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "coal-cookie",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };

    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(80),
        document: doc.clone(),
    }));
    backend.set_fetch_document(doc);

    let mgr = BrowserManager::with_backend(&cfg, events.clone(), vault.clone(), backend.clone());

    let mk = |doi: &str| ManualUnlockTask {
        action_id: None,
        paper_key: format!("doi:{doi}"),
        doi: Some(doi.into()),
        url: format!("https://www.sciencedirect.com/science/article/pii/{doi}"),
        publisher: Some("sciencedirect.com".into()),
        channel: "browser".into(),
        scope: "publisher:sciencedirect.com".into(),
        scope_domains: vec!["sciencedirect.com".into()],
        kind: ManualUnlockKind::PublisherSso,
        reason: "sso".into(),
        timeout: Duration::from_secs(5),
    };

    // 3 concurrent requests on the same publisher scope -> AT MOST ONE browser launch & ONE manual call!
    let (r1, r2, r3) = tokio::join!(
        mgr.manual_unlock_and_fetch(mk("10.1016/j.coal.1")),
        mgr.manual_unlock_and_fetch(mk("10.1016/j.coal.2")),
        mgr.manual_unlock_and_fetch(mk("10.1016/j.coal.3")),
    );
    for r in [&r1, &r2, &r3] {
        assert!(
            matches!(r, ManualUnlockOutcome::Fetched { .. }),
            "got {r:?}"
        );
    }
    assert_eq!(backend.launches.load(Ordering::SeqCst), 1);
    assert_eq!(backend.visible_launches.load(Ordering::SeqCst), 1);
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);

    // Wait for idle auto-close (180ms timeout) -> closes cleanly, active == 0
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    assert!(backend.closes.load(Ordering::SeqCst) >= 1);
    assert_eq!(events.snapshot().browser.state, "idle_closed");

    // Shutdown cleanly terminates an active/in-flight manual unlock -> 0 active sessions
    mgr.shutdown().await;
    assert_eq!(backend.active.load(Ordering::SeqCst), 0);
    assert_eq!(events.snapshot().browser.active_sessions, 0);

    // Verify real OS process-tree cleanup helper (`kill_process_tree` + `is_process_alive`)
    #[cfg(windows)]
    let mut child = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy child tree")
    };
    #[cfg(unix)]
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn dummy child");

    let pid = child.id();
    assert!(
        is_process_alive(pid).await,
        "spawned dummy child should be alive"
    );
    kill_process_tree(pid).await;
    let _ = child.wait();
    assert!(
        !is_process_alive(pid).await,
        "kill_process_tree must leave 0 orphan processes for pid {pid}"
    );
}

/// Real Chrome/Edge orphan-process check: launches a real headless Chromium session
/// with a unique `user-data-dir`, walks parent+child OS PIDs (`Win32_Process` on
/// Windows / `ps` on Unix) while active, calls `shutdown()`, and asserts ZERO
/// parent or child browser processes survive.
/// Marked `#[ignore]` for CI; run locally with `cargo test --features browser -- --ignored`.
#[cfg(feature = "browser")]
#[tokio::test]
#[ignore = "requires local Chrome/Edge binary"]
async fn smoke_real_chrome_one_shot_lifecycle() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    cfg.browser_enabled = true;
    cfg.browser_headless = true;
    cfg.browser_idle_timeout = Duration::from_secs(60);

    let profile_dir = cfg.browser_profile_dir();
    let profile_str = profile_dir.to_string_lossy().to_string();

    let fetcher = Fetcher::new(cfg).expect("fetcher");
    // Trigger real browser launch via resolve on a local mock DOI
    let _ = fetcher
        .browser_manager()
        .resolve("10.1016/j.smoke.orphan")
        .await;
    assert_eq!(
        fetcher.browser_manager().active_sessions(),
        1,
        "real Chromium session must be active before shutdown"
    );

    let active_pids = find_process_tree_for_profile(&profile_str);
    assert!(
        !active_pids.is_empty(),
        "expected at least 1 real browser process for profile {profile_str}"
    );

    fetcher.shutdown().await;
    assert_eq!(fetcher.browser_manager().active_sessions(), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut survivors = Vec::new();
    for pid in &active_pids {
        if is_process_alive(*pid).await {
            survivors.push(*pid);
        }
    }
    let remaining_by_profile = find_process_tree_for_profile(&profile_str);
    assert!(
        survivors.is_empty() && remaining_by_profile.is_empty(),
        "real Chrome shutdown left orphan processes! initial={active_pids:?} survivors={survivors:?} remaining_by_profile={remaining_by_profile:?}"
    );
}

/// Batch mode must defer solvable manual work to a background prompt so other
/// papers keep downloading, then merge the unlocked result back into the batch.
#[tokio::test]
async fn batch_interactive_defers_manual_unlock_and_merges_result() {
    let api = OfflineMockApi::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = api.base_config(&temp);
    cfg.browser_headless = true;
    cfg.manual_unlock_enabled = false;

    let doi1 = "10.1016/j.batch.manual.001";
    let doi2 = "10.1002/batch.auto.002";
    let pdf1 = build_valid_pdf("Batch Manual Article", doi1);
    let pdf2 = build_valid_pdf("Batch Auto Article", doi2);
    let doc1 = BrowserDocument {
        bytes: pdf1,
        format: Format::Pdf,
        final_url: "https://www.sciencedirect.com/science/article/pii/SB1".into(),
        pdf_url: Some("https://www.sciencedirect.com/science/article/pii/SB1/pdfft".into()),
        title: Some("Batch Manual Article".into()),
        cookies: vec![SavedCookie::simple(
            "sd_session",
            "batch-cookie",
            Some(".sciencedirect.com".into()),
            Some("/".into()),
        )],
    };
    let doc2 = BrowserDocument {
        bytes: pdf2,
        format: Format::Pdf,
        final_url: "https://onlinelibrary.wiley.com/doi/10.1002/batch.auto.002".into(),
        pdf_url: Some("https://onlinelibrary.wiley.com/doi/pdf/10.1002/batch.auto.002".into()),
        title: Some("Batch Auto Article".into()),
        cookies: vec![],
    };
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::SucceedAfter {
        delay: Duration::from_millis(80),
        document: doc1,
    }));
    backend.set_resolve(
        doi1,
        BrowserResolution {
            status: BrowserStatus::NeedsLogin,
            final_url: Some("https://www.sciencedirect.com/science/article/pii/SB1".into()),
            pdf_url: None,
            title: Some("Login".into()),
            message: Some("institutional SSO required".into()),
            html_available: false,
        },
    );
    backend.set_resolve(
        doi2,
        BrowserResolution {
            status: BrowserStatus::CandidateFound,
            final_url: Some("https://onlinelibrary.wiley.com/doi/10.1002/batch.auto.002".into()),
            pdf_url: Some("https://onlinelibrary.wiley.com/doi/pdf/10.1002/batch.auto.002".into()),
            title: Some("Batch Auto Article".into()),
            message: None,
            html_available: false,
        },
    );
    backend.set_fetch_document(doc2);

    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).expect("fetcher");
    let mut p1 = PaperRef::parse_input(doi1).unwrap();
    p1.title = Some("Batch Manual Article".into());
    let mut p2 = PaperRef::parse_input(doi2).unwrap();
    p2.title = Some("Batch Auto Article".into());

    let results = fetcher
        .fetch_many_with_options(
            vec![p1, p2],
            "job-batch-deferred",
            FetchOptions {
                interactive_manual: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0].status,
        OutcomeStatus::FetchedBrowser,
        "r0={:?}",
        results[0]
    );
    assert!(results[0]
        .artifact
        .as_ref()
        .is_some_and(|a| a.path.is_file()));
    assert_eq!(
        results[1].status,
        OutcomeStatus::FetchedBrowser,
        "r1={:?}",
        results[1]
    );
    assert!(results[1]
        .artifact
        .as_ref()
        .is_some_and(|a| a.path.is_file()));
    assert_eq!(backend.manual_calls.load(Ordering::SeqCst), 1);
    fetcher.shutdown().await;
}

#[cfg(feature = "browser")]
fn find_process_tree_for_profile(profile_substr: &str) -> Vec<u32> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ps_script = r#"$needle = $env:PF_PROFILE_SUBSTR;
$procs = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name, CommandLine;
$roots = @($procs | Where-Object {
    $_.ProcessId -ne $PID -and
    $_.Name -notmatch '^(pwsh|powershell|conhost)(\.exe)?$' -and
    $_.CommandLine -and
    $_.CommandLine.Contains($needle)
} | ForEach-Object { [uint32]$_.ProcessId });
$seen = New-Object 'System.Collections.Generic.HashSet[uint32]';
$queue = New-Object 'System.Collections.Generic.Queue[uint32]';
foreach ($r in $roots) { if ($seen.Add($r)) { $queue.Enqueue($r) } }
while ($queue.Count -gt 0) {
    $p = $queue.Dequeue();
    foreach ($c in ($procs | Where-Object { [uint32]$_.ParentProcessId -eq $p })) {
        $cid = [uint32]$c.ProcessId;
        if ($seen.Add($cid)) { $queue.Enqueue($cid) }
    }
}
$seen | Sort-Object"#;
        let out = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-Command", ps_script])
            .env("PF_PROFILE_SUBSTR", profile_substr)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .or_else(|_| {
                std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", ps_script])
                    .env("PF_PROFILE_SUBSTR", profile_substr)
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
            })
            .expect("run powershell process walk");
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .collect()
    }
    #[cfg(unix)]
    {
        let out = std::process::Command::new("pgrep")
            .args(["-f", profile_substr])
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok())
                .collect(),
            Err(_) => Vec::new(),
        }
    }
}
