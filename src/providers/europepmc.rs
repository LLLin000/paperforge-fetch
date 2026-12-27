use crate::domain::{Candidate, Format, ProviderContext, ProviderId, Version};
use crate::error::Result;

const HOST: &str = "www.ebi.ac.uk";

/// Resolve a Europe PMC OA candidate. Needs a DOI, PMID, or PMCID on the paper.
pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    let base = ctx.config.europepmc_base.trim_end_matches('/');
    let query = match (&paper.doi, &paper.pmid, &paper.pmcid) {
        (Some(doi), _, _) => format!("DOI:\"{doi}\""),
        (_, Some(pmid), _) => format!("EXT_ID:{pmid} AND SRC:MED"),
        (_, _, Some(pmcid)) => return Ok(pmcid_candidates(pmcid, base)),
        _ => return Ok(vec![]),
    };

    let encoded = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("query", &query);
        serializer.finish()
    };
    let url = format!("{base}/search?{encoded}&format=json&resultType=core");
    let host = crate::http::host_from_url(&url).unwrap_or_else(|| HOST.to_string());
    let Some(json) =
        super::get_json(&ctx.client, &ctx.limiter, &host, &url, None, "EuropePmc").await?
    else {
        return Ok(vec![]);
    };
    Ok(build_candidates(&json, base))
}

fn build_candidates(json: &serde_json::Value, base: &str) -> Vec<Candidate> {
    // First result only; PMCID render route works even when the metadata
    // flags disagree, so gate only on "pmcid present AND not both hasPDF and
    // isOpenAccess explicitly false".
    let entry = json
        .pointer("/resultList/result/0")
        .or_else(|| json.pointer("/list/entry/0"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let pmcid = entry
        .get("pmcid")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let has_pdf_false = flag_is_false(entry.get("hasPDF"));
    let oa_false = flag_is_false(entry.get("isOpenAccess"));
    // Suppressed only when both flags are explicitly false; absent flags pass.
    match pmcid {
        Some(pmcid) if !(has_pdf_false && oa_false) => pmcid_candidates(&pmcid, base),
        _ => Vec::new(),
    }
}

/// Ensure `PMC` prefix + uppercase, e.g. `123` / `pmc123` -> `PMC123`.
fn normalize_pmcid(pmcid: &str) -> String {
    let upper = pmcid.trim().to_ascii_uppercase();
    if upper.starts_with("PMC") {
        upper
    } else {
        format!("PMC{upper}")
    }
}

fn pmcid_candidates(pmcid: &str, base: &str) -> Vec<Candidate> {
    let pmcid = normalize_pmcid(pmcid);
    let base = base.trim_end_matches('/');
    vec![
        Candidate {
            provider: ProviderId::EuropePmc,
            url: format!("https://europepmc.org/articles/{pmcid}?pdf=render"),
            version: Some(Version::Published),
            format: Format::Pdf,
            priority: 30,
            route_cost: crate::domain::RouteCost::Free,
        },
        Candidate {
            provider: ProviderId::EuropePmc,
            url: format!("{base}/{pmcid}/fullTextXML"),
            version: Some(Version::Published),
            format: Format::JatsXml,
            priority: 44,
            route_cost: crate::domain::RouteCost::Free,
        },
    ]
}

/// Europe PMC encodes flags either as JSON booleans or "Y"/"N" strings.
fn flag_is_false(v: Option<&serde_json::Value>) -> bool {
    match v {
        Some(serde_json::Value::Bool(false)) => true,
        Some(serde_json::Value::String(s)) => {
            s.eq_ignore_ascii_case("N") || s.eq_ignore_ascii_case("false")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "https://www.ebi.ac.uk/europepmc/webservices/rest";

    #[test]
    fn pmcid_render_and_xml_routes() {
        let j = json!({ "list": { "entry": [ { "pmcid": "PMC12345" } ] } });
        let c = build_candidates(&j, BASE);
        assert_eq!(c.len(), 2);
        assert_eq!(
            c[0].url,
            "https://europepmc.org/articles/PMC12345?pdf=render"
        );
        assert_eq!(c[0].provider, ProviderId::EuropePmc);
        assert_eq!(c[0].format, Format::Pdf);
        assert_eq!(c[0].priority, 30);
        assert_eq!(c[0].route_cost, crate::domain::RouteCost::Free);
        assert_eq!(c[1].url, format!("{BASE}/PMC12345/fullTextXML"));
        assert_eq!(c[1].provider, ProviderId::EuropePmc);
        assert_eq!(c[1].format, Format::JatsXml);
        assert_eq!(c[1].priority, 44);
        assert_eq!(c[1].route_cost, crate::domain::RouteCost::Free);
    }

    #[test]
    fn pmcid_normalized_and_base_trimmed() {
        for raw in ["12345", "pmc12345", "PMC12345", " pmc12345 "] {
            let c = pmcid_candidates(raw, &format!("{BASE}/"));
            assert_eq!(c.len(), 2, "raw={raw:?}");
            assert_eq!(
                c[0].url, "https://europepmc.org/articles/PMC12345?pdf=render",
                "raw={raw:?}"
            );
            assert_eq!(
                c[1].url,
                format!("{BASE}/PMC12345/fullTextXML"),
                "raw={raw:?}"
            );
        }
        // Search-path normalization too.
        let j = json!({ "list": { "entry": [ { "pmcid": "pmc999" } ] } });
        let c = build_candidates(&j, BASE);
        assert_eq!(c[1].url, format!("{BASE}/PMC999/fullTextXML"));
    }

    #[test]
    fn explicit_double_false_suppressed() {
        let j = json!({ "list": { "entry": [
            { "pmcid": "PMC1", "hasPDF": "N", "isOpenAccess": false }
        ] } });
        assert!(build_candidates(&j, BASE).is_empty());
    }

    #[test]
    fn y_strings_counted_as_true() {
        let j = json!({ "list": { "entry": [
            { "pmcid": "PMC2", "hasPDF": "Y", "isOpenAccess": "Y" }
        ] } });
        assert_eq!(build_candidates(&j, BASE).len(), 2);
    }

    #[test]
    fn empty_result_set() {
        assert!(build_candidates(&json!({ "list": { "entry": [] } }), BASE).is_empty());
    }
}
