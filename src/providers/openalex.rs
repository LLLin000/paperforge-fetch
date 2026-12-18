use crate::domain::{Candidate, Format, ProviderContext, ProviderId, RouteCost};
use crate::error::Result;

const HOST: &str = "api.openalex.org";

/// Resolve OpenAlex OA candidates for a paper. Requires `paper.doi`.
pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    let Some(doi) = &paper.doi else {
        return Ok(vec![]);
    };
    let base = ctx.config.openalex_api_base.trim_end_matches('/');
    let url = format!("{base}/works/https://doi.org/{doi}");
    let host = crate::http::host_from_url(&url).unwrap_or_else(|| HOST.to_string());
    let Some(json) = super::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlex",
    )
    .await?
    else {
        return Ok(vec![]);
    };
    let mut candidates = build_candidates(&json, ctx.config.openalex_api_key.as_deref());
    let mut pmcids: Vec<String> = Vec::new();
    if let Some(pmcid) = pmcid_from_openalex(&json) {
        pmcids.push(pmcid);
    }
    for c in &candidates {
        if let Some(pmcid) = crate::providers::publishers::extract_pmcid_from_url(&c.url) {
            if !pmcids.contains(&pmcid) {
                pmcids.push(pmcid);
            }
        }
    }
    for pmcid in pmcids {
        if let Some(candidate) = crate::providers::ncbi_pmc::candidate_for_pmcid(&pmcid, ctx) {
            if !candidates.iter().any(|c| c.url == candidate.url) {
                candidates.push(candidate);
            }
        }
    }
    Ok(candidates)
}

fn pmcid_from_openalex(json: &serde_json::Value) -> Option<String> {
    let raw = json
        .pointer("/ids/pmcid")
        .and_then(serde_json::Value::as_str)?;
    let tail = raw
        .trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    let digits = tail
        .strip_prefix("PMC")
        .or_else(|| tail.strip_prefix("pmc"))
        .unwrap_or(tail);
    if digits.chars().all(|c| c.is_ascii_digit()) && !digits.is_empty() {
        Some(format!("PMC{digits}"))
    } else {
        None
    }
}

/// Build candidates from an OpenAlex works/DOI JSON response.
/// When an API key is configured, `api_key` is appended to the `has_content.pdf` route URL
/// if not already present (required for full-text download from OpenAlex content API).
fn build_candidates(json: &serde_json::Value, api_key: Option<&str>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    let version = json
        .pointer("/best_oa_location/version")
        .and_then(super::parse_version);

    if api_key.is_some()
        && json
            .pointer("/has_content/pdf")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        && json
            .pointer("/content_urls/pdf")
            .and_then(serde_json::Value::as_str)
            .is_some()
    {
        if let Ok(mut u) = url::Url::parse(
            json.pointer("/content_urls/pdf")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        ) {
            if matches!(u.scheme(), "http" | "https") {
                if let Some(key) = api_key {
                    let has_api_key = u.query_pairs().any(|(k, _)| k == "api_key");
                    if !has_api_key {
                        u.query_pairs_mut().append_pair("api_key", key);
                    }
                }
                let s = u.to_string();
                if !seen.iter().any(|x| x == &s) {
                    seen.push(s.clone());
                    out.push(Candidate {
                        provider: ProviderId::OpenAlex,
                        url: s,
                        version,
                        format: Format::Pdf,
                        priority: 10,
                        route_cost: RouteCost::Metered,
                    });
                }
            }
        }
    }

    let pdf_raw = json
        .pointer("/best_oa_location/pdf_url")
        .or_else(|| json.pointer("/best_oa_location/url_for_pdf"))
        .and_then(serde_json::Value::as_str);
    if let Some(s) = pdf_raw {
        if let Ok(u) = url::Url::parse(s) {
            if matches!(u.scheme(), "http" | "https") && !seen.iter().any(|x| x == &u.to_string()) {
                seen.push(u.to_string());
                out.push(Candidate {
                    provider: ProviderId::OpenAlex,
                    url: u.to_string(),
                    version,
                    format: Format::Pdf,
                    priority: 20,
                    route_cost: RouteCost::Free,
                });
            }
        }
    }

    let is_oa = json
        .pointer("/best_oa_location/is_oa")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let landing_raw = json
        .pointer("/best_oa_location/landing_page_url")
        .or_else(|| json.pointer("/best_oa_location/url_for_landing_page"))
        .or_else(|| json.pointer("/open_access/oa_url"))
        .and_then(serde_json::Value::as_str);
    if is_oa {
        if let Some(s) = landing_raw {
            if let Ok(u) = url::Url::parse(s) {
                if matches!(u.scheme(), "http" | "https")
                    && !seen.iter().any(|x| x == &u.to_string())
                {
                    seen.push(u.to_string());
                    out.push(Candidate {
                        provider: ProviderId::OpenAlex,
                        url: u.to_string(),
                        version,
                        format: Format::Pdf,
                        priority: 55,
                        route_cost: RouteCost::Free,
                    });
                }
            }
        }
    }

    // OpenAlex can expose several OA copies in `locations` (repository,
    // preprint, publisher); `best_oa_location` is often only a landing page
    // or a blocked host, while another location carries a direct PDF.
    if let Some(locations) = json
        .pointer("/locations")
        .and_then(serde_json::Value::as_array)
    {
        for loc in locations {
            if loc.get("is_oa").and_then(serde_json::Value::as_bool) == Some(false) {
                continue;
            }
            let loc_version = loc
                .get("version")
                .and_then(super::parse_version)
                .or(version);
            for (field, priority) in [
                ("pdf_url", 20u8),
                ("url_for_pdf", 20u8),
                ("landing_page_url", 55u8),
                ("url_for_landing_page", 55u8),
            ] {
                let Some(raw) = loc.get(field).and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let Ok(u) = url::Url::parse(raw) else {
                    continue;
                };
                if !matches!(u.scheme(), "http" | "https")
                    || seen.iter().any(|x| x == &u.to_string())
                {
                    continue;
                }
                seen.push(u.to_string());
                out.push(Candidate {
                    provider: ProviderId::OpenAlex,
                    url: u.to_string(),
                    version: loc_version,
                    format: Format::Pdf,
                    priority,
                    route_cost: RouteCost::Free,
                });
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Version;
    use serde_json::json;

    #[test]
    fn candidates_from_openalex_json() {
        let j = json!({
            "has_content": { "pdf": true },
            "content_urls": { "pdf": "https://content.openalex.org/x.pdf" },
            "best_oa_location": {
                "url_for_pdf": "https://example.com/full.pdf",
                "version": "publishedVersion"
            }
        });
        let c = build_candidates(&j, Some("k1"));
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].url, "https://content.openalex.org/x.pdf?api_key=k1");
        assert_eq!(c[0].priority, 10);
        assert_eq!(c[0].route_cost, RouteCost::Metered);
        assert!(c[0].version == Some(Version::Published));
        assert_eq!(c[1].url, "https://example.com/full.pdf");
        assert_eq!(c[1].priority, 20);
        assert_eq!(c[1].route_cost, RouteCost::Free);
    }

    #[test]
    fn content_candidate_requires_api_key() {
        let j = json!({
            "has_content": { "pdf": true },
            "content_urls": { "pdf": "https://content.openalex.org/x.pdf" }
        });
        assert!(build_candidates(&j, None).is_empty());
    }

    #[test]
    fn api_key_appended_once() {
        let j = json!({
            "has_content": { "pdf": true },
            "content_urls": { "pdf": "https://content.openalex.org/x.pdf" }
        });
        let c = build_candidates(&j, Some("k1"));
        assert_eq!(c[0].url, "https://content.openalex.org/x.pdf?api_key=k1");
    }

    #[test]
    fn duplicate_urls_deduped() {
        let j = json!({
            "has_content": { "pdf": true },
            "content_urls": { "pdf": "https://example.com/a.pdf" },
            "best_oa_location": { "url_for_pdf": "https://example.com/a.pdf" }
        });
        let c = build_candidates(&j, None);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].priority, 20);
    }

    #[test]
    fn no_pdf_flags_yield_empty() {
        let j =
            json!({ "has_content": { "pdf": false }, "open_access": { "oa_status": "closed" } });
        assert!(build_candidates(&j, None).is_empty());
    }

    #[test]
    fn extracts_pmcid_from_openalex_ids() {
        let j = json!({
            "ids": { "pmcid": "https://www.ncbi.nlm.nih.gov/pmc/articles/3262185" }
        });
        assert_eq!(pmcid_from_openalex(&j).as_deref(), Some("PMC3262185"));
        assert_eq!(
            pmcid_from_openalex(&json!({"ids": {"pmcid": "PMC6900168"}})).as_deref(),
            Some("PMC6900168")
        );
        assert_eq!(pmcid_from_openalex(&json!({"ids": {}})), None);
    }

    #[test]
    fn collects_all_oa_locations() {
        let j = json!({
            "best_oa_location": { "landing_page_url": "https://example.org/record" },
            "locations": [
                { "is_oa": true, "pdf_url": "https://repo.example.org/a.pdf", "version": "acceptedVersion" },
                { "is_oa": false, "pdf_url": "https://publisher.example.org/paid.pdf" }
            ]
        });
        let c = build_candidates(&j, None);
        assert!(c.iter().any(|x| x.url == "https://repo.example.org/a.pdf"));
        assert!(c.iter().all(|x| !x.url.contains("paid.pdf")));
        assert!(c.iter().any(|x| x.url == "https://example.org/record"));
    }

    #[test]
    fn real_openalex_pdf_url_and_landing_page_fields() {
        let j = json!({
            "open_access": { "is_oa": true },
            "best_oa_location": {
                "is_oa": true,
                "pdf_url": "https://repo.example.org/full.pdf",
                "landing_page_url": "https://repo.example.org/record/1"
            }
        });
        let c = build_candidates(&j, None);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].url, "https://repo.example.org/full.pdf");
        assert_eq!(c[0].priority, 20);
        assert_eq!(c[1].url, "https://repo.example.org/record/1");
        assert_eq!(c[1].priority, 55);
    }
}
