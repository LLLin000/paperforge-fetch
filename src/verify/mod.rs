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

pub fn verify_pdf_bytes(bytes: &[u8], expected: &PaperRef) -> Verification {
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

    // BTreeMap keys are 1..=n in order; take the first two pages.
    let first: Vec<u32> = pages_map.keys().take(2).copied().collect();

    // lopdf first (page-scoped, bounded); pdf-extract as fallback.
    let text = match doc.extract_text(&first) {
        Ok(t) => t,
        Err(_) => pdf_extract::extract_text_from_mem(bytes).unwrap_or_default(),
    };
    let text = normalize_title(&text);
    let has_text = !text.is_empty();
    let head: String = text.chars().take(FIRST_PAGE_CHARS).collect();
    if looks_like_supporting(&head) {
        return Verification {
            ok: false,
            reason: "supporting information / supplementary material detected".into(),
            pages,
            title_match: None,
            has_text,
        };
    }
    if looks_like_template_document(&head) && !identifier_present(text.as_str(), expected) {
        return Verification {
            ok: false,
            reason: "publisher author/permission template document detected".into(),
            pages,
            title_match: Some(false),
            has_text,
        };
    }

    if has_text {
        if let Some(title) = &expected.title {
            if identifier_present(text.as_str(), expected) {
                return Verification {
                    ok: true,
                    reason: "identifier found in first pages".into(),
                    pages,
                    title_match: Some(true),
                    has_text: true,
                };
            }
            let matched = title_matches(text.as_str(), title);
            return Verification {
                ok: matched,
                reason: if matched {
                    "title match".into()
                } else {
                    "title mismatch".into()
                },
                pages,
                title_match: Some(matched),
                has_text: true,
            };
        }
        if identifier_present(text.as_str(), expected) {
            return Verification {
                ok: true,
                reason: "expected identifier found in first pages".into(),
                pages,
                title_match: Some(true),
                has_text: true,
            };
        }
        return Verification {
            ok: true,
            reason: "no expected title; structural checks only".into(),
            pages,
            title_match: None,
            has_text: true,
        };
    }

    if pages < 3 {
        return Verification {
            ok: false,
            reason: "no text layer and fewer than 3 pages".into(),
            pages,
            title_match: None,
            has_text: false,
        };
    }
    Verification {
        ok: true,
        reason: "no text layer; scan accepted by page count".into(),
        pages,
        title_match: None,
        has_text: false,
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
    let text = String::from_utf8_lossy(bytes).into_owned();
    let lower = text.to_ascii_lowercase();
    if crate::domain::looks_like_html(&bytes) {
        return fail("HTML document, not JATS XML".into(), 0);
    }
    let has_article_or_tei =
        lower.contains("<article") || lower.contains("<tei") || lower.contains("<tei_");
    let has_body = lower.contains("<body");
    if !has_article_or_tei {
        return fail("missing <article> or <TEI> root".into(), 0);
    }
    if !has_body {
        return fail("missing <body> element".into(), 0);
    }
    let normalized = normalize_title(&text);
    if let Some(title) = &expected.title {
        if !title_matches(&normalized, title) {
            return fail("title mismatch".into(), 0);
        }
    }
    if let Some(doi) = &expected.doi {
        if !lower.contains(doi.as_str()) {
            return fail("expected DOI not found".into(), 0);
        }
    }
    Verification {
        ok: true,
        reason: "JATS XML body present".into(),
        pages: 0,
        title_match: expected
            .title
            .as_ref()
            .map(|t| title_matches(&normalized, t)),
        has_text: !normalized.is_empty(),
    }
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
    haystack.split(|c: char| !c.is_alphanumeric()).any(|tok| tok == word)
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
        doc.add_page_contents(
            page,
            format!("BT /F1 12 Tf 72 720 Td ({t}{d}) Tj ET").into_bytes(),
        )
        .expect("add page content");
        let pages: lopdf::ObjectId = doc.add_object(Object::Dictionary(
            [
                (b"Type".to_vec(), Object::Name(b"Pages".to_vec())),
                (b"Count".to_vec(), 1.into()),
                (
                    b"Kids".to_vec(),
                    Object::Array(vec![Object::Reference(page)]),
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
        assert_eq!(v.pages, 1);
        assert!(v.has_text);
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
        let good =
            "<article xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><body><p>x</p></body></article>";
        let f = temp_pdf(good.as_bytes());
        let no_title = PaperRef::default();
        let v = verify_jats_xml(f.path(), &no_title);
        assert!(v.ok, "got: {}", v.reason);

        let html = b"<!DOCTYPE html><html><body>hi</body></html>";
        let f2 = temp_pdf(html);
        assert!(!verify_jats_xml(f2.path(), &PaperRef::default()).ok);

        let f3 = temp_pdf(b"<article><body><p>main text</p></body></article>");
        let vb = verify_jats_xml(f3.path(), &no_title);
        assert!(vb.ok && vb.pages == 0 && vb.has_text);
    }

    #[test]
    fn jats_oversize_rejected() {
        let big = vec![b'x'; JATS_MAX_BYTES as usize + 1];
        let f = temp_pdf(&big);
        assert!(!verify_jats_xml(f.path(), &ref_all("T")).ok);
    }

    #[test]
    fn author_permission_template_pdf_rejected() {
        let bytes = build_test_pdf(
            "Wolters Kluwer Health Author Permission Request Form",
            "",
        );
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
}
