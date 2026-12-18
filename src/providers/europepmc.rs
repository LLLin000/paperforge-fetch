use crate::domain::{Candidate, Format, ProviderContext, ProviderId, Version};
use crate::error::Result;

const HOST: &str = "www.ebi.ac.uk";

/// Resolve a Europe PMC OA candidate. Needs a DOI, PMID, or PMCID on the paper.
pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    let query = match (&paper.doi, &paper.pmid, &paper.pmcid) {
        (Some(doi), _, _) => format!("DOI:\"{doi}\""),
        (_, Some(pmid), _) => format!("EXT_ID:{pmid} AND SRC:MED"),
        (_, _, Some(pmcid)) => return Ok(render_candidate(pmcid)),
        _ => return Ok(vec![]),
    };

    let encoded = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("query", &query);
        serializer.finish()
    };
    let base = ctx.config.europepmc_base.trim_end_matches('/');
    let url = format!("{base}/search?{encoded}&format=json&resultType=core");
    let host = crate::http::host_from_url(&url).unwrap_or_else(|| HOST.to_string());
    let Some(json) =
        super::get_json(&ctx.client, &ctx.limiter, &host, &url, None, "EuropePmc").await?
    else {
        return Ok(vec![]);
    };
    Ok(build_candidates(&json))
}

fn build_candidates(json: &serde_json::Value) -> Vec<Candidate> {
    // First result only; PMCID render route works even when the metadata
    // flags disagree, so gate only on "pmcid present AND not both hasPDF and
    // isOpenAccess explicitly false".
    let entry = json
        .pointer("/list/entry/0")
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
        Some(pmcid) if !(has_pdf_false && oa_false) => render_candidate(&pmcid),
        _ => Vec::new(),
    }
}

fn render_candidate(pmcid: &str) -> Vec<Candidate> {
    vec![Candidate {
        provider: ProviderId::EuropePmc,
        url: format!("https://europepmc.org/articles/{pmcid}?pdf=render"),
        version: Some(Version::Published),
        format: Format::Pdf,
        priority: 30,
        route_cost: crate::domain::RouteCost::Free,
    }]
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

    #[test]
    fn pmcid_render_route() {
        let j = json!({ "list": { "entry": [ { "pmcid": "PMC12345" } ] } });
        let c = build_candidates(&j);
        assert_eq!(c.len(), 1);
        assert_eq!(
            c[0].url,
            "https://europepmc.org/articles/PMC12345?pdf=render"
        );
        assert_eq!(c[0].priority, 30);
    }

    #[test]
    fn explicit_double_false_suppressed() {
        let j = json!({ "list": { "entry": [
            { "pmcid": "PMC1", "hasPDF": "N", "isOpenAccess": false }
        ] } });
        assert!(build_candidates(&j).is_empty());
    }

    #[test]
    fn y_strings_counted_as_true() {
        let j = json!({ "list": { "entry": [
            { "pmcid": "PMC2", "hasPDF": "Y", "isOpenAccess": "Y" }
        ] } });
        assert_eq!(build_candidates(&j).len(), 1);
    }

    #[test]
    fn empty_result_set() {
        assert!(build_candidates(&json!({ "list": { "entry": [] } })).is_empty());
    }
}
