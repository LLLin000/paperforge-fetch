#![allow(clippy::field_reassign_with_default)]

use paperforge_fetch::browser_manager::{MockBrowserBackend, MockManualBehavior};
use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{FetchOptions, OutcomeStatus, PaperRef, ProviderId};
use paperforge_fetch::institution::{
    classify_gateway_response, GatewayResponseClass, InstitutionClient, InstitutionMode,
    SavedCookie, WebVpnKind,
};
use paperforge_fetch::providers::publishers::{
    classify_elsevier_els_status, classify_http_failure, classify_publisher,
    linkinghub_to_sciencedirect, AccessDecision, ElsevierStatusClass, PublisherId,
};
use paperforge_fetch::router::Fetcher;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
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
    let text = format!(
        "{safe_title} {doi} Introduction Methods Results Discussion Clinical study full text"
    );
    doc.add_page_contents(
        page,
        format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET").into_bytes(),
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

struct PublisherMockServer {
    addr: std::net::SocketAddr,
    _reset_addr: std::net::SocketAddr,
    pmc_pow_hits: Arc<AtomicUsize>,
    eutils_xml_hits: Arc<AtomicUsize>,
    _http_task: tokio::task::JoinHandle<()>,
    _reset_task: tokio::task::JoinHandle<()>,
}

impl PublisherMockServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pmc_pow_hits = Arc::new(AtomicUsize::new(0));
        let eutils_xml_hits = Arc::new(AtomicUsize::new(0));
        let pmc_hits_c = pmc_pow_hits.clone();
        let xml_hits_c = eutils_xml_hits.clone();

        // Separate TCP listener that immediately drops/resets connections to simulate
        // SAGE TLS/transport unexpected EOF cleanly and deterministically!
        let reset_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind reset");
        let reset_addr = reset_listener.local_addr().expect("reset addr");
        let reset_task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = reset_listener.accept().await else {
                    break;
                };
                drop(socket);
            }
        });

        let http_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let pmc_hits = pmc_hits_c.clone();
                let xml_hits = xml_hits_c.clone();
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
                    let req = String::from_utf8_lossy(&raw);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = target.split('?').next().unwrap_or("/");
                    let base = format!("http://{addr}");

                    let (status, extra_headers, ctype, body): (&str, &str, &str, Vec<u8>) = if path
                        .starts_with("/elsevier/10.1016/j.ne")
                    {
                        (
                            "200 OK",
                            "X-ELS-Status: RESOURCE_NOT_FOUND - LIMITED_TO_FIRST_PAGE\r\n",
                            "application/pdf",
                            b"%PDF-1.4\npreview only".to_vec(),
                        )
                    } else if path.starts_with("/v2/10.1016/j.jsredirect") {
                        let json = serde_json::json!({
                            "best_oa_location": {
                                "url_for_pdf": format!("{base}/sciencedirect/js-redirect"),
                                "publishedVersion": true
                            },
                            "oa_locations": []
                        });
                        (
                            "200 OK",
                            "",
                            "application/json",
                            json.to_string().into_bytes(),
                        )
                    } else if path == "/sciencedirect/js-redirect" {
                        let html = r#"<html><head><title>Redirecting</title></head><body><script>window.location="https://www.sciencedirect.com/science/article/pii/S1234";</script>Redirecting...</body></html>"#;
                        ("200 OK", "", "text/html", html.as_bytes().to_vec())
                    } else if path.starts_with("/v2/10.1097/jsa.lww") {
                        let json = serde_json::json!({
                            "best_oa_location": {
                                "url_for_pdf": format!("{base}/lww/landing"),
                                "publishedVersion": true
                            },
                            "oa_locations": []
                        });
                        (
                            "200 OK",
                            "",
                            "application/json",
                            json.to_string().into_bytes(),
                        )
                    } else if path == "/lww/landing" {
                        // Lists Author-Document.pdf FIRST and real Download PDF link SECOND!
                        let html = format!(
                            r#"<html><head><title>LWW Rotator Cuff</title></head><body>
                                <a href="{base}/lww/Author-Document.pdf">Author Permissions</a>
                                <a href="{base}/lww/jnls/sportsmedarthro/pdf/10.1097/jsa.lww">Download PDF</a>
                                </body></html>"#
                        );
                        ("200 OK", "", "text/html", html.into_bytes())
                    } else if path == "/lww/Author-Document.pdf" {
                        (
                            "200 OK",
                            "",
                            "application/pdf",
                            build_valid_pdf(
                                "Author Permissions Form Template Copyright Transfer",
                                "",
                            ),
                        )
                    } else if path == "/lww/jnls/sportsmedarthro/pdf/10.1097/jsa.lww" {
                        (
                            "200 OK",
                            "",
                            "application/pdf",
                            build_valid_pdf(
                                "LWW Rotator Cuff Arthroscopy Outcomes",
                                "10.1097/jsa.lww",
                            ),
                        )
                    } else if path.starts_with("/v2/10.1302/0301-620x.bj") {
                        let json = serde_json::json!({
                            "best_oa_location": {
                                "url_for_pdf": format!("{base}/boneandjoint/article"),
                                "publishedVersion": true
                            },
                            "oa_locations": []
                        });
                        (
                            "200 OK",
                            "",
                            "application/json",
                            json.to_string().into_bytes(),
                        )
                    } else if path == "/boneandjoint/article" {
                        let body_text = "Clinical follow-up of rotator cuff reconstruction demonstrated significant improvement in shoulder strength and pain scores across 142 patients evaluated over five years of prospective longitudinal assessment. ".repeat(12);
                        let html = format!(
                            r#"<html><head><title>Bone and Joint Rotator Cuff Outcomes</title>
                                <meta name="citation_doi" content="10.1302/0301-620x.bj">
                                </head><body><article><h1>Bone and Joint Rotator Cuff Outcomes</h1>
                                <p>DOI: 10.1302/0301-620x.bj</p>
                                <section><h2>Abstract</h2><p>{body_text}</p></section>
                                <section><h2>Methods</h2><p>{body_text}</p></section>
                                <section><h2>Results</h2><p>{body_text}</p></section>
                                </article></body></html>"#
                        );
                        ("200 OK", "", "text/html", html.into_bytes())
                    } else if path.starts_with("/v2/10.1177/sage.eof") {
                        let json = serde_json::json!({
                            "best_oa_location": {
                                "url_for_pdf": format!("https://{reset_addr}/sage/article.pdf"),
                                "publishedVersion": true
                            },
                            "oa_locations": []
                        });
                        (
                            "200 OK",
                            "",
                            "application/json",
                            json.to_string().into_bytes(),
                        )
                    } else if path.starts_with("/v2/10.1002/pmc.pow") {
                        let json = serde_json::json!({
                            "best_oa_location": {
                                "url_for_pdf": format!("{base}/articles/PMC777888/pdf/paper.pdf"),
                                "publishedVersion": true
                            },
                            "oa_locations": []
                        });
                        (
                            "200 OK",
                            "",
                            "application/json",
                            json.to_string().into_bytes(),
                        )
                    } else if path == "/articles/PMC777888/pdf/paper.pdf" {
                        pmc_hits.fetch_add(1, Ordering::SeqCst);
                        let pow_html = r#"<html><head><title>Preparing to download ...</title></head><body><script>/* cloudfront-waf-pow */ var powChallenge = true; var pmc = "PMC777888";</script><p>Preparing to download your PDF from PMC...</p></body></html>"#;
                        ("200 OK", "", "text/html", pow_html.as_bytes().to_vec())
                    } else if path == "/idconv" {
                        let body = if target.contains("10.1002%2Fpmc.pow")
                            || target.to_ascii_lowercase().contains("10.1002%2fpmc.pow")
                        {
                            br#"{"records":[{"pmcid":"PMC777888"}]}"#.to_vec()
                        } else {
                            br#"{"records":[]}"#.to_vec()
                        };
                        ("200 OK", "", "application/json", body)
                    } else if path == "/eutils/efetch.fcgi" {
                        xml_hits.fetch_add(1, Ordering::SeqCst);
                        let xml = r#"<?xml version="1.0"?><article><front><article-meta><article-id pub-id-type="doi">10.1002/pmc.pow</article-id><title-group><article-title>PMC PoW Fallback Verified JATS Study</article-title></title-group></article-meta></front><body><sec><title>Introduction</title><p>Full verified JATS XML body for 10.1002/pmc.pow after PMC PoW PDF interstitial, including the methods, results, and discussion needed for full-text verification and indexing.</p></sec></body></article>"#;
                        ("200 OK", "", "application/xml", xml.as_bytes().to_vec())
                    } else if path.starts_with("/works/") {
                        (
                                "200 OK",
                                "",
                                "application/json",
                                br#"{"has_content":{"pdf":false},"best_oa_location":null,"locations":[]}"#.to_vec(),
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

        Self {
            addr,
            _reset_addr: reset_addr,
            pmc_pow_hits,
            eutils_xml_hits,
            _http_task: http_task,
            _reset_task: reset_task,
        }
    }

    fn config(&self, temp: &TempDir) -> Config {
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
        cfg.elsevier_base = format!("{base}/elsevier");
        cfg.host_min_interval = Duration::ZERO;
        cfg.route_timeout = Duration::from_secs(3);
        cfg.automated_deadline = Duration::from_secs(6);
        cfg.browser_enabled = false;
        cfg.institution_enabled = false;
        cfg.publisher_direct_enabled = false;
        cfg
    }
}

/// Strategy 1: Springer WebVPN HTTP 406 -> classified as WebVPN egress block,
/// falls back to campus direct without poisoning WebVPN gateway or other publishers!
#[tokio::test]
async fn springer_webvpn_406_does_not_poison_webvpn_and_preserves_direct_fallback() {
    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.institution_enabled = true;
    cfg.institution_mode = "auto".into();
    cfg.webvpn_base = "https://webvpn.zju.edu.cn".into();
    cfg.webvpn_kind = "wrd".into();
    let cookie_path = temp.path().join("webvpn.json");
    cfg.webvpn_ticket_file = Some(cookie_path.clone());
    paperforge_fetch::institution::save_cookie_file(
        &cookie_path,
        &[SavedCookie::simple(
            "wengine_vpn_ticketwebvpn_zju_edu_cn",
            "valid-zju-ticket",
            None,
            Some("/".into()),
        )],
    )
    .unwrap();

    let inst = InstitutionClient::new(&cfg).expect("institution client");
    assert_eq!(inst.requested_mode(), InstitutionMode::Auto);
    assert!(inst.webvpn_ready());

    // Simulate Springer CDN returning HTTP 406 to WebVPN egress IP 210.32.3.86
    let body = b"<html><body>Access Blocked: IP 210.32.3.86 is blocked</body></html>";
    let gw_class = classify_gateway_response(
        406,
        "https://webvpn.zju.edu.cn/https/777264.../article",
        body,
    );
    assert_eq!(gw_class, GatewayResponseClass::PublisherBlockedOnWebVpn);

    let decision = classify_http_failure(
        ProviderId::InstitutionWebVpn,
        PublisherId::Springer,
        406,
        "https://webvpn.zju.edu.cn/https/777264.../article",
        None,
        false,
        body,
        Some("webvpn.zju.edu.cn"),
    );
    assert!(
        matches!(decision, AccessDecision::WebVpnEgressBlocked { .. }),
        "expected WebVpnEgressBlocked, got {decision:?}"
    );

    // Record per-publisher block on Springer host ONLY
    inst.mark_publisher_webvpn_blocked("link.springer.com", "HTTP 406 Access Blocked");
    assert!(inst.is_publisher_webvpn_blocked("link.springer.com"));
    assert!(
        !inst.is_publisher_webvpn_blocked("onlinelibrary.wiley.com"),
        "blocking Springer on WebVPN must NOT poison Wiley on WebVPN"
    );
    assert!(
        inst.webvpn_ready(),
        "blocking Springer on WebVPN must NOT expire or poison the WebVPN gateway session"
    );
    assert_ne!(inst.session_valid(), Some(false));
}

/// Strategy 2: Elsevier `X-ELS-Status` not-entitled vs JS `Redirecting`/OAuth login.
#[tokio::test]
async fn elsevier_els_status_not_entitled_vs_js_redirect_solvable_login() {
    assert_eq!(
        classify_elsevier_els_status("RESOURCE_NOT_FOUND - LIMITED_TO_FIRST_PAGE"),
        ElsevierStatusClass::NotEntitled
    );
    assert_eq!(
        classify_elsevier_els_status("AUTHENTICATION_ERROR"),
        ElsevierStatusClass::AuthError
    );
    assert_eq!(
        linkinghub_to_sciencedirect(
            "https://linkinghub.elsevier.com/retrieve/pii/S1479666X17300574"
        )
        .as_deref(),
        Some("https://www.sciencedirect.com/science/article/pii/S1479666X17300574")
    );

    let server = PublisherMockServer::start().await;
    let temp = TempDir::new().unwrap();
    let mut cfg = server.config(&temp);
    cfg.elsevier_api_key = Some("els-key".into());
    let backend = Arc::new(MockBrowserBackend::new(MockManualBehavior::NeverComplete));
    let fetcher = Fetcher::with_browser_backend(cfg, backend.clone()).unwrap();

    // Case A: Elsevier TDM returns X-ELS-Status not-entitled -> confirmed NOT_ENTITLED, 0 browsers, no manual action
    let ne_paper = PaperRef::parse_input("10.1016/j.ne").unwrap();
    let ne_res = fetcher
        .fetch_paper_with_options(
            ne_paper,
            "job-els-ne",
            FetchOptions {
                interactive_manual: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        ne_res.status,
        OutcomeStatus::NotEntitled,
        "ne_res={ne_res:?}"
    );
    assert!(ne_res.manual_action.is_none());
    assert_eq!(backend.launches.load(Ordering::SeqCst), 0);

    // Case B: ScienceDirect JS Redirecting landing page -> NeedsLogin with solvable PendingManualAction (NOT NotEntitled!)
    let temp2 = TempDir::new().unwrap();
    let cfg2 = server.config(&temp2);
    let fetcher2 = Fetcher::with_browser_backend(cfg2, backend.clone()).unwrap();
    let js_paper = PaperRef::parse_input("10.1016/j.jsredirect").unwrap();
    let js_res = fetcher2
        .fetch_paper_with_options(
            js_paper,
            "job-els-js",
            FetchOptions {
                interactive_manual: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        js_res.status,
        OutcomeStatus::NeedsLogin,
        "js_res={js_res:?}"
    );
    assert!(
        js_res.manual_action.as_ref().is_some_and(|a| a.solvable),
        "JS redirect should produce a solvable PendingManualAction"
    );
    assert!(js_res
        .telemetry
        .unexpected_events
        .iter()
        .any(|e| e.contains("js_redirect_detected")));
}

/// Strategy 3: LWW/JBJS `Author-Document.pdf` filtered out in favor of real `Download PDF`,
/// recording `template_pdf_filtered` telemetry and saving the verified article PDF.
#[tokio::test]
async fn lww_filters_author_document_template_and_fetches_verified_article_pdf() {
    let server = PublisherMockServer::start().await;
    let temp = TempDir::new().unwrap();
    let fetcher = Fetcher::new(server.config(&temp)).unwrap();

    let mut paper = PaperRef::parse_input("10.1097/jsa.lww").unwrap();
    paper.title = Some("LWW Rotator Cuff Arthroscopy Outcomes".into());
    let res = fetcher.fetch_paper(paper, "job-lww").await;

    assert_eq!(res.status, OutcomeStatus::FetchedOa, "res={res:?}");
    let art = res.artifact.as_ref().expect("verified LWW pdf");
    assert!(art.path.is_file());
    assert!(art.verification.ok);
    assert_eq!(res.telemetry.publisher.as_deref(), Some("lww"));
    assert!(
        res.telemetry
            .unexpected_events
            .iter()
            .any(|e| e.contains("template_pdf_filtered")),
        "expected template_pdf_filtered in unexpected_events: {:?}",
        res.telemetry.unexpected_events
    );
}

/// Strategy 4: Bone & Joint accepts strictly verified HTML fulltext when PDF is unavailable.
#[tokio::test]
async fn bone_and_joint_accepts_verified_html_fulltext_fallback() {
    let server = PublisherMockServer::start().await;
    let temp = TempDir::new().unwrap();
    let fetcher = Fetcher::new(server.config(&temp)).unwrap();

    let mut paper = PaperRef::parse_input("10.1302/0301-620x.bj").unwrap();
    paper.title = Some("Bone and Joint Rotator Cuff Outcomes".into());
    let res = fetcher.fetch_paper(paper, "job-bj").await;

    assert_eq!(res.status, OutcomeStatus::FetchedOa, "res={res:?}");
    let art = res.artifact.as_ref().expect("verified HTML fulltext");
    assert!(art.path.is_file());
    assert_eq!(art.path.extension().and_then(|e| e.to_str()), Some("html"));
    assert!(art.verification.ok);
    assert_eq!(res.telemetry.publisher.as_deref(), Some("bone_and_joint"));
}

/// Strategy 5: SAGE TLS/transport EOF/reset classified as `NETWORK_ERROR` (not `NO_OA_VERSION`
/// or `NOT_ENTITLED`) and does NOT apply a 24h WAF host cooldown.
#[tokio::test]
async fn sage_transport_tls_eof_maps_to_network_error_without_waf_cooldown() {
    let server = PublisherMockServer::start().await;
    let temp = TempDir::new().unwrap();
    let fetcher = Fetcher::new(server.config(&temp)).unwrap();

    let paper = PaperRef::parse_input("10.1177/sage.eof").unwrap();
    let res = fetcher.fetch_paper(paper, "job-sage").await;

    assert_eq!(res.status, OutcomeStatus::NetworkError, "res={res:?}");
    assert!(res.artifact.is_none());
    assert_eq!(res.telemetry.publisher.as_deref(), Some("sage"));
    assert!(
        fetcher
            .ledger()
            .get_cooldown("127.0.0.1")
            .unwrap()
            .is_none(),
        "transport/TLS error must not create a 24h WAF cooldown"
    );
}

/// Strategy 6: PMC PoW HTML interstitial does NOT poison/cool down PMC host and falls back
/// to `eutils efetch` JATS XML cleanly.
#[tokio::test]
async fn pmc_pow_html_falls_back_to_jats_xml_without_host_cooldown() {
    let server = PublisherMockServer::start().await;
    let temp = TempDir::new().unwrap();
    let fetcher = Fetcher::new(server.config(&temp)).unwrap();

    let mut paper = PaperRef::parse_input("10.1002/pmc.pow").unwrap();
    paper.title = Some("PMC PoW Fallback Verified JATS Study".into());
    let res = fetcher.fetch_paper(paper, "job-pmc-pow").await;

    assert_eq!(res.status, OutcomeStatus::FetchedOa, "res={res:?}");
    assert_eq!(res.source, Some(ProviderId::NcbiPmc));
    let art = res.artifact.as_ref().expect("verified JATS XML");
    assert!(art.path.is_file());
    assert_eq!(art.path.extension().and_then(|e| e.to_str()), Some("xml"));
    assert!(
        server.pmc_pow_hits.load(Ordering::SeqCst) >= 1
            || server.eutils_xml_hits.load(Ordering::SeqCst) >= 1
    );
    assert!(server.eutils_xml_hits.load(Ordering::SeqCst) >= 1);
    assert!(
        fetcher
            .ledger()
            .get_cooldown("127.0.0.1")
            .unwrap()
            .is_none(),
        "PMC PoW interstitial must never trigger host cooldown"
    );
}

/// Strategy 7: Multi-school WRD (ZJU + generic), EZproxy, and custom template URL rewriting,
/// plus rejection of `vpn.zju.edu.cn` aTrust portal as WRD WebVPN.
#[test]
fn multi_school_wrd_ezproxy_custom_rewriting_and_atrust_guard() {
    assert_eq!(
        classify_publisher(Some("10.1007/s11914-017-0384-x"), None),
        PublisherId::Springer
    );
    assert_eq!(
        classify_publisher(Some("10.1016/j.surge.2017.04.004"), None),
        PublisherId::Elsevier
    );
    assert_eq!(
        classify_publisher(Some("10.1177/1941738112440957"), None),
        PublisherId::Sage
    );

    let temp = TempDir::new().unwrap();

    // 1. ZJU WRD (plain default + wrdvpnisthebest!)
    let mut zju_cfg = Config::default();
    zju_cfg.data_dir = temp.path().join("zju");
    zju_cfg.institution_enabled = true;
    zju_cfg.webvpn_kind = "wrd".into();
    zju_cfg.webvpn_base = "https://webvpn.zju.edu.cn".into();
    let zju = InstitutionClient::new(&zju_cfg).expect("zju wrd");
    assert_eq!(zju.webvpn_kind(), WebVpnKind::Wrd);
    let rewritten = zju
        .rewrite_url("https://onlinelibrary.wiley.com/doi/pdf/10.1002/jor.24075")
        .expect("wrd rewrite");
    assert!(rewritten.starts_with("https://webvpn.zju.edu.cn/https/"));
    assert!(rewritten.ends_with("/doi/pdf/10.1002/jor.24075"));

    // 2. Reject aTrust portal `vpn.zju.edu.cn` when configured as WRD
    let mut atrust_cfg = zju_cfg.clone();
    atrust_cfg.webvpn_base = "https://vpn.zju.edu.cn".into();
    assert!(
        InstitutionClient::new(&atrust_cfg).is_err(),
        "vpn.zju.edu.cn aTrust portal must be rejected as WRD WebVPN"
    );

    // 3. EZproxy
    let mut ez_cfg = Config::default();
    ez_cfg.data_dir = temp.path().join("ez");
    ez_cfg.institution_enabled = true;
    ez_cfg.webvpn_kind = "ezproxy".into();
    ez_cfg.webvpn_base = "https://ezproxy.med.example.edu".into();
    let ez = InstitutionClient::new(&ez_cfg).expect("ezproxy");
    assert_eq!(ez.webvpn_kind(), WebVpnKind::EzProxy);
    let ez_url = ez
        .rewrite_url("https://www.sciencedirect.com/science/article/pii/S1")
        .expect("ez rewrite");
    assert_eq!(
        ez_url,
        "https://ezproxy.med.example.edu/login?url=https%3A%2F%2Fwww.sciencedirect.com%2Fscience%2Farticle%2Fpii%2FS1"
    );

    // 4. Custom template ({base}, {url_encoded}, {host})
    let mut custom_cfg = Config::default();
    custom_cfg.data_dir = temp.path().join("custom");
    custom_cfg.institution_enabled = true;
    custom_cfg.webvpn_kind = "custom".into();
    custom_cfg.webvpn_base = "https://proxy.univ.edu".into();
    custom_cfg.webvpn_template = Some("{base}/go/{host}?target={url_encoded}".into());
    let custom = InstitutionClient::new(&custom_cfg).expect("custom");
    assert_eq!(custom.webvpn_kind(), WebVpnKind::Custom);
    let custom_url = custom
        .rewrite_url("https://journals.lww.com/article/1")
        .expect("custom rewrite");
    assert_eq!(
        custom_url,
        "https://proxy.univ.edu/go/journals.lww.com?target=https%3A%2F%2Fjournals.lww.com%2Farticle%2F1"
    );
}
