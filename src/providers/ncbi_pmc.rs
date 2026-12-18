//! NCBI PMC fallback: resolve DOI/PMID/PMCID -> PMCID via NCBI ID Converter
//! and return a PMC full-text JATS XML fetch candidate.
//!
//! PMC's direct PDF endpoints now return a proof-of-work HTML page, so the
//! reliable programmatic path is NCBI E-utilities `efetch` XML (verified as
//! JATS XML, not as a PDF).

use crate::domain::{Candidate, Format, ProviderContext, ProviderId, RouteCost, Version};
use crate::error::{FetchError, Result};
use std::time::Duration;

const IDCONV_HOST: &str = "pmc.ncbi.nlm.nih.gov";
const NCBI_INTERVAL: Duration = Duration::from_millis(350);

pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    let pmcid = if let Some(pmcid) = &paper.pmcid {
        normalize_pmcid(pmcid)
    } else {
        resolve_pmcid(paper, ctx).await?
    };
    Ok(pmcid
        .and_then(|pmcid| candidate_for_pmcid(&pmcid, ctx))
        .into_iter()
        .collect())
}

async fn resolve_pmcid(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Option<String>> {
    let id = if let Some(doi) = &paper.doi {
        doi.as_str()
    } else if let Some(pmid) = &paper.pmid {
        pmid.as_str()
    } else {
        return Ok(None);
    };

    let base = ctx.config.ncbi_pmc_base.trim_end_matches('/');
    let mut url = url::Url::parse(base)
        .map_err(|e| FetchError::Config(format!("invalid NCBI PMC base URL: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("ids", id);
        pairs.append_pair("format", "json");
        pairs.append_pair("tool", "paperforge-fetch");
        if let Some(email) = &ctx.config.unpaywall_email {
            pairs.append_pair("email", email);
        }
    }
    let host = crate::http::host_from_url(url.as_str()).unwrap_or_else(|| IDCONV_HOST.to_string());
    let Some(json) = super::get_json_with_interval(
        &ctx.client,
        &ctx.limiter,
        &host,
        NCBI_INTERVAL,
        url.as_str(),
        None,
        "NcbiPmc",
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(extract_pmcid(&json))
}

fn extract_pmcid(json: &serde_json::Value) -> Option<String> {
    json.pointer("/records/0/pmcid")
        .and_then(serde_json::Value::as_str)
        .and_then(normalize_pmcid)
}

fn normalize_pmcid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let pmcid = if upper.starts_with("PMC") {
        upper
    } else {
        format!("PMC{upper}")
    };
    if pmcid[3..].chars().all(|c| c.is_ascii_digit()) {
        Some(pmcid)
    } else {
        None
    }
}

pub(crate) fn html_candidate_for_pmcid(pmcid: &str, ctx: &ProviderContext) -> Option<Candidate> {
    let pmcid = normalize_pmcid(pmcid)?;
    let html = format!("https://pmc.ncbi.nlm.nih.gov/articles/{pmcid}/?report=reader");
    // Respect an overridden test/proxy base by only emitting HTML for the
    // real PMC host; callers using a mock can still add their own URL.
    if ctx
        .config
        .ncbi_pmc_base
        .starts_with("https://pmc.ncbi.nlm.nih.gov")
    {
        Some(Candidate {
            provider: ProviderId::NcbiPmc,
            url: html,
            version: Some(Version::Published),
            format: Format::Html,
            priority: 65,
            route_cost: RouteCost::Free,
        })
    } else {
        None
    }
}

pub(crate) fn candidate_for_pmcid(pmcid: &str, ctx: &ProviderContext) -> Option<Candidate> {
    let pmcid = normalize_pmcid(pmcid)?;
    let base = ctx.config.ncbi_eutils_base.trim_end_matches('/');
    let mut url = url::Url::parse(&format!("{base}/efetch.fcgi")).unwrap_or_else(|_| {
        url::Url::parse("https://eutils.ncbi.nlm.nih.gov/entrez/eutils/efetch.fcgi")
            .expect("static url")
    });
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("db", "pmc");
        pairs.append_pair("id", &pmcid);
        pairs.append_pair("retmode", "xml");
        pairs.append_pair("tool", "paperforge-fetch");
        if let Some(email) = &ctx.config.unpaywall_email {
            pairs.append_pair("email", email);
        }
    }
    Some(Candidate {
        provider: ProviderId::NcbiPmc,
        url: url.to_string(),
        version: Some(Version::Published),
        format: Format::JatsXml,
        priority: 45,
        route_cost: RouteCost::Free,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PaperRef;
    use crate::error::Result;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx() -> ProviderContext {
        ProviderContext {
            client: crate::http::build_client().expect("client"),
            config: Arc::new(crate::config::Config {
                unpaywall_email: Some("test@example.org".to_string()),
                ..Default::default()
            }),
            limiter: Arc::new(crate::ratelimit::RateLimiters::new(
                2,
                2,
                Duration::from_millis(1),
            )),
        }
    }

    #[test]
    fn extracts_pmcid_from_idconv() {
        let j = json!({ "records": [{ "pmcid": "PMC3262185" }] });
        assert_eq!(extract_pmcid(&j).as_deref(), Some("PMC3262185"));
        assert_eq!(
            extract_pmcid(&json!({ "records": [{ "errmsg": "not found" }] })),
            None
        );
    }

    #[test]
    fn normalizes_pmcid() {
        assert_eq!(normalize_pmcid("pmc123").as_deref(), Some("PMC123"));
        assert_eq!(normalize_pmcid("123").as_deref(), Some("PMC123"));
        assert_eq!(normalize_pmcid("PMCbad"), None);
        assert_eq!(normalize_pmcid(""), None);
    }

    #[test]
    fn build_efetch_xml_candidate() {
        let c = candidate_for_pmcid("PMC3262185", &ctx()).expect("candidate");
        assert_eq!(c.provider, ProviderId::NcbiPmc);
        assert_eq!(c.format, Format::JatsXml);
        assert!(c
            .url
            .starts_with("https://eutils.ncbi.nlm.nih.gov/entrez/eutils/efetch.fcgi?"));
        assert!(c.url.contains("db=pmc"));
        assert!(c.url.contains("id=PMC3262185"));
        assert!(c.url.contains("retmode=xml"));
        assert!(c.url.contains("email=test%40example.org"));
        assert_eq!(c.priority, 45);
    }

    #[tokio::test]
    async fn direct_pmcid_needs_no_idconv() -> Result<()> {
        let paper = PaperRef {
            pmcid: Some("PMC3262185".to_string()),
            ..Default::default()
        };
        let candidates = resolve(&paper, &ctx()).await?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider, ProviderId::NcbiPmc);
        assert_eq!(candidates[0].format, Format::JatsXml);
        Ok(())
    }
}
