//! Publisher TDM candidate builders: Elsevier, Wiley, Springer Nature.
//!
//! `resolve` performs **no** network I/O: it only builds candidate URLs,
//! each gated on its credential being configured. The router/main fetches
//! the candidate and injects authentication — secrets never appear in the
//! candidate URL:
//!
//! - Elsevier — docs: https://dev.elsevier.com/tecdoc_text_mining.html
//!   `GET {elsevier_base}/{doi}` with `X-ELS-APIKey` (from
//!   `Config::elsevier_api_key`), optional `X-ELS-Insttoken`
//!   (`Config::elsevier_insttoken`), and `Accept: application/pdf`.
//! - Wiley — official TDM API (`api.wiley.com/onlinelibrary/tdm/v1/articles/`):
//!   header `Wiley-TDM-Client-Token` (from `Config::wiley_tdm_token`) and
//!   `Accept: application/pdf`. The DOI path segment is percent-encoded
//!   (`/` -> `%2F`).
//! - Springer Nature — official Full Text (TDM) API per dev.springernature.com
//!   (`/xmldata/jats`) with automatic fallback to the free Open Access API
//!   (`/openaccess/jats`): the `api_key` query parameter (`KEY/METRIC` form,
//!   from `Config::springer_api_key`) is appended by the router/main; both
//!   endpoints return JATS XML (no PDF endpoint is published, hence
//!   `Format::JatsXml` below).

use crate::domain::{Candidate, Format, ProviderContext, ProviderId, RouteCost, Version};
use crate::error::Result;

/// Conservative Elsevier DOI prefix map (Elsevier / Cell Press / Lancet /
/// Academic Press / W.B. Saunders / Mosby / Urban & Fischer / Neoplasia).
/// Only these prefixes are routed to the Elsevier TDM API so non-Elsevier
/// DOIs (Wiley, Springer, MDPI, LWW, RSC, etc.) never burn Elsevier quota.
pub const ELSEVIER_PREFIXES: &[&str] = &[
    "10.1016/", "10.1053/", "10.1067/", "10.1078/", "10.1006/", "10.1013/", "10.1593/",
];

/// Conservative Wiley DOI prefix map (registered Wiley prefixes). Only these
/// are routed to the Wiley TDM API; other publishers' DOIs would just 404 and
/// waste a licensed token call.
const WILEY_PREFIXES: &[&str] = &["10.1002/", "10.1111/"];

/// Springer Nature registered DOI prefixes (Springer, Nature, BMC, Palgrave,
/// EPJ, Springer Fachmedien, RILEM).
pub const SPRINGER_PREFIXES: &[&str] = &[
    "10.1007/", "10.1038/", "10.1186/", "10.1057/", "10.1140/", "10.1365/", "10.1617/",
];

/// True when `doi` belongs to a known Elsevier prefix.
pub fn is_elsevier_doi(doi: &str) -> bool {
    let lower = doi.trim().to_ascii_lowercase();
    ELSEVIER_PREFIXES.iter().any(|p| lower.starts_with(p))
}

fn is_wiley_doi(doi: &str) -> bool {
    let lower = doi.trim().to_ascii_lowercase();
    WILEY_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// True when `doi` belongs to a known Springer Nature prefix.
pub fn is_springer_doi(doi: &str) -> bool {
    let lower = doi.trim().to_ascii_lowercase();
    SPRINGER_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// Elsevier candidate (strictly gated on `is_elsevier_doi`).
fn elsevier_candidate(doi: &str, base: &str) -> Candidate {
    // DOI path segment is URL-safe as-is (alphanumeric, `/`, `.`, `-`);
    // the API expects the raw DOI, not percent-encoded.
    Candidate {
        provider: ProviderId::Elsevier,
        url: format!("{}/{}", base.trim_end_matches('/'), doi),
        version: Some(Version::Published),
        format: Format::Pdf,
        priority: 50,
        route_cost: RouteCost::RequiresAuth,
    }
}

fn wiley_candidate(doi: &str, base: &str) -> Candidate {
    // Percent-encode the DOI for the path segment (slash -> %2F).
    // form_urlencoded is correct for DOI characters; DOIs carry no space,
    // so its `+`-for-space rule cannot misfire.
    let encoded: String = url::form_urlencoded::byte_serialize(doi.as_bytes()).collect();
    Candidate {
        provider: ProviderId::Wiley,
        url: format!("{}/{}", base.trim_end_matches('/'), encoded),
        version: Some(Version::Published),
        format: Format::Pdf,
        priority: 55,
        route_cost: RouteCost::RequiresAuth,
    }
}

/// Springer Nature candidate. Official Full Text API endpoint
/// (`/xmldata/jats`, documented at dev.springernature.com). Router/main must
/// append `&api_key={springer_api_key}` — the configured key, in
/// `KEY/METRIC` form; it is deliberately kept out of this URL.
fn springer_candidate(doi: &str, base: &str) -> Candidate {
    Candidate {
        provider: ProviderId::Springer,
        url: format!("{}/xmldata/jats?q=doi:{}", base.trim_end_matches('/'), doi),
        version: Some(Version::Published),
        format: Format::JatsXml,
        priority: 60,
        route_cost: RouteCost::RequiresAuth,
    }
}

/// Springer Nature free Open Access API candidate (`/openaccess/jats`).
/// Used transparently when a key lacks paid Full Text API entitlement.
pub fn springer_oa_candidate(doi: &str, base: &str) -> Candidate {
    Candidate {
        provider: ProviderId::Springer,
        url: format!(
            "{}/openaccess/jats?q=doi:{}",
            base.trim_end_matches('/'),
            doi
        ),
        version: Some(Version::Published),
        format: Format::JatsXml,
        priority: 61,
        route_cost: RouteCost::RequiresAuth,
    }
}

/// Rewrite a Springer Nature `/xmldata/jats` URL to its `/openaccess/jats`
/// counterpart. Returns `None` if the URL is not an `/xmldata/jats` route.
pub fn springer_oa_fallback_url(url: &str) -> Option<String> {
    url.contains("/xmldata/jats")
        .then(|| url.replacen("/xmldata/jats", "/openaccess/jats", 1))
}

/// Pure candidate construction, split out so tests need no async runtime.
fn build_candidates(
    paper: &crate::domain::PaperRef,
    cfg: &crate::config::Config,
) -> Vec<Candidate> {
    let Some(doi) = &paper.doi else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if cfg.elsevier_api_key.is_some() && is_elsevier_doi(doi) {
        out.push(elsevier_candidate(doi, &cfg.elsevier_base));
    }
    if cfg.wiley_tdm_token.is_some() && is_wiley_doi(doi) {
        out.push(wiley_candidate(doi, &cfg.wiley_base));
    }
    if cfg.springer_api_key.is_some() && is_springer_doi(doi) {
        out.push(springer_candidate(doi, &cfg.springer_base));
    }
    out
}

/// Build publisher TDM candidates for a paper. No I/O: the returned URLs are
/// fetched later by the router, which injects the auth header/query from
/// `Config` (see module docs). Requires `paper.doi`.
pub async fn resolve(
    paper: &crate::domain::PaperRef,
    ctx: &ProviderContext,
) -> Result<Vec<Candidate>> {
    Ok(build_candidates(paper, &ctx.config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PaperRef;

    fn paper(doi: &str) -> PaperRef {
        PaperRef {
            doi: Some(doi.to_string()),
            ..Default::default()
        }
    }

    fn default_cfg() -> crate::config::Config {
        crate::config::Config::default()
    }

    #[test]
    fn no_credentials_no_candidates() {
        assert!(build_candidates(&paper("10.1002/net.22207"), &default_cfg()).is_empty());
    }

    #[test]
    fn elsevier_candidate_fields_and_secret_free_url() {
        let mut cfg = default_cfg();
        cfg.elsevier_api_key = Some("ELSEVIER_SECRET_KEY".to_string());
        cfg.elsevier_insttoken = Some("INST_TOKEN".to_string());
        let c = build_candidates(&paper("10.1016/j.cell.2020.01.022"), &cfg);
        assert_eq!(c.len(), 1);
        let c = &c[0];
        assert_eq!(c.provider, ProviderId::Elsevier);
        assert_eq!(
            c.url,
            "https://api.elsevier.com/content/article/doi/10.1016/j.cell.2020.01.022"
        );
        assert_eq!(c.format, Format::Pdf);
        assert_eq!(c.priority, 50);
        assert_eq!(c.route_cost, RouteCost::RequiresAuth);
        assert_eq!(c.version, Some(Version::Published));
        assert!(!c.url.contains("ELSEVIER_SECRET_KEY"));
        assert!(!c.url.contains("INST_TOKEN"));
    }

    #[test]
    fn elsevier_prefix_gate_rejects_other_publishers() {
        let mut cfg = default_cfg();
        cfg.elsevier_api_key = Some("k".to_string());
        for other in [
            "10.1002/net.22207",
            "10.1111/jir.13062",
            "10.3390/ijms24031836",
            "10.1007/s10068-006-0556-7",
            "10.1038/s41586-024-00001-x",
            "10.1097/jsa.0b013e3181a3d625",
            "10.1017/s0000000000000001",
            "10.1080/09638280701786864",
            "10.9999/nonexistent",
        ] {
            assert!(
                build_candidates(&paper(other), &cfg).is_empty(),
                "Elsevier TDM must NOT fire on non-Elsevier DOI {other}"
            );
        }
        for els in [
            "10.1016/j.cell.2020.01.022",
            "10.1053/j.joca.2020.01.001",
            "10.1067/mjd.2020.1",
            "10.1078/0944-7113-00001",
            "10.1593/neo.12345",
        ] {
            assert!(
                build_candidates(&paper(els), &cfg)
                    .iter()
                    .any(|c| c.provider == ProviderId::Elsevier),
                "Elsevier TDM should fire on Elsevier DOI {els}"
            );
        }
    }

    #[test]
    fn wiley_candidate_fields_encoding_and_secret_free_url() {
        let mut cfg = default_cfg();
        cfg.wiley_tdm_token = Some("WILEY_SECRET_TOKEN".to_string());
        let c = build_candidates(&paper("10.1002/net.22207"), &cfg);
        assert_eq!(c.len(), 1);
        let c = &c[0];
        assert_eq!(c.provider, ProviderId::Wiley);
        assert_eq!(
            c.url,
            "https://api.wiley.com/onlinelibrary/tdm/v1/articles/10.1002%2Fnet.22207"
        );
        assert_eq!(c.format, Format::Pdf);
        assert_eq!(c.priority, 55);
        assert_eq!(c.route_cost, RouteCost::RequiresAuth);
        assert!(!c.url.contains("WILEY_SECRET_TOKEN"));
    }

    #[test]
    fn wiley_prefix_gate_rejects_other_publishers() {
        let mut cfg = default_cfg();
        cfg.wiley_tdm_token = Some("t".to_string());
        assert!(build_candidates(&paper("10.1016/j.cell.2020.01.022"), &cfg).is_empty());
        assert!(
            build_candidates(&paper("10.1111/j.1467-9508.2009.00593.x"), &cfg)
                .iter()
                .any(|c| c.provider == ProviderId::Wiley)
        );
    }

    #[test]
    fn springer_candidate_fields_and_secret_free_url() {
        let mut cfg = default_cfg();
        cfg.springer_api_key = Some("SPRINGER_KEY/METRIC".to_string());
        let c = build_candidates(&paper("10.1007/s10068-006-0556-7"), &cfg);
        assert_eq!(c.len(), 1);
        let c = &c[0];
        assert_eq!(c.provider, ProviderId::Springer);
        assert_eq!(
            c.url,
            "https://api.springernature.com/xmldata/jats?q=doi:10.1007/s10068-006-0556-7"
        );
        assert_eq!(c.format, Format::JatsXml);
        assert_eq!(c.priority, 60);
        assert_eq!(c.route_cost, RouteCost::RequiresAuth);
        assert!(!c.url.contains("SPRINGER_KEY"));
        assert!(!c.url.contains("METRIC"));
    }

    #[test]
    fn all_credentials_strictly_gated_by_publisher_prefix() {
        let mut cfg = default_cfg();
        cfg.elsevier_api_key = Some("a".to_string());
        cfg.wiley_tdm_token = Some("b".to_string());
        cfg.springer_api_key = Some("c".to_string());

        let wiley = build_candidates(&paper("10.1002/net.22207"), &cfg);
        assert_eq!(
            wiley.iter().map(|c| c.provider).collect::<Vec<_>>(),
            [ProviderId::Wiley]
        );
        let elsevier = build_candidates(&paper("10.1016/j.cell.2020.01.022"), &cfg);
        assert_eq!(
            elsevier.iter().map(|c| c.provider).collect::<Vec<_>>(),
            [ProviderId::Elsevier]
        );
        let springer = build_candidates(&paper("10.1038/s41586-024-00001-x"), &cfg);
        assert_eq!(
            springer.iter().map(|c| c.provider).collect::<Vec<_>>(),
            [ProviderId::Springer]
        );
        assert!(build_candidates(&paper("10.3390/ijms22010394"), &cfg).is_empty());
        assert!(build_candidates(&paper("10.1097/corr.0001"), &cfg).is_empty());
        assert!(build_candidates(&paper("10.9999/nonexistent"), &cfg).is_empty());
    }

    #[test]
    fn no_doi_no_candidates() {
        let mut cfg = default_cfg();
        cfg.elsevier_api_key = Some("k".to_string());
        assert!(build_candidates(&PaperRef::default(), &cfg).is_empty());
    }

    #[test]
    fn custom_base_urls_honored() {
        let mut cfg = default_cfg();
        cfg.elsevier_base = "https://proxy.example/elsevier/".to_string();
        cfg.wiley_base = "https://proxy.example/wiley/articles".to_string();
        cfg.springer_base = "https://proxy.example/springer".to_string();
        cfg.elsevier_api_key = Some("a".to_string());
        cfg.wiley_tdm_token = Some("b".to_string());
        cfg.springer_api_key = Some("c".to_string());
        assert_eq!(
            build_candidates(&paper("10.1016/j.cell.2020.01.022"), &cfg)[0].url,
            "https://proxy.example/elsevier/10.1016/j.cell.2020.01.022"
        );
        assert_eq!(
            build_candidates(&paper("10.1002/net.22207"), &cfg)[0].url,
            "https://proxy.example/wiley/articles/10.1002%2Fnet.22207"
        );
        assert_eq!(
            build_candidates(&paper("10.1007/s10068-006-0556-7"), &cfg)[0].url,
            "https://proxy.example/springer/xmldata/jats?q=doi:10.1007/s10068-006-0556-7"
        );
    }

    #[test]
    fn springer_prefix_recognition_covers_all_nature_prefixes() {
        for doi in [
            "10.1007/s10068-006-0556-7",
            "10.1038/s41586-024-00001-x",
            "10.1186/s12885-024-00001-1",
            "10.1057/s41286-024-00001-0",
            "10.1365/s11576-024-00001-2",
        ] {
            assert!(is_springer_doi(doi), "expected Springer DOI: {doi}");
        }
        assert!(is_springer_doi("10.1038/S41586-024-00001-X"));
        assert!(!is_springer_doi("10.1016/j.cell.2020.01.022"));
        assert!(!is_springer_doi("10.1002/net.22207"));
    }

    #[test]
    fn springer_oa_candidate_and_fallback_rewrite() {
        let c = springer_oa_candidate(
            "10.1038/s41586-024-00001-x",
            "https://api.springernature.com/",
        );
        assert_eq!(c.provider, ProviderId::Springer);
        assert_eq!(
            c.url,
            "https://api.springernature.com/openaccess/jats?q=doi:10.1038/s41586-024-00001-x"
        );
        assert_eq!(c.format, Format::JatsXml);
        assert_eq!(
            springer_oa_fallback_url(
                "https://api.springernature.com/xmldata/jats?q=doi:10.1007/s10068-006-0556-7"
            )
            .as_deref(),
            Some("https://api.springernature.com/openaccess/jats?q=doi:10.1007/s10068-006-0556-7")
        );
        assert_eq!(
            springer_oa_fallback_url(
                "https://api.springernature.com/openaccess/jats?q=doi:10.1007/x"
            ),
            None
        );
    }
}
