#![allow(clippy::field_reassign_with_default)]

use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{OutcomeStatus, PaperRef, ProviderId};
use paperforge_fetch::router::Fetcher;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MockServer {
    addr: std::net::SocketAddr,
    works_hits: Arc<AtomicUsize>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(good_pdf: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let works_hits = Arc::new(AtomicUsize::new(0));
        let works_hits_task = works_hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let pdf = good_pdf.clone();
                let works_hits = works_hits_task.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let mut raw = Vec::new();
                    loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() > 32_768 {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&raw);
                    let request_lower = request.to_ascii_lowercase();
                    let target = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = target.split('?').next().unwrap_or("/");
                    if path.starts_with("/works/") {
                        works_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    let base = format!("http://{addr}");

                    let (status, ctype, body): (&str, &str, Vec<u8>) = if path
                        .starts_with("/elsevier/")
                    {
                        if request_lower.contains("x-els-apikey: tdm-secret") {
                            ("200 OK", "application/pdf", pdf)
                        } else {
                            ("401 Unauthorized", "text/plain", b"unauthorized".to_vec())
                        }
                    } else if path.starts_with("/works/") {
                        let content_name = if path.contains("challenge") {
                            "challenge.pdf"
                        } else if path.contains("reject") {
                            "reject.pdf"
                        } else {
                            "good.pdf"
                        };
                        let json = serde_json::json!({
                            "has_content": { "pdf": true },
                            "content_urls": { "pdf": format!("{base}/content/{content_name}") },
                            "best_oa_location": null
                        });
                        ("200 OK", "application/json", json.to_string().into_bytes())
                    } else if path == "/idconv" {
                        let body = if request_lower.contains("10.1000%2fxml") {
                            br#"{"records":[{"pmcid":"PMC12345"}]}"#.to_vec()
                        } else {
                            br#"{"records":[]}"#.to_vec()
                        };
                        ("200 OK", "application/json", body)
                    } else if path == "/eutils/efetch.fcgi" {
                        (
                            "200 OK",
                            "application/xml",
                            br#"<?xml version="1.0"?><article><front><article-meta><article-id pub-id-type="doi">10.1000/xml</article-id><title-group><article-title>Mock XML Paper</article-title></title-group></article-meta></front><body><sec><title>Introduction</title><p>Substantive verified JATS XML body for 10.1000/xml covering the methods, results, and discussion in enough detail for full-text indexing and verification.</p></sec></body></article>"#.to_vec(),
                        )
                    } else if path == "/search" {
                        (
                            "200 OK",
                            "application/json",
                            br#"{"list":{"entry":[]}}"#.to_vec(),
                        )
                    } else if path.starts_with("/v2/") {
                        if path.contains("landing") {
                            let json = serde_json::json!({
                                "best_oa_location": {
                                    "url_for_pdf": format!("{base}/landing.pdf"),
                                    "publishedVersion": true
                                },
                                "oa_locations": []
                            });
                            ("200 OK", "application/json", json.to_string().into_bytes())
                        } else {
                            (
                                "200 OK",
                                "application/json",
                                br#"{"best_oa_location":null,"oa_locations":[]}"#.to_vec(),
                            )
                        }
                    } else if path == "/landing.pdf" {
                        let html = format!(
                            r#"<html><head><meta name="citation_pdf_url" content="{base}/content/good.pdf"></head><body>landing</body></html>"#
                        );
                        ("200 OK", "text/html", html.into_bytes())
                    } else if path == "/content/good.pdf" {
                        ("200 OK", "application/pdf", pdf)
                    } else if path == "/content/challenge.pdf" {
                        (
                            "200 OK",
                            "text/html",
                            b"<html><title>Just a moment...</title><body>challenge-platform</body></html>".to_vec(),
                        )
                    } else if path == "/content/reject.pdf" {
                        (
                            "200 OK",
                            "text/html",
                            b"<html><body>This is not a PDF</body></html>".to_vec(),
                        )
                    } else {
                        ("404 Not Found", "text/plain", b"not found".to_vec())
                    };

                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            addr,
            works_hits,
            _task: task,
        }
    }
}

fn config_for(server: &MockServer, temp: &TempDir) -> Config {
    let base = format!("http://{}", server.addr);
    let mut cfg = Config::default();
    cfg.output_dir = temp.path().join("out");
    cfg.data_dir = temp.path().join("data");
    cfg.openalex_api_key = Some("dummy-key".to_string());
    cfg.unpaywall_email = Some("test@example.org".to_string());
    cfg.openalex_api_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.unpaywall_base = base;
    cfg.host_min_interval = Duration::ZERO;
    cfg.max_global_concurrency = 4;
    cfg.max_host_concurrency = 4;
    cfg.route_timeout = Duration::from_secs(3);
    cfg.automated_deadline = Duration::from_secs(6);
    cfg.max_download_bytes = 10 * 1024 * 1024;
    cfg.publisher_direct_enabled = false;
    cfg
}

fn build_test_pdf(text: &str, doi: &str) -> Vec<u8> {
    use lopdf::{Dictionary, Document, Object};
    let mut doc = Document::new();
    let font: lopdf::ObjectId = doc.add_object(Object::Dictionary(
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
    let page: lopdf::ObjectId = doc.add_object(Object::Dictionary(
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
    let t = text.replace('(', "[").replace(')', "]");
    let d = if doi.is_empty() {
        String::new()
    } else {
        format!(" {doi}")
    };
    doc.add_page_contents(
        page,
        format!(
            "BT /F1 12 Tf 72 720 Td ({t}{d} Introduction Methods Results Discussion of the verified study full text.) Tj ET"
        )
        .into_bytes(),
    )
    .expect("add page content");
    let pages: lopdf::ObjectId = doc.add_object(Object::Dictionary(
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
    let catalog: lopdf::ObjectId = doc.add_object(Object::Dictionary(
        [
            (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
            (b"Pages".to_vec(), Object::Reference(pages)),
        ]
        .into_iter()
        .collect::<Dictionary>(),
    ));
    doc.trailer.set(b"Root", Object::Reference(catalog));
    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).expect("save pdf");
    out
}

#[tokio::test]
async fn fetches_verifies_and_reuses_local_file() {
    let pdf = build_test_pdf("Mock Paper", "10.1000/good");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let fetcher = Fetcher::new(config_for(&server, &temp)).expect("fetcher");
    let paper = PaperRef::parse_input("10.1000/good").expect("paper");

    let first = fetcher.fetch_paper(paper.clone(), "job-test").await;
    assert_eq!(first.status, OutcomeStatus::FetchedOa, "result: {first:?}");
    assert_eq!(first.source, Some(ProviderId::OpenAlex));
    let artifact = first.artifact.as_ref().expect("artifact");
    assert!(artifact.path.is_file());
    assert!(artifact.bytes > 0);
    assert!(!artifact.sha256.is_empty());

    let second = fetcher.fetch_paper(paper, "job-test").await;
    assert_eq!(
        second.status,
        OutcomeStatus::FoundLocal,
        "result: {second:?}"
    );
    assert_eq!(second.source, Some(ProviderId::Local));
}

#[tokio::test]
async fn tdm_elsevier_uses_header_auth_and_maps_401() {
    let pdf = build_test_pdf("Mock TDM Paper", "10.1016/j.tdm");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config_for(&server, &temp);
    cfg.openalex_api_key = None;
    cfg.unpaywall_email = None;
    cfg.elsevier_api_key = Some("tdm-secret".to_string());
    cfg.elsevier_base = format!("http://{}/elsevier", server.addr);
    let fetcher = Fetcher::new(cfg).expect("fetcher");
    let paper = PaperRef::parse_input("10.1016/j.tdm").expect("paper");
    let result = fetcher.fetch_paper(paper, "job-tdm").await;
    assert_eq!(
        result.status,
        OutcomeStatus::FetchedTdm,
        "result: {result:?}"
    );
    assert_eq!(result.source, Some(ProviderId::Elsevier));
    assert!(result.artifact.as_ref().is_some_and(|a| a.path.is_file()));

    let bad_temp = tempfile::tempdir().expect("tempdir");
    let mut bad_cfg = config_for(&server, &bad_temp);
    bad_cfg.openalex_api_key = None;
    bad_cfg.unpaywall_email = None;
    bad_cfg.elsevier_api_key = Some("wrong-secret".to_string());
    bad_cfg.elsevier_base = format!("http://{}/elsevier", server.addr);
    let bad_fetcher = Fetcher::new(bad_cfg).expect("fetcher");
    let bad_paper = PaperRef::parse_input("10.1016/j.tdm").expect("paper");
    let bad_result = bad_fetcher.fetch_paper(bad_paper, "job-tdm-bad").await;
    assert_eq!(
        bad_result.status,
        OutcomeStatus::NotEntitled,
        "result: {bad_result:?}"
    );
    assert!(bad_result.artifact.is_none());
}

#[tokio::test]
async fn follows_html_landing_page_citation_pdf_url() {
    let pdf = build_test_pdf("Mock Paper", "10.1000/landing");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config_for(&server, &temp);
    cfg.openalex_api_key = None;
    cfg.openalex_api_base = format!("http://{}/openalex-disabled", server.addr);
    let fetcher = Fetcher::new(cfg).expect("fetcher");
    let paper = PaperRef::parse_input("10.1000/landing").expect("paper");
    let result = fetcher.fetch_paper(paper, "job-landing").await;
    assert_eq!(
        result.status,
        OutcomeStatus::FetchedOa,
        "result: {result:?}"
    );
    let artifact = result.artifact.expect("artifact");
    assert!(artifact.path.is_file());
    assert!(artifact.path.extension().is_some_and(|e| e == "pdf"));
}

#[tokio::test]
async fn ncbi_pmc_xml_fallback_verifies_jats_xml() {
    let pdf = build_test_pdf("Mock Paper", "10.1000/xml");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config_for(&server, &temp);
    cfg.openalex_api_key = None;
    cfg.openalex_api_base = format!("http://{}/openalex-disabled", server.addr);
    let fetcher = Fetcher::new(cfg).expect("fetcher");
    let paper: PaperRef =
        serde_json::from_str(r#"{"doi":"10.1000/xml","title":"Mock XML Paper"}"#).expect("paper");
    let result = fetcher.fetch_paper(paper, "job-xml").await;
    assert_eq!(
        result.status,
        OutcomeStatus::FetchedOa,
        "result: {result:?}"
    );
    assert_eq!(result.source, Some(ProviderId::NcbiPmc));
    let artifact = result.artifact.expect("artifact");
    assert!(artifact.path.is_file());
    assert_eq!(
        artifact.path.extension().and_then(|e| e.to_str()),
        Some("xml")
    );
}

#[tokio::test]
async fn concurrent_same_doi_requests_are_coalesced() {
    let pdf = build_test_pdf("Mock Paper", "10.1000/dedupe");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let fetcher = Arc::new(Fetcher::new(config_for(&server, &temp)).expect("fetcher"));
    let paper = PaperRef::parse_input("10.1000/dedupe").expect("paper");
    let (first, second) = tokio::join!(
        fetcher.fetch_paper(paper.clone(), "job-dedupe-1"),
        fetcher.fetch_paper(paper, "job-dedupe-2"),
    );
    assert!(
        first.status == OutcomeStatus::FetchedOa
            || second.status == OutcomeStatus::FetchedOa
            || first.status == OutcomeStatus::FoundLocal,
        "first={first:?} second={second:?}"
    );
    assert!(first.artifact.as_ref().is_some_and(|a| a.path.is_file()));
    assert!(second.artifact.as_ref().is_some_and(|a| a.path.is_file()));
    assert_eq!(
        server.works_hits.load(Ordering::SeqCst),
        1,
        "only the leader should query OpenAlex"
    );
}

#[tokio::test]
async fn challenge_and_non_pdf_are_rejected_without_output_file() {
    let pdf = build_test_pdf("Mock Paper", "10.1000/good");
    let server = MockServer::start(pdf).await;
    let temp = tempfile::tempdir().expect("tempdir");
    let fetcher = Fetcher::new(config_for(&server, &temp)).expect("fetcher");

    let challenge_paper = PaperRef::parse_input("10.1000/challenge").expect("paper");
    let blocked = fetcher
        .fetch_paper(challenge_paper.clone(), "job-challenge")
        .await;
    assert_eq!(
        blocked.status,
        OutcomeStatus::BlockedByHost,
        "result: {blocked:?}"
    );
    assert!(blocked.artifact.is_none());
    assert!(!fetcher.config().output_path(&challenge_paper).exists());
    assert!(fetcher
        .ledger()
        .get_cooldown("127.0.0.1")
        .expect("cooldown lookup")
        .is_some());

    let reject_temp = tempfile::tempdir().expect("tempdir");
    let reject_fetcher = Fetcher::new(config_for(&server, &reject_temp)).expect("fetcher");
    let reject_paper = PaperRef::parse_input("10.1000/reject").expect("paper");
    let rejected = reject_fetcher
        .fetch_paper(reject_paper.clone(), "job-reject")
        .await;
    assert_eq!(
        rejected.status,
        OutcomeStatus::VerifyRejected,
        "result: {rejected:?}"
    );
    assert!(rejected.artifact.is_none());
    assert!(!reject_fetcher.config().output_path(&reject_paper).exists());
}
