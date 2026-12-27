//! Local full-text verification for downloaded PDFs and JATS XML.
//!
//! All entry points are total: they never panic on malformed input and always
//! return a populated [`crate::domain::Verification`].

use crate::domain::{PaperRef, Verification};
use std::path::Path;

const JATS_MAX_BYTES: u64 = 20 * 1024 * 1024;
const FIRST_PAGE_CHARS: usize = 500;
const TITLE_THRESHOLD: f64 = 0.6;
// ponytail: 0.6 coverage threshold is a heuristic; tune with labeled rejections when they appear.

pub fn verify_pdf(path: &Path, expected: &PaperRef) -> Verification {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read file: {e}"), 0),
    };
    verify_pdf_bytes(&bytes, expected)
}

/// Like [`verify_pdf`], with the candidate download URL available as an
/// identity hint. Used only when the caller supplied a DOI but no title and
/// the PDF's text-layer lacks a printed DOI (common for older OA PDFs).
/// Body completeness checks stay identical; a wrong-title preview still fails.
pub fn verify_pdf_with_source_url(
    path: &Path,
    expected: &PaperRef,
    source_url: Option<&str>,
) -> Verification {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read file: {e}"), 0),
    };
    verify_pdf_bytes_impl(&bytes, expected, source_url)
}

pub fn verify_pdf_bytes(bytes: &[u8], expected: &PaperRef) -> Verification {
    verify_pdf_bytes_impl(bytes, expected, None)
}

fn verify_pdf_bytes_impl(
    bytes: &[u8],
    expected: &PaperRef,
    source_url: Option<&str>,
) -> Verification {
    if !crate::domain::looks_like_pdf(bytes) {
        return fail("not a PDF".into(), 0);
    }
    let doc = match lopdf::Document::load_mem(bytes) {
        Ok(d) => d,
        Err(e) => return fail(format!("PDF load failed: {e}"), 0),
    };
    let pages_map = doc.get_pages();
    let pages = pages_map.len();
    if pages == 0 {
        return fail("PDF has no pages".into(), 0);
    }

    // Inspect only the opening pages; never allocate whole-document extracted text.
    let mut ids = pages_map.keys().take(2).copied();
    let Some(first) = ids.next().and_then(|id| doc.extract_text(&[id]).ok()) else {
        return fail("PDF has no usable text layer; OCR needed".into(), pages);
    };
    let first = normalize_title(&first);
    if first.is_empty() {
        return fail("PDF has no usable text layer; OCR needed".into(), pages);
    }
    let second = match ids.next() {
        Some(id) => match doc.extract_text(&[id]) {
            Ok(text) => normalize_title(&text),
            Err(_) => String::new(),
        },
        None => String::new(),
    };
    let combined = if second.is_empty() {
        first.clone()
    } else {
        format!("{first} {second}")
    };
    let head: String = first.chars().take(FIRST_PAGE_CHARS).collect();
    if looks_like_supporting(&head) {
        return Verification {
            ok: false,
            reason: "supporting information / supplementary material detected".into(),
            pages,
            title_match: None,
            has_text: true,
        };
    }
    if looks_like_template_document(&head) && !identifier_present(&combined, expected) {
        return Verification {
            ok: false,
            reason: "publisher author/permission template document detected".into(),
            pages,
            title_match: Some(false),
            has_text: true,
        };
    }
    let title_match = expected
        .title
        .as_ref()
        .map(|title| title_matches(&combined, title));
    let identity_ok = if expected.title.is_some() {
        title_match == Some(true)
    } else if identifier_present(&combined, expected) {
        true
    } else {
        expected
            .doi
            .as_deref()
            .is_some_and(|doi| source_url_contains_doi(source_url, doi))
    };
    if !identity_ok {
        return Verification {
            ok: false,
            reason: if expected.title.is_some() {
                "title mismatch"
            } else {
                "expected identifier required"
            }
            .into(),
            pages,
            title_match,
            has_text: true,
        };
    }
    let body_marker = [
        "introduction",
        "methods",
        "results",
        "discussion",
        "references",
    ]
    .iter()
    .any(|marker| contains_word(&first, marker) || contains_word(&second, marker));
    let complete = if pages >= 2 {
        let body_chars = second.chars().filter(|c| c.is_alphanumeric()).count();
        body_chars >= 120 || body_marker
    } else {
        // Single-page PDFs are legitimate for short articles / synthesized fulltext,
        // but a title+DOI+abstract preview must not pass.
        let first_chars = first.chars().filter(|c| c.is_alphanumeric()).count();
        body_marker || first_chars >= 600
    };
    if !complete {
        return Verification {
            ok: false,
            reason: "PDF appears to be a first-page preview, not full text".into(),
            pages,
            title_match,
            has_text: true,
        };
    }
    Verification {
        ok: true,
        reason: "identity and fulltext body verified".into(),
        pages,
        title_match,
        has_text: true,
    }
}

pub fn verify_jats_xml(path: &Path, expected: &PaperRef) -> Verification {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read file: {e}"), 0),
    };
    verify_jats_xml_bytes(&bytes, expected)
}

pub fn verify_jats_xml_bytes(bytes: &[u8], expected: &PaperRef) -> Verification {
    if bytes.len() as u64 > JATS_MAX_BYTES {
        return fail("file exceeds 20MB cap".into(), 0);
    }
    if crate::domain::looks_like_html(bytes) {
        return fail("HTML document, not JATS XML".into(), 0);
    }
    let xml = match parse_article_xml(bytes) {
        Ok(xml) => xml,
        Err(reason) => return fail(reason, 0),
    };
    if !matches!(
        xml.root.as_str(),
        "article" | "TEI" | "tei" | "pmc-articleset"
    ) && !(xml.root == "response" && xml.saw_article)
    {
        return fail("missing <article> or <TEI> root".into(), 0);
    }
    if xml
        .body_text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .count()
        < 120
    {
        return fail("XML body is empty or not substantive".into(), 0);
    }
    let title_match = expected
        .title
        .as_ref()
        .map(|title| title_matches(&xml.title, title));
    if title_match == Some(false) {
        return Verification {
            ok: false,
            reason: "title mismatch".into(),
            pages: 0,
            title_match,
            has_text: true,
        };
    }
    if let Some(doi) = &expected.doi {
        if !xml
            .doi
            .as_deref()
            .is_some_and(|found| found.eq_ignore_ascii_case(doi))
        {
            return Verification {
                ok: false,
                reason: "expected DOI not found in article metadata".into(),
                pages: 0,
                title_match,
                has_text: true,
            };
        }
    } else if let Some(pmid) = &expected.pmid {
        let want_pmid = pmid.trim();
        let matched = xml
            .pmid
            .as_deref()
            .is_some_and(|found| found.trim().eq_ignore_ascii_case(want_pmid))
            || title_match == Some(true);
        if !matched {
            return Verification {
                ok: false,
                reason: "expected PMID not found in article metadata".into(),
                pages: 0,
                title_match,
                has_text: true,
            };
        }
    } else if let Some(pmcid) = &expected.pmcid {
        let norm_pmc = |s: &str| {
            s.trim()
                .trim_start_matches("PMC")
                .trim_start_matches("pmc")
                .to_ascii_lowercase()
        };
        let want_pmc = norm_pmc(pmcid);
        let matched = xml
            .pmcid
            .as_deref()
            .is_some_and(|found| !want_pmc.is_empty() && norm_pmc(found) == want_pmc)
            || title_match == Some(true);
        if !matched {
            return Verification {
                ok: false,
                reason: "expected PMCID not found in article metadata".into(),
                pages: 0,
                title_match,
                has_text: true,
            };
        }
    } else if expected.title.is_none()
        && !identifier_present(&xml.doi.clone().unwrap_or_default(), expected)
    {
        return fail("expected identifier required".into(), 0);
    }
    Verification {
        ok: true,
        reason: "JATS XML identity and body verified".into(),
        pages: 0,
        title_match,
        has_text: true,
    }
}

fn source_url_contains_doi(source_url: Option<&str>, doi: &str) -> bool {
    let Some(url) = source_url else {
        return false;
    };
    if doi.trim().len() < 6 {
        return false;
    }
    let normalized = url
        .to_ascii_lowercase()
        .replace("%2f", "/")
        .replace("%2F", "/");
    normalized.contains(&doi.trim().to_ascii_lowercase())
}

struct ParsedArticleXml {
    root: String,
    saw_article: bool,
    body_text: String,
    title: String,
    doi: Option<String>,
    pmid: Option<String>,
    pmcid: Option<String>,
}

fn parse_article_xml(bytes: &[u8]) -> Result<ParsedArticleXml, String> {
    let source = std::str::from_utf8(bytes).map_err(|_| "XML is not valid UTF-8".to_string())?;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let (mut i, mut stack) = (0, Vec::<String>::new());
    let (mut root, mut body_depth, mut doi_depth, mut root_closed, mut body_text, mut title) =
        (None, None, None, false, String::new(), String::new());
    let mut title_depth: Option<usize> = None;
    let mut pmid_depth: Option<usize> = None;
    let mut pmcid_depth: Option<usize> = None;
    let mut saw_article = false;
    let mut doi: Option<String> = None;
    let mut pmid: Option<String> = None;
    let mut pmcid: Option<String> = None;
    while i < source.len() {
        if !source[i..].starts_with('<') {
            let end = source[i..].find('<').map_or(source.len(), |n| i + n);
            let raw = &source[i..end];
            if stack.is_empty() {
                if !raw.trim().is_empty() {
                    return Err("text outside XML root".into());
                }
            } else {
                let decoded = decode_xml_text(raw)?;
                if body_depth.is_some() {
                    body_text.push_str(&decoded);
                    body_text.push(' ');
                }
                if title_depth.is_some() {
                    title.push_str(&decoded);
                }
                if doi_depth == Some(stack.len()) {
                    if let Some(value) = doi.as_mut() {
                        value.push_str(&decoded);
                    }
                }
                if pmid_depth == Some(stack.len()) {
                    if let Some(value) = pmid.as_mut() {
                        value.push_str(&decoded);
                    }
                }
                if pmcid_depth == Some(stack.len()) {
                    if let Some(value) = pmcid.as_mut() {
                        value.push_str(&decoded);
                    }
                }
            }
            i = end;
            continue;
        }
        if source[i..].starts_with("<!--") {
            i += 4;
            i = source[i..]
                .find("-->")
                .map(|n| i + n + 3)
                .ok_or("malformed XML comment")?;
            continue;
        }
        if source[i..].starts_with("<![CDATA[") {
            i += 9;
            let end = source[i..]
                .find("]]>")
                .map(|n| i + n)
                .ok_or("malformed XML CDATA")?;
            if body_depth.is_some() {
                body_text.push_str(&source[i..end]);
                body_text.push(' ');
            }
            if title_depth.is_some() {
                title.push_str(&source[i..end]);
            }
            if doi_depth == Some(stack.len()) {
                if let Some(value) = doi.as_mut() {
                    value.push_str(&source[i..end]);
                }
            }
            if pmid_depth == Some(stack.len()) {
                if let Some(value) = pmid.as_mut() {
                    value.push_str(&source[i..end]);
                }
            }
            if pmcid_depth == Some(stack.len()) {
                if let Some(value) = pmcid.as_mut() {
                    value.push_str(&source[i..end]);
                }
            }
            i = end + 3;
            continue;
        }
        if source[i..].starts_with("<?") {
            i += 2;
            i = source[i..]
                .find("?>")
                .map(|n| i + n + 2)
                .ok_or("malformed XML processing instruction")?;
            continue;
        }
        if source[i..].starts_with("<!") {
            let (mut quote, mut subset) = (None, 0usize);
            i += 2;
            while i < source.len() {
                let b = source.as_bytes()[i];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else {
                    match b {
                        b'\'' | b'"' => quote = Some(b),
                        b'[' => subset += 1,
                        b']' => subset = subset.saturating_sub(1),
                        b'>' if subset == 0 => break,
                        _ => {}
                    }
                }
                i += 1;
            }
            if i == source.len() {
                return Err("truncated XML declaration".into());
            }
            i += 1;
            continue;
        }
        let end = xml_tag_end(source, i + 1).ok_or("truncated XML tag")?;
        let mut tag = source[i + 1..end].trim();
        if let Some(closing) = tag.strip_prefix('/') {
            let name = closing.trim();
            let local = name.rsplit(':').next().unwrap_or(name);
            if name.is_empty()
                || name.contains(char::is_whitespace)
                || stack.pop().as_deref() != Some(local)
            {
                return Err("mismatched XML closing tag".into());
            }
            if title_depth == Some(stack.len() + 1) {
                title_depth = None;
            }
            if doi_depth == Some(stack.len() + 1) {
                doi_depth = None;
            }
            if pmid_depth == Some(stack.len() + 1) {
                pmid_depth = None;
            }
            if pmcid_depth == Some(stack.len() + 1) {
                pmcid_depth = None;
            }
            if body_depth == Some(stack.len() + 1) {
                body_depth = None;
            }
            if stack.is_empty() {
                root_closed = true;
            }
        } else {
            let self_closing = tag.ends_with('/');
            if self_closing {
                tag = tag[..tag.len() - 1].trim_end();
            }
            let split = tag.find(char::is_whitespace).unwrap_or(tag.len());
            let qualified = &tag[..split];
            if !valid_xml_name(qualified) || !valid_xml_attributes(&tag[split..]) {
                return Err("malformed XML element or attributes".into());
            }
            let local = qualified
                .rsplit(':')
                .next()
                .unwrap_or(qualified)
                .to_string();
            let parent = stack.last().map(String::as_str);
            if root_closed || (root.is_some() && stack.is_empty()) {
                return Err("multiple XML root elements".into());
            }
            if root.is_none() {
                root = Some(local.clone());
            }
            if local == "article" {
                saw_article = true;
            }
            if local == "body" && body_depth.is_none() {
                body_depth = Some(stack.len() + 1);
            }
            if title_depth.is_none() && title.trim().is_empty() && !self_closing {
                let in_excluded_ancestor = stack.iter().any(|s| {
                    matches!(
                        s.as_str(),
                        "back"
                            | "ref-list"
                            | "ref"
                            | "mixed-citation"
                            | "element-citation"
                            | "listBibl"
                            | "biblStruct"
                            | "bibl"
                    )
                });
                let is_jats_front_title = local == "article-title"
                    && !in_excluded_ancestor
                    && stack
                        .iter()
                        .any(|s| matches!(s.as_str(), "front" | "article-meta" | "title-group"));
                let is_tei_title = local == "title"
                    && matches!(root.as_deref(), Some("TEI" | "tei"))
                    && !in_excluded_ancestor;
                if is_jats_front_title || is_tei_title {
                    title.clear();
                    title_depth = Some(stack.len() + 1);
                }
            }
            if local == "article-id" && parent == Some("article-meta") {
                if let Some(id_type) = xml_attribute(&tag[split..], "pub-id-type") {
                    if id_type.eq_ignore_ascii_case("doi") {
                        doi = Some(String::new());
                        doi_depth = Some(stack.len() + 1);
                    } else if id_type.eq_ignore_ascii_case("pmid") {
                        pmid = Some(String::new());
                        pmid_depth = Some(stack.len() + 1);
                    } else if id_type.eq_ignore_ascii_case("pmc")
                        || id_type.eq_ignore_ascii_case("pmcid")
                    {
                        pmcid = Some(String::new());
                        pmcid_depth = Some(stack.len() + 1);
                    }
                }
            }
            if !self_closing {
                stack.push(local);
            }
        }
        i = end + 1;
    }
    if !stack.is_empty() || root.is_none() || !root_closed || body_depth.is_some() {
        return Err("truncated XML or missing <body>".into());
    }
    let root = root.unwrap();
    if !matches!(root.as_str(), "article" | "TEI" | "tei" | "pmc-articleset")
        && !(root == "response" && saw_article)
    {
        return Err("missing <article> or <TEI> root".into());
    }
    Ok(ParsedArticleXml {
        root,
        saw_article,
        body_text,
        title: title.trim().to_string(),
        doi: doi.map(|s| s.trim().to_string()),
        pmid: pmid.map(|s| s.trim().to_string()),
        pmcid: pmcid.map(|s| s.trim().to_string()),
    })
}

fn valid_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == ':')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '-' | '.'))
}

fn valid_xml_attributes(mut tail: &str) -> bool {
    let mut names = std::collections::HashSet::new();
    while !tail.trim_start().is_empty() {
        let trimmed = tail.trim_start();
        let consumed = tail.len() - trimmed.len();
        tail = &tail[consumed..];
        let name_end = tail
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(tail.len());
        if name_end == 0 || !valid_xml_name(&tail[..name_end]) {
            return false;
        }
        let name = &tail[..name_end];
        if !names.insert(name) {
            return false;
        }
        tail = tail[name_end..].trim_start();
        let Some(value) = tail.strip_prefix('=') else {
            return false;
        };
        tail = value.trim_start();
        let Some(quote) = tail.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
            return false;
        };
        tail = &tail[quote.len_utf8()..];
        let Some(end) = tail.find(quote) else {
            return false;
        };
        let value = &tail[..end];
        if value.contains('<') || decode_xml_text(value).is_err() {
            return false;
        }
        tail = &tail[end + quote.len_utf8()..];
        if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
            return false;
        }
    }
    true
}

fn xml_tag_end(source: &str, mut i: usize) -> Option<usize> {
    let mut quote = None;
    while i < source.len() {
        let byte = source.as_bytes()[i];
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'>' => return Some(i),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn xml_attribute(tag_tail: &str, wanted: &str) -> Option<String> {
    let bytes = tag_tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        if start == i {
            break;
        }
        let name = &tag_tail[start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() || bytes[i] != b'=' {
            return None;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() || !matches!(bytes[i], b'\'' | b'"') {
            return None;
        }
        let quote = bytes[i];
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i == bytes.len() {
            return None;
        }
        if name == wanted {
            return Some(tag_tail[start..i].to_string());
        }
        i += 1;
    }
    None
}

fn decode_xml_text(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + 1..];
        let end = tail.find(';').ok_or("unterminated XML entity")?;
        let entity = &tail[..end];
        let ch = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ if entity.starts_with("#x") => char::from_u32(
                u32::from_str_radix(&entity[2..], 16)
                    .map_err(|_| "invalid XML character reference")?,
            )
            .ok_or("invalid XML character reference")?,
            _ if entity.starts_with('#') => char::from_u32(
                entity[1..]
                    .parse()
                    .map_err(|_| "invalid XML character reference")?,
            )
            .ok_or("invalid XML character reference")?,
            _ => return Err("unknown XML entity".into()),
        };
        out.push(ch);
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Verify a downloaded HTML article page: it must contain an actual
/// `<article>`/`<main>` body with article sections, match the title/DOI, and
/// not be a browser-check/challenge interstitial.
pub fn verify_html(path: &Path, expected: &PaperRef) -> Verification {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return fail(format!("cannot read file: {e}"), 0),
    };
    verify_html_bytes(&bytes, expected)
}

pub fn verify_html_bytes(bytes: &[u8], expected: &PaperRef) -> Verification {
    if bytes.len() as u64 > JATS_MAX_BYTES {
        return fail("file exceeds 20MB cap".into(), 0);
    }
    if crate::domain::looks_like_pdf(bytes) {
        return fail("PDF content is not an HTML article".into(), 0);
    }
    let html = String::from_utf8_lossy(bytes);
    let doc = scraper::Html::parse_document(&html);
    let mut raw_text = String::new();
    let mut clean_text = String::new();
    let mut headings: Vec<String> = Vec::new();
    let mut container = false;
    for selector in ["article", "main"] {
        let Ok(sel) = scraper::Selector::parse(selector) else {
            continue;
        };
        if let Some(el) = doc.select(&sel).next() {
            container = true;
            raw_text = el.text().collect::<Vec<_>>().join(" ");
            collect_clean_element_text(el, &mut clean_text, &mut headings);
            break;
        }
    }
    if !container {
        if let Ok(sel) = scraper::Selector::parse("body") {
            if let Some(el) = doc.select(&sel).next() {
                raw_text = el.text().collect::<Vec<_>>().join(" ");
                collect_clean_element_text(el, &mut clean_text, &mut headings);
            }
        }
    }
    let raw_lower = normalize_title(&raw_text);
    let normalized = normalize_title(&clean_text);
    let chars = normalized.chars().count();
    let lower = normalized.to_ascii_lowercase();
    if raw_lower.contains("checking your browser") && !lower.contains("introduction") {
        return fail("HTML is a browser verification page".into(), 0);
    }
    if crate::domain::challenge_markers(bytes) && !lower.contains("introduction") {
        return fail("HTML is a challenge or access-denied page".into(), 0);
    }
    if looks_like_login_or_paywall_only(&raw_lower, &lower, &headings) {
        return fail("HTML is a login or paywall teaser page".into(), 0);
    }
    let section_hits = [
        "introduction",
        "background",
        "methods",
        "materials",
        "patients",
        "results",
        "discussion",
        "conclusion",
        "references",
    ]
    .iter()
    .filter(|marker| contains_word(&lower, marker))
    .count();
    if !container || chars < 1200 || section_hits < 2 {
        return fail("HTML does not contain a full article body".into(), 0);
    }
    if let Some(title) = &expected.title {
        let matched = title_matches(&normalized, title);
        return Verification {
            ok: matched,
            reason: if matched {
                "HTML article title match".into()
            } else {
                "HTML title mismatch".into()
            },
            pages: 0,
            title_match: Some(matched),
            has_text: true,
        };
    }
    if identifier_present(&normalized, expected) {
        return Verification {
            ok: true,
            reason: "HTML article identifier found".into(),
            pages: 0,
            title_match: Some(true),
            has_text: true,
        };
    }
    fail("expected identifier not found in HTML".into(), 0)
}

/// Normalize raw extracted text: strip tag-like markup, collapse whitespace,
/// lower-case. Used for both loose text and title comparison.
pub fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_ws = false;
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if in_tag => {}
            c if c.is_whitespace() => {
                if !last_ws && !out.is_empty() {
                    out.push(' ');
                }
                last_ws = true;
            }
            c => {
                out.extend(c.to_lowercase());
                last_ws = false;
            }
        }
    }
    out.trim().to_string()
}

/// Coverage of expected-title words inside extracted text.
/// Sparse titles (<2 meaningful words) fall back to normalized substring.
pub fn title_matches(text: &str, title: &str) -> bool {
    let t_words: Vec<String> = tokenize(title);
    if t_words.len() < 2 {
        // sparse/empty title: normalized substring on both sides
        return t_words.is_empty() || normalize_title(text).contains(&normalize_title(title));
    }
    let hay_words = tokenize(text);
    let haystack: std::collections::HashSet<&str> = hay_words.iter().map(|w| w.as_str()).collect();
    let hits = t_words
        .iter()
        .filter(|w| haystack.contains(w.as_str()))
        .count() as f64;
    hits / t_words.len() as f64 >= TITLE_THRESHOLD
}

/// True when the opening chunk of a document reads like supplementary material.
pub fn looks_like_supporting(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "supporting information",
        "supplementary material",
        "electronic supplementary",
        "reporting summary",
        "supplementary information",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

/// True when the opening chunk of a PDF reads like a generic publisher
/// template (e.g. LWW/Wolters Kluwer `Author-Document.pdf`, copyright transfer,
/// permission request, or instructions for authors) rather than the paper.
pub fn looks_like_template_document(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "author permission",
        "permission request form",
        "copyright transfer agreement",
        "license to publish",
        "instructions for authors",
        "reprint order form",
        "wolters kluwer health author",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn collect_clean_element_text(
    el: scraper::ElementRef<'_>,
    out: &mut String,
    headings: &mut Vec<String>,
) {
    for child in el.children() {
        match child.value() {
            scraper::Node::Text(t) => {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(&t.text);
            }
            scraper::Node::Element(elem) => {
                let tag = elem.name().to_ascii_lowercase();
                if matches!(
                    tag.as_str(),
                    "nav" | "aside" | "footer" | "script" | "style" | "noscript"
                ) {
                    continue;
                }
                let class_attr = elem.attr("class").unwrap_or("").to_ascii_lowercase();
                let id_attr = elem.attr("id").unwrap_or("").to_ascii_lowercase();
                let role_attr = elem.attr("role").unwrap_or("").to_ascii_lowercase();
                if role_attr == "navigation"
                    || role_attr == "complementary"
                    || class_attr.contains("sidebar")
                    || class_attr.contains("nav-")
                    || class_attr.contains("navbar")
                    || class_attr.contains("breadcrumb")
                    || id_attr.contains("sidebar")
                {
                    continue;
                }
                if let Some(child_el) = scraper::ElementRef::wrap(child) {
                    if matches!(tag.as_str(), "h1" | "h2" | "h3" | "h4") {
                        let h = normalize_title(&child_el.text().collect::<Vec<_>>().join(" "));
                        if !h.is_empty() {
                            headings.push(h);
                        }
                    }
                    collect_clean_element_text(child_el, out, headings);
                }
            }
            _ => {}
        }
    }
}

fn contains_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == word)
}

fn looks_like_login_or_paywall_only(
    raw_lower: &str,
    clean_lower: &str,
    headings: &[String],
) -> bool {
    let paywall = [
        "purchase this article",
        "purchase the article",
        "purchase options",
        "access this article for",
        "buy this article",
        "buy the article",
        "rent this article",
        "purchase pdf",
        "subscribe to access",
        "sign in to view full text",
        "institutional login required",
    ]
    .iter()
    .any(|m| raw_lower.contains(m) || clean_lower.contains(m));
    if !paywall {
        return false;
    }
    // Full articles contain at least 2 distinct body section headings (e.g.
    // Methods + Results, or Patients and Methods + Discussion); paywall teasers
    // with only Abstract + nav links do not.
    let body_section_markers = ["methods", "results", "discussion", "conclusion"];
    let heading_hits = body_section_markers
        .iter()
        .filter(|marker| headings.iter().any(|h| contains_word(h, marker)))
        .count();
    if heading_hits >= 2 {
        return false;
    }
    // Fallback if article uses non-heading elements for section titles: require
    // >= 3 distinct body markers AND substantial body text (> 4000 chars).
    let text_hits = body_section_markers
        .iter()
        .filter(|marker| contains_word(clean_lower, marker))
        .count();
    !(text_hits >= 3 && clean_lower.chars().count() >= 4000)
}

fn tokenize(s: &str) -> Vec<String> {
    normalize_title(s)
        .split_whitespace()
        .filter(|w| w.len() >= 3)
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

fn identifier_present(text: &str, expected: &PaperRef) -> bool {
    let lower = text.to_ascii_lowercase();
    if let Some(doi) = &expected.doi {
        if lower.contains(doi.as_str()) {
            return true;
        }
    }
    if let Some(arxiv) = &expected.arxiv_id {
        if lower.contains(arxiv.as_str()) {
            return true;
        }
    }
    if let Some(pmcid) = &expected.pmcid {
        if lower.contains(&pmcid.to_ascii_lowercase()) {
            return true;
        }
    }
    if let Some(pmid) = &expected.pmid {
        let p = pmid.trim();
        if p.len() >= 5 && lower.contains(&p.to_ascii_lowercase()) {
            return true;
        }
    }
    false
}

fn fail(reason: String, pages: usize) -> Verification {
    Verification {
        ok: false,
        reason,
        pages,
        title_match: None,
        has_text: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn ref_all(title: &str) -> PaperRef {
        PaperRef {
            title: Some(title.to_string()),
            doi: Some("10.1000/xyz".to_string()),
            pmcid: Some("PMC123456".to_string()),
            arxiv_id: Some("2101.00001".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn normalize_lowercases_and_strips_tags() {
        assert_eq!(
            normalize_title("<Title>  Hello   WORLD </Title>"),
            "hello world"
        );
    }

    #[test]
    fn title_matches_coverage_and_sparse_fallback() {
        assert!(title_matches(
            "the effects of caffeine on sleep in adults",
            "Caffeine and Sleep Effects"
        ));
        assert!(!title_matches(
            "quantum chromodynamics in strong fields",
            "Coffee and Sleep"
        ));
        // sparse title: <2 meaningful words -> substring fallback
        assert!(title_matches("contains the word coffee here", "coffee"));
        assert!(!title_matches("tea and biscuits", "coffee"));
    }

    #[test]
    fn supporting_markers() {
        assert!(looks_like_supporting("Supporting Information PDF file"));
        assert!(looks_like_supporting("REPORTING SUMMARY checklist"));
        assert!(!looks_like_supporting("Introduction: we studied sleep."));
    }

    fn temp_pdf(bytes: &[u8]) -> NamedTempFile {
        let f = NamedTempFile::new().expect("tempfile");
        std::fs::write(f.path(), bytes).expect("write tempfile");
        f
    }

    #[test]
    fn malformed_pdf_bytes_rejected_without_panic() {
        let f = temp_pdf(b"this is definitely not a pdf %PDF- is missing here");
        let v = verify_pdf(f.path(), &ref_all("Some Title About Sleep"));
        assert!(!v.ok && !v.has_text && v.pages == 0);
        assert!(v.reason == "not a PDF", "got: {}", v.reason);
    }

    #[test]
    fn missing_file_rejected() {
        let v = verify_pdf(std::path::Path::new("/nonexistent/nope.pdf"), &ref_all("T"));
        assert!(!v.ok);
    }

    fn build_test_pdf(text: &str, doi: &str) -> Vec<u8> {
        build_test_pdf_with_second(text, doi, &"Methods and results ".repeat(12))
    }

    fn build_test_pdf_with_second(text: &str, doi: &str, second: &str) -> Vec<u8> {
        use lopdf::{Dictionary, Document, Object};
        let mut doc = Document::new();
        let font: lopdf::ObjectId = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Font".to_vec())),
                (b"Subtype".to_vec(), Object::Name(b"Type1".to_vec())),
                (b"BaseFont".to_vec(), Object::Name(b"Helvetica".to_vec())),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ));
        let fonts = [(b"F1".to_vec(), Object::Reference(font))]
            .into_iter()
            .collect::<Dictionary>();
        let page: lopdf::ObjectId = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Page".to_vec())),
                (
                    b"MediaBox".to_vec(),
                    Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
                ),
                (
                    b"Resources".to_vec(),
                    Object::Dictionary(
                        [(b"Font".to_vec(), Object::Dictionary(fonts))]
                            .into_iter()
                            .collect::<Dictionary>(),
                    ),
                ),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ));
        let t = text.replace('(', "[").replace(')', "]");
        let d = if doi.is_empty() {
            String::new()
        } else {
            format!(" {doi}")
        };
        if !text.is_empty() {
            doc.add_page_contents(
                page,
                format!("BT /F1 12 Tf 72 720 Td ({t}{d}) Tj ET").into_bytes(),
            )
            .expect("add page content");
        }
        let page2 = doc.add_object(doc.get_object(page).expect("page").clone());
        let second = second.replace('(', "[").replace(')', "]");
        if !second.is_empty() {
            doc.add_page_contents(
                page2,
                format!("BT /F1 12 Tf 72 720 Td ({second}) Tj ET").into_bytes(),
            )
            .expect("add second page content");
        }
        let page3 = doc.add_object(doc.get_object(page).expect("page").clone());
        if !second.is_empty() {
            doc.add_page_contents(
                page3,
                format!("BT /F1 12 Tf 72 720 Td ({second}) Tj ET").into_bytes(),
            )
            .expect("add third page content");
        }
        let pages: lopdf::ObjectId = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (b"Count".to_vec(), 3.into()),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![
                        Object::Reference(page),
                        Object::Reference(page2),
                        Object::Reference(page3),
                    ]),
                ),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ));
        let catalog: lopdf::ObjectId = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Catalog".to_vec())),
                (b"Pages".to_vec(), Object::Reference(pages)),
            ]
            .into_iter()
            .collect::<Dictionary>(),
        ));
        doc.trailer.set(b"Root", Object::Reference(catalog));
        let mut out: Vec<u8> = Vec::new();
        doc.save_to(&mut out).expect("save pdf");
        out
    }

    #[test]
    fn valid_pdf_with_identifier_passes() {
        let bytes = build_test_pdf("A study of sleep", "10.1000/xyz");
        let f = temp_pdf(&bytes);
        let v = verify_pdf(f.path(), &ref_all("A Study of Sleep"));
        assert!(v.ok, "expected pass, got: {} (text probe)", v.reason);
        assert_eq!(v.pages, 3);
        assert!(v.has_text);
    }

    #[test]
    fn preview_and_identity_regressions() {
        let preview = build_test_pdf_with_second("A study of sleep", "10.1000/xyz", "tiny");
        let v = verify_pdf_bytes(&preview, &ref_all("A Study of Sleep"));
        assert!(!v.ok && v.reason.contains("preview"));

        let wrong_title = build_test_pdf("Unrelated tea article", "10.1000/xyz");
        assert!(!verify_pdf_bytes(&wrong_title, &ref_all("A Study of Sleep")).ok);

        let no_identity = PaperRef {
            title: None,
            ..Default::default()
        };
        let valid_body = build_test_pdf("Some article", "");
        assert!(!verify_pdf_bytes(&valid_body, &no_identity).ok);

        let scan = build_test_pdf_with_second("", "", "");
        let rejected = verify_pdf_bytes(&scan, &ref_all("A study of sleep"));
        assert_eq!(rejected.pages, 3);
        assert!(!rejected.ok && rejected.reason.contains("OCR needed"));
    }

    #[test]
    fn valid_pdf_title_mismatch_fails() {
        let bytes = build_test_pdf("Unrelated content about tea", "");
        let f = temp_pdf(&bytes);
        let v = verify_pdf(f.path(), &ref_all("A Study of Sleep"));
        assert!(!v.ok);
        assert!(v.reason == "title mismatch", "got: {}", v.reason);
    }

    #[test]
    fn supporting_document_fails() {
        let bytes = build_test_pdf("Supporting Information", "10.1000/xyz");
        let f = temp_pdf(&bytes);
        let v = verify_pdf(f.path(), &ref_all("Any Title"));
        assert!(!v.ok && v.reason.contains("supporting"));
    }

    #[test]
    fn jats_xml_checks() {
        let body = "Substantive article text on methods and results. ".repeat(5);
        let good = format!(
            "<article><front><article-meta><article-id pub-id-type=\"doi\">10.1000/xyz</article-id><title-group><article-title>A study of sleep</article-title></title-group></article-meta></front><body><p>{body}</p></body></article>"
        );
        let expected = ref_all("A study of sleep");
        let v = verify_jats_xml_bytes(good.as_bytes(), &expected);
        assert!(v.ok, "got: {}", v.reason);

        let truncated = format!("<article><body>{body}");
        assert!(!verify_jats_xml_bytes(truncated.as_bytes(), &expected).ok);
        let empty = "<article><front><article-meta><article-id pub-id-type=\"doi\">10.1000/xyz</article-id><title-group><article-title>A study of sleep</article-title></title-group></article-meta></front><body></body></article>";
        assert!(!verify_jats_xml_bytes(empty.as_bytes(), &expected).ok);
        let refs_only = format!("<article><front><article-meta><title-group><article-title>A study of sleep</article-title></title-group></article-meta></front><body><p>{body}</p></body><back><ref-list><pub-id pub-id-type=\"doi\">10.1000/xyz</pub-id></ref-list></back></article>");
        assert!(!verify_jats_xml_bytes(refs_only.as_bytes(), &expected).ok);

        let html = b"<!DOCTYPE html><html><body>hi</body></html>";
        assert!(!verify_jats_xml_bytes(html, &PaperRef::default()).ok);

        // NCBI E-utilities efetch wraps PMC JATS inside <pmc-articleset>.
        let wrapped = format!(
            "<?xml version=\"1.0\"?><!DOCTYPE pmc-articleset PUBLIC \"-//NLM//DTD ARTICLE SET 2.0//EN\" \"https://dtd.nlm.nih.gov/ncbi/pmc/articleset/nlm-articleset-2.0.dtd\"><pmc-articleset><article><front><article-meta><article-id pub-id-type=\"doi\">10.1000/xyz</article-id><title-group><article-title>A study of sleep</article-title></title-group></article-meta></front><body><p>{body}</p></body></article></pmc-articleset>"
        );
        let v = verify_jats_xml_bytes(wrapped.as_bytes(), &expected);
        assert!(v.ok, "pmc-articleset wrapper should verify: {}", v.reason);
        let wrapped_no_body = "<pmc-articleset><article><front><article-meta><article-id pub-id-type=\"doi\">10.1000/xyz</article-id><title-group><article-title>A study of sleep</article-title></title-group></article-meta></front><!-- publisher does not allow XML full text --></article></pmc-articleset>";
        let v = verify_jats_xml_bytes(wrapped_no_body.as_bytes(), &expected);
        assert!(!v.ok && v.reason.contains("body"), "got: {}", v.reason);
    }

    #[test]
    fn jats_oversize_rejected() {
        let big = vec![b'x'; JATS_MAX_BYTES as usize + 1];
        let f = temp_pdf(&big);
        assert!(!verify_jats_xml(f.path(), &ref_all("T")).ok);
    }

    #[test]
    fn author_permission_template_pdf_rejected() {
        let bytes = build_test_pdf("Wolters Kluwer Health Author Permission Request Form", "");
        let v = verify_pdf_bytes(&bytes, &ref_all("Achilles Tendinopathy Outcomes"));
        assert!(!v.ok, "template PDF must be rejected: {}", v.reason);
        assert!(v.reason.contains("template"));
    }

    #[test]
    fn bone_and_joint_verified_html_fulltext_accepted() {
        let body = format!(
            "<html><body><article><h1>Total knee arthroplasty outcomes</h1>\
             <p>DOI: 10.1302/0301-620x.91b12.22370</p>\
             <h2>Introduction</h2><p>{}</p>\
             <h2>Patients and Methods</h2><p>{}</p>\
             <h2>Results</h2><p>{}</p>\
             <h2>Discussion</h2><p>{}</p>\
             </article></body></html>",
            "Clinical background on joint replacement outcomes. ".repeat(12),
            "Retrospective cohort methods and statistical analysis. ".repeat(12),
            "Survival rates and functional scores improved significantly. ".repeat(12),
            "Comparison with prior orthopaedic literature and limitations. ".repeat(12),
        );
        let paper = PaperRef::parse_input("10.1302/0301-620x.91b12.22370").unwrap();
        let v = verify_html_bytes(body.as_bytes(), &paper);
        assert!(v.ok, "verified fulltext HTML must pass: {}", v.reason);
        assert!(v.has_text);
    }

    #[test]
    fn paywall_teaser_html_rejected() {
        let teaser = format!(
            "<html><body><main><h1>Total knee arthroplasty outcomes</h1>\
             <p>DOI: 10.1302/0301-620x.91b12.22370</p>\
             <p>Purchase this article to view full text. {}</p>\
             <h2>Introduction</h2><p>{}</p>\
             <h2>References</h2><p>{}</p>\
             </main></body></html>",
            "Subscription required. ".repeat(20),
            "Abstract preview text only. ".repeat(20),
            "Reference list snippet. ".repeat(20),
        );
        let paper = PaperRef::parse_input("10.1302/0301-620x.91b12.22370").unwrap();
        let v = verify_html_bytes(teaser.as_bytes(), &paper);
        assert!(!v.ok, "paywall teaser HTML must be rejected");
    }

    #[test]
    fn bone_and_joint_paywall_with_nav_methods_course_rejected() {
        let paywall_with_nav = format!(
            "<html><body><main>\
             <nav>Archive Browser. Research methods course. Introduction to our journal. References guide.</nav>\
             <h1>Total knee arthroplasty outcomes</h1>\
             <p>DOI: 10.1302/0301-620x.91b12.22370</p>\
             <section><h2>Abstract</h2><p>{}</p></section>\
             <section class=\"paywall\"><h2>Purchase options</h2>\
             <p>Purchase the article. Access this article for 72 hours. £30.00 €35.00 $40.00</p></section>\
             </main></body></html>",
            "Abstract preview of knee replacement outcomes in elderly patients. ".repeat(25)
        );
        let paper = PaperRef::parse_input("10.1302/0301-620x.91b12.22370").unwrap();
        let v = verify_html_bytes(paywall_with_nav.as_bytes(), &paper);
        assert!(
            !v.ok,
            "Bone & Joint paywall teaser with nav 'Research methods course' must be rejected: {}",
            v.reason
        );
    }

    #[test]
    fn springer_response_wrapped_jats_xml_passes_and_error_wrapper_fails() {
        let body_text = "This study investigates deep learning reconstruction for knee magnetic resonance imaging with clinical validation across multiple cohorts and scanners. ".repeat(3);
        let wrapped = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<response>
  <apiMessage>This XML was provided by Springer Nature</apiMessage>
  <query>doi:10.1038/s41586-024-00001-x</query>
  <records>
    <article>
      <front>
        <article-meta>
          <article-id pub-id-type="doi">10.1038/s41586-024-00001-x</article-id>
          <title-group><article-title>Deep Learning Knee MRI</article-title></title-group>
        </article-meta>
      </front>
      <body><sec><title>Introduction</title><p>{body_text}</p></sec></body>
    </article>
  </records>
</response>"#
        );
        let paper = PaperRef {
            doi: Some("10.1038/s41586-024-00001-x".into()),
            title: Some("Deep Learning Knee MRI".into()),
            ..Default::default()
        };
        let v = verify_jats_xml_bytes(wrapped.as_bytes(), &paper);
        assert!(v.ok, "Springer wrapped JATS should verify: {}", v.reason);

        let err_wrapper = format!(
            r#"<response><error>Not authorized</error><body>{body_text}</body></response>"#
        );
        let v_err = verify_jats_xml_bytes(err_wrapper.as_bytes(), &paper);
        assert!(!v_err.ok, "<response> without <article> must be rejected");
    }

    #[test]
    fn bare_pmid_and_pmcid_jats_xml_verify_without_doi_or_title() {
        let body_text = "Randomized clinical evaluation of pulsed electromagnetic stimulation for cartilage regeneration in human knee osteoarthritis patients across follow-up intervals. ".repeat(3);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<pmc-articleset>
  <article>
    <front>
      <article-meta>
        <article-id pub-id-type="pmid">36250484</article-id>
        <article-id pub-id-type="pmc">9924976</article-id>
        <article-id pub-id-type="doi">10.1000/cartilage.2023.01</article-id>
        <title-group><article-title>Cartilage Regeneration Study</article-title></title-group>
      </article-meta>
    </front>
    <body><sec><title>Introduction</title><p>{body_text}</p></sec></body>
  </article>
</pmc-articleset>"#
        );
        let by_pmid = PaperRef {
            pmid: Some("36250484".into()),
            ..Default::default()
        };
        let v_pmid = verify_jats_xml_bytes(xml.as_bytes(), &by_pmid);
        assert!(
            v_pmid.ok,
            "Bare PMID must verify against pub-id-type=pmid: {}",
            v_pmid.reason
        );

        let wrong_pmid = PaperRef {
            pmid: Some("99999999".into()),
            ..Default::default()
        };
        let v_wrong = verify_jats_xml_bytes(xml.as_bytes(), &wrong_pmid);
        assert!(!v_wrong.ok, "Mismatched PMID must be rejected");

        let by_pmcid = PaperRef {
            pmcid: Some("PMC9924976".into()),
            ..Default::default()
        };
        let v_pmc = verify_jats_xml_bytes(xml.as_bytes(), &by_pmcid);
        assert!(
            v_pmc.ok,
            "Bare PMCID must verify against pub-id-type=pmc: {}",
            v_pmc.reason
        );
    }

    #[test]
    fn jats_front_article_title_preserves_inline_tags_and_ignores_ref_list() {
        let body = "Mechanotransduction through Piezo1 channels regulates cellular signaling pathways across diverse physiological tissues and experimental conditions. ".repeat(3);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<article>
  <front>
    <article-meta>
      <article-id pub-id-type="doi">10.1000/piezo1.2024</article-id>
      <title-group>
        <article-title>Study of <i>Piezo1</i> signaling</article-title>
      </title-group>
    </article-meta>
  </front>
  <body>
    <sec><title>Introduction</title><p>{body}</p></sec>
  </body>
  <back>
    <ref-list>
      <ref id="B1">
        <mixed-citation>
          <article-title>Completely Different Reference Paper</article-title>
        </mixed-citation>
      </ref>
    </ref-list>
  </back>
</article>"#
        );

        let parsed = parse_article_xml(xml.as_bytes()).expect("parse JATS XML");
        assert_eq!(parsed.title, "Study of Piezo1 signaling");

        let expected = PaperRef {
            doi: Some("10.1000/piezo1.2024".into()),
            title: Some("Study of Piezo1 signaling".into()),
            ..Default::default()
        };
        let v = verify_jats_xml_bytes(xml.as_bytes(), &expected);
        assert!(
            v.ok,
            "JATS XML with inline <i> tag and <ref-list><article-title> must pass: {}",
            v.reason
        );
        assert_eq!(v.title_match, Some(true));
    }
}
