//! Tidy filename formatting, multi-format citation export (BibTeX, RIS, CSL-JSON, EndNote),
//! and actionable batch summary & failure reports (CSV & JSON).

use crate::domain::{AttemptStatus, OutcomeCategory, OutcomeStatus, PaperRef, PaperResult};
use crate::error::{FetchError, Result};
use crate::input_parser::ParsedInputItem;
use crate::search::{ResolvedPaperMetadata, SearchHit};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_FILENAME_TEMPLATE: &str = "{first_author}_{year}_{short_title}_{doi}";
const MAX_FILENAME_STEM_CHARS: usize = 140;

// ============================================================================
// 1. Tidy Filename Formatter (Windows-safe)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PaperNamingMetadata {
    pub doi: Option<String>,
    pub pmid: Option<String>,
    pub pmcid: Option<String>,
    pub arxiv_id: Option<String>,
    pub title: Option<String>,
    pub authors: Vec<String>,
    pub year: Option<u16>,
    pub journal: Option<String>,
}

impl From<&PaperRef> for PaperNamingMetadata {
    fn from(p: &PaperRef) -> Self {
        Self {
            doi: p.doi.clone(),
            pmid: p.pmid.clone(),
            pmcid: p.pmcid.clone(),
            arxiv_id: p.arxiv_id.clone(),
            title: p.title.clone(),
            authors: Vec::new(),
            year: p.year,
            journal: None,
        }
    }
}

impl From<&SearchHit> for PaperNamingMetadata {
    fn from(h: &SearchHit) -> Self {
        Self {
            doi: h.doi.clone(),
            pmid: h.pmid.clone(),
            pmcid: h.pmcid.clone(),
            arxiv_id: h.arxiv_id.clone(),
            title: (!h.title.is_empty()).then(|| h.title.clone()),
            authors: h.authors.clone(),
            year: h.year,
            journal: h.journal.clone().or_else(|| h.venue.clone()),
        }
    }
}

impl From<&ResolvedPaperMetadata> for PaperNamingMetadata {
    fn from(m: &ResolvedPaperMetadata) -> Self {
        Self {
            doi: m.doi.clone(),
            pmid: m.pmid.clone(),
            pmcid: m.pmcid.clone(),
            arxiv_id: m.arxiv_id.clone(),
            title: m.title.clone(),
            authors: m.authors.clone(),
            year: m.year,
            journal: m.venue.clone(),
        }
    }
}

impl From<&ParsedInputItem> for PaperNamingMetadata {
    fn from(i: &ParsedInputItem) -> Self {
        Self {
            doi: i.doi.clone(),
            pmid: i.pmid.clone(),
            pmcid: i.pmcid.clone(),
            arxiv_id: i.arxiv_id.clone(),
            title: i.title.clone(),
            authors: i.authors.clone(),
            year: i.year,
            journal: i.journal.clone(),
        }
    }
}

/// Format a clean, Windows-safe filename using a customizable template such as
/// `{first_author}_{year}_{short_title}_{doi}`.
pub fn format_paper_filename(
    template: Option<&str>,
    meta: &PaperNamingMetadata,
    extension: &str,
) -> String {
    let tmpl = template
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FILENAME_TEMPLATE);

    let first_author = meta
        .authors
        .first()
        .and_then(|a| extract_surname_token(a))
        .unwrap_or_default();
    let year = meta.year.map(|y| y.to_string()).unwrap_or_default();
    let title = meta.title.as_deref().unwrap_or("");
    let short_title = make_short_title(title, 6);
    let doi_part = meta
        .doi
        .as_deref()
        .map(|d| d.replace('/', "_"))
        .unwrap_or_default();
    let pmid_part = meta
        .pmid
        .as_deref()
        .map(|p| format!("pmid-{p}"))
        .unwrap_or_default();
    let pmcid_part = meta.pmcid.as_deref().unwrap_or("").to_string();
    let arxiv_part = meta
        .arxiv_id
        .as_deref()
        .map(|a| format!("arxiv-{}", a.replace('/', "_")))
        .unwrap_or_default();
    let journal_part = meta.journal.as_deref().unwrap_or("").to_string();
    let key_part = meta
        .doi
        .as_deref()
        .map(|d| d.replace('/', "_"))
        .or_else(|| meta.pmid.as_ref().map(|p| format!("pmid-{p}")))
        .or_else(|| meta.pmcid.clone())
        .or_else(|| meta.arxiv_id.as_ref().map(|a| format!("arxiv-{a}")))
        .unwrap_or_else(|| short_title.clone());

    let mut stem = tmpl
        .replace("{first_author}", &first_author)
        .replace("{author}", &first_author)
        .replace("{year}", &year)
        .replace("{short_title}", &short_title)
        .replace("{title}", title)
        .replace("{doi}", &doi_part)
        .replace("{pmid}", &pmid_part)
        .replace("{pmcid}", &pmcid_part)
        .replace("{arxiv_id}", &arxiv_part)
        .replace("{journal}", &journal_part)
        .replace("{key}", &key_part);

    stem = sanitize_windows_filename_stem(&stem);
    if stem.is_empty() {
        stem = sanitize_windows_filename_stem(&key_part);
    }
    if stem.is_empty() {
        stem = "paper".to_string();
    }

    let ext = extension.trim().trim_start_matches('.');
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    }
}

/// Format full output `PathBuf` inside `output_dir`.
pub fn format_paper_path(
    output_dir: &Path,
    template: Option<&str>,
    meta: &PaperNamingMetadata,
    extension: &str,
) -> PathBuf {
    output_dir.join(format_paper_filename(template, meta, extension))
}

/// Sanitize a filename stem for Windows/macOS/Linux safety and bounded length.
pub fn sanitize_windows_filename_stem(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_sep = false;

    for ch in raw.chars() {
        let invalid =
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        if invalid || ch.is_whitespace() || ch == '_' {
            if !prev_sep && !cleaned.is_empty() {
                cleaned.push('_');
                prev_sep = true;
            }
        } else {
            cleaned.push(ch);
            prev_sep = false;
        }
    }

    let mut trimmed = cleaned
        .trim_matches(|c| c == '_' || c == '.' || c == '-')
        .to_string();

    if trimmed.chars().count() > MAX_FILENAME_STEM_CHARS {
        trimmed = trimmed
            .chars()
            .take(MAX_FILENAME_STEM_CHARS)
            .collect::<String>()
            .trim_matches(|c| c == '_' || c == '.' || c == '-')
            .to_string();
    }

    // Avoid Windows reserved device names (CON, PRN, AUX, NUL, COM1..9, LPT1..9)
    let upper = trimmed.to_ascii_uppercase();
    let is_reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0');
    if is_reserved {
        trimmed = format!("paper_{trimmed}");
    }

    trimmed
}

fn extract_surname_token(author: &str) -> Option<String> {
    let t = author.trim();
    if t.is_empty() {
        return None;
    }
    let candidate = if let Some((fam, _)) = t.split_once(',') {
        fam.trim()
    } else {
        t.split_whitespace().last().unwrap_or(t)
    };
    let clean: String = candidate
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .collect();
    (!clean.is_empty()).then_some(clean)
}

fn make_short_title(title: &str, max_words: usize) -> String {
    const STOP: &[&str] = &[
        "a", "an", "the", "of", "in", "on", "for", "and", "to", "with",
    ];
    let mut words = Vec::new();
    for raw in title.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        if words.is_empty() || !STOP.contains(&lower.as_str()) {
            words.push(raw.to_string());
        }
        if words.len() >= max_words {
            break;
        }
    }
    words.join("_")
}

// ============================================================================
// 2. Multi-Format Citation Exporter (BibTeX, RIS, CSL-JSON, EndNote)
// ============================================================================

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CitationFormat {
    Bibtex,
    Ris,
    CslJson,
    Endnote,
}

impl CitationFormat {
    pub fn from_str_loose(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bib" | "bibtex" => Ok(Self::Bibtex),
            "ris" => Ok(Self::Ris),
            "csl" | "csl-json" | "csljson" | "json" => Ok(Self::CslJson),
            "enw" | "endnote" => Ok(Self::Endnote),
            other => Err(FetchError::InvalidInput(format!(
                "unsupported citation format '{other}' (expected bib|ris|csl-json|enw)"
            ))),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Bibtex => "bib",
            Self::Ris => "ris",
            Self::CslJson => "json",
            Self::Endnote => "enw",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Bibtex => "application/x-bibtex; charset=utf-8",
            Self::Ris => "application/x-research-info-systems; charset=utf-8",
            Self::CslJson => "application/vnd.citationstyles.csl+json; charset=utf-8",
            Self::Endnote => "application/x-endnote-refer; charset=utf-8",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CitationRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation_key: Option<String>,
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
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
}

impl From<&SearchHit> for CitationRecord {
    fn from(h: &SearchHit) -> Self {
        Self {
            citation_key: None,
            doi: h.doi.clone(),
            pmid: h.pmid.clone(),
            pmcid: h.pmcid.clone(),
            arxiv_id: h.arxiv_id.clone(),
            title: h.title.clone(),
            authors: h.authors.clone(),
            year: h.year,
            journal: h.journal.clone().or_else(|| h.venue.clone()),
            volume: h.volume.clone(),
            issue: h.issue.clone(),
            pages: h.pages.clone(),
            url: h
                .landing_url
                .clone()
                .or_else(|| h.doi.as_ref().map(|d| format!("https://doi.org/{d}"))),
            abstract_text: h.abstract_text.clone(),
        }
    }
}

impl From<&ResolvedPaperMetadata> for CitationRecord {
    fn from(m: &ResolvedPaperMetadata) -> Self {
        Self {
            citation_key: None,
            doi: m.doi.clone(),
            pmid: m.pmid.clone(),
            pmcid: m.pmcid.clone(),
            arxiv_id: m.arxiv_id.clone(),
            title: m.title.clone().unwrap_or_else(|| m.query_key.clone()),
            authors: m.authors.clone(),
            year: m.year,
            journal: m.venue.clone(),
            volume: m.volume.clone(),
            issue: m.issue.clone(),
            pages: m.pages.clone(),
            url: m
                .landing_url
                .clone()
                .or_else(|| m.doi.as_ref().map(|d| format!("https://doi.org/{d}"))),
            abstract_text: m.abstract_text.clone(),
        }
    }
}

impl From<&ParsedInputItem> for CitationRecord {
    fn from(i: &ParsedInputItem) -> Self {
        Self {
            citation_key: i.citation_key.clone(),
            doi: i.doi.clone(),
            pmid: i.pmid.clone(),
            pmcid: i.pmcid.clone(),
            arxiv_id: i.arxiv_id.clone(),
            title: i
                .title
                .clone()
                .or_else(|| i.doi.clone())
                .unwrap_or_else(|| i.raw.clone()),
            authors: i.authors.clone(),
            year: i.year,
            journal: i.journal.clone(),
            volume: i.volume.clone(),
            issue: i.issue.clone(),
            pages: i.pages.clone(),
            url: i
                .url
                .clone()
                .or_else(|| i.doi.as_ref().map(|d| format!("https://doi.org/{d}"))),
            abstract_text: None,
        }
    }
}

impl From<&PaperRef> for CitationRecord {
    fn from(p: &PaperRef) -> Self {
        Self {
            citation_key: None,
            doi: p.doi.clone(),
            pmid: p.pmid.clone(),
            pmcid: p.pmcid.clone(),
            arxiv_id: p.arxiv_id.clone(),
            title: p
                .title
                .clone()
                .or_else(|| p.doi.clone())
                .unwrap_or_else(|| p.key()),
            authors: Vec::new(),
            year: p.year,
            journal: None,
            volume: None,
            issue: None,
            pages: None,
            url: p.doi.as_ref().map(|d| format!("https://doi.org/{d}")),
            abstract_text: None,
        }
    }
}

/// Export citations in BibTeX (`.bib`), RIS (`.ris`), CSL-JSON (`.json`), or EndNote (`.enw`).
pub fn export_citations(records: &[CitationRecord], format: CitationFormat) -> String {
    match format {
        CitationFormat::Bibtex => export_bibtex(records),
        CitationFormat::Ris => export_ris(records),
        CitationFormat::CslJson => export_csl_json(records),
        CitationFormat::Endnote => export_endnote(records),
    }
}

pub fn write_citations_file(
    path: &Path,
    records: &[CitationRecord],
    format: CitationFormat,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let content = export_citations(records, format);
    std::fs::write(path, content)?;
    Ok(())
}

fn make_unique_cite_key(rec: &CitationRecord, idx: usize, used: &mut HashSet<String>) -> String {
    let base = rec
        .citation_key
        .clone()
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| {
            let author = rec
                .authors
                .first()
                .and_then(|a| extract_surname_token(a))
                .unwrap_or_else(|| "paper".to_string())
                .to_ascii_lowercase();
            let year = rec
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| "nd".to_string());
            let word = rec
                .title
                .split(|c: char| !c.is_alphanumeric())
                .find(|w| w.len() >= 3)
                .unwrap_or("work")
                .to_ascii_lowercase();
            format!("{author}{year}{word}")
        });

    let sanitized: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let stem = if sanitized.is_empty() {
        format!("ref{}", idx + 1)
    } else {
        sanitized
    };

    if used.insert(stem.clone()) {
        return stem;
    }
    let mut suffix = 2usize;
    loop {
        let cand = format!("{stem}_{suffix}");
        if used.insert(cand.clone()) {
            return cand;
        }
        suffix += 1;
    }
}

fn escape_bibtex(s: &str) -> String {
    s.replace('{', "\\{")
        .replace('}', "\\}")
        .replace('\n', " ")
        .trim()
        .to_string()
}

fn export_bibtex(records: &[CitationRecord]) -> String {
    let mut out = String::new();
    let mut used = HashSet::new();
    for (idx, rec) in records.iter().enumerate() {
        let key = make_unique_cite_key(rec, idx, &mut used);
        let entry_type = if rec.arxiv_id.is_some() && rec.journal.is_none() {
            "misc"
        } else {
            "article"
        };
        out.push_str(&format!("@{entry_type}{{{key},\n"));
        out.push_str(&format!("  title = {{{}}},\n", escape_bibtex(&rec.title)));
        if !rec.authors.is_empty() {
            let joined = rec
                .authors
                .iter()
                .map(|a| escape_bibtex(a))
                .collect::<Vec<_>>()
                .join(" and ");
            out.push_str(&format!("  author = {{{joined}}},\n"));
        }
        if let Some(j) = &rec.journal {
            out.push_str(&format!("  journal = {{{}}},\n", escape_bibtex(j)));
        }
        if let Some(y) = rec.year {
            out.push_str(&format!("  year = {{{y}}},\n"));
        }
        if let Some(v) = &rec.volume {
            out.push_str(&format!("  volume = {{{}}},\n", escape_bibtex(v)));
        }
        if let Some(i) = &rec.issue {
            out.push_str(&format!("  number = {{{}}},\n", escape_bibtex(i)));
        }
        if let Some(p) = &rec.pages {
            out.push_str(&format!(
                "  pages = {{{}}},\n",
                escape_bibtex(&p.replace('-', "--"))
            ));
        }
        if let Some(d) = &rec.doi {
            out.push_str(&format!("  doi = {{{}}},\n", escape_bibtex(d)));
        }
        if let Some(p) = &rec.pmid {
            out.push_str(&format!("  pmid = {{{}}},\n", escape_bibtex(p)));
        }
        if let Some(p) = &rec.pmcid {
            out.push_str(&format!("  pmcid = {{{}}},\n", escape_bibtex(p)));
        }
        if let Some(a) = &rec.arxiv_id {
            out.push_str(&format!(
                "  eprint = {{{}}},\n  archivePrefix = {{arXiv}},\n",
                escape_bibtex(a)
            ));
        }
        if let Some(u) = &rec.url {
            out.push_str(&format!("  url = {{{}}},\n", escape_bibtex(u)));
        }
        out.push_str("}\n\n");
    }
    out
}

fn export_ris(records: &[CitationRecord]) -> String {
    let mut out = String::new();
    let mut used = HashSet::new();
    for (idx, rec) in records.iter().enumerate() {
        let key = make_unique_cite_key(rec, idx, &mut used);
        out.push_str("TY  - JOUR\n");
        out.push_str(&format!("ID  - {key}\n"));
        out.push_str(&format!("TI  - {}\n", rec.title.trim()));
        for author in &rec.authors {
            out.push_str(&format!("AU  - {}\n", author.trim()));
        }
        if let Some(y) = rec.year {
            out.push_str(&format!("PY  - {y}\n"));
        }
        if let Some(j) = &rec.journal {
            out.push_str(&format!("JO  - {}\n", j.trim()));
        }
        if let Some(v) = &rec.volume {
            out.push_str(&format!("VL  - {}\n", v.trim()));
        }
        if let Some(i) = &rec.issue {
            out.push_str(&format!("IS  - {}\n", i.trim()));
        }
        if let Some(p) = &rec.pages {
            if let Some((sp, ep)) = p.split_once('-') {
                out.push_str(&format!("SP  - {}\n", sp.trim()));
                if !ep.trim().is_empty() {
                    out.push_str(&format!("EP  - {}\n", ep.trim()));
                }
            } else {
                out.push_str(&format!("SP  - {}\n", p.trim()));
            }
        }
        if let Some(d) = &rec.doi {
            out.push_str(&format!("DO  - {}\n", d.trim()));
        }
        if let Some(p) = &rec.pmid {
            out.push_str(&format!("AN  - {}\n", p.trim()));
        }
        if let Some(p) = &rec.pmcid {
            out.push_str(&format!("C2  - {}\n", p.trim()));
        }
        if let Some(u) = &rec.url {
            out.push_str(&format!("UR  - {}\n", u.trim()));
        }
        if let Some(ab) = &rec.abstract_text {
            out.push_str(&format!("AB  - {}\n", ab.replace('\n', " ").trim()));
        }
        out.push_str("ER  - \n\n");
    }
    out
}

fn export_csl_json(records: &[CitationRecord]) -> String {
    let mut used = HashSet::new();
    let items: Vec<serde_json::Value> = records
        .iter()
        .enumerate()
        .map(|(idx, rec)| {
            let key = make_unique_cite_key(rec, idx, &mut used);
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), serde_json::Value::String(key));
            obj.insert(
                "type".into(),
                serde_json::Value::String("article-journal".into()),
            );
            obj.insert("title".into(), serde_json::Value::String(rec.title.clone()));
            if !rec.authors.is_empty() {
                let auths: Vec<serde_json::Value> =
                    rec.authors.iter().map(|a| split_csl_author(a)).collect();
                obj.insert("author".into(), serde_json::Value::Array(auths));
            }
            if let Some(y) = rec.year {
                obj.insert("issued".into(), serde_json::json!({ "date-parts": [[y]] }));
            }
            if let Some(j) = &rec.journal {
                obj.insert(
                    "container-title".into(),
                    serde_json::Value::String(j.clone()),
                );
            }
            if let Some(v) = &rec.volume {
                obj.insert("volume".into(), serde_json::Value::String(v.clone()));
            }
            if let Some(i) = &rec.issue {
                obj.insert("issue".into(), serde_json::Value::String(i.clone()));
            }
            if let Some(p) = &rec.pages {
                obj.insert("page".into(), serde_json::Value::String(p.clone()));
            }
            if let Some(d) = &rec.doi {
                obj.insert("DOI".into(), serde_json::Value::String(d.clone()));
            }
            if let Some(p) = &rec.pmid {
                obj.insert("PMID".into(), serde_json::Value::String(p.clone()));
            }
            if let Some(p) = &rec.pmcid {
                obj.insert("PMCID".into(), serde_json::Value::String(p.clone()));
            }
            if let Some(u) = &rec.url {
                obj.insert("URL".into(), serde_json::Value::String(u.clone()));
            }
            if let Some(ab) = &rec.abstract_text {
                obj.insert("abstract".into(), serde_json::Value::String(ab.clone()));
            }
            serde_json::Value::Object(obj)
        })
        .collect();
    serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
}

fn split_csl_author(raw: &str) -> serde_json::Value {
    let t = raw.trim();
    if let Some((fam, giv)) = t.split_once(',') {
        serde_json::json!({
            "family": fam.trim(),
            "given": giv.trim(),
        })
    } else if let Some((giv, fam)) = t.rsplit_once(' ') {
        serde_json::json!({
            "family": fam.trim(),
            "given": giv.trim(),
        })
    } else {
        serde_json::json!({ "literal": t })
    }
}

fn export_endnote(records: &[CitationRecord]) -> String {
    let mut out = String::new();
    for rec in records {
        out.push_str("%0 Journal Article\n");
        out.push_str(&format!("%T {}\n", rec.title.trim()));
        for author in &rec.authors {
            out.push_str(&format!("%A {}\n", author.trim()));
        }
        if let Some(y) = rec.year {
            out.push_str(&format!("%D {y}\n"));
        }
        if let Some(j) = &rec.journal {
            out.push_str(&format!("%J {}\n", j.trim()));
        }
        if let Some(v) = &rec.volume {
            out.push_str(&format!("%V {}\n", v.trim()));
        }
        if let Some(i) = &rec.issue {
            out.push_str(&format!("%N {}\n", i.trim()));
        }
        if let Some(p) = &rec.pages {
            out.push_str(&format!("%P {}\n", p.trim()));
        }
        if let Some(d) = &rec.doi {
            out.push_str(&format!("%R {}\n", d.trim()));
        }
        if let Some(u) = &rec.url {
            out.push_str(&format!("%U {}\n", u.trim()));
        }
        if let Some(ab) = &rec.abstract_text {
            out.push_str(&format!("%X {}\n", ab.replace('\n', " ").trim()));
        }
        out.push('\n');
    }
    out
}

// ============================================================================
// 3. Actionable Batch Summary & Failure Reports (CSV & JSON)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceFailureSummary {
    pub provider: String,
    pub status: AttemptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReportEntry {
    pub paper_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    pub status: String,
    pub category: OutcomeCategory,
    pub error_type: String,
    pub next_step: String,
    pub agent_hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
    pub latency_ms: u64,
    pub cache_tier: String,
    pub browser_opens: u32,
    pub manual_interventions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_failures: Vec<SourceFailureSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchSummaryReport {
    pub generated_at_ms: u64,
    pub total: usize,
    pub succeeded: usize,
    pub not_entitled: usize,
    pub manual_required: usize,
    pub transient_errors: usize,
    pub other_failures: usize,
    pub total_browser_opens: u32,
    pub total_manual_interventions: u32,
    pub cache_tier_counts: BTreeMap<String, usize>,
    pub status_counts: BTreeMap<String, usize>,
    pub entries: Vec<BatchReportEntry>,
}

/// Build an actionable summary & failure report from batch `PaperResult`s, clearly distinguishing
/// `NOT_ENTITLED` vs `MANUAL_REQUIRED` vs `NETWORK_ERROR` and surfacing exact next steps.
pub fn build_batch_report(results: &[PaperResult]) -> BatchSummaryReport {
    let mut succeeded = 0usize;
    let mut not_entitled = 0usize;
    let mut manual_required = 0usize;
    let mut transient_errors = 0usize;
    let mut other_failures = 0usize;
    let mut total_browser_opens = 0u32;
    let mut total_manual_interventions = 0u32;
    let mut cache_tier_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut status_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut entries = Vec::with_capacity(results.len());

    for r in results {
        let cat = r.status.category();
        match cat {
            OutcomeCategory::Success => succeeded += 1,
            OutcomeCategory::NotEntitled => not_entitled += 1,
            OutcomeCategory::SolvableManual => manual_required += 1,
            OutcomeCategory::TransientNetwork => transient_errors += 1,
            OutcomeCategory::TerminalOther => other_failures += 1,
        }
        if r.status == OutcomeStatus::ManualTimeout {
            // Track manual timeouts distinctly in status_counts while keeping category accurate
        }

        total_browser_opens = total_browser_opens.saturating_add(r.telemetry.browser_opens);
        total_manual_interventions =
            total_manual_interventions.saturating_add(r.telemetry.manual_interventions);

        let tier_str = r.telemetry.cache_tier.as_str().to_string();
        *cache_tier_counts.entry(tier_str.clone()).or_insert(0) += 1;
        let status_str = r.status.as_str().to_string();
        *status_counts.entry(status_str.clone()).or_insert(0) += 1;

        let latency_ms = if r.telemetry.latency_ms > 0 {
            r.telemetry.latency_ms
        } else {
            r.elapsed_ms
        };

        let (error_type, default_next, default_hint) = classify_actionable_guidance(r);
        let next_step = r.next_action.clone().unwrap_or(default_next);
        let agent_hint = r.agent_hint.clone().unwrap_or(default_hint);

        let source_failures: Vec<SourceFailureSummary> = if !r.attempts.is_empty() {
            r.attempts
                .iter()
                .filter(|a| a.status != AttemptStatus::Success)
                .map(|a| SourceFailureSummary {
                    provider: a.provider.as_str().to_string(),
                    status: a.status,
                    http_status: a.http_status,
                    elapsed_ms: a.elapsed_ms,
                    reason: a.reason.clone(),
                })
                .collect()
        } else {
            r.source_failures
                .iter()
                .map(|sf| SourceFailureSummary {
                    provider: sf.provider.clone(),
                    status: AttemptStatus::HttpError,
                    http_status: sf.http_status,
                    elapsed_ms: 0,
                    reason: sf.reason.clone(),
                })
                .collect()
        };

        let paper_key = r
            .doi
            .as_ref()
            .map(|d| format!("doi:{d}"))
            .or_else(|| r.pmid.as_ref().map(|p| format!("pmid:{p}")))
            .or_else(|| r.pmcid.as_ref().map(|p| format!("pmcid:{p}")))
            .or_else(|| r.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")))
            .or_else(|| r.input.clone())
            .unwrap_or_else(|| "unknown".to_string());

        entries.push(BatchReportEntry {
            paper_key,
            input: r.input.clone(),
            doi: r.doi.clone(),
            pmid: r.pmid.clone(),
            pmcid: r.pmcid.clone(),
            arxiv_id: r.arxiv_id.clone(),
            status: status_str,
            category: cat,
            error_type,
            next_step,
            agent_hint,
            route_used: r
                .telemetry
                .route_used
                .clone()
                .or_else(|| r.source.map(|s| s.as_str().to_string())),
            publisher: r.telemetry.publisher.clone(),
            artifact_path: r
                .artifact
                .as_ref()
                .map(|a| a.path.to_string_lossy().to_string()),
            latency_ms,
            cache_tier: tier_str,
            browser_opens: r.telemetry.browser_opens,
            manual_interventions: r.telemetry.manual_interventions,
            message: r.message.clone(),
            source_failures,
        });
    }

    let generated_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    BatchSummaryReport {
        generated_at_ms,
        total: results.len(),
        succeeded,
        not_entitled,
        manual_required,
        transient_errors,
        other_failures,
        total_browser_opens,
        total_manual_interventions,
        cache_tier_counts,
        status_counts,
        entries,
    }
}

fn classify_actionable_guidance(r: &PaperResult) -> (String, String, String) {
    match r.status {
        OutcomeStatus::FoundLocal
        | OutcomeStatus::FetchedOa
        | OutcomeStatus::FetchedTdm
        | OutcomeStatus::FetchedInstitution
        | OutcomeStatus::FetchedBrowser => (
            "none".into(),
            "Ready".into(),
            "Artifact verified; proceed with reading/indexing.".into(),
        ),
        OutcomeStatus::NotEntitled => (
            "not_entitled".into(),
            "Institutional account lacks subscription; use interlibrary loan (ILL) or request author copy.".into(),
            "Do NOT retry automated or manual browser login for this publisher/DOI; subscription is absent.".into(),
        ),
        OutcomeStatus::NeedsLogin | OutcomeStatus::ManualRequired | OutcomeStatus::Challenge => {
            let aid = r
                .manual_action
                .as_ref()
                .map(|m| m.action_id.as_str())
                .unwrap_or("unlock");
            (
                "manual_required".into(),
                format!("Run one-shot unlock (`--interactive` or `unlock --action-id {aid}` / click Unlock in HUD)."),
                "Solvable via 1-time user login/MFA/challenge in the persistent browser; subsequent same-publisher DOIs reuse cookies.".into(),
            )
        }
        OutcomeStatus::ManualTimeout => (
            "manual_timeout".into(),
            "Manual browser action timed out; re-run unlock when ready to complete login.".into(),
            "Prompt user to re-trigger 1-click unlock with a longer timeout if needed.".into(),
        ),
        OutcomeStatus::RateLimited => (
            "rate_limited".into(),
            "Host temporarily rate-limited; wait for cooldown expiry and retry failed items.".into(),
            "Respect host cooldown; do not burst requests against this publisher.".into(),
        ),
        OutcomeStatus::Timeout | OutcomeStatus::NetworkError => (
            "network_error".into(),
            "Transient network/timeout error; check campus/VPN connectivity and retry failed items.".into(),
            "Retryable transient transport error; check campus/WebVPN reachability.".into(),
        ),
        OutcomeStatus::BlockedByHost => (
            "blocked_by_host".into(),
            "Host blocked automated request; verify campus egress IP or use 1-shot browser unlock if permitted.".into(),
            "Check egress IP / campus route; do not attempt WAF/CAPTCHA bypass.".into(),
        ),
        OutcomeStatus::VerifyRejected => (
            "verify_rejected".into(),
            "Downloaded file failed strict PDF/XML/title verification; inspect attempts or fetch via another route.".into(),
            "Candidate returned corrupted bytes or mismatched article; fallback route needed.".into(),
        ),
        OutcomeStatus::NotFound => (
            "not_found".into(),
            "DOI or identifier does not exist in the registry; verify the citation metadata.".into(),
            "Terminal NOT_FOUND: do not retry this identifier; verify DOI spelling or search by title.".into(),
        ),
        OutcomeStatus::NoOaVersion => (
            "no_oa_version".into(),
            "No open-access copy found; enable campus/WebVPN/CARSI or use interlibrary loan.".into(),
            "Enable institutional route or inform user no legal OA fulltext exists.".into(),
        ),
        OutcomeStatus::Unsupported => (
            "unsupported".into(),
            "Provide a valid DOI, PMID, PMCID, arXiv ID, or resolve title first.".into(),
            "Run reference resolution (`resolve_reference_to_paper`) before fetching.".into(),
        ),
    }
}

pub fn export_batch_report_json(report: &BatchSummaryReport) -> Result<String> {
    Ok(serde_json::to_string_pretty(report)?)
}

pub fn export_batch_report_csv(report: &BatchSummaryReport) -> String {
    let mut out = String::from(
        "paper_key,doi,pmid,pmcid,arxiv_id,status,category,error_type,route_used,publisher,latency_ms,cache_tier,browser_opens,manual_interventions,artifact_path,next_step,message\n",
    );
    for e in &report.entries {
        let cat = match e.category {
            OutcomeCategory::Success => "success",
            OutcomeCategory::NotEntitled => "not_entitled",
            OutcomeCategory::SolvableManual => "solvable_manual",
            OutcomeCategory::TransientNetwork => "transient_network",
            OutcomeCategory::TerminalOther => "terminal_other",
        };
        let row = [
            csv_cell(&e.paper_key),
            csv_cell(e.doi.as_deref().unwrap_or("")),
            csv_cell(e.pmid.as_deref().unwrap_or("")),
            csv_cell(e.pmcid.as_deref().unwrap_or("")),
            csv_cell(e.arxiv_id.as_deref().unwrap_or("")),
            csv_cell(&e.status),
            csv_cell(cat),
            csv_cell(&e.error_type),
            csv_cell(e.route_used.as_deref().unwrap_or("")),
            csv_cell(e.publisher.as_deref().unwrap_or("")),
            e.latency_ms.to_string(),
            csv_cell(&e.cache_tier),
            e.browser_opens.to_string(),
            e.manual_interventions.to_string(),
            csv_cell(e.artifact_path.as_deref().unwrap_or("")),
            csv_cell(&e.next_step),
            csv_cell(e.message.as_deref().unwrap_or("")),
        ];
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

fn csv_cell(s: &str) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    if clean.contains(',') || clean.contains('"') || clean.contains('\n') {
        format!("\"{}\"", clean.replace('"', "\"\""))
    } else {
        clean
    }
}

/// Write both `<stem>.json` and `<stem>.csv` batch reports into `dir`.
pub fn write_batch_reports(
    dir: &Path,
    stem: &str,
    results: &[PaperResult],
) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let report = build_batch_report(results);
    let safe_stem = sanitize_windows_filename_stem(stem);
    let safe_stem = if safe_stem.is_empty() {
        "batch_report".to_string()
    } else {
        safe_stem
    };
    let json_path = dir.join(format!("{safe_stem}.json"));
    let csv_path = dir.join(format!("{safe_stem}.csv"));
    std::fs::write(&json_path, export_batch_report_json(&report)?)?;
    std::fs::write(&csv_path, export_batch_report_csv(&report))?;
    Ok((json_path, csv_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CacheTier, TaskTelemetry};

    #[test]
    fn formats_tidy_windows_safe_filenames() {
        let meta = PaperNamingMetadata {
            doi: Some("10.1016/j.joca:2023?01".into()),
            title: Some(
                "Deep Learning for the Knee Meniscus Segmentation: A Multi-Center Study".into(),
            ),
            authors: vec!["Smith, Jane".into(), "Doe, John".into()],
            year: Some(2023),
            ..Default::default()
        };
        let fname = format_paper_filename(None, &meta, "pdf");
        assert!(fname.ends_with(".pdf"));
        assert!(fname.starts_with("Smith_2023_"));
        assert!(!fname.contains(':'));
        assert!(!fname.contains('?'));
        assert!(!fname.contains('/'));

        assert_eq!(sanitize_windows_filename_stem("CON"), "paper_CON");
    }

    #[test]
    fn exports_all_citation_formats() {
        let rec = CitationRecord {
            citation_key: None,
            doi: Some("10.1148/radiol.221234".into()),
            pmid: Some("36511800".into()),
            pmcid: Some("PMC999999".into()),
            arxiv_id: None,
            title: "Knee MRI Meniscus AI".into(),
            authors: vec!["Smith, Jane".into(), "Kim, Min-Jun".into()],
            year: Some(2023),
            journal: Some("Radiology".into()),
            volume: Some("306".into()),
            issue: Some("2".into()),
            pages: Some("100-110".into()),
            url: Some("https://doi.org/10.1148/radiol.221234".into()),
            abstract_text: None,
        };
        let bib = export_citations(std::slice::from_ref(&rec), CitationFormat::Bibtex);
        assert!(bib.contains("@article{smith2023knee,"));
        assert!(bib.contains("doi = {10.1148/radiol.221234}"));

        let ris = export_citations(std::slice::from_ref(&rec), CitationFormat::Ris);
        assert!(ris.contains("TY  - JOUR"));
        assert!(ris.contains("DO  - 10.1148/radiol.221234"));
        assert!(ris.contains("SP  - 100"));
        assert!(ris.contains("EP  - 110"));

        let csl = export_citations(std::slice::from_ref(&rec), CitationFormat::CslJson);
        let parsed: serde_json::Value = serde_json::from_str(&csl).unwrap();
        assert_eq!(parsed[0]["DOI"], "10.1148/radiol.221234");

        let enw = export_citations(&[rec], CitationFormat::Endnote);
        assert!(enw.contains("%0 Journal Article"));
        assert!(enw.contains("%R 10.1148/radiol.221234"));
    }

    #[test]
    fn builds_actionable_batch_reports() {
        let ok = PaperResult {
            schema: 1,
            doi: Some("10.1000/ok".into()),
            status: OutcomeStatus::FetchedOa,
            telemetry: TaskTelemetry {
                latency_ms: 120,
                cache_tier: CacheTier::ColdNetwork,
                route_used: Some("openalex".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let not_ent = PaperResult {
            schema: 1,
            doi: Some("10.1016/no".into()),
            status: OutcomeStatus::NotEntitled,
            telemetry: TaskTelemetry {
                latency_ms: 85,
                cache_tier: CacheTier::WarmDaemon,
                publisher: Some("elsevier".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let man = PaperResult {
            schema: 1,
            doi: Some("10.1002/man".into()),
            status: OutcomeStatus::ManualRequired,
            telemetry: TaskTelemetry {
                latency_ms: 210,
                cache_tier: CacheTier::ColdNetwork,
                browser_opens: 1,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = build_batch_report(&[ok, not_ent, man]);
        assert_eq!(report.total, 3);
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.not_entitled, 1);
        assert_eq!(report.manual_required, 1);
        assert_eq!(report.total_browser_opens, 1);

        let csv = export_batch_report_csv(&report);
        assert!(csv.contains("NOT_ENTITLED,not_entitled,not_entitled"));
        assert!(csv.contains("MANUAL_REQUIRED,solvable_manual,manual_required"));
    }
}
