//! Universal flexible input parser for Paperforge-fetch.
//!
//! Accepts DOIs (including Chinese full-width variants), URLs (publisher, PubMed, PMC, arXiv,
//! bioRxiv, medRxiv), PMIDs, PMCIDs, arXiv IDs, plain titles, APA/Vancouver/GB-T reference lists,
//! BibTeX (`.bib`), RIS (`.ris`), CSL-JSON / JSON / JSONL, CSV / TSV, Markdown, and Excel `.xlsx`.

use crate::domain::PaperRef;
use crate::error::{FetchError, Result};
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputFormat {
    SingleIdentifier,
    PlainText,
    ReferenceList,
    Bibtex,
    Ris,
    CslJson,
    Jsonl,
    Csv,
    Tsv,
    Xlsx,
    Markdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ParsedInputItem {
    pub raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    pub citation_key: Option<String>,
    pub needs_metadata_resolution: bool,
}

impl ParsedInputItem {
    /// Convert this parsed item into a `PaperRef` suitable for `Fetcher` and `resolve_batch_metadata`.
    pub fn to_paper_ref(&self) -> PaperRef {
        PaperRef {
            doi: self.doi.clone(),
            pmid: self.pmid.clone(),
            pmcid: self.pmcid.clone(),
            arxiv_id: self.arxiv_id.clone(),
            title: self.title.clone(),
            year: self.year,
            input: Some(
                self.doi
                    .clone()
                    .or_else(|| self.pmid.as_ref().map(|p| format!("pmid:{p}")))
                    .or_else(|| self.pmcid.clone())
                    .or_else(|| self.arxiv_id.as_ref().map(|a| format!("arxiv:{a}")))
                    .or_else(|| self.url.clone())
                    .unwrap_or_else(|| self.raw.clone()),
            ),
        }
    }

    pub fn has_primary_id(&self) -> bool {
        self.doi.is_some() || self.pmid.is_some() || self.pmcid.is_some() || self.arxiv_id.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedInputBatch {
    pub items: Vec<ParsedInputItem>,
    pub detected_format: InputFormat,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Convert all items in a `ParsedInputBatch` to `Vec<PaperRef>`.
pub fn batch_to_paper_refs(batch: &ParsedInputBatch) -> Vec<PaperRef> {
    items_to_paper_refs(&batch.items)
}

/// Convert a slice of `ParsedInputItem`s to `Vec<PaperRef>`.
pub fn items_to_paper_refs(items: &[ParsedInputItem]) -> Vec<PaperRef> {
    items.iter().map(ParsedInputItem::to_paper_ref).collect()
}

/// Normalize full-width Chinese/Unicode punctuation & digits often seen in pasted DOIs.
pub fn to_ascii_identifier_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{FF01}'..='\u{FF5E}' => {
                if let Some(ascii) = char::from_u32((ch as u32) - 0xFEE0) {
                    out.push(ascii);
                } else {
                    out.push(ch);
                }
            }
            '\u{3000}' => out.push(' '),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push('-'),
            _ => out.push(ch),
        }
    }
    out
}

/// Normalize a DOI string (handles `doi:`, `doi：`, full-width digits/slash, `doi.org` URLs,
/// and trailing Chinese/English sentence punctuation).
pub fn normalize_doi(raw: &str) -> Option<String> {
    let ascii = to_ascii_identifier_chars(raw);
    let mut s = ascii.trim();

    for prefix in [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "https://www.doi.org/",
        "http://www.doi.org/",
    ] {
        if let Some(rest) = strip_prefix_ignore_ascii_case(s, prefix) {
            s = rest.trim();
            break;
        }
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(s, "doi:") {
        s = rest.trim();
    }
    {
        let pos = s.find("10.")?;
        s = &s[pos..];
    }

    // Stop at whitespace or illegal DOI delimiter (preserve `<` / `>` for SICI DOIs,
    // except obvious HTML tag boundaries like `</` and unmatched trailing `>`).
    let mut end = s.len();
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '{' | '}' | '|') {
            end = idx;
            break;
        }
        if ch == '<' && s[idx..].starts_with("</") {
            end = idx;
            break;
        }
    }
    s = &s[..end];

    let cleaned = trim_doi_trailing_punct(s);
    if !is_plausible_doi(cleaned) {
        return None;
    }
    Some(cleaned.to_ascii_lowercase())
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn trim_doi_trailing_punct(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | '。' | '，' | '；' | '、' | '!' | '?')
        });
        let after_brackets = if trimmed.ends_with(')') {
            let opens = trimmed.matches('(').count();
            let closes = trimmed.matches(')').count();
            if closes > opens {
                trimmed.strip_suffix(')').unwrap_or(trimmed)
            } else {
                trimmed
            }
        } else if trimmed.ends_with(']') {
            let opens = trimmed.matches('[').count();
            let closes = trimmed.matches(']').count();
            if closes > opens {
                trimmed.strip_suffix(']').unwrap_or(trimmed)
            } else {
                trimmed
            }
        } else if trimmed.ends_with('>') {
            let opens = trimmed.matches('<').count();
            let closes = trimmed.matches('>').count();
            if closes > opens {
                trimmed.strip_suffix('>').unwrap_or(trimmed)
            } else {
                trimmed
            }
        } else {
            trimmed
        };
        if after_brackets.len() == s.len() {
            return after_brackets;
        }
        s = after_brackets;
    }
}

fn is_plausible_doi(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("10.") else {
        return false;
    };
    let Some((registrant, suffix)) = rest.split_once('/') else {
        return false;
    };
    registrant.len() >= 4
        && registrant
            .split('.')
            .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()))
        && !suffix.is_empty()
}

/// Extract normalized identifiers from an arbitrary text snippet or URL.
pub fn extract_identifiers(raw: &str) -> ParsedInputItem {
    let trimmed = raw.trim();
    let ascii = to_ascii_identifier_chars(trimmed);
    let mut item = ParsedInputItem {
        raw: trimmed.to_string(),
        ..Default::default()
    };

    // 1. Check URLs first
    if let Some(url_str) = find_first_url(&ascii) {
        item.url = Some(url_str.clone());
        extract_ids_from_url(&url_str, &mut item);
    }

    // 2. Check explicit/inline DOI if not already extracted
    if item.doi.is_none() {
        if let Some(doi) = find_inline_doi(&ascii) {
            item.doi = Some(doi);
        }
    }

    // 3. Check explicit PMCID / PMC123456
    if item.pmcid.is_none() {
        item.pmcid = find_inline_pmcid(&ascii);
    }

    // 4. Check explicit PMID (or bare 6..9-digit number when entire input is numeric)
    if item.pmid.is_none() {
        item.pmid = find_inline_pmid(&ascii);
    }

    // 5. Check arXiv ID
    if item.arxiv_id.is_none() {
        item.arxiv_id = find_inline_arxiv(&ascii);
    }

    item.needs_metadata_resolution = !item.has_primary_id();
    item
}

fn find_first_url(s: &str) -> Option<String> {
    for scheme in ["https://", "http://"] {
        if let Some(idx) = s.to_ascii_lowercase().find(scheme) {
            let tail = &s[idx..];
            let end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\''))
                .unwrap_or(tail.len());
            let candidate = tail[..end].trim_end_matches(['.', ',', ';']);
            if url::Url::parse(candidate).is_ok() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn extract_ids_from_url(raw_url: &str, item: &mut ParsedInputItem) {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path();

    // doi.org / dx.doi.org
    if host == "doi.org" || host == "dx.doi.org" || host.ends_with(".doi.org") {
        if let Some(doi) = normalize_doi(path.trim_start_matches('/')) {
            item.doi = Some(doi);
        }
        return;
    }

    // PubMed
    if host.contains("pubmed.ncbi.nlm.nih.gov") {
        for seg in path.split('/') {
            if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) {
                item.pmid = Some(seg.to_string());
                return;
            }
        }
    }

    // PMC / Europe PMC
    if host.contains("ncbi.nlm.nih.gov") || host.contains("europepmc.org") {
        for seg in path.split('/') {
            let upper = seg.to_ascii_uppercase();
            if let Some(digits) = upper.strip_prefix("PMC") {
                if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                    item.pmcid = Some(upper);
                    return;
                }
            }
        }
        if host.contains("europepmc.org") {
            let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            for win in segs.windows(2) {
                if win[0].eq_ignore_ascii_case("MED") && win[1].chars().all(|c| c.is_ascii_digit())
                {
                    item.pmid = Some(win[1].to_string());
                    return;
                }
            }
        }
    }

    // arXiv
    if host.contains("arxiv.org") {
        let trimmed_path = path.trim_start_matches('/');
        for prefix in ["abs/", "pdf/", "html/"] {
            if let Some(rest) = trimmed_path.strip_prefix(prefix) {
                let id = rest.trim_end_matches(".pdf").trim_end_matches('/');
                if is_plausible_arxiv_id(id) {
                    item.arxiv_id = Some(id.to_string());
                    return;
                }
            }
        }
    }

    // bioRxiv / medRxiv: /content/10.1101/2023.01.01.522400v1(.full.pdf)
    if host.contains("biorxiv.org") || host.contains("medrxiv.org") {
        if let Some(pos) = path.find("10.") {
            let tail = &path[pos..];
            let cleaned = tail
                .trim_end_matches(".full.pdf")
                .trim_end_matches(".pdf")
                .trim_end_matches(".full");
            let stripped_ver = strip_trailing_version_tag(cleaned);
            if let Some(doi) = normalize_doi(stripped_ver) {
                item.doi = Some(doi);
                return;
            }
        }
    }

    // Embedded DOI in publisher URL paths (Wiley, Springer, ACS, T&F, Science, OUP, etc.)
    if let Some(pos) = path.find("10.") {
        let candidate = &path[pos..];
        let cleaned = candidate
            .trim_end_matches("/full")
            .trim_end_matches("/abstract")
            .trim_end_matches("/pdf")
            .trim_end_matches("/epdf")
            .trim_end_matches(".pdf");
        if let Some(doi) = normalize_doi(cleaned) {
            item.doi = Some(doi);
        }
    }
}

fn strip_trailing_version_tag(s: &str) -> &str {
    if let Some(v_pos) = s.rfind('v') {
        let after = &s[v_pos + 1..];
        if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
            return &s[..v_pos];
        }
    }
    s
}

fn find_inline_doi(s: &str) -> Option<String> {
    let mut idx = 0;
    while let Some(rel) = s[idx..].find("10.") {
        let abs = idx + rel;
        let prev_ok = abs == 0
            || !s[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if prev_ok {
            if let Some(doi) = normalize_doi(&s[abs..]) {
                return Some(doi);
            }
        }
        idx = abs + 3;
    }
    None
}

fn find_inline_pmcid(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    for marker in ["pmcid:", "pmcid ", "pmc"] {
        let mut idx = 0;
        while let Some(pos) = lower[idx..].find(marker) {
            let start = idx + pos + marker.len();
            let rest = s[start..].trim_start();
            let rest = rest
                .strip_prefix("PMC")
                .or_else(|| rest.strip_prefix("pmc"))
                .unwrap_or(rest);
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 4 {
                return Some(format!("PMC{digits}"));
            }
            idx = start;
        }
    }
    None
}

fn find_inline_pmid(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.len() >= 5 && trimmed.len() <= 10 && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }
    let lower = s.to_ascii_lowercase();
    for marker in ["pmid:", "pmid "] {
        if let Some(pos) = lower.find(marker) {
            let rest = s[pos + marker.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 5 {
                return Some(digits);
            }
        }
    }
    None
}

fn find_inline_arxiv(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    if let Some(pos) = lower.find("arxiv:") {
        let rest = s[pos + 6..].trim_start();
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '/'))
            .collect();
        let cleaned = token.trim_end_matches('.');
        if is_plausible_arxiv_id(cleaned) {
            return Some(cleaned.to_string());
        }
    }
    let trimmed = s.trim();
    if is_plausible_arxiv_id(trimmed) {
        return Some(trimmed.to_string());
    }
    None
}

fn is_plausible_arxiv_id(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.contains(' ') {
        return false;
    }
    let base = strip_trailing_version_tag(s);
    // Modern: YYMM.NNNN or YYMM.NNNNN
    if let Some((left, right)) = base.split_once('.') {
        if left.len() == 4
            && left.chars().all(|c| c.is_ascii_digit())
            && (4..=5).contains(&right.len())
            && right.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // Legacy: arch-ive/YYMMNNN
    if let Some((cat, num)) = base.split_once('/') {
        if !cat.is_empty()
            && cat.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
            && num.len() == 7
            && num.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Parse any raw text input (single identifier, URL, BibTeX, RIS, CSL-JSON/JSONL, CSV/TSV,
/// reference list, Markdown, or free-form paper titles).
pub fn parse_text(raw: &str) -> ParsedInputBatch {
    let cleaned = raw.trim_start_matches('\u{FEFF}').trim();
    if cleaned.is_empty() {
        return ParsedInputBatch {
            items: Vec::new(),
            detected_format: InputFormat::PlainText,
            warnings: vec!["empty input".to_string()],
        };
    }

    // 1. JSON / CSL-JSON / JSONL
    if cleaned.starts_with('{') || cleaned.starts_with('[') {
        if let Some(batch) = try_parse_json_or_jsonl(cleaned) {
            return batch;
        }
    }

    // 2. BibTeX
    if looks_like_bibtex(cleaned) {
        return parse_bibtex(cleaned);
    }

    // 3. RIS
    if looks_like_ris(cleaned) {
        return parse_ris(cleaned);
    }

    // 4. TSV / CSV
    if looks_like_tsv(cleaned) {
        return parse_delimited(cleaned, '\t', InputFormat::Tsv);
    }
    if looks_like_csv(cleaned) {
        return parse_delimited(cleaned, ',', InputFormat::Csv);
    }

    // 5. Markdown (contains markdown links or headings/bullets without being a pure ref list)
    if looks_like_markdown(cleaned) {
        return parse_markdown_or_text(cleaned, InputFormat::Markdown);
    }

    // 6. Single-line input
    let non_empty_lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();

    if non_empty_lines.len() == 1 {
        let line = non_empty_lines[0];
        let item = parse_single_line_item(line);
        let detected = if item.has_primary_id() || item.url.is_some() {
            InputFormat::SingleIdentifier
        } else {
            InputFormat::PlainText
        };
        return ParsedInputBatch {
            items: vec![item],
            detected_format: detected,
            warnings: Vec::new(),
        };
    }

    // 7. Reference list vs multi-line identifier/title list
    let is_ref_list = non_empty_lines.iter().any(|l| looks_like_citation_line(l));
    let detected = if is_ref_list {
        InputFormat::ReferenceList
    } else {
        InputFormat::PlainText
    };
    parse_markdown_or_text(cleaned, detected)
}

/// Parse bytes with an optional filename hint (supports `.xlsx`, `.bib`, `.ris`, `.json`, `.jsonl`,
/// `.csv`, `.tsv`, `.md`, `.txt`).
pub fn parse_bytes(filename_hint: Option<&str>, bytes: &[u8]) -> Result<ParsedInputBatch> {
    let ext = filename_hint
        .and_then(|name| Path::new(name).extension())
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    if ext.as_deref() == Some("xlsx") || bytes.starts_with(b"PK\x03\x04") {
        return parse_xlsx_bytes(bytes);
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| FetchError::InvalidInput("input file is not valid UTF-8 text".into()))?;

    let mut batch = match ext.as_deref() {
        Some("bib") | Some("bibtex") => parse_bibtex(text),
        Some("ris") => parse_ris(text),
        Some("csv") => parse_delimited(text, ',', InputFormat::Csv),
        Some("tsv") => parse_delimited(text, '\t', InputFormat::Tsv),
        Some("json") | Some("jsonl") | Some("ndjson") => {
            try_parse_json_or_jsonl(text).unwrap_or_else(|| parse_text(text))
        }
        Some("md") | Some("markdown") => parse_markdown_or_text(text, InputFormat::Markdown),
        _ => parse_text(text),
    };

    if batch.items.is_empty() && batch.warnings.is_empty() {
        batch.warnings.push("no parseable items found".to_string());
    }
    Ok(batch)
}

/// Parse any supported input file from disk.
pub fn parse_file(path: &Path) -> Result<ParsedInputBatch> {
    let bytes = std::fs::read(path)?;
    let name = path.file_name().and_then(|s| s.to_str());
    parse_bytes(name, &bytes)
}

fn parse_single_line_item(line: &str) -> ParsedInputItem {
    let trimmed = strip_list_prefix(line).trim();
    if let Some(title_body) = strip_prefix_ignore_ascii_case(trimmed, "title:") {
        let title = title_body.trim();
        return ParsedInputItem {
            raw: line.to_string(),
            title: (!title.is_empty()).then(|| title.to_string()),
            needs_metadata_resolution: true,
            ..Default::default()
        };
    }

    let mut item = extract_identifiers(trimmed);
    item.raw = line.to_string();

    if !item.has_primary_id() && item.url.is_none() {
        // Check if this looks like a bibliographic reference vs plain title
        if looks_like_citation_line(trimmed) {
            parse_citation_fields(trimmed, &mut item);
        } else {
            item.title = Some(trimmed.to_string());
        }
        item.needs_metadata_resolution = true;
    } else if looks_like_citation_line(trimmed) {
        parse_citation_fields(trimmed, &mut item);
    }
    item
}

fn parse_markdown_or_text(text: &str, format: InputFormat) -> ParsedInputBatch {
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_raw = std::collections::HashSet::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("```")
            || line.starts_with("---")
        {
            continue;
        }
        // Extract markdown links `[title](url)` if present
        let md_links = extract_markdown_links(line);
        if !md_links.is_empty() {
            for (link_text, link_url) in md_links {
                let mut item = extract_identifiers(&link_url);
                item.raw = line.to_string();
                if item.url.is_none() {
                    item.url = Some(link_url);
                }
                if item.title.is_none() && !link_text.is_empty() && !link_text.starts_with("http") {
                    item.title = Some(link_text);
                }
                item.needs_metadata_resolution = !item.has_primary_id();
                let key = format!(
                    "{:?}|{:?}|{:?}|{:?}|{:?}",
                    item.doi, item.pmid, item.pmcid, item.arxiv_id, item.url
                );
                if seen_raw.insert(key) {
                    items.push(item);
                }
            }
            continue;
        }

        let item = parse_single_line_item(line);
        if item.has_primary_id() || item.url.is_some() || item.title.is_some() {
            items.push(item);
        } else {
            warnings.push(format!("skipped unrecognized line: {line}"));
        }
    }

    ParsedInputBatch {
        items,
        detected_format: format,
        warnings,
    }
}

fn extract_markdown_links(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open_b) = rest.find('[') {
        let after_b = &rest[open_b + 1..];
        let Some(close_b) = after_b.find("](") else {
            break;
        };
        let label = after_b[..close_b].trim().to_string();
        let after_p = &after_b[close_b + 2..];
        let Some(close_p) = after_p.find(')') else {
            break;
        };
        let target = after_p[..close_p].trim().to_string();
        if target.starts_with("http://") || target.starts_with("https://") {
            out.push((label, target));
        }
        rest = &after_p[close_p + 1..];
    }
    out
}

fn strip_list_prefix(s: &str) -> &str {
    let t = s.trim_start();
    // [1] or (1)
    if t.starts_with('[') {
        if let Some(end) = t.find(']') {
            if end > 1 && t[1..end].chars().all(|c| c.is_ascii_digit()) {
                return t[end + 1..].trim_start();
            }
        }
    }
    // 1. or 1)
    let digits_len = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0 && digits_len <= 4 {
        let after = &t[digits_len..];
        if let Some(rest) = after.strip_prefix('.').or_else(|| after.strip_prefix(')')) {
            if rest.starts_with(' ') || rest.starts_with('\t') {
                return rest.trim_start();
            }
        }
    }
    // Bullet prefixes `- `, `* `, `• `
    for bullet in ["- ", "* ", "• "] {
        if let Some(rest) = t.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    t
}

fn looks_like_citation_line(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 25 {
        return false;
    }
    let has_year = find_year_in_text(t).is_some();
    let has_ref_marker = t.contains("[J]")
        || t.contains("[C]")
        || t.contains("et al")
        || t.contains("). ")
        || t.starts_with('[')
        || (t.chars().next().is_some_and(|c| c.is_ascii_digit()) && t.contains(". "));
    has_year && (has_ref_marker || t.matches('.').count() >= 2)
}

fn parse_citation_fields(citation: &str, item: &mut ParsedInputItem) {
    if item.year.is_none() {
        item.year = find_year_in_text(citation);
    }
    // Strip trailing DOI/URL clauses before guessing title
    let body = citation
        .split("https://doi.org/")
        .next()
        .unwrap_or(citation)
        .split("http://doi.org/")
        .next()
        .unwrap_or(citation)
        .split("doi:")
        .next()
        .unwrap_or(citation)
        .split("DOI:")
        .next()
        .unwrap_or(citation)
        .trim();

    // Common APA/GB-T patterns:
    // APA: Author, A. B. (2022). Title of the paper. Journal, ...
    if let Some(yr_paren_end) = body.find(").") {
        let before = body[..yr_paren_end].trim();
        let after = body[yr_paren_end + 2..].trim();
        if let Some(authors_part) = before.split('(').next() {
            let auths = split_authors_loose(authors_part);
            if !auths.is_empty() && item.authors.is_empty() {
                item.authors = auths;
            }
        }
        if let Some(title_seg) = after.split(". ").next() {
            let t = title_seg.trim().trim_end_matches('.');
            if t.len() >= 8 && item.title.is_none() {
                item.title = Some(t.to_string());
            }
        }
        return;
    }

    // GB/T 7714: Author. Title[J]. Journal, 2022, ...
    if let Some(j_pos) = body.find("[J]") {
        let before = &body[..j_pos];
        if let Some((auth_part, title_part)) = before.rsplit_once('.') {
            if item.authors.is_empty() {
                item.authors = split_authors_loose(auth_part);
            }
            let t = title_part.trim();
            if t.len() >= 4 && item.title.is_none() {
                item.title = Some(t.to_string());
            }
            return;
        }
    }

    // Vancouver: Author AA, Author BB. Title of paper. Journal. 2022;10(2):12-20.
    let segs: Vec<&str> = body
        .split(". ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() >= 2 {
        if item.authors.is_empty() {
            item.authors = split_authors_loose(segs[0]);
        }
        if item.title.is_none() && segs[1].len() >= 8 {
            item.title = Some(segs[1].trim_end_matches('.').to_string());
        }
    } else if item.title.is_none() {
        item.title = Some(body.to_string());
    }
}

fn find_year_in_text(s: &str) -> Option<u16> {
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for i in 0..=bytes.len() - 4 {
        let slice = &bytes[i..i + 4];
        if slice.iter().all(|b| b.is_ascii_digit()) {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let next_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if prev_ok && next_ok {
                if let Ok(year) = std::str::from_utf8(slice).unwrap_or("").parse::<u16>() {
                    if (1900..=2099).contains(&year) {
                        return Some(year);
                    }
                }
            }
        }
    }
    None
}

fn split_authors_loose(raw: &str) -> Vec<String> {
    let cleaned = raw
        .trim()
        .trim_end_matches('.')
        .replace(" and ", "; ")
        .replace(" & ", "; ");
    if cleaned.contains(';') {
        cleaned
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("et al"))
            .map(String::from)
            .collect()
    } else {
        cleaned
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("et al"))
            .map(String::from)
            .collect()
    }
}

// ============================================================================
// BibTeX parser
// ============================================================================

fn looks_like_bibtex(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("@article{")
        || lower.contains("@inproceedings{")
        || lower.contains("@proceedings{")
        || lower.contains("@book{")
        || lower.contains("@incollection{")
        || lower.contains("@misc{")
        || lower.contains("@phdthesis{")
        || lower.contains("@preprint{")
        || lower.contains("@article(")
}

pub fn parse_bibtex(raw: &str) -> ParsedInputBatch {
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let Some(at_rel) = raw[i..].find('@') else {
            break;
        };
        let start = i + at_rel;
        let after_at = &raw[start + 1..];
        let type_len = after_at
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .unwrap_or(after_at.len());
        let entry_type = after_at[..type_len].trim().to_ascii_lowercase();
        let rest_after_type = &after_at[type_len..];
        let ws_len = rest_after_type.len() - rest_after_type.trim_start().len();
        let brace_pos = start + 1 + type_len + ws_len;
        if brace_pos >= bytes.len() {
            break;
        }
        let open_delim = bytes[brace_pos] as char;
        let close_delim = match open_delim {
            '{' => '}',
            '(' => ')',
            _ => {
                i = brace_pos + 1;
                continue;
            }
        };

        let Some((body, end_pos)) = extract_balanced_block(raw, brace_pos, open_delim, close_delim)
        else {
            warnings.push(format!("unclosed BibTeX @{entry_type} entry"));
            break;
        };
        i = end_pos;

        if matches!(entry_type.as_str(), "comment" | "preamble" | "string") {
            continue;
        }

        let entry_raw = raw[start..end_pos].trim().to_string();
        let mut item = ParsedInputItem {
            raw: entry_raw,
            ..Default::default()
        };

        // First comma separates citation key from key=value pairs
        let fields_str = if let Some((key, fields)) = body.split_once(',') {
            let k = key.trim();
            if !k.is_empty() && !k.contains('=') {
                item.citation_key = Some(k.to_string());
                fields
            } else {
                body
            }
        } else {
            body
        };

        let fields = parse_bibtex_fields(fields_str);
        if let Some(v) = fields.get("doi") {
            item.doi = normalize_doi(v);
        }
        if let Some(v) = fields.get("pmid") {
            item.pmid = find_inline_pmid(v).or_else(|| {
                let d: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
                (!d.is_empty()).then_some(d)
            });
        }
        if let Some(v) = fields.get("pmcid") {
            item.pmcid = find_inline_pmcid(v);
        }
        if let Some(v) = fields.get("eprint").or_else(|| fields.get("arxiv")) {
            let is_arxiv = fields
                .get("archiveprefix")
                .is_none_or(|p| p.eq_ignore_ascii_case("arxiv"))
                || is_plausible_arxiv_id(v);
            if is_arxiv {
                item.arxiv_id = find_inline_arxiv(v);
            }
        }
        if let Some(v) = fields.get("url") {
            let u = v.trim();
            if !u.is_empty() {
                item.url = Some(u.to_string());
                extract_ids_from_url(u, &mut item);
            }
        }
        if let Some(v) = fields.get("title") {
            let t = clean_bibtex_text(v);
            if !t.is_empty() {
                item.title = Some(t);
            }
        }
        if let Some(v) = fields.get("author") {
            item.authors = v
                .split(" and ")
                .map(clean_bibtex_text)
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = fields.get("year") {
            item.year = find_year_in_text(v);
        }
        if let Some(v) = fields
            .get("journal")
            .or_else(|| fields.get("journaltitle"))
            .or_else(|| fields.get("booktitle"))
        {
            let j = clean_bibtex_text(v);
            if !j.is_empty() {
                item.journal = Some(j);
            }
        }
        if let Some(v) = fields.get("volume") {
            let vol = clean_bibtex_text(v);
            if !vol.is_empty() {
                item.volume = Some(vol);
            }
        }
        if let Some(v) = fields.get("number").or_else(|| fields.get("issue")) {
            let iss = clean_bibtex_text(v);
            if !iss.is_empty() {
                item.issue = Some(iss);
            }
        }
        if let Some(v) = fields.get("pages") {
            let p = clean_bibtex_text(v).replace("--", "-");
            if !p.is_empty() {
                item.pages = Some(p);
            }
        }

        item.needs_metadata_resolution = !item.has_primary_id();
        items.push(item);
    }

    ParsedInputBatch {
        items,
        detected_format: InputFormat::Bibtex,
        warnings,
    }
}

fn extract_balanced_block(
    s: &str,
    open_idx: usize,
    open_ch: char,
    close_ch: char,
) -> Option<(&str, usize)> {
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (offset, ch) in s[open_idx..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && depth == 1 {
            in_quotes = !in_quotes;
            continue;
        }
        if in_quotes {
            continue;
        }
        if ch == open_ch {
            depth += 1;
        } else if ch == close_ch {
            depth -= 1;
            if depth == 0 {
                return Some((
                    &s[open_idx + 1..open_idx + offset],
                    open_idx + offset + ch.len_utf8(),
                ));
            }
        }
    }
    None
}

fn parse_bibtex_fields(s: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut idx = 0;
    let len = s.len();

    while idx < len {
        // Skip whitespace and commas
        while idx < len {
            let ch = s[idx..].chars().next().unwrap();
            if ch.is_whitespace() || ch == ',' {
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        if idx >= len {
            break;
        }

        let name_start = idx;
        while idx < len {
            let ch = s[idx..].chars().next().unwrap();
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        let field_name = s[name_start..idx].trim().to_ascii_lowercase();
        while idx < len && s[idx..].chars().next().unwrap().is_whitespace() {
            idx += 1;
        }
        if idx >= len || !s[idx..].starts_with('=') {
            // Advance past comma
            if let Some(comma) = s[idx..].find(',') {
                idx += comma + 1;
                continue;
            }
            break;
        }
        idx += 1; // skip '='
        while idx < len && s[idx..].chars().next().unwrap().is_whitespace() {
            idx += 1;
        }
        if idx >= len {
            break;
        }

        let first = s[idx..].chars().next().unwrap();
        let val = if first == '{' {
            if let Some((inner, next_idx)) = extract_balanced_block(s, idx, '{', '}') {
                idx = next_idx;
                inner.to_string()
            } else {
                break;
            }
        } else if first == '"' {
            let start_q = idx + 1;
            idx += 1;
            let mut brace_depth = 0usize;
            let mut escaped = false;
            let mut closed_end = None;
            while idx < len {
                let ch = s[idx..].chars().next().unwrap();
                let clen = ch.len_utf8();
                if escaped {
                    escaped = false;
                    idx += clen;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    idx += clen;
                    continue;
                }
                if ch == '{' {
                    brace_depth += 1;
                } else if ch == '}' && brace_depth > 0 {
                    brace_depth -= 1;
                } else if ch == '"' && brace_depth == 0 {
                    closed_end = Some(idx);
                    idx += clen;
                    break;
                }
                idx += clen;
            }
            let end_q = closed_end.unwrap_or(len);
            s[start_q..end_q].to_string()
        } else {
            let val_start = idx;
            while idx < len {
                let ch = s[idx..].chars().next().unwrap();
                if ch == ',' || ch == '\n' || ch == '\r' {
                    break;
                }
                idx += ch.len_utf8();
            }
            s[val_start..idx].trim().to_string()
        };

        if !field_name.is_empty() {
            map.insert(field_name, val);
        }
    }
    map
}

fn clean_bibtex_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch != '{' && ch != '}' {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ============================================================================
// RIS parser
// ============================================================================

fn looks_like_ris(s: &str) -> bool {
    s.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("TY  -") || t.starts_with("ER  -")
    })
}

pub fn parse_ris(raw: &str) -> ParsedInputBatch {
    let mut items = Vec::new();
    let mut current: Option<ParsedInputItem> = None;
    let mut raw_lines: Vec<String> = Vec::new();
    let mut last_tag: Option<String> = None;

    let flush = |cur: &mut Option<ParsedInputItem>,
                 lines: &mut Vec<String>,
                 out: &mut Vec<ParsedInputItem>| {
        if let Some(mut item) = cur.take() {
            item.raw = lines.join("\n");
            item.needs_metadata_resolution = !item.has_primary_id();
            out.push(item);
        }
        lines.clear();
    };

    for line in raw.lines() {
        let trimmed_end = line.trim_end();
        if let Some((tag, val)) = parse_ris_line(trimmed_end) {
            last_tag = Some(tag.clone());
            if tag == "TY" {
                flush(&mut current, &mut raw_lines, &mut items);
                current = Some(ParsedInputItem::default());
                raw_lines.push(trimmed_end.to_string());
                continue;
            }
            if tag == "ER" {
                raw_lines.push(trimmed_end.to_string());
                flush(&mut current, &mut raw_lines, &mut items);
                last_tag = None;
                continue;
            }

            let entry = current.get_or_insert_with(ParsedInputItem::default);
            raw_lines.push(trimmed_end.to_string());
            apply_ris_tag(entry, &tag, val);
        } else if !trimmed_end.trim().is_empty() {
            if let (Some(entry), Some(tag)) = (current.as_mut(), last_tag.as_deref()) {
                raw_lines.push(trimmed_end.to_string());
                if matches!(tag, "TI" | "T1") {
                    let prev = entry.title.take().unwrap_or_default();
                    entry.title = Some(
                        format!("{} {}", prev, trimmed_end.trim())
                            .trim()
                            .to_string(),
                    );
                }
            }
        }
    }
    flush(&mut current, &mut raw_lines, &mut items);

    ParsedInputBatch {
        items,
        detected_format: InputFormat::Ris,
        warnings: Vec::new(),
    }
}

fn parse_ris_line(line: &str) -> Option<(String, &str)> {
    let bytes = line.as_bytes();
    if bytes.len() >= 5
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1].is_ascii_alphanumeric()
        && bytes[2] == b' '
        && bytes[3] == b' '
        && bytes[4] == b'-'
    {
        let tag = line[..2].to_ascii_uppercase();
        let val = line[5..].trim();
        return Some((tag, val));
    }
    None
}

fn apply_ris_tag(entry: &mut ParsedInputItem, tag: &str, val: &str) {
    match tag {
        "DO" | "DI" => {
            if entry.doi.is_none() {
                entry.doi = normalize_doi(val);
            }
        }
        "TI" | "T1" => {
            if entry.title.is_none() && !val.is_empty() {
                entry.title = Some(val.to_string());
            }
        }
        "AU" | "A1" => {
            if !val.is_empty() {
                entry.authors.push(val.to_string());
            }
        }
        "PY" | "Y1" => {
            if entry.year.is_none() {
                entry.year = find_year_in_text(val);
            }
        }
        "JO" | "JF" | "T2" | "JA" => {
            if entry.journal.is_none() && !val.is_empty() {
                entry.journal = Some(val.to_string());
            }
        }
        "VL" => {
            if entry.volume.is_none() && !val.is_empty() {
                entry.volume = Some(val.to_string());
            }
        }
        "IS" => {
            if entry.issue.is_none() && !val.is_empty() {
                entry.issue = Some(val.to_string());
            }
        }
        "SP" => {
            if !val.is_empty() {
                entry.pages = Some(val.to_string());
            }
        }
        "EP" => {
            if !val.is_empty() {
                if let Some(sp) = entry.pages.take() {
                    entry.pages = Some(format!("{sp}-{val}"));
                } else {
                    entry.pages = Some(val.to_string());
                }
            }
        }
        "UR" | "L1" | "L2" => {
            if !val.is_empty() {
                if entry.url.is_none() {
                    entry.url = Some(val.to_string());
                }
                extract_ids_from_url(val, entry);
            }
        }
        "C2" => {
            if entry.pmcid.is_none() {
                entry.pmcid = find_inline_pmcid(val);
            }
        }
        "AN" => {
            if entry.pmid.is_none() && val.chars().all(|c| c.is_ascii_digit()) && val.len() >= 5 {
                entry.pmid = Some(val.to_string());
            }
        }
        "ID" if entry.citation_key.is_none() && !val.is_empty() => {
            entry.citation_key = Some(val.to_string());
        }
        _ => {}
    }
}

// ============================================================================
// CSL-JSON / JSON / JSONL parser
// ============================================================================

fn try_parse_json_or_jsonl(raw: &str) -> Option<ParsedInputBatch> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        let mut items = Vec::new();
        match &val {
            serde_json::Value::Array(arr) => {
                for el in arr {
                    if let Some(item) = json_value_to_item(el) {
                        items.push(item);
                    }
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(arr) = obj.get("items").and_then(|v| v.as_array()) {
                    for el in arr {
                        if let Some(item) = json_value_to_item(el) {
                            items.push(item);
                        }
                    }
                } else if let Some(item) = json_value_to_item(&val) {
                    items.push(item);
                }
            }
            _ => return None,
        }
        return Some(ParsedInputBatch {
            items,
            detected_format: InputFormat::CslJson,
            warnings: Vec::new(),
        });
    }

    // Try JSONL (each non-empty line is JSON)
    let mut items = Vec::new();
    let mut parsed_lines = 0usize;
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            parsed_lines += 1;
            if let Some(item) = json_value_to_item(&val) {
                items.push(item);
            }
        } else {
            return None;
        }
    }
    if parsed_lines > 0 {
        return Some(ParsedInputBatch {
            items,
            detected_format: InputFormat::Jsonl,
            warnings: Vec::new(),
        });
    }
    None
}

fn json_value_to_item(val: &serde_json::Value) -> Option<ParsedInputItem> {
    if let Some(s) = val.as_str() {
        return Some(parse_single_line_item(s));
    }
    let obj = val.as_object()?;
    let mut item = ParsedInputItem {
        raw: serde_json::to_string(val).unwrap_or_default(),
        ..Default::default()
    };

    for key in ["DOI", "doi"] {
        if let Some(v) = obj.get(key).and_then(|x| x.as_str()) {
            item.doi = normalize_doi(v);
            if item.doi.is_some() {
                break;
            }
        }
    }
    for key in ["PMID", "pmid"] {
        if let Some(v) = obj.get(key).and_then(|x| x.as_str()) {
            item.pmid = find_inline_pmid(v);
        }
    }
    for key in ["PMCID", "pmcid"] {
        if let Some(v) = obj.get(key).and_then(|x| x.as_str()) {
            item.pmcid = find_inline_pmcid(v);
        }
    }
    for key in ["arxiv_id", "arXiv", "arxiv"] {
        if let Some(v) = obj.get(key).and_then(|x| x.as_str()) {
            item.arxiv_id = find_inline_arxiv(v);
        }
    }
    for key in ["URL", "url"] {
        if let Some(v) = obj.get(key).and_then(|x| x.as_str()) {
            item.url = Some(v.to_string());
            extract_ids_from_url(v, &mut item);
        }
    }
    if let Some(t) = obj.get("title").and_then(|x| x.as_str()) {
        item.title = Some(t.trim().to_string());
    }
    if let Some(auths) = obj
        .get("author")
        .or_else(|| obj.get("authors"))
        .and_then(|x| x.as_array())
    {
        for a in auths {
            if let Some(s) = a.as_str() {
                item.authors.push(s.to_string());
            } else if let Some(aobj) = a.as_object() {
                if let Some(lit) = aobj.get("literal").and_then(|x| x.as_str()) {
                    item.authors.push(lit.to_string());
                } else {
                    let family = aobj.get("family").and_then(|x| x.as_str()).unwrap_or("");
                    let given = aobj.get("given").and_then(|x| x.as_str()).unwrap_or("");
                    let combined = match (family.is_empty(), given.is_empty()) {
                        (false, false) => format!("{family}, {given}"),
                        (false, true) => family.to_string(),
                        (true, false) => given.to_string(),
                        (true, true) => String::new(),
                    };
                    if !combined.is_empty() {
                        item.authors.push(combined);
                    }
                }
            }
        }
    }
    if let Some(y) = obj.get("year").and_then(|x| x.as_u64()).or_else(|| {
        val.pointer("/issued/date-parts/0/0")
            .and_then(|x| x.as_u64())
    }) {
        if (1800..=2100).contains(&y) {
            item.year = Some(y as u16);
        }
    }
    if let Some(j) = obj
        .get("container-title")
        .or_else(|| obj.get("journal"))
        .or_else(|| obj.get("venue"))
        .and_then(|x| x.as_str())
    {
        item.journal = Some(j.to_string());
    }
    if let Some(v) = obj.get("volume").and_then(|x| x.as_str()) {
        item.volume = Some(v.to_string());
    }
    if let Some(v) = obj.get("issue").and_then(|x| x.as_str()) {
        item.issue = Some(v.to_string());
    }
    if let Some(v) = obj
        .get("page")
        .or_else(|| obj.get("pages"))
        .and_then(|x| x.as_str())
    {
        item.pages = Some(v.to_string());
    }
    if let Some(id) = obj.get("id").and_then(|x| x.as_str()) {
        item.citation_key = Some(id.to_string());
    }

    item.needs_metadata_resolution = !item.has_primary_id();
    Some(item)
}

// ============================================================================
// CSV / TSV parser
// ============================================================================

fn looks_like_tsv(s: &str) -> bool {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
    lines.len() >= 2 && lines.iter().all(|l| l.contains('\t'))
}

fn looks_like_csv(s: &str) -> bool {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
    if lines.len() < 2 {
        return false;
    }
    let first_commas = count_unquoted_delim(lines[0], ',');
    if first_commas == 0 {
        return false;
    }
    let header_lower = lines[0].to_ascii_lowercase();
    let has_known_col = [
        "doi", "pmid", "pmcid", "title", "url", "arxiv", "author", "year",
    ]
    .iter()
    .any(|k| header_lower.contains(k));
    has_known_col
        || lines[1..]
            .iter()
            .all(|l| count_unquoted_delim(l, ',') == first_commas)
}

fn count_unquoted_delim(line: &str, delim: char) -> usize {
    let mut in_quotes = false;
    let mut count = 0;
    for ch in line.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == delim && !in_quotes {
            count += 1;
        }
    }
    count
}

fn parse_delimited(raw: &str, delim: char, format: InputFormat) -> ParsedInputBatch {
    let rows = parse_delimited_rows(raw, delim);
    rows_to_batch(rows, format)
}

fn parse_delimited_rows(raw: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut current_row = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(ch);
            }
        } else if ch == '"' && cell.is_empty() {
            in_quotes = true;
        } else if ch == delim {
            current_row.push(cell.trim().to_string());
            cell.clear();
        } else if ch == '\n' {
            current_row.push(cell.trim().to_string());
            cell.clear();
            if current_row.iter().any(|c| !c.is_empty()) {
                rows.push(std::mem::take(&mut current_row));
            } else {
                current_row.clear();
            }
        } else if ch != '\r' {
            cell.push(ch);
        }
    }
    if !cell.is_empty() || !current_row.is_empty() {
        current_row.push(cell.trim().to_string());
        if current_row.iter().any(|c| !c.is_empty()) {
            rows.push(current_row);
        }
    }
    rows
}

#[derive(Default)]
struct ColumnMap {
    doi: Option<usize>,
    pmid: Option<usize>,
    pmcid: Option<usize>,
    arxiv: Option<usize>,
    url: Option<usize>,
    title: Option<usize>,
    authors: Option<usize>,
    year: Option<usize>,
    journal: Option<usize>,
}

fn detect_header_columns(header: &[String]) -> Option<ColumnMap> {
    let mut cols = ColumnMap::default();
    let mut matched = 0usize;
    for (idx, cell) in header.iter().enumerate() {
        let norm = cell
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-', '_'], "");
        match norm.as_str() {
            "doi" | "doinumber" | "paperdoi" => {
                cols.doi = Some(idx);
                matched += 1;
            }
            "pmid" | "pubmedid" => {
                cols.pmid = Some(idx);
                matched += 1;
            }
            "pmcid" | "pmcidnumber" => {
                cols.pmcid = Some(idx);
                matched += 1;
            }
            "arxiv" | "arxivid" => {
                cols.arxiv = Some(idx);
                matched += 1;
            }
            "url" | "link" | "paperurl" | "pdfurl" => {
                cols.url = Some(idx);
                matched += 1;
            }
            "title" | "papertitle" | "articletitle" => {
                cols.title = Some(idx);
                matched += 1;
            }
            "author" | "authors" | "firstauthor" => {
                cols.authors = Some(idx);
                matched += 1;
            }
            "year" | "pubyear" | "publicationyear" => {
                cols.year = Some(idx);
                matched += 1;
            }
            "journal" | "venue" | "source" | "booktitle" => {
                cols.journal = Some(idx);
                matched += 1;
            }
            _ => {}
        }
    }
    (matched > 0).then_some(cols)
}

fn rows_to_batch(rows: Vec<Vec<String>>, format: InputFormat) -> ParsedInputBatch {
    let mut items = Vec::new();
    let warnings = Vec::new();
    if rows.is_empty() {
        return ParsedInputBatch {
            items,
            detected_format: format,
            warnings,
        };
    }

    let (header_map, data_rows) = if let Some(map) = detect_header_columns(&rows[0]) {
        (Some(map), &rows[1..])
    } else {
        (None, &rows[..])
    };

    for row in data_rows {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let raw_joined = row.join(" | ");
        if let Some(cols) = &header_map {
            let mut item = ParsedInputItem {
                raw: raw_joined,
                ..Default::default()
            };
            if let Some(v) = cols.doi.and_then(|i| row.get(i)).filter(|s| !s.is_empty()) {
                item.doi = normalize_doi(v);
            }
            if let Some(v) = cols.pmid.and_then(|i| row.get(i)).filter(|s| !s.is_empty()) {
                item.pmid = find_inline_pmid(v);
            }
            if let Some(v) = cols
                .pmcid
                .and_then(|i| row.get(i))
                .filter(|s| !s.is_empty())
            {
                item.pmcid = find_inline_pmcid(v);
            }
            if let Some(v) = cols
                .arxiv
                .and_then(|i| row.get(i))
                .filter(|s| !s.is_empty())
            {
                item.arxiv_id = find_inline_arxiv(v);
            }
            if let Some(v) = cols.url.and_then(|i| row.get(i)).filter(|s| !s.is_empty()) {
                item.url = Some(v.trim().to_string());
                extract_ids_from_url(v.trim(), &mut item);
            }
            if let Some(v) = cols
                .title
                .and_then(|i| row.get(i))
                .filter(|s| !s.is_empty())
            {
                item.title = Some(v.trim().to_string());
            }
            if let Some(v) = cols
                .authors
                .and_then(|i| row.get(i))
                .filter(|s| !s.is_empty())
            {
                item.authors = split_authors_loose(v);
            }
            if let Some(v) = cols.year.and_then(|i| row.get(i)).filter(|s| !s.is_empty()) {
                item.year = find_year_in_text(v);
            }
            if let Some(v) = cols
                .journal
                .and_then(|i| row.get(i))
                .filter(|s| !s.is_empty())
            {
                item.journal = Some(v.trim().to_string());
            }
            item.needs_metadata_resolution = !item.has_primary_id();
            if item.has_primary_id() || item.url.is_some() || item.title.is_some() {
                items.push(item);
            }
        } else {
            // Headerless table: scan cells for identifiers, fallback to longest non-numeric cell as title
            let mut item = extract_identifiers(&raw_joined);
            item.raw = raw_joined;
            if !item.has_primary_id() && item.url.is_none() {
                if let Some(title_cell) = row
                    .iter()
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| s.len() >= 6 && !s.chars().all(|c| c.is_ascii_digit()))
                    .max_by_key(|s| s.len())
                {
                    item.title = Some(title_cell.to_string());
                }
            }
            item.needs_metadata_resolution = !item.has_primary_id();
            if item.has_primary_id() || item.url.is_some() || item.title.is_some() {
                items.push(item);
            }
        }
    }

    ParsedInputBatch {
        items,
        detected_format: format,
        warnings,
    }
}

fn looks_like_markdown(s: &str) -> bool {
    s.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("# ") || t.starts_with("## ") || (t.contains("](") && t.contains('['))
    })
}

// ============================================================================
// Lightweight pure-Rust Excel (.xlsx) reader (ZIP central directory + flate2 + XML)
// ============================================================================

pub fn parse_xlsx_bytes(bytes: &[u8]) -> Result<ParsedInputBatch> {
    let entries = read_zip_entries(bytes)?;

    let shared_strings = entries
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("xl/sharedStrings.xml"))
        .map(|(_, data)| parse_shared_strings_xml(data))
        .unwrap_or_default();

    // Find first worksheet: prefer sheet1.xml, otherwise first xl/worksheets/sheet*.xml
    let mut sheet_entries: Vec<&(String, Vec<u8>)> = entries
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            lower.starts_with("xl/worksheets/sheet") && lower.ends_with(".xml")
        })
        .collect();
    sheet_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let Some((_, sheet_xml)) = sheet_entries.first() else {
        return Err(FetchError::InvalidInput(
            "xlsx archive contains no xl/worksheets/sheet*.xml".into(),
        ));
    };

    let rows = parse_sheet_xml(sheet_xml, &shared_strings);
    let mut batch = rows_to_batch(rows, InputFormat::Xlsx);
    if batch.items.is_empty() {
        batch
            .warnings
            .push("xlsx worksheet contained no recognized paper identifiers or titles".into());
    }
    Ok(batch)
}

fn read_zip_entries(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    // Locate End of Central Directory (PK\x05\x06)
    let eocd_sig = b"PK\x05\x06";
    let search_start = data.len().saturating_sub(65557);
    let eocd_pos = data[search_start..]
        .windows(4)
        .rposition(|w| w == eocd_sig)
        .map(|p| search_start + p)
        .ok_or_else(|| FetchError::InvalidInput("invalid xlsx zip: missing EOCD".into()))?;

    if eocd_pos + 22 > data.len() {
        return Err(FetchError::InvalidInput("truncated xlsx zip EOCD".into()));
    }
    let cd_size =
        u32::from_le_bytes(data[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
    let cd_offset =
        u32::from_le_bytes(data[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
    if cd_offset + cd_size > data.len() {
        return Err(FetchError::InvalidInput(
            "xlsx central directory out of bounds".into(),
        ));
    }

    let mut out = Vec::new();
    let mut pos = cd_offset;
    let cd_end = cd_offset + cd_size;
    while pos + 46 <= cd_end {
        if &data[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let method = u16::from_le_bytes(data[pos + 10..pos + 12].try_into().unwrap());
        let comp_size = u32::from_le_bytes(data[pos + 20..pos + 24].try_into().unwrap()) as usize;
        let fname_len = u16::from_le_bytes(data[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(data[pos + 30..pos + 32].try_into().unwrap()) as usize;
        let comment_len = u16::from_le_bytes(data[pos + 32..pos + 34].try_into().unwrap()) as usize;
        let local_offset =
            u32::from_le_bytes(data[pos + 42..pos + 46].try_into().unwrap()) as usize;

        if pos + 46 + fname_len > cd_end {
            break;
        }
        let name = String::from_utf8_lossy(&data[pos + 46..pos + 46 + fname_len]).to_string();
        pos += 46 + fname_len + extra_len + comment_len;

        // Only inflate XML files we need
        let lower = name.to_ascii_lowercase();
        if !(lower == "xl/sharedstrings.xml"
            || (lower.starts_with("xl/worksheets/sheet") && lower.ends_with(".xml")))
        {
            continue;
        }

        if local_offset + 30 > data.len() || &data[local_offset..local_offset + 4] != b"PK\x03\x04"
        {
            return Err(FetchError::InvalidInput(format!(
                "invalid local header for xlsx entry {name}"
            )));
        }
        let l_fname_len = u16::from_le_bytes(
            data[local_offset + 26..local_offset + 28]
                .try_into()
                .unwrap(),
        ) as usize;
        let l_extra_len = u16::from_le_bytes(
            data[local_offset + 28..local_offset + 30]
                .try_into()
                .unwrap(),
        ) as usize;
        let payload_start = local_offset + 30 + l_fname_len + l_extra_len;
        let payload_end = payload_start + comp_size;
        if payload_end > data.len() {
            return Err(FetchError::InvalidInput(format!(
                "truncated payload for xlsx entry {name}"
            )));
        }
        let compressed = &data[payload_start..payload_end];
        let decompressed = match method {
            0 => compressed.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(compressed);
                let mut buf = Vec::new();
                dec.read_to_end(&mut buf).map_err(|e| {
                    FetchError::InvalidInput(format!("xlsx deflate error for {name}: {e}"))
                })?;
                buf
            }
            other => {
                return Err(FetchError::InvalidInput(format!(
                    "unsupported xlsx zip compression method {other}"
                )));
            }
        };
        out.push((name, decompressed));
    }
    Ok(out)
}

fn parse_shared_strings_xml(bytes: &[u8]) -> Vec<String> {
    let xml = String::from_utf8_lossy(bytes);
    let mut strings = Vec::new();
    let mut pos = 0;
    while let Some(si_start) = xml[pos..].find("<si") {
        let abs_start = pos + si_start;
        let Some(tag_end) = xml[abs_start..].find('>') else {
            break;
        };
        let content_start = abs_start + tag_end + 1;
        let Some(si_close) = xml[content_start..].find("</si>") else {
            break;
        };
        let si_body = &xml[content_start..content_start + si_close];
        strings.push(extract_all_t_elements(si_body));
        pos = content_start + si_close + 5;
    }
    strings
}

fn extract_all_t_elements(fragment: &str) -> String {
    let mut out = String::new();
    let mut pos = 0;
    while let Some(t_rel) = fragment[pos..].find("<t") {
        let abs = pos + t_rel;
        let next_char = fragment[abs + 2..].chars().next();
        if !matches!(next_char, Some('>') | Some(' ')) {
            pos = abs + 2;
            continue;
        }
        let Some(open_end) = fragment[abs..].find('>') else {
            break;
        };
        if fragment[abs..abs + open_end].ends_with('/') {
            pos = abs + open_end + 1;
            continue;
        }
        let text_start = abs + open_end + 1;
        let Some(close_t) = fragment[text_start..].find("</t>") else {
            break;
        };
        out.push_str(&unescape_xml(&fragment[text_start..text_start + close_t]));
        pos = text_start + close_t + 4;
    }
    out
}

fn parse_sheet_xml(bytes: &[u8], shared: &[String]) -> Vec<Vec<String>> {
    let xml = String::from_utf8_lossy(bytes);
    let mut rows = Vec::new();
    let mut pos = 0;

    while let Some(row_rel) = xml[pos..].find("<row") {
        let row_start = pos + row_rel;
        let Some(row_open_end) = xml[row_start..].find('>') else {
            break;
        };
        if xml[row_start..row_start + row_open_end].ends_with('/') {
            pos = row_start + row_open_end + 1;
            continue;
        }
        let content_start = row_start + row_open_end + 1;
        let Some(row_close) = xml[content_start..].find("</row>") else {
            break;
        };
        let row_body = &xml[content_start..content_start + row_close];
        pos = content_start + row_close + 6;

        let mut row_cells: Vec<(usize, String)> = Vec::new();
        let mut cpos = 0;
        while let Some(c_rel) = row_body[cpos..].find("<c") {
            let c_start = cpos + c_rel;
            let next_ch = row_body[c_start + 2..].chars().next();
            if !matches!(next_ch, Some('>') | Some(' ')) {
                cpos = c_start + 2;
                continue;
            }
            let Some(c_open_end) = row_body[c_start..].find('>') else {
                break;
            };
            let attrs = &row_body[c_start + 2..c_start + c_open_end];
            let self_closing = attrs.ends_with('/');
            let col_idx = xml_attr(attrs, "r")
                .and_then(col_index_from_ref)
                .unwrap_or(row_cells.len());
            let cell_type = xml_attr(attrs, "t").unwrap_or("n");

            if self_closing {
                cpos = c_start + c_open_end + 1;
                continue;
            }

            let c_inner_start = c_start + c_open_end + 1;
            let Some(c_close) = row_body[c_inner_start..].find("</c>") else {
                break;
            };
            let c_body = &row_body[c_inner_start..c_inner_start + c_close];
            cpos = c_inner_start + c_close + 4;

            let val = if cell_type == "inlineStr" {
                extract_all_t_elements(c_body)
            } else if let Some(v_raw) = extract_tag_text(c_body, "v") {
                if cell_type == "s" {
                    v_raw
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|idx| shared.get(idx))
                        .cloned()
                        .unwrap_or_default()
                } else {
                    unescape_xml(&v_raw)
                }
            } else {
                String::new()
            };

            if !val.trim().is_empty() {
                row_cells.push((col_idx, val.trim().to_string()));
            }
        }

        if !row_cells.is_empty() {
            let max_col = row_cells.iter().map(|(idx, _)| *idx).max().unwrap_or(0);
            let mut dense = vec![String::new(); max_col + 1];
            for (idx, val) in row_cells {
                dense[idx] = val;
            }
            rows.push(dense);
        }
    }

    rows
}

fn col_index_from_ref(cell_ref: &str) -> Option<usize> {
    let mut col = 0usize;
    let mut has_alpha = false;
    for ch in cell_ref.chars() {
        if ch.is_ascii_alphabetic() {
            has_alpha = true;
            col = col * 26 + ((ch.to_ascii_uppercase() as usize) - ('A' as usize) + 1);
        } else {
            break;
        }
    }
    has_alpha.then(|| col.saturating_sub(1))
}

fn xml_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    if let Some(pos) = attrs.find(&needle) {
        let rest = &attrs[pos + needle.len()..];
        if let Some(end) = rest.find('"') {
            return Some(&rest[..end]);
        }
    }
    let needle_sq = format!("{name}='");
    if let Some(pos) = attrs.find(&needle_sq) {
        let rest = &attrs[pos + needle_sq.len()..];
        if let Some(end) = rest.find('\'') {
            return Some(&rest[..end]);
        }
    }
    None
}

fn extract_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let open_end = xml[start..].find('>')? + start;
    let end = xml[open_end + 1..].find(&close)? + open_end + 1;
    Some(xml[open_end + 1..end].to_string())
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with('&') {
            if let Some(semi) = s[i..].find(';') {
                let entity = &s[i + 1..i + semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn build_minimal_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut cd = Vec::new();
        for (name, content) in files {
            let local_offset = buf.len() as u32;
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content).unwrap();
            let comp = enc.finish().unwrap();

            // Local file header
            buf.extend_from_slice(b"PK\x03\x04");
            buf.extend_from_slice(&20u16.to_le_bytes()); // version
            buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            buf.extend_from_slice(&8u16.to_le_bytes()); // deflate
            buf.extend_from_slice(&0u32.to_le_bytes()); // time/date
            buf.extend_from_slice(&0u32.to_le_bytes()); // crc32
            buf.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(content.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            buf.extend_from_slice(name.as_bytes());
            buf.extend_from_slice(&comp);

            // Central directory entry
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&8u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = buf.len() as u32;
        let cd_size = cd.len() as u32;
        buf.extend_from_slice(&cd);
        buf.extend_from_slice(b"PK\x05\x06");
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(files.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(files.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    #[test]
    fn normalizes_chinese_fullwidth_doi() {
        assert_eq!(
            normalize_doi("doi：１０．１０１６／j.joca.2023.01.001。"),
            Some("10.1016/j.joca.2023.01.001".to_string())
        );
        assert_eq!(
            normalize_doi(
                "https://dx.doi.org/10.1002/(SICI)1097-0142(1999)85:1<1::AID-CNCR1>3.0.CO;2-L,"
            ),
            Some("10.1002/(sici)1097-0142(1999)85:1<1::aid-cncr1>3.0.co;2-l".to_string())
        );
    }

    #[test]
    fn parses_urls_and_identifiers() {
        let pmc = parse_text("https://pmc.ncbi.nlm.nih.gov/articles/PMC10812345/");
        assert_eq!(pmc.items[0].pmcid.as_deref(), Some("PMC10812345"));
        assert!(!pmc.items[0].needs_metadata_resolution);

        let ax = parse_text("https://arxiv.org/pdf/2401.12345v2.pdf");
        assert_eq!(ax.items[0].arxiv_id.as_deref(), Some("2401.12345v2"));

        let bio = parse_text("https://www.biorxiv.org/content/10.1101/2023.05.01.538999v1");
        assert_eq!(
            bio.items[0].doi.as_deref(),
            Some("10.1101/2023.05.01.538999")
        );
    }

    #[test]
    fn parses_bibtex_and_ris_and_csl_json() {
        let bib = r#"
@article{smith2023knee,
  title = {Deep Learning for {Knee} MRI Meniscus Tears},
  author = {Smith, Jane and Doe, John},
  journal = {Radiology},
  year = {2023},
  volume = {306},
  number = {2},
  pages = {100--110},
  doi = {10.1148/radiol.221234}
}
"#;
        let parsed = parse_text(bib);
        assert_eq!(parsed.detected_format, InputFormat::Bibtex);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(
            parsed.items[0].doi.as_deref(),
            Some("10.1148/radiol.221234")
        );
        assert_eq!(parsed.items[0].authors.len(), 2);
        assert_eq!(parsed.items[0].year, Some(2023));

        let ris = "TY  - JOUR\nTI  - Cartilage Segmentation\nAU  - Lee, Min\nPY  - 2022\nDO  - 10.1007/s00330-022-0001\nER  - \n";
        let parsed_ris = parse_text(ris);
        assert_eq!(parsed_ris.detected_format, InputFormat::Ris);
        assert_eq!(
            parsed_ris.items[0].doi.as_deref(),
            Some("10.1007/s00330-022-0001")
        );

        let csl = r#"[{"id":"k1","title":"Test CSL","DOI":"10.1016/j.art.2021.01.001","author":[{"family":"Kim","given":"Ji"}],"issued":{"date-parts":[[2021]]}}]"#;
        let parsed_csl = parse_text(csl);
        assert_eq!(parsed_csl.detected_format, InputFormat::CslJson);
        assert_eq!(parsed_csl.items[0].year, Some(2021));
    }

    #[test]
    fn parses_csv_and_xlsx_and_reference_list() {
        let csv = "doi,title,year\n10.1038/s41591-023-0001,\"Paper, with comma\",2023\n,Only Title Needed,2024\n";
        let parsed_csv = parse_text(csv);
        assert_eq!(parsed_csv.detected_format, InputFormat::Csv);
        assert_eq!(parsed_csv.items.len(), 2);
        assert!(!parsed_csv.items[0].needs_metadata_resolution);
        assert!(parsed_csv.items[1].needs_metadata_resolution);

        let shared = br#"<?xml version="1.0" encoding="UTF-8"?><sst><si><t>DOI</t></si><si><t>Title</t></si><si><t>10.1126/science.abc1234</t></si><si><t>XLSX Paper Title</t></si></sst>"#;
        let sheet = br#"<?xml version="1.0" encoding="UTF-8"?><worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2" t="s"><v>3</v></c></row></sheetData></worksheet>"#;
        let xlsx = build_minimal_zip(&[
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let parsed_xlsx = parse_bytes(Some("refs.xlsx"), &xlsx).unwrap();
        assert_eq!(parsed_xlsx.detected_format, InputFormat::Xlsx);
        assert_eq!(parsed_xlsx.items.len(), 1);
        assert_eq!(
            parsed_xlsx.items[0].doi.as_deref(),
            Some("10.1126/science.abc1234")
        );
        assert_eq!(
            parsed_xlsx.items[0].title.as_deref(),
            Some("XLSX Paper Title")
        );

        let refs = "[1] Smith J, Doe A. Automated meniscus grading in MRI. Radiology. 2022;305(1):12-20.\n[2] Zhang W. 深度学习医学影像综述[J]. 中国医学影像技术, 2023, 39(1): 1-6.";
        let parsed_refs = parse_text(refs);
        assert_eq!(parsed_refs.detected_format, InputFormat::ReferenceList);
        assert_eq!(parsed_refs.items.len(), 2);
        assert!(parsed_refs.items[0].needs_metadata_resolution);
        assert_eq!(parsed_refs.items[0].year, Some(2022));
    }
}
