//! Targeted publisher policy registry, URL normalizers, and entitlement/access
//! classification rules.
//!
//! Compliance boundary: every policy routes strictly through lawful channels
//! (OA/PMC APIs, official publisher TDM APIs, campus direct / WebVPN, real
//! authenticated browser sessions, or explicit one-shot user action). It never
//! bypasses WAF, CAPTCHA, or paywalls.

use crate::domain::{challenge_markers, Format, ProviderId};
use crate::http::{host_from_url, is_pmc_pow_page};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublisherId {
    Springer,
    Wiley,
    Elsevier,
    Sage,
    Lww,
    JbjsOvid,
    BoneAndJoint,
    TaylorFrancis,
    Bmj,
    Rsna,
    Jospt,
    Oxford,
    Mdpi,
    Pmc,
    Acm,
    Acs,
    Aip,
    Aps,
    Asce,
    Copernicus,
    Ieee,
    Iop,
    Rsc,
    RoyalSociety,
    AaasScience,
    CnLegal,
    Unknown,
}

impl PublisherId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Springer => "springer",
            Self::Wiley => "wiley",
            Self::Elsevier => "elsevier",
            Self::Sage => "sage",
            Self::Lww => "lww",
            Self::JbjsOvid => "jbjs_ovid",
            Self::BoneAndJoint => "bone_and_joint",
            Self::TaylorFrancis => "taylor_francis",
            Self::Bmj => "bmj",
            Self::Rsna => "rsna",
            Self::Jospt => "jospt",
            Self::Oxford => "oxford",
            Self::Mdpi => "mdpi",
            Self::Pmc => "pmc",
            Self::Acm => "acm",
            Self::Acs => "acs",
            Self::Aip => "aip",
            Self::Aps => "aps",
            Self::Asce => "asce",
            Self::Copernicus => "copernicus",
            Self::Ieee => "ieee",
            Self::Iop => "iop",
            Self::Rsc => "rsc",
            Self::RoyalSociety => "royal_society",
            Self::AaasScience => "aaas_science",
            Self::CnLegal => "cn_legal",
            Self::Unknown => "unknown",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Springer => "Springer Nature / BMC / Nature",
            Self::Wiley => "Wiley",
            Self::Elsevier => "Elsevier / ScienceDirect",
            Self::Sage => "SAGE",
            Self::Lww => "LWW / Wolters Kluwer",
            Self::JbjsOvid => "JBJS / Ovid",
            Self::BoneAndJoint => "Bone & Joint",
            Self::TaylorFrancis => "Taylor & Francis",
            Self::Bmj => "BMJ",
            Self::Rsna => "RSNA Radiology",
            Self::Jospt => "JOSPT",
            Self::Oxford => "Oxford Academic",
            Self::Mdpi => "MDPI",
            Self::Pmc => "PMC / NCBI",
            Self::Acm => "ACM Digital Library",
            Self::Acs => "ACS Publications",
            Self::Aip => "AIP Publishing",
            Self::Aps => "APS Physics",
            Self::Asce => "ASCE Library",
            Self::Copernicus => "Copernicus Publications",
            Self::Ieee => "IEEE Xplore",
            Self::Iop => "IOPscience",
            Self::Rsc => "Royal Society of Chemistry",
            Self::RoyalSociety => "Royal Society",
            Self::AaasScience => "Science / AAAS",
            Self::CnLegal => "Chinese Academic Platform",
            Self::Unknown => "Publisher",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherPolicy {
    pub id: PublisherId,
    pub oa_first: bool,
    pub accept_verified_html: bool,
    pub prefer_direct_over_webvpn: bool,
    pub webvpn_406_fallback_direct: bool,
    pub filter_template_pdfs: bool,
    pub host_cooldown_on_challenge_secs: u64,
    pub min_request_interval_ms: u64,
    pub supports_tdm: bool,
    pub supports_one_shot_browser_unlock: bool,
    pub manual_channel: &'static str,
}

pub fn policy_for(id: PublisherId) -> PublisherPolicy {
    match id {
        PublisherId::Springer => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            // Springer CDN frequently returns HTTP 406 on WebVPN egress IPs while
            // campus direct succeeds cleanly.
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 400,
            supports_tdm: true,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::Wiley => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 400,
            supports_tdm: true,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Elsevier => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 500,
            supports_tdm: true,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::Sage => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Lww => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 250,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::JbjsOvid => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 250,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::BoneAndJoint => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 300,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::TaylorFrancis => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Bmj => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::Rsna => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Jospt => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Oxford => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Mdpi => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 200,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "browser_challenge",
        },
        PublisherId::Pmc => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: false,
            filter_template_pdfs: true,
            // Never cool down PMC globally on proof-of-work interstitials.
            host_cooldown_on_challenge_secs: 0,
            min_request_interval_ms: 1500,
            supports_tdm: false,
            supports_one_shot_browser_unlock: false,
            manual_channel: "none",
        },
        PublisherId::Copernicus => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: true,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 200,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
        PublisherId::Acm
        | PublisherId::Acs
        | PublisherId::Aip
        | PublisherId::Aps
        | PublisherId::Asce
        | PublisherId::Ieee
        | PublisherId::Iop
        | PublisherId::Rsc
        | PublisherId::RoyalSociety
        | PublisherId::AaasScience
        | PublisherId::CnLegal => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: matches!(id, PublisherId::CnLegal | PublisherId::Ieee),
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 350,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: if matches!(
                id,
                PublisherId::Acm | PublisherId::Acs | PublisherId::AaasScience
            ) {
                "browser_challenge"
            } else {
                "publisher_sso"
            },
        },
        PublisherId::Unknown => PublisherPolicy {
            id,
            oa_first: true,
            accept_verified_html: true,
            prefer_direct_over_webvpn: false,
            webvpn_406_fallback_direct: true,
            filter_template_pdfs: true,
            host_cooldown_on_challenge_secs: 15 * 60,
            min_request_interval_ms: 150,
            supports_tdm: false,
            supports_one_shot_browser_unlock: true,
            manual_channel: "publisher_sso",
        },
    }
}

/// Identify the canonical publisher from DOI prefix and/or target URL host.
pub fn classify_publisher(doi: Option<&str>, url: Option<&str>) -> PublisherId {
    if let Some(raw_url) = url {
        if let Some(host) = host_from_url(raw_url) {
            if let Some(pub_id) = classify_publisher_host(&host) {
                return pub_id;
            }
        }
    }
    if let Some(raw_doi) = doi {
        let lower = raw_doi.trim().to_ascii_lowercase();
        if lower.starts_with("10.1007/")
            || lower.starts_with("10.1038/")
            || lower.starts_with("10.1186/")
            || lower.starts_with("10.1057/")
            || lower.starts_with("10.1140/")
            || lower.starts_with("10.1365/")
            || lower.starts_with("10.1617/")
        {
            return PublisherId::Springer;
        }
        if lower.starts_with("10.1002/")
            || lower.starts_with("10.1111/")
            || lower.starts_with("10.1046/")
            || lower.starts_with("10.1096/")
            || lower.starts_with("10.1113/")
        {
            return PublisherId::Wiley;
        }
        if lower.starts_with("10.1016/")
            || lower.starts_with("10.1053/")
            || lower.starts_with("10.1067/")
            || lower.starts_with("10.1078/")
            || lower.starts_with("10.1013/")
            || lower.starts_with("10.1006/")
            || lower.starts_with("10.1593/")
        {
            return PublisherId::Elsevier;
        }
        if lower.starts_with("10.1177/")
            || lower.starts_with("10.1191/")
            || lower.starts_with("10.1258/")
            || lower.starts_with("10.3181/")
        {
            return PublisherId::Sage;
        }
        if lower.starts_with("10.1097/")
            || lower.starts_with("10.1227/")
            || lower.starts_with("10.1213/")
            || lower.starts_with("10.1212/")
        {
            return PublisherId::Lww;
        }
        if lower.starts_with("10.2106/") {
            return PublisherId::JbjsOvid;
        }
        if lower.starts_with("10.1302/") {
            return PublisherId::BoneAndJoint;
        }
        if lower.starts_with("10.1080/")
            || lower.starts_with("10.1081/")
            || lower.starts_with("10.3109/")
            || lower.starts_with("10.1517/")
            || lower.starts_with("10.2147/")
        {
            return PublisherId::TaylorFrancis;
        }
        if lower.starts_with("10.1136/") {
            return PublisherId::Bmj;
        }
        if lower.starts_with("10.1148/") {
            return PublisherId::Rsna;
        }
        if lower.starts_with("10.2519/") {
            return PublisherId::Jospt;
        }
        if lower.starts_with("10.1093/") {
            return PublisherId::Oxford;
        }
        if lower.starts_with("10.3390/") {
            return PublisherId::Mdpi;
        }
        if lower.starts_with("10.1145/") {
            return PublisherId::Acm;
        }
        if lower.starts_with("10.1021/") {
            return PublisherId::Acs;
        }
        if lower.starts_with("10.1063/") {
            return PublisherId::Aip;
        }
        if lower.starts_with("10.1103/") {
            return PublisherId::Aps;
        }
        if lower.starts_with("10.1061/") {
            return PublisherId::Asce;
        }
        if lower.starts_with("10.5194/") {
            return PublisherId::Copernicus;
        }
        if lower.starts_with("10.1109/") {
            return PublisherId::Ieee;
        }
        if lower.starts_with("10.1088/") {
            return PublisherId::Iop;
        }
        if lower.starts_with("10.1039/") {
            return PublisherId::Rsc;
        }
        if lower.starts_with("10.1098/") {
            return PublisherId::RoyalSociety;
        }
        if lower.starts_with("10.1126/") {
            return PublisherId::AaasScience;
        }
        if lower.starts_with("10.3969/")
            || lower.starts_with("10.13334/")
            || lower.starts_with("10.3760/")
        {
            return PublisherId::CnLegal;
        }
    }
    PublisherId::Unknown
}

pub fn classify_publisher_host(host: &str) -> Option<PublisherId> {
    let h = host.to_ascii_lowercase();
    if h == "pmc.ncbi.nlm.nih.gov"
        || h == "eutils.ncbi.nlm.nih.gov"
        || h.ends_with(".ncbi.nlm.nih.gov")
    {
        return Some(PublisherId::Pmc);
    }
    if h == "link.springer.com"
        || h.ends_with(".springer.com")
        || h == "nature.com"
        || h.ends_with(".nature.com")
        || h.ends_with(".biomedcentral.com")
        || h == "biomedcentral.com"
        || h.ends_with(".springeropen.com")
        || h.ends_with(".springernature.com")
    {
        return Some(PublisherId::Springer);
    }
    if h.ends_with("onlinelibrary.wiley.com") || h == "api.wiley.com" || h.ends_with(".wiley.com") {
        return Some(PublisherId::Wiley);
    }
    if h == "sciencedirect.com"
        || h.ends_with(".sciencedirect.com")
        || h == "linkinghub.elsevier.com"
        || h == "api.elsevier.com"
        || h.ends_with(".elsevier.com")
        || h.ends_with(".sciencedirectassets.com")
        || h == "cell.com"
        || h.ends_with(".cell.com")
        || h == "thelancet.com"
        || h.ends_with(".thelancet.com")
    {
        return Some(PublisherId::Elsevier);
    }
    if h.ends_with("sagepub.com") {
        return Some(PublisherId::Sage);
    }
    if h == "jbjs.org" || h.ends_with(".jbjs.org") || h == "ovid.com" || h.ends_with(".ovid.com") {
        return Some(PublisherId::JbjsOvid);
    }
    if h == "journals.lww.com" || h.ends_with(".lww.com") || h.ends_with(".wkhealth.com") {
        return Some(PublisherId::Lww);
    }
    if h == "boneandjoint.org.uk" || h.ends_with(".boneandjoint.org.uk") {
        return Some(PublisherId::BoneAndJoint);
    }
    if h == "tandfonline.com" || h.ends_with(".tandfonline.com") {
        return Some(PublisherId::TaylorFrancis);
    }
    if h == "bmj.com" || h.ends_with(".bmj.com") {
        return Some(PublisherId::Bmj);
    }
    if h == "pubs.rsna.org" || h == "rsna.org" || h.ends_with(".rsna.org") {
        return Some(PublisherId::Rsna);
    }
    if h == "jospt.org" || h.ends_with(".jospt.org") {
        return Some(PublisherId::Jospt);
    }
    if h == "academic.oup.com" || h.ends_with(".oup.com") {
        return Some(PublisherId::Oxford);
    }
    if h == "mdpi.com" || h.ends_with(".mdpi.com") {
        return Some(PublisherId::Mdpi);
    }
    if h == "dl.acm.org" || h.ends_with(".acm.org") {
        return Some(PublisherId::Acm);
    }
    if h == "pubs.acs.org" || h.ends_with(".acs.org") {
        return Some(PublisherId::Acs);
    }
    if h == "pubs.aip.org" || h.ends_with(".aip.org") || h.contains("scitation.org") {
        return Some(PublisherId::Aip);
    }
    if h == "journals.aps.org" || h.ends_with(".aps.org") {
        return Some(PublisherId::Aps);
    }
    if h == "ascelibrary.org" || h.ends_with(".ascelibrary.org") {
        return Some(PublisherId::Asce);
    }
    if h.ends_with(".copernicus.org") || h == "copernicus.org" {
        return Some(PublisherId::Copernicus);
    }
    if h == "ieeexplore.ieee.org" || h.ends_with(".ieee.org") {
        return Some(PublisherId::Ieee);
    }
    if h == "iopscience.iop.org" || h.ends_with(".iop.org") {
        return Some(PublisherId::Iop);
    }
    if h == "pubs.rsc.org" || h.ends_with(".rsc.org") {
        return Some(PublisherId::Rsc);
    }
    if h == "royalsocietypublishing.org" || h.ends_with(".royalsocietypublishing.org") {
        return Some(PublisherId::RoyalSociety);
    }
    if h == "www.science.org" || h == "science.org" || h.ends_with(".sciencemag.org") {
        return Some(PublisherId::AaasScience);
    }
    if h.ends_with("ncpssd.org")
        || h.ends_with("ncpssd.cn")
        || h.ends_with("cnki.net")
        || h.ends_with("wanfangdata.com.cn")
        || h.ends_with("cqvip.com")
    {
        return Some(PublisherId::CnLegal);
    }
    None
}

/// Map Elsevier LinkingHub URLs (`https://linkinghub.elsevier.com/retrieve/pii/{PII}`)
/// directly to their canonical ScienceDirect article URL so TDM/browser/institutional
/// lanes avoid extra JS redirect hops.
pub fn linkinghub_to_sciencedirect(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "linkinghub.elsevier.com" {
        return None;
    }
    let path = parsed.path();
    let lower_path = path.to_ascii_lowercase();
    let marker = "/retrieve/pii/";
    let idx = lower_path.find(marker)?;
    let pii = path[idx + marker.len()..].trim_matches('/');
    if pii.is_empty() || pii.contains('/') {
        return None;
    }
    Some(format!(
        "https://www.sciencedirect.com/science/article/pii/{pii}"
    ))
}

/// Extract a normalized PMCID (e.g. `PMC3262185`) from any PMC article or PDF URL.
pub fn extract_pmcid_from_url(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host.contains("ncbi.nlm.nih.gov") && !host.contains("europepmc.org") {
        return None;
    }
    for segment in parsed.path_segments()? {
        let upper = segment.trim().to_ascii_uppercase();
        if let Some(digits) = upper.strip_prefix("PMC") {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return Some(upper);
            }
        }
    }
    None
}

/// Build targeted fast-path URLs for a known publisher beyond the base DOI landing URL.
pub fn publisher_fast_urls(
    publisher: PublisherId,
    doi: &str,
    landing_url: Option<&str>,
) -> Vec<(String, Format, u8)> {
    let mut out = Vec::new();
    let lower_doi = doi.trim().to_ascii_lowercase();
    match publisher {
        PublisherId::Springer => {
            if lower_doi.starts_with("10.1007/") {
                out.push((
                    format!("https://link.springer.com/content/pdf/{doi}.pdf"),
                    Format::Pdf,
                    62,
                ));
            } else if let Some(landing) = landing_url {
                if landing.contains("link.springer.com/article/") {
                    out.push((
                        format!("https://link.springer.com/content/pdf/{doi}.pdf"),
                        Format::Pdf,
                        62,
                    ));
                } else if landing.contains("nature.com/articles/") && !landing.ends_with(".pdf") {
                    out.push((
                        format!("{}.pdf", landing.trim_end_matches('/')),
                        Format::Pdf,
                        62,
                    ));
                }
            }
        }
        PublisherId::Wiley => {
            out.push((
                format!("https://onlinelibrary.wiley.com/doi/pdfdirect/{doi}"),
                Format::Pdf,
                64,
            ));
            out.push((
                format!("https://onlinelibrary.wiley.com/doi/pdf/{doi}"),
                Format::Pdf,
                65,
            ));
        }
        PublisherId::Elsevier => {
            if let Some(landing) = landing_url {
                if let Some(sd_url) = linkinghub_to_sciencedirect(landing) {
                    out.push((sd_url, Format::Pdf, 66));
                }
            }
        }
        PublisherId::Sage => {
            out.push((
                format!("https://journals.sagepub.com/doi/pdf/{doi}"),
                Format::Pdf,
                66,
            ));
        }
        PublisherId::TaylorFrancis => {
            out.push((
                format!("https://www.tandfonline.com/doi/pdf/{doi}?needAccess=true"),
                Format::Pdf,
                64,
            ));
        }
        PublisherId::Rsna => {
            out.push((
                format!("https://pubs.rsna.org/doi/pdf/{doi}"),
                Format::Pdf,
                66,
            ));
        }
        PublisherId::Jospt => {
            out.push((
                format!("https://www.jospt.org/doi/pdf/{doi}"),
                Format::Pdf,
                66,
            ));
        }
        PublisherId::Mdpi => {
            if let Some(landing) = landing_url {
                if landing.contains("mdpi.com/") && !landing.ends_with("/pdf") {
                    out.push((
                        format!("{}/pdf", landing.trim_end_matches('/')),
                        Format::Pdf,
                        60,
                    ));
                }
            }
        }
        PublisherId::Acm => {
            out.push((format!("https://dl.acm.org/doi/pdf/{doi}"), Format::Pdf, 64));
        }
        PublisherId::Acs => {
            out.push((
                format!("https://pubs.acs.org/doi/pdf/{doi}"),
                Format::Pdf,
                64,
            ));
        }
        PublisherId::Asce => {
            out.push((
                format!("https://ascelibrary.org/doi/pdf/{doi}"),
                Format::Pdf,
                65,
            ));
        }
        PublisherId::Iop => {
            if let Some(landing) = landing_url {
                if landing.contains("iopscience.iop.org/article/") && !landing.ends_with("/pdf") {
                    out.push((
                        format!("{}/pdf", landing.trim_end_matches('/')),
                        Format::Pdf,
                        64,
                    ));
                }
            }
        }
        PublisherId::RoyalSociety => {
            out.push((
                format!("https://royalsocietypublishing.org/doi/pdf/{doi}"),
                Format::Pdf,
                65,
            ));
        }
        PublisherId::AaasScience => {
            out.push((
                format!("https://www.science.org/doi/pdf/{doi}"),
                Format::Pdf,
                65,
            ));
        }
        _ => {}
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElsevierStatusClass {
    Entitled,
    NotEntitled,
    AuthError,
    RateLimited,
    NotFound,
}

/// Explicitly parse Elsevier's `X-ELS-Status` response header.
/// Normalizes underscores and hyphens to spaces so both space-delimited
/// (`OK - LIMITED TO FIRST PAGE`) and underscored (`LIMITED_TO_FIRST_PAGE`)
/// variants classify identically, without false-positiving on positive
/// entitlement messages (e.g. `OK - ENTITLEMENT VERIFIED`).
pub fn classify_elsevier_els_status(header_value: &str) -> ElsevierStatusClass {
    let normalized: String = header_value
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty()
        || normalized == "ok"
        || normalized.contains("ok full text")
        || normalized.contains("entitlement verified")
        || normalized.contains("entitlement ok")
    {
        return ElsevierStatusClass::Entitled;
    }
    if normalized.contains("limited to first page")
        || normalized.contains("first page only")
        || normalized.contains("not entitled")
        || normalized.contains("no entitlement")
        || normalized.contains("entitlement error")
        || normalized.contains("entitlement denied")
        || normalized.contains("entitlement required")
        || normalized.contains("insufficient entitlement")
        || normalized.contains("authorization error")
    {
        return ElsevierStatusClass::NotEntitled;
    }
    if normalized.contains("authentication error")
        || normalized.contains("invalid api key")
        || normalized.contains("api key")
        || normalized.contains("invalid credentials")
    {
        return ElsevierStatusClass::AuthError;
    }
    if normalized.contains("rate limit")
        || normalized.contains("quota exceeded")
        || normalized.contains("too many")
    {
        return ElsevierStatusClass::RateLimited;
    }
    if normalized.contains("resource not found") || normalized.contains("not found") {
        return ElsevierStatusClass::NotFound;
    }
    ElsevierStatusClass::Entitled
}

/// Detect Elsevier/ScienceDirect JS `Redirecting` / OAuth interstitial pages
/// that require a real browser session (solvable via one-shot browser unlock).
pub fn is_js_redirect_page(body: &[u8]) -> bool {
    let sample = String::from_utf8_lossy(&body[..body.len().min(8192)]).to_ascii_lowercase();
    let has_redirect_title = sample.contains("<title>redirecting</title>")
        || sample.contains("<title>redirecting...</title>")
        || sample.contains("redirecting to sciencedirect");
    let has_js_nav = sample.contains("window.location")
        || sample.contains("document.location")
        || sample.contains("id.elsevier.com")
        || sample.contains("sciencedirect.com/user/login")
        || sample.contains("sciencedirect.com/user/institution")
        || sample.contains("http-equiv=\"refresh\"");
    has_redirect_title || (body.len() < 12_000 && has_js_nav && !sample.contains("<article"))
}

/// Detect confirmed institutional non-entitlement / purchase-only paywall pages.
/// Must NOT false-positive on unauthenticated pages that still offer campus SSO!
pub fn is_confirmed_not_entitled_html(body: &[u8]) -> bool {
    let sample = String::from_utf8_lossy(&body[..body.len().min(16384)]).to_ascii_lowercase();
    let explicit_no_sub = sample.contains("your institution does not have access")
        || sample.contains("institution does not subscribe")
        || sample.contains("not included in your institution")
        || sample.contains("access is not available through your institution")
        || sample.contains("no institutional entitlement")
        || sample.contains("does not have a subscription to this")
        || sample.contains("this content is not included in your library");
    if explicit_no_sub {
        return true;
    }
    let purchase_only = sample.contains("purchase pdf")
        || sample.contains("purchase this article")
        || sample.contains("purchase the article")
        || sample.contains("purchase options")
        || sample.contains("access this article for")
        || sample.contains("buy this article")
        || sample.contains("buy the article")
        || sample.contains("rent this article")
        || (sample.contains("get access") && sample.contains("purchase"));
    let already_signed_in_institution = sample.contains("access provided by")
        || sample.contains("signed in via")
        || sample.contains("logged in via")
        || sample.contains("authenticated via");
    let offers_institution_login = sample.contains("access through your institution")
        || sample.contains("sign in via your institution")
        || sample.contains("sign in through your institution")
        || sample.contains("institutional login")
        || sample.contains("shibboleth")
        || sample.contains("openathens")
        || sample.contains("seamlessaccess");
    purchase_only && already_signed_in_institution && !offers_institution_login
}

/// Detect pages asking for institutional SSO / login / OAuth (solvable by one-shot
/// user login).
pub fn is_sso_or_login_prompt_html(final_url: &str, body: &[u8]) -> bool {
    let lower_url = final_url.to_ascii_lowercase();
    if lower_url.contains("/login")
        || lower_url.contains("/signin")
        || lower_url.contains("shibboleth")
        || lower_url.contains("openathens")
        || lower_url.contains("id.elsevier.com")
        || lower_url.contains("/wayf")
        || lower_url.contains("/sso")
    {
        return true;
    }
    let sample = String::from_utf8_lossy(&body[..body.len().min(16384)]).to_ascii_lowercase();
    sample.contains("access through your institution")
        || sample.contains("sign in via your institution")
        || sample.contains("sign in through your institution")
        || sample.contains("institutional login")
        || sample.contains("shibboleth")
        || sample.contains("openathens")
        || sample.contains("seamlessaccess")
        || sample.contains("log in via institution")
        || sample.contains("sign in with your institutional")
}

/// Detect WebVPN egress IP blocking (e.g. Springer CDN HTTP 406 Access Blocked).
pub fn is_webvpn_egress_block(status: u16, body: &[u8]) -> bool {
    if status != 406 {
        return false;
    }
    let sample = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
    sample.is_empty()
        || sample.contains("blocked")
        || sample.contains("not acceptable")
        || sample.contains("access denied")
        || sample.contains("forbidden")
}

/// Detect Elsevier CPE / off-campus egress errors ("Requestor configuration
/// settings insufficient") so callers know their IP/proxy is off-campus rather
/// than falsely concluding the institution lacks a subscription.
pub fn is_egress_not_institutional(body: &[u8]) -> bool {
    let sample = String::from_utf8_lossy(&body[..body.len().min(16384)]).to_ascii_lowercase();
    sample.contains("requestor configuration settings insufficient")
        || sample.contains("ip address is not authorized")
        || sample.contains("outside of the institutional ip range")
        || (sample.contains("elsevier") && sample.contains("insttoken") && sample.contains("ip"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpringerTdmProbeStatus {
    Entitled,
    NotEntitled,
    InvalidKey,
    NetworkError,
}

/// Lightweight entitlement probe for a configured `SPRINGER_API_KEY`.
pub async fn probe_springer_tdm(
    client: &reqwest::Client,
    api_key: &str,
    base: &str,
) -> SpringerTdmProbeStatus {
    let url = format!(
        "{}/xmldata/jats?q=doi:10.1007/s11914-017-0384-x&api_key={}",
        base.trim_end_matches('/'),
        api_key.trim()
    );
    let Ok(resp) = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
    else {
        return SpringerTdmProbeStatus::NetworkError;
    };
    match resp.status().as_u16() {
        200..=299 => SpringerTdmProbeStatus::Entitled,
        401 => SpringerTdmProbeStatus::InvalidKey,
        403 => SpringerTdmProbeStatus::NotEntitled,
        _ => SpringerTdmProbeStatus::NetworkError,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDecision {
    PmcPowInterstitial,
    WebVpnEgressBlocked {
        reason: String,
    },
    EgressNotInstitutional {
        reason: String,
    },
    RateLimited {
        reason: String,
    },
    Challenge {
        reason: String,
        solvable_manually: bool,
    },
    NeedsLogin {
        channel: String,
        reason: String,
        solvable_manually: bool,
        is_js_redirect: bool,
    },
    NotEntitled {
        reason: String,
        next_action: &'static str,
    },
    NotFound {
        reason: String,
    },
    OtherHttpError {
        reason: String,
    },
}

/// Classify a non-success HTTP response (or HTML interstitial) into a precise,
/// actionable entitlement/access decision without conflating `NotEntitled`,
/// `NeedsLogin`/`ManualRequired`, `Challenge`, and `WebVpnEgressBlocked`.
#[allow(clippy::too_many_arguments)]
pub fn classify_http_failure(
    provider: ProviderId,
    publisher: PublisherId,
    status_code: u16,
    final_url: &str,
    els_status_header: Option<&str>,
    cf_mitigated_challenge: bool,
    body: &[u8],
    webvpn_host: Option<&str>,
) -> AccessDecision {
    let response_host = host_from_url(final_url).unwrap_or_else(|| "unknown".to_string());

    if is_pmc_pow_page(body) {
        return AccessDecision::PmcPowInterstitial;
    }

    if status_code == 429 || status_code == 503 {
        return AccessDecision::RateLimited {
            reason: format!("HTTP {status_code} from {response_host}"),
        };
    }

    // Explicit Elsevier TDM X-ELS-Status classification
    if provider == ProviderId::Elsevier {
        if let Some(els) = els_status_header {
            match classify_elsevier_els_status(els) {
                ElsevierStatusClass::NotEntitled => {
                    return AccessDecision::NotEntitled {
                        reason: format!("Elsevier TDM not entitled: {els}"),
                        next_action: "library_access",
                    };
                }
                ElsevierStatusClass::AuthError => {
                    return AccessDecision::NotEntitled {
                        reason: format!("Elsevier TDM credential rejected: {els}"),
                        next_action: "configure_tdm_key",
                    };
                }
                ElsevierStatusClass::RateLimited => {
                    return AccessDecision::RateLimited {
                        reason: format!("Elsevier TDM rate limited: {els}"),
                    };
                }
                ElsevierStatusClass::NotFound => {
                    return AccessDecision::NotFound {
                        reason: format!("Elsevier TDM article not found: {els}"),
                    };
                }
                ElsevierStatusClass::Entitled => {}
            }
        }
    }

    // Elsevier CPE / off-campus egress detection BEFORE generic TDM 403 -> NotEntitled
    if (status_code == 401 || status_code == 403) && is_egress_not_institutional(body) {
        return AccessDecision::EgressNotInstitutional {
            reason: format!(
                "{} rejected egress IP (off-campus or proxy bypassing campus network; HTTP {status_code})",
                publisher.display_name()
            ),
        };
    }

    // TDM API 401/403
    if matches!(
        provider,
        ProviderId::Elsevier | ProviderId::Wiley | ProviderId::Springer
    ) && (status_code == 401 || status_code == 403)
    {
        return AccessDecision::NotEntitled {
            reason: format!("TDM credential/entitlement rejected (HTTP {status_code})"),
            next_action: "configure_tdm_key",
        };
    }

    // WebVPN egress IP blocked (e.g. Springer CDN HTTP 406) -> NEVER poison WebVPN!
    if provider == ProviderId::InstitutionWebVpn && is_webvpn_egress_block(status_code, body) {
        return AccessDecision::WebVpnEgressBlocked {
            reason: format!(
                "{} blocked the WebVPN egress IP (HTTP {status_code}); falling back to campus direct",
                publisher.display_name()
            ),
        };
    }

    // Direct 406 block
    if provider == ProviderId::Institution && is_webvpn_egress_block(status_code, body) {
        return AccessDecision::Challenge {
            reason: format!(
                "{} rejected direct HTTP client (HTTP {status_code})",
                publisher.display_name()
            ),
            solvable_manually: true,
        };
    }

    // WebVPN gateway login redirect on 401/403
    if provider == ProviderId::InstitutionWebVpn
        && webvpn_host.is_some_and(|wh| response_host == wh.to_ascii_lowercase())
        && (final_url.to_ascii_lowercase().contains("/login")
            || is_sso_or_login_prompt_html(final_url, body))
    {
        return AccessDecision::NeedsLogin {
            channel: "webvpn".to_string(),
            reason: "WebVPN session expired; one-time WebVPN login required".to_string(),
            solvable_manually: true,
            is_js_redirect: false,
        };
    }

    // Active WAF/CAPTCHA/Cloudflare challenge
    if (status_code == 403 || status_code == 401)
        && (cf_mitigated_challenge || challenge_markers(body))
    {
        return AccessDecision::Challenge {
            reason: format!(
                "{} returned HTTP {status_code} browser verification challenge on {response_host}",
                publisher.display_name()
            ),
            solvable_manually: policy_for(publisher).supports_one_shot_browser_unlock,
        };
    }

    // Explicit confirmed non-entitlement on 401/403
    if (status_code == 401 || status_code == 403) && is_confirmed_not_entitled_html(body) {
        return AccessDecision::NotEntitled {
            reason: format!(
                "{} confirmed no institutional subscription (HTTP {status_code})",
                publisher.display_name()
            ),
            next_action: "request_author",
        };
    }

    // JS redirect or institutional login prompt on 401/403
    if status_code == 401 || status_code == 403 {
        let js_redirect = is_js_redirect_page(body);
        if js_redirect || is_sso_or_login_prompt_html(final_url, body) {
            return AccessDecision::NeedsLogin {
                channel: policy_for(publisher).manual_channel.to_string(),
                reason: if js_redirect {
                    format!(
                        "{} requires browser session / JS redirect (HTTP {status_code})",
                        publisher.display_name()
                    )
                } else {
                    format!(
                        "{} requires institutional SSO login (HTTP {status_code})",
                        publisher.display_name()
                    )
                },
                solvable_manually: true,
                is_js_redirect: js_redirect,
            };
        }
        // Publisher 401/403 on institutional/direct HTTP client without explicit
        // confirmed non-entitlement: publishers like Elsevier/ScienceDirect, BMJ,
        // Wiley, etc. commonly return bare HTTP 403 to non-browser HTTP clients
        // when institutional cookies/SSO are absent. Mark as NeedsLogin/solvable
        // so browser profile / one-shot manual unlock can verify real entitlement!
        if matches!(
            provider,
            ProviderId::Institution | ProviderId::InstitutionWebVpn
        ) {
            return AccessDecision::NeedsLogin {
                channel: policy_for(publisher).manual_channel.to_string(),
                reason: format!(
                    "{} returned HTTP {status_code} without institutional browser session",
                    publisher.display_name()
                ),
                solvable_manually: policy_for(publisher).supports_one_shot_browser_unlock,
                is_js_redirect: false,
            };
        }
    }

    if status_code == 404 || status_code == 410 {
        return AccessDecision::NotFound {
            reason: format!("HTTP {status_code} from {response_host}"),
        };
    }

    AccessDecision::OtherHttpError {
        reason: format!("HTTP {status_code} from {response_host}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_target_publishers() {
        assert_eq!(
            classify_publisher(Some("10.1007/s11914-017-0384-x"), None),
            PublisherId::Springer
        );
        assert_eq!(
            classify_publisher(Some("10.1186/ar2723"), None),
            PublisherId::Springer
        );
        assert_eq!(
            classify_publisher(Some("10.1038/boneres.2015.29"), None),
            PublisherId::Springer
        );
        assert_eq!(
            classify_publisher(Some("10.1002/jor.24075"), None),
            PublisherId::Wiley
        );
        assert_eq!(
            classify_publisher(Some("10.1016/j.surge.2017.04.004"), None),
            PublisherId::Elsevier
        );
        assert_eq!(
            classify_publisher(Some("10.1177/1941738112440957"), None),
            PublisherId::Sage
        );
        assert_eq!(
            classify_publisher(Some("10.1097/jsa.0b013e3181a3d625"), None),
            PublisherId::Lww
        );
        assert_eq!(
            classify_publisher(Some("10.2106/jbjs.i.00506"), None),
            PublisherId::JbjsOvid
        );
        assert_eq!(
            classify_publisher(Some("10.1302/0301-620x.91b12.22370"), None),
            PublisherId::BoneAndJoint
        );
        assert_eq!(
            classify_publisher(Some("10.1080/09638280701786864"), None),
            PublisherId::TaylorFrancis
        );
        assert_eq!(
            classify_publisher(Some("10.1136/ard.53.6.367"), None),
            PublisherId::Bmj
        );
        assert_eq!(
            classify_publisher(Some("10.1148/rg.e23"), None),
            PublisherId::Rsna
        );
        assert_eq!(
            classify_publisher(Some("10.2519/jospt.2019.0611"), None),
            PublisherId::Jospt
        );
        assert_eq!(
            classify_publisher(Some("10.1093/rheumatology/keg448"), None),
            PublisherId::Oxford
        );
        assert_eq!(
            classify_publisher(Some("10.3390/ijms19030826"), None),
            PublisherId::Mdpi
        );
        assert_eq!(
            classify_publisher(
                None,
                Some("https://pmc.ncbi.nlm.nih.gov/articles/PMC3262185/")
            ),
            PublisherId::Pmc
        );
    }

    #[test]
    fn maps_elsevier_linkinghub_to_sciencedirect() {
        assert_eq!(
            linkinghub_to_sciencedirect(
                "https://linkinghub.elsevier.com/retrieve/pii/S1479666X17300422"
            )
            .as_deref(),
            Some("https://www.sciencedirect.com/science/article/pii/S1479666X17300422")
        );
        assert_eq!(
            linkinghub_to_sciencedirect("https://example.org/retrieve/pii/S123"),
            None
        );
    }

    #[test]
    fn extracts_pmcid_from_pmc_and_epmc_urls() {
        assert_eq!(
            extract_pmcid_from_url("https://pmc.ncbi.nlm.nih.gov/articles/PMC3262185/pdf/foo.pdf")
                .as_deref(),
            Some("PMC3262185")
        );
        assert_eq!(
            extract_pmcid_from_url("https://www.ncbi.nlm.nih.gov/pmc/articles/pmc6900168/")
                .as_deref(),
            Some("PMC6900168")
        );
        assert_eq!(extract_pmcid_from_url("https://example.org/PMC123"), None);
    }

    #[test]
    fn springer_webvpn_406_classified_as_egress_block_not_expired_or_not_entitled() {
        let decision = classify_http_failure(
            ProviderId::InstitutionWebVpn,
            PublisherId::Springer,
            406,
            "https://webvpn.zju.edu.cn/https/77726476/content/pdf/10.1007/x.pdf",
            None,
            false,
            b"<html><title>406 Not Acceptable</title>Access Blocked</html>",
            Some("webvpn.zju.edu.cn"),
        );
        assert!(matches!(
            decision,
            AccessDecision::WebVpnEgressBlocked { .. }
        ));
    }

    #[test]
    fn elsevier_els_status_header_separates_not_entitled_from_auth_error() {
        assert_eq!(
            classify_elsevier_els_status("OK - FULL TEXT"),
            ElsevierStatusClass::Entitled
        );
        assert_eq!(
            classify_elsevier_els_status("OK - ENTITLEMENT VERIFIED"),
            ElsevierStatusClass::Entitled
        );
        assert_eq!(
            classify_elsevier_els_status("LIMITED TO FIRST PAGE - NOT ENTITLED"),
            ElsevierStatusClass::NotEntitled
        );
        assert_eq!(
            classify_elsevier_els_status("RESOURCE_NOT_FOUND - LIMITED_TO_FIRST_PAGE"),
            ElsevierStatusClass::NotEntitled
        );
        assert_eq!(
            classify_elsevier_els_status("AUTHENTICATION_ERROR"),
            ElsevierStatusClass::AuthError
        );
        assert_eq!(
            classify_elsevier_els_status("RESOURCE_NOT_FOUND"),
            ElsevierStatusClass::NotFound
        );
    }

    #[test]
    fn distinguishes_confirmed_not_entitled_from_sso_login() {
        let no_sub = b"<html><body><p>Access provided by Zhejiang University. Purchase PDF ($39.95). Your institution does not have access to this journal.</p></body></html>";
        let sso = b"<html><body><p>Purchase PDF or Access through your institution (Shibboleth / OpenAthens)</p></body></html>";
        assert!(is_confirmed_not_entitled_html(no_sub));
        assert!(!is_confirmed_not_entitled_html(sso));
        assert!(is_sso_or_login_prompt_html(
            "https://www.sciencedirect.com/science/article/pii/S123",
            sso
        ));
    }

    #[test]
    fn detects_sciencedirect_js_redirect() {
        let html = b"<html><head><title>Redirecting</title></head><body><script>window.location='https://id.elsevier.com/as/authorization.oauth2';</script></body></html>";
        assert!(is_js_redirect_page(html));
    }
}
