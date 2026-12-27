//! Federated multi-source academic search, bulk metadata resolver, and title-to-DOI matching.
//!
//! Sources: OpenAlex, Crossref, PubMed (NCBI E-utilities), Europe PMC, arXiv, bioRxiv/medRxiv,
//! and optional Semantic Scholar. Strictly uses official/open APIs (zero grey/piracy sources).

use crate::config::Config;
use crate::domain::{Candidate, Format, PaperRef, ProviderContext, ProviderId, RouteCost, Version};
use crate::error::Result;
use crate::input_parser::{self, normalize_doi, ParsedInputItem};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn default_search_limit() -> usize {
    25
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    OpenAlex,
    Crossref,
    PubMed,
    EuropePmc,
    Arxiv,
    Biorxiv,
    Medrxiv,
    SemanticScholar,
}

impl SearchSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAlex => "openalex",
            Self::Crossref => "crossref",
            Self::PubMed => "pubmed",
            Self::EuropePmc => "europepmc",
            Self::Arxiv => "arxiv",
            Self::Biorxiv => "biorxiv",
            Self::Medrxiv => "medrxiv",
            Self::SemanticScholar => "semantic_scholar",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    #[default]
    Relevance,
    Citations,
    YearDesc,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityHint {
    OaPdf,
    PmcXml,
    Preprint,
    InstitutionalLikely,
    #[default]
    Unknown,
}

impl AvailabilityHint {
    pub fn priority(self) -> u8 {
        match self {
            Self::OaPdf => 4,
            Self::PmcXml => 3,
            Self::Preprint => 2,
            Self::InstitutionalLikely => 1,
            Self::Unknown => 0,
        }
    }

    pub fn merge(self, other: Self) -> Self {
        if other.priority() > self.priority() {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SearchQuery {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year_from: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year_to: Option<u16>,
    #[serde(default)]
    pub oa_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub sources: Vec<SearchSource>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub sort: SearchSort,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SourceStat {
    pub source: Option<SearchSource>,
    pub source_name: String,
    pub ok: bool,
    pub returned: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_estimated: Option<u64>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SearchHit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation_count: Option<u64>,
    #[serde(default)]
    pub is_oa: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oa_pdf_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_type: Option<String>,
    #[serde(default)]
    pub availability: AvailabilityHint,
    #[serde(default)]
    pub sources: Vec<SearchSource>,
    #[serde(default)]
    pub score: f64,
}

impl SearchHit {
    pub fn to_paper_ref(&self) -> PaperRef {
        PaperRef {
            doi: self.doi.clone(),
            pmid: self.pmid.clone(),
            pmcid: self.pmcid.clone(),
            arxiv_id: self.arxiv_id.clone(),
            title: (!self.title.is_empty()).then(|| self.title.clone()),
            year: self.year,
            input: self
                .doi
                .clone()
                .or_else(|| self.pmid.as_ref().map(|p| format!("pmid:{p}")))
                .or_else(|| self.pmcid.clone())
                .or_else(|| self.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")))
                .or_else(|| (!self.title.is_empty()).then(|| format!("title:{}", self.title))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SearchResponse {
    pub query: String,
    pub total_estimated: u64,
    pub elapsed_ms: u64,
    pub source_stats: Vec<SourceStat>,
    pub hits: Vec<SearchHit>,
}

/// Bulk/single resolved metadata ready to accelerate `router.rs` cold batches.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResolvedPaperMetadata {
    pub query_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation_count: Option<u64>,
    #[serde(default)]
    pub is_oa: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oa_pdf_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_url: Option<String>,
    #[serde(default)]
    pub availability: AvailabilityHint,
    #[serde(default)]
    pub candidates: Vec<Candidate>,
    #[serde(default)]
    pub title_similarity: Option<f64>,
}

impl ResolvedPaperMetadata {
    pub fn to_paper_ref(&self) -> PaperRef {
        PaperRef {
            doi: self.doi.clone(),
            pmid: self.pmid.clone(),
            pmcid: self.pmcid.clone(),
            arxiv_id: self.arxiv_id.clone(),
            title: self.title.clone(),
            year: self.year,
            input: self
                .doi
                .clone()
                .or_else(|| self.pmid.as_ref().map(|p| format!("pmid:{p}")))
                .or_else(|| self.pmcid.clone())
                .or_else(|| self.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")))
                .or_else(|| self.title.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CitationDirection {
    BackwardReferences,
    ForwardCitations,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PredictedChannel {
    DirectOaPdf,
    DirectPmcXml,
    DirectPreprint,
    TdmApi,
    InstitutionalDirectOrWebVpn,
    ManualUnlockLikely,
    MetadataIncomplete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelPrediction {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    pub channel: PredictedChannel,
    pub reason: String,
}

/// Configurable API endpoints (derived from `Config` + optional env overrides for testing/proxies).
#[derive(Debug, Clone)]
pub struct SearchEndpoints {
    pub openalex_base: String,
    pub crossref_base: String,
    pub ncbi_eutils_base: String,
    pub europepmc_base: String,
    pub arxiv_base: String,
    pub semantic_scholar_base: String,
    pub ncbi_api_key: Option<String>,
    pub semantic_scholar_api_key: Option<String>,
}

impl SearchEndpoints {
    pub fn from_config(cfg: &Config) -> Self {
        let env_or = |key: &str, default: &str| -> String {
            std::env::var(key)
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.trim_end_matches('/').to_string())
        };
        let env_opt = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Self {
            openalex_base: cfg.openalex_api_base.trim_end_matches('/').to_string(),
            crossref_base: env_or("PAPERFORGE_FETCH_CROSSREF_BASE", "https://api.crossref.org"),
            ncbi_eutils_base: cfg.ncbi_eutils_base.trim_end_matches('/').to_string(),
            europepmc_base: cfg.europepmc_base.trim_end_matches('/').to_string(),
            arxiv_base: env_or(
                "PAPERFORGE_FETCH_ARXIV_BASE",
                "https://export.arxiv.org/api/query",
            ),
            semantic_scholar_base: env_or(
                "PAPERFORGE_FETCH_SEMANTIC_SCHOLAR_BASE",
                "https://api.semanticscholar.org/graph/v1",
            ),
            ncbi_api_key: env_opt("NCBI_API_KEY"),
            semantic_scholar_api_key: env_opt("SEMANTIC_SCHOLAR_API_KEY"),
        }
    }
}

// ============================================================================
// 1. Federated Multi-Source Academic Search
// ============================================================================

/// Execute parallel federated search across academic databases, deduplicating and fusing hits.
pub async fn federated_search(
    query: &SearchQuery,
    ctx: &ProviderContext,
) -> Result<SearchResponse> {
    let ep = SearchEndpoints::from_config(&ctx.config);
    federated_search_with_endpoints(query, ctx, &ep).await
}

pub async fn federated_search_with_endpoints(
    query: &SearchQuery,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<SearchResponse> {
    let started = Instant::now();
    let limit = query.limit.clamp(1, 200);
    let per_source = limit.clamp(10, 50);

    let sources = if query.sources.is_empty() {
        let mut s = vec![
            SearchSource::OpenAlex,
            SearchSource::Crossref,
            SearchSource::PubMed,
            SearchSource::EuropePmc,
            SearchSource::Arxiv,
            SearchSource::Biorxiv,
            SearchSource::Medrxiv,
        ];
        if ep.semantic_scholar_api_key.is_some() {
            s.push(SearchSource::SemanticScholar);
        }
        s
    } else {
        query.sources.clone()
    };

    let futs = sources
        .into_iter()
        .map(|src| search_one_source(src, query, per_source, ctx, ep));

    let results = join_all(futs).await;

    let mut source_stats = Vec::with_capacity(results.len());
    let mut raw_hits = Vec::new();
    let mut total_estimated = 0u64;

    for (stat, hits) in results {
        if let Some(est) = stat.total_estimated {
            total_estimated = total_estimated.max(est);
        }
        source_stats.push(stat);
        raw_hits.extend(hits);
    }

    let mut fused = deduplicate_and_fuse_hits(raw_hits);

    // Apply strict query filters across all sources (including ones without native filters like arXiv)
    fused.retain(|h| {
        if query.oa_only && !h.is_oa && h.oa_pdf_url.is_none() {
            return false;
        }
        if let Some(yf) = query.year_from {
            if h.year.is_some_and(|y| y < yf) {
                return false;
            }
        }
        if let Some(yt) = query.year_to {
            if h.year.is_some_and(|y| y > yt) {
                return false;
            }
        }
        true
    });

    sort_hits(&mut fused, query.sort);
    fused.truncate(limit);

    if total_estimated == 0 {
        total_estimated = fused.len() as u64;
    }

    Ok(SearchResponse {
        query: query.query.clone(),
        total_estimated,
        elapsed_ms: started.elapsed().as_millis() as u64,
        source_stats,
        hits: fused,
    })
}

async fn search_one_source(
    source: SearchSource,
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> (SourceStat, Vec<SearchHit>) {
    let t0 = Instant::now();
    let res = match source {
        SearchSource::OpenAlex => search_openalex(query, per_source, ctx, ep).await,
        SearchSource::Crossref => search_crossref(query, per_source, ctx, ep).await,
        SearchSource::PubMed => search_pubmed(query, per_source, ctx, ep).await,
        SearchSource::EuropePmc => search_europepmc(query, per_source, ctx, ep, None).await,
        SearchSource::Arxiv => search_arxiv(query, per_source, ctx, ep).await,
        SearchSource::Biorxiv => {
            search_europepmc(query, per_source, ctx, ep, Some(SearchSource::Biorxiv)).await
        }
        SearchSource::Medrxiv => {
            search_europepmc(query, per_source, ctx, ep, Some(SearchSource::Medrxiv)).await
        }
        SearchSource::SemanticScholar => search_semantic_scholar(query, per_source, ctx, ep).await,
    };

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    match res {
        Ok((est, hits)) => (
            SourceStat {
                source: Some(source),
                source_name: source.as_str().to_string(),
                ok: true,
                returned: hits.len(),
                total_estimated: est,
                elapsed_ms,
                error: None,
            },
            hits,
        ),
        Err(err) => (
            SourceStat {
                source: Some(source),
                source_name: source.as_str().to_string(),
                ok: false,
                returned: 0,
                total_estimated: None,
                elapsed_ms,
                error: Some(err.to_string()),
            },
            Vec::new(),
        ),
    }
}

async fn search_openalex(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut url = url::Url::parse(&format!("{}/works", ep.openalex_base))?;
    {
        let mut qp = url.query_pairs_mut();
        let search_term = build_combined_query(query);
        qp.append_pair("search", &search_term);
        qp.append_pair("per-page", &per_source.to_string());

        let mut filters = Vec::new();
        if query.oa_only {
            filters.push("is_oa:true".to_string());
        }
        if let (Some(yf), Some(yt)) = (query.year_from, query.year_to) {
            filters.push(format!("publication_year:{yf}-{yt}"));
        } else if let Some(yf) = query.year_from {
            filters.push(format!("publication_year:>{}", yf.saturating_sub(1)));
        } else if let Some(yt) = query.year_to {
            filters.push(format!("publication_year:<{}", yt.saturating_add(1)));
        }
        if let Some(journal) = query
            .journal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            filters.push(format!(
                "primary_location.source.display_name.search:{journal}"
            ));
        }
        if !filters.is_empty() {
            qp.append_pair("filter", &filters.join(","));
        }
        match query.sort {
            SearchSort::Relevance => {}
            SearchSort::Citations => {
                qp.append_pair("sort", "cited_by_count:desc");
            }
            SearchSort::YearDesc => {
                qp.append_pair("sort", "publication_year:desc");
            }
        }
        if let Some(email) = ctx.config.unpaywall_email.as_deref() {
            qp.append_pair("mailto", email);
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.openalex.org".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlexSearch",
    )
    .await?
    else {
        return Ok((Some(0), Vec::new()));
    };

    let total = json.pointer("/meta/count").and_then(|v| v.as_u64());
    let mut hits = Vec::new();
    if let Some(results) = json.get("results").and_then(|v| v.as_array()) {
        for (idx, work) in results.iter().enumerate() {
            if let Some(mut hit) = openalex_work_to_hit(work) {
                hit.score =
                    (results.len().saturating_sub(idx)) as f64 / results.len().max(1) as f64;
                hits.push(hit);
            }
        }
    }
    Ok((total, hits))
}

async fn search_crossref(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut url = url::Url::parse(&format!("{}/works", ep.crossref_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("query", &query.query);
        qp.append_pair("rows", &per_source.to_string());
        if let Some(author) = query
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            qp.append_pair("query.author", author);
        }
        if let Some(journal) = query
            .journal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            qp.append_pair("query.container-title", journal);
        }
        let mut filters = Vec::new();
        if let Some(yf) = query.year_from {
            filters.push(format!("from-pub-date:{yf}-01-01"));
        }
        if let Some(yt) = query.year_to {
            filters.push(format!("until-pub-date:{yt}-12-31"));
        }
        if !filters.is_empty() {
            qp.append_pair("filter", &filters.join(","));
        }
        match query.sort {
            SearchSort::Relevance => qp.append_pair("sort", "relevance"),
            SearchSort::Citations => qp.append_pair("sort", "is-referenced-by-count"),
            SearchSort::YearDesc => qp.append_pair("sort", "published"),
        };
        if let Some(email) = ctx.config.unpaywall_email.as_deref() {
            qp.append_pair("mailto", email);
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.crossref.org".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        None,
        "CrossrefSearch",
    )
    .await?
    else {
        return Ok((Some(0), Vec::new()));
    };

    let total = json
        .pointer("/message/total-results")
        .and_then(|v| v.as_u64());
    let mut hits = Vec::new();
    if let Some(items) = json.pointer("/message/items").and_then(|v| v.as_array()) {
        for (idx, item) in items.iter().enumerate() {
            if let Some(mut hit) = crossref_work_to_hit(item) {
                hit.score = (items.len().saturating_sub(idx)) as f64 / items.len().max(1) as f64;
                hits.push(hit);
            }
        }
    }
    Ok((total, hits))
}

async fn search_pubmed(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut term_parts = vec![query.query.clone()];
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        term_parts.push(format!("{author}[Author]"));
    }
    if let Some(journal) = query
        .journal
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        term_parts.push(format!("\"{journal}\"[Journal]"));
    }
    if query.oa_only {
        term_parts.push("free full text[sb]".to_string());
    }
    if query.year_from.is_some() || query.year_to.is_some() {
        let yf = query.year_from.unwrap_or(1900);
        let yt = query.year_to.unwrap_or(2100);
        term_parts.push(format!("{yf}:{yt}[pdat]"));
    }
    let term = term_parts.join(" AND ");

    let mut esearch_url = url::Url::parse(&format!("{}/esearch.fcgi", ep.ncbi_eutils_base))?;
    {
        let mut qp = esearch_url.query_pairs_mut();
        qp.append_pair("db", "pubmed");
        qp.append_pair("term", &term);
        qp.append_pair("retmax", &per_source.to_string());
        qp.append_pair("retmode", "json");
        if matches!(query.sort, SearchSort::YearDesc) {
            qp.append_pair("sort", "pub+date");
        }
        if let Some(key) = ep.ncbi_api_key.as_deref() {
            qp.append_pair("api_key", key);
        }
    }

    let esearch_str = esearch_url.to_string();
    let host = crate::http::host_from_url(&esearch_str)
        .unwrap_or_else(|| "eutils.ncbi.nlm.nih.gov".into());
    let Some(esearch_json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &esearch_str,
        None,
        "PubMedEsearch",
    )
    .await?
    else {
        return Ok((Some(0), Vec::new()));
    };

    let total = esearch_json
        .pointer("/esearchresult/count")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok());

    let idlist: Vec<String> = esearch_json
        .pointer("/esearchresult/idlist")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if idlist.is_empty() {
        return Ok((total, Vec::new()));
    }

    let mut esum_url = url::Url::parse(&format!("{}/esummary.fcgi", ep.ncbi_eutils_base))?;
    {
        let mut qp = esum_url.query_pairs_mut();
        qp.append_pair("db", "pubmed");
        qp.append_pair("id", &idlist.join(","));
        qp.append_pair("retmode", "json");
        if let Some(key) = ep.ncbi_api_key.as_deref() {
            qp.append_pair("api_key", key);
        }
    }
    let esum_str = esum_url.to_string();
    let Some(esum_json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &esum_str,
        None,
        "PubMedEsummary",
    )
    .await?
    else {
        return Ok((total, Vec::new()));
    };

    let mut hits = Vec::new();
    if let Some(result_obj) = esum_json.get("result").and_then(|v| v.as_object()) {
        for (idx, pmid) in idlist.iter().enumerate() {
            let Some(doc) = result_obj.get(pmid) else {
                continue;
            };
            let title = doc
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_end_matches('.')
                .to_string();
            if title.is_empty() {
                continue;
            }
            let authors: Vec<String> = doc
                .get("authors")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let mut doi = None;
            let mut pmcid = None;
            if let Some(ids) = doc.get("articleids").and_then(|v| v.as_array()) {
                for id_entry in ids {
                    let idtype = id_entry
                        .get("idtype")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let val = id_entry.get("value").and_then(|v| v.as_str()).unwrap_or("");
                    if idtype == "doi" && doi.is_none() {
                        doi = normalize_doi(val);
                    } else if (idtype == "pmc" || idtype == "pmcid") && pmcid.is_none() {
                        pmcid = normalize_pmcid(val);
                    }
                }
            }
            let year = doc
                .get("pubdate")
                .and_then(|v| v.as_str())
                .and_then(parse_year_str);
            let journal = doc
                .get("fulljournalname")
                .or_else(|| doc.get("source"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let availability = if pmcid.is_some() {
                AvailabilityHint::PmcXml
            } else {
                AvailabilityHint::Unknown
            };
            hits.push(SearchHit {
                doi,
                pmid: Some(pmid.clone()),
                pmcid: pmcid.clone(),
                arxiv_id: None,
                title,
                authors,
                year,
                journal: journal.clone(),
                venue: journal,
                volume: doc
                    .get("volume")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                issue: doc
                    .get("issue")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                pages: doc
                    .get("pages")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                abstract_text: None,
                citation_count: None,
                is_oa: pmcid.is_some(),
                oa_pdf_url: None,
                landing_url: Some(format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/")),
                work_type: Some("journal-article".to_string()),
                availability,
                sources: vec![SearchSource::PubMed],
                score: (idlist.len().saturating_sub(idx)) as f64 / idlist.len().max(1) as f64,
            });
        }
    }
    Ok((total, hits))
}

async fn search_europepmc(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
    preprint_override: Option<SearchSource>,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut clauses = vec![format!("({})", query.query)];
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!("AUTH:\"{author}\""));
    }
    if let Some(journal) = query
        .journal
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!("JOURNAL:\"{journal}\""));
    }
    if query.oa_only && preprint_override.is_none() {
        clauses.push("OPEN_ACCESS:y".to_string());
    }
    if query.year_from.is_some() || query.year_to.is_some() {
        let yf = query.year_from.unwrap_or(1900);
        let yt = query.year_to.unwrap_or(2100);
        clauses.push(format!("PUB_YEAR:[{yf} TO {yt}]"));
    }
    match preprint_override {
        Some(SearchSource::Biorxiv) => clauses.push("SRC:PPR AND \"bioRxiv\"".to_string()),
        Some(SearchSource::Medrxiv) => clauses.push("SRC:PPR AND \"medRxiv\"".to_string()),
        _ => {}
    }

    let mut q_str = clauses.join(" AND ");
    match query.sort {
        SearchSort::Citations => q_str.push_str(" sort_cited:y"),
        SearchSort::YearDesc => q_str.push_str(" sort_date:y"),
        SearchSort::Relevance => {}
    }

    let mut url = url::Url::parse(&format!("{}/search", ep.europepmc_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("query", &q_str);
        qp.append_pair("format", "json");
        qp.append_pair("resultType", "core");
        qp.append_pair("pageSize", &per_source.to_string());
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "www.ebi.ac.uk".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        None,
        "EuropePmcSearch",
    )
    .await?
    else {
        return Ok((Some(0), Vec::new()));
    };

    let total = json.get("hitCount").and_then(|v| v.as_u64());
    let source_tag = preprint_override.unwrap_or(SearchSource::EuropePmc);
    let mut hits = Vec::new();
    if let Some(results) = json
        .pointer("/resultList/result")
        .and_then(|v| v.as_array())
    {
        for (idx, item) in results.iter().enumerate() {
            if let Some(mut hit) = europepmc_result_to_hit(item, source_tag) {
                hit.score =
                    (results.len().saturating_sub(idx)) as f64 / results.len().max(1) as f64;
                hits.push(hit);
            }
        }
    }
    Ok((total, hits))
}

async fn search_arxiv(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut q_expr = format!("all:{}", query.query.trim());
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        q_expr.push_str(&format!(" AND au:\"{author}\""));
    }
    let mut url = url::Url::parse(&ep.arxiv_base)?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("search_query", &q_expr);
        qp.append_pair("start", "0");
        qp.append_pair("max_results", &per_source.to_string());
        if matches!(query.sort, SearchSort::YearDesc) {
            qp.append_pair("sortBy", "submittedDate");
            qp.append_pair("sortOrder", "descending");
        } else {
            qp.append_pair("sortBy", "relevance");
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "export.arxiv.org".into());
    let _permit = ctx.limiter.acquire(&host).await?;
    let resp = ctx.client.get(&url_str).send().await?;
    if !resp.status().is_success() {
        return Ok((None, Vec::new()));
    }
    let xml = resp.text().await?;
    Ok(parse_arxiv_atom(&xml))
}

fn parse_arxiv_atom(xml: &str) -> (Option<u64>, Vec<SearchHit>) {
    let total =
        extract_xml_tag(xml, "opensearch:totalResults").and_then(|s| s.trim().parse::<u64>().ok());
    let mut hits = Vec::new();
    let mut pos = 0;
    let mut idx = 0usize;
    while let Some(rel) = xml[pos..].find("<entry>") {
        let start = pos + rel + 7;
        let Some(end_rel) = xml[start..].find("</entry>") else {
            break;
        };
        let entry = &xml[start..start + end_rel];
        pos = start + end_rel + 8;

        let id_url = extract_xml_tag(entry, "id").unwrap_or_default();
        let arxiv_id = id_url
            .trim()
            .rsplit("/abs/")
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let title = extract_xml_tag(entry, "title")
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if title.is_empty() {
            continue;
        }
        let summary = extract_xml_tag(entry, "summary")
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
        let year = extract_xml_tag(entry, "published").and_then(|s| parse_year_str(&s));
        let doi = extract_xml_tag(entry, "arxiv:doi").and_then(|s| normalize_doi(&s));
        let authors = extract_all_xml_author_names(entry);
        let pdf_url = arxiv_id
            .as_ref()
            .map(|id| format!("https://arxiv.org/pdf/{id}.pdf"));

        hits.push(SearchHit {
            doi,
            pmid: None,
            pmcid: None,
            arxiv_id,
            title,
            authors,
            year,
            journal: Some("arXiv".to_string()),
            venue: Some("arXiv".to_string()),
            volume: None,
            issue: None,
            pages: None,
            abstract_text: summary,
            citation_count: None,
            is_oa: true,
            oa_pdf_url: pdf_url,
            landing_url: (!id_url.is_empty()).then_some(id_url),
            work_type: Some("preprint".to_string()),
            availability: AvailabilityHint::Preprint,
            sources: vec![SearchSource::Arxiv],
            score: 1.0 / (1.0 + idx as f64 * 0.05),
        });
        idx += 1;
    }
    (total, hits)
}

async fn search_semantic_scholar(
    query: &SearchQuery,
    per_source: usize,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<(Option<u64>, Vec<SearchHit>)> {
    let mut url = url::Url::parse(&format!("{}/paper/search", ep.semantic_scholar_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("query", &build_combined_query(query));
        qp.append_pair("limit", &per_source.min(100).to_string());
        qp.append_pair(
            "fields",
            "title,authors,year,venue,citationCount,isOpenAccess,openAccessPdf,externalIds,abstract,url",
        );
        if query.year_from.is_some() || query.year_to.is_some() {
            let yf = query.year_from.map(|y| y.to_string()).unwrap_or_default();
            let yt = query.year_to.map(|y| y.to_string()).unwrap_or_default();
            qp.append_pair("year", &format!("{yf}-{yt}"));
        }
    }
    let url_str = url.to_string();
    let host =
        crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.semanticscholar.org".into());
    let _permit = ctx.limiter.acquire(&host).await?;
    let mut req = ctx.client.get(&url_str);
    if let Some(key) = ep.semantic_scholar_api_key.as_deref() {
        req = req.header("x-api-key", key);
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Ok((None, Vec::new()));
    }
    let json: serde_json::Value = resp.json().await?;
    let total = json.get("total").and_then(|v| v.as_u64());
    let mut hits = Vec::new();
    if let Some(data) = json.get("data").and_then(|v| v.as_array()) {
        for (idx, item) in data.iter().enumerate() {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                continue;
            }
            let doi = item
                .pointer("/externalIds/DOI")
                .and_then(|v| v.as_str())
                .and_then(normalize_doi);
            let pmid = item
                .pointer("/externalIds/PubMed")
                .and_then(|v| v.as_str())
                .map(String::from);
            let pmcid = item
                .pointer("/externalIds/PubMedCentral")
                .and_then(|v| v.as_str())
                .and_then(normalize_pmcid);
            let arxiv_id = item
                .pointer("/externalIds/ArXiv")
                .and_then(|v| v.as_str())
                .map(String::from);
            let oa_pdf = item
                .pointer("/openAccessPdf/url")
                .and_then(|v| v.as_str())
                .map(String::from);
            let is_oa = item
                .get("isOpenAccess")
                .and_then(|v| v.as_bool())
                .unwrap_or(oa_pdf.is_some());
            let authors = item
                .get("authors")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let venue = item
                .get("venue")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            let availability = if oa_pdf.is_some() {
                AvailabilityHint::OaPdf
            } else if pmcid.is_some() {
                AvailabilityHint::PmcXml
            } else if arxiv_id.is_some() {
                AvailabilityHint::Preprint
            } else {
                AvailabilityHint::Unknown
            };
            hits.push(SearchHit {
                doi,
                pmid,
                pmcid,
                arxiv_id,
                title,
                authors,
                year: item.get("year").and_then(|v| v.as_u64()).map(|y| y as u16),
                journal: venue.clone(),
                venue,
                abstract_text: item
                    .get("abstract")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                citation_count: item.get("citationCount").and_then(|v| v.as_u64()),
                is_oa,
                oa_pdf_url: oa_pdf,
                landing_url: item.get("url").and_then(|v| v.as_str()).map(String::from),
                availability,
                sources: vec![SearchSource::SemanticScholar],
                score: (data.len().saturating_sub(idx)) as f64 / data.len().max(1) as f64,
                ..Default::default()
            });
        }
    }
    Ok((total, hits))
}

fn build_combined_query(query: &SearchQuery) -> String {
    let mut parts = vec![query.query.trim().to_string()];
    if let Some(author) = query
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(author.to_string());
    }
    parts.join(" ")
}

// ============================================================================
// Deduplication & Fusion
// ============================================================================

/// Smart deduplication & fusion across sources by DOI, PMID, PMCID, arXiv ID, and normalized title.
pub fn deduplicate_and_fuse_hits(hits: Vec<SearchHit>) -> Vec<SearchHit> {
    let mut fused: Vec<SearchHit> = Vec::new();
    let mut doi_idx: HashMap<String, usize> = HashMap::new();
    let mut pmid_idx: HashMap<String, usize> = HashMap::new();
    let mut pmcid_idx: HashMap<String, usize> = HashMap::new();
    let mut arxiv_idx: HashMap<String, usize> = HashMap::new();
    let mut title_idx: HashMap<String, usize> = HashMap::new();

    for hit in hits {
        let norm_title = normalize_title_for_match(&hit.title);
        let existing = hit
            .doi
            .as_ref()
            .and_then(|d| doi_idx.get(d).copied())
            .or_else(|| hit.pmid.as_ref().and_then(|p| pmid_idx.get(p).copied()))
            .or_else(|| hit.pmcid.as_ref().and_then(|p| pmcid_idx.get(p).copied()))
            .or_else(|| {
                hit.arxiv_id
                    .as_ref()
                    .and_then(|a| arxiv_idx.get(a).copied())
            })
            .or_else(|| {
                if norm_title.len() >= 12 {
                    title_idx.get(&norm_title).copied().filter(|&idx| {
                        let year_ok = match (fused[idx].year, hit.year) {
                            (Some(y1), Some(y2)) => y1.abs_diff(y2) <= 1,
                            _ => true,
                        };
                        let doi_ok = match (&fused[idx].doi, &hit.doi) {
                            (Some(d1), Some(d2)) => d1.eq_ignore_ascii_case(d2),
                            _ => true,
                        };
                        year_ok && doi_ok
                    })
                } else {
                    None
                }
            });

        if let Some(idx) = existing {
            merge_hit(&mut fused[idx], hit);
            let target = &fused[idx];
            if let Some(d) = &target.doi {
                doi_idx.entry(d.clone()).or_insert(idx);
            }
            if let Some(p) = &target.pmid {
                pmid_idx.entry(p.clone()).or_insert(idx);
            }
            if let Some(p) = &target.pmcid {
                pmcid_idx.entry(p.clone()).or_insert(idx);
            }
            if let Some(a) = &target.arxiv_id {
                arxiv_idx.entry(a.clone()).or_insert(idx);
            }
            if norm_title.len() >= 12 {
                title_idx.entry(norm_title).or_insert(idx);
            }
        } else {
            let idx = fused.len();
            if let Some(d) = &hit.doi {
                doi_idx.insert(d.clone(), idx);
            }
            if let Some(p) = &hit.pmid {
                pmid_idx.insert(p.clone(), idx);
            }
            if let Some(p) = &hit.pmcid {
                pmcid_idx.insert(p.clone(), idx);
            }
            if let Some(a) = &hit.arxiv_id {
                arxiv_idx.insert(a.clone(), idx);
            }
            if norm_title.len() >= 12 {
                title_idx.insert(norm_title, idx);
            }
            fused.push(hit);
        }
    }
    fused
}

fn merge_hit(target: &mut SearchHit, incoming: SearchHit) {
    if target.doi.is_none() {
        target.doi = incoming.doi;
    }
    if target.pmid.is_none() {
        target.pmid = incoming.pmid;
    }
    if target.pmcid.is_none() {
        target.pmcid = incoming.pmcid;
    }
    if target.arxiv_id.is_none() {
        target.arxiv_id = incoming.arxiv_id;
    }
    if (target.title.is_empty() || incoming.title.len() > target.title.len() + 10)
        && !incoming.title.is_empty()
    {
        target.title = incoming.title;
    }
    if incoming.authors.len() > target.authors.len() {
        target.authors = incoming.authors;
    }
    if target.year.is_none() {
        target.year = incoming.year;
    }
    if target.journal.is_none() {
        target.journal = incoming.journal;
    }
    if target.venue.is_none() {
        target.venue = incoming.venue;
    }
    if target.volume.is_none() {
        target.volume = incoming.volume;
    }
    if target.issue.is_none() {
        target.issue = incoming.issue;
    }
    if target.pages.is_none() {
        target.pages = incoming.pages;
    }
    if target.abstract_text.is_none()
        || incoming
            .abstract_text
            .as_ref()
            .is_some_and(|a| a.len() > target.abstract_text.as_ref().map_or(0, String::len))
    {
        target.abstract_text = incoming.abstract_text;
    }
    target.citation_count = match (target.citation_count, incoming.citation_count) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    target.is_oa |= incoming.is_oa;
    if target.oa_pdf_url.is_none() {
        target.oa_pdf_url = incoming.oa_pdf_url;
    }
    if target.landing_url.is_none() {
        target.landing_url = incoming.landing_url;
    }
    if target.work_type.is_none() {
        target.work_type = incoming.work_type;
    }
    target.availability = target.availability.merge(incoming.availability);
    for src in incoming.sources {
        if !target.sources.contains(&src) {
            target.sources.push(src);
        }
    }
    // Multi-source agreement boost
    target.score += incoming.score * 0.5 + 0.15;
}

fn sort_hits(hits: &mut [SearchHit], sort: SearchSort) {
    match sort {
        SearchSort::Relevance => hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.citation_count
                        .unwrap_or(0)
                        .cmp(&a.citation_count.unwrap_or(0))
                })
        }),
        SearchSort::Citations => hits.sort_by(|a, b| {
            b.citation_count
                .unwrap_or(0)
                .cmp(&a.citation_count.unwrap_or(0))
                .then_with(|| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        }),
        SearchSort::YearDesc => hits.sort_by(|a, b| {
            b.year.unwrap_or(0).cmp(&a.year.unwrap_or(0)).then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        }),
    }
}

// ============================================================================
// 2. High-Throughput Bulk Metadata Resolver (50 DOIs per OpenAlex filter call)
// ============================================================================

/// Resolve metadata & ready-to-race OA/PMC/arXiv candidates for a batch of `PaperRef`s.
/// Uses 50-DOI OpenAlex filter chunks in parallel + Crossref/EuropePMC fallback for misses.
pub async fn resolve_batch_metadata(
    papers: &[PaperRef],
    ctx: &ProviderContext,
) -> Result<Vec<ResolvedPaperMetadata>> {
    let ep = SearchEndpoints::from_config(&ctx.config);
    resolve_batch_metadata_with_endpoints(papers, ctx, &ep).await
}

/// Convenience helper returning a normalized DOI -> `ResolvedPaperMetadata` map for `router.rs`.
pub async fn resolve_batch_dois(
    dois: &[String],
    ctx: &ProviderContext,
) -> Result<HashMap<String, ResolvedPaperMetadata>> {
    let refs: Vec<PaperRef> = dois
        .iter()
        .filter_map(|d| normalize_doi(d))
        .map(|d| PaperRef {
            doi: Some(d.clone()),
            input: Some(d),
            ..Default::default()
        })
        .collect();
    let resolved = resolve_batch_metadata(&refs, ctx).await?;
    let mut map = HashMap::new();
    for item in resolved {
        if let Some(d) = item.doi.clone() {
            map.insert(d, item);
        }
    }
    Ok(map)
}

pub async fn resolve_batch_metadata_with_endpoints(
    papers: &[PaperRef],
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<ResolvedPaperMetadata>> {
    let mut doi_to_meta: HashMap<String, ResolvedPaperMetadata> = HashMap::new();
    let mut pmid_to_meta: HashMap<String, ResolvedPaperMetadata> = HashMap::new();
    let mut pmcid_to_meta: HashMap<String, ResolvedPaperMetadata> = HashMap::new();

    // 1. Collect unique normalized DOIs
    let mut unique_dois: Vec<String> = Vec::new();
    let mut seen_dois: HashSet<String> = HashSet::new();
    for p in papers {
        if let Some(d) = p.doi.as_deref().and_then(normalize_doi) {
            if seen_dois.insert(d.clone()) {
                unique_dois.push(d);
            }
        }
    }

    // 2. Query OpenAlex in parallel 50-DOI filter chunks!
    let oa_chunks: Vec<&[String]> = unique_dois.chunks(50).collect();
    let oa_futs = oa_chunks
        .into_iter()
        .map(|chunk| fetch_openalex_doi_chunk(chunk, ctx, ep));
    let oa_results = join_all(oa_futs).await;
    for items in oa_results.into_iter().flatten() {
        for meta in items {
            if let Some(d) = &meta.doi {
                doi_to_meta.insert(d.clone(), meta);
            }
        }
    }

    // 3. Crossref fallback for any DOIs missed by OpenAlex (parallel)
    let missed_dois: Vec<String> = unique_dois
        .into_iter()
        .filter(|d| !doi_to_meta.contains_key(d))
        .collect();
    if !missed_dois.is_empty() {
        let cr_futs = missed_dois
            .iter()
            .map(|d| fetch_crossref_single_doi(d, ctx, ep));
        for res in join_all(cr_futs).await {
            if let Ok(Some(meta)) = res {
                if let Some(d) = &meta.doi {
                    doi_to_meta.insert(d.clone(), meta);
                }
            }
        }
    }

    // 4. Europe PMC batch query for papers with PMID or PMCID (and no DOI hit yet)
    let mut pmids_needed = Vec::new();
    let mut pmcids_needed = Vec::new();
    for p in papers {
        let has_doi_hit = p
            .doi
            .as_deref()
            .and_then(normalize_doi)
            .is_some_and(|d| doi_to_meta.contains_key(&d));
        if !has_doi_hit {
            if let Some(pmid) = p.pmid.as_deref() {
                pmids_needed.push(pmid.to_string());
            }
            if let Some(pmcid) = p.pmcid.as_deref().and_then(normalize_pmcid) {
                pmcids_needed.push(pmcid);
            }
        }
    }
    if !pmids_needed.is_empty() || !pmcids_needed.is_empty() {
        if let Ok(epmc_items) =
            fetch_europepmc_id_batch(&pmids_needed, &pmcids_needed, ctx, ep).await
        {
            for meta in epmc_items {
                if let Some(p) = &meta.pmid {
                    pmid_to_meta.insert(p.clone(), meta.clone());
                }
                if let Some(pmc) = &meta.pmcid {
                    pmcid_to_meta.insert(pmc.clone(), meta);
                }
            }
        }
    }

    // 5. Align 1-to-1 with input papers, synthesizing arXiv/PMC/bioRxiv candidates where known
    let mut out = Vec::with_capacity(papers.len());
    for p in papers {
        let norm_doi = p.doi.as_deref().and_then(normalize_doi);
        let norm_pmc = p.pmcid.as_deref().and_then(normalize_pmcid);

        let mut meta = norm_doi
            .as_ref()
            .and_then(|d| doi_to_meta.get(d).cloned())
            .or_else(|| p.pmid.as_ref().and_then(|id| pmid_to_meta.get(id).cloned()))
            .or_else(|| {
                norm_pmc
                    .as_ref()
                    .and_then(|id| pmcid_to_meta.get(id).cloned())
            })
            .unwrap_or_else(|| ResolvedPaperMetadata {
                query_key: p.key(),
                doi: norm_doi.clone(),
                pmid: p.pmid.clone(),
                pmcid: norm_pmc.clone(),
                arxiv_id: p.arxiv_id.clone(),
                title: p.title.clone(),
                year: p.year,
                ..Default::default()
            });

        meta.query_key = p.key();
        if meta.doi.is_none() {
            meta.doi = norm_doi;
        }
        if meta.pmid.is_none() {
            meta.pmid = p.pmid.clone();
        }
        if meta.pmcid.is_none() {
            meta.pmcid = norm_pmc;
        }
        if meta.arxiv_id.is_none() {
            meta.arxiv_id = p.arxiv_id.clone();
        }
        enrich_synthetic_candidates(&mut meta, ctx);
        out.push(meta);
    }
    Ok(out)
}

async fn fetch_openalex_doi_chunk(
    dois: &[String],
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<ResolvedPaperMetadata>> {
    if dois.is_empty() {
        return Ok(Vec::new());
    }
    let filter_vals: Vec<String> = dois
        .iter()
        .map(|d| format!("https://doi.org/{d}"))
        .collect();
    let mut url = url::Url::parse(&format!("{}/works", ep.openalex_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("filter", &format!("doi:{}", filter_vals.join("|")));
        qp.append_pair("per-page", &dois.len().max(50).to_string());
        if let Some(email) = ctx.config.unpaywall_email.as_deref() {
            qp.append_pair("mailto", email);
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.openalex.org".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlexBatch",
    )
    .await?
    else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    if let Some(results) = json.get("results").and_then(|v| v.as_array()) {
        for work in results {
            if let Some(meta) = openalex_work_to_resolved(work, ctx) {
                out.push(meta);
            }
        }
    }
    Ok(out)
}

async fn fetch_crossref_single_doi(
    doi: &str,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Option<ResolvedPaperMetadata>> {
    let encoded: String = url::form_urlencoded::byte_serialize(doi.as_bytes()).collect();
    let url_str = format!("{}/works/{encoded}", ep.crossref_base);
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.crossref.org".into());
    let Some(json) =
        crate::providers::get_json(&ctx.client, &ctx.limiter, &host, &url_str, None, "Crossref")
            .await?
    else {
        return Ok(None);
    };
    let Some(msg) = json.get("message") else {
        return Ok(None);
    };
    let Some(hit) = crossref_work_to_hit(msg) else {
        return Ok(None);
    };
    Ok(Some(hit_to_resolved(hit)))
}

async fn fetch_europepmc_id_batch(
    pmids: &[String],
    pmcids: &[String],
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<ResolvedPaperMetadata>> {
    let mut terms = Vec::new();
    for p in pmids.iter().take(25) {
        terms.push(format!("EXT_ID:{p}"));
    }
    for pmc in pmcids.iter().take(25) {
        terms.push(format!("PMCID:{pmc}"));
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut url = url::Url::parse(&format!("{}/search", ep.europepmc_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("query", &terms.join(" OR "));
        qp.append_pair("format", "json");
        qp.append_pair("resultType", "core");
        qp.append_pair("pageSize", &terms.len().to_string());
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "www.ebi.ac.uk".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        None,
        "EuropePmcBatch",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    if let Some(arr) = json
        .pointer("/resultList/result")
        .and_then(|v| v.as_array())
    {
        for item in arr {
            if let Some(hit) = europepmc_result_to_hit(item, SearchSource::EuropePmc) {
                out.push(hit_to_resolved(hit));
            }
        }
    }
    Ok(out)
}

// ============================================================================
// 3. Single-Item Title / Citation-to-DOI Resolver with Similarity Guard
// ============================================================================

/// Resolve a raw paper title or citation string to verified metadata/DOI, using strict
/// title-similarity guards so unrelated papers are never mismatched.
pub async fn resolve_reference_to_paper(
    raw_or_title: &str,
    ctx: &ProviderContext,
) -> Result<Option<ResolvedPaperMetadata>> {
    let ep = SearchEndpoints::from_config(&ctx.config);
    resolve_reference_to_paper_with_endpoints(raw_or_title, ctx, &ep).await
}

pub async fn resolve_reference_to_paper_with_endpoints(
    raw_or_title: &str,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Option<ResolvedPaperMetadata>> {
    let parsed = input_parser::parse_text(raw_or_title);
    let Some(item) = parsed.items.into_iter().next() else {
        return Ok(None);
    };
    resolve_parsed_item_with_endpoints(&item, ctx, ep).await
}

pub async fn resolve_parsed_item(
    item: &ParsedInputItem,
    ctx: &ProviderContext,
) -> Result<Option<ResolvedPaperMetadata>> {
    let ep = SearchEndpoints::from_config(&ctx.config);
    resolve_parsed_item_with_endpoints(item, ctx, &ep).await
}

pub async fn resolve_parsed_item_with_endpoints(
    item: &ParsedInputItem,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Option<ResolvedPaperMetadata>> {
    if item.has_primary_id() {
        let mut res =
            resolve_batch_metadata_with_endpoints(&[item.to_paper_ref()], ctx, ep).await?;
        if let Some(mut first) = res.pop() {
            first.title_similarity = Some(1.0);
            return Ok(Some(first));
        }
    }

    let query_title = item
        .title
        .as_deref()
        .unwrap_or(&item.raw)
        .trim()
        .to_string();
    if query_title.len() < 4 {
        return Ok(None);
    }

    // Query OpenAlex, Crossref, and arXiv title search in parallel
    let (oa_hits, cr_hits, arxiv_hits) = tokio::join!(
        search_openalex_title(&query_title, ctx, ep),
        search_crossref_bib(&item.raw, &query_title, ctx, ep),
        search_arxiv_title(&query_title, ctx, ep),
    );

    let mut candidates = Vec::new();
    if let Ok(h) = oa_hits {
        candidates.extend(h);
    }
    if let Ok(h) = cr_hits {
        candidates.extend(h);
    }
    if let Ok(h) = arxiv_hits {
        candidates.extend(h);
    }
    let fused = deduplicate_and_fuse_hits(candidates);

    let expected_first_author_surname = item.authors.first().and_then(|a| extract_surname(a));
    let best = select_best_title_hit(
        &query_title,
        item.year,
        expected_first_author_surname.as_deref(),
        fused,
    );

    Ok(best.map(|(sim, hit)| {
        let mut resolved = hit_to_resolved(hit);
        resolved.title_similarity = Some(sim.min(1.0));
        enrich_synthetic_candidates(&mut resolved, ctx);
        resolved
    }))
}

fn has_derivative_title_prefix(title_lower: &str, query_lower: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "review of ",
        "addendum:",
        "addendum to ",
        "correction:",
        "correction to ",
        "erratum:",
        "erratum to ",
        "corrigendum:",
        "corrigendum to ",
        "retraction:",
        "retraction note:",
        "faculty opinions recommendation of ",
    ];
    PREFIXES
        .iter()
        .any(|p| title_lower.starts_with(p) && !query_lower.starts_with(p))
}

fn is_strongly_derivative_hit(hit: &SearchHit, query_lower: &str) -> bool {
    let title_lower = hit.title.trim().to_ascii_lowercase();
    if has_derivative_title_prefix(&title_lower, query_lower) {
        return true;
    }
    match hit.work_type.as_deref().map(str::trim) {
        Some(
            "peer-review" | "erratum" | "correction" | "retraction" | "corrigendum" | "addendum"
            | "dataset",
        ) => true,
        Some(other) => {
            let lower = other.to_ascii_lowercase();
            lower.contains("peer-review")
                || lower.contains("erratum")
                || lower.contains("correction")
                || lower.contains("retraction")
                || lower.contains("addendum")
        }
        None => false,
    }
}

fn work_type_tie_adjustment(hit: &SearchHit, query_lower: &str) -> f64 {
    let title_lower = hit.title.trim().to_ascii_lowercase();
    if has_derivative_title_prefix(&title_lower, query_lower) {
        return -0.08;
    }
    let wants_book = query_lower.contains("chapter") || query_lower.contains("book");
    match hit.work_type.as_deref().map(str::trim) {
        Some(
            "peer-review" | "erratum" | "correction" | "retraction" | "corrigendum" | "addendum",
        ) => -0.08,
        Some("book-chapter" | "book-section" | "component" | "reference-entry") => {
            if wants_book {
                0.0
            } else {
                -0.04
            }
        }
        Some("letter" | "editorial" | "dataset" | "paratext" | "other") => -0.04,
        Some("review") => -0.03,
        Some("journal-article" | "article" | "proceedings-article" | "research-article") => 0.025,
        Some("preprint") => 0.02,
        Some("posted-content") => {
            if hit.is_oa || hit.oa_pdf_url.is_some() {
                0.015
            } else {
                0.0
            }
        }
        Some(other) => {
            let lower = other.to_ascii_lowercase();
            if lower.contains("peer-review")
                || lower.contains("erratum")
                || lower.contains("correction")
                || lower.contains("retraction")
                || lower.contains("addendum")
            {
                -0.08
            } else if lower.contains("book-chapter") || lower.contains("component") {
                if wants_book {
                    0.0
                } else {
                    -0.04
                }
            } else if lower.contains("research-article") || lower.contains("journal article") {
                0.025
            } else if lower.contains("preprint") {
                0.02
            } else {
                0.0
            }
        }
        None => 0.0,
    }
}

/// Select the best matching candidate for a title/citation query with deterministic
/// tie-breaking across close-similarity candidates (within `0.035`).
fn select_best_title_hit(
    query_title: &str,
    expected_year: Option<u16>,
    expected_first_author_surname: Option<&str>,
    fused: Vec<SearchHit>,
) -> Option<(f64, SearchHit)> {
    const CLOSE_SIM_BAND: f64 = 0.035;
    let query_lower = query_title.trim().to_ascii_lowercase();

    struct ScoredHit {
        sim: f64,
        base_score: f64,
        tie_score: f64,
        derivative: bool,
        hit: SearchHit,
    }

    let mut passing: Vec<ScoredHit> = Vec::new();
    for hit in fused {
        let sim = title_similarity(query_title, &hit.title);
        let year_match = match (expected_year, hit.year) {
            (Some(y1), Some(y2)) => y1.abs_diff(y2) <= 1,
            _ => false,
        };
        let author_match = expected_first_author_surname.is_some_and(|exp| {
            hit.authors
                .iter()
                .any(|a| extract_surname(a).is_some_and(|s| s.eq_ignore_ascii_case(exp)))
        });

        let passes = sim >= 0.82 || (sim >= 0.72 && year_match && author_match);
        if !passes {
            continue;
        }
        let base_score =
            sim + if year_match { 0.05 } else { 0.0 } + if author_match { 0.05 } else { 0.0 };
        let type_adj = work_type_tie_adjustment(&hit, &query_lower);
        let cite_bonus =
            (((hit.citation_count.unwrap_or(0) as f64) + 1.0).log10() * 0.012).min(0.06);
        let oa_bonus = if hit.oa_pdf_url.is_some() {
            0.012
        } else if hit.is_oa {
            0.008
        } else {
            0.0
        };
        let tie_score = base_score + type_adj + cite_bonus + oa_bonus;
        let derivative = is_strongly_derivative_hit(&hit, &query_lower);
        passing.push(ScoredHit {
            sim,
            base_score,
            tie_score,
            derivative,
            hit,
        });
    }

    if passing.is_empty() {
        return None;
    }

    // Anchor the close-similarity band on non-derivative candidates when available
    // so a derivative peer-review/erratum with identical text can never crowd out
    // the primary research article.
    let ceiling = passing
        .iter()
        .filter(|s| !s.derivative)
        .map(|s| s.base_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let ceiling = if ceiling.is_finite() {
        ceiling
    } else {
        passing
            .iter()
            .map(|s| s.base_score)
            .fold(f64::NEG_INFINITY, f64::max)
    };

    passing
        .into_iter()
        .filter(|s| s.base_score >= ceiling - CLOSE_SIM_BAND)
        .max_by(|a, b| {
            a.tie_score
                .partial_cmp(&b.tie_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    a.sim
                        .partial_cmp(&b.sim)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    a.hit
                        .citation_count
                        .unwrap_or(0)
                        .cmp(&b.hit.citation_count.unwrap_or(0))
                })
                .then_with(|| {
                    let key_a = a
                        .hit
                        .doi
                        .as_deref()
                        .or(a.hit.arxiv_id.as_deref())
                        .unwrap_or("");
                    let key_b = b
                        .hit
                        .doi
                        .as_deref()
                        .or(b.hit.arxiv_id.as_deref())
                        .unwrap_or("");
                    key_b.cmp(key_a)
                })
        })
        .map(|best| (best.sim, best.hit))
}

async fn search_openalex_title(
    title: &str,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<SearchHit>> {
    let mut url = url::Url::parse(&format!("{}/works", ep.openalex_base))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("search", title);
        qp.append_pair("per-page", "10");
        if let Some(email) = ctx.config.unpaywall_email.as_deref() {
            qp.append_pair("mailto", email);
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.openalex.org".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlexTitleResolve",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    Ok(json
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(openalex_work_to_hit).collect())
        .unwrap_or_default())
}

async fn search_crossref_bib(
    raw: &str,
    title: &str,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<SearchHit>> {
    let is_full_citation = raw.trim().len() > title.trim().len() + 4 && raw.len() <= 500;
    let mut url = url::Url::parse(&format!("{}/works", ep.crossref_base))?;
    {
        let mut qp = url.query_pairs_mut();
        if is_full_citation {
            qp.append_pair("query.bibliographic", raw.trim());
        } else {
            qp.append_pair("query.title", title.trim());
        }
        qp.append_pair("rows", "10");
        if let Some(email) = ctx.config.unpaywall_email.as_deref() {
            qp.append_pair("mailto", email);
        }
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "api.crossref.org".into());
    let Some(json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &url_str,
        None,
        "CrossrefBibResolve",
    )
    .await?
    else {
        return Ok(Vec::new());
    };
    Ok(json
        .pointer("/message/items")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(crossref_work_to_hit).collect())
        .unwrap_or_default())
}

async fn search_arxiv_title(
    title: &str,
    ctx: &ProviderContext,
    ep: &SearchEndpoints,
) -> Result<Vec<SearchHit>> {
    let cleaned = title.replace('"', " ").trim().to_string();
    if cleaned.len() < 4 || ep.arxiv_base.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut url = url::Url::parse(&ep.arxiv_base)?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("search_query", &format!("ti:\"{cleaned}\""));
        qp.append_pair("start", "0");
        qp.append_pair("max_results", "5");
        qp.append_pair("sortBy", "relevance");
    }
    let url_str = url.to_string();
    let host = crate::http::host_from_url(&url_str).unwrap_or_else(|| "export.arxiv.org".into());
    let _permit = ctx.limiter.acquire(&host).await?;
    let resp = ctx.client.get(&url_str).send().await?;
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let xml = resp.text().await?;
    let (_, hits) = parse_arxiv_atom(&xml);
    Ok(hits)
}

// ============================================================================
// 4. Citation Expansion & Pre-Download Channel Prediction
// ============================================================================

/// Expand backward references or forward citing papers via OpenAlex.
pub async fn expand_citations(
    doi: &str,
    direction: CitationDirection,
    limit: usize,
    ctx: &ProviderContext,
) -> Result<SearchResponse> {
    let ep = SearchEndpoints::from_config(&ctx.config);
    let started = Instant::now();
    let clean_doi = normalize_doi(doi).unwrap_or_else(|| doi.trim().to_string());
    let work_url = format!("{}/works/https://doi.org/{clean_doi}", ep.openalex_base);
    let host = crate::http::host_from_url(&work_url).unwrap_or_else(|| "api.openalex.org".into());
    let Some(work_json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &work_url,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlexCiteSeed",
    )
    .await?
    else {
        return Ok(SearchResponse {
            query: clean_doi,
            ..Default::default()
        });
    };

    let limit = limit.clamp(1, 50);
    let filter = match direction {
        CitationDirection::ForwardCitations => {
            let Some(oa_id) = work_json.get("id").and_then(|v| v.as_str()) else {
                return Ok(SearchResponse {
                    query: clean_doi,
                    ..Default::default()
                });
            };
            let short_id = oa_id.rsplit('/').next().unwrap_or(oa_id);
            format!("cites:{short_id}")
        }
        CitationDirection::BackwardReferences => {
            let refs: Vec<String> = work_json
                .get("referenced_works")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .take(limit)
                        .map(|id| id.rsplit('/').next().unwrap_or(id).to_string())
                        .collect()
                })
                .unwrap_or_default();
            if refs.is_empty() {
                return Ok(SearchResponse {
                    query: clean_doi,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                });
            }
            format!("openalex:{}", refs.join("|"))
        }
    };

    let mut list_url = url::Url::parse(&format!("{}/works", ep.openalex_base))?;
    list_url
        .query_pairs_mut()
        .append_pair("filter", &filter)
        .append_pair("per-page", &limit.to_string())
        .append_pair("sort", "cited_by_count:desc");
    let list_str = list_url.to_string();
    let Some(list_json) = crate::providers::get_json(
        &ctx.client,
        &ctx.limiter,
        &host,
        &list_str,
        ctx.config.openalex_api_key.as_deref(),
        "OpenAlexExpand",
    )
    .await?
    else {
        return Ok(SearchResponse {
            query: clean_doi,
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        });
    };

    let total = list_json
        .pointer("/meta/count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let hits: Vec<SearchHit> = list_json
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(openalex_work_to_hit).collect())
        .unwrap_or_default();

    Ok(SearchResponse {
        query: clean_doi,
        total_estimated: total,
        elapsed_ms: started.elapsed().as_millis() as u64,
        source_stats: vec![SourceStat {
            source: Some(SearchSource::OpenAlex),
            source_name: "openalex".into(),
            ok: true,
            returned: hits.len(),
            total_estimated: Some(total),
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: None,
        }],
        hits,
    })
}

/// Predict likely acquisition channels before launching downloads (`prepare_queue` parity).
pub fn predict_channels(
    items: &[ResolvedPaperMetadata],
    config: &Config,
) -> Vec<ChannelPrediction> {
    items
        .iter()
        .map(|m| {
            let (channel, reason) = if m.oa_pdf_url.is_some()
                || m.candidates.iter().any(|c| c.format == Format::Pdf && c.route_cost != RouteCost::RequiresAuth)
            {
                (
                    PredictedChannel::DirectOaPdf,
                    "Open-access PDF candidate found in metadata".to_string(),
                )
            } else if m.pmcid.is_some() {
                (
                    PredictedChannel::DirectPmcXml,
                    "PMCID available for NCBI/Europe PMC JATS XML fulltext".to_string(),
                )
            } else if m.arxiv_id.is_some()
                || m.doi.as_deref().is_some_and(|d| d.starts_with("10.1101/"))
            {
                (
                    PredictedChannel::DirectPreprint,
                    "Preprint identifier (arXiv / bioRxiv / medRxiv)".to_string(),
                )
            } else if let Some(doi) = m.doi.as_deref() {
                if (doi.starts_with("10.1016/") && config.elsevier_api_key.is_some())
                    || (doi.starts_with("10.1002/") && config.wiley_tdm_token.is_some())
                    || ((doi.starts_with("10.1007/") || doi.starts_with("10.1038/"))
                        && config.springer_api_key.is_some())
                {
                    (
                        PredictedChannel::TdmApi,
                        "Publisher TDM API key configured".to_string(),
                    )
                } else if config.institution_enabled {
                    (
                        PredictedChannel::InstitutionalDirectOrWebVpn,
                        "No OA copy found; will use campus direct / WebVPN / CARSI".to_string(),
                    )
                } else {
                    (
                        PredictedChannel::ManualUnlockLikely,
                        "Closed-access DOI without OA/TDM/institutional config; may need 1-click browser unlock or campus access".to_string(),
                    )
                }
            } else {
                (
                    PredictedChannel::MetadataIncomplete,
                    "No DOI/PMID/PMCID/arXiv ID resolved yet".to_string(),
                )
            };

            ChannelPrediction {
                key: m.query_key.clone(),
                doi: m.doi.clone(),
                channel,
                reason,
            }
        })
        .collect()
}

// ============================================================================
// Internal JSON/XML mappers & Title Similarity helpers
// ============================================================================

fn openalex_work_to_hit(work: &serde_json::Value) -> Option<SearchHit> {
    let title = work
        .get("display_name")
        .or_else(|| work.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let doi = work
        .get("doi")
        .and_then(|v| v.as_str())
        .or_else(|| work.pointer("/ids/doi").and_then(|v| v.as_str()))
        .and_then(normalize_doi);
    let pmid = work
        .pointer("/ids/pmid")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim_end_matches('/').rsplit('/').next())
        .filter(|s| s.chars().all(|c| c.is_ascii_digit()))
        .map(String::from);
    let pmcid = work
        .pointer("/ids/pmcid")
        .and_then(|v| v.as_str())
        .and_then(normalize_pmcid);

    let authors = work
        .get("authorships")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    a.pointer("/author/display_name")
                        .and_then(|n| n.as_str())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();

    let year = work
        .get("publication_year")
        .and_then(|v| v.as_u64())
        .map(|y| y as u16);

    let venue = work
        .pointer("/primary_location/source/display_name")
        .and_then(|v| v.as_str())
        .map(String::from);

    let is_oa = work
        .pointer("/open_access/is_oa")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let oa_pdf_url = work
        .pointer("/best_oa_location/pdf_url")
        .and_then(|v| v.as_str())
        .or_else(|| work.pointer("/open_access/oa_url").and_then(|v| v.as_str()))
        .or_else(|| work.pointer("/content_urls/pdf").and_then(|v| v.as_str()))
        .map(String::from);

    let landing_url = work
        .pointer("/primary_location/landing_page_url")
        .and_then(|v| v.as_str())
        .or_else(|| work.get("id").and_then(|v| v.as_str()))
        .map(String::from);

    let availability = if oa_pdf_url.is_some() {
        AvailabilityHint::OaPdf
    } else if pmcid.is_some() {
        AvailabilityHint::PmcXml
    } else if doi.as_deref().is_some_and(|d| d.starts_with("10.1101/")) {
        AvailabilityHint::Preprint
    } else if !is_oa && doi.is_some() {
        AvailabilityHint::InstitutionalLikely
    } else {
        AvailabilityHint::Unknown
    };

    let abstract_text = work
        .get("abstract_inverted_index")
        .and_then(reconstruct_openalex_abstract);

    let biblio = work.get("biblio");
    let volume = biblio
        .and_then(|b| b.get("volume"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let issue = biblio
        .and_then(|b| b.get("issue"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let pages = match (
        biblio
            .and_then(|b| b.get("first_page"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty()),
        biblio
            .and_then(|b| b.get("last_page"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty()),
    ) {
        (Some(f), Some(l)) if f != l => Some(format!("{f}-{l}")),
        (Some(f), _) => Some(f.to_string()),
        _ => None,
    };

    let arxiv_id = doi
        .as_deref()
        .and_then(|d| {
            d.to_ascii_lowercase()
                .strip_prefix("10.48550/arxiv.")
                .map(String::from)
        })
        .or_else(|| {
            oa_pdf_url
                .as_deref()
                .or(landing_url.as_deref())
                .and_then(extract_arxiv_id_from_url)
        });

    let work_type = work
        .get("type_crossref")
        .or_else(|| work.get("type"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    Some(SearchHit {
        doi,
        pmid,
        pmcid,
        arxiv_id,
        title,
        authors,
        year,
        journal: venue.clone(),
        venue,
        volume,
        issue,
        pages,
        abstract_text,
        citation_count: work.get("cited_by_count").and_then(|v| v.as_u64()),
        is_oa,
        oa_pdf_url,
        landing_url,
        work_type,
        availability,
        sources: vec![SearchSource::OpenAlex],
        score: 1.0,
    })
}

fn extract_arxiv_id_from_url(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let idx = lower
        .find("arxiv.org/abs/")
        .or_else(|| lower.find("arxiv.org/pdf/"))?;
    let after = &raw[idx + "arxiv.org/abs/".len()..];
    let stem = after
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".pdf")
        .trim_end_matches('/');
    (!stem.is_empty()).then(|| stem.to_string())
}

fn openalex_work_to_resolved(
    work: &serde_json::Value,
    ctx: &ProviderContext,
) -> Option<ResolvedPaperMetadata> {
    let hit = openalex_work_to_hit(work)?;
    let mut resolved = hit_to_resolved(hit);

    // Collect every OA PDF candidate OpenAlex knows about (same fidelity as providers/openalex.rs)
    let mut seen: HashSet<String> = HashSet::new();
    let version = work
        .pointer("/best_oa_location/version")
        .and_then(parse_version_val);

    if let Some(key) = ctx.config.openalex_api_key.as_deref() {
        if work
            .pointer("/has_content/pdf")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            if let Some(raw_u) = work.pointer("/content_urls/pdf").and_then(|v| v.as_str()) {
                if let Ok(mut u) = url::Url::parse(raw_u) {
                    if !u.query_pairs().any(|(k, _)| k == "api_key") {
                        u.query_pairs_mut().append_pair("api_key", key);
                    }
                    let s = u.to_string();
                    if seen.insert(s.clone()) {
                        resolved.candidates.push(Candidate {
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
    }

    if let Some(pdf_url) = work
        .pointer("/best_oa_location/pdf_url")
        .and_then(|v| v.as_str())
    {
        if seen.insert(pdf_url.to_string()) {
            resolved.candidates.push(Candidate {
                provider: ProviderId::OpenAlex,
                url: pdf_url.to_string(),
                version,
                format: Format::Pdf,
                priority: 18,
                route_cost: RouteCost::Free,
            });
        }
    }
    if let Some(locs) = work.get("locations").and_then(|v| v.as_array()) {
        for loc in locs {
            if let Some(pdf_url) = loc.get("pdf_url").and_then(|v| v.as_str()) {
                if seen.insert(pdf_url.to_string()) {
                    let loc_ver = loc.get("version").and_then(parse_version_val);
                    resolved.candidates.push(Candidate {
                        provider: ProviderId::OpenAlex,
                        url: pdf_url.to_string(),
                        version: loc_ver,
                        format: Format::Pdf,
                        priority: 22,
                        route_cost: RouteCost::Free,
                    });
                }
            }
        }
    }
    if resolved.oa_pdf_url.is_none() {
        resolved.oa_pdf_url = resolved.candidates.first().map(|c| c.url.clone());
    }
    Some(resolved)
}

fn crossref_work_to_hit(item: &serde_json::Value) -> Option<SearchHit> {
    let title = item
        .get("title")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let doi = item
        .get("DOI")
        .and_then(|v| v.as_str())
        .and_then(normalize_doi);

    let authors = item
        .get("author")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let fam = a.get("family").and_then(|v| v.as_str()).unwrap_or("");
                    let giv = a.get("given").and_then(|v| v.as_str()).unwrap_or("");
                    match (fam.is_empty(), giv.is_empty()) {
                        (false, false) => Some(format!("{giv} {fam}")),
                        (false, true) => Some(fam.to_string()),
                        (true, false) => Some(giv.to_string()),
                        (true, true) => a.get("name").and_then(|v| v.as_str()).map(String::from),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let year = item
        .pointer("/published-print/date-parts/0/0")
        .or_else(|| item.pointer("/published-online/date-parts/0/0"))
        .or_else(|| item.pointer("/issued/date-parts/0/0"))
        .and_then(|v| v.as_u64())
        .map(|y| y as u16);

    let venue = item
        .get("container-title")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .map(String::from);

    let oa_pdf_url = item
        .get("link")
        .and_then(|v| v.as_array())
        .and_then(|links| {
            links.iter().find_map(|l| {
                let ct = l.get("content-type").and_then(|v| v.as_str()).unwrap_or("");
                if ct.contains("pdf") {
                    l.get("URL").and_then(|v| v.as_str()).map(String::from)
                } else {
                    None
                }
            })
        });

    let is_oa = oa_pdf_url.is_some();
    let availability = if is_oa {
        AvailabilityHint::OaPdf
    } else if doi.as_deref().is_some_and(|d| d.starts_with("10.1101/")) {
        AvailabilityHint::Preprint
    } else if doi.is_some() {
        AvailabilityHint::InstitutionalLikely
    } else {
        AvailabilityHint::Unknown
    };

    let abstract_text = item
        .get("abstract")
        .and_then(|v| v.as_str())
        .map(strip_xml_tags);

    let work_type = item
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    Some(SearchHit {
        doi,
        pmid: None,
        pmcid: None,
        arxiv_id: None,
        title,
        authors,
        year,
        journal: venue.clone(),
        venue,
        volume: item
            .get("volume")
            .and_then(|v| v.as_str())
            .map(String::from),
        issue: item.get("issue").and_then(|v| v.as_str()).map(String::from),
        pages: item.get("page").and_then(|v| v.as_str()).map(String::from),
        abstract_text,
        citation_count: item.get("is-referenced-by-count").and_then(|v| v.as_u64()),
        is_oa,
        oa_pdf_url,
        landing_url: item.get("URL").and_then(|v| v.as_str()).map(String::from),
        work_type,
        availability,
        sources: vec![SearchSource::Crossref],
        score: 0.9,
    })
}

fn europepmc_result_to_hit(item: &serde_json::Value, source: SearchSource) -> Option<SearchHit> {
    let title = item
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_string();
    if title.is_empty() {
        return None;
    }

    let doi = item
        .get("doi")
        .and_then(|v| v.as_str())
        .and_then(normalize_doi);
    let pmid = item.get("pmid").and_then(|v| v.as_str()).map(String::from);
    let pmcid = item
        .get("pmcid")
        .and_then(|v| v.as_str())
        .and_then(normalize_pmcid);

    let authors = item
        .get("authorString")
        .and_then(|v| v.as_str())
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let year = item
        .get("pubYear")
        .and_then(|v| v.as_str())
        .and_then(parse_year_str);

    let venue = item
        .get("journalTitle")
        .or_else(|| item.pointer("/journalInfo/journal/title"))
        .or_else(|| {
            item.get("bookOrReportDetails")
                .and_then(|b| b.get("publisher"))
        })
        .and_then(|v| v.as_str())
        .map(String::from);

    let is_oa = item
        .get("isOpenAccess")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("y"));

    let oa_pdf_url = item
        .pointer("/fullTextUrlList/fullTextUrl")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|entry| {
                let style = entry
                    .get("documentStyle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let avail = entry
                    .get("availabilityCode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if style.eq_ignore_ascii_case("pdf")
                    && (avail.eq_ignore_ascii_case("OA") || avail.eq_ignore_ascii_case("F"))
                {
                    entry.get("url").and_then(|v| v.as_str()).map(String::from)
                } else {
                    None
                }
            })
        });

    let availability = if oa_pdf_url.is_some() {
        AvailabilityHint::OaPdf
    } else if pmcid.is_some() {
        AvailabilityHint::PmcXml
    } else if matches!(source, SearchSource::Biorxiv | SearchSource::Medrxiv) {
        AvailabilityHint::Preprint
    } else {
        AvailabilityHint::Unknown
    };

    let work_type = item
        .get("pubType")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    Some(SearchHit {
        doi,
        pmid,
        pmcid,
        arxiv_id: None,
        title,
        authors,
        year,
        journal: venue.clone(),
        venue,
        volume: item
            .get("journalVolume")
            .and_then(|v| v.as_str())
            .map(String::from),
        issue: item.get("issue").and_then(|v| v.as_str()).map(String::from),
        pages: item
            .get("pageInfo")
            .and_then(|v| v.as_str())
            .map(String::from),
        abstract_text: item
            .get("abstractText")
            .and_then(|v| v.as_str())
            .map(strip_xml_tags),
        citation_count: item.get("citedByCount").and_then(|v| v.as_u64()),
        is_oa: is_oa || oa_pdf_url.is_some(),
        oa_pdf_url,
        landing_url: None,
        work_type,
        availability,
        sources: vec![source],
        score: 0.95,
    })
}

fn hit_to_resolved(hit: SearchHit) -> ResolvedPaperMetadata {
    let mut candidates = Vec::new();
    if let Some(pdf) = &hit.oa_pdf_url {
        candidates.push(Candidate {
            provider: ProviderId::OpenAlex,
            url: pdf.clone(),
            version: Some(Version::Published),
            format: Format::Pdf,
            priority: 20,
            route_cost: RouteCost::Free,
        });
    }
    ResolvedPaperMetadata {
        query_key: hit.to_paper_ref().key(),
        doi: hit.doi,
        pmid: hit.pmid,
        pmcid: hit.pmcid,
        arxiv_id: hit.arxiv_id,
        title: (!hit.title.is_empty()).then_some(hit.title),
        authors: hit.authors,
        year: hit.year,
        venue: hit.venue.or(hit.journal),
        volume: hit.volume,
        issue: hit.issue,
        pages: hit.pages,
        abstract_text: hit.abstract_text,
        citation_count: hit.citation_count,
        is_oa: hit.is_oa,
        oa_pdf_url: hit.oa_pdf_url,
        landing_url: hit.landing_url,
        availability: hit.availability,
        candidates,
        title_similarity: None,
    }
}

fn enrich_synthetic_candidates(meta: &mut ResolvedPaperMetadata, ctx: &ProviderContext) {
    if let Some(pmcid) = &meta.pmcid {
        if let Some(c) = crate::providers::ncbi_pmc::candidate_for_pmcid(pmcid, ctx) {
            if !meta.candidates.iter().any(|x| x.url == c.url) {
                meta.candidates.push(c);
            }
        }
        let epmc_url = format!(
            "{}/{pmcid}/fullTextXML",
            ctx.config.europepmc_base.trim_end_matches('/')
        );
        if !meta.candidates.iter().any(|x| x.url == epmc_url) {
            meta.candidates.push(Candidate {
                provider: ProviderId::EuropePmc,
                url: epmc_url,
                version: Some(Version::Published),
                format: Format::JatsXml,
                priority: 30,
                route_cost: RouteCost::Free,
            });
        }
    }
    if let Some(arxiv) = &meta.arxiv_id {
        let arxiv_pdf = format!("https://arxiv.org/pdf/{arxiv}.pdf");
        if !meta.candidates.iter().any(|x| x.url == arxiv_pdf) {
            meta.candidates.push(Candidate {
                provider: ProviderId::Arxiv,
                url: arxiv_pdf.clone(),
                version: Some(Version::Preprint),
                format: Format::Pdf,
                priority: 15,
                route_cost: RouteCost::Free,
            });
        }
        if meta.oa_pdf_url.is_none() {
            meta.oa_pdf_url = Some(arxiv_pdf);
            meta.is_oa = true;
            meta.availability = meta.availability.merge(AvailabilityHint::Preprint);
        }
    }
}

fn parse_version_val(v: &serde_json::Value) -> Option<Version> {
    let s = v.as_str()?.to_ascii_lowercase();
    if s.contains("published") {
        Some(Version::Published)
    } else if s.contains("accepted") {
        Some(Version::Accepted)
    } else if s.contains("preprint") || s.contains("submitted") {
        Some(Version::Preprint)
    } else {
        None
    }
}

fn reconstruct_openalex_abstract(inv: &serde_json::Value) -> Option<String> {
    let obj = inv.as_object()?;
    let mut positioned: Vec<(usize, &str)> = Vec::new();
    for (word, positions) in obj {
        if let Some(arr) = positions.as_array() {
            for pos in arr {
                if let Some(idx) = pos.as_u64() {
                    positioned.push((idx as usize, word.as_str()));
                }
            }
        }
    }
    if positioned.is_empty() {
        return None;
    }
    positioned.sort_by_key(|(idx, _)| *idx);
    let words: Vec<&str> = positioned.into_iter().map(|(_, w)| w).collect();
    Some(words.join(" "))
}

fn normalize_pmcid(raw: &str) -> Option<String> {
    let tail = raw.trim().trim_end_matches('/').rsplit('/').next()?;
    let digits = tail
        .strip_prefix("PMC")
        .or_else(|| tail.strip_prefix("pmc"))
        .unwrap_or(tail);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("PMC{digits}"))
    } else {
        None
    }
}

fn parse_year_str(s: &str) -> Option<u16> {
    let digits: String = s.chars().take(4).collect();
    if digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit()) {
        digits.parse::<u16>().ok()
    } else {
        None
    }
}

fn strip_xml_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let open_end = xml[start..].find('>')? + start;
    let end = xml[open_end + 1..].find(&close)? + open_end + 1;
    Some(xml[open_end + 1..end].to_string())
}

fn extract_all_xml_author_names(entry: &str) -> Vec<String> {
    let mut authors = Vec::new();
    let mut pos = 0;
    while let Some(rel) = entry[pos..].find("<author>") {
        let start = pos + rel + 8;
        let Some(end_rel) = entry[start..].find("</author>") else {
            break;
        };
        let block = &entry[start..start + end_rel];
        pos = start + end_rel + 9;
        if let Some(name) = extract_xml_tag(block, "name") {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                authors.push(trimmed.to_string());
            }
        }
    }
    authors
}

fn normalize_title_for_match(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_surname(author: &str) -> Option<String> {
    let trimmed = author.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((fam, _)) = trimmed.split_once(',') {
        let s = fam.trim();
        return (!s.is_empty()).then(|| s.to_string());
    }
    trimmed
        .split_whitespace()
        .last()
        .map(|s| s.trim_matches('.').to_string())
        .filter(|s| s.len() >= 2)
}

/// Compute strict title similarity in `[0.0, 1.0]` combining token Jaccard and character-level Levenshtein.
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_title_for_match(a);
    let nb = normalize_title_for_match(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }

    let tokens_a: HashSet<&str> = na.split_whitespace().collect();
    let tokens_b: HashSet<&str> = nb.split_whitespace().collect();
    let inter = tokens_a.intersection(&tokens_b).count() as f64;
    let union = tokens_a.union(&tokens_b).count() as f64;
    let jaccard = if union > 0.0 { inter / union } else { 0.0 };

    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    let max_len = ca.len().max(cb.len()) as f64;
    let dist = levenshtein(&ca, &cb) as f64;
    let char_sim = (1.0 - dist / max_len).max(0.0);

    0.5 * jaccard + 0.5 * char_sim
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_and_fuses_across_sources() {
        let h1 = SearchHit {
            doi: Some("10.1000/test-doi".into()),
            title: "Deep Learning Knee MRI".into(),
            authors: vec!["Jane Smith".into()],
            year: Some(2023),
            citation_count: Some(12),
            availability: AvailabilityHint::InstitutionalLikely,
            sources: vec![SearchSource::Crossref],
            score: 0.9,
            ..Default::default()
        };
        let h2 = SearchHit {
            doi: Some("10.1000/test-doi".into()),
            pmcid: Some("PMC999999".into()),
            title: "Deep Learning Knee MRI".into(),
            authors: vec!["Jane Smith".into(), "John Doe".into()],
            year: Some(2023),
            citation_count: Some(25),
            is_oa: true,
            oa_pdf_url: Some("https://example.org/paper.pdf".into()),
            availability: AvailabilityHint::OaPdf,
            sources: vec![SearchSource::OpenAlex],
            score: 1.0,
            ..Default::default()
        };
        let fused = deduplicate_and_fuse_hits(vec![h1, h2]);
        assert_eq!(fused.len(), 1);
        let item = &fused[0];
        assert_eq!(item.citation_count, Some(25));
        assert_eq!(item.pmcid.as_deref(), Some("PMC999999"));
        assert_eq!(item.availability, AvailabilityHint::OaPdf);
        assert_eq!(item.authors.len(), 2);
        assert_eq!(item.sources.len(), 2);
    }

    #[test]
    fn title_similarity_guard_rejects_wrong_papers() {
        let exact = title_similarity(
            "Automated Meniscus Tear Detection in Knee MRI",
            "Automated meniscus tear detection in knee MRI.",
        );
        assert!(exact > 0.99);

        let wrong = title_similarity(
            "Automated Meniscus Tear Detection in Knee MRI",
            "Cardiovascular Risk Prediction Using Retinal Fundus Photographs",
        );
        assert!(wrong < 0.3);
    }

    #[test]
    fn parses_arxiv_atom_entries() {
        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <opensearch:totalResults>1</opensearch:totalResults>
  <entry>
    <id>http://arxiv.org/abs/2401.12345v1</id>
    <published>2024-01-22T00:00:00Z</published>
    <title>Fast Radiology Report Generation</title>
    <summary>We propose a fast model.</summary>
    <author><name>Alice Zhang</name></author>
    <arxiv:doi>10.48550/arXiv.2401.12345</arxiv:doi>
  </entry>
</feed>"#;
        let (total, hits) = parse_arxiv_atom(atom);
        assert_eq!(total, Some(1));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].arxiv_id.as_deref(), Some("2401.12345v1"));
        assert_eq!(hits[0].year, Some(2024));
        assert_eq!(hits[0].availability, AvailabilityHint::Preprint);
    }

    #[test]
    fn title_tie_breaking_prefers_high_citation_journal_article_over_peer_review_and_book_chapter()
    {
        let query = "A pneumonia outbreak associated with a new coronavirus of probable bat origin";
        let peer_review = SearchHit {
            doi: Some("10.14293/s2199-1006.1.sor-uncat.review".into()),
            title: query.to_string(),
            year: Some(2020),
            citation_count: Some(0),
            work_type: Some("peer-review".into()),
            sources: vec![SearchSource::Crossref],
            ..Default::default()
        };
        let book_chapter = SearchHit {
            doi: Some("10.1007/978-3-031-00000-0_1".into()),
            title: query.to_string(),
            year: Some(2020),
            citation_count: Some(0),
            work_type: Some("book-chapter".into()),
            sources: vec![SearchSource::Crossref],
            ..Default::default()
        };
        let nature_article = SearchHit {
            doi: Some("10.1038/s41586-020-2012-7".into()),
            title: query.to_string(),
            year: Some(2020),
            citation_count: Some(17_689),
            is_oa: true,
            oa_pdf_url: Some("https://www.nature.com/articles/s41586-020-2012-7.pdf".into()),
            work_type: Some("journal-article".into()),
            sources: vec![SearchSource::Crossref],
            ..Default::default()
        };

        // Ensure deduplicate_and_fuse_hits does NOT collapse distinct DOIs with identical titles.
        let fused = deduplicate_and_fuse_hits(vec![
            peer_review.clone(),
            book_chapter.clone(),
            nature_article.clone(),
        ]);
        assert_eq!(fused.len(), 3);

        let (_, winner) = select_best_title_hit(query, None, None, fused).expect("winner");
        assert_eq!(winner.doi.as_deref(), Some("10.1038/s41586-020-2012-7"));

        // Reversed order produces the exact same deterministic winner.
        let (_, winner_rev) = select_best_title_hit(
            query,
            None,
            None,
            vec![book_chapter, peer_review, nature_article],
        )
        .expect("winner");
        assert_eq!(winner_rev.doi.as_deref(), Some("10.1038/s41586-020-2012-7"));
    }

    #[test]
    fn title_tie_breaking_prefers_oa_arxiv_preprint_over_book_chapter_and_closed_repost() {
        let query = "Attention Is All You Need";
        let book_chapter = SearchHit {
            doi: Some("10.1201/9781003561460-19".into()),
            title: query.to_string(),
            year: Some(2025),
            citation_count: Some(10),
            work_type: Some("book-chapter".into()),
            sources: vec![SearchSource::Crossref],
            ..Default::default()
        };
        let closed_repost = SearchHit {
            doi: Some("10.65215/ctdc8e75".into()),
            title: query.to_string(),
            year: Some(2025),
            citation_count: Some(65),
            is_oa: false,
            work_type: Some("posted-content".into()),
            sources: vec![SearchSource::Crossref],
            ..Default::default()
        };
        let arxiv_vaswani = SearchHit {
            arxiv_id: Some("1706.03762v7".into()),
            title: query.to_string(),
            year: Some(2017),
            citation_count: None,
            is_oa: true,
            oa_pdf_url: Some("https://arxiv.org/pdf/1706.03762v7.pdf".into()),
            work_type: Some("preprint".into()),
            sources: vec![SearchSource::Arxiv],
            ..Default::default()
        };

        let (_, winner) = select_best_title_hit(
            query,
            None,
            None,
            vec![book_chapter, closed_repost, arxiv_vaswani],
        )
        .expect("winner");
        assert_eq!(winner.arxiv_id.as_deref(), Some("1706.03762v7"));
    }
}
