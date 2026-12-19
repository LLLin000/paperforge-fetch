use flate2::write::DeflateEncoder;
use flate2::Compression;
use paperforge_fetch::config::Config;
use paperforge_fetch::domain::{PaperRef, ProviderContext};
use paperforge_fetch::export::{
    build_batch_report, export_batch_report_csv, export_batch_report_json, export_citations,
    format_paper_filename, CitationFormat, CitationRecord, PaperNamingMetadata,
};
use paperforge_fetch::input_parser::{
    batch_to_paper_refs, normalize_doi, parse_bytes, parse_text, InputFormat,
};
use paperforge_fetch::ratelimit::RateLimiters;
use paperforge_fetch::search::{
    federated_search_with_endpoints, resolve_batch_metadata_with_endpoints, AvailabilityHint,
    SearchEndpoints, SearchQuery, SearchSort, SearchSource,
};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MockSearchServer {
    addr: std::net::SocketAddr,
    openalex_batch_calls: Arc<AtomicUsize>,
    _task: tokio::task::JoinHandle<()>,
}

impl MockSearchServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let oa_batch = Arc::new(AtomicUsize::new(0));
        let oa_batch_c = oa_batch.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let oa_batch_t = oa_batch_c.clone();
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
                    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
                    let base = format!("http://{addr}");

                    let (status, ctype, body): (&str, &str, Vec<u8>) = if path == "/openalex/works"
                    {
                        if query_str.contains("filter=doi%3A") || query_str.contains("filter=doi:")
                        {
                            oa_batch_t.fetch_add(1, Ordering::SeqCst);
                            let mut results = Vec::new();
                            for i in 0..50 {
                                let doi = format!("10.1000/batch.{i:03}");
                                results.push(serde_json::json!({
                                    "doi": format!("https://doi.org/{doi}"),
                                    "display_name": format!("Bulk Prefetch Study {i}"),
                                    "publication_year": 2024,
                                    "cited_by_count": 10 + i,
                                    "ids": { "pmcid": format!("https://pmc.ncbi.nlm.nih.gov/articles/PMC90{i:03}/") },
                                    "open_access": { "is_oa": true, "oa_url": format!("{base}/pdf/{i}.pdf") },
                                    "best_oa_location": { "url_for_pdf": format!("{base}/pdf/{i}.pdf"), "publishedVersion": true },
                                    "oa_locations": []
                                }));
                            }
                            let json =
                                serde_json::json!({ "meta": { "count": 50 }, "results": results });
                            ("200 OK", "application/json", json.to_string().into_bytes())
                        } else {
                            let json = serde_json::json!({
                                "meta": { "count": 2 },
                                "results": [
                                    {
                                        "doi": "https://doi.org/10.1000/shared.oa",
                                        "display_name": "Rotator Cuff Tear Repair Outcomes",
                                        "publication_year": 2024,
                                        "cited_by_count": 42,
                                        "authorships": [{ "author": { "display_name": "Alice Smith" } }],
                                        "open_access": { "is_oa": true, "oa_url": format!("{base}/oa.pdf") },
                                        "best_oa_location": { "url_for_pdf": format!("{base}/oa.pdf"), "publishedVersion": true },
                                        "oa_locations": []
                                    },
                                    {
                                        "doi": "https://doi.org/10.1000/oa.only",
                                        "display_name": "Tendon Healing Biomaterials",
                                        "publication_year": 2023,
                                        "cited_by_count": 15,
                                        "open_access": { "is_oa": true, "oa_url": format!("{base}/tendon.pdf") },
                                        "best_oa_location": { "url_for_pdf": format!("{base}/tendon.pdf") },
                                        "oa_locations": []
                                    }
                                ]
                            });
                            ("200 OK", "application/json", json.to_string().into_bytes())
                        }
                    } else if path == "/crossref/works" {
                        let json = serde_json::json!({
                            "message": {
                                "total-results": 2,
                                "items": [
                                    {
                                        "DOI": "10.1000/shared.oa",
                                        "title": ["Rotator Cuff Tear Repair Outcomes"],
                                        "author": [{ "given": "Alice", "family": "Smith" }, { "given": "Bob", "family": "Lee" }],
                                        "is-referenced-by-count": 55,
                                        "issued": { "date-parts": [[2024]] },
                                        "container-title": ["Journal of Shoulder Research"]
                                    },
                                    {
                                        "DOI": "10.1000/closed.cr",
                                        "title": ["Closed Institutional Shoulder Trial"],
                                        "is-referenced-by-count": 5,
                                        "issued": { "date-parts": [[2022]] },
                                        "container-title": ["Closed Journal"]
                                    }
                                ]
                            }
                        });
                        ("200 OK", "application/json", json.to_string().into_bytes())
                    } else if path == "/epmc/search" {
                        let json = serde_json::json!({
                            "hitCount": 1,
                            "resultList": {
                                "result": [
                                    {
                                        "doi": "10.1000/shared.oa",
                                        "pmid": "39990001",
                                        "pmcid": "PMC9990001",
                                        "title": "Rotator Cuff Tear Repair Outcomes",
                                        "pubYear": "2024",
                                        "isOpenAccess": "Y",
                                        "inEPMC": "Y",
                                        "hasPDF": "Y"
                                    }
                                ]
                            }
                        });
                        ("200 OK", "application/json", json.to_string().into_bytes())
                    } else if path == "/arxiv" {
                        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
  <opensearch:totalResults>1</opensearch:totalResults>
  <entry>
    <id>http://arxiv.org/abs/2401.12345v1</id>
    <updated>2024-02-01T00:00:00Z</updated>
    <published>2024-02-01T00:00:00Z</published>
    <title>Rotator Cuff MRI Segmentation Preprint</title>
    <summary>Preprint abstract.</summary>
    <author><name>Carol Zhang</name></author>
    <link href="http://arxiv.org/pdf/2401.12345v1" rel="related" title="pdf" type="application/pdf"/>
  </entry>
</feed>"#;
                        ("200 OK", "application/atom+xml", atom.as_bytes().to_vec())
                    } else {
                        ("404 Not Found", "text/plain", b"not found".to_vec())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            openalex_batch_calls: oa_batch,
            _task: task,
        }
    }

    fn endpoints(&self) -> SearchEndpoints {
        let base = format!("http://{}", self.addr);
        SearchEndpoints {
            openalex_base: format!("{base}/openalex"),
            crossref_base: format!("{base}/crossref"),
            ncbi_eutils_base: format!("{base}/eutils"),
            europepmc_base: format!("{base}/epmc"),
            arxiv_base: format!("{base}/arxiv"),
            semantic_scholar_base: format!("{base}/s2"),
            ncbi_api_key: None,
            semantic_scholar_api_key: None,
        }
    }
}

fn build_minimal_xlsx(rows: &[Vec<&str>]) -> Vec<u8> {
    let mut sheet_rows = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        let row_num = r_idx + 1;
        sheet_rows.push_str(&format!("<row r=\"{row_num}\">"));
        for (c_idx, val) in row.iter().enumerate() {
            let col = (b'A' + c_idx as u8) as char;
            let escaped = val
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            sheet_rows.push_str(&format!(
                "<c r=\"{col}{row_num}\" t=\"inlineStr\"><is><t>{escaped}</t></is></c>"
            ));
        }
        sheet_rows.push_str("</row>");
    }
    let sheet_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{sheet_rows}</sheetData></worksheet>"#
    );
    let content_types = r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>"#;

    let entries = [
        ("[Content_Types].xml", content_types.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
    ];

    // Minimal valid ZIP archive using DEFLATE (method 8)
    let mut zip = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = zip.len() as u32;
        let crc = crc32(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        let comp = enc.finish().unwrap();

        // Local file header
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes()); // deflate
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name.as_bytes());
        zip.extend_from_slice(&comp);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = zip.len() as u32;
    let cd_size = central.len() as u32;
    zip.extend_from_slice(&central);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    zip.extend_from_slice(&cd_size.to_le_bytes());
    zip.extend_from_slice(&cd_offset.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[tokio::test]
async fn federated_search_deduplicates_and_fuses_across_sources() {
    let server = MockSearchServer::start().await;
    let ep = server.endpoints();
    let cfg = Config::default();
    let ctx = ProviderContext {
        client: paperforge_fetch::http::build_client().unwrap(),
        config: Arc::new(cfg),
        limiter: Arc::new(RateLimiters::new(8, 8, Duration::ZERO)),
    };

    let query = SearchQuery {
        query: "rotator cuff".into(),
        sources: vec![
            SearchSource::OpenAlex,
            SearchSource::Crossref,
            SearchSource::EuropePmc,
            SearchSource::Arxiv,
        ],
        limit: 20,
        sort: SearchSort::Citations,
        ..Default::default()
    };

    let resp = federated_search_with_endpoints(&query, &ctx, &ep)
        .await
        .expect("federated search");
    assert_eq!(resp.source_stats.len(), 4);
    assert!(resp.source_stats.iter().all(|s| s.ok));

    // `10.1000/shared.oa` appeared in OpenAlex + Crossref + EuropePMC -> fused into 1 hit!
    let shared: Vec<_> = resp
        .hits
        .iter()
        .filter(|h| h.doi.as_deref() == Some("10.1000/shared.oa"))
        .collect();
    assert_eq!(shared.len(), 1, "expected 1 fused hit, got {:?}", resp.hits);
    let fused = shared[0];
    assert_eq!(fused.pmid.as_deref(), Some("39990001"));
    assert_eq!(fused.pmcid.as_deref(), Some("PMC9990001"));
    assert_eq!(fused.citation_count, Some(55)); // max across OpenAlex(42) & Crossref(55)
    assert_eq!(fused.authors.len(), 2);
    assert_eq!(fused.availability, AvailabilityHint::OaPdf);
    assert!(fused.sources.contains(&SearchSource::OpenAlex));
    assert!(fused.sources.contains(&SearchSource::Crossref));
    assert!(fused.sources.contains(&SearchSource::EuropePmc));

    // Citations sort: 55 -> 15 -> 5 -> None
    assert_eq!(resp.hits[0].doi.as_deref(), Some("10.1000/shared.oa"));
    assert!(resp
        .hits
        .iter()
        .any(|h| h.arxiv_id.as_deref() == Some("2401.12345v1")));
}

#[tokio::test]
async fn bulk_metadata_resolves_50_dois_in_one_openalex_call() {
    let server = MockSearchServer::start().await;
    let ep = server.endpoints();
    let cfg = Config::default();
    let ctx = ProviderContext {
        client: paperforge_fetch::http::build_client().unwrap(),
        config: Arc::new(cfg),
        limiter: Arc::new(RateLimiters::new(8, 8, Duration::ZERO)),
    };

    let papers: Vec<PaperRef> = (0..50)
        .map(|i| PaperRef::parse_input(&format!("10.1000/batch.{i:03}")).unwrap())
        .collect();
    let resolved = resolve_batch_metadata_with_endpoints(&papers, &ctx, &ep)
        .await
        .expect("bulk metadata");

    assert_eq!(resolved.len(), 50);
    assert_eq!(
        server.openalex_batch_calls.load(Ordering::SeqCst),
        1,
        "50 DOIs must resolve in ONE single OpenAlex filter call"
    );
    assert!(resolved.iter().all(|m| m.is_oa && m.oa_pdf_url.is_some()));
    assert!(resolved
        .iter()
        .all(|m| m.candidates.iter().any(|c| c.url.ends_with(".pdf"))));
}

#[test]
fn universal_input_parser_handles_all_formats_and_chinese_dois() {
    // Chinese full-width DOI normalization
    assert_eq!(
        normalize_doi("ｄｏｉ：１０．１００７／ｓ１１９１４－０１７－０３８４－ｘ。").as_deref(),
        Some("10.1007/s11914-017-0384-x")
    );

    // Mixed reference list + URLs + PMID/PMCID/arXiv
    let mixed = "\
10.1007/s11914-017-0384-x
https://pmc.ncbi.nlm.nih.gov/articles/PMC9990001/
PMID: 39990001
arXiv:2401.12345
Smith J (2024). Rotator cuff repair outcomes without explicit ID. J Shoulder.
";
    let parsed_mixed = parse_text(mixed);
    assert_eq!(parsed_mixed.items.len(), 5);
    let refs = batch_to_paper_refs(&parsed_mixed);
    assert_eq!(refs[0].doi.as_deref(), Some("10.1007/s11914-017-0384-x"));
    assert_eq!(refs[1].pmcid.as_deref(), Some("PMC9990001"));
    assert_eq!(refs[2].pmid.as_deref(), Some("39990001"));
    assert_eq!(refs[3].arxiv_id.as_deref(), Some("2401.12345"));
    assert!(parsed_mixed.items[4].needs_metadata_resolution);

    // BibTeX
    let bib = r#"
@article{smith2024rotator,
  title = {Rotator Cuff Repair Trial},
  author = {Smith, Alice and Lee, Bob},
  year = {2024},
  journal = {Sports Med},
  doi = {10.1016/j.surge.2017.04.004}
}
"#;
    let parsed_bib = parse_text(bib);
    assert_eq!(parsed_bib.detected_format, InputFormat::Bibtex);
    assert_eq!(parsed_bib.items.len(), 1);
    assert_eq!(
        parsed_bib.items[0].doi.as_deref(),
        Some("10.1016/j.surge.2017.04.004")
    );
    assert_eq!(parsed_bib.items[0].year, Some(2024));

    // RIS
    let ris = "TY  - JOUR\nTI  - RIS Study Title\nAU  - Doe, Jane\nPY  - 2023\nDO  - 10.1097/jsa.0b013e3181a3d625\nER  - \n";
    let parsed_ris = parse_text(ris);
    assert_eq!(parsed_ris.detected_format, InputFormat::Ris);
    assert_eq!(
        parsed_ris.items[0].doi.as_deref(),
        Some("10.1097/jsa.0b013e3181a3d625")
    );

    // CSV & TSV
    let csv = "doi,title,year\n10.1002/jor.24075,Wiley Study,2021\n";
    let parsed_csv = parse_bytes(Some("refs.csv"), csv.as_bytes()).unwrap();
    assert_eq!(parsed_csv.detected_format, InputFormat::Csv);
    assert_eq!(
        parsed_csv.items[0].doi.as_deref(),
        Some("10.1002/jor.24075")
    );

    let tsv = "doi\ttitle\tyear\n10.1302/0301-620x.91b12.22370\tBone Joint Study\t2020\n";
    let parsed_tsv = parse_bytes(Some("refs.tsv"), tsv.as_bytes()).unwrap();
    assert_eq!(parsed_tsv.detected_format, InputFormat::Tsv);
    assert_eq!(
        parsed_tsv.items[0].doi.as_deref(),
        Some("10.1302/0301-620x.91b12.22370")
    );

    // Pure-Rust XLSX
    let xlsx = build_minimal_xlsx(&[
        vec!["doi", "title", "year"],
        vec!["10.3390/ijms19030826", "XLSX MDPI Study", "2018"],
    ]);
    let parsed_xlsx = parse_bytes(Some("papers.xlsx"), &xlsx).unwrap();
    assert_eq!(parsed_xlsx.detected_format, InputFormat::Xlsx);
    assert_eq!(parsed_xlsx.items.len(), 1);
    assert_eq!(
        parsed_xlsx.items[0].doi.as_deref(),
        Some("10.3390/ijms19030826")
    );
    assert_eq!(parsed_xlsx.items[0].year, Some(2018));
}

#[test]
fn tidy_naming_and_multi_format_citation_export() {
    let meta = PaperNamingMetadata {
        doi: Some("10.1007/s11914-017-0384-x".into()),
        title: Some("Rotator Cuff: Healing & Rehabilitation?".into()),
        authors: vec!["Alice Smith".into()],
        year: Some(2024),
        ..Default::default()
    };
    let name = format_paper_filename(None, &meta, "pdf");
    assert!(name.ends_with(".pdf"));
    assert!(name.contains("2024"));
    assert!(name.contains("10.1007_s11914-017-0384-x"));
    assert!(!name.contains(':'));
    assert!(!name.contains('?'));

    let records = vec![CitationRecord {
        doi: Some("10.1007/s11914-017-0384-x".into()),
        title: "Rotator Cuff Healing".into(),
        authors: vec!["Alice Smith".into(), "Bob Lee".into()],
        year: Some(2024),
        journal: Some("Current Osteoporosis Reports".into()),
        ..Default::default()
    }];

    let bib = export_citations(&records, CitationFormat::Bibtex);
    assert!(bib.contains("@article{") && bib.contains("10.1007/s11914-017-0384-x"));
    let ris = export_citations(&records, CitationFormat::Ris);
    assert!(ris.contains("TY  - JOUR") && ris.contains("DO  - 10.1007/s11914-017-0384-x"));
    let csl = export_citations(&records, CitationFormat::CslJson);
    assert!(csl.contains("\"DOI\": \"10.1007/s11914-017-0384-x\""));
    let enw = export_citations(&records, CitationFormat::Endnote);
    assert!(enw.contains("%0 Journal Article") && enw.contains("%R 10.1007/s11914-017-0384-x"));

    let mut r1 =
        paperforge_fetch::PaperResult::new(&PaperRef::parse_input("10.1016/j.ne").unwrap());
    r1.status = paperforge_fetch::OutcomeStatus::NotEntitled;
    r1.message = Some("no institutional subscription".into());
    let report = build_batch_report(&[r1]);
    let report_json = export_batch_report_json(&report).unwrap();
    let report_csv = export_batch_report_csv(&report);
    assert!(report_json.contains("NOT_ENTITLED"));
    assert!(report_csv.contains("10.1016/j.ne"));
}
