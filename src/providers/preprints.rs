//! Legal OA preprint & repository direct-route providers:
//! - arXiv (`arxiv_id` or `10.48550/arxiv.*` -> direct PDF, zero metadata hop)
//! - bioRxiv / medRxiv (`10.1101/*` -> direct PDF candidate)
//! - DOAJ (Directory of Open Access Journals API for OA fulltext links)
//! - OpenAIRE (optional OA repository graph lookup)
//! - CORE (optional OA repository lookup when `CORE_API_KEY` is configured)

use crate::domain::{Candidate, Format, PaperRef, ProviderContext, ProviderId, RouteCost, Version};
use crate::error::Result;
use std::time::Duration;

const DOAJ_HOST: &str = "doaj.org";
const OPENAIRE_HOST: &str = "api.openaire.eu";
const CORE_HOST: &str = "api.core.ac.uk";

/// Fast zero-network preprint candidate resolution for arXiv and bioRxiv/medRxiv.
pub fn resolve_fast_preprints(paper: &PaperRef) -> Vec<Candidate> {
    let mut out = Vec::new();

    // 1. Explicit arXiv ID or arXiv DataCite DOI (10.48550/arXiv.XXXX.XXXXX)
    if let Some(arxiv_id) = extract_arxiv_id(paper) {
        out.push(Candidate {
            provider: ProviderId::Arxiv,
            url: format!("https://arxiv.org/pdf/{arxiv_id}.pdf"),
            version: Some(Version::Preprint),
            format: Format::Pdf,
            priority: 15,
            route_cost: RouteCost::Free,
        });
    }

    // 2. bioRxiv / medRxiv DOIs (10.1101/...)
    if let Some(doi) = paper.doi.as_deref() {
        let lower = doi.trim().to_ascii_lowercase();
        if lower.starts_with("10.1101/") {
            out.push(Candidate {
                provider: ProviderId::Biorxiv,
                url: format!("https://www.biorxiv.org/content/{doi}.full.pdf"),
                version: Some(Version::Preprint),
                format: Format::Pdf,
                priority: 22,
                route_cost: RouteCost::Free,
            });
            out.push(Candidate {
                provider: ProviderId::Medrxiv,
                url: format!("https://www.medrxiv.org/content/{doi}.full.pdf"),
                version: Some(Version::Preprint),
                format: Format::Pdf,
                priority: 24,
                route_cost: RouteCost::Free,
            });
        }
    }

    out
}

pub fn extract_arxiv_id(paper: &PaperRef) -> Option<String> {
    if let Some(raw) = paper.arxiv_id.as_deref() {
        let trimmed = raw
            .trim()
            .trim_start_matches("arXiv:")
            .trim_start_matches("arxiv:");
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(doi) = paper.doi.as_deref() {
        let lower = doi.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("10.48550/arxiv.") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Query DOAJ (free OA journal directory) for a DOI's fulltext PDF/HTML link.
pub async fn resolve_doaj(paper: &PaperRef, ctx: &ProviderContext) -> Result<Vec<Candidate>> {
    let Some(doi) = paper.doi.as_deref() else {
        return Ok(Vec::new());
    };
    let encoded: String = url::form_urlencoded::byte_serialize(doi.as_bytes()).collect();
    let url = format!("https://{DOAJ_HOST}/api/search/articles/doi:{encoded}");
    let Some(json) = super::get_json_with_interval(
        &ctx.client,
        &ctx.limiter,
        DOAJ_HOST,
        Duration::from_millis(200),
        &url,
        None,
        "DOAJ",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    Ok(extract_doaj_candidates(&json))
}

fn extract_doaj_candidates(json: &serde_json::Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let Some(results) = json.get("results").and_then(serde_json::Value::as_array) else {
        return out;
    };
    for item in results.iter().take(2) {
        let Some(links) = item
            .pointer("/bibjson/link")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for link in links {
            let link_type = link
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let content_type = link
                .get("content_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if link_type != "fulltext" && !content_type.contains("pdf") {
                continue;
            }
            let Some(raw) = link.get("url").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(u) = super::parse_url(raw) else {
                continue;
            };
            let priority =
                if content_type.contains("pdf") || raw.to_ascii_lowercase().contains(".pdf") {
                    32
                } else {
                    56
                };
            out.push(Candidate {
                provider: ProviderId::OpenAlex, // lawful OA directory route
                url: u.to_string(),
                version: Some(Version::Published),
                format: Format::Pdf,
                priority,
                route_cost: RouteCost::Free,
            });
        }
    }
    out
}

/// Query OpenAIRE Graph API for legal OA repository fulltext URLs by DOI.
pub async fn resolve_openaire(paper: &PaperRef, ctx: &ProviderContext) -> Result<Vec<Candidate>> {
    let Some(doi) = paper.doi.as_deref() else {
        return Ok(Vec::new());
    };
    let encoded: String = url::form_urlencoded::byte_serialize(doi.as_bytes()).collect();
    let url =
        format!("https://{OPENAIRE_HOST}/search/publications?doi={encoded}&format=json&size=2");
    let Some(json) = super::get_json_with_interval(
        &ctx.client,
        &ctx.limiter,
        OPENAIRE_HOST,
        Duration::from_millis(250),
        &url,
        None,
        "OpenAIRE",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    Ok(extract_openaire_candidates(&json))
}

fn extract_openaire_candidates(json: &serde_json::Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_urls_from_json(json, &mut |raw| {
        let lower = raw.to_ascii_lowercase();
        if (lower.ends_with(".pdf") || lower.contains("/bitstream/") || lower.contains("/download"))
            && super::parse_url(raw).is_some()
            && seen.insert(raw.to_string())
        {
            out.push(Candidate {
                provider: ProviderId::Core,
                url: raw.to_string(),
                version: Some(Version::Accepted),
                format: Format::Pdf,
                priority: 48,
                route_cost: RouteCost::Free,
            });
        }
    });
    out.truncate(4);
    out
}

/// Query CORE API v3 when `CORE_API_KEY` is configured in the environment.
pub async fn resolve_core(paper: &PaperRef, ctx: &ProviderContext) -> Result<Vec<Candidate>> {
    let Ok(api_key) = std::env::var("CORE_API_KEY") else {
        return Ok(Vec::new());
    };
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Ok(Vec::new());
    }
    let Some(doi) = paper.doi.as_deref() else {
        return Ok(Vec::new());
    };
    let q = format!("doi:\"{doi}\"");
    let encoded: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
    let url = format!("https://{CORE_HOST}/v3/search/works?q={encoded}&limit=2");
    let Some(json) = super::get_json_with_interval(
        &ctx.client,
        &ctx.limiter,
        CORE_HOST,
        Duration::from_millis(250),
        &url,
        Some(api_key),
        "CORE",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    Ok(extract_core_candidates(&json))
}

fn extract_core_candidates(json: &serde_json::Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    let Some(results) = json.get("results").and_then(serde_json::Value::as_array) else {
        return out;
    };
    for item in results.iter().take(2) {
        if let Some(raw) = item.get("downloadUrl").and_then(serde_json::Value::as_str) {
            if let Some(u) = super::parse_url(raw) {
                out.push(Candidate {
                    provider: ProviderId::Core,
                    url: u.to_string(),
                    version: Some(Version::Accepted),
                    format: Format::Pdf,
                    priority: 36,
                    route_cost: RouteCost::Free,
                });
            }
        }
    }
    out
}

fn collect_urls_from_json(value: &serde_json::Value, cb: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::String(s) => {
            if s.starts_with("http://") || s.starts_with("https://") {
                cb(s);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_urls_from_json(v, cb);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_urls_from_json(v, cb);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_arxiv_id_and_datacite_doi() {
        let p1 = PaperRef::parse_input("arxiv:2401.12345").unwrap();
        let c1 = resolve_fast_preprints(&p1);
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].provider, ProviderId::Arxiv);
        assert_eq!(c1[0].url, "https://arxiv.org/pdf/2401.12345.pdf");

        let p2 = PaperRef::parse_input("10.48550/arXiv.2305.00001").unwrap();
        let c2 = resolve_fast_preprints(&p2);
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].url, "https://arxiv.org/pdf/2305.00001.pdf");
    }

    #[test]
    fn resolves_biorxiv_and_medrxiv_candidates() {
        let p = PaperRef::parse_input("10.1101/2024.01.01.123456").unwrap();
        let c = resolve_fast_preprints(&p);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].provider, ProviderId::Biorxiv);
        assert_eq!(c[1].provider, ProviderId::Medrxiv);
    }

    #[test]
    fn extracts_doaj_and_core_candidates() {
        let doaj = json!({
            "results": [{
                "bibjson": {
                    "link": [{
                        "type": "fulltext",
                        "content_type": "PDF",
                        "url": "https://journal.example.org/paper.pdf"
                    }]
                }
            }]
        });
        let dc = extract_doaj_candidates(&doaj);
        assert_eq!(dc.len(), 1);
        assert_eq!(dc[0].url, "https://journal.example.org/paper.pdf");

        let core = json!({
            "results": [{ "downloadUrl": "https://core.ac.uk/download/pdf/12345.pdf" }]
        });
        let cc = extract_core_candidates(&core);
        assert_eq!(cc.len(), 1);
        assert_eq!(cc[0].provider, ProviderId::Core);
    }
}
