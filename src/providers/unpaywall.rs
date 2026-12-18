use crate::domain::{Candidate, Format, ProviderContext, ProviderId, Version};
use crate::error::Result;

const HOST: &str = "api.unpaywall.org";

/// Resolve Unpaywall OA candidates. Requires a configured contact email and `paper.doi`.
pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    let Some(email) = &ctx.config.unpaywall_email else {
        return Ok(vec![]);
    };
    let Some(doi) = &paper.doi else {
        return Ok(vec![]);
    };
    let encoded_email: String = url::form_urlencoded::byte_serialize(email.as_bytes()).collect();
    let base = ctx.config.unpaywall_base.trim_end_matches('/');
    let url = format!("{base}/v2/{doi}?email={encoded_email}");
    let host = crate::http::host_from_url(&url).unwrap_or_else(|| HOST.to_string());
    let Some(json) =
        super::get_json(&ctx.client, &ctx.limiter, &host, &url, None, "Unpaywall").await?
    else {
        return Ok(vec![]);
    };
    let mut candidates = build_candidates(&json);
    let mut pmcids: Vec<String> = Vec::new();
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

/// Emit deduplicated PDF and landing-page candidates (best first). PDF URLs
/// (`url_for_pdf`) get priority 40; landing pages (`url_for_landing_page`/`url`)
/// get priority 55 and are followed via HTML extraction. Version quality:
/// Published > Accepted > Preprint > Unknown.
fn build_candidates(json: &serde_json::Value) -> Vec<Candidate> {
    let mut ordered: Vec<(url::Url, Version, u8)> = Vec::new();

    let mut push_location = |loc: &serde_json::Value| {
        if let Some(u) = pdf_url_of(loc) {
            ordered.push((u, version_of(loc), 40));
        }
        if let Some(u) = landing_url_of(loc) {
            ordered.push((u, version_of(loc), 55));
        }
    };

    if let Some(best) = json.pointer("/best_oa_location") {
        push_location(best);
    }
    for loc in json
        .pointer("/oa_locations")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        push_location(loc);
    }

    ordered.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| a.1.rank().cmp(&b.1.rank()))
            .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
    });
    let mut seen = std::collections::HashSet::new();
    ordered.retain(|(u, _, _)| seen.insert(u.to_string()));

    ordered
        .into_iter()
        .map(|(u, version, priority)| Candidate {
            provider: ProviderId::Unpaywall,
            url: u.to_string(),
            version: Some(version),
            format: Format::Pdf,
            priority,
            route_cost: crate::domain::RouteCost::Free,
        })
        .collect()
}

fn pdf_url_of(loc: &serde_json::Value) -> Option<url::Url> {
    let raw = loc.get("url_for_pdf").and_then(serde_json::Value::as_str)?;
    super::parse_url(raw)
}

fn landing_url_of(loc: &serde_json::Value) -> Option<url::Url> {
    let raw = loc
        .get("url_for_landing_page")
        .or_else(|| loc.get("url"))
        .and_then(serde_json::Value::as_str)?;
    super::parse_url(raw)
}

fn version_of(loc: &serde_json::Value) -> Version {
    if let Some(version) = loc.get("version").and_then(super::parse_version) {
        return version;
    }
    for key in ["publishedVersion", "acceptedVersion", "submittedVersion"] {
        if loc.get(key).and_then(serde_json::Value::as_bool) == Some(true) {
            return match key {
                "publishedVersion" => Version::Published,
                "acceptedVersion" => Version::Accepted,
                _ => Version::Preprint,
            };
        }
    }
    Version::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn best_plus_locations_deduped() {
        let j = json!({
            "best_oa_location": {
                "url_for_pdf": "https://ex.com/p.pdf",
                "publishedVersion": true
            },
            "oa_locations": [
                { "url_for_pdf": "https://ex.com/p.pdf", "publishedVersion": true },
                { "url_for_pdf": "https://ex.com/other.pdf", "acceptedVersion": true },
                { "url": "https://ex.com/landing" }
            ]
        });
        let c = build_candidates(&j);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].url, "https://ex.com/p.pdf");
        assert_eq!(c[0].version, Some(Version::Published));
        assert_eq!(c[1].url, "https://ex.com/other.pdf");
        assert_eq!(c[1].version, Some(Version::Accepted));
        assert_eq!(c[2].url, "https://ex.com/landing");
        assert_eq!(c[2].priority, 55);
        assert!(c.iter().all(|x| x.provider == ProviderId::Unpaywall));
    }

    #[test]
    fn pdf_field_without_suffix_is_still_candidate_and_landing_added() {
        let j = json!({
            "best_oa_location": {
                "url_for_pdf": "https://ex.com/article",
                "url_for_landing_page": "https://ex.com/article/landing"
            }
        });
        let c = build_candidates(&j);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].url, "https://ex.com/article");
        assert_eq!(c[0].priority, 40);
        assert_eq!(c[1].url, "https://ex.com/article/landing");
        assert_eq!(c[1].priority, 55);
    }
}
