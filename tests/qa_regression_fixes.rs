#![allow(clippy::field_reassign_with_default)]

//! Regression tests covering QA fixes:
//! - PF-P1-23 (FH-01): `check --json` redacts `api_key=...` query params
//! - PF-P1-24 (FH-03): Elsevier & Springer TDM prefix gating + Springer 5xx -> `/openaccess/jats` fallback
//! - PF-P1-25 (FH-04 & FH-05): Batch job finalization (`Running` -> `Completed`), bucket sum == total,
//!   and nonexistent DOI -> `NOT_FOUND` (not `NETWORK_ERROR`)
//! - FH-02: Honest `campus_direct_ok` / `webvpn_expired` when `mode=auto` + expired WebVPN
//! - FH-06: Read-only `doctor` & `sessions --local` never create `./out/`, `.tmp/` cleanup,
//!   and stale `.session-vault.json.*.tmp` cleanup
//! - FH-08: EuropePMC `<article>` JATS XML `<ref-list>` extraction inside nested `<sec>`
//! - FH-09: Per-run WebVPN expiry circuit-breaker (`auth_expired`, max 1 hit), non-24h cooldown,
//!   and cooldown reset on auth reload
//! - FH-10: `render-pdf --out` JSON `filename` uses actual basename & space-separated masthead

use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{
    Candidate, Format, OutcomeStatus, PaperRef, ProviderId, RouteCost, Version,
};
use paperforge_fetch::format_adapter::{
    extract_canonical_from_jats, render_journal_pdf_to_path, synthesize_pdf_from_canonical,
};
use paperforge_fetch::institution::{save_cookie_file, InstitutionClient, SavedCookie};
use paperforge_fetch::providers::publishers::{policy_for, PublisherId};
use paperforge_fetch::router::Fetcher;
use paperforge_fetch::session_vault::{sweep_stale_secret_tmps, SessionVault};
use paperforge_fetch::state_machine::{JobManager, JobState, PaperLifecycleState};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// PF-P1-23 (FH-01): `Fetcher::check` must redact `api_key=...` (and email) from all candidate URLs.
#[tokio::test]
async fn pf_p1_23_check_redacts_openalex_api_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let base_srv = base.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let b = base_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = if path.starts_with("/works/") {
                    serde_json::json!({
                        "has_content": { "pdf": true },
                        "content_urls": { "pdf": format!("{b}/content/paper.pdf") },
                        "best_oa_location": null
                    })
                    .to_string()
                } else {
                    r#"{"records":[],"list":{"entry":[]},"best_oa_location":null,"oa_locations":[]}"#
                        .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    cfg.openalex_api_key = Some("SUPER_SECRET_OPENALEX_KEY_98765".into());
    cfg.unpaywall_email = Some("secret-user@example.org".into());
    cfg.elsevier_api_key = Some("SECRET_ELS_KEY".into());
    cfg.springer_api_key = Some("SECRET_SPRINGER_KEY".into());
    cfg.openalex_api_base = base.clone();
    cfg.unpaywall_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.host_min_interval = Duration::ZERO;
    cfg.publisher_direct_enabled = false;

    let fetcher = Fetcher::new(cfg).unwrap();
    let paper = PaperRef::parse_input("10.1111/jir.13062").unwrap();
    let check = fetcher.check(&paper).await;
    server.abort();

    let json = serde_json::to_string(&check).unwrap();
    assert!(
        !json.contains("SUPER_SECRET_OPENALEX_KEY_98765"),
        "check JSON leaked raw OpenAlex api_key: {json}"
    );
    assert!(
        !json.contains("secret-user@example.org"),
        "check JSON leaked email: {json}"
    );
    assert!(
        json.contains("api_key=REDACTED"),
        "expected api_key=REDACTED in check JSON: {json}"
    );
    // PF-P1-24 check: Wiley DOI must NOT emit Elsevier or Springer candidates
    assert!(
        check
            .candidates
            .iter()
            .all(|c| c.provider != ProviderId::Elsevier && c.provider != ProviderId::Springer),
        "Wiley DOI must not emit Elsevier/Springer TDM candidates: {:?}",
        check.candidates
    );
    // FH-06 check: `check` must NOT create output_dir or `.tmp/`
    assert!(
        !temp.path().join("out").exists(),
        "check must never create output_dir"
    );
}

/// PF-P1-24 (FH-03): Springer `/xmldata/jats` HTTP 502 transparently falls back to `/openaccess/jats`.
#[tokio::test]
async fn pf_p1_24_springer_502_falls_back_to_openaccess_jats() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let paths_srv = paths.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let paths_req = paths_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                paths_req.lock().unwrap().push(path.clone());
                let (status, ctype, body) = if path.starts_with("/xmldata/jats") {
                    ("502 Bad Gateway", "text/plain", "Bad Gateway".to_string())
                } else if path.starts_with("/openaccess/jats") {
                    let body_txt = "Substantive Open Access Springer Nature clinical study methodology and longitudinal outcomes across multiple medical centers. ".repeat(3);
                    (
                        "200 OK",
                        "application/xml",
                        format!(
                            r#"<?xml version="1.0"?><article><front><article-meta><article-id pub-id-type="doi">10.1007/s10001-024-00099-9</article-id><title-group><article-title>Springer OA 502 Fallback Study</article-title></title-group></article-meta></front><body><sec><title>Results</title><p>{body_txt}</p></sec></body></article>"#
                        ),
                    )
                } else {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"records":[],"list":{"entry":[]},"best_oa_location":null,"oa_locations":[],"has_content":{"pdf":false},"locations":[]}"#.to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    cfg.openalex_api_base = base.clone();
    cfg.unpaywall_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.springer_base = base.clone();
    cfg.springer_api_key = Some("TEST_SPRINGER_KEY".into());
    cfg.host_min_interval = Duration::ZERO;
    cfg.publisher_direct_enabled = false;

    let fetcher = Fetcher::new(cfg).unwrap();
    let paper = PaperRef {
        doi: Some("10.1007/s10001-024-00099-9".into()),
        title: Some("Springer OA 502 Fallback Study".into()),
        ..Default::default()
    };
    let result = fetcher.fetch_paper(paper, "job-springer-502").await;
    fetcher.shutdown().await;
    server.abort();

    assert_eq!(
        result.status,
        OutcomeStatus::FetchedTdm,
        "result={result:?}"
    );
    assert_eq!(result.source, Some(ProviderId::Springer));
    let recorded = paths.lock().unwrap().clone();
    assert!(
        recorded.iter().any(|p| p.starts_with("/xmldata/jats?")),
        "expected initial /xmldata/jats call: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|p| p.starts_with("/openaccess/jats?")),
        "expected /openaccess/jats fallback on 502: {recorded:?}"
    );
    // 502 is transient, so it should NOT permanently lock springer_oa_only=true
    assert!(!fetcher.springer_oa_only());
    // FH-06: empty `.tmp/` should be removed after clean download + shutdown
    assert!(
        !temp.path().join("out").join(".tmp").exists(),
        ".tmp directory should be cleaned up after fetch completes"
    );
}

/// PF-P1-25 (FH-04 & FH-05): Nonexistent DOI -> `NOT_FOUND`, batch transitions to `Completed`,
/// and summary bucket counts (`ready + failed + manual + skipped`) sum strictly to `total`.
#[tokio::test]
async fn pf_p1_25_nonexistent_doi_not_found_and_batch_completes_with_exact_buckets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, body) = if path.starts_with("/handles/10.9999/nonexistent") {
                    (
                        "404 Not Found",
                        r#"{"responseCode":100,"handle":"10.9999/nonexistent"}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"error":"not found"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    cfg.openalex_api_base = base.clone();
    cfg.unpaywall_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.doi_handle_base = format!("{base}/handles");
    cfg.elsevier_api_key = Some("k".into());
    cfg.springer_api_key = Some("k".into());
    cfg.host_min_interval = Duration::ZERO;
    cfg.publisher_direct_enabled = false;

    let fetcher = Fetcher::new(cfg).unwrap();
    let nonexistent = PaperRef::parse_input("10.9999/nonexistent").unwrap();
    let (summary, results) = fetcher
        .fetch_batch_job(
            Some("job-notfound".into()),
            Some("NotFound Batch".into()),
            vec![nonexistent],
            Default::default(),
        )
        .await
        .unwrap();
    server.abort();

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].status,
        OutcomeStatus::NotFound,
        "nonexistent DOI must be classified as NOT_FOUND, got: {:?}",
        results[0]
    );
    assert_eq!(summary.state, JobState::Completed);
    assert_eq!(
        summary.ready_count
            + summary.failed_count
            + summary.manual_required_count
            + summary.skipped_count,
        summary.total
    );

    // Also verify mixed-state batch (Ready + NotEntitled + ManualRequired + Failed)
    // transitions cleanly from Running -> Completed and sums strictly to total == 4!
    let mgr = JobManager::open(&temp.path().join("jm_data"), None).unwrap();
    let p1 = PaperRef::parse_input("10.1016/j.a").unwrap();
    let p2 = PaperRef::parse_input("10.1016/j.b").unwrap();
    let p3 = PaperRef::parse_input("10.1002/j.c").unwrap();
    let p4 = PaperRef::parse_input("10.9999/d").unwrap();
    mgr.create_job(
        Some("mixed-job".into()),
        Some("Mixed".into()),
        vec![p1.clone(), p2.clone(), p3.clone(), p4.clone()],
        None,
    )
    .unwrap();
    mgr.transition_paper(
        "mixed-job",
        &p1.key(),
        PaperLifecycleState::Ready,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    mgr.transition_paper(
        "mixed-job",
        &p2.key(),
        PaperLifecycleState::RacingLanes,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    mgr.transition_paper(
        "mixed-job",
        &p2.key(),
        PaperLifecycleState::NotEntitled,
        None,
        Some("no sub".into()),
        None,
        None,
    )
    .unwrap();
    mgr.transition_paper(
        "mixed-job",
        &p3.key(),
        PaperLifecycleState::RacingLanes,
        None,
        None,
        None,
        None,
    )
    .unwrap();
    mgr.register_manual_required(
        "mixed-job",
        &p3.key(),
        Some("publisher:wiley"),
        "browser",
        "login",
        "https://onlinelibrary.wiley.com/x",
    )
    .unwrap();
    mgr.transition_paper(
        "mixed-job",
        &p4.key(),
        PaperLifecycleState::Failed,
        None,
        Some("not found".into()),
        None,
        None,
    )
    .unwrap();

    let finalized = mgr.finalize_job("mixed-job").unwrap();
    assert_eq!(finalized.state, JobState::Completed);
    assert_eq!(finalized.total, 4);
    assert_eq!(finalized.ready_count, 1);
    assert_eq!(finalized.failed_count, 1);
    assert_eq!(finalized.manual_required_count, 1);
    assert_eq!(finalized.skipped_count, 1);
    assert_eq!(
        finalized.ready_count
            + finalized.failed_count
            + finalized.manual_required_count
            + finalized.skipped_count,
        finalized.total
    );

    // Reload from SQLite checkpoint to ensure `completed` persisted!
    let reloaded = JobManager::open(&temp.path().join("jm_data"), None).unwrap();
    let persisted = reloaded.get_summary("mixed-job").unwrap();
    assert_eq!(persisted.state, JobState::Completed);
    assert_eq!(persisted.skipped_count, 1);
}

/// FH-02: `sessions --local` must NEVER report `campus_direct_ok: true` when `mode=auto`
/// and WebVPN ticket is expired (`session_valid=false`), and must set `webvpn_expired: true`.
#[test]
fn fh_02_expired_webvpn_reports_honest_status_not_false_green_campus_direct() {
    let temp = TempDir::new().unwrap();
    let ticket_file = temp.path().join("webvpn-cookies.json");
    let cookie = SavedCookie::simple(
        "wengine_vpn_ticketwebvpn_zju_edu_cn",
        "expired-ticket-value",
        Some(".webvpn.zju.edu.cn".into()),
        Some("/".into()),
    );
    save_cookie_file(&ticket_file, std::slice::from_ref(&cookie)).unwrap();

    let mut cfg = Config::default();
    cfg.data_dir = temp.path().to_path_buf();
    cfg.institution_enabled = true;
    cfg.institution_mode = "auto".into();
    cfg.school_id = Some("zju".into());
    cfg.school_name = Some("Zhejiang University".into());
    cfg.webvpn_base = "https://webvpn.zju.edu.cn".into();
    cfg.webvpn_ticket_file = Some(ticket_file);

    // Seed SessionVault with session_valid=Some(false) (matching what a failed probe persists)
    let vault = SessionVault::open(cfg.session_vault_path()).unwrap();
    vault
        .upsert_school_cookies(
            "zju",
            "Zhejiang University",
            "wrd",
            "https://webvpn.zju.edu.cn",
            "webvpn.zju.edu.cn",
            vec![cookie],
            Some(false),
            Some("ticket expired"),
        )
        .unwrap();

    // Fresh InstitutionClient (simulates `paperforge-fetch sessions --local`)
    let inst = InstitutionClient::new(&cfg).unwrap();
    let report = inst.session_status_report(0, 0);
    assert!(report.webvpn_ticket_present);
    assert_eq!(report.webvpn_valid, Some(false));
    assert!(
        report.webvpn_expired,
        "expected webvpn_expired=true: {report:?}"
    );
    assert_eq!(report.webvpn_state, "expired");
    assert_ne!(
        report.campus_direct_ok,
        Some(true),
        "must not falsely report campus_direct_ok=true when WebVPN expired and campus unverified: {report:?}"
    );
    assert_eq!(report.campus_direct_ok, Some(false));

    // Only after a verified campus-direct download succeeds may campus_direct_ok become true
    inst.mark_campus_direct_verified();
    let verified_report = inst.session_status_report(0, 0);
    assert_eq!(verified_report.campus_direct_ok, Some(true));
}

/// FH-06: Read-only `doctor --json` and `sessions --local --json` must NEVER create `./out/`
/// in CWD, and stale `.session-vault.json.*.tmp` files are swept cleanly.
#[test]
fn fh_06_readonly_commands_never_create_out_and_sweep_stale_vault_tmps() {
    let cwd = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    let doctor_out = Command::new(env!("CARGO_BIN_EXE_paperforge-fetch"))
        .current_dir(cwd.path())
        .args(["--no-config", "doctor", "--json"])
        .env("PAPERFORGE_FETCH_DATA_DIR", data.path())
        .env_remove("PAPERFORGE_FETCH_OUTPUT_DIR")
        .output()
        .expect("run doctor");
    assert!(
        doctor_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    assert!(
        !cwd.path().join("out").exists(),
        "read-only doctor created ./out/ in CWD!"
    );

    let sessions_out = Command::new(env!("CARGO_BIN_EXE_paperforge-fetch"))
        .current_dir(cwd.path())
        .args(["--no-config", "sessions", "--local", "--json"])
        .env("PAPERFORGE_FETCH_DATA_DIR", data.path())
        .env_remove("PAPERFORGE_FETCH_OUTPUT_DIR")
        .output()
        .expect("run sessions");
    assert!(
        sessions_out.status.success(),
        "sessions failed: {}",
        String::from_utf8_lossy(&sessions_out.stderr)
    );
    assert!(
        !cwd.path().join("out").exists(),
        "read-only sessions --local created ./out/ in CWD!"
    );

    // Stale `.session-vault.json.*.tmp` cleanup
    let vault_path = data.path().join("session-vault.json");
    let orphan = data
        .path()
        .join(".session-vault.json.12345678-dead-beef.tmp");
    std::fs::write(&orphan, b"partial").unwrap();
    assert!(orphan.is_file());
    sweep_stale_secret_tmps(&vault_path, Duration::ZERO);
    assert!(
        !orphan.exists(),
        "stale .session-vault.json.*.tmp file should be removed"
    );
}

/// FH-08: EuropePMC `<article>` JATS XML with `<ref-list>` nested inside `<sec sec-type="ref-list">`
/// must extract all references (with DOI/PMID/year) and not duplicate an empty References section.
#[test]
fn fh_08_europepmc_article_nested_ref_list_extracts_references() {
    let epmc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<article xml:lang="en" article-type="research-article">
  <front>
    <journal-meta><journal-title-group><journal-title>International Journal of Molecular Sciences</journal-title></journal-title-group></journal-meta>
    <article-meta>
      <article-id pub-id-type="doi">10.3390/ijms22010394</article-id>
      <article-id pub-id-type="pmcid">PMC7794805</article-id>
      <title-group><article-title>Electrical Stimulation of Cartilage Cells</article-title></title-group>
      <pub-date><year>2021</year></pub-date>
      <abstract><p>Electrical stimulation modulates chondrocyte gene expression in vitro.</p></abstract>
    </article-meta>
  </front>
  <body>
    <sec id="sec1"><title>1. Introduction</title><p>Articular cartilage has limited intrinsic repair capacity.</p></sec>
    <sec id="ref-list1" sec-type="ref-list" disp-level="1">
      <title>References</title>
      <sec id="ref-list1_sec2" disp-level="2">
        <ref-list>
          <ref id="B1">
            <label>1.</label>
            <mixed-citation>
              <named-content content-type="citation-string">Hunziker E.B. Cartilage organization. Osteoarthr. Cartil. 2002;10:564-572.</named-content>
              <ext-link xmlns:xlink="http://www.w3.org/1999/xlink" ext-link-type="doi" xlink:href="10.1053/joca.2002.0814"/>
              <ext-link xmlns:xlink="http://www.w3.org/1999/xlink" ext-link-type="pmid" xlink:href="12127837"/>
            </mixed-citation>
          </ref>
          <ref id="B2">
            <label>2.</label>
            <mixed-citation>
              <named-content content-type="citation-string">Fox S.A.J. Cartilage repair. Sports Health 2009;1:461-468.</named-content>
              <ext-link xmlns:xlink="http://www.w3.org/1999/xlink" ext-link-type="doi" xlink:href="10.1177/1941738109350438"/>
            </mixed-citation>
          </ref>
        </ref-list>
      </sec>
    </sec>
  </body>
</article>"#;

    let canonical = extract_canonical_from_jats(epmc_xml, None).unwrap();
    assert_eq!(
        canonical.references.len(),
        2,
        "refs={:?}",
        canonical.references
    );
    assert_eq!(
        canonical.references[0].doi.as_deref(),
        Some("10.1053/joca.2002.0814")
    );
    assert_eq!(canonical.references[0].pmid.as_deref(), Some("12127837"));
    assert_eq!(canonical.references[0].year.as_deref(), Some("2002"));
    assert_eq!(
        canonical.references[1].doi.as_deref(),
        Some("10.1177/1941738109350438")
    );
    assert!(
        canonical
            .sections
            .iter()
            .all(|s| !s.heading.eq_ignore_ascii_case("References")),
        "ref-list wrapper sec must not duplicate as empty body section: {:?}",
        canonical.sections
    );
}

/// FH-09: Expired WebVPN must circuit-break after 1 attempt per run with `auth_expired`
/// (never 4x retries or `config error:`), and challenge cooldown must be <= 15m (not 24h)
/// and cleared on `reload_auth`.
#[tokio::test]
async fn fh_09_webvpn_circuit_breaker_and_short_resettable_cooldown() {
    // 1. Policy cooldown must be short (<= 15 min, NOT 24h = 86400s)
    for pub_id in [
        PublisherId::Elsevier,
        PublisherId::Wiley,
        PublisherId::Springer,
        PublisherId::Rsc,
        PublisherId::Unknown,
    ] {
        let secs = policy_for(pub_id).host_cooldown_on_challenge_secs;
        assert!(
            secs > 0 && secs <= 15 * 60,
            "publisher {pub_id:?} cooldown must be <= 900s (not 86400s), got {secs}s"
        );
    }

    // 2. Mock WebVPN gateway redirecting every request to /login
    let webvpn_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = webvpn_hits.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let hits = hits_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path.starts_with("/https/") || path.starts_with("/login") {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let html = "<html><body><form id=\"login\" name=\"_csrf\">wengine-vpn login</form></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let cookie_file = temp.path().join("webvpn-cookies.json");
    save_cookie_file(
        &cookie_file,
        &[SavedCookie::simple(
            "wengine_vpn_ticket127_0_0_1",
            "expired-ticket-abc",
            None,
            Some("/".into()),
        )],
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.data_dir = temp.path().join("data");
    cfg.output_dir = temp.path().join("out");
    cfg.openalex_api_base = base.clone();
    cfg.unpaywall_base = base.clone();
    cfg.europepmc_base = base.clone();
    cfg.ncbi_pmc_base = format!("{base}/idconv");
    cfg.ncbi_eutils_base = format!("{base}/eutils");
    cfg.institution_enabled = true;
    cfg.institution_mode = "webvpn".into();
    cfg.webvpn_base = base.clone();
    cfg.webvpn_kind = "wrd".into();
    cfg.webvpn_ticket_file = Some(cookie_file);
    cfg.host_min_interval = Duration::ZERO;
    cfg.publisher_direct_enabled = false;

    let fetcher = Fetcher::new(cfg).unwrap();
    // Wiley DOI generates multiple WebVPN candidates (landing + pdf + pdfdirect),
    // yet expired WebVPN must circuit-break after 1 network attempt!
    let paper1 = PaperRef::parse_input("10.1002/bit.27287").unwrap();
    let res1 = fetcher.fetch_paper(paper1, "job-wv-1").await;
    assert_eq!(
        webvpn_hits.load(Ordering::SeqCst),
        1,
        "expired WebVPN must hit gateway at most ONCE per DOI/run, hits={}",
        webvpn_hits.load(Ordering::SeqCst)
    );
    assert!(
        !res1
            .message
            .as_deref()
            .unwrap_or("")
            .contains("config error:"),
        "expired WebVPN must not emit misleading `config error:`: {:?}",
        res1.message
    );
    assert!(
        res1.source_failures
            .iter()
            .any(|f| f.error_type == "auth_expired"),
        "expected auth_expired failure category: {:?}",
        res1.source_failures
    );

    // Second DOI in the same run must make ZERO additional WebVPN gateway calls!
    let paper2 = PaperRef::parse_input("10.1002/adma.202401009").unwrap();
    let res2 = fetcher.fetch_paper(paper2, "job-wv-2").await;
    assert_eq!(
        webvpn_hits.load(Ordering::SeqCst),
        1,
        "second DOI must remain circuit-broken with 0 extra WebVPN calls"
    );
    assert_eq!(res2.status, OutcomeStatus::NeedsLogin);
    assert!(
        !res2
            .message
            .as_deref()
            .unwrap_or("")
            .contains("config error:"),
        "second DOI must not emit `config error:`: {:?}",
        res2.message
    );

    // 3. reload_auth clears host cooldowns in ledger
    fetcher
        .ledger()
        .set_cooldown(
            "onlinelibrary.wiley.com",
            paperforge_fetch::router::cooldown_deadline_secs(600),
            "challenge",
        )
        .unwrap();
    assert!(fetcher
        .ledger()
        .get_cooldown("onlinelibrary.wiley.com")
        .unwrap()
        .is_some());
    let _ = fetcher.reload_auth().await;
    assert!(
        fetcher
            .ledger()
            .get_cooldown("onlinelibrary.wiley.com")
            .unwrap()
            .is_none(),
        "reload_auth must clear stale host cooldowns"
    );

    server.abort();
}

/// FH-10: `render_journal_pdf_to_path` reports actual `--out` basename in `filename`,
/// and masthead separates long journal names from `ORIGINAL ARTICLE` with `·` + spaces.
#[tokio::test]
async fn fh_10_render_pdf_custom_filename_and_header_separator() {
    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<article>
  <front>
    <journal-meta>
      <journal-title-group><journal-title>Biotechnology and Bioengineering</journal-title></journal-title-group>
    </journal-meta>
    <article-meta>
      <article-id pub-id-type="doi">10.1002/bit.27287</article-id>
      <title-group><article-title>Bioreactor Electrical Conditioning of Chondrocytes</article-title></title-group>
      <pub-date><year>2021</year></pub-date>
      <abstract><p>Electrical conditioning enhances extracellular matrix synthesis in engineered cartilage constructs.</p></abstract>
    </article-meta>
  </front>
  <body>
    <sec><title>Introduction</title><p>Engineered cartilage tissues require biophysical stimuli to mature.</p></sec>
  </body>
</article>"#;

    let canonical = extract_canonical_from_jats(xml, None).unwrap();
    let temp = TempDir::new().unwrap();
    let custom_out = temp.path().join("ml2_rerendered.pdf");
    let rendered = render_journal_pdf_to_path(&canonical, &custom_out, None)
        .await
        .unwrap();
    assert_eq!(rendered.filename, "ml2_rerendered.pdf");
    assert!(custom_out.is_file());

    let pdf_bytes = synthesize_pdf_from_canonical(&canonical).unwrap();
    let tmp_pdf = temp.path().join("header_check.pdf");
    std::fs::write(&tmp_pdf, &pdf_bytes).unwrap();
    let text = pdf_extract::extract_text(&tmp_pdf).unwrap();
    assert!(
        !text.contains("BIOENGINEERINGORIGINAL"),
        "journal name and ORIGINAL ARTICLE must not concatenate without separator: {text}"
    );
    assert!(
        text.contains("BIOTECHNOLOGY AND BIOENGINEERING") && text.contains("ORIGINAL ARTICLE"),
        "expected journal name and ORIGINAL ARTICLE in masthead: {text}"
    );
    // Verify WinAnsi middle dot separator is present in raw stream
    let stream_text = String::from_utf8_lossy(&pdf_bytes);
    assert!(
        stream_text.contains("( \\267 ) Tj"),
        "expected WinAnsi middle-dot separator with spaces between journal and ORIGINAL ARTICLE"
    );
    // Keep Candidate/Format/RouteCost/Version used check clean
    let _ = (
        Format::Pdf,
        RouteCost::Free,
        Version::Published,
        Candidate {
            provider: ProviderId::OpenAlex,
            url: String::new(),
            version: None,
            format: Format::Pdf,
            priority: 0,
            route_cost: RouteCost::Free,
        },
    );
}
